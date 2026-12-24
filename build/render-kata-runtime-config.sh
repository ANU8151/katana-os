#!/bin/sh
# Render Kata Containers 4.x runtime-rs Dragonball configuration from the
# configuration and dm-verity base image shipped in the verified release.
set -eu

SOURCE_CONFIG="${1:?Usage: render-kata-runtime-config.sh <source> <output> <kernel> <image> <verity-params-file> <debug> <log-level>}"
OUTPUT_CONFIG="${2:?}"
KERNEL_PATH="${3:?}"
IMAGE_PATH="${4:?}"
VERITY_PARAMS_FILE="${5:?}"
DEBUG_ENABLED="${6:-false}"
LOG_LEVEL="${7:-info}"

case "${DEBUG_ENABLED}" in
    true|false) ;;
    *)
        echo "ERROR: Kata debug value must be true or false: ${DEBUG_ENABLED}" >&2
        exit 1
        ;;
esac

case "${LOG_LEVEL}" in
    trace|debug|info|warn|error|critical) ;;
    *)
        echo "ERROR: unsupported Kata log level: ${LOG_LEVEL}" >&2
        exit 1
        ;;
esac

# 4.5.0 still includes the full OCI spec at DEBUG level.
if [ "${DEBUG_ENABLED}" = false ] && { [ "${LOG_LEVEL}" = debug ] || [ "${LOG_LEVEL}" = trace ]; }; then
    echo "ERROR: verbose Kata logging requires an explicit debug build" >&2
    exit 1
fi

if [ ! -s "${SOURCE_CONFIG}" ]; then
    echo "ERROR: Kata 4.x Dragonball source configuration is missing: ${SOURCE_CONFIG}" >&2
    exit 1
fi

if [ ! -s "${VERITY_PARAMS_FILE}" ]; then
    echo "ERROR: Kata dm-verity parameters are missing: ${VERITY_PARAMS_FILE}" >&2
    exit 1
fi

VERITY_PARAMS="$(sed -n 's/^[[:space:]]*\(root_hash=.*\)[[:space:]]*$/\1/p' "${VERITY_PARAMS_FILE}" | head -n 1)"
if [ -z "${VERITY_PARAMS}" ]; then
    echo "ERROR: invalid Kata dm-verity parameters in ${VERITY_PARAMS_FILE}" >&2
    exit 1
fi

mkdir -p "$(dirname "${OUTPUT_CONFIG}")"
TEMP_CONFIG="${OUTPUT_CONFIG}.tmp.$$"
trap 'rm -f "${TEMP_CONFIG}"' EXIT INT TERM

awk \
    -v kernel_path="${KERNEL_PATH}" \
    -v image_path="${IMAGE_PATH}" \
    -v verity_params="${VERITY_PARAMS}" \
    -v debug_enabled="${DEBUG_ENABLED}" \
    -v log_level="${LOG_LEVEL}" '
    /^\[/ { section = $0 }
    section == "[agent.kata]" && $0 == section {
        print
        print "dial_timeout_ms = 250"
        print "reconnect_timeout_ms = 60000"
        print "health_check_request_timeout_ms = 30000"
        print "create_container_timeout = 60"
        next
    }
    # Replace supported timeout defaults and drop the unsupported request_timeout_ms.
    section == "[agent.kata]" && /^[[:space:]]*#?[[:space:]]*(dial_timeout_ms|reconnect_timeout_ms|request_timeout_ms|health_check_request_timeout_ms|create_container_timeout)[[:space:]]*=/ { next }
    /^[[:space:]]*#?[[:space:]]*disable_block_device_use[[:space:]]*=/ { next }

    section == "[hypervisor.dragonball]" && /^kernel[[:space:]]*=/ {
        printf "kernel = \"%s\"\n", kernel_path
        next
    }
    section == "[hypervisor.dragonball]" && /^image[[:space:]]*=/ {
        printf "image = \"%s\"\n", image_path
        next
    }
    section == "[hypervisor.dragonball]" && /^initrd[[:space:]]*=/ {
        next
    }
    section == "[hypervisor.dragonball]" && /^kernel_params[[:space:]]*=/ {
        print
        printf "kernel_verity_params = \"%s\"\n", verity_params
        next
    }
    section == "[hypervisor.dragonball]" && /^default_memory[[:space:]]*=/ {
        print "default_memory = 256"
        next
    }
    section == "[hypervisor.dragonball]" && /^enable_debug[[:space:]]*=/ {
        printf "enable_debug = %s\n", debug_enabled
        next
    }
    section == "[hypervisor.dragonball]" && /^log_level[[:space:]]*=/ {
        printf "log_level = \"%s\"\n", log_level
        next
    }
    section == "[agent.kata]" && /^enable_debug[[:space:]]*=/ {
        printf "enable_debug = %s\n", debug_enabled
        next
    }
    section == "[agent.kata]" && /^log_level[[:space:]]*=/ {
        printf "log_level = \"%s\"\n", log_level
        next
    }
    section == "[runtime]" && /^enable_debug[[:space:]]*=/ {
        printf "enable_debug = %s\n", debug_enabled
        next
    }
    section == "[runtime]" && /^log_level[[:space:]]*=/ {
        printf "log_level = \"%s\"\n", log_level
        next
    }
    section == "[runtime]" && /^internetworking_model[[:space:]]*=/ {
        print "internetworking_model = \"tcfilter\""
        next
    }
    section == "[hypervisor.dragonball]" && /^shared_fs[[:space:]]*=/ {
        print "shared_fs = \"inline-virtio-fs\""
        next
    }
    section == "[hypervisor.dragonball]" && /^(virtio_fs_daemon|valid_virtio_fs_daemon_paths|virtio_fs_extra_args)[[:space:]]*=/ {
        next
    }
    section == "[agent.kata]" && /^(enable_tracing|debug_console_enabled)[[:space:]]*=/ {
        print $1 " = false"
        next
    }
    section == "[runtime]" && /^(enable_tracing|enable_pprof|keep_abnormal)[[:space:]]*=/ {
        print $1 " = false"
        next
    }

    { print }
' "${SOURCE_CONFIG}" > "${TEMP_CONFIG}"

for required in \
    '[hypervisor.dragonball]' \
    '[hypervisor.dragonball.factory]' \
    'enable_template = false' \
    "kernel = \"${KERNEL_PATH}\"" \
    "image = \"${IMAGE_PATH}\"" \
    "kernel_verity_params = \"${VERITY_PARAMS}\"" \
    'default_memory = 256' \
    'shared_fs = "inline-virtio-fs"' \
    '[agent.kata]' \
    '[runtime]' \
    'hypervisor_name = "dragonball"' \
    'agent_name = "kata"' \
    'internetworking_model = "tcfilter"' \
    'use_passfd_io = true'; do
    if ! grep -Fqx "${required}" "${TEMP_CONFIG}"; then
        echo "ERROR: rendered Kata 4.x config is missing: ${required}" >&2
        exit 1
    fi
done

if ! grep -Eq '^rootfs_type[[:space:]]*=[[:space:]]*"(erofs|ext4|xfs)"$' "${TEMP_CONFIG}"; then
    echo "ERROR: Kata Dragonball source config must declare its guest rootfs type" >&2
    exit 1
fi

if grep -Eq '^(initrd|virtio_fs_daemon|valid_virtio_fs_daemon_paths|virtio_fs_extra_args|enable_discard|request_timeout_ms)[[:space:]]*=' "${TEMP_CONFIG}"; then
    echo "ERROR: rendered Kata configuration contains an incompatible external-daemon or unsupported setting" >&2
    exit 1
fi

# Only the in-process Dragonball backend is packaged. Keep cold boots and
# the agent's default host-CID filter, including on nested Hyper-V nodes.
if grep -E '^[[:space:]]*\[hypervisor\.' "${TEMP_CONFIG}" | \
    grep -Ev '^\[hypervisor\.dragonball(\.factory)?\]$' >/dev/null; then
    echo "ERROR: rendered Kata configuration contains an unexpected hypervisor section" >&2
    exit 1
fi
if grep -Eq '^[[:space:]]*(template_pool[[:space:]]*=|enable_template[[:space:]]*=[[:space:]]*true|kernel_params[[:space:]]*=.*agent\.server_addr=)' "${TEMP_CONFIG}"; then
    echo "ERROR: Kata VM templates and agent listener overrides are unsupported" >&2
    exit 1
fi

if grep -Eq '^(default_hypervisor|disable_nested_virtualization|enable_virtio_fs|init_timeout)[[:space:]]*=' "${TEMP_CONFIG}"; then
    echo "ERROR: rendered Kata configuration contains an obsolete pre-4.x option" >&2
    exit 1
fi

mv "${TEMP_CONFIG}" "${OUTPUT_CONFIG}"
trap - EXIT INT TERM
