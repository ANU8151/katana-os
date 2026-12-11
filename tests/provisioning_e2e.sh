#!/usr/bin/env bash
set -euo pipefail
umask 077

usage() {
    printf '%s\n' \
        "Usage: $0 [--build] [--keep-vm] [--timeout SEC]" \
        "  --build        Rebuild the CLI and both factory ISOs" \
        "  --keep-vm      Leave the disk-boot VM and its run directory available for inspection" \
        "  --timeout SEC  Boot readiness timeout in seconds (default 60)"
}

build_target=katanactl
keep_vm=0
ready_timeout=60
while (($#)); do
    case "$1" in
        --build) build_target=factory-dist; shift ;;
        --keep-vm) keep_vm=1; shift ;;
        --timeout)
            if [[ ! ${2:-} =~ ^[1-9][0-9]{0,8}$ ]]; then
                printf '[FAIL] --timeout requires a positive integer in seconds\n' >&2
                exit 2
            fi
            ready_timeout=$2
            shift 2
            ;;
        -h|--help) usage; exit 0 ;;
        *) printf '[FAIL] Unknown argument %s\n' "$1" >&2; usage >&2; exit 2 ;;
    esac
done

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
dist=$repo/build/dist
cli=$dist/katanactl
run_dir=
qemu_launcher_pid=
pid_file=
serial_log=
qemu_log=
step=
failure=

pass() { printf '[PASS] %s\n' "$step"; }

fail() {
    failure=$1
    exit 1
}

vm_pid() {
    local pid
    [[ -n $pid_file && -s $pid_file ]] || return 1
    pid=$(<"$pid_file")
    # A stale pidfile must never cause signals to be sent to a reused PID.
    [[ $pid =~ ^[1-9][0-9]*$ ]] &&
        grep -Fxzq -- "$pid_file" "/proc/$pid/cmdline" 2>/dev/null &&
        printf '%s\n' "$pid"
}

cleanup() {
    local status=$? pid attempt log
    trap - EXIT
    trap '' INT TERM
    if ((status != 0)); then
        printf '[FAIL] %s (exit %s)\n' "$step" "$status" >&2
        if [[ -n $failure ]]; then
            printf '%s\n' "$failure" >&2
        fi
        if [[ -s $qemu_log ]]; then
            tail -n 20 -- "$qemu_log" >&2 || true
        fi
        if [[ -n $run_dir && $step == "Wait for Maintenance and verify both maintenance endpoints" ]]; then
            for log in bootstrap.log tls.log; do
                if [[ -s $run_dir/$log ]]; then
                    printf '%s\n' "--- last lines of $log ---" >&2
                    tail -n 10 -- "$run_dir/$log" >&2 || true
                fi
            done
        fi
        if [[ -f $serial_log ]]; then
            printf '%s\n' '--- last 60 lines of serial.log ---' >&2
            tail -n 60 -- "$serial_log" |
                sed -E 's/(Bootstrap Token:[[:space:]]*)[[:alnum:]]+/\1[redacted]/g' >&2 || true
        fi
    fi

    if pid=$(vm_pid); then
        if ((keep_vm)); then
            printf 'QEMU PID %s\nSerial log %s\n' "$pid" "$serial_log"
            printf 'Forwarded host ports on 127.0.0.1\n'
            printf '  CA discovery %s -> 50000\n  Maintenance TLS %s -> 50001\n  Machine API %s -> 50051\n' \
                "$discovery_port" "$tls_port" "$api_port"
        else
            kill -TERM "$pid" 2>/dev/null || true
            for ((attempt = 0; attempt < 50; attempt++)); do
                vm_pid >/dev/null || break
                sleep 0.1
            done
            if [[ $(vm_pid) == "$pid" ]]; then
                kill -KILL "$pid" 2>/dev/null || true
            fi
        fi
    fi
    if ((!keep_vm)) && [[ -n $qemu_launcher_pid ]]; then
        kill "$qemu_launcher_pid" 2>/dev/null || true
        wait "$qemu_launcher_pid" 2>/dev/null || true
    fi
    if [[ -n $run_dir ]] && ((!keep_vm)); then
        rm -rf -- "$run_dir"
    fi
    exit "$status"
}

trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

step="Check host prerequisites"
[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] ||
    fail "Read and write access to /dev/kvm is required"
for tool in make qemu-system-x86_64 qemu-img openssl python3 timeout; do
    command -v "$tool" >/dev/null || fail "Missing command $tool"
done

# Prefer matching firmware pairs, in the same order as the existing VM tests.
ovmf_code=${OVMF_CODE:-}
ovmf_vars=${OVMF_VARS:-}
if [[ -z $ovmf_code && -z $ovmf_vars ]]; then
    for prefix in /usr/share/OVMF/OVMF /usr/share/edk2/ovmf/OVMF /usr/share/qemu/OVMF; do
        for suffix in _4M ''; do
            if [[ -r ${prefix}_CODE${suffix}.fd && -r ${prefix}_VARS${suffix}.fd ]]; then
                ovmf_code=${prefix}_CODE${suffix}.fd
                ovmf_vars=${prefix}_VARS${suffix}.fd
                break 2
            fi
        done
    done
fi
[[ -f $ovmf_code && -r $ovmf_code && -f $ovmf_vars && -r $ovmf_vars ]] ||
    fail "A readable OVMF code and vars pair is required. Set both OVMF_CODE and OVMF_VARS to override discovery."
pass

step="Build $build_target and check test artifacts"
make -C "$repo/build" "$build_target"
iso=$dist/katana-qemu.iso
if [[ $build_target == katanactl && ! -e $iso ]]; then
    iso=$dist/katana.iso
fi
[[ -f $cli && -x $cli ]] || fail "Missing executable $cli"
[[ -f $iso && -r $iso && -s $iso ]] || fail "Missing or unreadable ISO $iso. Use --build to create it."
printf 'Using ISO %s\n' "$iso"
pass

step="Prepare writable UEFI variables and a 20 GiB qcow2 disk"
run_dir=$(mktemp -d /tmp/katana-e2e-XXXXXX)
pid_file=$run_dir/qemu.pid
serial_log=$run_dir/serial.log
qemu_log=$run_dir/qemu.log
target_disk=$run_dir/target.qcow2
cp -- "$ovmf_vars" "$run_dir/OVMF_VARS.fd"
chmod u+w "$run_dir/OVMF_VARS.fd"

# Seed an empty Linux partition so the guest exposes a real /dev/vda1.
python3 - "$run_dir/mbr.bin" <<'PY'
import struct
import sys

mbr = bytearray(512)
struct.pack_into("<B3sB3sII", mbr, 446, 0, b"\0\2\0", 0x83, b"\0\2\0", 2048, 2048)
mbr[510:] = b"\x55\xaa"
with open(sys.argv[1], "wb") as output:
    output.write(mbr)
PY
qemu-img convert -f raw -O qcow2 "$run_dir/mbr.bin" "$target_disk"
qemu-img resize -f qcow2 "$target_disk" 20G
pass

allocate_ports() {
    python3 - <<'PY'
import socket

with socket.socket() as discovery, socket.socket() as tls, socket.socket() as api:
    listeners = (discovery, tls, api)
    for sock in listeners:
        sock.bind(("127.0.0.1", 0))
    print(*(sock.getsockname()[1] for sock in listeners))
PY
}

boot_vm() {
    local medium=$1 attempt check ports forwards
    local -a drives
    if [[ $medium == usb ]]; then
        drives=(
            -device virtio-blk-pci,drive=target
            -device usb-ehci,id=ehci
            -drive "if=none,id=installer,format=raw,readonly=on,file=$iso"
            -device usb-storage,bus=ehci.0,drive=installer,bootindex=1
        )
    else
        drives=(-device virtio-blk-pci,drive=target,bootindex=1)
    fi

    for ((attempt = 1; attempt <= 3; attempt++)); do
        ports=$(allocate_ports)
        read -r discovery_port tls_port api_port <<< "$ports"
        forwards="hostfwd=tcp:127.0.0.1:$discovery_port-:50000,hostfwd=tcp:127.0.0.1:$tls_port-:50001,hostfwd=tcp:127.0.0.1:$api_port-:50051"
        TPM_DIR="${TPM_DIR:-$run_dir/vtpm-state}" "$repo/scripts/qemu-with-tpm.sh" qemu-system-x86_64 \
            -enable-kvm -machine q35,accel=kvm -cpu host -smp 4 -m 4096 \
            -display none -monitor none -serial "file:$serial_log" -no-reboot \
            -pidfile "$pid_file" \
            -drive "if=pflash,format=raw,readonly=on,file=$ovmf_code" \
            -drive "if=pflash,format=raw,file=$run_dir/OVMF_VARS.fd" \
            -drive "if=none,id=target,format=qcow2,file=$target_disk" \
            "${drives[@]}" \
            -netdev "user,id=net0,$forwards" \
            -device virtio-net-pci,netdev=net0 >"$qemu_log" 2>&1 &
        qemu_launcher_pid=$!
        for ((check = 0; check < 100; check++)); do
            if vm_pid >/dev/null; then
                return
            fi
            kill -0 "$qemu_launcher_pid" 2>/dev/null || break
            sleep 0.1
        done
        kill "$qemu_launcher_pid" 2>/dev/null || true
        wait "$qemu_launcher_pid" 2>/dev/null || true
        qemu_launcher_pid=
        if ((attempt == 3)) || vm_pid >/dev/null || ! grep -Fq 'host forwarding rule' "$qemu_log"; then
            fail "QEMU did not start"
        fi
    done
}

step="Boot the live USB ISO under KVM"
boot_vm usb
pass

step="Wait for Maintenance and verify both maintenance endpoints"
ca=$run_dir/node-ca.crt
discovery_node=127.0.0.1:$discovery_port
maintenance_node=127.0.0.1:$tls_port
deadline=$((SECONDS + ready_timeout))
while :; do
    vm_pid >/dev/null || fail "QEMU exited before Maintenance was ready"
    remaining=$((deadline - SECONDS))
    ((remaining > 0)) || fail "Maintenance and TLS were not ready within $ready_timeout seconds"
    if [[ -f $serial_log ]] && grep -Fq 'phase stays Maintenance' "$serial_log"; then
        bootstrap_token=$(sed -nE 's/.*Bootstrap Token:[[:space:]]+([[:alnum:]]+).*/\1/p' "$serial_log" | tail -n 1)
        if [[ -n $bootstrap_token ]] &&
            timeout "$((remaining < 3 ? remaining : 3))s" \
                "$cli" machine bootstrap --node "$discovery_node" --out "$ca" >"$run_dir/bootstrap.log" 2>&1; then
            remaining=$((deadline - SECONDS))
            if ((remaining > 0)) &&
                timeout "$((remaining < 3 ? remaining : 3))s" openssl s_client \
                    -connect "$maintenance_node" -servername localhost -alpn h2 \
                    -CAfile "$ca" -verify_hostname localhost -verify_return_error -brief \
                    </dev/null >"$run_dir/tls.log" 2>&1; then
                break
            fi
        fi
    fi
    sleep 1
done
pass

step="Identify the live USB disk in the loader discovery log"
boot_disk=$(sed -nE 's|.*boot payload discovered at (/dev/sd[a-z]+)[0-9]* \(filesystem: iso9660,.*|\1|p' "$serial_log" | tail -n 1)
[[ -n $boot_disk ]] || fail "Expected the loader to discover ISO9660 on a USB block device"
pass

write_config() {
    printf 'version: v1alpha1\nmachine:\n  type: worker\n  install:\n    disk: %s\n    wipe: false\n' \
        "$1" >"$2"
}

apply_config() {
    local file=$1
    shift
    timeout "${ready_timeout}s" "$cli" --ca "$ca" machine apply-config \
        --node "$maintenance_node" --token "$bootstrap_token" --file "$file" "$@"
}

expect_rejected() {
    local output
    if output=$(apply_config "$1" 2>&1); then
        fail "ApplyConfiguration accepted an unsafe target"
    fi
    [[ $output == *"$2"* ]] || fail "Unexpected ApplyConfiguration error: $output"
}

step="Reject a partition target"
write_config /dev/vda1 "$run_dir/partition.yaml"
expect_rejected "$run_dir/partition.yaml" '/dev/vda1 must be a whole block device in /sys/block'
pass

step="Reject the active USB boot disk $boot_disk"
write_config "$boot_disk" "$run_dir/boot-disk.yaml"
expect_rejected "$run_dir/boot-disk.yaml" "$boot_disk backs the active boot medium"
pass

step="Validate /dev/vda in dry-run mode"
valid_config=$run_dir/machine-config.yaml
write_config /dev/vda "$valid_config"
output=$(apply_config "$valid_config" --dry-run 2>&1) || fail "$output"
grep -Fxq 'DryRunValidated' <<< "$output" || fail "Unexpected ApplyConfiguration response: $output"
handoff_log='install handoff complete at /run/katana/install-in-progress.json'
if grep -Fq "$handoff_log" "$serial_log"; then
    fail "PID 1 acknowledged an install before the non-dry-run request"
fi
pass

step="Apply provisioning configuration and enter Installing"
output=$(apply_config "$valid_config" 2>&1) || fail "$output"
grep -Fxq 'Installing' <<< "$output" || fail "Unexpected ApplyConfiguration response: $output"
pass

step="Confirm the Phase 1 disk inspection, GPT plan, and atomic handoff"
deadline=$((SECONDS + ready_timeout))
until grep -Fq "$handoff_log" "$serial_log"; do
    vm_pid >/dev/null || fail "QEMU exited before PID 1 acknowledged the request"
    ((SECONDS < deadline)) || fail "Install handoff was not logged within $ready_timeout seconds"
    sleep 1
done
grep -Eq 'inspected install target /dev/vda model=.+ sectors=41943040([[:space:]]|$)' "$serial_log" ||
    fail "PID 1 did not log the model and expected sector count for /dev/vda"
grep -Eq 'planned GPT layout.*ESP.*System A.*System B.*STATE' "$serial_log" ||
    fail "PID 1 did not log the expected GPT layout"
pass


step="Wait for installation to finish and the guest to reboot"
install_timeout=$((ready_timeout > 300 ? ready_timeout : 300))
deadline=$((SECONDS + install_timeout))
while vm_pid >/dev/null; do
    if grep -Fq 'declarative installation failed:' "$serial_log"; then
        fail "PID 1 reported that disk provisioning failed"
    fi
    ((SECONDS < deadline)) || fail "Guest did not reboot within $install_timeout seconds"
    sleep 1
done
wait "$qemu_launcher_pid" || fail "QEMU did not exit cleanly after installation"
qemu_launcher_pid=
grep -Fq 'installer: dm-verity readback verified on /dev/vda2 and /dev/vda3' "$serial_log" ||
    fail "Installation exited before verifying the installed root and hash partitions"
grep -Fq 'declarative installation complete, rebooting from disk' "$serial_log" ||
    fail "Guest exited without reporting a completed install"
pass

step="Boot the installed disk with the USB ISO detached"
mv -- "$serial_log" "$run_dir/install-serial.log"
mv -- "$qemu_log" "$run_dir/install-qemu.log"
# No process owns the old pidfile now. Re-use OVMF_VARS.fd and the target disk.
rm -f -- "$pid_file"
boot_vm disk
pass

step="Verify installed ROOT-A, STATE, EPHEMERAL, and runtime services"
deadline=$((SECONDS + ready_timeout))
while :; do
    vm_pid >/dev/null || fail "The installed guest exited"
    ((SECONDS < deadline)) || fail "Disk boot or runtime services did not become ready"
    if [[ -f $serial_log ]] &&
        grep -Fq 'disk-boot mode: verifying rootfs data=/dev/vda2 hash=/dev/vda3' "$serial_log" &&
        grep -Fq 'rootfs mounted from /dev/mapper/katana-rootfs (verified disk-boot)' "$serial_log" &&
        grep -Fq 'STATE partition mounted on /dev/vda7 at /var/lib/katana' "$serial_log" &&
        grep -Fq 'EPHEMERAL partition mounted on /dev/vda8 at /var/lib/katana-data' "$serial_log" &&
        grep -Fq 'bind-mounted writable dir /var/lib/katana-data/containerd on /var/lib/containerd' "$serial_log" &&
        grep -Fq 'provisioned MachineConfig found at /var/lib/katana/machine.yaml on STATE' "$serial_log" &&
        grep -Fq 'step 8: boot phase Running' "$serial_log" &&
        grep -Fq 'service containerd health check OK' "$serial_log" &&
        grep -Fq 'service katana-trustd health check OK' "$serial_log" &&
        grep -Fq 'service katana-api health check OK' "$serial_log"; then
        break
    fi
    sleep 1
done
pass
