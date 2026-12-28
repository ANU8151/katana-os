#!/bin/sh
# Build-time helper shared by the ISO and installed rootfs builders.
set -eu

target_root="${1:?Usage: bundle-tpm2-tools.sh <rootfs> <image_variant> <external_cache>}"
variant="${2:?Missing image variant}"
external_cache="${3:?Missing external artifact cache}"
set -- tpm2_createprimary tpm2_create tpm2_load tpm2_unseal tpm2_evictcontrol \
    tpm2_pcrread tpm2_quote tpm2_checkquote tpm2_readpublic

# Only public provisioning inputs belong in a verified rootfs. Never
# package the unsealed STATE key, an AK context or TPM owner credentials.
fde_dir="$target_root/usr/share/katana/fde"
rm -f "$fde_dir/handle" "$fde_dir/policy.bin" "$fde_dir/ak-registry.json"
if [ -n "${KATANA_TPM_SEAL_HANDLE:-}${KATANA_TPM_SEAL_POLICY_FILE:-}${KATANA_TPM_AK_REGISTRY:-}" ]; then
    : "${KATANA_TPM_SEAL_HANDLE:?missing STATE handle}"
    : "${KATANA_TPM_SEAL_POLICY_FILE:?missing STATE PCR policy}"
    : "${KATANA_TPM_AK_REGISTRY:?missing STATE AK registry}"
    mkdir -p "$fde_dir"
    printf '%s\n' "$KATANA_TPM_SEAL_HANDLE" > "$fde_dir/handle"
    install -m 0644 "$KATANA_TPM_SEAL_POLICY_FILE" "$fde_dir/policy.bin"
    install -m 0644 "$KATANA_TPM_AK_REGISTRY" "$fde_dir/ak-registry.json"
fi

find_cached_driver() {
    [ -d "$1" ] || return 0
    find "$1" -name libtss2-tcti-device.so.0 -print -quit
}

# Download from the build host's configured distro repositories. Extract into
# the build cache so the host package database and system PATH need no changes.
fetch_tpm2_tools() (
    flock 9 || exit 1
    if [ -x "${cache_dir}/root/usr/bin/tpm2_create" ] &&
        { [ -f "${device_driver}" ] || [ -f "$(find_cached_driver "${cache_dir}/root")" ]; }; then
        return 0
    fi

    driver_package=
    if [ ! -f "${device_driver}" ]; then
        for package in libtss2-tcti-device0t64 libtss2-tcti-device0; do
            if LC_ALL=C apt-cache policy "${package}" |
                awk '$1 == "Candidate:" && $2 != "(none)" {found=1} END {exit !found}'; then
                driver_package="${package}"
                break
            fi
        done
        if [ -z "${driver_package}" ]; then
            echo "ERROR: no TPM2 device TCTI package in the configured APT repositories" >&2
            exit 1
        fi
    fi

    # Let APT resolve packages needed alongside the libraries already on the host.
    set -- tpm2-tools
    if [ -n "${driver_package}" ]; then
        set -- "$@" "${driver_package}"
    fi
    plan="$(LC_ALL=C apt-get -s --no-install-recommends install "$@")" || exit 1
    packages="$(
        { printf '%s\n' "$@"; printf '%s\n' "${plan}" | awk '$1 == "Inst" {print $2}'; } | sort -u
    )"
    stage="$(mktemp -d "${cache_dir}/stage.XXXXXX")" || exit 1
    trap 'rm -rf "${stage}"' EXIT
    (
        cd "${stage}" || exit 1
        # Package names from APT are whitespace-separated here.
        # shellcheck disable=SC2086
        apt-get download ${packages}
    ) || exit 1
    for archive in "${stage}"/*.deb; do
        dpkg-deb -x "${archive}" "${stage}/root" || exit 1
    done
    [ -x "${stage}/root/usr/bin/tpm2_create" ] || exit 1
    if [ ! -f "${device_driver}" ] && [ ! -f "$(find_cached_driver "${stage}/root")" ]; then
        echo "ERROR: downloaded TPM2 packages do not contain the device TCTI library" >&2
        exit 1
    fi
    if [ -d "${cache_dir}/root" ]; then
        mv -T "${cache_dir}/root" "${stage}/old-root" || exit 1
    fi
    mv -T "${stage}/root" "${cache_dir}/root"
) 9>"${cache_dir}/.lock"

device_driver="$(ldconfig -p | awk '$1 == "libtss2-tcti-device.so.0" && !found++ {print $NF}')"
host_tools_ready=true
for tool do
    if ! command -v "${tool}" >/dev/null; then
        host_tools_ready=false
        break
    fi
done

tool_root=
library_path=
if [ "${host_tools_ready}" = false ] || [ ! -f "${device_driver}" ]; then
    cache_dir="${external_cache}/tpm2"
    if [ "${variant}" != production ] && [ ! -x "${cache_dir}/root/usr/bin/tpm2_create" ]; then
        echo "WARN: TPM2 runtime tools unavailable in this ${variant} image" >&2
        exit 0
    fi
    mkdir -p "${cache_dir}"
    cache_dir="$(cd "${cache_dir}" && pwd)"
    if [ ! -x "${cache_dir}/root/usr/bin/tpm2_create" ] ||
        { [ ! -f "${device_driver}" ] && [ ! -f "$(find_cached_driver "${cache_dir}/root")" ]; }; then
        if ! command -v apt-get >/dev/null || ! command -v dpkg-deb >/dev/null; then
            echo "ERROR: install tpm2-tools and its device TCTI library to build the production rootfs" >&2
            exit 1
        fi
        if ! fetch_tpm2_tools; then
            echo "ERROR: could not cache the TPM2 tools from APT; check the configured package sources" >&2
            exit 1
        fi
    fi
    tool_root="${cache_dir}/root"
    export PATH="${tool_root}/usr/bin:${PATH}"
    library_path="$(find "${tool_root}" -name '*.so*' -printf '%h\n' | sort -u | paste -sd:)"
    cached_driver="$(find_cached_driver "${tool_root}")"
    if [ -n "${cached_driver}" ]; then
        device_driver="${cached_driver}"
    fi
    echo "  using cached TPM2 tools: ${tool_root}"
fi

copy_tool_dependencies() {
    dep_output="$(LD_LIBRARY_PATH="${library_path}${library_path:+:}${LD_LIBRARY_PATH:-}" ldd "$1")"
    case "${dep_output}" in
        *"not found"*)
            echo "ERROR: missing TPM2 runtime dependency for $1" >&2
            exit 1
            ;;
    esac
    printf '%s\n' "${dep_output}" |
        awk '/=> \// {print $3} /^[[:space:]]*\// {print $1}' |
        while IFS= read -r dependency; do
            install -D -m 0755 "${dependency}" "${target_root}${dependency#"${tool_root}"}" || exit 1
        done
}

mkdir -p "${target_root}/usr/local/bin"
last_source=
last_target=
for tool do
    source_path="$(readlink -f "$(command -v "${tool}")")"
    target_path="${target_root}/usr/local/bin/${tool}"
    if [ "${source_path}" = "${last_source}" ]; then
        ln -f "${last_target}" "${target_path}"
    else
        install -m 0755 "${source_path}" "${target_path}"
        copy_tool_dependencies "${source_path}"
        last_source="${source_path}"
        last_target="${target_path}"
    fi
done

# The TCTI loader uses dlopen, so ldd on the tools alone omits this driver.
copy_tool_dependencies "${device_driver}"
install -D -m 0755 "${device_driver}" "${target_root}${device_driver#"${tool_root}"}"

# The tools may come from an unpacked distro package on PATH.
tools_prefix="$(dirname "$(dirname "$(readlink -f "$(command -v tpm2_create)")")")"
for package in tpm2-tools libtss2-tcti-device0 libtss2-tcti-device0t64; do
    license_path="/usr/share/doc/${package}/copyright"
    source_path="${license_path}"
    if [ "${package}" = tpm2-tools ]; then
        source_path="${tools_prefix}/share/doc/${package}/copyright"
    elif [ -f "${tool_root}${license_path}" ]; then
        source_path="${tool_root}${license_path}"
    fi
    if [ -f "${source_path}" ]; then
        install -D -m 0644 "${source_path}" "${target_root}${license_path}"
    fi
done
echo "  bundled: TPM2 tools and device TCTI"
