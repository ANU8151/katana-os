#!/usr/bin/env bash
# Create a NEW disposable QEMU TPM. Never touch a host TPM or reuse an owner.
set -euo pipefail
umask 077
if [[ $# != 2 || $1 == --help ]]; then
    echo "Usage: $0 NEW_DIRECTORY APPROVED_PCR7_SHA256.bin" >&2
    exit 2
fi
[[ -f $2 && $(stat -c %s "$2") == 32 ]] || { echo "An approved 32-byte binary PCR 7 measurement is required" >&2; exit 1; }
for tool in swtpm tpm2_startup tpm2_shutdown tpm2_createprimary tpm2_createek tpm2_createak \
    tpm2_createpolicy tpm2_create tpm2_load tpm2_evictcontrol tpm2_flushcontext tpm2_readpublic; do
    command -v "$tool" >/dev/null || { echo "Missing QEMU enrollment tool: $tool" >&2; exit 1; }
done
pcr=$(realpath "$2")
mkdir -- "$1"
dir=$(realpath "$1")
mkdir "$dir/vtpm" "$dir/public"
work=$(mktemp -d /tmp/katana-enroll.XXXXXXXX)
pid=
cleanup() {
    if [[ -n $pid ]]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf -- "$work"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
cd "$work"
swtpm socket --tpm2 --tpmstate "dir=$dir/vtpm" --flags not-need-init \
    --ctrl "type=unixio,path=$work/tpm.sock.ctrl" \
    --server "type=unixio,path=$work/tpm.sock" >"$work/swtpm.log" 2>&1 &
pid=$!
for ((attempt=0;attempt<50;attempt++)); do
    [[ ! -S tpm.sock ]] || break
    kill -0 "$pid" || exit 1
    sleep 0.1
done
[[ -S tpm.sock ]] || { echo "swtpm enrollment socket unavailable" >&2; exit 1; }

# Set the transport explicitly for every command, even on hosts with /dev/tpm0.
tpm() {
    local program=$1
    shift
    "tpm2_$program" -T "swtpm:path=$work/tpm.sock" "$@"
}
tpm startup -c
tpm createek -Q -G rsa -c ek.ctx
tpm createak -Q -C ek.ctx -G rsa -g sha256 -s rsassa -c ak.ctx -u ak.pub -f pem -n ak.name
tpm flushcontext -t
tpm evictcontrol -Q -C o -c ak.ctx 0x81000011
tpm flushcontext -t
tpm readpublic -Q -c 0x81000011 -f pem -o ak.pem
cmp ak.pub ak.pem
printf '{"ak_public_sha256":"sha256:%s","ak_name_sha256":"sha256:%s"}\n' \
    "$(sha256sum ak.pub | cut -d' ' -f1)" "$(sha256sum ak.name | cut -d' ' -f1)" > "$dir/public/ak-registry.json"

# Build the trial policy from the approved guest measurement, never the
# freshly started simulator's unmeasured PCR. The secret travels only by pipe.
handle=0x81000020
tpm createpolicy -Q --policy-pcr -l sha256:7 -f "$pcr" -L "$dir/public/policy.bin"
tpm createprimary -Q -C o -c parent.ctx
head -c 32 /dev/urandom | tpm create -Q -C parent.ctx -i - -a 'fixedtpm|fixedparent' \
    -L "$dir/public/policy.bin" -u state.pub -r state.priv
tpm flushcontext -t
tpm load -Q -C parent.ctx -u state.pub -r state.priv -c state.ctx
tpm evictcontrol -Q -C o -c state.ctx "$handle"
tpm flushcontext -t
tpm readpublic -Q -c "$handle" -f tss -o public.bin
cmp -n 32 -i 12:0 public.bin "$dir/public/policy.bin"
tpm shutdown -c
kill "$pid"
wait "$pid" || true
pid=
printf '%s\n' "$handle" > "$dir/public/handle"
printf 'export TPM_DIR=%q\nexport KATANA_TPM_SEAL_HANDLE=%q\nexport KATANA_TPM_SEAL_POLICY_FILE=%q\nexport KATANA_TPM_AK_REGISTRY=%q\n' \
    "$dir/vtpm" "$handle" "$dir/public/policy.bin" "$dir/public/ak-registry.json"
