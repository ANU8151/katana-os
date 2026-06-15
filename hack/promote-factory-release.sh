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
ready_digest="$(printf '%s' "${ready}" | sha256sum | awk '{print "sha256:" $1}')"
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
catalog_digest="$(printf '%s' "${catalog}" | sha256sum | awk '{print "sha256:" $1}')"
echo "${catalog}" | jq -e --arg version "${VERSION}" '
  (.versions[]? == $version)
  and (.supply_chain.artifact_cache_backends | type == "array")
  and ((.supply_chain.artifact_cache_backends | length) > 0)' >/dev/null

mkdir -p "$(dirname "${AUDIT_LOG}")"
mkdir -p "$(dirname "${MANIFEST}")"
manifest_items="$(mktemp)"
transaction_id="$(printf '%s:%s:%s:%s' "${CHANNEL}" "${VERSION}" "${SCHEMATIC_ID}" "${catalog_digest}" | sha256sum | awk '{print "sha256:" $1}')"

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
    --arg transaction_id "${transaction_id}" \
    --arg ready_digest "${ready_digest}" \
    --arg catalog_digest "${catalog_digest}" \
    '{
        schema_version: $schema_version,
        transaction_id: $transaction_id,
        promotion_state: "preflight_verified",
        promoted_at: $promoted_at,
        channel: $channel,
        schematic_id: $schematic_id,
        version: $version,
        immutability: {
            channel_resolved_to_version: true,
            version_required: true,
            digest_required: true,
            artifact_matrix_required: true
        },
        source_integrity: {
            readyz_sha256: $ready_digest,
            catalog_sha256: $catalog_digest
        },
        artifact_formats: ["iso", "uki", "raw", "installer-oci"],
        artifacts: .
    }' \
    "${manifest_items}" > "${MANIFEST}.tmp"
mv "${MANIFEST}.tmp" "${MANIFEST}"
manifest_digest="$(sha256sum "${MANIFEST}" | awk '{print "sha256:" $1}')"
artifact_matrix_digest="$(jq -c '[.artifacts[] | {format, digest, schematic_id, version}] | sort_by(.format)' "${MANIFEST}" | sha256sum | awk '{print "sha256:" $1}')"

jq -e '
  (.artifacts | length) == 4
  and ([.artifacts[].format] | sort) == ["installer-oci", "iso", "raw", "uki"]
  and ([.artifacts[].digest] | all(. != null and startswith("sha256:")))
  and ([.artifacts[].version] | unique | length) == 1
  and ([.artifacts[].schematic_id] | unique | length) == 1
' "${MANIFEST}" >/dev/null

printf '%s\n' "${manifest_digest}" > "${MANIFEST}.sha256"
jq --arg manifest_digest "${manifest_digest}" \
    --arg artifact_matrix_digest "${artifact_matrix_digest}" \
    '. + {
        payload_digest: $manifest_digest,
        artifact_matrix_digest: $artifact_matrix_digest,
        promotion_state: "ready_for_immutable_channel_transaction"
    }' \
    "${MANIFEST}" > "${MANIFEST}.tmp"
mv "${MANIFEST}.tmp" "${MANIFEST}"
final_manifest_digest="$(sha256sum "${MANIFEST}" | awk '{print "sha256:" $1}')"
printf '%s\n' "${final_manifest_digest}" > "${MANIFEST}.sha256"

jq -n -c \
    --arg observed_at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    --arg transaction_id "${transaction_id}" \
    --arg manifest "${MANIFEST}" \
    --arg final_manifest_digest "${final_manifest_digest}" \
    '{
        event: "factory_release_promotion_manifest_ready",
        observed_at: $observed_at,
        transaction_id: $transaction_id,
        manifest: $manifest,
        manifest_digest: $final_manifest_digest
    }' >> "${AUDIT_LOG}"

echo "factory release promotion preflight passed"
echo "audit log: ${AUDIT_LOG}"
echo "manifest: ${MANIFEST}"
echo "manifest digest: ${final_manifest_digest}"
