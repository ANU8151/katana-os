#!/bin/sh
set -eu

if [ "$#" -lt 3 ]; then
    echo "usage: $0 <source-registry> <destination-registry> <version>... [catalog-dir]" >&2
    exit 2
fi

SOURCE_REGISTRY="${1%/}"
DESTINATION_REGISTRY="${2%/}"
shift 2

if ! command -v skopeo >/dev/null 2>&1; then
    echo "skopeo is required to mirror OCI images and signatures" >&2
    exit 1
fi

mirror() {
    image="$1"
    source="${SOURCE_REGISTRY}/${image}"
    destination="${DESTINATION_REGISTRY}/${image}"
    echo "==> Mirroring ${source} -> ${destination}"
    skopeo copy --all "docker://${source}" "docker://${destination}"

    # Cosign stores signatures under a deterministic sha256-<digest>.sig tag.
    digest="$(skopeo inspect --format '{{.Digest}}' "docker://${source}")"
    signature_tag="sha256-$(printf '%s' "${digest}" | sed 's/^sha256://').sig"
    skopeo copy --all \
        "docker://${SOURCE_REGISTRY}/anu8151/katana:${signature_tag}" \
        "docker://${DESTINATION_REGISTRY}/anu8151/katana:${signature_tag}" \
        2>/dev/null || true
}

for version in "$@"; do
    mirror "anu8151/katana:${version}"
    catalog_dir="${KATANA_FACTORY_CATALOG_DIR:-build/_factory/catalog}"
    for catalog in "${catalog_dir}/${version}/extensions.json" "${catalog_dir}/${version}/overlays.json"; do
        [ -f "${catalog}" ] || continue
        if ! command -v jq >/dev/null 2>&1; then
            echo "jq is required to mirror catalog references from ${catalog}" >&2
            exit 1
        fi
        jq -r '.[] | .ref // .image // empty' "${catalog}" | while IFS= read -r reference; do
            case "${reference}" in
                "${SOURCE_REGISTRY}/"*) mirror "${reference#"${SOURCE_REGISTRY}/"}" ;;
                *) echo "WARN: skipping external catalog reference ${reference}" >&2 ;;
            esac
        done
    done
done

echo "==> Mirror complete"
