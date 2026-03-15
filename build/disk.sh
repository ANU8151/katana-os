#!/bin/sh
# disk.sh — Create a production GPT disk image with A/B slots for IronKata OS
#
# Partition layout:
#   Part 1 (EFI,  100 MiB, FAT32)  — systemd-boot + loader entries (UEFI)
#   Part 2 (slot-a, squashfs+pad)  — active rootfs squashfs (slot A)
#   Part 3 (slot-b, same size)     — upgrade target (initially zeroed)
#   Part 4 (META, 1 MiB, raw)      — active_slot env for GRUB
#   Part 5 (STATE, remaining ext4) — /var/lib/ironkata persistent data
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
DISK="${OUTPUT_DIR}/ironkata-disk.img"
KERNEL="${BUILD_DIR}/vmlinuz"
INITRD="${BUILD_DIR}/ironkata.initrd"
GRUB_CFG="${BUILD_DIR}/iso-root/boot/grub/grub.cfg"
UKI="${OUTPUT_DIR}/ironkata.efi"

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

echo "==> Building IronKata GPT disk image..."

# ── Compute partition sizes ───────────────────────────────────────────────────

SQUASHFS_BYTES="$(stat -c%s "${SQUASHFS}")"
SQUASHFS_MIB=$(( (SQUASHFS_BYTES + 1024*1024 - 1) / (1024*1024) ))
SLOT_MIB=$(( SQUASHFS_MIB + 16 ))   # +16 MiB padding per slot

EFI_MIB=100
META_MIB=1
STATE_MIB=512
# Extra 32 MiB for GPT headers + alignment.
TOTAL_MIB=$(( EFI_MIB + SLOT_MIB * 2 + META_MIB + STATE_MIB + 32 ))

echo "    Squashfs  : ${SQUASHFS_MIB} MiB"
echo "    Slot size : ${SLOT_MIB} MiB (each)"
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
    -n 1:0:+${EFI_MIB}M   -t 1:ef00 -c 1:"EFI System" \
    -n 2:0:+${SLOT_MIB}M  -t 2:8300 -c 2:"IRONKATA-A" \
    -n 3:0:+${SLOT_MIB}M  -t 3:8300 -c 3:"IRONKATA-B" \
    -n 4:0:+${META_MIB}M  -t 4:8300 -c 4:"IRONKATA-META" \
    -n 5:0:0              -t 5:8300 -c 5:"IRONKATA-STATE" \
    "${DISK}"
echo "  partitioned: GPT with 5 partitions"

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
SLOT_B_DEV="${LOOP}p3"
META_DEV="${LOOP}p4"
STATE_DEV="${LOOP}p5"

# ── Format partitions ─────────────────────────────────────────────────────────

# EFI — FAT32
mkfs.fat -F32 -n "EFI" "${EFI_DEV}" >/dev/null
echo "  formatted: EFI partition (FAT32)"

# STATE — ext4
mkfs.ext4 -L "IRONKATA_STATE" -F -q "${STATE_DEV}"
echo "  formatted: STATE partition (ext4, label IRONKATA_STATE)"

# META — raw 1 MiB; write initial GRUB env (active_slot=a).
# grub-editenv requires a real file then we dd it in.
GRUB_ENV_FILE="$(mktemp)"
grub-editenv "${GRUB_ENV_FILE}" set active_slot=a 2>/dev/null || \
    printf '# GRUB Environment Block\nactive_slot=a\n' > "${GRUB_ENV_FILE}"
dd if="${GRUB_ENV_FILE}" of="${META_DEV}" bs=512 conv=notrunc status=none 2>/dev/null || true
rm -f "${GRUB_ENV_FILE}"
echo "  formatted: META partition (raw, active_slot=a)"

# ── Copy squashfs into slot-A ─────────────────────────────────────────────────

dd if="${SQUASHFS}" of="${SLOT_A_DEV}" bs=4M status=none
echo "  slot-A: squashfs written (${SQUASHFS_MIB} MiB)"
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

SQUASHFS_PARAM="ironkata.squashfs=PARTLABEL=IRONKATA-A"

VERITY_PARAM=""
VERITY_INFO="${SQUASHFS}.verity.info"
if [ -f "${VERITY_INFO}" ]; then
    ROOT_HASH="$(grep "Root hash:" "${VERITY_INFO}" | awk '{print $NF}')"
    if [ -n "${ROOT_HASH}" ]; then
        VERITY_PARAM=" ironkata.verity_root=${ROOT_HASH}"
    fi
fi

BASE_OPTS="console=tty0 console=ttyS0,115200 ${SQUASHFS_PARAM} ironkata.state=PARTLABEL=IRONKATA-STATE${VERITY_PARAM} IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata panic=10 loglevel=7"

mkdir -p \
    "${MNT_EFI}/EFI/BOOT" \
    "${MNT_EFI}/EFI/systemd" \
    "${MNT_EFI}/loader/entries" \
    "${MNT_EFI}/ironkata" \
    "${MNT_EFI}/boot/grub"

# Kernel + initrd live on the ESP so both systemd-boot and GRUB can find them.
cp "${KERNEL}" "${MNT_EFI}/ironkata/vmlinuz"
cp "${INITRD}"  "${MNT_EFI}/ironkata/initrd"
# Symlinks for GRUB paths (grub.cfg references /boot/vmlinuz, /boot/ironkata.initrd).
ln -sf ../ironkata/vmlinuz  "${MNT_EFI}/boot/vmlinuz"
ln -sf ../ironkata/initrd   "${MNT_EFI}/boot/ironkata.initrd"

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

    cat > "${MNT_EFI}/loader/loader.conf" << LOADEREOF
default        ironkata-slot-a.conf
timeout        3
editor         yes
auto-firmware  yes
console-mode   keep
LOADEREOF

    cat > "${MNT_EFI}/loader/entries/ironkata-slot-a.conf" << ENTRYEOF
title   IronKata ${VERSION} [slot-a] (${GIT_SHA})
linux   /ironkata/vmlinuz
initrd  /ironkata/initrd
options ${BASE_OPTS} ironkata.slot=a
ENTRYEOF

    cat > "${MNT_EFI}/loader/entries/ironkata-slot-b.conf" << ENTRYEOF
title   IronKata ${VERSION} [slot-b]
linux   /ironkata/vmlinuz
initrd  /ironkata/initrd
options ${BASE_OPTS} ironkata.slot=b
ENTRYEOF

    cat > "${MNT_EFI}/loader/entries/ironkata-dev.conf" << ENTRYEOF
title   IronKata ${VERSION} — DEV MODE (no mTLS)
linux   /ironkata/vmlinuz
initrd  /ironkata/initrd
options ${BASE_OPTS} ironkata.dev=1 panic=60
ENTRYEOF

    echo "  systemd-boot: loader entries written (slot-a, slot-b, dev)"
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
# IronKata ${VERSION} (${GIT_SHA}) — GRUB BIOS fallback menu
serial --speed=115200 --unit=0 --word=8 --parity=no --stop=1
terminal_input  serial console
terminal_output serial console
set default=0
set timeout=3

menuentry "IronKata ${VERSION} [slot-a] (${GIT_SHA})" {
    linux  /boot/vmlinuz ${BASE_OPTS} ironkata.slot=a
    initrd /boot/ironkata.initrd
}
menuentry "IronKata ${VERSION} [slot-b]" {
    linux  /boot/vmlinuz ${BASE_OPTS} ironkata.slot=b
    initrd /boot/ironkata.initrd
}
menuentry "IronKata ${VERSION} — DEV MODE" {
    linux  /boot/vmlinuz ${BASE_OPTS} ironkata.dev=1 panic=60
    initrd /boot/ironkata.initrd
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
echo "    STATE  : ext4, label IRONKATA_STATE"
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
