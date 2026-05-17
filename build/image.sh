#!/bin/sh
# Katana OS — Disk image assembly
# Usage: ./image.sh <build_dir> <output_dir> <squashfs_path> <kernel_path>
set -euo pipefail

BUILD_DIR="${1:?Usage: image.sh <build_dir> <output_dir> <squashfs_path> <kernel_path>}"
OUTPUT_DIR="${2:?}"
SQUASHFS="${3:?}"
KERNEL="${4:?}"
IMAGE="${OUTPUT_DIR}/katana.img"

echo "==> Assembling disk image..."

mkdir -p "${OUTPUT_DIR}"

# ── Step A: Create empty disk image (2 GiB) ─────────────────────────────────

truncate -s 2G "${IMAGE}"

# ── Step B: Partition with sgdisk ────────────────────────────────────────────

# 2>/dev/null suppresses "kernel is still using the old partition table" — sgdisk always
# tries BLKRRPART ioctl; on a raw image file (not a block device) it always fails.
# set -e still catches non-zero exit from sgdisk itself.
sgdisk --zap-all "${IMAGE}" 2>/dev/null

# Partition 1: EFI System Partition, 256 MiB
sgdisk --new=1:2048:+256M --typecode=1:EF00 --change-name=1:"EFI" "${IMAGE}" 2>/dev/null

# Partition 2: Katana root (squashfs + dm-verity), 1 GiB
sgdisk --new=2:0:+1G --typecode=2:8300 --change-name=2:"katana-root" "${IMAGE}" 2>/dev/null

# Partition 3: Katana data (/var/lib/katana), remaining space
sgdisk --new=3:0:0 --typecode=3:8300 --change-name=3:"katana-data" "${IMAGE}" 2>/dev/null

sgdisk --print "${IMAGE}"

# ── Step C: Setup loop device ────────────────────────────────────────────────

LOOP_DEV=""
LOOP_CLEANUP() {
    if [ -n "${LOOP_DEV}" ]; then
        umount "${BUILD_DIR}/mnt/esp" 2>/dev/null || true
        umount "${BUILD_DIR}/mnt/data" 2>/dev/null || true
        losetup -d "${LOOP_DEV}" 2>/dev/null || true
    fi
    rm -rf "${BUILD_DIR}/mnt"
}
trap LOOP_CLEANUP EXIT

LOOP_DEV="$(losetup --find --show --partscan "${IMAGE}")"
echo "==> Loop device: ${LOOP_DEV}"

# Force the kernel to re-read the partition table now that the loop device is attached.
# partx -u is the most reliable method for loop devices; partprobe is a belt-and-suspenders fallback.
partx -u "${LOOP_DEV}" 2>/dev/null || partprobe "${LOOP_DEV}" 2>/dev/null || true
sleep 1

PART1="${LOOP_DEV}p1"
PART2="${LOOP_DEV}p2"
PART3="${LOOP_DEV}p3"

# ── Step D: Format EFI partition ─────────────────────────────────────────────

mkfs.fat -F32 -n EFI "${PART1}"

# ── Step E: Mount EFI partition and install boot files ───────────────────────

mkdir -p "${BUILD_DIR}/mnt/esp"
mount "${PART1}" "${BUILD_DIR}/mnt/esp"

# Install systemd-boot (if available).
if command -v bootctl >/dev/null 2>&1; then
    bootctl install --esp-path="${BUILD_DIR}/mnt/esp" --no-variables 2>/dev/null || true
fi

# Create boot directories.
mkdir -p "${BUILD_DIR}/mnt/esp/EFI/katana"
mkdir -p "${BUILD_DIR}/mnt/esp/loader/entries"

# Copy kernel.
cp "${KERNEL}" "${BUILD_DIR}/mnt/esp/EFI/katana/vmlinuz"

# ── Step F: Setup dm-verity on partition 2 ───────────────────────────────────

ROOTHASH=""

# Write squashfs to partition 2.
dd if="${SQUASHFS}" of="${PART2}" bs=1M status=progress conv=notrunc

if command -v veritysetup >/dev/null 2>&1; then
    echo "==> Setting up dm-verity..."
    HASH_FILE="${BUILD_DIR}/rootfs.hash"

    # veritysetup format writes the hash tree after the data on the same device
    # or to a separate file. We use inline hash for simplicity.
    veritysetup format "${PART2}" "${HASH_FILE}" > "${BUILD_DIR}/verity-output.txt" 2>&1 || true

    ROOTHASH="$(grep 'Root hash:' "${BUILD_DIR}/verity-output.txt" 2>/dev/null | awk '{print $NF}' || echo "")"

    if [ -z "${ROOTHASH}" ]; then
        echo "WARN: dm-verity setup did not produce a root hash (running without verity)" >&2
        ROOTHASH="none"
    else
        echo "==> dm-verity root hash: ${ROOTHASH}"
    fi
else
    echo "WARN: veritysetup not found, skipping dm-verity" >&2
    ROOTHASH="none"
fi

# ── Step G: Write boot entry ────────────────────────────────────────────────

# Loader config.
cat > "${BUILD_DIR}/mnt/esp/loader/loader.conf" << 'LCONF'
default katana.conf
timeout 3
console-mode max
LCONF

# Boot entry.
cat > "${BUILD_DIR}/mnt/esp/loader/entries/katana.conf" << ENTRY
title   Katana
linux   /EFI/katana/vmlinuz
options root=/dev/sda2 ro quiet console=ttyS0 console=hvc0 katana.verity=${ROOTHASH}
ENTRY

# ── Step H: Format partition 3 as ext4 (data) ───────────────────────────────

mkfs.ext4 -F -L katana-data -q "${PART3}"

# ── Step I: Unmount ──────────────────────────────────────────────────────────

umount "${BUILD_DIR}/mnt/esp"

# ── Step J: Finalize — copy squashfs and compute checksums ───────────────────

cp "${SQUASHFS}" "${OUTPUT_DIR}/rootfs.squashfs"

sha256sum "${IMAGE}" | awk '{print $1}' > "${IMAGE}.sha256"
echo "==> Image SHA256: $(cat "${IMAGE}.sha256")"

# Update build-info.json with verity root hash.
if [ -f "${BUILD_DIR}/build-info.json" ]; then
    sed -i "s/computed-after-verity-setup/${ROOTHASH}/" "${BUILD_DIR}/build-info.json"
    cp "${BUILD_DIR}/build-info.json" "${OUTPUT_DIR}/build-info.json"
fi

echo "==> Disk image complete: ${IMAGE} ($(du -h "${IMAGE}" | awk '{print $1}'))"
