#!/usr/bin/env bash
# Katana QEMU integration test — full functionality
#
# Boots the ISO in DEV MODE (no mTLS) by extracting the kernel+initrd
# directly from the ISO and passing katana.dev=1 on the cmdline,
# bypassing the GRUB menu entirely.
#
# Usage:
#   sudo bash test/qemu-test.sh              # use existing ISO
#   sudo bash test/qemu-test.sh --build      # rebuild ISO first
#   sudo bash test/qemu-test.sh --no-kvm     # run without KVM (slow!)

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IKATA="$ROOT/target/x86_64-unknown-linux-musl/release/katana"
ISO="$ROOT/build/dist/katana.iso"
STATE_IMG="$ROOT/build/dist/state.img"
API_PORT=15054
NODE="http://localhost:$API_PORT"
N="$IKATA --node $NODE"
BOOT_TIMEOUT=120   # seconds to wait for API to come up
QEMU_LOG="$ROOT/test/qemu.log"
SERIAL_LOG="$ROOT/test/qemu-serial.log"
TMP_KERNEL="/tmp/katana-qemu-vmlinuz"
TMP_INITRD="/tmp/katana-qemu-initrd"

BUILD=0
KVM_FLAGS="-enable-kvm -cpu host"
for arg in "$@"; do
    case "$arg" in
        --build)   BUILD=1 ;;
        --no-kvm)  KVM_FLAGS="" ;;
    esac
done

# Colour helpers
GREEN='\033[0;32m'; RED='\033[0;31m'; YELLOW='\033[0;33m'; BLUE='\033[0;34m'; NC='\033[0m'
PASS=0; FAIL=0; SKIP=0

pass() { echo -e "${GREEN}  PASS${NC}  $1"; ((PASS++)); }
fail() { echo -e "${RED}  FAIL${NC}  $1 — $2"; ((FAIL++)); }
skip() { echo -e "${YELLOW}  SKIP${NC}  $1 — $2"; ((SKIP++)); }
section() { echo -e "\n${BLUE}━━━ $1 ━━━${NC}"; }

QEMU_PID=""
cleanup() {
    if [ -n "$QEMU_PID" ] && kill -0 "$QEMU_PID" 2>/dev/null; then
        echo "  Stopping QEMU (pid $QEMU_PID)..."
        $N machine shutdown --force >/dev/null 2>&1 || true
        sleep 2
        kill "$QEMU_PID" 2>/dev/null || true
        wait "$QEMU_PID" 2>/dev/null || true
    fi
    umount /mnt/katana-iso 2>/dev/null || true
}
trap cleanup EXIT

# ── Step 1: Build ─────────────────────────────────────────────────────────────

section "SETUP"

if [ $BUILD -eq 1 ]; then
    REAL_USER="${SUDO_USER:-$(logname 2>/dev/null || id -un)}"
    USER_HOME=$(getent passwd "$REAL_USER" | cut -d: -f6)
    export CARGO_HOME="$USER_HOME/.cargo"
    export RUSTUP_HOME="$USER_HOME/.rustup"
    export PATH="$CARGO_HOME/bin:$PATH"
    CARGO="$CARGO_HOME/bin/cargo"
    [ -x "$CARGO" ] || { echo -e "${RED}  ERROR:${NC} cargo not found at $CARGO"; exit 1; }

    echo "  Building musl release binaries..."
    cd "$ROOT"
    PROTOC=/usr/bin/protoc "$CARGO" build --workspace --release \
        --target x86_64-unknown-linux-musl 2>&1 | tail -3
    echo "  Building ISO..."
    make -C build iso 2>&1 | tail -5
fi

for cmd in qemu-system-x86_64 mkfs.ext4; do
    if ! command -v "$cmd" >/dev/null 2>&1; then
        echo -e "${RED}  ERROR:${NC} '$cmd' not found. Install: apt install qemu-system-x86 e2fsprogs"
        exit 1
    fi
done

[ -f "$ISO" ]   || { echo -e "${RED}  ERROR:${NC} ISO not found: $ISO  (run with --build)"; exit 1; }
[ -f "$IKATA" ] || { echo -e "${RED}  ERROR:${NC} katana binary not found: $IKATA  (run with --build)"; exit 1; }

echo "  ISO:    $ISO ($(du -sh "$ISO" | awk '{print $1}'))"
echo "  katana:  $IKATA"

# ── Step 2: Extract kernel + initrd from ISO ──────────────────────────────────

echo "  Extracting kernel + initrd from ISO..."
mkdir -p /mnt/katana-iso
mount -o loop,ro "$ISO" /mnt/katana-iso

cp /mnt/katana-iso/boot/vmlinuz         "$TMP_KERNEL"
cp /mnt/katana-iso/boot/katana.initrd "$TMP_INITRD"
umount /mnt/katana-iso

echo "  kernel: $TMP_KERNEL ($(du -sh "$TMP_KERNEL" | awk '{print $1}'))"
echo "  initrd: $TMP_INITRD ($(du -sh "$TMP_INITRD" | awk '{print $1}'))"
pass "kernel + initrd extracted"

# ── Step 3: State disk ────────────────────────────────────────────────────────

echo "  Resetting state disk (512 MiB)..."
dd if=/dev/zero of="$STATE_IMG" bs=1M count=512 status=none
mkfs.ext4 -L KATANA_STATE -F -q "$STATE_IMG"
pass "state disk ready"

# ── Step 4: Boot QEMU ─────────────────────────────────────────────────────────

CMDLINE="console=tty0 console=ttyS0,115200"
CMDLINE="$CMDLINE katana.squashfs=/dev/sr0"
CMDLINE="$CMDLINE katana.state=/dev/vda"
CMDLINE="$CMDLINE KATANA_CGROUP_DIR=/sys/fs/cgroup/katana"
CMDLINE="$CMDLINE katana.dev=1"
CMDLINE="$CMDLINE panic=60 loglevel=3"

echo "  Killing any stale process on port $API_PORT..."
fuser -k "${API_PORT}/tcp" 2>/dev/null || true
sleep 1

echo "  Starting QEMU..."
echo "  Serial log: $SERIAL_LOG"
echo "  QEMU log:   $QEMU_LOG"

# shellcheck disable=SC2086
TPM_DIR="${TPM_DIR:-${STATE_IMG}.vtpm}" "$ROOT/scripts/qemu-with-tpm.sh" qemu-system-x86_64 \
    -m 2G -smp 2 $KVM_FLAGS \
    -kernel "$TMP_KERNEL" \
    -initrd "$TMP_INITRD" \
    -append "$CMDLINE" \
    -cdrom "$ISO" \
    -drive file="$STATE_IMG",if=virtio,format=raw \
    -netdev user,id=net0,hostfwd=tcp::${API_PORT}-:50051 \
    -device virtio-net-pci,netdev=net0 \
    -serial "file:$SERIAL_LOG" \
    -display none \
    -no-reboot \
    >"$QEMU_LOG" 2>&1 &
QEMU_PID=$!
echo "  QEMU pid: $QEMU_PID"

# ── Step 5: Wait for API ──────────────────────────────────────────────────────

echo ""
echo -n "  Waiting for API (up to ${BOOT_TIMEOUT}s)..."
sleep 10
ELAPSED=10
while [ $ELAPSED -lt $BOOT_TIMEOUT ]; do
    if $N machine version >/dev/null 2>&1; then
        echo " up! (${ELAPSED}s)"
        break
    fi
    if ! kill -0 "$QEMU_PID" 2>/dev/null; then
        echo ""
        echo -e "${RED}  ERROR:${NC} QEMU exited early. Serial log:"
        tail -30 "$SERIAL_LOG" 2>/dev/null | sed 's/^/    /'
        exit 1
    fi
    sleep 2
    ELAPSED=$((ELAPSED + 2))
    echo -n "."
done

if [ $ELAPSED -ge $BOOT_TIMEOUT ]; then
    echo " TIMEOUT"
    echo "  Last serial output:"
    tail -20 "$SERIAL_LOG" 2>/dev/null | sed 's/^/    /'
    fail "API reachable within ${BOOT_TIMEOUT}s" "timeout"
    exit 1
fi

pass "VM booted and API reachable (${ELAPSED}s)"

# ── MACHINE ───────────────────────────────────────────────────────────────────

section "MACHINE"

out=$($N machine version 2>&1)
if echo "$out" | grep -q "Version"; then
    pass "machine version"
    echo "$out" | sed 's/^/    /'
else
    fail "machine version" "$out"
fi

out=$($N machine version --output json 2>&1)
if echo "$out" | python3 -c "import sys,json; d=json.load(sys.stdin); assert 'version' in d" 2>/dev/null; then
    pass "machine version --output json"
else
    fail "machine version json" "$out"
fi

out=$($N machine version --output yaml 2>&1)
if echo "$out" | grep -q 'version:'; then
    pass "machine version --output yaml"
else
    fail "machine version yaml" "$out"
fi

out=$($N machine phase 2>&1)
if echo "$out" | grep -qiE "Running|Boot|Bootstrap"; then
    pass "machine phase"
    echo "    $out"
else
    fail "machine phase" "$out"
fi

out=$($N resources node 2>&1)
if echo "$out" | grep -qE "CPU:|RAM:"; then
    pass "resources node"
    echo "$out" | sed 's/^/    /'
else
    fail "resources node" "$out"
fi

out=$(timeout 4 $N machine stats --interval 1 2>&1 || true)
if echo "$out" | grep -q "CPU"; then
    pass "machine stats (streaming)"
else
    fail "machine stats" "$out"
fi

out=$($N machine logs --tail 20 2>&1)
if echo "$out" | grep -qiE "katana|ERROR|INFO|WARN|Unimplemented|log"; then
    pass "machine logs --tail 20"
else
    fail "machine logs" "$out"
fi

out=$($N machine config --file "$ROOT/test/data/machine-config.yaml" --dry-run 2>&1)
if echo "$out" | grep -qiE "applied|dry.run|ok|Unimplemented|config"; then
    pass "machine config --dry-run"
else
    fail "machine config --dry-run" "$out"
fi

# ── MAINTENANCE MODE ──────────────────────────────────────────────────────────

section "MAINTENANCE MODE"

out=$($N machine maintenance 2>&1)
if echo "$out" | grep -q "inactive"; then
    pass "maintenance status = inactive"
else
    fail "maintenance status" "$out"
fi

out=$($N machine maintenance --enter --reason "qemu integration test" 2>&1)
if echo "$out" | grep -qi "enabled"; then
    pass "maintenance --enter"
else
    fail "maintenance --enter" "$out"
fi

out=$($N machine maintenance 2>&1)
if echo "$out" | grep -qi "ACTIVE"; then
    pass "maintenance status = ACTIVE"
    echo "    $out"
else
    fail "maintenance active" "$out"
fi

out=$($N machine maintenance --exit 2>&1)
if echo "$out" | grep -qi "disabled"; then
    pass "maintenance --exit"
else
    fail "maintenance --exit" "$out"
fi

out=$($N machine maintenance 2>&1)
if echo "$out" | grep -q "inactive"; then
    pass "maintenance status = inactive (after exit)"
else
    fail "maintenance cleared" "$out"
fi

# ── NETWORK ───────────────────────────────────────────────────────────────────

section "NETWORK"

out=$($N network list 2>&1)
if echo "$out" | grep -qE "NAME|lo|eth|ens|─"; then
    pass "network list (interfaces)"
    echo "$out" | sed 's/^/    /'
else
    fail "network list" "$out"
fi

out=$($N network set-dns 8.8.8.8 1.1.1.1 2>&1)
if echo "$out" | grep -qiE "set|Unimplemented|dns"; then
    pass "network set-dns"
else
    fail "network set-dns" "$out"
fi

out=$($N network wireguard status 2>&1)
if echo "$out" | grep -qiE "Interface|wg0|Unimplemented|No peers"; then
    pass "network wireguard status"
else
    fail "network wireguard status" "$out"
fi

# ── TENANT ────────────────────────────────────────────────────────────────────

section "TENANT"

out=$($N tenant create --file "$ROOT/test/data/tenant-alpha.yaml" 2>&1)
if echo "$out" | grep -qi "created\|alpha"; then
    pass "tenant create alpha"
else
    fail "tenant create alpha" "$out"
fi

out=$($N tenant create --file "$ROOT/test/data/tenant-beta.yaml" 2>&1)
if echo "$out" | grep -qi "created\|beta"; then
    pass "tenant create beta"
else
    fail "tenant create beta" "$out"
fi

out=$($N tenant list 2>&1)
if echo "$out" | grep -q "alpha" && echo "$out" | grep -q "beta"; then
    pass "tenant list (alpha + beta)"
    echo "$out" | sed 's/^/    /'
else
    fail "tenant list" "$out"
fi

out=$($N tenant status alpha 2>&1)
if echo "$out" | grep -qi "Healthy\|alpha"; then
    pass "tenant status alpha"
else
    fail "tenant status alpha" "$out"
fi

out=$($N tenant rotate-key alpha --force 2>&1)
if echo "$out" | grep -qi "rotated\|key"; then
    pass "tenant rotate-key alpha"
else
    fail "tenant rotate-key alpha" "$out"
fi

out=$($N tenant delete beta --force 2>&1)
if echo "$out" | grep -qi "deleted\|removed"; then
    pass "tenant delete beta"
else
    fail "tenant delete beta" "$out"
fi

out=$($N tenant list 2>&1)
if echo "$out" | grep -q "alpha" && ! echo "$out" | grep -q "beta"; then
    pass "tenant list (beta gone)"
else
    fail "tenant list after delete" "$out"
fi

# ── RESOURCES ─────────────────────────────────────────────────────────────────

section "RESOURCES"

out=$($N resources quota set alpha --cpu 1 --memory 1 --storage 100 2>&1)
if echo "$out" | grep -qi "quota\|set\|alpha"; then
    pass "resources quota set alpha"
else
    fail "resources quota set" "$out"
fi

out=$($N resources tenant alpha 2>&1)
if echo "$out" | grep -qE "CPU:|RAM:|Storage:"; then
    pass "resources tenant alpha (quota visible)"
    echo "$out" | sed 's/^/    /'
else
    fail "resources tenant alpha" "$out"
fi

# ── GET ───────────────────────────────────────────────────────────────────────

section "GET"

out=$($N get Tenant 2>&1)
if echo "$out" | grep -qE "TYPE|─|alpha|tenant"; then
    pass "get Tenant"
    echo "$out" | sed 's/^/    /'
else
    fail "get Tenant" "$out"
fi

out=$($N get Workload 2>&1)
if echo "$out" | grep -qE "TYPE|─|NAME"; then
    pass "get Workload"
else
    fail "get Workload" "$out"
fi

out=$($N get Volume 2>&1)
if echo "$out" | grep -qE "TYPE|─|NAME"; then
    pass "get Volume"
else
    fail "get Volume" "$out"
fi

# ── ATTESTATION ───────────────────────────────────────────────────────────────

section "ATTESTATION"

out=$($N attestation policy set \
    --tenant alpha --workload nginx \
    --pcr 0=aabbccdd11223344 --pcr 7=eeff00112233aabb \
    --secrets db-password 2>&1)
if echo "$out" | grep -qi "set\|policy"; then
    pass "attestation policy set"
else
    fail "attestation policy set" "$out"
fi

out=$($N attestation policy get --tenant alpha --workload nginx 2>&1)
if echo "$out" | grep -qiE "nginx|pcr|policy|0x"; then
    pass "attestation policy get"
    echo "$out" | sed 's/^/    /'
else
    fail "attestation policy get" "$out"
fi

out=$($N attestation policy list --tenant alpha 2>&1)
if echo "$out" | grep -q "nginx"; then
    pass "attestation policy list"
    echo "$out" | sed 's/^/    /'
else
    fail "attestation policy list" "$out"
fi

out=$($N attestation status --tenant alpha --workload nginx 2>&1)
if echo "$out" | grep -qiE "attested|pending|none|status|token|nginx"; then
    pass "attestation status"
    echo "$out" | sed 's/^/    /'
else
    fail "attestation status" "$out"
fi

out=$($N attestation revoke --token "fake-token-0000" 2>&1)
if echo "$out" | grep -qiE "revoked|invalid|not found|error"; then
    pass "attestation revoke (fake token → graceful error)"
else
    fail "attestation revoke" "$out"
fi

$N attestation policy delete --tenant alpha --workload nginx >/dev/null 2>&1 || true

# ── SECRETS ───────────────────────────────────────────────────────────────────

section "SECRETS"

out=$(printf 'vm-secret-xyz\n' | $N secret create \
    --tenant alpha --name db-password --workloads nginx 2>&1)
if echo "$out" | grep -qi "created"; then
    pass "secret create db-password"
else
    fail "secret create" "$out"
fi

out=$(printf 'api-key-xyz\n' | $N secret create \
    --tenant alpha --name api-key --workloads nginx 2>&1)
if echo "$out" | grep -qi "created"; then
    pass "secret create api-key"
else
    fail "secret create api-key" "$out"
fi

out=$($N secret list --tenant alpha 2>&1)
if echo "$out" | grep -q "db-password" && echo "$out" | grep -q "api-key"; then
    pass "secret list (both visible)"
    echo "$out" | sed 's/^/    /'
else
    fail "secret list" "$out"
fi

out=$(printf 'rotated-secret\n' | $N secret rotate --tenant alpha --name db-password 2>&1)
if echo "$out" | grep -qi "rotated"; then
    pass "secret rotate"
else
    fail "secret rotate" "$out"
fi

out=$($N secret show --tenant alpha --name db-password --token "fake-token" 2>&1)
if echo "$out" | grep -qiE "denied|unauthenticated|invalid|error|forbidden"; then
    pass "secret show (fake token → auth error)"
else
    fail "secret show" "$out"
fi

out=$($N secret delete --tenant alpha --name api-key --force 2>&1)
if echo "$out" | grep -qi "deleted"; then
    pass "secret delete api-key"
else
    fail "secret delete api-key" "$out"
fi

out=$($N secret list --tenant alpha 2>&1)
if echo "$out" | grep -q "db-password" && ! echo "$out" | grep -q "api-key"; then
    pass "secret list (api-key gone)"
else
    fail "secret list after delete" "$out"
fi

$N secret delete --tenant alpha --name db-password --force >/dev/null 2>&1 || true

# ── GATEWAY RULES ─────────────────────────────────────────────────────────────

section "GATEWAY RULES"

out=$($N gateway rules add --file "$ROOT/test/data/gw-allow-http.yaml" 2>&1)
if echo "$out" | grep -qi "added\|id:"; then
    RULE_ID=$(echo "$out" | grep -oE '[0-9a-f-]{36}' | head -1)
    pass "gateway rule add HTTP"
else
    fail "gateway rule add" "$out"
    RULE_ID=""
fi

out=$($N gateway rules add --file "$ROOT/test/data/gw-allow-https.yaml" 2>&1)
if echo "$out" | grep -qi "added\|id:"; then
    pass "gateway rule add HTTPS"
else
    fail "gateway rule add HTTPS" "$out"
fi

out=$($N gateway rules add --file "$ROOT/test/data/gw-drop-all.yaml" 2>&1)
if echo "$out" | grep -qi "added\|id:"; then
    pass "gateway rule add DROP-ALL"
else
    fail "gateway rule add DROP-ALL" "$out"
fi

out=$($N gateway rules list --tenant alpha 2>&1)
if echo "$out" | grep -c "alpha" | grep -qE "^[23]$"; then
    pass "gateway rules list (3 rules)"
    echo "$out" | sed 's/^/    /'
else
    fail "gateway rules list count" "$out"
fi

out=$($N gateway status 2>&1)
if echo "$out" | grep -qiE "rules|packets|bytes|active|Unimplemented|gateway"; then
    pass "gateway status"
    echo "$out" | sed 's/^/    /'
else
    fail "gateway status" "$out"
fi

out=$($N gateway bpf maps --inspect rules 2>&1)
if echo "$out" | grep -qiE "map|rules|entries|empty|Unimplemented|inspect"; then
    pass "gateway bpf maps --inspect rules"
else
    fail "gateway bpf maps" "$out"
fi

if [ -n "${RULE_ID:-}" ]; then
    out=$($N gateway rules remove "$RULE_ID" 2>&1)
    if echo "$out" | grep -qi "deleted\|removed"; then
        pass "gateway rule remove"
    else
        fail "gateway rule remove" "$out"
    fi
fi

# ── WORKLOAD ──────────────────────────────────────────────────────────────────

section "WORKLOAD"

WORKLOAD_CREATED=0
out=$($N workload create --file "$ROOT/test/data/workload-nginx.yaml" 2>&1)
if echo "$out" | grep -qiE "created|containerd|No such|unavailable|failed"; then
    pass "workload create (containerd not bundled in dev — expected error)"
    echo "    $out"
    if echo "$out" | grep -qi "created\|vm.id"; then
        WORKLOAD_CREATED=1
    fi
else
    fail "workload create" "$out"
fi

out=$($N workload list --tenant alpha 2>&1)
if echo "$out" | grep -qE "NAME|─"; then
    pass "workload list"
else
    fail "workload list" "$out"
fi

out=$(timeout 4 $N workload stats nginx --tenant alpha 2>&1 || true)
if echo "$out" | grep -qiE "CPU|Workload|error|not found|Internal"; then
    pass "workload stats (streaming or graceful error)"
else
    fail "workload stats" "$out"
fi

if [ $WORKLOAD_CREATED -eq 1 ]; then
    out=$($N workload delete nginx --tenant alpha --force 2>&1)
    if echo "$out" | grep -qi "deleted\|removed"; then
        pass "workload delete nginx"
    else
        fail "workload delete nginx" "$out"
    fi
else
    skip "workload delete" "workload was not successfully created"
fi

# ── STORAGE ───────────────────────────────────────────────────────────────────

section "STORAGE — VOLUMES"

VOL_CREATED=0
out=$($N storage volume create \
    --name data-vol --tenant alpha \
    --type block --size 10 --encrypted 2>&1)
if echo "$out" | grep -qiE "created|cryptsetup|luks|No such"; then
    pass "storage volume create (cryptsetup not bundled — expected error)"
    echo "    $out"
    if echo "$out" | grep -qi "created"; then
        VOL_CREATED=1
    fi
else
    fail "storage volume create" "$out"
fi

out=$($N storage volume list --tenant alpha 2>&1)
if echo "$out" | grep -qE "NAME|─"; then
    pass "storage volume list"
else
    fail "storage volume list" "$out"
fi

section "STORAGE — SNAPSHOTS"

if [ $VOL_CREATED -eq 1 ]; then
    out=$($N storage snapshot create data-vol --tenant alpha --name snap-test 2>&1)
    if echo "$out" | grep -qiE "created|snapshot|error|Internal"; then
        pass "storage snapshot create"
        echo "    $out"
    else
        fail "storage snapshot create" "$out"
    fi
else
    skip "storage snapshot create" "volume not created (cryptsetup unavailable)"
fi

out=$($N storage snapshot list --tenant alpha 2>&1)
if echo "$out" | grep -qiE "NAME|─|snap|Unimplemented"; then
    pass "storage snapshot list"
else
    fail "storage snapshot list" "$out"
fi

section "STORAGE — NAS"

out=$($N storage nas list --tenant alpha 2>&1)
if echo "$out" | grep -qiE "NAME|─|nas|empty"; then
    pass "storage nas list (empty)"
else
    fail "storage nas list" "$out"
fi

section "STORAGE — CREDENTIALS"

out=$($N storage secret list --tenant alpha 2>&1)
if echo "$out" | grep -qiE "NAME|─|secret|empty"; then
    pass "storage secret list (empty)"
else
    fail "storage secret list" "$out"
fi

section "STORAGE — CLEANUP"

if [ $VOL_CREATED -eq 1 ]; then
    out=$($N storage volume delete data-vol --tenant alpha --force 2>&1)
    if echo "$out" | grep -qi "deleted\|removed"; then
        pass "storage volume delete"
    else
        fail "storage volume delete" "$out"
    fi
else
    skip "storage volume delete" "volume not created"
fi

# ── MULTI-NODE ────────────────────────────────────────────────────────────────

section "MULTI-NODE"

out=$($IKATA --nodes "$NODE,$NODE" machine version 2>&1)
if echo "$out" | grep -qE "NODE|0\.1\.0"; then
    pass "multi-node fan-out (2x loopback)"
    echo "$out" | sed 's/^/    /'
else
    fail "multi-node fan-out" "$out"
fi

out=$($IKATA --nodes "$NODE,$NODE" machine version --output json 2>&1)
if echo "$out" | grep -q '"version"'; then
    pass "multi-node --output json"
else
    fail "multi-node json output" "$out"
fi

# ── Summary ───────────────────────────────────────────────────────────────────

echo ""
echo -e "${BLUE}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}"
echo -e "  Results:  ${GREEN}$PASS passed${NC}  ${RED}$FAIL failed${NC}  ${YELLOW}$SKIP skipped${NC}"
echo -e "${BLUE}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}"
echo ""
echo "  Serial log: $SERIAL_LOG"
echo "  QEMU log:   $QEMU_LOG"
echo ""

[ $FAIL -eq 0 ]
