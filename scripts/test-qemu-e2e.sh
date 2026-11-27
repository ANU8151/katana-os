#!/usr/bin/env bash
# Install the factory ISO onto a disposable disk, then exercise a nested Kata VM.
set -euo pipefail
umask 077

if [[ ${1:-} == --help ]]; then
    cat <<'USAGE'
Usage: scripts/test-qemu-e2e.sh
Uses build/dist/katana-qemu.iso and build/dist/katanactl.
Overrides: OVMF_CODE and OVMF_VARS, QEMU_HTTP_PORT (8080), NGINX_IMAGE (nginx:alpine).
Requires x86_64 QEMU with nested KVM, OVMF, and guest access to the image registry.
USAGE
    exit 0
fi

step="Check prerequisites"
fail() { printf '[FAIL] %s — %s\n' "$step" "$*" >&2; exit 1; }
pass() { printf '[PASS] %s\n' "$step"; }
(($# == 0)) || fail "Unexpected arguments. See --help."

repo=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
iso=$repo/build/dist/katana-qemu.iso
cli=$repo/build/dist/katanactl
[[ -s $iso && -x $cli ]] || fail "Build the factory ISO and CLI with make -C build factory-dist"
[[ -c /dev/kvm && -r /dev/kvm && -w /dev/kvm ]] || fail "Read/write access to /dev/kvm is required"
for tool in qemu-system-x86_64 qemu-img python3 jq curl openssl timeout; do
    command -v "$tool" >/dev/null || fail "Missing $tool"
done
if grep -qw vmx /proc/cpuinfo; then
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
    if [[ $phase == install ]]; then
        drives=(
            -device virtio-blk-pci,drive=target
            -device qemu-xhci,id=xhci
            -drive "if=none,id=installer,format=raw,readonly=on,file=$iso"
            -device usb-storage,bus=xhci.0,drive=installer,bootindex=1
        )
    fi
    qemu-system-x86_64 -machine q35,accel=kvm -cpu "$cpu" -smp 4 -m 4096 \
        -display none -monitor none -serial "file:$run/$phase.serial.log" -no-reboot \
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
cat "$run/boot-phase.log"
k -f json machine version | tee "$run/version.json"
# Compare the configured hostname through the machine resource graph without retaining the raw config.
k -f json get MachineConfig current |
    jq -e --arg name "$hostname" '.. | objects | select(.hostname? == $name) | {hostname}' |
    tee "$run/persisted-config.json"
k -f json machine boot-status | tee "$run/boot-status.json"
pass

step="Deploy nginx in a Dragonball microVM"
# Run nginx in a single process with root-owned tmp directories. Katana grants
# CAP_NET_BIND_SERVICE for the published guest port and no identity-changing caps.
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
    command:
      - /bin/sh
      - -ec
      - |
        cat > /tmp/e2e-nginx.conf <<'NGINX'
        user root root;
        master_process off;
        daemon off;
        error_log /dev/stderr;
        pid /tmp/e2e-nginx.pid;
        events {}
        http {
          access_log off;
          client_body_temp_path /tmp/e2e-client;
          proxy_temp_path /tmp/e2e-proxy;
          fastcgi_temp_path /tmp/e2e-fastcgi;
          uwsgi_temp_path /tmp/e2e-uwsgi;
          scgi_temp_path /tmp/e2e-scgi;
          server {
            listen 80;
            location / { return 200 "katana-nginx-e2e\n"; }
          }
        }
        NGINX
        exec nginx -c /tmp/e2e-nginx.conf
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
    timeout 5s "$cli" --config "$kataconfig" -f json workload list --tenant nginx-e2e >"$run/workloads.json" 2>"$run/workloads.err" &&
        jq -e 'any(.[]; .name == "nginx" and .state == "Running")' "$run/workloads.json" >/dev/null
}
retry 300 workload_running
grep -Eq 'workload: KVM hardware acceleration active|workload:.*nested' "$run/disk.serial.log" ||
    fail "The runtime did not record a KVM-backed launch"
pass

step="Verify the tenant bridge, guest eth0 and default route"
k -f json network list | tee "$run/interfaces.json"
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
        grep -Fxq 'katana-nginx-e2e' "$run/http.txt"
}
retry 30 http_ready
printf 'HTTP %s from node port 8080 (host port %s)\n' "$(<"$run/http-status.log")" "$http_port"
cat "$run/http.txt"
timeout --preserve-status --signal=INT --kill-after=3s 5s \
    "$cli" --config "$kataconfig" workload stats --tenant nginx-e2e nginx --interval 1 -f json >"$run/stats.jsonl" 2>"$run/stats.err" &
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

step="Delete the stack and confirm the host port closes"
k compose down --file "$run/stack.yaml" | tee "$run/compose-down.log"
if curl -sS --noproxy 127.0.0.1 --max-time 3 "http://127.0.0.1:$http_port/" >/dev/null 2>&1; then
    fail "The published port still serves requests"
fi
pass
echo "QEMU E2E passed. Evidence in $run"
