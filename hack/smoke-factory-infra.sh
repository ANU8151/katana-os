#!/bin/sh
set -eu

FACTORY_URL="${FACTORY_URL:-http://localhost:8080}"
FACTORY_TOKEN="${FACTORY_TOKEN:-${KATANA_FACTORY_AUTH_TOKEN:-}}"
KATANACTL="${KATANACTL:-build/dist/katanactl}"
SCHEMATIC_ID="${SCHEMATIC_ID:-}"
CHANNEL="${CHANNEL:-stable}"
FORMAT="${FORMAT:-iso}"
OUTPUT="${OUTPUT:-katana-${CHANNEL}.${FORMAT}}"
BUILD="${BUILD:-0}"
REQUIRE_COSIGN="${REQUIRE_COSIGN:-0}"

for command in curl jq; do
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

echo "==> Probing factory readiness"
factory_get "/readyz" | jq -e --arg require_cosign "${REQUIRE_COSIGN}" '
  .status == "ready"
  and (.shared_artifact_store | type == "boolean")
  and (.artifact_cache_backends | type == "array")
  and ((.artifact_cache_backends | length) > 0)
  and (.cosign_blob_signing | type == "boolean")
  and (.cosign_oci_verification | type == "boolean")
  and (
    $require_cosign != "1"
    or (.cosign_blob_signing == true or .cosign_oci_verification == true)
  )' >/dev/null

echo "==> Probing factory catalog and channel ${CHANNEL}"
factory_get "/api/v1/catalog" | jq -e --arg channel "${CHANNEL}" '
  .api_version == "v1"
  and (.supply_chain.artifact_cache_backends | type == "array")
  and (.channels[]? | select(.name == $channel) | .version | length > 0)' >/dev/null

if [ -z "${SCHEMATIC_ID}" ]; then
    echo "SCHEMATIC_ID is required for artifact/build smoke" >&2
    echo "catalog/readyz checks passed" >&2
    exit 0
fi

echo "==> Probing artifact metadata for ${SCHEMATIC_ID}:${CHANNEL}/${FORMAT}"
# shellcheck disable=SC2086
"${KATANACTL}" --format json factory artifact "${SCHEMATIC_ID}" "${CHANNEL}" "${FORMAT}" \
    --factory "${FACTORY_URL}" ${auth_args} | jq -e \
    --arg channel "${CHANNEL}" '
      .channel == $channel
      and (.version | length > 0)
      and (.digest == null or (.digest | startswith("sha256:")))' >/dev/null

if [ "${BUILD}" = "1" ]; then
    echo "==> Building/downloading ${FORMAT} for channel ${CHANNEL}"
    # shellcheck disable=SC2086
    "${KATANACTL}" factory download "${SCHEMATIC_ID}" "${CHANNEL}" "${FORMAT}" \
        --factory "${FACTORY_URL}" ${auth_args} --output "${OUTPUT}"
    test -s "${OUTPUT}"
    echo "downloaded: ${OUTPUT}"
else
    echo "set BUILD=1 to build/download ${FORMAT}"
fi

echo "factory infra smoke passed"
