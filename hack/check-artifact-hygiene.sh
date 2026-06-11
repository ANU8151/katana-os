#!/bin/sh
set -eu

tracked="$(
    git ls-files \
        'build/_build/*' \
        'build/_factory/*' \
        'build/dist/*' \
        'build/*.deb' \
        'build/*.log' \
        'build/linux-*' \
        'build/katana-*.iso' \
        'build/rootfs.squashfs' \
        2>/dev/null || true
)"

if [ -n "${tracked}" ]; then
    echo "ERROR: generated build artifacts are tracked by git:" >&2
    printf '%s\n' "${tracked}" >&2
    exit 1
fi

echo "artifact hygiene check passed"
