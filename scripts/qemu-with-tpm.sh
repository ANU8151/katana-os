#!/usr/bin/env bash
# Run a foreground QEMU command with a TPM 2.0 emulator and per-VM NVRAM.
set -euo pipefail

if [[ ${ENABLE_TPM:-1} == 0 ]]; then
    exec "$@"
fi
if ! command -v swtpm >/dev/null 2>&1; then
    echo "WARNING: swtpm is unavailable. Starting QEMU without a TPM 2.0 device." >&2
    exec "$@"
fi

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
state_dir=${TPM_DIR:-"$script_dir/../build/vtpm-state"}
umask 077
mkdir -p -- "$state_dir"
exec 9>"$state_dir/lock"
if ! flock -n 9; then
    echo "ERROR: TPM state already in use: $state_dir" >&2
    exit 1
fi

# Use a short, unique socket path so failed runs cannot collide with new ones.
socket_dir=$(mktemp -d /tmp/katana-swtpm.XXXXXX)
socket=$socket_dir/swtpm.sock
swtpm_pid=
qemu_pid=
cleanup() {
    if [[ -n $qemu_pid ]]; then
        kill "$qemu_pid" 2>/dev/null || true
        wait "$qemu_pid" 2>/dev/null || true
    fi
    if [[ -n $swtpm_pid ]]; then
        kill "$swtpm_pid" 2>/dev/null || true
        wait "$swtpm_pid" 2>/dev/null || true
    fi
    rm -f -- "$socket"
    rmdir -- "$socket_dir"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

swtpm socket --tpmstate "dir=$state_dir" --ctrl "type=unixio,path=$socket" --tpm2 &
swtpm_pid=$!
for ((attempt = 0; attempt < 50; attempt++)); do
    [[ ! -S $socket ]] || break
    kill -0 "$swtpm_pid" 2>/dev/null || break
    sleep 0.1
done
if [[ ! -S $socket ]]; then
    echo "ERROR: swtpm did not open its TPM 2.0 control socket" >&2
    exit 1
fi

# Keep the terminal attached for nographic runs and forward shutdown via cleanup.
exec 3<&0
"$@" -chardev "socket,id=chrtpm,path=$socket" \
    -tpmdev emulator,id=tpm0,chardev=chrtpm -device tpm-tis,tpmdev=tpm0 <&3 3<&- &
qemu_pid=$!
status=0
wait "$qemu_pid" || status=$?
qemu_pid=
exit "$status"
