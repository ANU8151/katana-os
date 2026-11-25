#!/bin/sh
# The boot image is mounted through dm-mod.create before userspace runs.
set -eu

kernel="${1:?Usage: check-kernel.sh <Dragonball vmlinux>}"
if [ ! -s "${kernel}" ] || ! nm --defined-only --format=posix "${kernel}" | awk '
        $1 == "dm_init" { dm = 1 }
        $1 == "verity_ctr" { verity = 1 }
        $1 == "dm_init_init" { early_init = 1 }
        END { exit !(dm && verity && early_init) }
    '; then
    echo "ERROR: Dragonball guest kernel ${kernel} must have built-in CONFIG_BLK_DEV_DM, CONFIG_DM_VERITY and CONFIG_DM_INIT." >&2
    exit 1
fi
