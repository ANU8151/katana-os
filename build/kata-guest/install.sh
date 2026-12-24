#!/bin/sh
# Use the same verified, pre-extracted assets in both OS image builders.
set -eu

script_dir="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
. "${script_dir}/versions.env"
external="${1:?Usage: install.sh <build_dir> <rootfs> <debug> <log_level>}/external"
root="${2:?}"
debug="${3:?}"
level="${4:?}"

shim=containerd-shim-kata-v2
guest=/usr/share/kata-containers
kernel=vmlinux-dragonball-experimental.container
config="${root}/etc/kata-containers"
if [ "$(cat "${external}/kata-static.version" 2>/dev/null || true)" != "${KATA_VERSION}" ]; then
    echo "ERROR: run make -C build fetch-external for Kata ${KATA_VERSION}" >&2
    exit 1
fi
# A static shim needs no host libraries. Never fall back to the Go shim or
# extract the release archive again at rootfs assembly time.
(cd "${external}" && sha256sum -c "${script_dir}/static.sha256")
sh "${script_dir}/check-kernel.sh" "${external}/kata-vmlinux.bin"
install -Dm755 "${external}/${shim}" "${root}/usr/bin/${shim}"
install -Dm644 "${external}/kata-vmlinux.bin" "${root}${guest}/${kernel}"
install -m644 "${external}/kata-initrd.img" "${root}${guest}/kata-containers-initrd.img"
install -m644 "${external}/kata-image.img" "${root}${guest}/kata-containers.img"
install -m644 "${external}/kata-root-hash.txt" "${root}${guest}/root_hash_base.txt"
strip --strip-debug "${root}${guest}/${kernel}"

mkdir -p "${config}/runtime-rs"
sh "${script_dir}/../render-kata-runtime-config.sh" \
    "${external}/configuration-dragonball.toml" "${config}/configuration-dragonball.toml" \
    "${guest}/${kernel}" "${guest}/kata-containers.img" \
    "${external}/kata-root-hash.txt" "${debug}" "${level}"
ln -sf configuration-dragonball.toml "${config}/configuration.toml"
ln -sf ../configuration-dragonball.toml "${config}/runtime-rs/configuration.toml"
echo "  bundled: Kata ${KATA_VERSION} runtime-rs + Dragonball guest"
