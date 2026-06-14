#!/bin/sh
set -eu

TPM_AK_DIR="${TPM_AK_DIR:-/var/lib/katana/tpm}"
TPM_AK_CONTEXT="${TPM_AK_CONTEXT:-${TPM_AK_DIR}/ak.ctx}"
TPM_AK_PUBLIC="${TPM_AK_PUBLIC:-${TPM_AK_DIR}/ak.pub}"
TPM_AK_NAME="${TPM_AK_NAME:-${TPM_AK_DIR}/ak.name}"
TPM_AK_REGISTRY="${TPM_AK_REGISTRY:-${TPM_AK_DIR}/ak-registry.json}"

for command in tpm2_createak tpm2_readpublic sha256sum date; do
    command -v "${command}" >/dev/null 2>&1 || {
        echo "${command} is required" >&2
        exit 1
    }
done

if [ ! -e /dev/tpm0 ] && [ ! -e /dev/tpmrm0 ]; then
    echo "no TPM device found (/dev/tpm0 or /dev/tpmrm0)" >&2
    exit 1
fi

mkdir -p "${TPM_AK_DIR}"
chmod 0700 "${TPM_AK_DIR}"

if [ -f "${TPM_AK_CONTEXT}" ] && [ "${TPM_AK_OVERWRITE:-0}" != "1" ]; then
    echo "AK context already exists: ${TPM_AK_CONTEXT}" >&2
    echo "set TPM_AK_OVERWRITE=1 to replace it" >&2
    exit 2
fi

tmp="$(mktemp -d)"
cleanup() {
    rm -rf "${tmp}"
}
trap cleanup EXIT INT TERM

echo "==> Creating TPM endorsement hierarchy AK"
tpm2_createak \
    -C e \
    -c "${tmp}/ak.ctx" \
    -G rsa \
    -g sha256 \
    -s rsassa \
    -u "${tmp}/ak.pub" \
    -n "${tmp}/ak.name" \
    -f pem

install -m 0600 "${tmp}/ak.ctx" "${TPM_AK_CONTEXT}"
install -m 0644 "${tmp}/ak.pub" "${TPM_AK_PUBLIC}"
install -m 0644 "${tmp}/ak.name" "${TPM_AK_NAME}"
ak_public_sha256="$(sha256sum "${TPM_AK_PUBLIC}" | awk '{print "sha256:" $1}')"
ak_name_sha256="$(sha256sum "${TPM_AK_NAME}" | awk '{print "sha256:" $1}')"
cat > "${TPM_AK_REGISTRY}.tmp" <<EOF
{
  "schema_version": "katana.io/tpm-ak-registry/v1alpha1",
  "enrolled_at": "$(date -u +%Y-%m-%dT%H:%M:%SZ)",
  "context_path": "${TPM_AK_CONTEXT}",
  "public_path": "${TPM_AK_PUBLIC}",
  "name_path": "${TPM_AK_NAME}",
  "ak_public_sha256": "${ak_public_sha256}",
  "ak_name_sha256": "${ak_name_sha256}",
  "policy": {
    "quote_bank": "sha256",
    "requires_operator_trust": true
  }
}
EOF
install -m 0644 "${TPM_AK_REGISTRY}.tmp" "${TPM_AK_REGISTRY}"
rm -f "${TPM_AK_REGISTRY}.tmp"

echo "==> AK public information"
tpm2_readpublic -c "${TPM_AK_CONTEXT}" -o "${TPM_AK_PUBLIC}" -f pem >/dev/null
tpm2_readpublic -c "${TPM_AK_CONTEXT}"

echo "AK context: ${TPM_AK_CONTEXT}"
echo "AK public:  ${TPM_AK_PUBLIC}"
echo "AK name:    ${TPM_AK_NAME}"
echo "AK registry:${TPM_AK_REGISTRY}"
echo "AK public sha256: ${ak_public_sha256}"
