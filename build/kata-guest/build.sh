#!/bin/sh
# Katana OS — Extract pre-built Kata guest artifacts from kata-static.tar.zst
#
# Preserve the release image and its verity metadata. Rebuild the guest kernel
# from the matching Kata sources when the release kernel lacks early dm-init.
#
# Usage: sh build.sh <build_dir>
set -eu

SCRIPT_DIR="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
. "${SCRIPT_DIR}/versions.env"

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

# The upstream static bundle contains multiple VMMs and runtimes. Only
# unpack the Rust shim, Dragonball config/kernel and the base agent payloads.
printf '%s  %s\n' "${KATA_STATIC_SHA256}" "${KATA_TAR}" | sha256sum -c -
KATA_GUEST="vmlinux-${KATA_GUEST_KERNEL_VERSION}-${KATA_GUEST_KERNEL_CONFIG}-dragonball-experimental"
tar -I zstd -xf "${KATA_TAR}" -C "${KATA_EXTRACT}" \
    ./opt/kata/runtime-rs/bin/containerd-shim-kata-v2 \
    ./opt/kata/share/defaults/kata-containers/runtime-rs/configuration-dragonball.toml \
    ./opt/kata/share/kata-containers/vmlinux-dragonball-experimental.container \
    "./opt/kata/share/kata-containers/${KATA_GUEST}" \
    ./opt/kata/share/kata-containers/kata-containers.img \
    ./opt/kata/share/kata-containers/kata-ubuntu-resolute.image \
    ./opt/kata/share/kata-containers/kata-containers-initrd.img \
    ./opt/kata/share/kata-containers/kata-ubuntu-resolute.initrd \
    ./opt/kata/share/kata-containers/root_hash_base.txt

KATA_SHARE="${KATA_EXTRACT}/opt/kata/share/kata-containers"
KATA_KERNEL="${KATA_SHARE}/vmlinux-dragonball-experimental.container"
if sh "${SCRIPT_DIR}/check-kernel.sh" "${KATA_KERNEL}" 2>/dev/null; then
    cp -L "${KATA_KERNEL}" "${BUILD_DIR}/external/kata-vmlinux.bin"
elif [ "$(readlink "${KATA_KERNEL}")" = "${KATA_GUEST}" ]; then
    sh "${SCRIPT_DIR}/build-kernel.sh" "${BUILD_DIR}"
else
    sh "${SCRIPT_DIR}/check-kernel.sh" "${KATA_KERNEL}"
fi
sh "${SCRIPT_DIR}/check-kernel.sh" "${BUILD_DIR}/external/kata-vmlinux.bin"

# Publish the runtime and matching guest filesystem from the verified release.
cp -f "${KATA_EXTRACT}/opt/kata/runtime-rs/bin/containerd-shim-kata-v2" \
    "${BUILD_DIR}/external/containerd-shim-kata-v2"
cp -Lf "${KATA_EXTRACT}/opt/kata/share/kata-containers/kata-containers-initrd.img" \
    "${BUILD_DIR}/external/kata-initrd.img"
cp -Lf "${KATA_EXTRACT}/opt/kata/share/kata-containers/kata-containers.img" \
    "${BUILD_DIR}/external/kata-image.img"
cp -f "${KATA_EXTRACT}/opt/kata/share/kata-containers/root_hash_base.txt" \
    "${BUILD_DIR}/external/kata-root-hash.txt"
cp -f "${KATA_EXTRACT}/opt/kata/share/defaults/kata-containers/runtime-rs/configuration-dragonball.toml" \
    "${BUILD_DIR}/external/configuration-dragonball.toml"
chmod 0755 "${BUILD_DIR}/external/containerd-shim-kata-v2"

for artifact in containerd-shim-kata-v2 kata-vmlinux.bin kata-initrd.img kata-image.img kata-root-hash.txt configuration-dragonball.toml; do
    if [ ! -s "${BUILD_DIR}/external/${artifact}" ]; then
        echo "ERROR: ${artifact} was not found in ${KATA_TAR}" >&2
        exit 1
    fi
done

shim="${BUILD_DIR}/external/containerd-shim-kata-v2"
case "$("${shim}" --version)" in
    *"io.containerd.kata.v2, version: ${KATA_VERSION}, commit: ${KATA_REVISION}") ;;
    *) echo "ERROR: unexpected Kata runtime-rs shim version or commit" >&2; exit 1 ;;
esac
echo "==> Kata ${KATA_VERSION} guest artifacts (runtime-rs):"
echo "    shim:   ${BUILD_DIR}/external/containerd-shim-kata-v2 ($(du -h "${BUILD_DIR}/external/containerd-shim-kata-v2" | awk '{print $1}'), static-pie)"
echo "    kernel: ${BUILD_DIR}/external/kata-vmlinux.bin ($(du -h "${BUILD_DIR}/external/kata-vmlinux.bin" | awk '{print $1}'))"
echo "    initrd: ${BUILD_DIR}/external/kata-initrd.img ($(du -h "${BUILD_DIR}/external/kata-initrd.img" | awk '{print $1}'))"
echo "    image:  ${BUILD_DIR}/external/kata-image.img ($(du -h "${BUILD_DIR}/external/kata-image.img" | awk '{print $1}'), dm-verity)"
