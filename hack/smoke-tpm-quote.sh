#!/bin/sh
set -eu

KATANACTL="${KATANACTL:-build/dist/katanactl}"
NODE_ARGS="${KATANACTL_NODE_ARGS:-}"
NONCE_HEX="${NONCE_HEX:-}"
PCRS="${PCRS:-0,2,4,7,9,10}"
OUTPUT="${OUTPUT:-katana-tpm-quote.json}"
AK_PUBLIC="${AK_PUBLIC:-/var/lib/katana/tpm/ak.pub}"
AK_REGISTRY="${AK_REGISTRY:-/var/lib/katana/tpm/ak-registry.json}"

if [ -z "${NONCE_HEX}" ]; then
    if command -v openssl >/dev/null 2>&1; then
        NONCE_HEX="$(openssl rand -hex 32)"
    else
        NONCE_HEX="$(dd if=/dev/urandom bs=32 count=1 2>/dev/null | od -An -tx1 | tr -d ' \n')"
    fi
fi

[ -x "${KATANACTL}" ] || {
    echo "katanactl not executable: ${KATANACTL}" >&2
    echo "run: make -C build katanactl" >&2
    exit 1
}

VERIFY_ARGS=""
if [ -f "${AK_PUBLIC}" ]; then
    VERIFY_ARGS="--ak-public ${AK_PUBLIC}"
else
    echo "WARN: AK public key not found at ${AK_PUBLIC}; quote will be issued but not locally verified" >&2
fi
if [ -f "${AK_REGISTRY}" ]; then
    VERIFY_ARGS="${VERIFY_ARGS} --ak-registry ${AK_REGISTRY}"
else
    echo "WARN: AK registry not found at ${AK_REGISTRY}; enrollment digest will not be verified" >&2
fi

echo "==> Requesting TPM quote"
# shellcheck disable=SC2086
"${KATANACTL}" ${NODE_ARGS} machine quote \
    --nonce-hex "${NONCE_HEX}" \
    --pcrs "${PCRS}" \
    --output "${OUTPUT}" \
    ${VERIFY_ARGS}

if command -v jq >/dev/null 2>&1; then
    jq -e '.schema_version == "katana.io/tpm-quote-bundle/v1alpha1"
      and (.quote_blob_hex | length > 0)
      and (.signature_hex | length > 0)
      and (.pcr_digest_hex | length > 0)' "${OUTPUT}" >/dev/null
fi

echo "TPM quote bundle: ${OUTPUT}"
