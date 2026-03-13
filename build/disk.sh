#!/bin/sh
# disk.sh — Create a production GPT disk image with A/B slots for IronKata OS
#
# Partition layout:
#   Part 1 (EFI,  100 MiB, FAT32)  — GRUB EFI + UKI (BOOTX64.EFI)
#   Part 2 (slot-a, squashfs+pad)  — active rootfs squashfs (slot A)
#   Part 3 (slot-b, same size)     — upgrade target (initially zeroed)
#   Part 4 (META, 1 MiB, raw)      — active_slot env for GRUB
#   Part 5 (STATE, remaining ext4) — /var/lib/ironkata persistent data
#
# Usage:
#   ./disk.sh <build_dir> <output_dir>
#
# Requirements:
#   - sgdisk   (gdisk / gptfdisk package)
#   - mkfs.fat / mkfs.vfat  (dosfstools)
#   - mkfs.ext4             (e2fsprogs)
#   - grub-install          (grub-pc-bin + grub-efi-amd64-bin)
#   - mtools                (mcopy / mmd — for FAT manipulation without root)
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

# ── Install GRUB (EFI + BIOS) ─────────────────────────────────────────────────

MNT_EFI="$(mktemp -d)"
mount "${EFI_DEV}" "${MNT_EFI}"

cleanup_all() {
    sync 2>/dev/null || true
    umount "${MNT_EFI}" 2>/dev/null || true
    losetup -d "${LOOP}" 2>/dev/null || true
}
trap cleanup_all EXIT

mkdir -p "${MNT_EFI}/EFI/BOOT" "${MNT_EFI}/boot/grub"

# Copy UKI if available.
if [ -f "${UKI}" ]; then
    cp "${UKI}" "${MNT_EFI}/EFI/BOOT/BOOTX64.EFI"
    echo "  EFI: UKI installed as BOOTX64.EFI"
fi

# Copy kernel and initrd into EFI partition for GRUB BIOS fallback.
cp "${KERNEL}" "${MNT_EFI}/boot/vmlinuz"
cp "${INITRD}"  "${MNT_EFI}/boot/ironkata.initrd"

# Determine squashfs device path for the running disk.
# On real hardware slot-A will be partition 2; we embed the partition PARTUUID
# approach but fall back to the label.  At boot time ironkata.squashfs=
# can be overridden from cmdline.
SLOT_A_PARTUUID="$(sgdisk -i 2 "${DISK}" 2>/dev/null | grep "Partition unique GUID" | awk '{print tolower($NF)}' || true)"
SQUASHFS_PARAM="ironkata.squashfs=PARTLABEL=IRONKATA-A"

# Write GRUB config into EFI partition.
GIT_SHA="$(git -C "$(dirname "${BUILD_DIR}")" rev-parse --short HEAD 2>/dev/null || echo "dev")"
VERSION="$(grep '^version' "$(dirname "${BUILD_DIR}")/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/' 2>/dev/null || echo "0.1.0")"

VERITY_PARAM=""
VERITY_INFO="${SQUASHFS}.verity.info"
if [ -f "${VERITY_INFO}" ]; then
    ROOT_HASH="$(grep "Root hash:" "${VERITY_INFO}" | awk '{print $NF}')"
    if [ -n "${ROOT_HASH}" ]; then
        VERITY_PARAM=" ironkata.verity_root=${ROOT_HASH}"
    fi
fi

BASE_CMDLINE="console=tty0 console=ttyS0,115200 ${SQUASHFS_PARAM} ironkata.state=PARTLABEL=IRONKATA-STATE${VERITY_PARAM}"

cat > "${MNT_EFI}/boot/grub/grub.cfg" << GRUBCFG
# IronKata ${VERSION} (${GIT_SHA}) — GPT disk boot menu
serial --speed=115200 --unit=0 --word=8 --parity=no --stop=1
terminal_input  serial console
terminal_output serial console

set default=0
set timeout=3

# Load active_slot from META partition env block.
if [ -f (\$root)/boot/grub/grubenv ]; then
  load_env active_slot
fi
if [ -z "\${active_slot}" ]; then
  set active_slot=a
fi

menuentry "IronKata ${VERSION} [slot-\${active_slot}] (${GIT_SHA})" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata ironkata.slot=\${active_slot} panic=10 loglevel=7
    initrd /boot/ironkata.initrd
}

menuentry "IronKata ${VERSION} slot-a" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata ironkata.slot=a panic=10 loglevel=7
    initrd /boot/ironkata.initrd
}

menuentry "IronKata ${VERSION} slot-b" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata ironkata.slot=b panic=10 loglevel=7
    initrd /boot/ironkata.initrd
}

menuentry "IronKata ${VERSION} — DEV MODE (no mTLS, plain gRPC)" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata ironkata.dev=1 panic=60 loglevel=7
    initrd /boot/ironkata.initrd
}
GRUBCFG

# Install GRUB EFI image (grub-efi-amd64-bin required).
if command -v grub-install >/dev/null 2>&1; then
    grub-install \
        --target=x86_64-efi \
        --efi-directory="${MNT_EFI}" \
        --boot-directory="${MNT_EFI}/boot" \
        --removable \
        --no-nvram \
        2>/dev/null \
        && echo "  GRUB EFI installed" \
        || echo "  WARN: grub-install EFI failed — UKI is the only EFI boot path"

    # Install GRUB BIOS (MBR) into the disk image.
    grub-install \
        --target=i386-pc \
        --boot-directory="${MNT_EFI}/boot" \
        "${DISK}" \
        2>/dev/null \
        && echo "  GRUB BIOS (MBR) installed" \
        || echo "  WARN: grub-install BIOS failed — EFI only"
else
    echo "  WARN: grub-install not found — disk image will only boot via UKI" >&2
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
