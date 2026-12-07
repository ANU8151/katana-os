#!/bin/sh
set -eu

tracked="$(
    git ls-files \
        'build/_build/*' \
        'build/_build-current/*' \
        'build/_factory/*' \
        'build/dist/*' \
        'build/dist-current/*' \
        'build/iso_root/*' \
        'build/squashfs-root/*' \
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

if [ "${REQUIRE_CLEAN_RELEASE_PROVENANCE:-0}" = "1" ]; then
    dirty="$(
        git status --short -- \
            build/_build \
            build/_build-current \
            build/_factory \
            build/dist \
            build/dist-current \
            build/iso_root \
            build/squashfs-root \
            build/rootfs.squashfs \
            'build/*.deb' \
            'build/*.log' \
            'build/linux-*' \
            'build/katana-*.iso' \
            2>/dev/null || true
    )"
    if [ -n "${dirty}" ]; then
        echo "ERROR: release provenance requires a clean generated-artifact tree:" >&2
        printf '%s\n' "${dirty}" >&2
        echo "Use a clean checkout or remove local build outputs before publishing." >&2
        exit 1
    fi
fi

echo "artifact hygiene check passed"
