#!/bin/sh
set -eu

root="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
cd "${1:-$root}"

# Check every target's source, even when a local ignore file hides it.
# Keep discovery separate so a failed rg cannot turn into an empty pass.
files="$(mktemp)"
trap 'rm -f "$files"' EXIT
if rg --files -0 --no-ignore --hidden -g '*.rs' \
    crates/katana-loader/src \
    crates/katana-init/src \
    crates/katana-api/src \
    crates/katana-network/src \
    crates/katana-trustd/src \
    crates/katana-runtime/src > "$files"; then
    cargo run --quiet --locked --manifest-path "$root/crates/katana-panic-check/Cargo.toml" < "$files"
else
    status=$?
    echo "production panic scanner failed (rg exit $status)" >&2
    exit "$status"
fi

echo "production panic hardening check passed"
