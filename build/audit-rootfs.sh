#!/bin/sh
set -eu

ROOTFS="${1:-_build/rootfs}"
VARIANT="${KATANA_IMAGE_VARIANT:-production}"

if [ ! -d "${ROOTFS}" ]; then
    echo "ERROR: rootfs directory not found: ${ROOTFS}" >&2
    exit 1
fi

if [ "${VARIANT}" != "production" ]; then
    echo "WARN: skipping production rootfs audit for variant=${VARIANT}" >&2
    exit 0
fi

failed=0

kata_config="${ROOTFS}/etc/kata-containers"
kata_guest="${ROOTFS}/usr/share/kata-containers"
if [ ! -x "${ROOTFS}/usr/bin/containerd-shim-kata-v2" ] ||
    [ ! -s "${kata_guest}/vmlinux-dragonball-experimental.container" ] ||
    [ ! -s "${kata_guest}/kata-containers.img" ] ||
    [ ! -s "${kata_guest}/kata-containers-initrd.img" ] ||
    [ ! -s "${kata_guest}/root_hash_base.txt" ] ||
    [ ! -s "${kata_config}/configuration-dragonball.toml" ] ||
    [ "$(readlink "${kata_config}/configuration.toml")" != configuration-dragonball.toml ] ||
    [ "$(readlink "${kata_config}/runtime-rs/configuration.toml")" != ../configuration-dragonball.toml ]; then
    echo "ERROR: incomplete Dragonball runtime or incorrect Kata configuration links" >&2
    failed=1
fi

# Dragonball is embedded in the Rust shim. No standalone VMM, Go runtime
# or additional backend configuration belongs on production media.
if find "${ROOTFS}" \( -type f -o -type l \) \( \
    -name 'qemu-system-*' -o -name 'cloud-hypervisor*' -o -name firecracker -o \
    -name openvmm -o -name dragonball -o -name kata-runtime -o -name kata-ctl -o \
    \( -name 'configuration-*.toml' -path '*/kata-containers/*' ! -name configuration-dragonball.toml \) \
    \) -print | grep -q .; then
    echo "ERROR: unexpected VMM, Kata utility or non-Dragonball configuration in production rootfs" >&2
    failed=1
fi

for forbidden_dir in bin sbin usr/bin usr/sbin usr/local/bin usr/local/sbin; do
    for forbidden_name in sh ash bash busybox; do
        if [ -e "${ROOTFS}/${forbidden_dir}/${forbidden_name}" ]; then
            echo "ERROR: forbidden production entrypoint present: /${forbidden_dir}/${forbidden_name}" >&2
            failed=1
        fi
    done
done

if find "${ROOTFS}" \( -type f -o -type l \) -name 'katanactl*' | grep -q .; then
    echo "ERROR: katanactl is an operator CLI and must not be embedded in production rootfs" >&2
    find "${ROOTFS}" \( -type f -o -type l \) -name 'katanactl*' -print >&2
    failed=1
fi

if find "${ROOTFS}" \( -type f -o -type l \) \( \
    -name '*.sh' -o \
    -name 'udhcpc' -o \
    -name 'ntpd' -o \
    -name 'telnetd' -o \
    -name 'dropbear' -o \
    -name 'sshd' \
    \) | grep -q .; then
    echo "ERROR: forbidden shell/debug helper present in production rootfs" >&2
    find "${ROOTFS}" \( -type f -o -type l \) \( \
        -name '*.sh' -o \
        -name 'udhcpc' -o \
        -name 'ntpd' -o \
        -name 'telnetd' -o \
        -name 'dropbear' -o \
        -name 'sshd' \
        \) -print >&2
    failed=1
fi

if [ "${failed}" -ne 0 ]; then
    exit 1
fi

echo "==> production rootfs audit passed: ${ROOTFS}"
