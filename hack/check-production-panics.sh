#!/bin/sh
set -eu

ROOT="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
cd "${ROOT}"

paths="
crates/katana-loader/src
crates/katana-init/src
crates/katana-api/src
crates/katana-network/src
crates/katana-trustd/src
crates/katana-runtime/src
"

# rg returns 1 for no matches. A missing scanner or a read error must fail CI.
if matches="$(rg --no-heading --color never -nH '\b(unwrap|expect)\s*\(|\b(panic|unreachable|todo|unimplemented)\s*!' ${paths} \
    --glob '*.rs' --glob '!**/tests/**' --glob '!**/tests.rs' --glob '!**/*_tests.rs')"; then
    printf '%s\n' "$matches" | python3 hack/filter-production-panics.py
else
    status=$?
    if [ "$status" -ne 1 ]; then
        echo "production panic scanner failed (rg exit $status)" >&2
        exit "$status"
    fi
fi

echo "production panic hardening check passed"
