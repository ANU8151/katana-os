#!/bin/sh
set -eu

workflow=".github/workflows/talos-matrix.yaml"
factory="crates/katana-factory/src/main.rs"
models="crates/katana-factory/src/models.rs"
promotion="hack/promote-factory-release.sh"

for path in "${workflow}" "${factory}" "${models}" "${promotion}"; do
    [ -f "${path}" ] || {
        echo "missing release contract file: ${path}" >&2
        exit 1
    }
done

grep -q "/api/v1/releases/promotions" "${factory}" || {
    echo "factory promotion API route is required" >&2
    exit 1
}

grep -q "PromoteReleaseRequest" "${models}" || {
    echo "factory promotion request model is required" >&2
    exit 1
}

grep -q "artifact_matrix_digest" "${promotion}" || {
    echo "promotion preflight must emit artifact_matrix_digest" >&2
    exit 1
}

grep -q "Release artifact provenance hygiene" "${workflow}" || {
    echo "release workflow must enforce artifact provenance hygiene" >&2
    exit 1
}

grep -q "katana-network daemon hotplug smoke" "${workflow}" || {
    echo "release workflow must include katana-network daemon hotplug smoke" >&2
    exit 1
}

grep -q "TPM quote smoke" "${workflow}" || {
    echo "release workflow must include TPM quote smoke" >&2
    exit 1
}

echo "release infra contracts check passed"
