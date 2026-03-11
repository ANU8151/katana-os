#!/bin/sh
# IronKata OS — Extract pre-built Kata guest artifacts from kata-static.tar.zst
#
# Replaces the old from-source build (Linux 6.1.62 + kata-agent compilation).
# runtime-rs ships its own Dragonball-experimental kernel and Alpine initrd.
#
# Usage: ./build.sh <build_dir>
set -euo pipefail

BUILD_DIR="${1:?Usage: build.sh <build_dir>}"
KATA_TAR="${BUILD_DIR}/external/kata-static.tar.zst"

KERNEL_NAME="vmlinux-6.12.47-181-dragonball-experimental"
INITRD_NAME="kata-alpine-3.22.initrd"

echo "==> Extracting Kata guest artifacts (runtime-rs)..."

if [ ! -f "${KATA_TAR}" ]; then
    echo "WARN: kata-static.tar.zst not found at ${KATA_TAR}" >&2
    echo "WARN: Creating placeholder artifacts — workloads will not start" >&2
    touch "${BUILD_DIR}/external/kata-vmlinux.bin"
    touch "${BUILD_DIR}/external/kata-initrd.img"
    exit 0
fi

mkdir -p "${BUILD_DIR}/external/opt"

# Single-pass extraction of all three artifacts.
zstdcat "${KATA_TAR}" | tar -x \
    "./opt/kata/runtime-rs/bin/containerd-shim-kata-v2" \
    "./opt/kata/share/kata-containers/${KERNEL_NAME}" \
    "./opt/kata/share/kata-containers/${INITRD_NAME}" \
    -C "${BUILD_DIR}/external/" 2>/dev/null

# Publish to the paths that iso.sh / rootfs.sh expect.
cp "${BUILD_DIR}/external/opt/kata/runtime-rs/bin/containerd-shim-kata-v2" \
   "${BUILD_DIR}/external/containerd-shim-kata-v2"
cp "${BUILD_DIR}/external/opt/kata/share/kata-containers/${KERNEL_NAME}" \
   "${BUILD_DIR}/external/kata-vmlinux.bin"
cp "${BUILD_DIR}/external/opt/kata/share/kata-containers/${INITRD_NAME}" \
   "${BUILD_DIR}/external/kata-initrd.img"

echo "==> Kata guest artifacts (runtime-rs):"
echo "    shim:   ${BUILD_DIR}/external/containerd-shim-kata-v2 ($(du -h "${BUILD_DIR}/external/containerd-shim-kata-v2" | awk '{print $1}'), static-pie)"
echo "    kernel: ${BUILD_DIR}/external/kata-vmlinux.bin ($(du -h "${BUILD_DIR}/external/kata-vmlinux.bin" | awk '{print $1}'), dragonball-experimental ${KERNEL_NAME#vmlinux-})"
echo "    initrd: ${BUILD_DIR}/external/kata-initrd.img ($(du -h "${BUILD_DIR}/external/kata-initrd.img" | awk '{print $1}'), alpine ${INITRD_NAME#kata-alpine-})"
