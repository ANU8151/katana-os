#!/bin/sh
# Prebuild the two objects consumed by the stable workspace build scripts.
set -eu
cd "$(dirname "$0")/.."

# Use the upstream standalone linker so the host's libLLVM ABI doesn't matter.
version=0.13.0
case "$(uname -sm)" in
    "Linux x86_64") sha256=0e9b2b30f68898177f1cb6f0ecbfa909a82479473a49a0ef66529fd088e3e410 ;;
    "Linux aarch64") sha256=248e25f5c6a7242b054bd8f705470abb7a5a79b2b7c07df347c5d7049b783452 ;;
    *) echo "Use a local bpf-linker on this host: $(uname -sm)" >&2; exit 1 ;;
esac

if ! rustup run nightly rustc --version >/dev/null 2>&1; then
    rustup toolchain install nightly --profile minimal --no-self-update
fi
rustup component add rust-src --toolchain nightly
tools=$(mktemp -d)
trap 'rm -rf "$tools"' EXIT
archive="bpf-linker-$(uname -m)-unknown-linux-musl.tar.zst"
curl -fsSL --proto '=https' --retry 3 \
    "https://github.com/aya-rs/bpf-linker/releases/download/v$version/$archive" -o "$tools/$archive"
printf '%s  %s\n' "$sha256" "$tools/$archive" | sha256sum -c -
tar --zstd -xf "$tools/$archive" -C "$tools" bpf-linker

export CARGO_TARGET_BPFEL_UNKNOWN_NONE_LINKER="$tools/bpf-linker"
for crate in katana-network katana-gateway; do
    (cd "crates/$crate/ebpf" && cargo +nightly build --locked --release \
        --target-dir target --target bpfel-unknown-none -Z build-std=core)
done
