#!/bin/sh
set -eu

ROOT="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
cd "${ROOT}"

paths="
crates/katana-init/src
crates/katana-api/src
crates/katana-network/src
crates/katana-trustd/src
crates/katana-runtime/src
"

matches="$(rg -n '\b(unwrap|expect)\s*\(|\bpanic!' ${paths} \
    --glob '!**/tests/**' \
    --glob '!**/tests.rs' \
    --glob '!**/*_tests.rs' || true)"

if [ -n "${matches}" ]; then
    echo "production panic hardening check failed:" >&2
    printf '%s\n' "${matches}" >&2
    exit 1
fi

echo "production panic hardening check passed"
