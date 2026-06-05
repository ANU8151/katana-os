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
