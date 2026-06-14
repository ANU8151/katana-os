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

matches="$(rg -n '\b(unwrap|expect|panic!)\b' ${paths} \
    --glob '!**/tests/**' \
    --glob '!**/*test*' || true)"

# Keep this allowlist intentionally narrow. These are unit-test assertions in
# a module-local #[cfg(test)] block; production daemon paths should not grow new
# unchecked abort points.
filtered="$(printf '%s\n' "${matches}" \
    | grep -v 'crates/katana-init/src/controllers/service_reconciler.rs:1805:.*expect("state mount")' \
    | grep -v 'crates/katana-init/src/controllers/service_reconciler.rs:1815:.*expect("state mount")' \
    || true)"

if [ -n "${filtered}" ]; then
    echo "production panic hardening check failed:" >&2
    printf '%s\n' "${filtered}" >&2
    exit 1
fi

echo "production panic hardening check passed"
