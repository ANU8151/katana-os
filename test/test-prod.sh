#!/usr/bin/env bash
# Katana production bootstrap test — mTLS certificate issuance + mTLS API access
#
# Tests the production bootstrap flow:
#   1. issue-cert via internal Unix socket (no mTLS needed)
#   2. issued cert files are correct PEM
#   3. mTLS connection with issued cert works
#   4. roles and validation are enforced
#
# Usage:
#   # Local (API must be running in prod mode):
#   bash test/test-prod.sh
#
#   # Remote QEMU VM (prod ISO, slot-a):
#   KATANA_NODE=http://localhost:15054 \
#   KATANA_INTERNAL_SOCK=<path-or-skip> \
#   bash test/test-prod.sh
#
# Environment:
#   KATANA_NODE         — external TCP endpoint for mTLS tests (default: https://[::1]:50051)
#   KATANA_INTERNAL_SOCK — path to internal Unix socket (default: /run/katana/internal.sock)
#   KATANACTL_BIN           — path to katanactl binary (default: auto-detect)

set -uo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"

# Auto-detect katanactl binary.
if [ -n "${KATANACTL_BIN:-}" ]; then
    IKATA="${KATANACTL_BIN}"
elif [ -f "$ROOT/target/x86_64-unknown-linux-musl/release/katanactl" ]; then
    IKATA="$ROOT/target/x86_64-unknown-linux-musl/release/katanactl"
elif [ -f "$ROOT/target/debug/katanactl" ]; then
    IKATA="$ROOT/target/debug/katanactl"
else
    echo "ERROR: katanactl binary not found. Run: cargo build --workspace" >&2
    exit 1
fi

NODE="${KATANA_NODE:-https://[::1]:50051}"
INTERNAL_SOCK="${KATANA_INTERNAL_SOCK:-/run/katana/internal.sock}"
CERT_DIR="/tmp/katana-prod-test-certs"

# Colour helpers
GREEN='\033[0;32m'; RED='\033[0;31m'; YELLOW='\033[0;33m'; BLUE='\033[0;34m'; NC='\033[0m'
PASS=0; FAIL=0; SKIP=0

pass() { echo -e "${GREEN}  PASS${NC}  $1"; ((PASS++)); }
fail() { echo -e "${RED}  FAIL${NC}  $1 — $2"; ((FAIL++)); }
skip() { echo -e "${YELLOW}  SKIP${NC}  $1 — $2"; ((SKIP++)); }
section() { echo -e "\n${BLUE}━━━ $1 ━━━${NC}"; }

cleanup() {
    rm -rf "${CERT_DIR}"
}
trap cleanup EXIT

echo -e "${BLUE}Katana production bootstrap test${NC}"
echo "  Binary : $IKATA"
echo "  Node   : $NODE"
echo "  Socket : $INTERNAL_SOCK"

# ── Prerequisites ────────────────────────────────────────────────────────────

section "PREREQUISITES"

if [ ! -f "$IKATA" ]; then
    fail "katanactl binary exists" "$IKATA not found"
    exit 1
fi
pass "katanactl binary found"

HAVE_SOCKET=0
if [ -S "${INTERNAL_SOCK}" ]; then
    HAVE_SOCKET=1
    pass "internal Unix socket exists ($INTERNAL_SOCK)"
else
    skip "internal Unix socket" "$INTERNAL_SOCK not found — IssueCert tests will be skipped"
fi

rm -rf "${CERT_DIR}"
mkdir -p "${CERT_DIR}"

# ── IssueCertificate via internal socket ─────────────────────────────────────

section "ISSUE CERTIFICATE (internal socket)"

if [ $HAVE_SOCKET -eq 1 ]; then

    # Issue os:admin cert for "test-admin"
    out=$("$IKATA" --internal machine issue-cert \
        --client-id test-admin \
        --role os:admin \
        --days 1 \
        --out-dir "${CERT_DIR}/admin" 2>&1)
    if echo "$out" | grep -qi "issued\|cert:"; then
        pass "issue-cert os:admin"
        echo "$out" | sed 's/^/    /'
    else
        fail "issue-cert os:admin" "$out"
    fi

    # Issue os:operator cert for "test-operator"
    out=$("$IKATA" --internal machine issue-cert \
        --client-id test-operator \
        --role os:operator \
        --days 30 \
        --out-dir "${CERT_DIR}/operator" 2>&1)
    if echo "$out" | grep -qi "issued\|cert:"; then
        pass "issue-cert os:operator"
    else
        fail "issue-cert os:operator" "$out"
    fi

    # Issue os:reader cert for "test-reader"
    out=$("$IKATA" --internal machine issue-cert \
        --client-id test-reader \
        --role os:reader \
        --days 365 \
        --out-dir "${CERT_DIR}/reader" 2>&1)
    if echo "$out" | grep -qi "issued\|cert:"; then
        pass "issue-cert os:reader"
    else
        fail "issue-cert os:reader" "$out"
    fi

    # Invalid role must be rejected
    out=$("$IKATA" --internal machine issue-cert \
        --client-id bad-role-test \
        --role os:superadmin \
        --out-dir "${CERT_DIR}/bad-role" 2>&1)
    if echo "$out" | grep -qiE "invalid|error|must be"; then
        pass "issue-cert rejects invalid role"
    else
        fail "issue-cert invalid role not rejected" "$out"
    fi

    # Empty client-id must be rejected
    out=$("$IKATA" --internal machine issue-cert \
        --client-id "" \
        --role os:operator \
        --out-dir "${CERT_DIR}/empty-id" 2>&1) || true
    if echo "$out" | grep -qiE "invalid|error|empty|must not"; then
        pass "issue-cert rejects empty client-id"
    else
        fail "issue-cert empty client-id not rejected" "$out"
    fi

else
    for t in \
        "issue-cert os:admin" \
        "issue-cert os:operator" \
        "issue-cert os:reader" \
        "issue-cert rejects invalid role" \
        "issue-cert rejects empty client-id"; do
        skip "$t" "no internal socket"
    done
fi

# ── Certificate file content validation ──────────────────────────────────────

section "CERTIFICATE FILES"

if [ $HAVE_SOCKET -eq 1 ] && [ -d "${CERT_DIR}/admin" ]; then

    # client.crt must be PEM certificate
    if grep -q "BEGIN CERTIFICATE" "${CERT_DIR}/admin/client.crt" 2>/dev/null; then
        pass "admin/client.crt is valid PEM certificate"
    else
        fail "admin/client.crt PEM check" "file missing or not PEM"
    fi

    # client.key must be PEM private key
    if grep -q "BEGIN" "${CERT_DIR}/admin/client.key" 2>/dev/null; then
        pass "admin/client.key is valid PEM key"
    else
        fail "admin/client.key PEM check" "file missing or not PEM"
    fi

    # ca.crt must be PEM certificate
    if grep -q "BEGIN CERTIFICATE" "${CERT_DIR}/admin/ca.crt" 2>/dev/null; then
        pass "admin/ca.crt is valid PEM certificate"
    else
        fail "admin/ca.crt PEM check" "file missing or not PEM"
    fi

    # client.key must be mode 0600
    KEY_MODE="$(stat -c '%a' "${CERT_DIR}/admin/client.key" 2>/dev/null || echo "000")"
    if [ "${KEY_MODE}" = "600" ]; then
        pass "admin/client.key permissions are 0600"
    else
        fail "admin/client.key permissions" "mode is ${KEY_MODE}, expected 600"
    fi

    # All three roles must produce different client certs
    if [ -f "${CERT_DIR}/operator/client.crt" ] && [ -f "${CERT_DIR}/reader/client.crt" ]; then
        if ! diff -q "${CERT_DIR}/admin/client.crt" "${CERT_DIR}/operator/client.crt" >/dev/null 2>&1 && \
           ! diff -q "${CERT_DIR}/admin/client.crt" "${CERT_DIR}/reader/client.crt" >/dev/null 2>&1; then
            pass "each role produces a unique certificate"
        else
            fail "role uniqueness" "two certs are identical"
        fi
    fi

    # All CA certs must be identical (same node CA signed all)
    if [ -f "${CERT_DIR}/operator/ca.crt" ] && [ -f "${CERT_DIR}/reader/ca.crt" ]; then
        if diff -q "${CERT_DIR}/admin/ca.crt" "${CERT_DIR}/operator/ca.crt" >/dev/null 2>&1 && \
           diff -q "${CERT_DIR}/admin/ca.crt" "${CERT_DIR}/reader/ca.crt" >/dev/null 2>&1; then
            pass "all certs signed by the same node CA"
        else
            fail "CA consistency" "different CA certs returned for different roles"
        fi
    fi

    # Use openssl to verify client cert is signed by ca.crt (if openssl available)
    if command -v openssl >/dev/null 2>&1; then
        if openssl verify -CAfile "${CERT_DIR}/admin/ca.crt" \
                          "${CERT_DIR}/admin/client.crt" >/dev/null 2>&1; then
            pass "openssl: admin cert verified against node CA"
        else
            fail "openssl cert verify" "client cert not signed by ca.crt"
        fi

        # Check CN = client_id in cert
        CN="$(openssl x509 -noout -subject -in "${CERT_DIR}/admin/client.crt" 2>/dev/null \
              | grep -oE 'CN\s*=\s*[^,/]+' | sed 's/CN\s*=\s*//' | tr -d ' ')"
        if [ "${CN}" = "test-admin" ]; then
            pass "cert CN matches requested client-id (${CN})"
        else
            fail "cert CN check" "CN='${CN}', expected 'test-admin'"
        fi

        # Check O = role in cert
        ORG="$(openssl x509 -noout -subject -in "${CERT_DIR}/admin/client.crt" 2>/dev/null \
               | grep -oE 'O\s*=\s*[^,/]+' | head -1 | sed 's/O\s*=\s*//' | tr -d ' ')"
        if [ "${ORG}" = "os:admin" ]; then
            pass "cert O matches requested role (${ORG})"
        else
            fail "cert O check" "O='${ORG}', expected 'os:admin'"
        fi

        # Verify cert is not already expired (issued with --days 1, so valid for ~24h)
        if openssl x509 -noout -checkend 0 \
                -in "${CERT_DIR}/admin/client.crt" >/dev/null 2>&1; then
            pass "cert validity: not yet expired"
        else
            fail "cert validity check" "cert is already expired"
        fi
    else
        skip "openssl cert verification" "openssl not installed"
    fi

else
    for t in \
        "client.crt PEM check" "client.key PEM check" "ca.crt PEM check" \
        "client.key permissions 0600" "role uniqueness" "CA consistency" \
        "openssl cert verification" "cert CN check" "cert O check" "cert validity"; do
        skip "$t" "no internal socket / certs not issued"
    done
fi

# ── mTLS API access with issued certificate ───────────────────────────────────

section "MTLS API ACCESS"

# mTLS tests require:
#   1. Issued client cert (from above)
#   2. External node running in production mode (mTLS enabled)
#   3. katanactl ctx add / --cert --key --ca flags (or grpcurl)
#
# katanactl currently requires --node for plain gRPC; mTLS context requires ctx add.
# We test via grpcurl if available, otherwise skip.

HAVE_GRPCURL=0
command -v grpcurl >/dev/null 2>&1 && HAVE_GRPCURL=1

if [ $HAVE_SOCKET -eq 1 ] && [ -f "${CERT_DIR}/admin/client.crt" ] && [ $HAVE_GRPCURL -eq 1 ]; then

    # Strip https:// to get host:port for grpcurl
    GRPC_ADDR="${NODE#https://}"
    GRPC_ADDR="${GRPC_ADDR#http://}"

    out=$(grpcurl \
        -cert "${CERT_DIR}/admin/client.crt" \
        -key  "${CERT_DIR}/admin/client.key" \
        -cacert "${CERT_DIR}/admin/ca.crt" \
        -d '{}' \
        "${GRPC_ADDR}" \
        katana.machine.v1.MachineService/GetVersion 2>&1)
    if echo "$out" | grep -q '"version"'; then
        pass "grpcurl mTLS: GetVersion with admin cert"
        echo "$out" | sed 's/^/    /'
    else
        fail "grpcurl mTLS: GetVersion" "$out"
    fi

    # Reader cert should also work for GetVersion (read-only op)
    out=$(grpcurl \
        -cert "${CERT_DIR}/reader/client.crt" \
        -key  "${CERT_DIR}/reader/client.key" \
        -cacert "${CERT_DIR}/reader/ca.crt" \
        -d '{}' \
        "${GRPC_ADDR}" \
        katana.machine.v1.MachineService/GetVersion 2>&1)
    if echo "$out" | grep -q '"version"'; then
        pass "grpcurl mTLS: GetVersion with reader cert"
    else
        fail "grpcurl mTLS reader: GetVersion" "$out"
    fi

else
    REASON="no internal socket / certs not issued"
    [ $HAVE_GRPCURL -eq 0 ] && REASON="grpcurl not installed (apt install grpcurl)"
    skip "grpcurl mTLS GetVersion (admin cert)" "$REASON"
    skip "grpcurl mTLS GetVersion (reader cert)" "$REASON"
fi

# ── Internal socket: machine version (smoke test) ────────────────────────────

section "INTERNAL SOCKET SMOKE TEST"

if [ $HAVE_SOCKET -eq 1 ]; then
    out=$("$IKATA" --internal machine version 2>&1)
    if echo "$out" | grep -q "Version"; then
        pass "machine version via internal socket"
        echo "$out" | sed 's/^/    /'
    else
        fail "machine version via internal socket" "$out"
    fi

    out=$("$IKATA" --internal machine phase 2>&1)
    if echo "$out" | grep -q "Boot phase:"; then
        pass "machine phase via internal socket"
        echo "    $out"
    else
        fail "machine phase via internal socket" "$out"
    fi
else
    skip "machine version via internal socket" "no socket"
    skip "machine phase via internal socket" "no socket"
fi

# ── Summary ──────────────────────────────────────────────────────────────────

echo ""
echo -e "${BLUE}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}"
echo -e "  Results:  ${GREEN}$PASS passed${NC}  ${RED}$FAIL failed${NC}  ${YELLOW}$SKIP skipped${NC}"
echo -e "${BLUE}━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━${NC}"
echo ""

[ $FAIL -eq 0 ]
