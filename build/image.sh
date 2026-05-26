#!/bin/sh
# Compatibility entrypoint for callers of the former split-loader raw image builder.
# The canonical disk image implementation is disk.sh (systemd-boot + Type #2 UKIs).
set -eu

BUILD_DIR="${1:?Usage: image.sh <build_dir> <output_dir> [ignored legacy args...]}"
OUTPUT_DIR="${2:?}"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

echo "==> image.sh delegates to canonical UKI disk builder (disk.sh)"
exec "${SCRIPT_DIR}/disk.sh" "${BUILD_DIR}" "${OUTPUT_DIR}"
