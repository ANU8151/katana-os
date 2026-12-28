#!/bin/sh
set -eu

workflow=".github/workflows/talos-matrix.yaml"
factory="crates/katana-factory/src/main.rs"
models="crates/katana-factory/src/models.rs"
promotion="hack/promote-factory-release.sh"
resource_api="crates/katana-api/src/services/resource.rs"
tpm="crates/katana-crypto/src/tpm.rs"

for path in "${workflow}" "${factory}" "${models}" "${promotion}" "${resource_api}" "${tpm}"; do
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

grep -q "KATANA_FACTORY_CHANNELS_FILE" "${factory}" || {
    echo "factory promotion must support transactional channel state" >&2
    exit 1
}

grep -q "KATANA_FACTORY_ENABLE_CHANNEL_MUTATION" "${factory}" || {
    echo "factory promotion commits must require explicit mutation opt-in" >&2
    exit 1
}

grep -q "KATANA_RESOURCE_EVENT_STORE_DIR" "${resource_api}" || {
    echo "resource API must expose persistent event store mirror contract" >&2
    exit 1
}

grep -q "tpm::validated_state_handle" crates/katana-installer/src/state.rs &&
    grep -q "StateAccess::mount_existing_or_blank" crates/katana-init/src/mounts.rs &&
    grep -q "StateAccess::for_install" crates/katana-installer/src/full_install.rs &&
    grep -q "validate_fde_lifecycle_policy()?" "${tpm}" || {
    echo "TPM/FDE lifecycle validation policy is required" >&2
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
