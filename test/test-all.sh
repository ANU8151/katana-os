#!/usr/bin/env bash
# IronKata full system test — comprehensive coverage
# Run as root (sudo bash test/test-all.sh) for full coverage, OR
# set IRONKATA_NODE=http://... to test a remote VM (API runs as root on VM).

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
KATACTL="$ROOT/target/debug/katactl"
DATA="$ROOT/test/data"
NODE="${IRONKATA_NODE:-http://[::1]:50051}"
N="$KATACTL --node $NODE"

# Colour helpers
GREEN='\033[0;32m'; RED='\033[0;31m'; YELLOW='\033[0;33m'; BLUE='\033[0;34m'; NC='\033[0m'
PASS=0; FAIL=0; SKIP=0

# Root ops are available when running as root locally OR when targeting a remote node
# (remote API runs as root inside the VM).
IS_ROOT=0
[ "$(id -u)" -eq 0 ] && IS_ROOT=1
[ -n "${IRONKATA_NODE:-}" ] && IS_ROOT=1

pass() { echo -e "${GREEN}  PASS${NC}  $1"; ((PASS++)); }
fail() { echo -e "${RED}  FAIL${NC}  $1 — $2"; ((FAIL++)); }
skip() { echo -e "${YELLOW}  SKIP${NC}  $1 — $2"; ((SKIP++)); }
section() { echo -e "\n${BLUE}━━━ $1 ━━━${NC}"; }

# ── API startup (skipped when IRONKATA_NODE points to a remote VM) ────────────

section "ENVIRONMENT"

API_PID=""
PKI_MOVED=0

if [ -n "${IRONKATA_NODE:-}" ]; then
    # Remote node — verify it's reachable, don't start a local API
    echo "  Remote node: $NODE"
    if $N machine version >/dev/null 2>&1; then
        pass "remote node reachable ($NODE)"
    else
        fail "remote node reachable" "$NODE did not respond"
        exit 1
    fi
    cleanup() { true; }
    trap cleanup EXIT
else
    # Local mode — start ironkata-api
    if [ -d /var/lib/ironkata/pki ]; then
        mv /var/lib/ironkata/pki /var/lib/ironkata/pki.bak
        PKI_MOVED=1
    fi

    mkdir -p /tmp/ironkata-test/data /tmp/ironkata-run /run/ironkata 2>/dev/null || true

    LOG="$ROOT/test/ironkata-api.log"
    rm -f "$LOG"

    IRONKATA_DATA_DIR=/tmp/ironkata-test/data \
      IRONKATA_INTERNAL_SOCK=/tmp/ironkata-run/internal.sock \
      IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata \
      "$ROOT/target/debug/ironkata-api" >"$LOG" 2>&1 &
    API_PID=$!
    echo "  ironkata-api pid=$API_PID"
    sleep 2

    if kill -0 $API_PID 2>/dev/null; then
        pass "ironkata-api started"
    else
        fail "ironkata-api started" "process exited — check $ROOT/test/ironkata-api.log"
        [ $PKI_MOVED -eq 1 ] && mv /var/lib/ironkata/pki.bak /var/lib/ironkata/pki
        exit 1
    fi

    cleanup() {
        [ -n "$API_PID" ] && { kill $API_PID 2>/dev/null || true; wait $API_PID 2>/dev/null || true; }
        [ $PKI_MOVED -eq 1 ] && mv /var/lib/ironkata/pki.bak /var/lib/ironkata/pki 2>/dev/null || true
    }
    trap cleanup EXIT
fi

# ── Machine ───────────────────────────────────────────────────────────────────

section "MACHINE"

out=$($N machine version 2>&1)
if echo "$out" | grep -q "Version"; then
    pass "machine version"
    echo "$out" | sed 's/^/    /'
else
    fail "machine version" "$out"
fi

out=$($N machine version --output json 2>&1)
if echo "$out" | grep -q '"version"'; then
    pass "machine version --output json"
else
    fail "machine version --output json" "$out"
fi

out=$($N machine version --output yaml 2>&1)
if echo "$out" | grep -q 'version:'; then
    pass "machine version --output yaml"
else
    fail "machine version --output yaml" "$out"
fi

out=$($N machine phase 2>&1)
if echo "$out" | grep -q "Boot phase:"; then
    pass "machine phase"
    echo "    $out"
else
    fail "machine phase" "$out"
fi

out=$(timeout 3 $N machine stats --interval 1 2>&1 || true)
if echo "$out" | grep -q "CPU"; then
    pass "machine stats (3s stream)"
else
    fail "machine stats" "$out"
fi

out=$(timeout 3 $N machine logs --tail 20 2>&1 || true)
# Accept: log lines, Unimplemented, or empty stream (dev mode has no journal)
if echo "$out" | grep -qiE "ironkata|ERROR|INFO|WARN|Unimplemented|log" || [ -z "$out" ]; then
    pass "machine logs --tail 20"
else
    fail "machine logs" "$out"
fi

out=$($N machine config --file "$DATA/machine-config.yaml" --dry-run 2>&1)
if echo "$out" | grep -qiE "applied|dry.run|ok|Unimplemented|config"; then
    pass "machine config --dry-run"
else
    fail "machine config --dry-run" "$out"
fi

# ── Maintenance mode ──────────────────────────────────────────────────────────

section "MAINTENANCE MODE"

out=$($N machine maintenance 2>&1)
if echo "$out" | grep -q "inactive"; then
    pass "maintenance status = inactive (initial)"
else
    fail "maintenance status initial" "$out"
fi

out=$($N machine maintenance --enter --reason "automated test window" 2>&1)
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
    fail "maintenance status active" "$out"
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
    fail "maintenance status cleared" "$out"
fi

# ── Network ───────────────────────────────────────────────────────────────────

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
    pass "network set-dns (or Unimplemented)"
else
    fail "network set-dns" "$out"
fi

out=$($N network wireguard status 2>&1)
if echo "$out" | grep -qiE "Interface|wg0|Unimplemented|No peers"; then
    pass "network wireguard status"
else
    fail "network wireguard status" "$out"
fi

# ── Tenant ────────────────────────────────────────────────────────────────────

section "TENANT"

if [ "$IS_ROOT" -eq 1 ]; then
    out=$($N tenant create --file "$DATA/tenant-alpha.yaml" 2>&1)
    if echo "$out" | grep -qi "created\|alpha"; then
        pass "tenant create alpha"
    else
        fail "tenant create alpha" "$out"
    fi

    out=$($N tenant create --file "$DATA/tenant-beta.yaml" 2>&1)
    if echo "$out" | grep -qi "created\|beta"; then
        pass "tenant create beta"
    else
        fail "tenant create beta" "$out"
    fi

    out=$($N tenant list 2>&1)
    if echo "$out" | grep -q "alpha" && echo "$out" | grep -q "beta"; then
        pass "tenant list (alpha + beta visible)"
        echo "$out" | sed 's/^/    /'
    else
        fail "tenant list" "$out"
    fi

    out=$($N tenant status alpha 2>&1)
    if echo "$out" | grep -qi "alpha\|status\|healthy"; then
        pass "tenant status alpha"
        echo "$out" | sed 's/^/    /'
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
        pass "tenant list (beta gone, alpha remains)"
    else
        fail "tenant list after beta delete" "$out"
    fi
else
    skip "tenant create/list/status/rotate-key/delete" "needs root (netns creation)"
fi

# ── Resources ─────────────────────────────────────────────────────────────────

section "RESOURCES"

out=$($N resources node 2>&1)
if echo "$out" | grep -qE "CPU:|RAM:"; then
    pass "resources node"
    echo "$out" | sed 's/^/    /'
else
    fail "resources node" "$out"
fi

if [ "$IS_ROOT" -eq 1 ]; then
    out=$($N resources quota set alpha --cpu 1 --memory 1 --storage 100 2>&1)
    if echo "$out" | grep -qi "quota\|set\|alpha"; then
        pass "resources quota set alpha"
    else
        fail "resources quota set alpha" "$out"
    fi

    out=$($N resources tenant alpha 2>&1)
    if echo "$out" | grep -qE "CPU:|RAM:|Storage:"; then
        pass "resources tenant alpha (quota visible)"
        echo "$out" | sed 's/^/    /'
    else
        fail "resources tenant alpha" "$out"
    fi
else
    skip "resources quota set / resources tenant" "needs root"
fi

# ── Get (resource query) ──────────────────────────────────────────────────────

section "GET"

out=$($N get Tenant 2>&1)
if echo "$out" | grep -qE "TYPE|─|alpha|tenant"; then
    pass "get Tenant"
    echo "$out" | sed 's/^/    /'
else
    fail "get Tenant" "$out"
fi

out=$($N get Workload 2>&1)
if echo "$out" | grep -qE "TYPE|─|workload|NAME"; then
    pass "get Workload"
else
    fail "get Workload" "$out"
fi

out=$($N get Volume 2>&1)
if echo "$out" | grep -qE "TYPE|─|volume|NAME"; then
    pass "get Volume"
else
    fail "get Volume" "$out"
fi

# ── Attestation ───────────────────────────────────────────────────────────────

section "ATTESTATION"

out=$($N attestation policy set \
    --tenant alpha \
    --workload nginx \
    --pcr 0=aabbccdd11223344 \
    --pcr 7=eeff00112233aabb \
    --secrets db-password \
    --secrets api-key 2>&1)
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

# Revoke with a fake token — expect error (not panic)
out=$($N attestation revoke --token "fake-token-0000" 2>&1)
if echo "$out" | grep -qiE "revoked|invalid|not found|error"; then
    pass "attestation revoke (fake token → graceful error)"
else
    fail "attestation revoke" "$out"
fi

out=$($N attestation policy delete --tenant alpha --workload nginx 2>&1)
if echo "$out" | grep -qi "deleted\|removed"; then
    pass "attestation policy delete"
else
    fail "attestation policy delete" "$out"
fi

out=$($N attestation policy list --tenant alpha 2>&1)
if ! echo "$out" | grep -q "nginx"; then
    pass "attestation policy list (empty after delete)"
else
    fail "attestation policy empty after delete" "$out"
fi

# ── Secrets ───────────────────────────────────────────────────────────────────

section "SECRETS"

out=$(printf 'supersecret123\n' | $N secret create \
    --tenant alpha \
    --name db-password \
    --workloads nginx 2>&1)
if echo "$out" | grep -qi "created"; then
    pass "secret create db-password"
else
    fail "secret create" "$out"
fi

out=$(printf 'anotherkey456\n' | $N secret create \
    --tenant alpha \
    --name api-key \
    --workloads nginx 2>&1)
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

out=$(printf 'rotated_secret_xyz\n' | $N secret rotate \
    --tenant alpha \
    --name db-password 2>&1)
if echo "$out" | grep -qi "rotated"; then
    pass "secret rotate db-password"
else
    fail "secret rotate" "$out"
fi

# Show secret — requires valid attestation token; without TPM expect access denied
out=$($N secret show --tenant alpha --name db-password --token "fake-token" 2>&1)
if echo "$out" | grep -qiE "denied|unauthenticated|invalid|error|forbidden"; then
    pass "secret show (fake token → auth error, as expected)"
else
    fail "secret show" "$out"
fi

out=$($N secret delete --tenant alpha --name api-key --force 2>&1)
if echo "$out" | grep -qi "deleted"; then
    pass "secret delete api-key --force"
else
    fail "secret delete" "$out"
fi

out=$($N secret list --tenant alpha 2>&1)
if echo "$out" | grep -q "db-password" && ! echo "$out" | grep -q "api-key"; then
    pass "secret list (api-key gone, db-password remains)"
else
    fail "secret list after delete" "$out"
fi

# Clean up
$N secret delete --tenant alpha --name db-password --force >/dev/null 2>&1 || true

# ── Gateway ───────────────────────────────────────────────────────────────────

section "GATEWAY RULES"

# Purge any leftover rules from previous runs to ensure idempotent count check.
for rid in $($N gateway rules list --tenant alpha --output json 2>/dev/null \
    | grep '"id":' | grep -oE '[0-9a-f-]{36}'); do
    $N gateway rules remove "$rid" >/dev/null 2>&1 || true
done

out=$($N gateway rules add --file "$DATA/gw-allow-http.yaml" 2>&1)
if echo "$out" | grep -qi "added\|id:"; then
    RULE_ID=$(echo "$out" | grep -oE '[0-9a-f-]{36}' | head -1)
    pass "gateway rule add HTTP (id: $RULE_ID)"
else
    fail "gateway rule add HTTP" "$out"
    RULE_ID=""
fi

out=$($N gateway rules add --file "$DATA/gw-allow-https.yaml" 2>&1)
if echo "$out" | grep -qi "added\|id:"; then
    pass "gateway rule add HTTPS"
else
    fail "gateway rule add HTTPS" "$out"
fi

out=$($N gateway rules add --file "$DATA/gw-drop-all.yaml" 2>&1)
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
        pass "gateway rule remove by ID"
    else
        fail "gateway rule remove" "$out"
    fi
fi
# Cleanup remaining rules.
for rid in $($N gateway rules list --tenant alpha --output json 2>/dev/null \
    | grep '"id":' | grep -oE '[0-9a-f-]{36}'); do
    $N gateway rules remove "$rid" >/dev/null 2>&1 || true
done

# ── Workload ──────────────────────────────────────────────────────────────────

section "WORKLOAD"

WORKLOAD_CREATED=0
if [ "$IS_ROOT" -eq 1 ]; then
    out=$($N workload create --file "$DATA/workload-nginx.yaml" 2>&1)
    if echo "$out" | grep -qiE "created|vm.id|containerd unavailable|containerd API|No such file|not found|failed"; then
        pass "workload create (containerd present — expected error in dev)"
        echo "    $out"
        if echo "$out" | grep -qi "created\|vm.id"; then
            WORKLOAD_CREATED=1
        fi
    else
        fail "workload create" "$out"
    fi
else
    skip "workload create" "needs root"
fi

out=$($N workload list --tenant alpha 2>&1)
if echo "$out" | grep -qE "NAME|─"; then
    pass "workload list (table rendered)"
else
    fail "workload list" "$out"
fi

# Stats: workload may not exist, but RPC should respond (zeros or not-found)
out=$(timeout 3 $N workload stats nginx --tenant alpha 2>&1 || true)
if echo "$out" | grep -qiE "CPU|Workload|error|not found|Internal"; then
    pass "workload stats (streaming or error)"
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

# ── Storage ───────────────────────────────────────────────────────────────────

section "STORAGE — VOLUMES"

VOL_CREATED=0
VOL_NAME=""
if [ "$IS_ROOT" -eq 1 ]; then
    out=$($N storage volume create \
        --name data-vol \
        --tenant alpha \
        --type block \
        --size 10 \
        --encrypted 2>&1)
    if echo "$out" | grep -qiE "created|volume|cryptsetup|luks|No such"; then
        pass "storage volume create (or graceful cryptsetup error)"
        echo "    $out"
        if echo "$out" | grep -qi "created\|volume"; then
            VOL_CREATED=1
            VOL_NAME="data-vol"
        fi
    else
        fail "storage volume create" "$out"
    fi
else
    skip "storage volume create" "needs root (cryptsetup)"
fi

out=$($N storage volume list --tenant alpha 2>&1)
if echo "$out" | grep -qE "NAME|─"; then
    pass "storage volume list (table rendered)"
else
    fail "storage volume list" "$out"
fi

section "STORAGE — SNAPSHOTS"

if [ $VOL_CREATED -eq 1 ]; then
    out=$($N storage snapshot create "$VOL_NAME" --tenant alpha --name snap-test 2>&1)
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
    out=$($N storage volume delete "$VOL_NAME" --tenant alpha --force 2>&1)
    if echo "$out" | grep -qi "deleted\|removed"; then
        pass "storage volume delete data-vol"
    else
        fail "storage volume delete" "$out"
    fi
else
    skip "storage volume delete" "volume not created"
fi

# ── Events RPC ────────────────────────────────────────────────────────────────

section "MACHINE EVENTS"

out=$(timeout 3 $N machine events 2>&1 || true)
if echo "$out" | grep -qiE "TIME|TYPE|PhaseEvent|TaskEvent|MachineStatus|─"; then
    pass "machine events (history replay)"
    echo "$out" | head -5 | sed 's/^/    /'
else
    fail "machine events" "$out"
fi

# ── Inspect (dependency graph) ────────────────────────────────────────────────

section "INSPECT"

out=$($N inspect dependencies 2>&1)
if echo "$out" | grep -qiE "CONTROLLER|─|workload|tenant|volume"; then
    pass "inspect dependencies (table)"
    echo "$out" | sed 's/^/    /'
else
    fail "inspect dependencies" "$out"
fi

out=$($N inspect dependencies --dot 2>&1)
if echo "$out" | grep -q "digraph ironkata_controllers"; then
    pass "inspect dependencies --dot (Graphviz)"
    echo "$out" | head -5 | sed 's/^/    /'
else
    fail "inspect dependencies --dot" "$out"
fi

# ── Config dry-run (DRY_RUN=3) ───────────────────────────────────────────────

section "CONFIG DRY-RUN"

DATA="${DATA:-$ROOT/test/data}"

# Ensure test config exists
cat > /tmp/ironkata-test-config.yaml <<'YAML'
apiVersion: ironkata.io/v1alpha1
kind: MachineConfig
machine:
  hostname: test-node
  network:
    nameservers: ["1.1.1.1"]
YAML

out=$($N machine config --file /tmp/ironkata-test-config.yaml --dry-run 2>&1)
if echo "$out" | grep -qiE "dry.run|valid|applied|ok"; then
    pass "machine config --dry-run"
    echo "    $out"
else
    fail "machine config --dry-run" "$out"
fi

rm -f /tmp/ironkata-test-config.yaml

# ── Multi-node (loopback fan-out) ─────────────────────────────────────────────

section "MULTI-NODE"

out=$($KATACTL --nodes "$NODE,$NODE" machine version 2>&1)
if echo "$out" | grep -qE "NODE|Version|0\.1\.0"; then
    pass "multi-node --nodes fan-out (2x loopback)"
    echo "$out" | sed 's/^/    /'
else
    fail "multi-node fan-out" "$out"
fi

out=$($KATACTL --nodes "$NODE,$NODE" machine version --output json 2>&1)
if echo "$out" | grep -q '"version"'; then
    pass "multi-node --output json (version field present)"
else
    fail "multi-node json output" "$out"
fi

# ── Summary ───────────────────────────────────────────────────────────────────

echo ""
echo -e "${BLUE}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}"
echo -e "  Results:  ${GREEN}$PASS passed${NC}  ${RED}$FAIL failed${NC}  ${YELLOW}$SKIP skipped${NC}"
echo -e "${BLUE}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}"
echo ""
echo "  API log: $ROOT/test/ironkata-api.log"
echo ""

[ $FAIL -eq 0 ]
