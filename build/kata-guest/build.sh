#!/bin/sh
# Katana OS — Extract pre-built Kata guest artifacts from kata-static.tar.zst
#
# Replaces the old from-source build (Linux 6.1.62 + kata-agent compilation).
# runtime-rs ships its own Dragonball-experimental kernel and Alpine initrd.
#
# Usage: ./build.sh <build_dir>
set -euo pipefail

BUILD_DIR="${1:?Usage: build.sh <build_dir>}"
KATA_TAR="${BUILD_DIR}/external/kata-static.tar.zst"
KATANA_IMAGE_VARIANT="${KATANA_IMAGE_VARIANT:-production}"

echo "==> Extracting Kata guest artifacts (runtime-rs)..."

if [ ! -f "${KATA_TAR}" ]; then
    if [ "${KATANA_IMAGE_VARIANT}" = "production" ]; then
        echo "ERROR: kata-static archive not found at ${KATA_TAR}" >&2
        echo "       Production builds must run make -C build fetch-external first." >&2
        exit 1
    fi
    echo "WARN: kata-static archive not found at ${KATA_TAR}" >&2
    echo "WARN: Creating debug/dev placeholder artifacts — workloads will not start" >&2
    touch "${BUILD_DIR}/external/kata-vmlinux.bin"
    touch "${BUILD_DIR}/external/kata-initrd.img"
    exit 0
fi

KATA_EXTRACT="$(mktemp -d "/tmp/katana-kata-extract.XXXXXX")"
trap 'rm -rf "${KATA_EXTRACT}"' EXIT INT TERM

tar -I zstd -xf "${KATA_TAR}" -C "${KATA_EXTRACT}"

# Publish to the paths that iso.sh / rootfs.sh expect.
rm -f "${BUILD_DIR}/external/cloud-hypervisor" \
    "${BUILD_DIR}/external/qemu-system-x86_64" \
    "${BUILD_DIR}/external/firecracker" \
    "${BUILD_DIR}/external/dragonball"
find "${KATA_EXTRACT}/opt/kata" -type f -name containerd-shim-kata-v2 \
    | head -1 | xargs -r -I{} cp -f {} "${BUILD_DIR}/external/containerd-shim-kata-v2"
find "${KATA_EXTRACT}/opt/kata" -type f -name kata-runtime \
    | head -1 | xargs -r -I{} cp -f {} "${BUILD_DIR}/external/kata-runtime"
find "${KATA_EXTRACT}/opt/kata/share/kata-containers" -type f \
    \( -name 'vmlinux*dragonball*' -o -name 'vmlinux.container' -o -name 'vmlinux*' \) \
    | head -1 | xargs -r -I{} cp -f {} "${BUILD_DIR}/external/kata-vmlinux.bin"
find "${KATA_EXTRACT}/opt/kata/share/kata-containers" -type f \
    \( -name 'kata-*.initrd' -o -name 'kata-containers-initrd.img' -o -name '*initrd*.img' \) \
    | head -1 | xargs -r -I{} cp -f {} "${BUILD_DIR}/external/kata-initrd.img"
if [ -s "${BUILD_DIR}/external/kata-vmlinux.bin" ]; then
    before="$(du -h "${BUILD_DIR}/external/kata-vmlinux.bin" | awk '{print $1}')"
    if command -v x86_64-linux-musl-strip >/dev/null 2>&1; then
        x86_64-linux-musl-strip -g "${BUILD_DIR}/external/kata-vmlinux.bin" 2>/dev/null || true
    elif command -v strip >/dev/null 2>&1; then
        strip -g "${BUILD_DIR}/external/kata-vmlinux.bin" 2>/dev/null || true
    elif command -v objcopy >/dev/null 2>&1; then
        objcopy --strip-debug "${BUILD_DIR}/external/kata-vmlinux.bin" 2>/dev/null || true
    else
        echo "WARN: no strip/objcopy found; Kata guest kernel remains unstripped" >&2
    fi
    after="$(du -h "${BUILD_DIR}/external/kata-vmlinux.bin" | awk '{print $1}')"
    echo "    stripped kernel debug symbols: ${before} -> ${after}"
fi
chmod 0755 "${BUILD_DIR}/external/containerd-shim-kata-v2" \
    "${BUILD_DIR}/external/kata-runtime" 2>/dev/null || true

for artifact in containerd-shim-kata-v2 kata-runtime kata-vmlinux.bin kata-initrd.img; do
    if [ ! -s "${BUILD_DIR}/external/${artifact}" ]; then
        echo "ERROR: ${artifact} was not found in ${KATA_TAR}" >&2
        exit 1
    fi
done

echo "==> Kata guest artifacts (runtime-rs):"
echo "    shim:   ${BUILD_DIR}/external/containerd-shim-kata-v2 ($(du -h "${BUILD_DIR}/external/containerd-shim-kata-v2" | awk '{print $1}'), static-pie)"
echo "    runtime:${BUILD_DIR}/external/kata-runtime ($(du -h "${BUILD_DIR}/external/kata-runtime" | awk '{print $1}'))"
echo "    kernel: ${BUILD_DIR}/external/kata-vmlinux.bin ($(du -h "${BUILD_DIR}/external/kata-vmlinux.bin" | awk '{print $1}'))"
echo "    initrd: ${BUILD_DIR}/external/kata-initrd.img ($(du -h "${BUILD_DIR}/external/kata-initrd.img" | awk '{print $1}'))"
