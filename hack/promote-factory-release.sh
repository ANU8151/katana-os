#!/bin/sh
set -eu

FACTORY_URL="${FACTORY_URL:-http://localhost:8080}"
FACTORY_TOKEN="${FACTORY_TOKEN:-${KATANA_FACTORY_AUTH_TOKEN:-}}"
KATANACTL="${KATANACTL:-build/dist/katanactl}"
SCHEMATIC_ID="${SCHEMATIC_ID:-}"
VERSION="${VERSION:-}"
CHANNEL="${CHANNEL:-stable}"
AUDIT_LOG="${AUDIT_LOG:-build/dist/factory-release-audit.jsonl}"
MANIFEST="${MANIFEST:-build/dist/factory-release-manifest.json}"
ALLOW_MISSING_DIGEST="${ALLOW_MISSING_DIGEST:-0}"
REQUIRE_COSIGN="${REQUIRE_COSIGN:-1}"
PROMOTION_LOCK_DIR="${PROMOTION_LOCK_DIR:-build/dist/.factory-promotion-locks}"

for command in curl jq date sha256sum; do
    command -v "${command}" >/dev/null 2>&1 || {
        echo "${command} is required" >&2
        exit 1
    }
done

[ -x "${KATANACTL}" ] || {
    echo "katanactl not executable: ${KATANACTL}" >&2
    echo "run: make -C build katanactl" >&2
    exit 1
}

[ -n "${SCHEMATIC_ID}" ] || {
    echo "SCHEMATIC_ID is required" >&2
    exit 1
}

[ -n "${VERSION}" ] || {
    echo "VERSION is required; channels must promote to immutable versions" >&2
    exit 1
}

mkdir -p "${PROMOTION_LOCK_DIR}"
lock_name="$(printf '%s-%s' "${CHANNEL}" "${VERSION}" | tr -c 'A-Za-z0-9_.-' '_')"
lock_dir="${PROMOTION_LOCK_DIR}/${lock_name}.lock"
if ! mkdir "${lock_dir}" 2>/dev/null; then
    echo "promotion already in progress for channel=${CHANNEL} version=${VERSION}" >&2
    exit 1
fi
trap 'rm -rf "${lock_dir}" "${manifest_items:-}"' EXIT INT TERM

auth_args=""
if [ -n "${FACTORY_TOKEN}" ]; then
    auth_args="--token ${FACTORY_TOKEN}"
fi

factory_get() {
    path="$1"
    if [ -n "${FACTORY_TOKEN}" ]; then
        curl -fsS -H "authorization: Bearer ${FACTORY_TOKEN}" "${FACTORY_URL}${path}"
    else
        curl -fsS "${FACTORY_URL}${path}"
    fi
}

echo "==> Checking factory readiness"
ready="$(factory_get "/readyz")"
echo "${ready}" | jq -e --arg require_cosign "${REQUIRE_COSIGN}" '
  .status == "ready"
  and (.artifact_cache_backends | type == "array")
  and ((.artifact_cache_backends | length) > 0)
  and (
    $require_cosign != "1"
    or (.cosign_blob_signing == true or .cosign_oci_verification == true)
  )' >/dev/null

echo "==> Checking factory catalog"
catalog="$(factory_get "/api/v1/catalog")"
echo "${catalog}" | jq -e --arg version "${VERSION}" '
  (.versions[]? == $version)
  and (.supply_chain.artifact_cache_backends | type == "array")
  and ((.supply_chain.artifact_cache_backends | length) > 0)' >/dev/null

mkdir -p "$(dirname "${AUDIT_LOG}")"
mkdir -p "$(dirname "${MANIFEST}")"
manifest_items="$(mktemp)"

for format in iso uki raw installer-oci; do
    echo "==> Resolving ${format} for ${SCHEMATIC_ID}:${VERSION}"
    # shellcheck disable=SC2086
    metadata="$("${KATANACTL}" --format json factory artifact "${SCHEMATIC_ID}" "${VERSION}" "${format}" \
        --factory "${FACTORY_URL}" ${auth_args})"
    echo "${metadata}" | jq -e \
      --arg schematic_id "${SCHEMATIC_ID}" \
      --arg version "${VERSION}" \
      --arg format "${format}" '
      .version == $version
      and .schematic_id == $schematic_id
      and .format == $format
      and (.digest == null or (.digest | startswith("sha256:")))' >/dev/null
    if [ "${ALLOW_MISSING_DIGEST}" != "1" ]; then
        echo "${metadata}" | jq -e '.digest | startswith("sha256:")' >/dev/null
    fi
    jq -c \
        --arg promoted_at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
        --arg channel "${CHANNEL}" \
        '. + {promoted_at: $promoted_at, channel: $channel}' \
        <<EOF >> "${AUDIT_LOG}"
${metadata}
EOF
    printf '%s\n' "${metadata}" >> "${manifest_items}"
done

jq -s \
    --arg schema_version "katana.io/factory-release-promotion/v1alpha1" \
    --arg promoted_at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    --arg channel "${CHANNEL}" \
    --arg schematic_id "${SCHEMATIC_ID}" \
    --arg version "${VERSION}" \
    '{
        schema_version: $schema_version,
        promoted_at: $promoted_at,
        channel: $channel,
        schematic_id: $schematic_id,
        version: $version,
        artifact_formats: ["iso", "uki", "raw", "installer-oci"],
        artifacts: .
    }' \
    "${manifest_items}" > "${MANIFEST}.tmp"
mv "${MANIFEST}.tmp" "${MANIFEST}"
manifest_digest="$(sha256sum "${MANIFEST}" | awk '{print "sha256:" $1}')"

jq -e '
  (.artifacts | length) == 4
  and ([.artifacts[].format] | sort) == ["installer-oci", "iso", "raw", "uki"]
  and ([.artifacts[].digest] | all(. != null and startswith("sha256:")))
' "${MANIFEST}" >/dev/null

printf '%s\n' "${manifest_digest}" > "${MANIFEST}.sha256"
jq --arg manifest_digest "${manifest_digest}" \
    '. + {payload_digest: $manifest_digest}' \
    "${MANIFEST}" > "${MANIFEST}.tmp"
mv "${MANIFEST}.tmp" "${MANIFEST}"

echo "factory release promotion preflight passed"
echo "audit log: ${AUDIT_LOG}"
echo "manifest: ${MANIFEST}"
echo "manifest digest: ${manifest_digest}"
