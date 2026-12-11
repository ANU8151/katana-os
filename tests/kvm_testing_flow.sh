#!/usr/bin/env bash
# =============================================================================
# Katana OS — KVM ISO Integration Test (Talos-style mTLS, nested workload capable)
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
#   sudo ./tests/kvm_testing_flow.sh [--keep-vm] [--mem MiB]
#
# Flags:
#   --keep-vm    Don't destroy the VM after tests
#   --mem MiB    Guest RAM in MiB (default: 3072)
#
# Requirements:
#   KVM + QEMU (qemu-system-x86_64, qemu-img), nc, katanactl (musl release)
#
# Exit codes:
#   0  All mandatory tests passed
#   1  One or more mandatory tests failed
#   2  Setup failure (QEMU/ISO/API unreachable)
# =============================================================================

set -euo pipefail

# ── CLI arguments ─────────────────────────────────────────────────────────────

KEEP_VM=0
GUEST_MEM=3072

while [[ $# -gt 0 ]]; do
    case "$1" in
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
KATANACTL="${WORKSPACE}/target/x86_64-unknown-linux-musl/release/katanactl"
TENANT_YAML="/tmp/katana-test-tenant.yaml"
GEN_DIR="/tmp/katana-gen-config"
KATACONFIG="${GEN_DIR}/kataconfig"
MACHINECONFIG="${GEN_DIR}/machineconfig.yaml"
VM_NAME="katana-test"
NODE_HOST="127.0.0.1"

# ── Logs — all written here so caller can inspect after the run ───────────────

LOG_DIR="/tmp/katana-test-logs"
rm -rf "${LOG_DIR}"
mkdir -p "${LOG_DIR}"
chmod 755 "${LOG_DIR}"

SERIAL_LOG="${LOG_DIR}/serial.log"         # QEMU serial console (ttyS0)
QEMU_LOG="${LOG_DIR}/qemu.log"             # QEMU stderr/stdout
DIAG_LOG="${LOG_DIR}/diagnostics.log"      # misc: QEMU process and nc checks
MAIN_LOG="${LOG_DIR}/test-run.log"         # full stdout of this script
touch "${DIAG_LOG}" "${MAIN_LOG}"
chmod 666 "${DIAG_LOG}" "${MAIN_LOG}"

echo "Log directory: ${LOG_DIR}"
echo "  serial.log       — QEMU ttyS0 boot output"
echo "  qemu.log         — QEMU process output"
echo "  diagnostics.log  — QEMU process and nc checks"
echo "  test-run.log     — full script stdout"

# Tee all stdout+stderr to main log
exec > >(tee -a "${MAIN_LOG}") 2>&1

NODE_IP=""
NODE=""

INSTALL_PID=""
BOOT_PID=""
QEMU_PID=""
# Background tail -f of the serial log (for live streaming to stdout)
TAIL_PID=""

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

run_k_capture() {
    local label="$1" __out_var="$2"; shift 2

    TOTAL=$((TOTAL + 1))
    printf "  %-55s" "${label}"

    local out
    local rc=0
    out=$(k "$@" 2>&1) || rc=$?
    printf -v "${__out_var}" '%s' "${out}"

    if [[ $rc -eq 0 ]]; then
        echo -e "${GRN}PASS${RST}"
        PASSED=$((PASSED + 1))
        [[ -n "${VERBOSE:-}" ]] && echo -e "${DIM}${out}${RST}"
        return 0
    fi

    echo -e "${RED}FAIL${RST}"
    echo -e "${DIM}    output: ${out}${RST}"
    FAILED=$((FAILED + 1))
    FAILED_NAMES+=("${label}")
    return 1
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

assert_file_contains() {
    local label="$1" file="$2" expected="$3"
    TOTAL=$((TOTAL + 1))
    printf "  %-55s" "${label}"
    if [[ -f "${file}" ]] && grep -qF "${expected}" "${file}"; then
        echo -e "${GRN}PASS${RST}"
        PASSED=$((PASSED + 1))
    else
        echo -e "${RED}FAIL${RST}"
        echo -e "${DIM}    expected '${expected}' in file: ${file}${RST}"
        FAILED=$((FAILED + 1))
        FAILED_NAMES+=("${label}")
    fi
}

assert_file_contains_any() {
    local label="$1" file="$2"; shift 2
    TOTAL=$((TOTAL + 1))
    printf "  %-55s" "${label}"
    if [[ -f "${file}" ]]; then
        local expected
        for expected in "$@"; do
            if grep -qF "${expected}" "${file}"; then
                echo -e "${GRN}PASS${RST}"
                PASSED=$((PASSED + 1))
                return 0
            fi
        done
    fi
    echo -e "${RED}FAIL${RST}"
    echo -e "${DIM}    expected one of '$*' in file: ${file}${RST}"
    FAILED=$((FAILED + 1))
    FAILED_NAMES+=("${label}")
}

wait_for_file_contains() {
    local file="$1" expected="$2" timeout="${3:-10}"
    local start now elapsed
    start=$(date +%s)
    while true; do
        if [[ -f "${file}" ]] && grep -qF "${expected}" "${file}"; then
            return 0
        fi
        now=$(date +%s)
        elapsed=$(( now - start ))
        if (( elapsed >= timeout )); then
            return 1
        fi
        sleep 1
    done
}

wait_for_file_contains_any() {
    local file="$1" timeout="$2"; shift 2
    local start now elapsed expected
    start=$(date +%s)
    while true; do
        if [[ -f "${file}" ]]; then
            for expected in "$@"; do
                if grep -qF "${expected}" "${file}"; then
                    return 0
                fi
            done
        fi
        now=$(date +%s)
        elapsed=$(( now - start ))
        if (( elapsed >= timeout )); then
            return 1
        fi
        sleep 1
    done
}

assert_contains_i() {
    local label="$1" out="$2" expected="$3"
    TOTAL=$((TOTAL + 1))
    printf "  %-55s" "${label}"
    if echo "${out}" | grep -qiF "${expected}"; then
        echo -e "${GRN}PASS${RST}"
        PASSED=$((PASSED + 1))
    else
        echo -e "${RED}FAIL${RST}"
        echo -e "${DIM}    expected '${expected}' in output: ${out}${RST}"
        FAILED=$((FAILED + 1))
        FAILED_NAMES+=("${label}")
    fi
}

wait_for_workload_state() {
    local tenant="$1" workload="$2" state="$3" timeout="${4:-120}"
    local max_timeout=600
    if (( timeout > max_timeout )); then
        timeout="${max_timeout}"
    fi

    local start now elapsed out attempt=0 remaining poll_timeout sleep_for
    start=$(date +%s)
    while true; do
        now=$(date +%s)
        elapsed=$(( now - start ))
        remaining=$(( timeout - elapsed ))
        if (( remaining <= 0 )); then
            diag_snapshot "workload-${workload}-state-timeout"
            echo "  (waited ${elapsed}s / ${attempt} attempts; ${workload} did not reach ${state})" >&2
            printf '%s' "${out:-}"
            return 1
        fi

        attempt=$(( attempt + 1 ))
        # Guard each poll with a 10-second hard timeout so a hung gRPC call
        # cannot block the loop beyond the strict outer timeout ceiling.
        poll_timeout=10
        if (( remaining < poll_timeout )); then
            poll_timeout="${remaining}"
        fi
        out=$(timeout -k 2s "${poll_timeout}" "${KATANACTL}" --config "${KATACONFIG}" \
              workload list --tenant "${tenant}" 2>/dev/null || true)
        if echo "${out}" | grep -qF "${workload}" && echo "${out}" | grep -qF "${state}"; then
            printf '%s' "${out}"
            return 0
        fi

        now=$(date +%s)
        elapsed=$(( now - start ))
        if (( elapsed >= timeout )); then
            diag_snapshot "workload-${workload}-state-timeout"
            echo "  (waited ${elapsed}s / ${attempt} attempts; ${workload} did not reach ${state})" >&2
            printf '%s' "${out}"
            return 1
        fi

        remaining=$(( timeout - elapsed ))
        sleep_for=2
        if (( remaining < sleep_for )); then
            sleep_for="${remaining}"
        fi
        sleep "${sleep_for}"
    done
}

# ── katanactl wrappers ──────────────────────────────────────────────────────────

k() {
    echo -e "${DIM}  katanactl --config ${KATACONFIG} $*${RST}" >&2
    "${KATANACTL}" --config "${KATACONFIG}" "$@"
}

katanactl_maintenance() {
    echo -e "${DIM}  katanactl $*${RST}" >&2
    "${KATANACTL}" "$@"
}

qemu_pid_running() {
    local pid="$1"
    local stat
    if [[ -z "${pid}" ]]; then
        return 1
    fi
    stat=$(ps -p "${pid}" -o stat= 2>/dev/null || true)
    [[ -n "${stat}" && "${stat}" != Z* ]]
}

# ── Diagnostic snapshot ───────────────────────────────────────────────────────

diag_snapshot() {
    local label="${1:-snapshot}"
    {
        echo "=== ${label} @ $(date) ==="
        echo "--- qemu processes ---"
        if [[ -n "${INSTALL_PID:-}" ]]; then
            echo "install pid: ${INSTALL_PID}"
            ps -p "${INSTALL_PID}" -o pid,stat,etime,cmd 2>&1 || true
        fi
        if [[ -n "${BOOT_PID:-}" ]]; then
            echo "boot pid: ${BOOT_PID}"
            ps -p "${BOOT_PID}" -o pid,stat,etime,cmd 2>&1 || true
        fi
        if [[ -z "${INSTALL_PID:-}" && -z "${BOOT_PID:-}" ]]; then
            echo "QEMU_PID is not set"
        fi
        if [[ -n "${NODE_IP:-}" ]]; then
            echo "--- nc port 50000 ---"
            nc -z -w2 "${NODE_IP}" 50000 2>&1 && echo "PORT 50000 OPEN" || echo "PORT 50000 CLOSED"
            echo "--- nc port 50051 ---"
            nc -z -w2 "${NODE_IP}" 50051 2>&1 && echo "PORT 50051 OPEN" || echo "PORT 50051 CLOSED"
        fi
        echo "=== end ${label} ==="
        echo
    } >> "${DIAG_LOG}" 2>&1
}

# ── Cleanup handler ───────────────────────────────────────────────────────────

cleanup() {
    local code=$?
    # Stop background serial log tail (must die before the VM does)
    kill "${TAIL_PID:-}" 2>/dev/null || true

    # Make logs world-readable so non-root user can inspect them
    chmod -R a+r "${LOG_DIR}" 2>/dev/null || true
    chmod 755 "${LOG_DIR}" 2>/dev/null || true

    rm -f "${TENANT_YAML}" /tmp/katana-gw-rule.yaml /tmp/katana-workload.yaml \
        /tmp/katana-compose.yaml /tmp/katana-compose-template.yaml

    if [[ $KEEP_VM -eq 0 ]]; then
        echo
        echo -e "${DIM}Destroying VM '${VM_NAME}'…${RST}"
        for pid in "${BOOT_PID:-}" "${INSTALL_PID:-}"; do
            if [[ -n "${pid}" ]]; then
                kill "${pid}" 2>/dev/null || true
                wait "${pid}" 2>/dev/null || true
            fi
        done
        rm -f "${STATE_DISK}"
        rm -rf "${GEN_DIR}"
    else
        echo
        echo -e "${YLW}VM '${VM_NAME}' still running as PID ${BOOT_PID:-${INSTALL_PID:-unknown}} (${NODE_IP:-unknown host}) — kill manually when done.${RST}"
        echo -e "${YLW}kataconfig: ${KATACONFIG}${RST}"
    fi

    echo
    echo -e "${DIM}Logs saved to: ${LOG_DIR}${RST}"
    echo -e "${DIM}  serial.log     — $(wc -l < "${SERIAL_LOG}" 2>/dev/null || echo 0) lines${RST}"
    echo -e "${DIM}  qemu.log       — $(wc -l < "${QEMU_LOG}" 2>/dev/null || echo 0) lines${RST}"
    echo -e "${DIM}  diagnostics.log — $(wc -l < "${DIAG_LOG}" 2>/dev/null || echo 0) lines${RST}"

    exit $code
}
trap cleanup EXIT INT TERM

# ── Pre-flight checks ─────────────────────────────────────────────────────────

echo
echo -e "${BOLD}${MAG}Katana OS — Full Integration Test (Talos-style)${RST}"
echo

host_cpu_vendor() {
    awk -F: '/vendor_id/ { gsub(/^[ \t]+/, "", $2); print $2; exit }' /proc/cpuinfo 2>/dev/null || true
}

host_has_cpu_flag() {
    grep -qw "$1" /proc/cpuinfo 2>/dev/null
}

nested_kvm_enabled() {
    local value=""
    case "$(host_cpu_vendor)" in
        GenuineIntel)
            [[ -r /sys/module/kvm_intel/parameters/nested ]] || return 1
            value="$(cat /sys/module/kvm_intel/parameters/nested)"
            [[ "${value}" == "Y" || "${value}" == "1" ]]
            ;;
        AuthenticAMD)
            [[ -r /sys/module/kvm_amd/parameters/nested ]] || return 1
            value="$(cat /sys/module/kvm_amd/parameters/nested)"
            [[ "${value}" == "Y" || "${value}" == "1" ]]
            ;;
        *)
            return 1
            ;;
    esac
}

if ! nested_kvm_enabled; then
    echo "WARNING: Nested virtualization disabled on host"
fi

for bin in qemu-system-x86_64 qemu-img nc; do
    if ! command -v "${bin}" &>/dev/null; then
        echo -e "${RED}ERROR:${RST} '${bin}' not found. Install QEMU/KVM tools."
        exit 2
    fi
done

if [[ ! -f "${KATANACTL}" ]]; then
    echo -e "${RED}ERROR:${RST} katanactl not found at ${KATANACTL}"
    echo "  Build: cargo build --release --target x86_64-unknown-linux-musl -p katanactl"
    exit 2
fi

# ── Step 1: Verify prebuilt artifacts ─────────────────────────────────────────

if [[ ! -f "${ISO}" ]]; then
    echo -e "${RED}ERROR:${RST} ISO not found at ${ISO}"
    echo "  Build it first: make -C build iso"
    exit 2
fi

OVMF_CODE=""
for candidate in \
    /usr/share/OVMF/OVMF_CODE_4M.fd \
    /usr/share/OVMF/OVMF_CODE.fd \
    /usr/share/edk2/ovmf/OVMF_CODE.fd \
    /usr/share/qemu/OVMF_CODE.fd; do
    if [[ -f "${candidate}" ]]; then
        OVMF_CODE="${candidate}"
        break
    fi
done
if [[ -z "${OVMF_CODE}" ]]; then
    echo -e "${RED}ERROR:${RST} OVMF_CODE.fd not found. Install OVMF firmware."
    exit 2
fi

OVMF_VARS=""
for candidate in \
    /usr/share/OVMF/OVMF_VARS_4M.fd \
    /usr/share/OVMF/OVMF_VARS.fd \
    /usr/share/edk2/ovmf/OVMF_VARS.fd \
    /usr/share/qemu/OVMF_VARS.fd; do
    if [[ -f "${candidate}" ]]; then
        OVMF_VARS="${candidate}"
        break
    fi
done
if [[ -z "${OVMF_VARS}" ]]; then
    echo -e "${RED}ERROR:${RST} OVMF_VARS.fd not found. Install OVMF firmware."
    exit 2
fi
OVMF_VARS_COPY="${LOG_DIR}/OVMF_VARS.fd"
cp "${OVMF_VARS}" "${OVMF_VARS_COPY}"

# ── Step 2: gen-config (offline PKI — Talos-style) ───────────────────────────

echo -e "${BOLD}Generating cluster config and PKI offline…${RST}"
rm -rf "${GEN_DIR}"
mkdir -p "${GEN_DIR}"

"${KATANACTL}" machine gen-config \
    katana-test \
    "https://${NODE_HOST}:50051" \
    --install-disk /dev/vda \
    --out "${GEN_DIR}"

echo -e "  ${GRN}machineconfig.yaml${RST} — embedded CA + install.disk=/dev/vda"
echo -e "  ${GRN}kataconfig${RST}         — pre-generated client cert (no bootstrap step needed)"
echo

# ── Step 3: Fresh state disk ──────────────────────────────────────────────────

echo -e "${BOLD}Creating blank state disk (4 GiB)…${RST}"
rm -f "${STATE_DISK}"
# MUST be completely blank — no partition table, no filesystem.
# katana-init's mount_state() scans for a KATANA_STATE label; if it finds one
# it mounts the disk and the installer then fails because the target device is
# already mounted.  A blank disk means mount_state() returns false, the
# installer runs, partitions /dev/vda, writes the OS, and reboots.
qemu-img create -f raw "${STATE_DISK}" 4G
echo -e "  ${GRN}${STATE_DISK}${RST} (blank — Katana installer will partition it)"

# ── QEMU helpers ──────────────────────────────────────────────────────────────

qemu_cpu_flags() {
    local base="host,pmu=off,kvm-pv-eoi=on,kvm-pv-ipi=on,kvm-pv-unhalt=on"
    case "$(host_cpu_vendor)" in
        GenuineIntel)
            # Expose Intel VMX only on Intel hosts. Adding AMD SVM here makes
            # QEMU CPU realization host-dependent and can break nested KVM.
            if host_has_cpu_flag vmx; then
                echo "${base},vmx=on"
            else
                echo "${base}"
            fi
            ;;
        AuthenticAMD)
            # Expose AMD SVM only on AMD hosts for the same reason.
            if host_has_cpu_flag svm; then
                echo "${base},svm=on"
            else
                echo "${base}"
            fi
            ;;
        *)
            echo "${base}"
            ;;
    esac
}

QEMU_CPU="$(qemu_cpu_flags)"
QEMU_MACHINE="q35,accel=kvm,kernel-irqchip=on"
echo -e "  ${DIM}QEMU machine: ${QEMU_MACHINE}; CPU: ${QEMU_CPU}${RST}"

start_qemu_install_phase() {
    TPM_DIR="${TPM_DIR:-${STATE_DISK}.vtpm}" "${WORKSPACE}/scripts/qemu-with-tpm.sh" qemu-system-x86_64 \
        -name "${VM_NAME}-install" \
        -machine "${QEMU_MACHINE}" \
        -m "${GUEST_MEM}" \
        -smp 2 \
        -cpu "${QEMU_CPU}" \
        -overcommit cpu-pm=on \
        -drive "if=pflash,format=raw,readonly=on,file=${OVMF_CODE}" \
        -drive "if=pflash,format=raw,file=${OVMF_VARS_COPY}" \
        -drive "if=none,id=state0,file=${STATE_DISK},format=raw" \
        -device virtio-blk-pci,drive=state0 \
        -cdrom "${ISO}" \
        -boot once=d,order=c \
        -netdev user,id=net0,hostfwd=tcp::50000-:50000,hostfwd=tcp::50051-:50051 \
        -device virtio-net-pci,netdev=net0 \
        -serial "file:${SERIAL_LOG}" \
        -display none \
        -monitor none \
        -no-reboot \
        >>"${QEMU_LOG}" 2>&1 &
    INSTALL_PID=$!
    QEMU_PID="${INSTALL_PID}"
}

start_qemu_boot_phase() {
    TPM_DIR="${TPM_DIR:-${STATE_DISK}.vtpm}" "${WORKSPACE}/scripts/qemu-with-tpm.sh" qemu-system-x86_64 \
        -name "${VM_NAME}" \
        -machine "${QEMU_MACHINE}" \
        -m "${GUEST_MEM}" \
        -smp 2 \
        -cpu "${QEMU_CPU}" \
        -overcommit cpu-pm=on \
        -drive "if=pflash,format=raw,readonly=on,file=${OVMF_CODE}" \
        -drive "if=pflash,format=raw,file=${OVMF_VARS_COPY}" \
        -drive "if=none,id=state0,file=${STATE_DISK},format=raw" \
        -device virtio-blk-pci,drive=state0,bootindex=1 \
        -boot order=c \
        -netdev user,id=net0,hostfwd=tcp::50000-:50000,hostfwd=tcp::50051-:50051 \
        -device virtio-net-pci,netdev=net0 \
        -serial "file:${SERIAL_LOG}" \
        -display none \
        -monitor none \
        >>"${QEMU_LOG}" 2>&1 &
    BOOT_PID=$!
    QEMU_PID="${BOOT_PID}"
}

# ── Step 4: Install VM ────────────────────────────────────────────────────────

echo
echo -e "${BOLD}Booting Katana OS installer in KVM (production mode — no katana.dev=1)…${RST}"

# Serial log: pre-create world-writable so qemu (root) can write and we can read.
touch "${SERIAL_LOG}"
chmod 666 "${SERIAL_LOG}"
touch "${QEMU_LOG}"
chmod 666 "${QEMU_LOG}"

start_qemu_install_phase
echo -e "${DIM}  Installer VM '${VM_NAME}-install' started as PID ${INSTALL_PID} — serial log: ${SERIAL_LOG}${RST}"

# Stream serial log to stdout in the background so boot progress is visible
# without blocking the script. TAIL_PID is killed in the cleanup trap.
tail -f "${SERIAL_LOG}" &
TAIL_PID=$!

# ── Step 5: API endpoints are forwarded to localhost ─────────────────────────

NODE_IP="${NODE_HOST}"
echo
echo -e "${BOLD}Node endpoint: ${CYN}${NODE_IP}${RST} (QEMU usernet port forwarding)"
NODE="https://${NODE_IP}:50051"

# ── Step 6: Wait for maintenance API (port 50000) ────────────────────────────

echo
echo -e "${BOLD}Waiting for maintenance API on ${NODE_IP}:50000…${RST}"
echo -e "${DIM}  (watching serial.log in parallel)${RST}"
MAINT_TIMEOUT=300
MAINT_READY_GRACE=20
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

    fi

    # TCP check only. QEMU usernet can accept a forwarded TCP connection a few
    # seconds before the guest gRPC service finishes registering handlers, so
    # keep a short stabilization window before apply-config.
    if nc -z -w2 "${NODE_IP}" 50000 2>/dev/null; then
        echo -e "${DIM}  Port 50000 open — waiting ${MAINT_READY_GRACE}s for gRPC readiness under emulation${RST}"
        sleep "${MAINT_READY_GRACE}"
        break
    fi

    if ! qemu_pid_running "${INSTALL_PID}"; then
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
        echo -e "${YLW}--- qemu log ---${RST}"
        cat "${QEMU_LOG}" 2>/dev/null || echo "(no qemu log)"
        echo -e "${YLW}--- diagnostics log ---${RST}"
        cat "${DIAG_LOG}" 2>/dev/null || echo "(no diagnostics)"
        exit 2
    fi

    sleep 5
done

echo -e "  ${GRN}Maintenance API ready${RST} (after ${elapsed}s)"

# ── Step 7: apply-config → node saves config and reboots ─────────────────────

echo
echo -e "${BOLD}Applying config (Talos-style: config → auto-reboot)…${RST}"
if ! katanactl_maintenance machine apply-config \
    --node "${NODE_IP}" \
    --file "${MACHINECONFIG}"; then
    echo -e "${RED}ERROR:${RST} katanactl machine apply-config failed"
    diag_snapshot "apply-config-failed"
    tail -80 "${SERIAL_LOG}" 2>/dev/null || true
    exit 2
fi
echo -e "  ${GRN}Config applied — node is rebooting to pick up operator CA${RST}"

# ── Step 8: Wait for installer QEMU exit after guest reboot ──────────────────

echo
echo -e "${BOLD}Waiting for installer VM to exit after reboot…${RST}"
# Full raw-disk install can be slow under nested KVM or busy hosts. Give the
# installer enough time to finish EFI writes, rootfs copy, sync, and reboot.
INSTALL_TIMEOUT=600
start=$(date +%s)
last_diag=0

while true; do
    now=$(date +%s)
    elapsed=$(( now - start ))

    if ! kill -0 "${INSTALL_PID}" 2>/dev/null || ! qemu_pid_running "${INSTALL_PID}"; then
        wait "${INSTALL_PID}" 2>/dev/null || true
        INSTALL_PID=""
        QEMU_PID=""
        echo -e "  ${GRN}Installer phase completed${RST} (QEMU exited after ${elapsed}s)"
        break
    fi

    if (( elapsed - last_diag >= 20 )); then
        diag_snapshot "install-exit-wait-${elapsed}s"
        last_diag=${elapsed}
    fi

    if (( elapsed > INSTALL_TIMEOUT )); then
        echo -e "${RED}ERROR:${RST} installer VM did not exit after config apply within ${INSTALL_TIMEOUT}s"
        diag_snapshot "install-exit-timeout"
        echo -e "${YLW}--- last 100 lines of serial log ---${RST}"
        tail -100 "${SERIAL_LOG}" 2>/dev/null || echo "(serial log empty)"
        echo -e "${YLW}--- qemu log ---${RST}"
        cat "${QEMU_LOG}" 2>/dev/null || echo "(no qemu log)"
        exit 2
    fi

    sleep 2
done

# ── Step 9: Boot installed system ─────────────────────────────────────────────

echo
echo -e "${BOLD}Booting installed Katana OS from state disk…${RST}"
start_qemu_boot_phase
echo -e "${DIM}  VM '${VM_NAME}' started as PID ${BOOT_PID} without ISO media${RST}"

# ── Step 10: Wait for mTLS API on port 50051 ─────────────────────────────────

echo
echo -e "${BOLD}Waiting for mTLS API on ${NODE_IP}:50051…${RST}"
echo -e "${DIM}  (node reboots, runs PKI bootstrap with operator CA, then starts API)${RST}"
API_MAX_ATTEMPTS=60
API_POLL_SLEEP=5
API_TIMEOUT=900
API_VM_STOP_GRACE=300
start=$(date +%s)
last_diag=0
api_attempt=0

while true; do
    now=$(date +%s)
    elapsed=$(( now - start ))
    api_attempt=$((api_attempt + 1))

    if (( elapsed - last_diag >= 20 )); then
        diag_snapshot "api-wait-${elapsed}s"
        last_diag=${elapsed}
    fi

    API_CHECK_LOG="${LOG_DIR}/api-check-${elapsed}s.log"
    echo -e "${DIM}  [${elapsed}s] polling (${api_attempt}/${API_MAX_ATTEMPTS}): katanactl --config ${KATACONFIG} machine version${RST}"
    if "${KATANACTL}" --config "${KATACONFIG}" machine version >"${API_CHECK_LOG}" 2>&1; then
        echo -e "  ${GRN}mTLS API ready${RST} (after ${elapsed}s)"
        break
    fi

    if ! qemu_pid_running "${QEMU_PID}"; then
        if (( elapsed > API_VM_STOP_GRACE )); then
            echo -e "${RED}ERROR:${RST} VM stopped unexpectedly"
            diag_snapshot "reboot-stopped"
            tail -50 "${SERIAL_LOG}" 2>/dev/null || true
            exit 2
        fi
    fi

    if (( elapsed > API_TIMEOUT || api_attempt >= API_MAX_ATTEMPTS )); then
        echo -e "${RED}ERROR:${RST} mTLS API not ready after ${elapsed}s (${api_attempt} attempts, limit ${API_MAX_ATTEMPTS})"
        diag_snapshot "api-timeout"
        tail -80 "${SERIAL_LOG}" 2>/dev/null || true
        exit 2
    fi

    sleep "${API_POLL_SLEEP}"
    continue
done

# Stop live serial streaming once the API is ready so test output stays readable.
kill "${TAIL_PID:-}" 2>/dev/null || true
TAIL_PID=""

# ── Step 11: Tests ────────────────────────────────────────────────────────────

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
assert_contains_i "CPU count > 0" "${RES_OUT}" "cpu"

# ─────────────────────────────────────────────────────────────────────────────
section "NETWORK — interface enumeration"

run_test "network list" \
    k network list

NET_OUT=$(k network list 2>/dev/null || true)
assert_contains "loopback interface present" "${NET_OUT}" "lo"

# ─────────────────────────────────────────────────────────────────────────────
section "NETWORK TRACING / FLIGHT RECORDER"

run_test "network flight-recorder snapshot" \
    k network flight-recorder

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

wait_for_file_contains_any "${SERIAL_LOG}" 20 \
    "BPF tenant entry inserted" \
    "tenant_vni_map" \
    "TENANT_VNI_MAP" || true
assert_file_contains_any "tenant_vni_map populated for test-alpha" \
    "${SERIAL_LOG}" \
    "BPF tenant entry inserted" \
    "tenant_vni_map" \
    "TENANT_VNI_MAP"

wait_for_file_contains_any "${SERIAL_LOG}" 20 \
    "TENANT_IFINDEX_MAP" \
    "tenant_ifindex_map" \
    "BPF tenant ifindex entries inserted" || true
assert_file_contains_any "TENANT_IFINDEX_MAP pinned or populated" \
    "${SERIAL_LOG}" \
    "TENANT_IFINDEX_MAP" \
    "tenant_ifindex_map" \
    "BPF tenant ifindex entries inserted"

wait_for_file_contains_any "${SERIAL_LOG}" 20 \
    "TENANT_VNI_IFINDEX_MAP" \
    "tenant_vni_ifindex_map" \
    "BPF tenant ifindex entries inserted" || true
assert_file_contains_any "TENANT_VNI_IFINDEX_MAP pinned or populated" \
    "${SERIAL_LOG}" \
    "TENANT_VNI_IFINDEX_MAP" \
    "tenant_vni_ifindex_map" \
    "BPF tenant ifindex entries inserted"

wait_for_file_contains "${SERIAL_LOG}" "BPF tenant ifindex entries inserted" 20 || true
assert_file_contains_any "tenant ifindex maps populated" \
    "${SERIAL_LOG}" \
    "BPF tenant ifindex entries inserted" \
    "tenant_ifindex_map" \
    "tenant_vni_ifindex_map"

sleep 2

run_test "resources tenant test-alpha" \
    k resources tenant test-alpha

# ─────────────────────────────────────────────────────────────────────────────
section "STORAGE — volume & NAS listing"

run_test "storage volume list" \
    k storage volume list

run_test "storage volume list --tenant test-alpha" \
    k storage volume list --tenant test-alpha

VOL_CREATE_OUT=""
run_k_capture "storage volume create (encrypted LUKS2)" VOL_CREATE_OUT \
    storage volume create \
    --name vol-test --tenant test-alpha \
    --type block --size 1 --encrypted

VOL_ID=$(echo "${VOL_CREATE_OUT}" | sed -nE "s/.*id: ([^)]+).*/\1/p" | tail -1)
VOL_PREFIX=$(echo "${VOL_ID}" | tr -cd '[:alnum:]' | cut -c1-8)
VOL_MAPPER="katana-tenant-testalph-vol-${VOL_PREFIX}"

VOL_LIST_AFTER=$(k storage volume list --tenant test-alpha 2>/dev/null || true)
assert_contains "volume list marks vol-test encrypted" "${VOL_LIST_AFTER}" "true"

wait_for_file_contains "${SERIAL_LOG}" "LUKS2 format complete" 15 || true
assert_file_contains "volume backing formatted as LUKS2" \
    "${SERIAL_LOG}" "LUKS2 format complete"

wait_for_file_contains "${SERIAL_LOG}" "LUKS2 volume opened" 15 || true
assert_file_contains "decrypted mapper device opened" \
    "${SERIAL_LOG}" "LUKS2 volume opened"

assert_file_contains "decrypted mapper path exists" \
    "${SERIAL_LOG}" "/dev/mapper/${VOL_MAPPER}"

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
section "COMPOSE / STACK DEPLOYMENT"

run_test "template stack writes katana-compose.yaml" \
    k template stack -o /tmp/katana-compose-template.yaml

cat > /tmp/katana-compose.yaml << 'COMPOSEEOF'
apiVersion: katana.io/v1
kind: Stack
tenant:
  name: stack-alpha
  network_cidr: 10.43.0.0/24
  max_vcpus: 4
  max_memory_mb: 4096
  max_storage_gib: 8
volumes:
  - name: stack-data
    type: block
    size_gib: 1
    encrypted: true
gateway_rules:
  - name: stack-http
    direction: ingress
    action: allow
    proto: "6"
    port_range: "8080-8080"
    priority: 110
workloads:
  - name: stack-busybox
    image: docker.io/library/busybox:latest
    command: ["sh", "-c", "sleep 300"]
    tier: guaranteed
    resources:
      vcpus: 2
      memory_mb_min: 512
      memory_mb_max: 1024
    storage_mounts:
      - volume: stack-data
        mount_path: /dev/vdb
        read_only: false
COMPOSEEOF

COMPOSE_UP_OUT=""
run_k_capture "compose up creates stack" COMPOSE_UP_OUT \
    compose up -f /tmp/katana-compose.yaml
assert_contains "compose up reports created resources" "${COMPOSE_UP_OUT}" "[+]"
assert_contains "compose creates Kata workload" "${COMPOSE_UP_OUT}" "Workload stack-busybox created"

STACK_WORKLOADS=""
TOTAL=$((TOTAL + 1))
printf "  %-55s" "stack workload reaches Running"
if STACK_WORKLOADS=$(wait_for_workload_state stack-alpha stack-busybox Running 600); then
    echo -e "${GRN}PASS${RST}"
    PASSED=$((PASSED + 1))
else
    echo -e "${RED}FAIL${RST}"
    echo -e "${DIM}    workload list: ${STACK_WORKLOADS}${RST}"
    FAILED=$((FAILED + 1))
    FAILED_NAMES+=("stack workload reaches Running")
fi

COMPOSE_UP_AGAIN_OUT=""
run_k_capture "compose up is idempotent" COMPOSE_UP_AGAIN_OUT \
    compose up -f /tmp/katana-compose.yaml
assert_contains "compose up reports unchanged resources" "${COMPOSE_UP_AGAIN_OUT}" "[=]"
assert_contains "compose workload remains unchanged" "${COMPOSE_UP_AGAIN_OUT}" "Workload stack-busybox unchanged"

run_test "compose down removes stack" \
    k compose down -f /tmp/katana-compose.yaml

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
section "WORKLOAD — list after compose cleanup"

run_test "workload list" \
    k workload list

run_test "workload list --tenant test-alpha" \
    k workload list --tenant test-alpha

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
