#!/bin/sh
# IronKata OS — Secure Boot signing
# Usage: ./sign.sh <output_dir> <build_dir>
set -euo pipefail

OUTPUT_DIR="${1:?Usage: sign.sh <output_dir> <build_dir>}"
BUILD_DIR="${2:?}"
KEYS_DIR="${BUILD_DIR}/secureboot-keys"

echo "==> Signing IronKata image..."

# ── Step 1: Generate Secure Boot keys if not present ─────────────────────────

mkdir -p "${KEYS_DIR}"

generate_key() {
    NAME="${1}"
    CN="${2}"
    KEY="${KEYS_DIR}/${NAME}.key"
    CRT="${KEYS_DIR}/${NAME}.crt"

    if [ -f "${KEY}" ] && [ -f "${CRT}" ]; then
        echo "    ${NAME}: using existing key"
        return
    fi

    echo "    ${NAME}: generating..."
    openssl req -new -x509 \
        -newkey rsa:2048 \
        -keyout "${KEY}" \
        -out "${CRT}" \
        -days 3650 \
        -nodes \
        -subj "/CN=${CN}/" \
        2>/dev/null
}

echo "==> Generating Secure Boot keys..."
generate_key "PK"  "IronKata Platform Key"
generate_key "KEK" "IronKata Key Exchange Key"
generate_key "db"  "IronKata Signature Database"

# ── Step 2: Sign EFI binary (kernel) ────────────────────────────────────────

KERNEL_EFI="${BUILD_DIR}/mnt/esp/EFI/ironkata/vmlinuz"
KERNEL_SIGNED="${OUTPUT_DIR}/vmlinuz.signed"

if [ -f "${KERNEL_EFI}" ] && command -v sbsign >/dev/null 2>&1; then
    echo "==> Signing kernel EFI binary..."
    sbsign \
        --key "${KEYS_DIR}/db.key" \
        --cert "${KEYS_DIR}/db.crt" \
        --output "${KERNEL_SIGNED}" \
        "${KERNEL_EFI}"
    echo "    Signed: ${KERNEL_SIGNED}"
elif [ -f "${OUTPUT_DIR}/ironkata.img" ]; then
    echo "WARN: sbsign not found or kernel not available, skipping EFI signing" >&2
fi

# ── Step 3: Sign the disk image with SHA256 + GPG ───────────────────────────

IMAGE="${OUTPUT_DIR}/ironkata.img"

if [ -f "${IMAGE}" ]; then
    # SHA256 checksum (already computed by image.sh, but regenerate for safety).
    sha256sum "${IMAGE}" | awk '{print $1}' > "${IMAGE}.sha256"
    echo "==> SHA256: $(cat "${IMAGE}.sha256")"

    # GPG detached signature if GPG key is available.
    if command -v gpg >/dev/null 2>&1; then
        if gpg --list-secret-keys 2>/dev/null | grep -q "sec"; then
            gpg --detach-sign --armor --output "${IMAGE}.sig" "${IMAGE}"
            echo "==> GPG signature: ${IMAGE}.sig"
        else
            echo "WARN: No GPG secret key found, skipping GPG signature" >&2
            echo "    To sign: gpg --detach-sign --armor --output ${IMAGE}.sig ${IMAGE}" >&2
        fi
    else
        echo "WARN: gpg not found, skipping GPG signature" >&2
    fi
fi

# ── Step 4: Key enrollment instructions ─────────────────────────────────────

echo ""
echo "==> Secure Boot keys are in: ${KEYS_DIR}/"
echo "    PK.key / PK.crt   — Platform Key"
echo "    KEK.key / KEK.crt — Key Exchange Key"
echo "    db.key / db.crt   — Signature Database"
echo ""
echo "    To enroll on real hardware:"
echo "      efi-updatevar -f ${KEYS_DIR}/PK.crt  PK"
echo "      efi-updatevar -f ${KEYS_DIR}/KEK.crt KEK"
echo "      efi-updatevar -f ${KEYS_DIR}/db.crt  db"
echo ""
echo "==> Signing complete."
