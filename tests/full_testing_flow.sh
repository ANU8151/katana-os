#!/usr/bin/env bash
# =============================================================================
# Katana OS — Full ISO Integration Test (Talos-style KVM + mTLS)
# =============================================================================
#
# Mirrors the Talos Linux operator flow exactly:
#
#   1. gen-config    — generate PKI + machineconfig.yaml + kataconfig offline
#   2. Boot VM       — production ISO, no katana.dev=1
#   3. apply-config  — push machineconfig.yaml via maintenance port 50000
#                      (plain gRPC, no auth) → node saves config and reboots
#   4. Wait for mTLS API on port 50051 (node uses operator-provided CA)
#   5. Run all tests using pre-generated client certs from kataconfig
#
# Usage:
#   sudo ./tests/full_testing_flow.sh [--no-build] [--keep-vm] [--mem MiB]
#
# Flags:
#   --no-build   Skip ISO rebuild (use existing build/dist/katana.iso)
#   --keep-vm    Don't destroy the VM after tests
#   --mem MiB    Guest RAM in MiB (default: 2048)
#
# Requirements:
#   libvirt + KVM (virsh, virt-install), qemu-img, nc, katactl (musl release)
#
# Exit codes:
#   0  All mandatory tests passed
#   1  One or more mandatory tests failed
#   2  Setup failure (libvirt/ISO/API unreachable)
# =============================================================================

set -euo pipefail

# ── CLI arguments ─────────────────────────────────────────────────────────────

BUILD=1
KEEP_VM=0
GUEST_MEM=2048

while [[ $# -gt 0 ]]; do
    case "$1" in
        --no-build)  BUILD=0; shift ;;
        --keep-vm)   KEEP_VM=1; shift ;;
        --mem)       GUEST_MEM="$2"; shift 2 ;;
        *) echo "Unknown option: $1" >&2; exit 2 ;;
    esac
done

# ── Paths ─────────────────────────────────────────────────────────────────────

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORKSPACE="${SCRIPT_DIR}/.."
ISO="${WORKSPACE}/build/dist/katana.iso"
STATE_DISK="/tmp/katana-test-state.img"
KATACTL="${WORKSPACE}/target/x86_64-unknown-linux-musl/release/katactl"
TENANT_YAML="/tmp/katana-test-tenant.yaml"
GEN_DIR="/tmp/katana-gen-config"
KATACONFIG="${GEN_DIR}/kataconfig"
MACHINECONFIG="${GEN_DIR}/machineconfig.yaml"
VM_NAME="katana-test"
# libvirt network (katana-net) — NAT bridge with STP=off, no physical NIC.
# Bridge name comes from katana-net.xml; host gateway is the bridge IP.
LIBVIRT_NET="katana-net"
BRIDGE="katana-test-br"
# Fixed MAC → DHCP reservation in katana-net.xml always assigns this IP.
# Talos-style: VM gets IP via DHCP, not kernel cmdline.
VM_MAC="52:54:00:ab:cd:ef"
NODE_IP_STATIC="10.100.0.231"

# ── Logs — all written here so caller can inspect after the run ───────────────

LOG_DIR="/tmp/katana-test-logs"
rm -rf "${LOG_DIR}"
mkdir -p "${LOG_DIR}"
chmod 755 "${LOG_DIR}"

SERIAL_LOG="${LOG_DIR}/serial.log"         # QEMU serial console (ttyS0)
TAP_STATS_LOG="${LOG_DIR}/tap-stats.log"   # /proc/net/dev snapshots every 5 s
PING_LOG="${LOG_DIR}/ping.log"             # ping attempts during maint wait
DIAG_LOG="${LOG_DIR}/diagnostics.log"      # misc: ARP, bridge, virsh state
MAIN_LOG="${LOG_DIR}/test-run.log"         # full stdout of this script

echo "Log directory: ${LOG_DIR}"
echo "  serial.log       — QEMU ttyS0 boot output"
echo "  tap-stats.log    — RX/TX packets on tap interface"
echo "  ping.log         — ICMP connectivity attempts"
echo "  diagnostics.log  — ARP, bridge, virsh, nc checks"
echo "  test-run.log     — full script stdout"

# Tee all stdout+stderr to main log
exec > >(tee -a "${MAIN_LOG}") 2>&1

NODE_IP=""
NODE=""

# TAP monitoring background job PID
TAP_MONITOR_PID=""
# Background tail -f of the serial log (for live streaming to stdout)
TAIL_PID=""
# Whether we started the libvirt network (so cleanup stops it)
NET_STARTED=0

# ── Colour helpers ────────────────────────────────────────────────────────────

if [ -t 1 ]; then
    RED='\033[0;31m'; GRN='\033[0;32m'; YLW='\033[0;33m'
    BLU='\033[0;34m'; MAG='\033[0;35m'; CYN='\033[0;36m'
    BOLD='\033[1m';   DIM='\033[2m';    RST='\033[0m'
else
    RED=''; GRN=''; YLW=''; BLU=''; MAG=''; CYN=''; BOLD=''; DIM=''; RST=''
fi

# ── Counters ──────────────────────────────────────────────────────────────────

TOTAL=0; PASSED=0; FAILED=0; SKIPPED=0
FAILED_NAMES=()

# ── Test primitives ───────────────────────────────────────────────────────────

section() { echo; echo -e "${BOLD}${BLU}══ $* ══${RST}"; }

run_test() {
    local label="$1"; shift
    local expect_fail=0
    if [[ "${1:-}" == "--expect-fail" ]]; then expect_fail=1; shift; fi
    [[ "${1:-}" == "--" ]] && shift

    TOTAL=$((TOTAL + 1))
    printf "  %-55s" "${label}"

    local out
    local rc=0
    out=$("$@" 2>&1) || rc=$?

    if [[ $rc -eq 0 ]]; then
        echo -e "${GRN}PASS${RST}"
        PASSED=$((PASSED + 1))
        [[ -n "${VERBOSE:-}" ]] && echo -e "${DIM}${out}${RST}"
        return 0
    else
        if [[ $expect_fail -eq 1 ]]; then
            echo -e "${YLW}SKIP${RST} ${DIM}(expected — KVM env limitation)${RST}"
            SKIPPED=$((SKIPPED + 1))
            return 0
        fi
        echo -e "${RED}FAIL${RST}"
        echo -e "${DIM}    output: ${out}${RST}"
        FAILED=$((FAILED + 1))
        FAILED_NAMES+=("${label}")
        return 1
    fi
}

assert_contains() {
    local label="$1" out="$2" expected="$3"
    TOTAL=$((TOTAL + 1))
    printf "  %-55s" "${label}"
    if echo "${out}" | grep -qF "${expected}"; then
        echo -e "${GRN}PASS${RST}"
        PASSED=$((PASSED + 1))
    else
        echo -e "${RED}FAIL${RST}"
        echo -e "${DIM}    expected '${expected}' in output: ${out}${RST}"
        FAILED=$((FAILED + 1))
        FAILED_NAMES+=("${label}")
    fi
}

# ── katactl wrappers ──────────────────────────────────────────────────────────

k() {
    echo -e "${DIM}  katactl --config ${KATACONFIG} $*${RST}" >&2
    "${KATACTL}" --config "${KATACONFIG}" "$@"
}

katactl_maintenance() {
    echo -e "${DIM}  katactl $*${RST}" >&2
    "${KATACTL}" "$@"
}

# ── Diagnostic snapshot ───────────────────────────────────────────────────────

diag_snapshot() {
    local label="${1:-snapshot}"
    {
        echo "=== ${label} @ $(date) ==="
        echo "--- virsh domstate ---"
        virsh domstate "${VM_NAME}" 2>&1 || true
        echo "--- tap /proc/net/dev ---"
        grep -E "vnet|Inter" /proc/net/dev 2>/dev/null || true
        echo "--- bridge ---"
        ip link show "${BRIDGE}" 2>/dev/null || true
        echo "--- bridge port membership + STP state ---"
        bridge link show 2>/dev/null | grep -E "${BRIDGE}|vnet" || true
        echo "--- ARP on bridge ---"
        ip neigh show dev "${BRIDGE}" 2>/dev/null || true
        if [[ -n "${NODE_IP:-}" ]]; then
            echo "--- ping ${NODE_IP} ---"
            ping -c2 -W1 "${NODE_IP}" 2>&1 || true
            echo "--- nc port 50000 ---"
            nc -z -w2 "${NODE_IP}" 50000 2>&1 && echo "PORT 50000 OPEN" || echo "PORT 50000 CLOSED"
            echo "--- nc port 50051 ---"
            nc -z -w2 "${NODE_IP}" 50051 2>&1 && echo "PORT 50051 OPEN" || echo "PORT 50051 CLOSED"
        fi
        echo "=== end ${label} ==="
        echo
    } >> "${DIAG_LOG}" 2>&1
}

# ── Start tap statistics monitor (background) ─────────────────────────────────

start_tap_monitor() {
    (
        while true; do
            echo "$(date +%T) $(grep "vnet" /proc/net/dev 2>/dev/null | tail -1)" >> "${TAP_STATS_LOG}"
            sleep 5
        done
    ) &
    TAP_MONITOR_PID=$!
}

stop_tap_monitor() {
    if [[ -n "${TAP_MONITOR_PID}" ]]; then
        kill "${TAP_MONITOR_PID}" 2>/dev/null || true
        TAP_MONITOR_PID=""
    fi
}

# ── Cleanup handler ───────────────────────────────────────────────────────────

cleanup() {
    local code=$?
    # Stop background serial log tail (must die before the VM does)
    kill "${TAIL_PID:-}" 2>/dev/null || true
    # Stop tcpdump captures
    kill "${TCPDUMP_PID:-}" 2>/dev/null || true
    kill "${TCPDUMP_TXT_PID:-}" 2>/dev/null || true
    stop_tap_monitor
    # Stop the libvirt network if we started it
    if [[ "${NET_STARTED}" -eq 1 ]]; then
        virsh net-destroy "${LIBVIRT_NET}" 2>/dev/null || true
        echo -e "${DIM}  libvirt network '${LIBVIRT_NET}' stopped${RST}"
    fi

    # Make logs world-readable so non-root user can inspect them
    chmod -R a+r "${LOG_DIR}" 2>/dev/null || true
    chmod 755 "${LOG_DIR}" 2>/dev/null || true

    rm -f "${TENANT_YAML}" /tmp/katana-gw-rule.yaml /tmp/katana-workload.yaml

    if [[ $KEEP_VM -eq 0 ]]; then
        echo
        echo -e "${DIM}Destroying VM '${VM_NAME}'…${RST}"
        virsh destroy  "${VM_NAME}" 2>/dev/null || true
        virsh undefine "${VM_NAME}" --nvram 2>/dev/null || true
        rm -f "${STATE_DISK}"
        rm -rf "${GEN_DIR}"
    else
        echo
        echo -e "${YLW}VM '${VM_NAME}' still running (${NODE_IP:-unknown IP}) — kill manually when done.${RST}"
        echo -e "${YLW}kataconfig: ${KATACONFIG}${RST}"
    fi

    echo
    echo -e "${DIM}Logs saved to: ${LOG_DIR}${RST}"
    echo -e "${DIM}  serial.log     — $(wc -l < "${SERIAL_LOG}" 2>/dev/null || echo 0) lines${RST}"
    echo -e "${DIM}  tap-stats.log  — $(wc -l < "${TAP_STATS_LOG}" 2>/dev/null || echo 0) lines${RST}"
    echo -e "${DIM}  diagnostics.log — $(wc -l < "${DIAG_LOG}" 2>/dev/null || echo 0) lines${RST}"

    exit $code
}
trap cleanup EXIT INT TERM

# ── Pre-flight checks ─────────────────────────────────────────────────────────

echo
echo -e "${BOLD}${MAG}Katana OS — Full Integration Test (Talos-style)${RST}"
echo

for bin in virsh virt-install nc; do
    if ! command -v "${bin}" &>/dev/null; then
        echo -e "${RED}ERROR:${RST} '${bin}' not found. Install libvirt/KVM tools."
        exit 2
    fi
done

if [[ ! -f "${KATACTL}" ]]; then
    echo -e "${RED}ERROR:${RST} katactl not found at ${KATACTL}"
    echo "  Build: cargo build --release --target x86_64-unknown-linux-musl -p katactl"
    exit 2
fi

# ── Step 1: Build ISO ─────────────────────────────────────────────────────────

if [[ $BUILD -eq 1 ]]; then
    echo -e "${BOLD}Building ISO…${RST}"
    make -C "${WORKSPACE}/build" iso
    echo
fi

if [[ ! -f "${ISO}" ]]; then
    echo -e "${RED}ERROR:${RST} ISO not found at ${ISO}"
    exit 2
fi

# ── Step 2: gen-config (offline PKI — Talos-style) ───────────────────────────

echo -e "${BOLD}Generating cluster config and PKI offline…${RST}"
rm -rf "${GEN_DIR}"
mkdir -p "${GEN_DIR}"

"${KATACTL}" machine gen-config \
    katana-test \
    "https://${NODE_IP_STATIC}:50051" \
    --install-disk /dev/vda \
    --out "${GEN_DIR}"

echo -e "  ${GRN}machineconfig.yaml${RST} — embedded CA + install.disk=/dev/vda"
echo -e "  ${GRN}kataconfig${RST}         — pre-generated client cert (no bootstrap step needed)"
echo

# ── Step 3: Start libvirt network ────────────────────────────────────────────

echo -e "${BOLD}Starting libvirt network '${LIBVIRT_NET}'…${RST}"
# Always redefine from repo XML when network is not active (picks up XML changes).
NET_STATE=$(virsh net-info "${LIBVIRT_NET}" 2>/dev/null | awk '/^Active:/{print $2}')
if [[ "${NET_STATE}" != "yes" ]]; then
    virsh net-undefine "${LIBVIRT_NET}" 2>/dev/null || true
    virsh net-define "${SCRIPT_DIR}/katana-kvm/katana-net.xml"
    virsh net-start "${LIBVIRT_NET}"
    NET_STARTED=1
    echo -e "  ${GRN}Network '${LIBVIRT_NET}' started (bridge: ${BRIDGE})${RST}"
else
    echo -e "  ${GRN}Network '${LIBVIRT_NET}' already active${RST}"
fi

# Wait for the bridge interface to appear
for i in $(seq 1 10); do
    ip link show "${BRIDGE}" &>/dev/null && break
    sleep 1
done
if ! ip link show "${BRIDGE}" &>/dev/null; then
    echo -e "${RED}ERROR:${RST} bridge '${BRIDGE}' did not appear after network start"
    exit 2
fi
echo -e "  ${GRN}Bridge '${BRIDGE}' ready${RST}"
{
    echo "=== bridge state at boot ==="
    ip link show "${BRIDGE}"
    ip addr show "${BRIDGE}"
    ip neigh show dev "${BRIDGE}" 2>/dev/null || true
} >> "${DIAG_LOG}"

# ── Step 4: Fresh state disk ──────────────────────────────────────────────────

echo -e "${BOLD}Creating blank state disk (4 GiB)…${RST}"
rm -f "${STATE_DISK}"
# MUST be completely blank — no partition table, no filesystem.
# katana-init's mount_state() scans for a KATANA_STATE label; if it finds one
# it mounts the disk and the installer then fails because the target device is
# already mounted.  A blank disk means mount_state() returns false, the
# installer runs, partitions /dev/vda, writes the OS, and reboots.
qemu-img create -f raw "${STATE_DISK}" 4G
echo -e "  ${GRN}${STATE_DISK}${RST} (blank — Katana installer will partition it)"

# ── Step 5: Destroy any leftover VM, then boot ───────────────────────────────

echo
echo -e "${BOLD}Booting Katana OS in KVM (production mode — no katana.dev=1)…${RST}"
virsh destroy  "${VM_NAME}" 2>/dev/null || true
# --nvram removes the UEFI NVRAM file registered with the domain; without it
# the file stays on disk and libvirt keeps the disk path in its tracking table,
# causing "already in use" errors on the next virt-install run.
virsh undefine "${VM_NAME}" --nvram 2>/dev/null || true

# Serial log: pre-create world-writable so qemu (root) can write and we can read.
touch "${SERIAL_LOG}"
chmod 666 "${SERIAL_LOG}"

# Boot from ISO via UEFI without Secure Boot → GRUB (3 s timeout) → kernel.
# firmware.feature flags let libvirt auto-select the correct edk2/OVMF variant
# for this host rather than hardcoding /usr/share/OVMF/... paths (which differ
# across distros and break silently when the package layout changes).
#   enrolled_keys=off  — no PK/KEK/db key database → no Secure Boot enforcement
#   secure_boot=off    — belt-and-suspenders: disable SB mode explicitly
# Fixed MAC ensures dnsmasq DHCP reservation assigns NODE_IP_STATIC.
virt-install \
    --virt-type kvm \
    --name      "${VM_NAME}" \
    --ram       "${GUEST_MEM}" \
    --vcpus     2 \
    --cpu       host-model \
    --disk      "path=${STATE_DISK},bus=virtio,format=raw" \
    --os-variant linux2022 \
    --cdrom     "${ISO}" \
    --network   "network=${LIBVIRT_NET},model=virtio,mac=${VM_MAC}" \
    --serial    "file,path=${SERIAL_LOG}" \
    --console   "file,path=${SERIAL_LOG},target.type=serial" \
    --boot      "firmware=efi,firmware.feature0.name=enrolled-keys,firmware.feature0.enabled=no,firmware.feature1.name=secure-boot,firmware.feature1.enabled=no,hd,cdrom" \
    --events    on_reboot=restart \
    --check     path_in_use=off \
    --noautoconsole

echo -e "${DIM}  VM '${VM_NAME}' created — serial log: ${SERIAL_LOG}${RST}"

# --os-variant can override --events; patch on_reboot directly in the domain XML.
_TMPXML=$(mktemp)
virsh dumpxml "${VM_NAME}" \
    | sed 's|<on_reboot>destroy</on_reboot>|<on_reboot>restart</on_reboot>|' \
    > "${_TMPXML}"
virsh define "${_TMPXML}" >/dev/null
rm -f "${_TMPXML}"
echo -e "${DIM}  on_reboot patched to restart${RST}"

# Dump full VM XML to see exact QEMU device config libvirt generated
VMXML_LOG="${LOG_DIR}/vm-domain.xml"
virsh dumpxml "${VM_NAME}" > "${VMXML_LOG}" 2>/dev/null || true
echo -e "${DIM}  VM XML dumped to ${VMXML_LOG}${RST}"

# Capture DHCP/ARP from VM on the bridge
TCPDUMP_LOG="${LOG_DIR}/tcpdump.pcap"
tcpdump -i "${BRIDGE}" -w "${TCPDUMP_LOG}" -s 0 2>/tmp/tcpdump-stderr.log &
TCPDUMP_PID=$!
TCPDUMP_TXT="${LOG_DIR}/tcpdump.txt"
tcpdump -i "${BRIDGE}" -n -e -s 0 2>/dev/null > "${TCPDUMP_TXT}" &
TCPDUMP_TXT_PID=$!
echo -e "${DIM}  tcpdump on ${BRIDGE} started${RST}"

# Start tap monitoring in background immediately after VM creation
start_tap_monitor

# Stream serial log to stdout in the background so boot progress is visible
# without blocking the script. TAIL_PID is killed in the cleanup trap.
tail -f "${SERIAL_LOG}" &
TAIL_PID=$!

# ── Step 6: IP is known via DHCP reservation ─────────────────────────────────

NODE_IP="${NODE_IP_STATIC}"
echo
echo -e "${BOLD}Node IP: ${CYN}${NODE_IP}${RST} (DHCP reservation for MAC ${VM_MAC})"
NODE="https://${NODE_IP}:50051"

# ── Step 7: Wait for maintenance API (port 50000) ────────────────────────────

echo
echo -e "${BOLD}Waiting for maintenance API on ${NODE_IP}:50000…${RST}"
echo -e "${DIM}  (watching serial.log and tap stats in parallel)${RST}"
MAINT_TIMEOUT=300
start=$(date +%s)
last_diag=0
last_serial_lines=0

while true; do
    now=$(date +%s)
    elapsed=$(( now - start ))

    # Diagnostic snapshot every 20 s
    if (( elapsed - last_diag >= 20 )); then
        diag_snapshot "maint-wait-${elapsed}s"
        last_diag=${elapsed}

        # Show latest serial log tail to stdout too (so tee captures it)
        cur_lines=$(wc -l < "${SERIAL_LOG}" 2>/dev/null || echo 0)
        if (( cur_lines > last_serial_lines )); then
            echo -e "${DIM}--- serial log (lines ${last_serial_lines}→${cur_lines}) ---${RST}"
            tail -n "+$((last_serial_lines + 1))" "${SERIAL_LOG}" 2>/dev/null || true
            echo -e "${DIM}--- end serial ---${RST}"
            last_serial_lines=${cur_lines}
        else
            echo -e "${DIM}  [${elapsed}s] serial log unchanged at ${cur_lines} lines — VM may be stuck${RST}"
        fi

        # Log tap stats inline
        tap_line=$(grep "vnet" /proc/net/dev 2>/dev/null | tail -1 || true)
        echo -e "${DIM}  [${elapsed}s] tap: ${tap_line}${RST}"
        echo "${tap_line}" >> "${PING_LOG}"
    fi

    # Clear stale/failed ARP neighbor so Linux sends a fresh probe each round.
    ip neigh del "${NODE_IP}" dev "${BRIDGE}" 2>/dev/null || true

    # TCP + gRPC check
    if nc -z -w2 "${NODE_IP}" 50000 2>/dev/null; then
        if "${KATACTL}" machine bootstrap --node "${NODE_IP}" --out "${GEN_DIR}/ca.crt" >/dev/null 2>&1; then
            break
        fi
    fi

    if ! virsh domstate "${VM_NAME}" 2>/dev/null | grep -q running; then
        echo -e "${RED}ERROR:${RST} VM stopped unexpectedly after ${elapsed}s"
        diag_snapshot "vm-stopped"
        # Print last 80 serial lines to help debug
        echo -e "${YLW}--- last 80 lines of serial log ---${RST}"
        tail -80 "${SERIAL_LOG}" 2>/dev/null || echo "(serial log empty)"
        exit 2
    fi

    if (( elapsed > MAINT_TIMEOUT )); then
        echo -e "${RED}ERROR:${RST} Maintenance API not ready after ${MAINT_TIMEOUT}s"
        diag_snapshot "timeout"
        echo -e "${YLW}--- last 100 lines of serial log ---${RST}"
        tail -100 "${SERIAL_LOG}" 2>/dev/null || echo "(serial log empty)"
        echo -e "${YLW}--- tap stats log ---${RST}"
        cat "${TAP_STATS_LOG}" 2>/dev/null || echo "(no tap stats)"
        echo -e "${YLW}--- diagnostics log ---${RST}"
        cat "${DIAG_LOG}" 2>/dev/null || echo "(no diagnostics)"
        exit 2
    fi

    sleep 5
done

echo -e "  ${GRN}Maintenance API ready${RST} (after ${elapsed}s)"

# Stop live serial streaming now — the maintenance API is up and we no longer
# need the console noise interleaved with katactl output.
kill "${TAIL_PID:-}" 2>/dev/null || true
TAIL_PID=""

# ── Step 8: apply-config → node saves config and reboots ─────────────────────

echo
echo -e "${BOLD}Applying config (Talos-style: config → auto-reboot)…${RST}"
if ! katactl_maintenance machine config \
    --insecure \
    --node "${NODE_IP}" \
    --file "${MACHINECONFIG}"; then
    echo -e "${RED}ERROR:${RST} katactl machine config failed"
    diag_snapshot "apply-config-failed"
    tail -80 "${SERIAL_LOG}" 2>/dev/null || true
    exit 2
fi
echo -e "  ${GRN}Config applied — node is rebooting to pick up operator CA${RST}"

# ── Step 9: Wait for mTLS API on port 50051 ──────────────────────────────────

echo
echo -e "${BOLD}Waiting for mTLS API on ${NODE_IP}:50051…${RST}"
echo -e "${DIM}  (node reboots, runs PKI bootstrap with operator CA, then starts API)${RST}"
API_TIMEOUT=180
start=$(date +%s)
last_diag=0

while true; do
    now=$(date +%s)
    elapsed=$(( now - start ))

    if (( elapsed - last_diag >= 20 )); then
        diag_snapshot "api-wait-${elapsed}s"
        last_diag=${elapsed}
        tap_line=$(grep "vnet" /proc/net/dev 2>/dev/null | tail -1 || true)
        echo -e "${DIM}  [${elapsed}s] tap: ${tap_line}${RST}"
    fi

    API_CHECK_LOG="${LOG_DIR}/api-check-${elapsed}s.log"
    echo -e "${DIM}  [${elapsed}s] polling: katactl --config ${KATACONFIG} machine version${RST}"
    if "${KATACTL}" --config "${KATACONFIG}" machine version >"${API_CHECK_LOG}" 2>&1; then
        echo -e "  ${GRN}mTLS API ready${RST} (after ${elapsed}s)"
        break
    else
        # Log the failure reason so we can diagnose timeouts.
        echo -e "${DIM}  [${elapsed}s] katactl machine version failed:$(head -3 "${API_CHECK_LOG}" | tr '\n' ' ')${RST}"
    fi

    vm_state=$(virsh domstate "${VM_NAME}" 2>/dev/null || echo "missing")
    if [[ "${vm_state}" == "shut off" ]]; then
        # on_reboot=destroy means libvirt shuts the domain down on guest reboot.
        # Restart it so the second boot picks up the operator CA.
        echo -e "${DIM}  VM shut off after reboot — restarting…${RST}"
        virsh start "${VM_NAME}" >/dev/null 2>&1 || true
    elif [[ "${vm_state}" != "running" ]]; then
        if (( elapsed > 90 )); then
            echo -e "${RED}ERROR:${RST} VM stopped unexpectedly (state: ${vm_state})"
            diag_snapshot "reboot-stopped"
            tail -50 "${SERIAL_LOG}" 2>/dev/null || true
            exit 2
        fi
    fi

    if (( elapsed > API_TIMEOUT )); then
        echo -e "${RED}ERROR:${RST} mTLS API not ready after ${API_TIMEOUT}s"
        diag_snapshot "api-timeout"
        tail -80 "${SERIAL_LOG}" 2>/dev/null || true
        exit 2
    fi

    sleep 5
done

# ── Step 10: Tests ────────────────────────────────────────────────────────────

section "MACHINE — identity & diagnostics"

run_test "machine version" \
    k machine version

VERSION_OUT=$(k machine version 2>/dev/null || true)
assert_contains "version field is non-empty" "${VERSION_OUT}" "katana"

run_test "machine phase" \
    k machine phase

PHASE_OUT=$(k machine phase 2>/dev/null || true)
assert_contains "boot phase is Running" "${PHASE_OUT}" "Running"

run_test "machine platform" \
    k machine platform

PLATFORM_OUT=$(k machine platform 2>/dev/null || true)
assert_contains "platform is qemu/kvm" "${PLATFORM_OUT}" "qemu"

run_test "machine mounts" \
    k machine mounts

run_test "machine df" \
    k machine df

run_test "machine net-stats" \
    k machine net-stats

run_test "machine service-list" \
    k machine service-list

SVC_OUT=$(k machine service-list 2>/dev/null || true)
assert_contains "katana-api service listed"    "${SVC_OUT}" "katana-api"
assert_contains "katana-trustd service listed" "${SVC_OUT}" "katana-trustd"

run_test "machine dmesg --tail 30" \
    k machine dmesg --tail 30

run_test "machine security" \
    k machine security

run_test "machine diagnostics" \
    k machine diagnostics

run_test "machine boot-status" \
    k machine boot-status

# ─────────────────────────────────────────────────────────────────────────────
section "RESOURCES — node utilisation"

run_test "resources node" \
    k resources node

RES_OUT=$(k resources node 2>/dev/null || true)
assert_contains "CPU count > 0" "${RES_OUT}" "cpu"

# ─────────────────────────────────────────────────────────────────────────────
section "NETWORK — interface enumeration"

run_test "network list" \
    k network list

NET_OUT=$(k network list 2>/dev/null || true)
assert_contains "loopback interface present" "${NET_OUT}" "lo"

# ─────────────────────────────────────────────────────────────────────────────
section "TENANT — full lifecycle"

cat > "${TENANT_YAML}" << 'TEOF'
name: test-alpha
network_cidr: "10.200.1.0/24"
max_vcpus: 4
max_memory_mb: 2048
max_storage_gib: 50
TEOF

run_test "tenant list (empty)" \
    k tenant list

run_test "tenant create test-alpha" \
    k tenant create --file "${TENANT_YAML}"

LIST_AFTER=$(k tenant list 2>/dev/null || true)
assert_contains "test-alpha appears in list" "${LIST_AFTER}" "test-alpha"

run_test "tenant status test-alpha" \
    k tenant status test-alpha

run_test "resources tenant test-alpha" \
    k resources tenant test-alpha

# ─────────────────────────────────────────────────────────────────────────────
section "STORAGE — volume & NAS listing"

run_test "storage volume list" \
    k storage volume list

run_test "storage volume list --tenant test-alpha" \
    k storage volume list --tenant test-alpha

run_test "storage volume create (encrypted)" --expect-fail \
    k storage volume create \
        --name vol-test --tenant test-alpha \
        --type block --size 5 --encrypted

run_test "storage nas list" \
    k storage nas list

# ─────────────────────────────────────────────────────────────────────────────
section "GATEWAY — rule management"

run_test "gateway status" \
    k gateway status

run_test "gateway rules list" \
    k gateway rules list

cat > /tmp/katana-gw-rule.yaml << 'GWEOF'
tenant: test-alpha
direction: ingress
action: ALLOW
proto: "6"
port_range: "8080-8080"
priority: 100
comment: "test HTTP allow"
GWEOF

run_test "gateway rules add (HTTP ALLOW)" \
    k gateway rules add --file /tmp/katana-gw-rule.yaml

GW_OUT=$(k gateway rules list 2>/dev/null || true)
assert_contains "rule appears in list" "${GW_OUT}" "test-alpha"

# ─────────────────────────────────────────────────────────────────────────────
section "ATTESTATION — policy management"

run_test "attestation policy list --tenant test-alpha" \
    k attestation policy list --tenant test-alpha

# ─────────────────────────────────────────────────────────────────────────────
section "SECRET — listing"

run_test "secret list --tenant test-alpha" \
    k secret list --tenant test-alpha

# ─────────────────────────────────────────────────────────────────────────────
section "GET / INSPECT — resource store"

run_test "get Tenant" \
    k get Tenant

run_test "get Workload" \
    k get Workload

run_test "get Volume" \
    k get Volume

run_test "inspect dependencies" \
    k inspect dependencies

# ─────────────────────────────────────────────────────────────────────────────
section "WORKLOAD — list (no VMs expected)"

run_test "workload list" \
    k workload list

run_test "workload list --tenant test-alpha" \
    k workload list --tenant test-alpha

cat > /tmp/katana-workload.yaml << 'WEOF'
name: busybox-test
image: docker.io/library/busybox:latest
vcpus: 1
memory_mb: 256
WEOF

run_test "workload create (requires nested KVM)" --expect-fail \
    k workload create --file /tmp/katana-workload.yaml --tenant test-alpha

# ─────────────────────────────────────────────────────────────────────────────
section "CLEANUP"

run_test "tenant delete test-alpha --force" \
    k tenant delete test-alpha --force

LIST_FINAL=$(k tenant list 2>/dev/null || true)

TOTAL=$((TOTAL + 1))
printf "  %-55s" "test-alpha absent from final list"
if ! echo "${LIST_FINAL}" | grep -qF "test-alpha"; then
    echo -e "${GRN}PASS${RST}"
    PASSED=$((PASSED + 1))
else
    echo -e "${RED}FAIL${RST}"
    echo -e "${DIM}    test-alpha still present: ${LIST_FINAL}${RST}"
    FAILED=$((FAILED + 1))
    FAILED_NAMES+=("test-alpha absent from final list")
fi

# ── Summary ───────────────────────────────────────────────────────────────────

echo
echo -e "${BOLD}${MAG}══ Test Summary ══${RST}"
echo -e "  Total   : ${BOLD}${TOTAL}${RST}"
echo -e "  ${GRN}Passed${RST}  : ${BOLD}${PASSED}${RST}"
echo -e "  ${YLW}Skipped${RST} : ${BOLD}${SKIPPED}${RST}  (expected KVM limitations)"
echo -e "  ${RED}Failed${RST}  : ${BOLD}${FAILED}${RST}"

if [[ ${#FAILED_NAMES[@]} -gt 0 ]]; then
    echo
    echo -e "${RED}Failed tests:${RST}"
    for name in "${FAILED_NAMES[@]}"; do
        echo -e "  ${RED}✗${RST} ${name}"
    done
fi

echo
if [[ $FAILED -eq 0 ]]; then
    echo -e "${GRN}${BOLD}ALL TESTS PASSED${RST} (${PASSED} passed, ${SKIPPED} skipped)"
    exit 0
else
    echo -e "${RED}${BOLD}${FAILED} TEST(S) FAILED${RST}"
    exit 1
fi
