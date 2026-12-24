#!/bin/sh
# Rebuild the matching Dragonball guest kernel with boot-time dm-verity.
set -eu

script_dir="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
build_dir="${1:?Usage: build-kernel.sh <build_dir>}"
. "${script_dir}/versions.env"
kernel_version=${KATA_GUEST_KERNEL_VERSION}
kata_revision=${KATA_REVISION}
kernel_sha256=490a7aedf1b355c565d3a6c05333ccccb5da82064eca46b590448a7099d7d651
mkdir -p "${build_dir}/kata-guest"
cache_dir="$(CDPATH= cd -- "${build_dir}/kata-guest" && pwd)"
work_dir="${cache_dir}/${kernel_version}-${kata_revision}"
mkdir -p "${work_dir}"
kernel_dir="${work_dir}/linux"
output="${work_dir}/vmlinux-verified"
recipe_digest="$(cat "${script_dir}/build-kernel.sh" "${script_dir}/versions.env" | sha256sum | cut -d ' ' -f 1)"

if [ -s "${output}" ] && [ "$(cat "${output}.recipe" 2>/dev/null || true)" = "${recipe_digest}" ] &&
    sh "${script_dir}/check-kernel.sh" "${output}"; then
    cp "${output}" "${cache_dir}/../external/kata-vmlinux.bin"
    exit 0
fi

fetch_archive() (
    url="$1"
    archive="$2"
    digest="$3"
    if [ ! -s "${archive}" ]; then
        download="$(mktemp "${archive}.XXXXXX")"
        trap 'rm -f "${download}"' EXIT INT TERM
        curl -fsSL --retry 2 "${url}" -o "${download}"
        printf '%s  %s\n' "${digest}" "${download}" | sha256sum -c - >&2
        mv "${download}" "${archive}"
    else
        printf '%s  %s\n' "${digest}" "${archive}" | sha256sum -c - >&2
    fi
)

if [ ! -d "${kernel_dir}" ]; then
    linux_archive="linux-${kernel_version}.tar.xz"
    kata_archive="kata-containers-${kata_revision}.tar.gz"
    fetch_archive "https://cdn.kernel.org/pub/linux/kernel/v6.x/${linux_archive}" \
        "${cache_dir}/${linux_archive}" "${kernel_sha256}"
    fetch_archive "https://codeload.github.com/kata-containers/kata-containers/tar.gz/${kata_revision}" \
        "${cache_dir}/${kata_archive}" "${KATA_SOURCE_SHA256}"
    staging="$(mktemp -d "${work_dir}/setup.XXXXXX")"
    trap 'rm -rf "${staging}"' EXIT INT TERM
    mkdir "${staging}/kata"
    tar -xf "${cache_dir}/${kata_archive}" -C "${staging}/kata" --strip-components=1
    test "$(cat "${staging}/kata/VERSION")" = "${KATA_VERSION}"
    test "$(cat "${staging}/kata/tools/packaging/kernel/kata_config_version")" = "${KATA_GUEST_KERNEL_CONFIG}"
    (
        cd "${staging}"
        ln -s "${cache_dir}/${linux_archive}" "${linux_archive}"
        printf '%s  %s\n' "${kernel_sha256}" "${linux_archive}" > "${linux_archive}.sha256"
        "${staging}/kata/tools/packaging/kernel/build-kernel.sh" \
            -a x86_64 -e -t dragonball -v "${kernel_version}" -k "${staging}/source" setup
    )
    mv "${staging}/source" "${kernel_dir}"
fi

echo "==> Building Linux ${kernel_version} for Dragonball with early dm-verity"
"${kernel_dir}/scripts/config" --file "${kernel_dir}/.config" \
    --enable BLK_DEV_DM --enable DM_VERITY --enable DM_INIT --enable IKCONFIG
make -C "${kernel_dir}" ARCH=x86_64 olddefconfig
for option in BLK_DEV_DM DM_VERITY DM_INIT; do
    grep -qx "CONFIG_${option}=y" "${kernel_dir}/.config" || {
        echo "ERROR: CONFIG_${option} must be built into the Dragonball guest kernel" >&2
        exit 1
    }
done
make -C "${kernel_dir}" -j "${KATA_GUEST_KERNEL_JOBS:-$(nproc)}" ARCH=x86_64 \
    KBUILD_BUILD_TIMESTAMP="Fri Dec 18 16:44:04 UTC 2026" \
    KBUILD_BUILD_USER=kata KBUILD_BUILD_HOST=katana KBUILD_BUILD_VERSION=1 vmlinux
stripped="$(mktemp "${work_dir}/vmlinux.XXXXXX")"
strip --strip-debug -o "${stripped}" "${kernel_dir}/vmlinux"
sh "${script_dir}/check-kernel.sh" "${stripped}"
chmod 0644 "${stripped}"
mv "${stripped}" "${output}"
printf '%s\n' "${recipe_digest}" > "${output}.recipe"
cp "${output}" "${cache_dir}/../external/kata-vmlinux.bin"
