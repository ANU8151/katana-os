#!/bin/sh
# disk.sh — Create a production GPT disk image with A/B slots for Katana OS
#
# Partition layout:
#   Part 1 (EFI,  256 MiB, FAT32)  — systemd-boot + Type #2 UKIs (UEFI)
#   Part 2 (ROOT-A, raw squashfs)  — active rootfs slot A
#   Part 3 (VERITY-A, raw)         — dm-verity hash tree for slot A
#   Part 4 (ROOT-B, raw squashfs)  — upgrade target rootfs
#   Part 5 (VERITY-B, raw)         — upgrade target verity tree
#   Part 6 (META, 1 MiB, raw)      — active_slot metadata
#   Part 7 (STATE, 256 MiB ext4)   — identity, config and PKI
#   Part 8 (EPHEMERAL, remaining)  — operational writable data
#
# Usage:
#   ./disk.sh <build_dir> <output_dir>
#
# Requirements:
#   - sgdisk        (gdisk / gptfdisk package)
#   - mkfs.fat      (dosfstools)
#   - mkfs.ext4     (e2fsprogs)
#   - systemd-boot  (systemd-bootx64.efi for UEFI — apt install systemd-boot)
#   - grub-pc-bin   (grub-install for BIOS MBR)
#   - ovmf          (optional, for UEFI QEMU testing)
#
set -euo pipefail

BUILD_DIR="${1:?Usage: disk.sh <build_dir> <output_dir>}"
OUTPUT_DIR="${2:?}"

BUILD_DIR="$(cd "${BUILD_DIR}" && pwd)"
OUTPUT_DIR="$(cd "${OUTPUT_DIR}" && pwd)"

SQUASHFS="${BUILD_DIR}/rootfs.squashfs"
VERITY_TREE="${SQUASHFS}.verity"
VERITY_INFO="${SQUASHFS}.verity.info"
VERITY_PARAMS="${BUILD_DIR}/verity.params"
DISK="${OUTPUT_DIR}/katana-disk.img"
KERNEL="${BUILD_DIR}/vmlinuz"
INITRD="${BUILD_DIR}/katana-disk.initrd"
GRUB_CFG="${BUILD_DIR}/iso-root/boot/grub/grub.cfg"
UKI="${OUTPUT_DIR}/katana.efi"

if [ ! -f "${SQUASHFS}" ]; then
    echo "ERROR: ${SQUASHFS} not found — run 'make iso' first" >&2
    exit 1
fi
if [ ! -f "${KERNEL}" ]; then
    echo "ERROR: ${KERNEL} not found" >&2
    exit 1
fi
if [ ! -f "${INITRD}" ]; then
    echo "ERROR: ${INITRD} not found" >&2
    exit 1
fi
if [ ! -f "${VERITY_TREE}" ] || { [ ! -f "${VERITY_INFO}" ] && [ ! -f "${VERITY_PARAMS}" ]; }; then
    echo "ERROR: signed/verified rootfs requires ${VERITY_TREE} and verity metadata" >&2
    exit 1
fi

echo "==> Building Katana GPT disk image..."

# ── Compute partition sizes ───────────────────────────────────────────────────

SQUASHFS_BYTES="$(stat -c%s "${SQUASHFS}")"
SQUASHFS_MIB=$(( (SQUASHFS_BYTES + 1024*1024 - 1) / (1024*1024) ))
SLOT_MIB=$(( SQUASHFS_MIB + 16 ))   # +16 MiB padding per slot
VERITY_BYTES="$(stat -c%s "${VERITY_TREE}")"
VERITY_MIB=$(( (VERITY_BYTES + 1024*1024 - 1) / (1024*1024) + 16 ))

EFI_MIB=256
META_MIB=1
STATE_MIB=256
EPHEMERAL_MIB=512
# Extra 32 MiB for GPT headers + alignment.
TOTAL_MIB=$(( EFI_MIB + SLOT_MIB * 2 + VERITY_MIB * 2 + META_MIB + STATE_MIB + EPHEMERAL_MIB + 32 ))

echo "    Squashfs  : ${SQUASHFS_MIB} MiB"
echo "    Slot size : ${SLOT_MIB} MiB (each)"
echo "    Verity    : ${VERITY_MIB} MiB (each)"
echo "    Total disk: ${TOTAL_MIB} MiB"

# ── Create blank disk image ───────────────────────────────────────────────────

dd if=/dev/zero of="${DISK}" bs=1M count="${TOTAL_MIB}" status=none
echo "  created: ${DISK} (${TOTAL_MIB} MiB)"

# ── Partition with GPT ────────────────────────────────────────────────────────

if ! command -v sgdisk >/dev/null 2>&1; then
    echo "ERROR: sgdisk not found — install gdisk (apt install gdisk)" >&2
    exit 1
fi

sgdisk \
    -n 1:0:+${EFI_MIB}M   -t 1:ef00 -c 1:"EFI" \
    -n 2:0:+${SLOT_MIB}M  -t 2:8300 -c 2:"KATANA-ROOT-A" \
    -n 3:0:+${VERITY_MIB}M -t 3:8300 -c 3:"KATANA-VERITY-A" \
    -n 4:0:+${SLOT_MIB}M  -t 4:8300 -c 4:"KATANA-ROOT-B" \
    -n 5:0:+${VERITY_MIB}M -t 5:8300 -c 5:"KATANA-VERITY-B" \
    -n 6:0:+${META_MIB}M  -t 6:8300 -c 6:"KATANA-META" \
    -n 7:0:+${STATE_MIB}M -t 7:8300 -c 7:"KATANA_STATE" \
    -n 8:0:0              -t 8:8300 -c 8:"KATANA_EPHEMERAL" \
    "${DISK}"
echo "  partitioned: GPT with 8 partitions"

# ── Mount partitions via loop device ─────────────────────────────────────────
# We use losetup --partscan to get sub-devices /dev/loopNp1 … /dev/loopNp5.

if ! command -v losetup >/dev/null 2>&1; then
    echo "ERROR: losetup not found — cannot mount disk partitions" >&2
    exit 1
fi

LOOP="$(losetup --find --show --partscan "${DISK}")"
echo "  loop device: ${LOOP}"

cleanup_loop() {
    sync 2>/dev/null || true
    losetup -d "${LOOP}" 2>/dev/null || true
}
trap cleanup_loop EXIT

# Give the kernel a moment to register partition devices.
sleep 1

EFI_DEV="${LOOP}p1"
SLOT_A_DEV="${LOOP}p2"
VERITY_A_DEV="${LOOP}p3"
SLOT_B_DEV="${LOOP}p4"
VERITY_B_DEV="${LOOP}p5"
META_DEV="${LOOP}p6"
STATE_DEV="${LOOP}p7"
EPHEMERAL_DEV="${LOOP}p8"

# ── Format partitions ─────────────────────────────────────────────────────────

# EFI — FAT32
mkfs.fat -F32 -n "EFI" "${EFI_DEV}" >/dev/null
echo "  formatted: EFI partition (FAT32)"

# STATE — ext4
mkfs.ext4 -L "KATANA_STATE" -F -q "${STATE_DEV}"
echo "  formatted: STATE partition (ext4, label KATANA_STATE)"
mkfs.ext4 -L "KATANA_EPHEMERAL" -F -q "${EPHEMERAL_DEV}"
echo "  formatted: EPHEMERAL partition (ext4, label KATANA_EPHEMERAL)"

# META — raw 1 MiB; same IKMETA01 JSON record used by katana-api upgrades.
GRUB_ENV_FILE="$(mktemp)"
printf 'IKMETA01{"active_slot":"a","next_slot":"a","sequence":0}' > "${GRUB_ENV_FILE}"
dd if="${GRUB_ENV_FILE}" of="${META_DEV}" bs=512 conv=notrunc status=none 2>/dev/null || true
rm -f "${GRUB_ENV_FILE}"
echo "  formatted: META partition (IKMETA01, active_slot=a)"

# ── Copy squashfs into slot-A ─────────────────────────────────────────────────

dd if="${SQUASHFS}" of="${SLOT_A_DEV}" bs=4M status=none
echo "  slot-A: squashfs written (${SQUASHFS_MIB} MiB)"
dd if="${VERITY_TREE}" of="${VERITY_A_DEV}" bs=4M status=none
echo "  slot-A: verity hash tree written (${VERITY_MIB} MiB partition)"
# Slot-B intentionally left zeroed (upgrade target).

# ── Install systemd-boot (EFI) + GRUB (BIOS MBR) ─────────────────────────────

MNT_EFI="$(mktemp -d)"
mount "${EFI_DEV}" "${MNT_EFI}"

cleanup_all() {
    sync 2>/dev/null || true
    umount "${MNT_EFI}" 2>/dev/null || true
    losetup -d "${LOOP}" 2>/dev/null || true
}
trap cleanup_all EXIT

GIT_SHA="$(git -C "$(dirname "${BUILD_DIR}")" rev-parse --short HEAD 2>/dev/null || echo "dev")"
VERSION="$(grep '^version' "$(dirname "${BUILD_DIR}")/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/' 2>/dev/null || echo "0.1.0")"

if [ -f "${VERITY_PARAMS}" ]; then
    if grep -q '=' "${VERITY_PARAMS}"; then
        ROOT_HASH="$(sed -n 's/^ROOT_HASH=//p' "${VERITY_PARAMS}")"
        SALT="$(sed -n 's/^SALT=//p' "${VERITY_PARAMS}")"
        DATA_BLOCKS="$(sed -n 's/^DATA_BLOCKS=//p' "${VERITY_PARAMS}")"
        HASH_START="$(sed -n 's/^HASH_START=//p' "${VERITY_PARAMS}")"
    else
        read -r DATA_BLOCKS HASH_START ROOT_HASH SALT < "${VERITY_PARAMS}"
    fi
else
    ROOT_HASH="$(grep "Root hash:" "${VERITY_INFO}" | awk '{print $NF}')"
    SALT="$(grep "Salt:" "${VERITY_INFO}" | awk '{print $NF}')"
    DATA_BLOCKS="$(grep "Data blocks:" "${VERITY_INFO}" | awk '{print $NF}')"
    HASH_START=1
fi
if [ -z "${ROOT_HASH}" ] || [ -z "${SALT}" ] || [ -z "${DATA_BLOCKS}" ]; then
    echo "ERROR: invalid verity info ${VERITY_INFO}" >&2
    exit 1
fi

# The portable raw image does not know whether it will appear as vda, sda or
# nvme0n1. Enable PID-1 GPT discovery only for this transportable image; the
# on-node installer bakes concrete partition paths into its UKI.
BASE_OPTS="console=tty0 console=ttyS0,115200 katana.storage.early-discovery=1 katana.verity_data_blocks=${DATA_BLOCKS} katana.verity_hash_start=${HASH_START} katana.verity_root=${ROOT_HASH} katana.verity_salt=${SALT} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana panic=10 loglevel=7"
SLOT_A_OPTS="${BASE_OPTS} katana.squashfs=/dev/disk/by-partlabel/KATANA-ROOT-A katana.verity=/dev/disk/by-partlabel/KATANA-VERITY-A"
SLOT_B_OPTS="${BASE_OPTS} katana.squashfs=/dev/disk/by-partlabel/KATANA-ROOT-B katana.verity=/dev/disk/by-partlabel/KATANA-VERITY-B"

mkdir -p \
    "${MNT_EFI}/EFI/BOOT" \
    "${MNT_EFI}/EFI/systemd" \
    "${MNT_EFI}/EFI/Linux" \
    "${MNT_EFI}/katana" \
    "${MNT_EFI}/boot/grub"

# Kernel + initrd live on the ESP so both systemd-boot and GRUB can find them.
cp "${KERNEL}" "${MNT_EFI}/katana/vmlinuz"
cp "${INITRD}"  "${MNT_EFI}/katana/initrd"
# Symlinks for GRUB paths (grub.cfg references /boot/vmlinuz, /boot/katana.initrd).
ln -sf ../katana/vmlinuz  "${MNT_EFI}/boot/vmlinuz"
ln -sf ../katana/initrd   "${MNT_EFI}/boot/katana.initrd"

# ── systemd-boot ──────────────────────────────────────────────────────────────

SDBOOT_EFI=""
for candidate in \
    /usr/lib/systemd/boot/efi/systemd-bootx64.efi \
    /usr/lib/sd-boot/systemd-bootx64.efi \
    /usr/share/systemd/systemd-bootx64.efi; do
    if [ -f "${candidate}" ]; then
        SDBOOT_EFI="${candidate}"
        break
    fi
done

if [ -n "${SDBOOT_EFI}" ]; then
    cp "${SDBOOT_EFI}" "${MNT_EFI}/EFI/BOOT/BOOTX64.EFI"
    cp "${SDBOOT_EFI}" "${MNT_EFI}/EFI/systemd/systemd-bootx64.efi"
    echo "  systemd-boot: installed ($(du -sh "${SDBOOT_EFI}" | awk '{print $1}'))"

    EFISTUB="/usr/lib/systemd/boot/efi/linuxx64.efi.stub"
    [ -f "${EFISTUB}" ] || { echo "ERROR: linuxx64.efi.stub required for UKI disk image" >&2; exit 1; }
    command -v objdump >/dev/null 2>&1 || { echo "ERROR: objdump required for UKI disk image" >&2; exit 1; }
    IMAGE_BASE_HEX="$(objdump -p "${EFISTUB}" | awk '$1 == "ImageBase" { print $2; exit }')"
    [ -n "${IMAGE_BASE_HEX}" ] || { echo "ERROR: cannot read PE ImageBase from ${EFISTUB}" >&2; exit 1; }
    IMAGE_BASE=$((0x${IMAGE_BASE_HEX}))
    KERNEL_BYTES="$(wc -c < "${KERNEL}" | tr -d ' ')"
    INITRD_RVA=$((0x40000 + KERNEL_BYTES))
    [ "${INITRD_RVA}" -ge $((0x3000000)) ] || INITRD_RVA=$((0x3000000))
    INITRD_RVA=$(((INITRD_RVA + 4095) / 4096 * 4096))
    OSREL_VMA="$(printf '0x%x' "$((IMAGE_BASE + 0x20000))")"
    CMDLINE_VMA="$(printf '0x%x' "$((IMAGE_BASE + 0x30000))")"
    LINUX_VMA="$(printf '0x%x' "$((IMAGE_BASE + 0x40000))")"
    INITRD_VMA="$(printf '0x%x' "$((IMAGE_BASE + INITRD_RVA))")"
    make_disk_uki() {
        _slot="$1"
        case "${_slot}" in
            a) _root="/dev/disk/by-partlabel/KATANA-ROOT-A"; _verity="/dev/disk/by-partlabel/KATANA-VERITY-A" ;;
            b) _root="/dev/disk/by-partlabel/KATANA-ROOT-B"; _verity="/dev/disk/by-partlabel/KATANA-VERITY-B" ;;
        esac
        _cmdline="$(mktemp)"
        _osrel="$(mktemp)"
        printf '%s katana.squashfs=%s katana.verity=%s katana.slot=%s' "${BASE_OPTS}" "${_root}" "${_verity}" "${_slot}" > "${_cmdline}"
        printf 'NAME="Katana OS"\nID=katana\nPRETTY_NAME="Katana OS"\n' > "${_osrel}"
        objcopy \
            --add-section .osrel="${_osrel}" --change-section-vma .osrel="${OSREL_VMA}" \
            --add-section .cmdline="${_cmdline}" --change-section-vma .cmdline="${CMDLINE_VMA}" \
            --add-section .linux="${KERNEL}" --change-section-vma .linux="${LINUX_VMA}" \
            --add-section .initrd="${INITRD}" --change-section-vma .initrd="${INITRD_VMA}" \
            "${EFISTUB}" "${MNT_EFI}/EFI/Linux/katana-${_slot}.efi"
        rm -f "${_cmdline}" "${_osrel}"
    }
    make_disk_uki a
    make_disk_uki b
    mkdir -p "${MNT_EFI}/loader"
    printf 'default katana-a.efi\ntimeout 3\neditor yes\n' > "${MNT_EFI}/loader/loader.conf"
    echo "  systemd-boot: UKIs installed (EFI/Linux/katana-{a,b}.efi)"
else
    echo "  WARN: systemd-bootx64.efi not found (install systemd-boot package)" >&2
    echo "        Falling back to UKI as BOOTX64.EFI" >&2
    if [ -f "${UKI}" ]; then
        cp "${UKI}" "${MNT_EFI}/EFI/BOOT/BOOTX64.EFI"
        echo "  EFI: UKI installed as BOOTX64.EFI (fallback)"
    fi
fi

# ── GRUB BIOS (MBR) — legacy / QEMU -bios compatibility ──────────────────────
#
# systemd-boot is UEFI-only; keep GRUB for BIOS boot.

cat > "${MNT_EFI}/boot/grub/grub.cfg" << GRUBCFG
# Katana ${VERSION} (${GIT_SHA}) — GRUB BIOS fallback menu
serial --speed=115200 --unit=0 --word=8 --parity=no --stop=1
terminal_input  serial console
terminal_output serial console
set default=0
set timeout=3

menuentry "Katana ${VERSION} [slot-a] (${GIT_SHA})" {
    linux  /boot/vmlinuz ${SLOT_A_OPTS} katana.slot=a
    initrd /boot/katana.initrd
}
menuentry "Katana ${VERSION} [slot-b]" {
    linux  /boot/vmlinuz ${SLOT_B_OPTS} katana.slot=b
    initrd /boot/katana.initrd
}
menuentry "Katana ${VERSION} — DEV MODE" {
    linux  /boot/vmlinuz ${SLOT_A_OPTS} katana.dev=1 panic=60
    initrd /boot/katana.initrd
}
GRUBCFG

if command -v grub-install >/dev/null 2>&1; then
    grub-install \
        --target=i386-pc \
        --boot-directory="${MNT_EFI}/boot" \
        "${DISK}" \
        2>/dev/null \
        && echo "  GRUB BIOS (MBR) installed" \
        || echo "  WARN: grub-install BIOS failed — UEFI boot only"
else
    echo "  WARN: grub-install not found — UEFI boot only (install grub-pc-bin for BIOS)" >&2
fi

sync
umount "${MNT_EFI}" 2>/dev/null || true
rmdir "${MNT_EFI}" 2>/dev/null || true
losetup -d "${LOOP}" 2>/dev/null || true
trap - EXIT

# ── Summary ───────────────────────────────────────────────────────────────────

DISK_SIZE="$(du -sh "${DISK}" | awk '{print $1}')"
DISK_SHA256="$(sha256sum "${DISK}" | awk '{print $1}')"
echo "${DISK_SHA256}" > "${DISK}.sha256"

echo ""
echo "==> GPT disk image: ${DISK}"
echo "    Size   : ${DISK_SIZE}"
echo "    SHA256 : ${DISK_SHA256}"
echo "    Slot-A : squashfs rootfs (active)"
echo "    Slot-B : (empty, reserved for upgrades)"
echo "    STATE  : ext4, label KATANA_STATE"
echo ""
echo "==> Test with QEMU:"
echo "    qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \\"
echo "      -drive file=${DISK},if=virtio,format=raw \\"
echo "      -netdev 'user,id=net0,hostfwd=tcp::15054-:50051' \\"
echo "      -device virtio-net-pci,netdev=net0 \\"
echo "      -nographic -no-reboot"
echo ""
echo "==> Write to physical disk (DANGEROUS — verify device path!):"
echo "    sudo dd if=${DISK} of=/dev/sdX bs=4M status=progress && sync"
