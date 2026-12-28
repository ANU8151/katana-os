#!/usr/bin/env bash
# Install the factory ISO onto a disposable disk, then exercise a nested Kata VM.
set -euo pipefail
umask 077

if [[ ${1:-} == --help ]]; then
    cat <<'USAGE'
Usage: scripts/test-qemu-e2e.sh [--state-only | --postgres-persistence]
Uses build/dist/katana-qemu.iso and build/dist/katanactl.
Requires TPM_DIR pointing at the vTPM enrolled for this ISO. Before building
the ISO run scripts/enroll-qemu-state.sh NEW_DIRECTORY APPROVED_PCR7_SHA256.bin
and export its four output variables in the build and test shell.
Overrides: OVMF_CODE and OVMF_VARS, QEMU_HTTP_PORT (8080), NGINX_IMAGE (nginx:alpine).
PostgreSQL mode verifies persistent workload IDs, encrypted data, graceful reboot,
shutdown, CAD and ACPI power-off. Set KATANA_TEST_LOCK_TO_STATE=true to exercise
STATE UUID-bound volume encryption (default: false). Set KATANA_TEST_UPGRADE_IMAGE to also test a
signed, node-reachable installer OCI matching the installed schematic and key.
--state-only stops after the encrypted install and disk reboot. It requires
x86_64 KVM and OVMF. Workload tests also require nested KVM and registry access.
USAGE
    exit 0
fi

step="Check prerequisites"
fail() { printf '[FAIL] %s — %s\n' "$step" "$*" >&2; exit 1; }
pass() { printf '[PASS] %s\n' "$step"; }
state_only=0
if [[ ${1:-} == --state-only ]]; then
    state_only=1
    shift
fi
postgres_persistence=0
if [[ ${1:-} == --postgres-persistence && $state_only == 0 ]]; then
    postgres_persistence=1
    shift
fi
(($# == 0)) || fail "Unexpected arguments. See --help."
lock_to_state=${KATANA_TEST_LOCK_TO_STATE:-false}
[[ $lock_to_state == true || $lock_to_state == false ]] || fail "KATANA_TEST_LOCK_TO_STATE must be true or false"

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
iso=${KATANA_TEST_ISO:-$repo/build/dist/katana-qemu.iso}
cli=${KATANA_TEST_CLI:-$repo/build/dist/katanactl}
[[ -s $iso && -x $cli ]] || fail "Build the factory ISO and CLI with make -C build factory-dist"
[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] || fail "Read/write access to /dev/kvm is required"
[[ ${ENABLE_TPM:-1} == 1 ]] || fail "Encrypted STATE testing requires TPM emulation"
[[ -n ${TPM_DIR:-} && -s $TPM_DIR/tpm2-00.permall ]] ||
    fail "Missing enrolled TPM_DIR. Run scripts/enroll-qemu-state.sh before building the test ISO."
for tool in qemu-system-x86_64 qemu-img python3 jq curl openssl timeout swtpm xorriso unsquashfs cmp; do
    command -v "$tool" >/dev/null || fail "Missing $tool"
done
if ((state_only)); then
    cpu=host
elif grep -qw vmx /proc/cpuinfo; then
    cpu=host,+vmx
elif grep -qw svm /proc/cpuinfo; then
    cpu=host,+svm
else
    fail "The host CPU does not expose nested virtualization flags"
fi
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
    fail "Set OVMF_CODE and OVMF_VARS to a matching firmware pair"
pass

run=$(mktemp -d "${TMPDIR:-/tmp}/katana-qemu-e2e.XXXXXX")
echo "Private run directory $run"
exec > >(tee "$run/summary.log") 2>&1
vm_pid=
cleanup() {
    local status=$?
    if [[ -n $vm_pid ]] && kill -0 "$vm_pid" 2>/dev/null; then
        kill "$vm_pid" 2>/dev/null || true
        wait "$vm_pid" 2>/dev/null || true
    fi
    if ((status != 0)); then
        printf 'Stopped at %s. See the private logs in %s.\n' "$step" "$run" >&2
        for log in "$run"/*.qemu.log; do
            [[ -s $log ]] && tail -n 10 "$log" >&2
        done
    fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

step="Check that the ISO carries the selected vTPM enrollment"
export TPM_DIR
public=$(realpath "$TPM_DIR/../public")
xorriso -osirrox on -indev "$iso" -extract /katana/rootfs.squashfs "$run/rootfs.squashfs" >"$run/payload.log" 2>&1 ||
    fail "Cannot inspect the signed ISO rootfs"
for input in handle policy.bin ak-registry.json; do
    [[ -s "$public/$input" ]] || fail "Missing enrollment input: $input"
    unsquashfs -processors 1 -cat "$run/rootfs.squashfs" "usr/share/katana/fde/$input" |
        cmp - "$public/$input" || fail "Rebuild the ISO with the matching STATE enrollment ($input)"
done
rm -f "$run/rootfs.squashfs"
pass

step="Prepare a disposable install disk and generate the operator config"
http_port=${QEMU_HTTP_PORT:-8080}
ports=$(python3 - "$http_port" <<'PY'
from contextlib import ExitStack
import socket
import sys

with ExitStack() as stack:
    ports = []
    for wanted in (int(sys.argv[1]), 0, 0, 0):
        sock = stack.enter_context(socket.socket())
        sock.bind(("127.0.0.1", wanted))
        ports.append(sock.getsockname()[1])
    print(*ports)
PY
) || fail "Could not allocate loopback ports"
read -r http_port discovery_port maintenance_port api_port <<<"$ports"
cp -- "$ovmf_vars" "$run/OVMF_VARS.fd"
chmod u+w "$run/OVMF_VARS.fd"
qemu-img create -q -f qcow2 "$run/target.qcow2" 20G
hostname=katana-qemu-e2e
"$cli" gen config "$hostname" "https://127.0.0.1:$api_port" \
    --install-disk /dev/vda --output "$run/config" >"$run/gen-config.log" 2>&1
config=$run/config/machineconfig.yaml
kataconfig=$run/config/kataconfig
# SLIRP's DNS server uses the host resolver, including any local split DNS.
sed -i 's/1\.1\.1\.1/10.0.2.3/; /- 8\.8\.8\.8$/d' "$config"
"$cli" template stack --output "$run/template.yaml"
"$cli" template stack >"$run/template-stdout.yaml"
cmp "$run/template.yaml" "$run/template-stdout.yaml"
pass

boot_vm() {
    local phase=$1
    local -a drives=(-device virtio-blk-pci,drive=target,bootindex=1)
    local -a monitor=(-monitor none)
    if ((postgres_persistence)); then
        monitor=(-monitor "unix:$run/$phase.monitor,server=on,wait=off")
    fi
    if [[ $phase == install ]]; then
        drives=(
            -device virtio-blk-pci,drive=target
            -device qemu-xhci,id=xhci
            -drive "if=none,id=installer,format=raw,readonly=on,file=$iso"
            -device usb-storage,bus=xhci.0,drive=installer,bootindex=1
        )
    fi
    "$repo/scripts/qemu-with-tpm.sh" qemu-system-x86_64 -machine q35,accel=kvm -cpu "$cpu" -smp 4 -m 4096 \
        -display none "${monitor[@]}" -serial "file:$run/$phase.serial.log" -no-reboot \
        -drive "if=pflash,format=raw,readonly=on,file=$ovmf_code" \
        -drive "if=pflash,format=raw,file=$run/OVMF_VARS.fd" \
        -drive "if=none,id=target,format=qcow2,file=$run/target.qcow2" "${drives[@]}" \
        -netdev "user,id=net0,hostfwd=tcp:127.0.0.1:$discovery_port-:50000,hostfwd=tcp:127.0.0.1:$maintenance_port-:50001,hostfwd=tcp:127.0.0.1:$api_port-:50051,hostfwd=tcp:127.0.0.1:$http_port-:8080" \
        -device e1000,netdev=net0 >"$run/$phase.qemu.log" 2>&1 &
    vm_pid=$!
}

retry() {
    local deadline=$((SECONDS + $1))
    shift
    until "$@"; do
        kill -0 "$vm_pid" 2>/dev/null || fail "QEMU exited"
        ((SECONDS < deadline)) || fail "Timed out"
        sleep 1
    done
}

step="Boot the factory ISO in OVMF maintenance mode"
boot_vm install
maintenance_ready() {
    grep -Fq 'phase stays Maintenance' "$run/install.serial.log" 2>/dev/null &&
        timeout 5s "$cli" machine bootstrap --node "127.0.0.1:$discovery_port" --out "$run/maintenance-ca.crt" >"$run/bootstrap.log" 2>&1 &&
        timeout 5s openssl s_client -connect "127.0.0.1:$maintenance_port" -servername localhost \
            -verify_hostname localhost -verify_return_error -CAfile "$run/maintenance-ca.crt" -alpn h2 \
            </dev/null >"$run/maintenance-tls.log" 2>&1
}
retry 120 maintenance_ready
pass

step="Apply generated MachineConfig and install from the signed ISO payload"
timeout 45s "$cli" apply-config --node "127.0.0.1:$maintenance_port" \
    --ca "$run/maintenance-ca.crt" --file "$config" >"$run/apply-config.log" 2>&1
deadline=$((SECONDS + 300))
while kill -0 "$vm_pid" 2>/dev/null; do
    grep -Eiq 'installer failed|installation failed' "$run/install.serial.log" &&
        fail "The installer reported a failure"
    ((SECONDS < deadline)) || fail "The installer did not reboot"
    sleep 1
done
wait "$vm_pid"
vm_pid=
grep -Fq 'installer: signed offline ISO payload verified' "$run/install.serial.log" ||
    fail "The signed offline payload did not verify"
grep -Fq 'installer: dm-verity readback verified on /dev/vda2 and /dev/vda3' "$run/install.serial.log" ||
    fail "The installed root and hash partitions were not verified"
pass

step="Boot only the installed disk and reconnect via mTLS"
boot_vm disk
k() { timeout 25s "$cli" --config "$kataconfig" "$@"; }
disk_ready() {
    grep -Fq 'rootfs mounted from /dev/mapper/katana-rootfs (verified disk-boot)' "$run/disk.serial.log" 2>/dev/null &&
        timeout 5s "$cli" --config "$kataconfig" machine phase >"$run/boot-phase.log" 2>&1 &&
        grep -Fxq 'Boot phase: Running' "$run/boot-phase.log"
}
retry 150 disk_ready
grep -Fq 'STATE partition mounted on /dev/mapper/katana-state' "$run/disk.serial.log" ||
    fail "Installed boot did not activate encrypted STATE"
cat "$run/boot-phase.log"
k --format json machine version | tee "$run/version.json"
# Compare the configured hostname through the machine resource graph without retaining the raw config.
k --format json get MachineConfig current |
    jq -e --arg name "$hostname" '.. | objects | select(.hostname? == $name) | {hostname}' |
    tee "$run/persisted-config.json"
k --format json machine boot-status | tee "$run/boot-status.json"
pass

if ((state_only)); then
    step="Shut down the installed encrypted node"
    k machine shutdown --force
    retry 60 bash -c '! kill -0 "$1" 2>/dev/null' _ "$vm_pid"
    wait "$vm_pid"
    vm_pid=
    pass
    exit 0
fi

if ((postgres_persistence)); then
    step="Deploy PostgreSQL 16 with an encrypted persistent volume (lock_to_state=$lock_to_state)"
    password=$(openssl rand -hex 16)
    cat >"$run/postgres.yaml" <<YAML
apiVersion: katana.io/v1
kind: Stack
tenant:
  name: default
  network_cidr: 10.100.0.0/24
volumes:
  - name: app-data
    type: block
    size_gib: 1
    encrypted: true
    lock_to_state: $lock_to_state
workloads:
  - name: app-db
    image: docker.io/library/postgres:16-alpine
    env:
      POSTGRES_DB: app
      POSTGRES_PASSWORD: "$password"
      PGDATA: /var/lib/postgresql/data/pgdata
    resources:
      vcpus: 2
      memory_mb_min: 512
      memory_mb_max: 1024
    storage_mounts:
      - volume: app-data
        mount_path: /var/lib/postgresql/data
YAML
    k compose up --file "$run/postgres.yaml" | tee "$run/compose-postgres.log"
    pg_running() {
        k --format json workload list --tenant default >"$run/postgres-workloads.json" 2>/dev/null &&
            jq -e 'any(.[]; .name == "app-db" and .state == "Running")' "$run/postgres-workloads.json" >/dev/null &&
            k workload exec --tenant default app-db -- psql -U postgres -d app -tAc 'SELECT 1' 2>/dev/null | grep -Fxq 1
    }
    assert_locked_key_derivation() {
        if [[ $lock_to_state == true ]]; then
            grep -Fq 'key derived from STATE UUID (lock_to_state=true)' "$run/$1.serial.log" ||
                fail "Missing STATE UUID-bound key derivation during $1"
        fi
    }
    retry 300 pg_running
    assert_locked_key_derivation disk
    workload_id=$(jq -er '.[] | select(.name == "app-db") | .id' "$run/postgres-workloads.json")
    k workload exec --tenant default app-db -- psql -U postgres -d app -c 'CREATE TABLE persistence_test(value integer); INSERT INTO persistence_test VALUES (42);'
    pass

    assert_restored() {
        local previous_shutdowns=${1:-}
        retry 300 pg_running
        jq -e --arg id "$workload_id" 'any(.[]; .name == "app-db" and .id == $id and .state == "Running")' "$run/postgres-workloads.json" >/dev/null
        k --format json get Volume app-data | jq -e '.. | objects | select(.name? == "app-data" and .phase? == "Attached")' >/dev/null
        k workload exec --tenant default app-db -- psql -U postgres -d app -tAc 'SELECT value FROM persistence_test' | grep -Fxq 42
        k compose up --file "$run/postgres.yaml" | tee "$run/compose-reapply.log"
        grep -Fq 'Workload app-db unchanged' "$run/compose-reapply.log"
        k workload logs --tenant default app-db --tail 300 >"$run/postgres.log"
        if grep -Eq 'database system was not properly shut down|automatic recovery in progress' "$run/postgres.log"; then
            fail "PostgreSQL reported an interrupted shutdown"
        fi
        if [[ -n $previous_shutdowns ]]; then
            local clean_shutdowns
            clean_shutdowns=$(grep -Fc 'database system is shut down' "$run/postgres.log" || true)
            ((clean_shutdowns > previous_shutdowns)) || fail "Missing PostgreSQL clean shutdown log"
        fi
    }

    count_clean_shutdowns() {
        k workload logs --tenant default app-db --tail 300 >"$run/postgres-before-shutdown.log"
        grep -Fc 'database system is shut down' "$run/postgres-before-shutdown.log" || true
    }

    wait_for_power_transition() {
        local phase=$1 deadline=$((SECONDS + 150))
        while kill -0 "$vm_pid" 2>/dev/null; do
            ((SECONDS < deadline)) || fail "QEMU did not complete the power transition"
            sleep 1
        done
        wait "$vm_pid"
        vm_pid=
        grep -Fq 'all workloads drained and volumes closed' "$run/$phase.serial.log" || fail "Missing successful drain acknowledgement"
    }

    monitor_command() {
        python3 - "$run/$1.monitor" "$2" <<'PY'
import socket
import sys
with socket.socket(socket.AF_UNIX) as monitor:
    monitor.settimeout(5)
    monitor.connect(sys.argv[1])
    monitor.recv(4096)
    monitor.sendall((sys.argv[2] + '\n').encode())
    monitor.recv(4096)
PY
    }

    step="Restart the API without interrupting the running database"
    started_before=$(k workload exec --tenant default app-db -- psql -U postgres -d app -tAc 'SELECT pg_postmaster_start_time()')
    api_starts=$(grep -c 'katana-api starting' "$run/disk.serial.log" || true)
    k machine service-restart katana-api
    api_restarted() {
        [[ $(grep -c 'katana-api starting' "$run/disk.serial.log" || true) -gt $api_starts ]]
    }
    retry 90 api_restarted
    assert_restored
    started_after=$(k workload exec --tenant default app-db -- psql -U postgres -d app -tAc 'SELECT pg_postmaster_start_time()')
    [[ $started_before == "$started_after" ]] || fail "API restart replaced the database process"
    pass

    step="Reboot and automatically restore the same PostgreSQL workload"
    previous_shutdowns=$(count_clean_shutdowns)
    k machine reboot --force
    wait_for_power_transition disk
    boot_vm rebooted
    assert_restored "$previous_shutdowns"
    assert_locked_key_derivation rebooted
    pass

    if [[ -n ${KATANA_TEST_UPGRADE_IMAGE:-} ]]; then
        step="Apply preserved OTA upgrade and restore PostgreSQL"
        old_slot=$(k --format json machine boot-status | jq -er '.slot')
        timeout 300s "$cli" --config "$kataconfig" machine upgrade --preserve "$KATANA_TEST_UPGRADE_IMAGE" | tee "$run/upgrade.log"
        grep -Fq 'Upgrade complete — reboot to apply' "$run/upgrade.log"
        previous_shutdowns=$(count_clean_shutdowns)
        k machine reboot --force
        wait_for_power_transition rebooted
        boot_vm upgraded
        assert_restored "$previous_shutdowns"
        assert_locked_key_derivation upgraded
        k --format json machine boot-status | jq -e --arg old "$old_slot" '.slot != $old' >/dev/null
        phase=upgraded
        pass
    else
        phase=rebooted
    fi

    step="Ignore console Ctrl+Alt+Delete while PostgreSQL runs"
    monitor_command "$phase" 'sendkey ctrl-alt-delete'
    retry 15 grep -Fq 'Ctrl+Alt+Delete (SIGINT) ignored' "$run/$phase.serial.log"
    pg_running
    pass

    step="ACPI power button performs the same graceful drain"
    previous_shutdowns=$(count_clean_shutdowns)
    monitor_command "$phase" system_powerdown
    wait_for_power_transition "$phase"
    grep -Fq 'KEY_POWER pressed' "$run/$phase.serial.log"
    boot_vm powered-on
    assert_restored "$previous_shutdowns"
    assert_locked_key_derivation powered-on
    pass

    step="Machine shutdown cleanly stops PostgreSQL and closes its volume"
    previous_shutdowns=$(count_clean_shutdowns)
    k machine shutdown --force
    wait_for_power_transition powered-on
    boot_vm shutdown-rebooted
    assert_restored "$previous_shutdowns"
    assert_locked_key_derivation shutdown-rebooted
    pass
    echo "PostgreSQL persistence E2E passed. Evidence in $run"
    exit 0
fi

step="Deploy nginx in a Dragonball microVM"
# Use the image defaults so the stock entrypoint starts the nginx master and workers.
cat >"$run/stack.yaml" <<'YAML'
apiVersion: katana.io/v1
kind: Stack
tenant:
  name: nginx-e2e
  network_cidr: 10.42.0.0/24
workloads:
  - name: nginx
    image: docker.io/library/nginx:alpine
    ports: ["8080:80"]
YAML
if [[ -n ${NGINX_IMAGE:-} ]]; then
    # Serialize the override as a JSON string, which is also a YAML scalar.
    python3 - "$run/stack.yaml" "$NGINX_IMAGE" <<'PY'
from pathlib import Path
import json
import sys

path = Path(sys.argv[1])
path.write_text(path.read_text().replace("image: docker.io/library/nginx:alpine", "image: " + json.dumps(sys.argv[2]), 1))
PY
fi
k compose up --file "$run/stack.yaml" | tee "$run/compose.log"
workload_running() {
    timeout 5s "$cli" --config "$kataconfig" --format json workload list --tenant nginx-e2e >"$run/workloads.json" 2>"$run/workloads.err" &&
        jq -e 'any(.[]; .name == "nginx" and .state == "Running")' "$run/workloads.json" >/dev/null
}
retry 300 workload_running
grep -Eq 'workload: KVM hardware acceleration active|workload:.*nested' "$run/disk.serial.log" ||
    fail "The runtime did not record a KVM-backed launch"
pass

step="Verify the tenant bridge, guest eth0 and default route"
k --format json network list | tee "$run/interfaces.json"
jq -e 'any(.[]; (.name | startswith("ktb")) and (.addresses | contains("10.42.0.1/24")))' "$run/interfaces.json" >/dev/null
k workload exec --tenant nginx-e2e nginx -- /bin/busybox ip addr show dev eth0 | tee "$run/eth0.log"
grep -Eq 'inet 10\.42\.0\.[0-9]+/24' "$run/eth0.log"
k workload exec --tenant nginx-e2e nginx -- /bin/busybox ip route show default | tee "$run/default-route.log"
grep -Eq '^default via 10\.42\.0\.1 dev eth0' "$run/default-route.log"
pass

step="Verify HTTP and live workload stats"
http_ready() {
    curl -fsS --noproxy 127.0.0.1 --max-time 3 --output "$run/http.txt" --write-out '%{http_code}\n' \
        "http://127.0.0.1:$http_port/" >"$run/http-status.log" 2>"$run/http.err" &&
        grep -Fxq 200 "$run/http-status.log" &&
        grep -Fq 'Welcome to nginx!' "$run/http.txt"
}
retry 30 http_ready
k workload exec --tenant nginx-e2e nginx -- /bin/busybox cat /proc/1/comm | grep -Fxq nginx
printf 'HTTP %s from node port 8080 (host port %s)\n' "$(<"$run/http-status.log")" "$http_port"
cat "$run/http.txt"
timeout --preserve-status --signal=INT --kill-after=3s 5s \
    "$cli" --config "$kataconfig" workload stats --tenant nginx-e2e nginx --interval 1 --format json >"$run/stats.jsonl" 2>"$run/stats.err" &
stats_pid=$!
# Drive sustained work so a CPU sample is measured alongside populated RAM and veth counters.
for ((request = 0; request < 40; request++)); do
    http_ready || break
    sleep 0.05
done
wait "$stats_pid"
jq -se 'any(.[]; .cpu_usage_pct > 0 and .memory_used_mb > 0 and .memory_limit_mb > 0 and .net_rx_bytes > 0 and .net_tx_bytes > 0)' "$run/stats.jsonl" >/dev/null
cat "$run/stats.jsonl"
pass

step="Verify both aggregate and service-filtered node logs"
k machine logs --tail 5 >"$run/machine-logs.txt"
k machine logs --service containerd --tail 5 >"$run/containerd-logs.txt"
[[ -s $run/machine-logs.txt ]] && grep -Eq '^[0-9]+  containerd  ' "$run/containerd-logs.txt" ||
    fail "Expected aggregate and containerd log entries"
printf 'Aggregate log lines %s, containerd log lines %s\n' \
    "$(wc -l <"$run/machine-logs.txt")" "$(wc -l <"$run/containerd-logs.txt")"
pass

step="Delete the stack and confirm workload and network cleanup"
workload_id=$(jq -er '.[] | select(.name == "nginx") | .id' "$run/workloads.json")
link_id=${workload_id//-/}
workload_link=ktw${link_id:0:12}
k compose down --file "$run/stack.yaml" | tee "$run/compose-down.log"
k --format json workload list --tenant nginx-e2e | jq -e 'length == 0' >/dev/null
k --format json network list | jq -e --arg link "$workload_link" 'all(.[]; .name != $link)' >/dev/null
if curl -sS --noproxy 127.0.0.1 --max-time 3 "http://127.0.0.1:$http_port/" >/dev/null 2>&1; then
    fail "The published port still serves requests"
fi
pass

step="Check block controllers kept up with store events"
if grep -E '(event queue lagged|reconcile queue full).*"controller":"block\.' "$run/disk.serial.log"; then
    fail "A block controller reported an event backlog"
fi
pass
echo "QEMU E2E passed. Evidence in $run"
