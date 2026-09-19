#!/bin/sh
# Katana OS — Extract pre-built Kata guest artifacts from kata-static.tar.zst
#
# Replaces the old from-source build (Linux 6.1.62 + kata-agent compilation).
# runtime-rs ships its own Dragonball-experimental kernel and guest initrd.
#
# Usage: ./build.sh <build_dir>
set -euo pipefail

BUILD_DIR="${1:?Usage: build.sh <build_dir>}"
KATA_TAR="${BUILD_DIR}/external/kata-static.tar.zst"
KATANA_IMAGE_VARIANT="${KATANA_IMAGE_VARIANT:-production}"

echo "==> Extracting Kata guest artifacts (runtime-rs)..."

if ! command -v zstd >/dev/null 2>&1; then
    echo "ERROR: zstd is required to unpack ${KATA_TAR}" >&2
    exit 1
fi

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
    touch "${BUILD_DIR}/external/kata-image.img"
    touch "${BUILD_DIR}/external/kata-root-hash.txt"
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
cp -f "${KATA_EXTRACT}/opt/kata/runtime-rs/bin/containerd-shim-kata-v2" \
    "${BUILD_DIR}/external/containerd-shim-kata-v2"
cp -Lf "${KATA_EXTRACT}/opt/kata/share/kata-containers/vmlinux-dragonball-experimental.container" \
    "${BUILD_DIR}/external/kata-vmlinux.bin"
cp -Lf "${KATA_EXTRACT}/opt/kata/share/kata-containers/kata-containers-initrd.img" \
    "${BUILD_DIR}/external/kata-initrd.img"
cp -Lf "${KATA_EXTRACT}/opt/kata/share/kata-containers/kata-containers.img" \
    "${BUILD_DIR}/external/kata-image.img"
cp -f "${KATA_EXTRACT}/opt/kata/share/kata-containers/root_hash_base.txt" \
    "${BUILD_DIR}/external/kata-root-hash.txt"
cp -f "${KATA_EXTRACT}/opt/kata/share/defaults/kata-containers/runtime-rs/configuration-dragonball.toml" \
    "${BUILD_DIR}/external/configuration-dragonball.toml"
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
chmod 0755 "${BUILD_DIR}/external/containerd-shim-kata-v2" 2>/dev/null || true

for artifact in containerd-shim-kata-v2 kata-vmlinux.bin kata-initrd.img kata-image.img kata-root-hash.txt configuration-dragonball.toml; do
    if [ ! -s "${BUILD_DIR}/external/${artifact}" ]; then
        echo "ERROR: ${artifact} was not found in ${KATA_TAR}" >&2
        exit 1
    fi
done

echo "==> Kata guest artifacts (runtime-rs):"
echo "    shim:   ${BUILD_DIR}/external/containerd-shim-kata-v2 ($(du -h "${BUILD_DIR}/external/containerd-shim-kata-v2" | awk '{print $1}'), static-pie)"
echo "    kernel: ${BUILD_DIR}/external/kata-vmlinux.bin ($(du -h "${BUILD_DIR}/external/kata-vmlinux.bin" | awk '{print $1}'))"
echo "    initrd: ${BUILD_DIR}/external/kata-initrd.img ($(du -h "${BUILD_DIR}/external/kata-initrd.img" | awk '{print $1}'))"
echo "    image:  ${BUILD_DIR}/external/kata-image.img ($(du -h "${BUILD_DIR}/external/kata-image.img" | awk '{print $1}'), dm-verity)"
