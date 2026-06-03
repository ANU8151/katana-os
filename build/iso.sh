#!/bin/sh
# Katana OS — Talos-style hybrid ISO image (BIOS + EFI)
#
# Architecture:
#   Stage 1: mini-initrd (cpio.gz) — loop/squashfs module loading + switch_root
#   Stage 2: squashfs rootfs       — full Katana system (immutable, dm-verity signed)
#
# Usage:
#   ./iso.sh <workspace_root> <rust_target> <build_dir> <output_dir> [kernel_path]
#
# Outputs:
#   <output_dir>/katana.iso    — hybrid ISO (dd to USB or boot in QEMU/VirtualBox)
#   <build_dir>/rootfs.squashfs  — squashfs rootfs (verity-signed if veritysetup present)
#   <output_dir>/katana.efi    — UKI (if EFI stub found)
#
# Requirements:
#   - xorriso              (ISO assembly — apt install xorriso)
#   - grub-pc-bin          (grub-mkstandalone for BIOS El Torito)
#   - grub-efi-amd64-bin   (grub-mkrescue fallback)
#   - mtools               (mmd/mcopy for FAT ESP image — apt install mtools)
#   - squashfs-tools       (mksquashfs)
#   - busybox-static       (rootfs only — mini-initrd uses katana-loader Rust binary)
#   - zstd                 (initrd compression — apt install zstd)
#   - systemd-boot         (systemd-bootx64.efi — apt install systemd-boot)
#   - veritysetup          (optional, from cryptsetup-bin)
#   - ovmf                 (optional, for UEFI QEMU testing)
#
set -euo pipefail

WORKSPACE_ROOT="${1:?Usage: iso.sh <workspace_root> <rust_target> <build_dir> <output_dir> [kernel]}"
RUST_TARGET="${2:?}"
BUILD_DIR="${3:?}"
OUTPUT_DIR="${4:?}"
KERNEL="${5:-}"

# IK_DEV_ISO=1 → GRUB defaults to DEV MODE (no mTLS, for testing).
# Production ISOs always boot Slot-A by default.
IK_DEV_ISO="${IK_DEV_ISO:-0}"

# Resolve relative paths to absolute so subshell cd doesn't break them.
mkdir -p "${BUILD_DIR}" "${OUTPUT_DIR}"
BUILD_DIR="$(cd "${BUILD_DIR}" && pwd)"
OUTPUT_DIR="$(cd "${OUTPUT_DIR}" && pwd)"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

CARGO_RELEASE="${WORKSPACE_ROOT}/target/${RUST_TARGET}/release"
ISO_ROOT="${BUILD_DIR}/iso-root"
ROOTFS_DIR="${BUILD_DIR}/iso-rootfs"
MINI_INITRD_DIR="${BUILD_DIR}/mini-initrd"
SQUASHFS="${BUILD_DIR}/rootfs.squashfs"
INITRD="${BUILD_DIR}/katana.initrd"
ISO_OUT="${OUTPUT_DIR}/katana.iso"
UKI_OUT="${OUTPUT_DIR}/katana.efi"

GIT_SHA="$(cd "${WORKSPACE_ROOT}" && git rev-parse --short HEAD 2>/dev/null || echo "dev")"
VERSION="$(grep '^version' "${WORKSPACE_ROOT}/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/' 2>/dev/null || echo "0.1.0")"

# Kata runtime log level: debug for dev-iso, warn for production.
KATA_LOG_LEVEL="warn"
KATA_ENABLE_DEBUG="false"
if [ "${IK_DEV_ISO}" = "1" ]; then
    KATA_LOG_LEVEL="debug"
    KATA_ENABLE_DEBUG="true"
fi

if [ "${KATANA_ASSETS_ONLY:-0}" = "1" ]; then
    echo "==> Building Katana OS assets (Talos-style squashfs+mini-initrd)..."
else
    echo "==> Building Katana ISO (Talos-style squashfs+mini-initrd)..."
fi
echo "    Version : ${VERSION} (${GIT_SHA})"

# ── Firmware helpers ─────────────────────────────────────────────────────────
#
# Linux's CONFIG_FW_LOADER resolves blobs directly from /lib/firmware/ without
# udev or mdev — as long as the files are present when the driver's probe()
# runs.  Two destinations are populated from the same build cache:
#
#   Rootfs squashfs /lib/firmware/  — drivers that probe AFTER pivot_root.
#   Mini-initrd /lib/firmware/      — drivers that probe BEFORE pivot_root
#                                     (e.g. PCIe NICs enumerated at boot).
#
# Entries are driven by build/firmware.list so adding a new NIC family only
# requires one line there, no iso.sh edits.

FW_EXTRACT="${BUILD_DIR}/external/linux-firmware-extract"
FIRMWARE_LIST="${SCRIPT_DIR}/firmware.list"

# ensure_firmware_cache — fills FW_EXTRACT from host /lib/firmware/ (instant)
# or downloads linux-firmware deb (slow, cached). Idempotent.
ensure_firmware_cache() {
    [ -f "${FIRMWARE_LIST}" ] || return 0

    # Check whether every listed entry is already cached.
    local _all_present=1
    while IFS= read -r _e || [ -n "${_e}" ]; do
        _e="$(echo "${_e%%#*}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
        [ -z "${_e}" ] && continue
        [ -e "${FW_EXTRACT}/lib/firmware/${_e}" ] || { _all_present=0; break; }
    done < "${FIRMWARE_LIST}"
    [ "${_all_present}" = "1" ] && return 0

    echo "==> Populating firmware build cache..."
    mkdir -p "${FW_EXTRACT}/lib/firmware"

    # Fast path: copy from the build machine's own /lib/firmware/ (no download).
    while IFS= read -r _e || [ -n "${_e}" ]; do
        _e="$(echo "${_e%%#*}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
        [ -z "${_e}" ] && continue
        [ -e "${FW_EXTRACT}/lib/firmware/${_e}" ] && continue
        if [ -e "/lib/firmware/${_e}" ]; then
            mkdir -p "${FW_EXTRACT}/lib/firmware/$(dirname "${_e}")"
            cp -a "/lib/firmware/${_e}" "${FW_EXTRACT}/lib/firmware/$(dirname "${_e}")/"
            echo "  cached from host: ${_e}"
        fi
    done < "${FIRMWARE_LIST}"

    # Slow path: download linux-firmware deb for anything still missing.
    local _still_missing=0
    while IFS= read -r _e || [ -n "${_e}" ]; do
        _e="$(echo "${_e%%#*}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
        [ -z "${_e}" ] && continue
        [ -e "${FW_EXTRACT}/lib/firmware/${_e}" ] || { _still_missing=1; break; }
    done < "${FIRMWARE_LIST}"

    if [ "${_still_missing}" = "1" ]; then
        echo "  Downloading linux-firmware (deb)..."
        mkdir -p "${BUILD_DIR}/external"
        ( cd "${BUILD_DIR}/external" && apt-get download linux-firmware 2>/dev/null || true )
        _fw_deb="$(ls "${BUILD_DIR}/external"/linux-firmware_*.deb 2>/dev/null | head -1 || true)"
        if [ -n "${_fw_deb}" ]; then
            dpkg-deb -x "${_fw_deb}" "${FW_EXTRACT}" 2>/dev/null || true
            echo "  linux-firmware deb extracted into build cache"
        else
            echo "  WARN: linux-firmware deb not found — some NICs may run degraded" >&2
        fi
    fi
}

# install_firmware_to <dest_lib_firmware_dir> — copies each entry from
# firmware.list into <dest> (e.g. "${ROOTFS_DIR}/lib/firmware").
install_firmware_to() {
    local _dest="$1"
    ensure_firmware_cache
    [ -f "${FIRMWARE_LIST}" ] || return 0
    mkdir -p "${_dest}"
    while IFS= read -r _e || [ -n "${_e}" ]; do
        _e="$(echo "${_e%%#*}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
        [ -z "${_e}" ] && continue
        if [ -e "${FW_EXTRACT}/lib/firmware/${_e}" ]; then
            mkdir -p "${_dest}/$(dirname "${_e}")"
            cp -a "${FW_EXTRACT}/lib/firmware/${_e}" "${_dest}/$(dirname "${_e}")/"
            _fw_count="$(find "${_dest}/${_e}" -type f 2>/dev/null | wc -l)"
            echo "  bundled: ${_e} (${_fw_count} files) → ${_dest}"
        else
            echo "  WARN: firmware ${_e} not found in cache — skipping" >&2
        fi
    done < "${FIRMWARE_LIST}"
}

verify_realtek_firmware() {
    local _dest="$1"
    if grep -Eq '^[[:space:]]*rtl_nic([[:space:]#]|$)' "${FIRMWARE_LIST}" &&
        [ ! -f "${_dest}/rtl_nic/rtl8168g-2.fw" ] &&
        [ ! -f "${_dest}/rtl_nic/rtl8168g-2.fw.zst" ]; then
        echo "FATAL: required Realtek firmware rtl_nic/rtl8168g-2.fw(.zst) is absent from ${_dest}" >&2
        exit 1
    fi
}

# ── Step A: Locate kernel ──────────────────────────────────────────────────────
#
# Custom-compiled monolithic kernel — all drivers built-in (no .ko files needed).
# Build with: make -C build kernel
#
# Priority:
#   1. Explicit $5 kernel argument (CI/testing override)
#   2. _build/vmlinuz (output of `make kernel`)

if [ -z "${KERNEL}" ]; then
    if [ -f "${BUILD_DIR}/vmlinuz" ]; then
        KERNEL="${BUILD_DIR}/vmlinuz"
    else
        echo "ERROR: No kernel found at ${BUILD_DIR}/vmlinuz." >&2
        echo "  Run: make -C build kernel" >&2
        exit 1
    fi
fi
echo "==> Kernel: ${KERNEL}"

# ── Step B: Verify Katana binaries ─────────────────────────────────────────

REQUIRED_BINS="katana-init katana-pki katana-network katana-api katana-gateway katana-trustd katana-dashboard"
for bin in ${REQUIRED_BINS}; do
    if [ ! -f "${CARGO_RELEASE}/${bin}" ]; then
        echo "ERROR: Missing binary: ${CARGO_RELEASE}/${bin}" >&2
        echo "Run: cargo build --release --target ${RUST_TARGET} --workspace" >&2
        exit 1
    fi
done

# ── Step C: Build squashfs rootfs ─────────────────────────────────────────────
#
# The squashfs contains the full Katana system — everything that used to be
# packed directly into the initrd.  The mini-initrd (Step D) mounts this
# squashfs and exec's switch_root into it.

echo "==> Building squashfs rootfs..."

# Rootfs may contain root-owned files from a previous sudo/Docker build.
# Try unprivileged removal first; fall back to mv-aside (rename works as long
# as the parent dir is user-owned, even if the subdir is root-owned).
if [ -e "${ROOTFS_DIR}" ]; then
    chmod -R u+w "${ROOTFS_DIR}" 2>/dev/null || true
    if ! rm -rf "${ROOTFS_DIR}" 2>/dev/null; then
        sudo rm -rf "${ROOTFS_DIR}" 2>/dev/null || \
            mv "${ROOTFS_DIR}" "${ROOTFS_DIR}.stale.$$"
    fi
fi
mkdir -p \
    "${ROOTFS_DIR}/usr/local/bin" \
    "${ROOTFS_DIR}/usr/lib/katana/kernel" \
    "${ROOTFS_DIR}/etc/katana" \
    "${ROOTFS_DIR}/etc/kata-containers/runtime-rs" \
    "${ROOTFS_DIR}/etc/containerd" \
    "${ROOTFS_DIR}/etc/ssl/certs" \
    "${ROOTFS_DIR}/var/lib/katana/tenants" \
    "${ROOTFS_DIR}/var/lib/katana/pki" \
    "${ROOTFS_DIR}/var/lib/containerd" \
    "${ROOTFS_DIR}/var/log/katana" \
    "${ROOTFS_DIR}/run/kata-containers" \
    "${ROOTFS_DIR}/run/containerd" \
    "${ROOTFS_DIR}/proc" \
    "${ROOTFS_DIR}/sys" \
    "${ROOTFS_DIR}/dev" \
    "${ROOTFS_DIR}/run" \
    "${ROOTFS_DIR}/tmp" \
    "${ROOTFS_DIR}/mnt" \
    "${ROOTFS_DIR}/bin" \
    "${ROOTFS_DIR}/lib64" \
    "${ROOTFS_DIR}/lib/x86_64-linux-gnu"
chmod 1777 "${ROOTFS_DIR}/tmp"
# /var/run → /run symlink (modern Linux convention; netns bind-mounts go here)
ln -sfn /run "${ROOTFS_DIR}/var/run"

# Katana service binaries.
for bin in katana-init katana-pki katana-network katana-api katana-gateway katana-trustd katana-dashboard; do
    cp "${CARGO_RELEASE}/${bin}" "${ROOTFS_DIR}/usr/local/bin/${bin}"
done
# Optional extras.
for bin in katanactl; do
    if [ -f "${CARGO_RELEASE}/${bin}" ]; then
        cp "${CARGO_RELEASE}/${bin}" "${ROOTFS_DIR}/usr/local/bin/${bin}"
    fi
done

# External binaries from build cache.
copy_shared_lib_deps() {
    bin_path="$1"
    [ -s "${bin_path}" ] || return 0
    file "${bin_path}" | grep -q "ELF" || return 0
    file "${bin_path}" | grep -q "statically linked" && return 0

    ldd "${bin_path}" 2>/dev/null \
        | (grep -oE '/[^ ]+\.so[^ ]*' || true) \
        | while read -r lib; do
            [ -f "${lib}" ] || continue
            libname="$(basename "${lib}")"
            dest="${ROOTFS_DIR}/lib/x86_64-linux-gnu/${libname}"
            if [ ! -f "${dest}" ]; then
                cp "${lib}" "${dest}"
                echo "    dep: ${libname}"
            fi
        done
}

bundle_external_binary() {
    name="$1"
    dest="${ROOTFS_DIR}/usr/local/bin/${name}"
    if [ -f "${BUILD_DIR}/external/${name}" ]; then
        cp "${BUILD_DIR}/external/${name}" "${dest}"
        chmod 0755 "${dest}"
        echo "  bundled: ${name}"
        copy_shared_lib_deps "${dest}"
        return 0
    fi
    return 1
}

bundle_kata_binary() {
    name="$1"
    dest="${ROOTFS_DIR}/usr/local/bin/${name}"
    if [ -f "${KATA_TAR}" ]; then
        kata_path="$(tar -I zstd -tf "${KATA_TAR}" 2>/dev/null | grep -E "/${name}$" | head -1 || true)"
        if [ -n "${kata_path}" ]; then
            tar -I zstd -xOf "${KATA_TAR}" "${kata_path}" > "${dest}" 2>/dev/null
            chmod 0755 "${dest}"
            echo "  bundled: ${name} (${kata_path})"
            copy_shared_lib_deps "${dest}"
            return 0
        fi
    fi
    bundle_external_binary "${name}"
}

strip_kata_kernel_debug() {
    local kernel_path="$1"
    [ -s "${kernel_path}" ] || return 0
    local before after
    before="$(du -h "${kernel_path}" | awk '{print $1}')"
    if command -v x86_64-linux-musl-strip >/dev/null 2>&1; then
        x86_64-linux-musl-strip -g "${kernel_path}" 2>/dev/null || true
    elif command -v strip >/dev/null 2>&1; then
        strip -g "${kernel_path}" 2>/dev/null || true
    elif command -v objcopy >/dev/null 2>&1; then
        objcopy --strip-debug "${kernel_path}" 2>/dev/null || true
    else
        echo "  WARN: no strip/objcopy found; Kata guest kernel remains unstripped" >&2
        return 0
    fi
    after="$(du -h "${kernel_path}" | awk '{print $1}')"
    echo "  stripped: kata guest kernel debug symbols (${before} -> ${after})"
}

for ext_bin in containerd virtiofsd; do
    if [ -f "${BUILD_DIR}/external/${ext_bin}" ]; then
        cp "${BUILD_DIR}/external/${ext_bin}" "${ROOTFS_DIR}/usr/local/bin/${ext_bin}"
        echo "  bundled: ${ext_bin}"
    else
        echo "  WARN: ${ext_bin} not found in ${BUILD_DIR}/external/ — workload runtime will be unavailable"
    fi
done

# Copy shared-library dependencies of containerd into the rootfs (glibc builds only).
# Static builds (containerd-static-*) have no deps — skip to avoid pipefail on ldd exit 1.
if [ -f "${ROOTFS_DIR}/usr/local/bin/containerd" ]; then
    if file "${ROOTFS_DIR}/usr/local/bin/containerd" | grep -q "statically linked"; then
        echo "  containerd is statically linked — no shared lib deps needed"
    else
        echo "  Resolving containerd shared library dependencies..."
        ldd "${ROOTFS_DIR}/usr/local/bin/containerd" 2>/dev/null \
            | (grep -oE '/[^ ]+\.so[^ ]*' || true) \
            | while read -r lib; do
            [ -f "${lib}" ] || continue
            libname="$(basename "${lib}")"
            dest="${ROOTFS_DIR}/lib/x86_64-linux-gnu/${libname}"
            if [ ! -f "${dest}" ]; then
                cp "${lib}" "${dest}"
                echo "    dep: ${libname}"
            fi
        done
    fi
fi
# virtiofsd is a static Rust binary — no shared lib deps needed.

# Kata runtime binaries — extract from kata-static.tar.zst when available,
# otherwise fall back to pre-extracted files in build/external.
KATA_TAR="${BUILD_DIR}/external/kata-static.tar.zst"
for kata_bin in containerd-shim-kata-v2 kata-runtime; do
    if ! bundle_kata_binary "${kata_bin}"; then
        echo "  WARN: ${kata_bin} not found — workload runtime will be unavailable"
    fi
done
rm -f "${ROOTFS_DIR}/usr/local/bin/cloud-hypervisor" \
    "${ROOTFS_DIR}/usr/local/bin/qemu-system-x86_64" \
    "${ROOTFS_DIR}/usr/local/bin/firecracker" \
    "${ROOTFS_DIR}/usr/local/bin/dragonball"

# Extract ctr from containerd tarball.
if [ -f "${BUILD_DIR}/external/containerd.tar.gz" ]; then
    tar -xzf "${BUILD_DIR}/external/containerd.tar.gz" -C "${ROOTFS_DIR}/usr/local/bin/" \
        --strip-components=1 bin/ctr 2>/dev/null && echo "  bundled: ctr" \
        || echo "  WARN: ctr not found in containerd.tar.gz"
fi

# Kata guest kernel + initrd.
if [ -f "${BUILD_DIR}/external/kata-vmlinux.bin" ]; then
    cp "${BUILD_DIR}/external/kata-vmlinux.bin" "${ROOTFS_DIR}/usr/lib/katana/kernel/vmlinux.bin"
    strip_kata_kernel_debug "${ROOTFS_DIR}/usr/lib/katana/kernel/vmlinux.bin"
    echo "  bundled: kata guest kernel ($(du -sh "${ROOTFS_DIR}/usr/lib/katana/kernel/vmlinux.bin" | awk '{print $1}'))"
fi
if [ -f "${BUILD_DIR}/external/kata-initrd.img" ]; then
    cp "${BUILD_DIR}/external/kata-initrd.img" "${ROOTFS_DIR}/usr/lib/katana/kernel/initrd.img"
    echo "  bundled: kata guest initrd ($(du -sh "${BUILD_DIR}/external/kata-initrd.img" | awk '{print $1}'))"
fi

# Kata runtime-rs configuration.
cat > "${ROOTFS_DIR}/etc/kata-containers/runtime-rs/configuration.toml" << KATAEOF
[hypervisor.dragonball]
path = ""
ctlpath = ""
kernel = "/usr/lib/katana/kernel/vmlinux.bin"
initrd = "/usr/lib/katana/kernel/initrd.img"
rootfs_type = "ext4"
vm_rootfs_driver = "virtio-blk-pci"
enable_annotations = ["enable_iommu", "virtio_fs_extra_args", "kernel_params", "kernel_verity_params", "default_vcpus", "default_memory"]
valid_hypervisor_paths = []
valid_ctlpaths = []
kernel_params = "console=ttyS1 agent.log_vport=1025"
firmware = ""
default_vcpus = 1
default_maxvcpus = 0
default_bridges = 0
default_memory = 512
default_maxmemory = 0
block_device_driver = "virtio-blk-pci"
enable_debug = ${KATA_ENABLE_DEBUG}
log_level = "${KATA_LOG_LEVEL}"
disable_nesting_checks = true
disable_nested_virtualization = true
enable_virtio_fs = true
enable_iommu = false
disable_vhost_net = false
guest_hook_path = ""
shared_fs = "inline-virtio-fs"
virtio_fs_cache_size = 0
virtio_fs_extra_args = ["--thread-pool-size=1", "-o", "announce_submounts"]
virtio_fs_cache = "auto"
block_device_cache_direct = false
queue_size = 128
num_queues = 1
network_queues = 1
enable_hugepages = false
disable_seccomp = false
enable_guest_swap = false
guest_swap_path = "/run/kata-containers/swap"

[agent.kata]
container_pipe_size = 1
enable_debug = ${KATA_ENABLE_DEBUG}
log_level = "${KATA_LOG_LEVEL}"
dial_timeout_ms = 1000
reconnect_timeout_ms = 1200000
create_container_timeout = 1800

[runtime]
enable_debug = ${KATA_ENABLE_DEBUG}
log_level = "${KATA_LOG_LEVEL}"
internetworking_model = "none"
name = "virt_container"
default_hypervisor = "dragonball"
hypervisor_name = "dragonball"
agent_name = "kata"
disable_guest_seccomp = true
sandbox_cgroup_only = true
use_passfd_io = true
init_timeout = 300
experimental = []
KATAEOF
awk '
    /^\[hypervisor\.(qemu|cloud-hypervisor|firecracker)\]/ { skip = 1; next }
    /^\[/ { skip = 0 }
    !skip { print }
' "${ROOTFS_DIR}/etc/kata-containers/runtime-rs/configuration.toml" > "${ROOTFS_DIR}/etc/kata-containers/runtime-rs/configuration.toml.tmp"
mv "${ROOTFS_DIR}/etc/kata-containers/runtime-rs/configuration.toml.tmp" "${ROOTFS_DIR}/etc/kata-containers/runtime-rs/configuration.toml"
ln -sf runtime-rs/configuration.toml "${ROOTFS_DIR}/etc/kata-containers/configuration.toml"
if grep -Eq '^\[hypervisor\.(qemu|cloud-hypervisor|firecracker)\]' "${ROOTFS_DIR}/etc/kata-containers/runtime-rs/configuration.toml"; then
    echo "ERROR: forbidden Kata hypervisor section in configuration.toml" >&2
    exit 1
fi
for required in \
    'disable_nested_virtualization = true' \
    'enable_virtio_fs = true' \
    'enable_iommu = false' \
    'init_timeout = 300'; do
    if ! grep -Fqx "${required}" "${ROOTFS_DIR}/etc/kata-containers/runtime-rs/configuration.toml"; then
        echo "ERROR: missing Kata runtime setting: ${required}" >&2
        exit 1
    fi
done

# containerd runtime configuration.
mkdir -p "${ROOTFS_DIR}/etc/containerd"
cat > "${ROOTFS_DIR}/etc/containerd/config.toml" << 'CTDEOF'
version = 2
disabled_plugins = [
  "io.containerd.grpc.v1.cri",
  "io.containerd.internal.v1.opt",
  "io.containerd.snapshotter.v1.aufs",
  "io.containerd.snapshotter.v1.blockfile",
  "io.containerd.snapshotter.v1.btrfs",
  "io.containerd.snapshotter.v1.devmapper",
  "io.containerd.snapshotter.v1.zfs",
]

[grpc]
  address = "/run/containerd/containerd.sock"

[plugins."io.containerd.grpc.v1.cri".containerd]
  snapshotter = "overlayfs"
  default_runtime_name = "kata"

[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.kata]
  runtime_type = "io.containerd.kata.v2"

[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.kata.options]
  ConfigPath = "/etc/kata-containers/runtime-rs/configuration.toml"
CTDEOF

# busybox (static).
BUSYBOX=""
for candidate in /usr/bin/busybox /bin/busybox; do
    if [ -f "${candidate}" ] && file "${candidate}" | grep -q "statically linked"; then
        BUSYBOX="${candidate}"
        break
    fi
done
if [ -z "${BUSYBOX}" ]; then
    echo "WARN: busybox-static not found — shell and network tools will be missing from rootfs" >&2
else
    cp "${BUSYBOX}" "${ROOTFS_DIR}/bin/busybox"
    for tool in sh ip insmod modprobe blkid switch_root mount umount udhcpc; do
        ln -sf busybox "${ROOTFS_DIR}/bin/${tool}"
    done
    # Time sync is handled by chronyd — no busybox ntpd symlink needed.
    echo "  bundled: busybox (static) with symlinks"
fi

# TLS CA certificates.
for ca_bundle in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt; do
    if [ -f "${ca_bundle}" ]; then
        cp "${ca_bundle}" "${ROOTFS_DIR}/etc/ssl/certs/ca-certificates.crt"
        echo "  bundled: CA certificates from ${ca_bundle}"
        break
    fi
done

# udhcpc default script — configures IP+route+DNS after DHCP lease.
mkdir -p "${ROOTFS_DIR}/etc/udhcpc"
cat > "${ROOTFS_DIR}/etc/udhcpc/default.script" << 'UDHCPCEOF'
#!/bin/sh
# Minimal udhcpc script for busybox udhcpc.
[ -z "$1" ] && echo "Error: should be called from udhcpc" && exit 1

case "$1" in
    bound|renew)
        /bin/ip addr flush dev "$interface" 2>/dev/null
        /bin/ip addr add "${ip}/${subnet:-255.255.255.0}" dev "$interface"
        [ -n "$router" ] && /bin/ip route add default via "$router" dev "$interface" 2>/dev/null || true
        if [ -n "$dns" ]; then
            printf '' > /etc/resolv.conf
            for d in $dns; do printf 'nameserver %s\n' "$d" >> /etc/resolv.conf; done
        fi
        ;;
    deconfig)
        # no-op: IP must persist after udhcpc -q exits so services can bind.
        ;;
esac
exit 0
UDHCPCEOF
chmod 0755 "${ROOTFS_DIR}/etc/udhcpc/default.script"

# /etc/resolv.conf is a symlink into tmpfs so DhcpController can write it
# from the read-only squashfs rootfs.  /run is a tmpfs mounted by katana-init
# during early boot; DhcpController writes /run/resolv.conf on lease acquisition.
ln -sf /run/resolv.conf "${ROOTFS_DIR}/etc/resolv.conf"
# /etc/machine-id likewise lives on tmpfs; katana-init generates it from the
# DMI hardware UUID (or a random UUID) on first boot.
ln -sf /run/katana/machine-id "${ROOTFS_DIR}/etc/machine-id"

cat > "${ROOTFS_DIR}/etc/hosts" << 'HOSTSEOF'
127.0.0.1 localhost
::1       localhost
HOSTSEOF

# /etc/os-release — standard OS identification (read by containerd, systemd, etc.)
cat > "${ROOTFS_DIR}/etc/os-release" << OSEOF
NAME="Katana OS"
VERSION="${VERSION}"
ID=katana
VERSION_ID="${VERSION}"
PRETTY_NAME="Katana OS ${VERSION} (${GIT_SHA})"
BUILD_ID="${GIT_SHA}"
VARIANT_ID=production
HOME_URL="https://github.com/katana/katana"
OSEOF
echo "  /etc/os-release: Katana OS ${VERSION} (${GIT_SHA})"

# /etc/passwd and /etc/group — required by containerd and glibc name resolution.
cat > "${ROOTFS_DIR}/etc/passwd" << 'PWEOF'
root:x:0:0:root:/root:/bin/sh
nobody:x:65534:65534:nobody:/:/sbin/nologin
PWEOF

cat > "${ROOTFS_DIR}/etc/group" << 'GRPEOF'
root:x:0:root
nobody:x:65534:
GRPEOF

cat > "${ROOTFS_DIR}/etc/nsswitch.conf" << 'NSSEOF'
passwd:   files
group:    files
shadow:   files
hosts:    files dns
networks: files
NSSEOF
echo "  /etc/passwd, /etc/group, /etc/nsswitch.conf: ok"

# Timezone — UTC for all production nodes.
echo "UTC" > "${ROOTFS_DIR}/etc/timezone"
if [ -f "/usr/share/zoneinfo/UTC" ]; then
    mkdir -p "${ROOTFS_DIR}/usr/share/zoneinfo"
    cp "/usr/share/zoneinfo/UTC" "${ROOTFS_DIR}/usr/share/zoneinfo/UTC"
    ln -sf "/usr/share/zoneinfo/UTC" "${ROOTFS_DIR}/etc/localtime"
fi

# Default API config.
cat > "${ROOTFS_DIR}/etc/katana/api.yaml" << 'APIEOF'
bind_addr: "[::]:50051"
tls_cert_path: /var/lib/katana/pki/server.crt
tls_key_path: /var/lib/katana/pki/server.key
ca_cert_path: /var/lib/katana/pki/ca.crt
allowed_client_cns: []
max_concurrent_streams: 256
APIEOF

# Default gateway config.
cat > "${ROOTFS_DIR}/etc/katana/gateway.yaml" << 'GWEOF'
uplink_interface: eth0
proxy_listen_addr: "[::]:443"
tls_cert_path: /var/lib/katana/pki/gateway.crt
tls_key_path: /var/lib/katana/pki/gateway.key
ca_cert_path: /var/lib/katana/pki/ca.crt
bpf_map_dir: /sys/fs/bpf/katana
xdp_mode: SkbMode
default_rate_limit_pps: 10000
conn_track_timeout_secs: 300
max_concurrent_connections: 1000
proxy_timeout_secs: 30
GWEOF

# Katana runtime config.
cat > "${ROOTFS_DIR}/etc/katana/runtime.yaml" << 'RTEOF'
kernel_path: /usr/lib/katana/kernel/vmlinux.bin
initrd_path: /usr/lib/katana/kernel/initrd.img
virtiofsd_path: /usr/local/bin/virtiofsd
shim_path: /usr/local/bin/containerd-shim-kata-v2
default_vcpus: 1
default_memory_mb: 512
vsock_cid_base: 100
boot_timeout_ms: 600000
agent_sock_timeout_ms: 60000
RTEOF

# Base nftables firewall rules — loaded by katana-gateway/firewall controller.
mkdir -p "${ROOTFS_DIR}/etc/nftables"
cat > "${ROOTFS_DIR}/etc/nftables/base.nft" << 'NFTEOF'
#!/usr/sbin/nft -f
# Katana base firewall ruleset
table inet katana {
    chain input {
        type filter hook input priority 0; policy accept;
        ct state { established, related } accept
        iifname "lo" accept
    }
    chain forward {
        type filter hook forward priority 0; policy drop;
    }
    chain output {
        type filter hook output priority 0; policy accept;
    }
}
NFTEOF
echo "  /etc/nftables/base.nft: default ruleset"

# Default MachineConfig — production defaults shipped with the ISO.
if [ "${IK_DEV_ISO}" = "1" ]; then
    _IK_DEV_MODE="true"
    _IK_FIREWALL="false"
else
    _IK_DEV_MODE="false"
    _IK_FIREWALL="true"
fi
cat > "${ROOTFS_DIR}/etc/katana/config.yaml" << MACHCFGEOF
apiVersion: katana.io/v1alpha1
kind: MachineConfig
machine:
  network:
    nameservers: []
    search_domains: []
  time:
    servers:
      - 0.pool.ntp.org
      - 1.pool.ntp.org
      - 2.pool.ntp.org
      - 3.pool.ntp.org
    disabled: false
  firewall:
    enabled: ${_IK_FIREWALL}
    allowed_management_cidrs: []
  security:
    tpm_enabled: false
  logging:
    level: info
    format: text
  features:
    dev_mode: ${_IK_DEV_MODE}
    disable_tui: false
MACHCFGEOF
echo "  /etc/katana/config.yaml: default MachineConfig (firewall=${_IK_FIREWALL}, dev=${_IK_DEV_MODE})"

# glibc dynamic linker + libc (for dynamically-linked external binaries like containerd).
GLIBC_INTERP="/lib64/ld-linux-x86-64.so.2"
GLIBC_LIBC="/lib/x86_64-linux-gnu/libc.so.6"
if [ -f "${GLIBC_INTERP}" ] && [ -f "${GLIBC_LIBC}" ]; then
    cp "${GLIBC_INTERP}" "${ROOTFS_DIR}/lib64/"
    cp "${GLIBC_LIBC}"   "${ROOTFS_DIR}/lib/x86_64-linux-gnu/"
    echo "  bundled: glibc dynamic linker + libc"
else
    echo "  WARN: glibc not found — containerd/shim may fail to exec" >&2
fi

# ── NIC firmware (rootfs) ─────────────────────────────────────────────────────
#
# Drivers that probe after pivot_root find firmware in /lib/firmware/ of the
# squashfs rootfs.  Entries are listed in build/firmware.list — add a line
# there to bundle firmware for additional hardware without editing this script.
echo "==> Installing NIC firmware into rootfs..."
install_firmware_to "${ROOTFS_DIR}/lib/firmware"
verify_realtek_firmware "${ROOTFS_DIR}/lib/firmware"

# ── Step C2: Production system tools ─────────────────────────────────────────
#
# Bundles binaries required for storage operations (dm-crypt, snapshots, NAS)
# plus all shared libraries they depend on.  Skips gracefully if not found.

# Helper: copy ELF binary to /usr/sbin + all shared libraries.
copy_elf() {
    local src="$1" dst_sbin="${ROOTFS_DIR}/usr/sbin"
    local lib_dir="${ROOTFS_DIR}/lib/x86_64-linux-gnu"
    [ -f "${src}" ] || { echo "  WARN: ${src} not found — skipping" >&2; return 0; }
    cp "${src}" "${dst_sbin}/"
    ldd "${src}" 2>/dev/null | grep -oE '/[^ ]+\.so[^ ]*' | while read -r lib; do
        [ -f "${lib}" ] || continue
        local dest="${lib_dir}/$(basename "${lib}")"
        [ -f "${dest}" ] || cp "${lib}" "${dest}"
    done
    echo "  bundled: $(basename "${src}")"
}

mkdir -p "${ROOTFS_DIR}/usr/sbin" "${ROOTFS_DIR}/usr/bin"

# cryptsetup — LUKS2 encrypted volume management.
# Prefer pre-extracted binary from build cache; fall back to apt-get download.
CRYPTSETUP_BIN=""
for candidate in \
    "${BUILD_DIR}/external/cryptsetup" \
    /usr/sbin/cryptsetup \
    /usr/bin/cryptsetup; do
    if [ -f "${candidate}" ]; then
        CRYPTSETUP_BIN="${candidate}"; break
    fi
done
if [ -z "${CRYPTSETUP_BIN}" ]; then
    # Download and extract cryptsetup-bin .deb on demand.
    CRYPT_DEB="${BUILD_DIR}/cryptsetup-bin.deb"
    if [ ! -f "${CRYPT_DEB}" ]; then
        echo "  downloading cryptsetup-bin..."
        apt-get download cryptsetup-bin -o Dir::Cache::Archives="${BUILD_DIR}" 2>/dev/null \
            && mv "${BUILD_DIR}"/cryptsetup-bin*.deb "${CRYPT_DEB}" 2>/dev/null \
            || true
    fi
    if [ -f "${CRYPT_DEB}" ]; then
        CRYPT_EXTRACT="${BUILD_DIR}/cryptsetup-extract"
        rm -rf "${CRYPT_EXTRACT}"
        mkdir -p "${CRYPT_EXTRACT}"
        dpkg-deb -x "${CRYPT_DEB}" "${CRYPT_EXTRACT}" 2>/dev/null || true
        for candidate in "${CRYPT_EXTRACT}"/usr/sbin/cryptsetup; do
            [ -f "${candidate}" ] && CRYPTSETUP_BIN="${candidate}" && break
        done
        # Cache for future builds.
        [ -n "${CRYPTSETUP_BIN}" ] && cp "${CRYPTSETUP_BIN}" "${BUILD_DIR}/external/cryptsetup" 2>/dev/null || true
        for bin in veritysetup cryptsetup-reencrypt; do
            [ -f "${CRYPT_EXTRACT}/usr/sbin/${bin}" ] && \
                cp "${CRYPT_EXTRACT}/usr/sbin/${bin}" "${BUILD_DIR}/external/${bin}" 2>/dev/null || true
        done
    fi
fi
if [ -n "${CRYPTSETUP_BIN}" ]; then
    copy_elf "${CRYPTSETUP_BIN}"
    # veritysetup: dm-verity hash verification (same package).
    for veritybin in \
        "${BUILD_DIR}/external/veritysetup" \
        "$(dirname "${CRYPTSETUP_BIN}")/veritysetup" \
        /usr/sbin/veritysetup; do
        if [ -f "${veritybin}" ]; then
            copy_elf "${veritybin}"; break
        fi
    done
else
    echo "  WARN: cryptsetup not found — encrypted volumes unavailable" >&2
fi

# dmsetup — device-mapper control (dm-crypt, dm-snapshot).
copy_elf /usr/sbin/dmsetup

# e2fsprogs — filesystem creation for encrypted volumes.
for e2bin in mkfs.ext4 mke2fs e2fsck tune2fs; do
    copy_elf "/usr/sbin/${e2bin}" 2>/dev/null \
        || copy_elf "/sbin/${e2bin}" 2>/dev/null \
        || true
done

# util-linux tools — loop devices (losetup), block device ioctl (blockdev).
for ubin in losetup blockdev; do
    copy_elf "/usr/sbin/${ubin}" 2>/dev/null \
        || copy_elf "/sbin/${ubin}" 2>/dev/null \
        || true
done

# nftables — kernel firewall management for production deployments.
for nft_candidate in /usr/sbin/nft /sbin/nft /usr/bin/nft; do
    if [ -f "${nft_candidate}" ]; then
        copy_elf "${nft_candidate}"
        break
    fi
done

# grub-editenv — needed by katana-bootloader for A/B slot management at runtime.
# Without this binary in the rootfs, set_next_slot() and commit_slot() silently fail.
GRUB_EDITENV_BIN=""
for candidate in \
    "${BUILD_DIR}/external/grub-editenv" \
    "$(command -v grub-editenv 2>/dev/null || true)"; do
    [ -n "${candidate}" ] && [ -x "${candidate}" ] && GRUB_EDITENV_BIN="${candidate}" && break
done
if [ -z "${GRUB_EDITENV_BIN}" ]; then
    GRUB_COMMON_DEB="$(ls "${BUILD_DIR}"/grub-common_*.deb 2>/dev/null | head -1 || true)"
    if [ -z "${GRUB_COMMON_DEB}" ]; then
        echo "  Downloading grub-common for grub-editenv..."
        ( cd "${BUILD_DIR}" && apt-get download grub-common 2>/dev/null ) || true
        GRUB_COMMON_DEB="$(ls "${BUILD_DIR}"/grub-common_*.deb 2>/dev/null | head -1 || true)"
    fi
    if [ -n "${GRUB_COMMON_DEB}" ]; then
        GRUB_COMMON_EXTRACT="${BUILD_DIR}/grub-common-extract"
        rm -rf "${GRUB_COMMON_EXTRACT}"
        mkdir -p "${GRUB_COMMON_EXTRACT}"
        dpkg-deb -x "${GRUB_COMMON_DEB}" "${GRUB_COMMON_EXTRACT}" 2>/dev/null || true
        GRUB_EDITENV_BIN="${GRUB_COMMON_EXTRACT}/usr/bin/grub-editenv"
        [ -f "${GRUB_EDITENV_BIN}" ] && cp "${GRUB_EDITENV_BIN}" "${BUILD_DIR}/external/grub-editenv" 2>/dev/null || true
    fi
fi
if [ -n "${GRUB_EDITENV_BIN}" ] && [ -f "${GRUB_EDITENV_BIN}" ]; then
    cp "${GRUB_EDITENV_BIN}" "${ROOTFS_DIR}/usr/bin/grub-editenv"
    chmod 0755 "${ROOTFS_DIR}/usr/bin/grub-editenv"
    ldd "${GRUB_EDITENV_BIN}" 2>/dev/null | grep -oE '/[^ ]+\.so[^ ]*' | while read -r lib; do
        [ -f "${lib}" ] || continue
        dest="${ROOTFS_DIR}/lib/x86_64-linux-gnu/$(basename "${lib}")"
        [ -f "${dest}" ] || cp "${lib}" "${dest}"
    done
    echo "  bundled: grub-editenv (A/B slot management)"
else
    echo "  WARN: grub-editenv not found — A/B slot management will fail at runtime" >&2
    echo "        (install: apt install grub-common)" >&2
fi

# Copy shared-library dependencies of containerd into the rootfs (glibc builds only).
if [ -f "${ROOTFS_DIR}/usr/local/bin/containerd" ]; then
    if file "${ROOTFS_DIR}/usr/local/bin/containerd" | grep -q "statically linked"; then
        echo "  containerd is statically linked — no shared lib deps needed"
    else
        echo "  Resolving containerd shared library dependencies..."
        ldd "${ROOTFS_DIR}/usr/local/bin/containerd" 2>/dev/null \
            | (grep -oE '/[^ ]+\.so[^ ]*' || true) \
            | while read -r lib; do
            [ -f "${lib}" ] || continue
            libname="$(basename "${lib}")"
            dest="${ROOTFS_DIR}/lib/x86_64-linux-gnu/${libname}"
            [ -f "${dest}" ] || { cp "${lib}" "${dest}"; echo "    dep: ${libname}"; }
        done
    fi
fi

# Strip ELF binaries in rootfs (service binaries + production tools).
echo "==> Stripping rootfs binaries..."
for f in "${ROOTFS_DIR}/usr/local/bin"/* "${ROOTFS_DIR}/usr/sbin"/* "${ROOTFS_DIR}/usr/bin"/*; do
    if [ -s "${f}" ] && file "${f}" 2>/dev/null | grep -q "ELF"; then
        llvm-strip --strip-all "${f}" 2>/dev/null \
            || strip "${f}" 2>/dev/null \
            || true
    fi
done

# ── SBOM generation (SPDX 2.3 JSON) ──────────────────────────────────────────

# External component versions (match Makefile pins).
CONTAINERD_VERSION="${CONTAINERD_VERSION:-1.7.22}"
VIRTIOFSD_VERSION="${VIRTIOFSD_VERSION:-v1.13.3}"
KATA_VERSION="${KATA_VERSION:-3.30.0}"

echo "==> Generating SBOM..."
SBOM_DIR="${ROOTFS_DIR}/usr/lib/katana/sbom"
mkdir -p "${SBOM_DIR}"

# Helper: emit one SPDX package JSON object.
#   spdx_pkg <name> <version> <license> <binary_path>
spdx_pkg() {
    _spkg_name="$1"; _spkg_ver="$2"; _spkg_lic="$3"; _spkg_bin="$4"
    _spkg_sha=""
    if [ -f "${_spkg_bin}" ]; then
        _spkg_sha="$(sha256sum "${_spkg_bin}" | awk '{print $1}')"
    fi
    cat <<SPKG
    {
      "name": "${_spkg_name}",
      "SPDXID": "SPDXRef-${_spkg_name}",
      "versionInfo": "${_spkg_ver}",
      "licenseConcluded": "${_spkg_lic}",
      "supplier": "Organization: Katana",
      "downloadLocation": "NOASSERTION",
      "checksums": [{"algorithm": "SHA256", "checksumValue": "${_spkg_sha}"}]
    }
SPKG
}

# Detect busybox version from binary.
_BB_VER="unknown"
if [ -f "${ROOTFS_DIR}/bin/busybox" ]; then
    _BB_VER="$("${ROOTFS_DIR}/bin/busybox" --help 2>&1 | head -1 | grep -oP 'v[\d.]+' || echo 'unknown')"
fi

# Collect all package entries (comma-separated).
_SBOM_PKGS=""
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katana-init "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katana-init"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katana-pki "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katana-pki"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katana-network "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katana-network"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katana-api "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katana-api"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katana-gateway "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katana-gateway"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katana-trustd "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katana-trustd"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katana-dashboard "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katana-dashboard"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katanactl "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katanactl"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg containerd "${CONTAINERD_VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/containerd"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg virtiofsd "${VIRTIOFSD_VERSION}" "Apache-2.0 OR BSD-3-Clause" "${ROOTFS_DIR}/usr/local/bin/virtiofsd"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg kata-runtime-rs "${KATA_VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/containerd-shim-kata-v2"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg busybox "${_BB_VER}" GPL-2.0-only "${ROOTFS_DIR}/bin/busybox"),"
_KVER_STR="$(file "${KERNEL}" 2>/dev/null | sed -n 's/.*version \([^ ,]*\).*/\1/p' | head -1 || true)"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg linux-kernel "${_KVER_STR:-custom}" GPL-2.0-only "${KERNEL}")"

cat > "${SBOM_DIR}/katana-os.spdx.json" <<SPDXEOF
{
  "spdxVersion": "SPDX-2.3",
  "dataLicense": "CC0-1.0",
  "SPDXID": "SPDXRef-DOCUMENT",
  "name": "katana-os",
  "documentNamespace": "https://katana.io/spdx/katana-os-${VERSION}-${GIT_SHA}",
  "creationInfo": {
    "created": "$(date -u +%Y-%m-%dT%H:%M:%SZ)",
    "creators": ["Tool: katana-iso-builder"]
  },
  "packages": [
${_SBOM_PKGS}
  ]
}
SPDXEOF
echo "  SBOM: ${SBOM_DIR}/katana-os.spdx.json ($(grep -c '"SPDXID"' "${SBOM_DIR}/katana-os.spdx.json" || echo 0) packages)"

# ── Installer artifacts: embed kernel + systemd-boot EFI in squashfs ─────────
#
# katana-init's disk installer reads these from the running squashfs so it
# can copy them to the target ESP without needing to access the ISO device
# (which is no longer accessible after switch_root).
echo "==> Embedding installer artifacts in rootfs..."
mkdir -p "${ROOTFS_DIR}/usr/lib/katana/kernel"
cp "${KERNEL}" "${ROOTFS_DIR}/usr/lib/katana/kernel/vmlinuz"
echo "  embedded: vmlinuz ($(du -sh "${KERNEL}" | awk '{print $1}'))"

# systemd-boot EFI binary (for disk installer to populate ESP).
# We look for it in the same candidates as Step F.
_SDBOOT_SRC=""
for _sb_candidate in \
    /usr/lib/systemd/boot/efi/systemd-bootx64.efi \
    /usr/lib/sd-boot/systemd-bootx64.efi \
    /usr/share/systemd/systemd-bootx64.efi; do
    if [ -f "${_sb_candidate}" ]; then
        _SDBOOT_SRC="${_sb_candidate}"
        break
    fi
done
if [ -n "${_SDBOOT_SRC}" ]; then
    mkdir -p "${ROOTFS_DIR}/usr/lib/katana/efi"
    cp "${_SDBOOT_SRC}" "${ROOTFS_DIR}/usr/lib/katana/efi/systemd-bootx64.efi"
    echo "  embedded: systemd-bootx64.efi"
else
    echo "  WARN: systemd-bootx64.efi not found — disk installer EFI boot unavailable" >&2
fi

# Target disk device paths are determined at install time; embed the UKI
# assembly inputs so the installer emits a target-specific UKI.
_EFISTUB_SRC=""
for _stub_candidate in \
    /usr/lib/systemd/boot/efi/linuxx64.efi.stub \
    /usr/lib/gummiboot/linuxx64.efi.stub \
    /usr/lib/efi/linuxx64.efi.stub; do
    if [ -f "${_stub_candidate}" ]; then
        _EFISTUB_SRC="${_stub_candidate}"
        break
    fi
done
if [ -n "${_EFISTUB_SRC}" ] && command -v objcopy >/dev/null 2>&1; then
    mkdir -p "${ROOTFS_DIR}/usr/lib/katana/efi" "${ROOTFS_DIR}/usr/local/bin"
    cp "${_EFISTUB_SRC}" "${ROOTFS_DIR}/usr/lib/katana/efi/linuxx64.efi.stub"
    cp "$(command -v objcopy)" "${ROOTFS_DIR}/usr/local/bin/objcopy"
    copy_shared_lib_deps "${ROOTFS_DIR}/usr/local/bin/objcopy"
    echo "  embedded: UKI stub + objcopy for installed-disk UKI assembly"
else
    echo "  WARN: UKI stub/objcopy unavailable — full disk UEFI install unavailable" >&2
fi

# Installer tools: mkfs.fat (ESP formatting). GPT partitioning is native Rust.
for mkfat_candidate in /usr/sbin/mkfs.fat /sbin/mkfs.fat /usr/bin/mkfs.fat \
                       /usr/sbin/mkdosfs /sbin/mkdosfs; do
    if [ -x "${mkfat_candidate}" ]; then
        copy_elf "${mkfat_candidate}" 2>/dev/null && echo "  bundled: mkfs.fat / mkdosfs" || true
        # Create mkfs.fat symlink if only mkdosfs was found.
        [ -f "${ROOTFS_DIR}/usr/sbin/mkdosfs" ] && \
            ln -sf mkdosfs "${ROOTFS_DIR}/usr/sbin/mkfs.fat" 2>/dev/null || true
        break
    fi
done

# ── katana-loader static binary (shared by both initrds) ─────────────────────
#
# MUST use the static musl binary — the GRUB path execs this binary before
# glibc exists.  A dynamically linked build gives error -8 (ENOEXEC).
# Hardcode the musl target path regardless of RUST_TARGET so we never
# accidentally embed a glibc debug binary.
_MUSL_BIN="${WORKSPACE_ROOT}/target/x86_64-unknown-linux-musl/release/katana-loader"
if [ ! -f "${_MUSL_BIN}" ]; then
    echo "FATAL: static musl binary not found: ${_MUSL_BIN}" >&2
    echo "       Run: cargo build --release --target x86_64-unknown-linux-musl -p katana-loader" >&2
    exit 1
fi
if command -v file >/dev/null 2>&1; then
    _FILE_OUT="$(file "${_MUSL_BIN}")"
    if echo "${_FILE_OUT}" | grep -q "dynamically linked"; then
        echo "FATAL: ${_MUSL_BIN} is dynamically linked — initramfs would get ENOEXEC" >&2
        echo "       ${_FILE_OUT}" >&2
        exit 1
    fi
    echo "  binary: ${_FILE_OUT##*: }"
fi

# ── Disk-boot initrd ──────────────────────────────────────────────────────────
#
# A lightweight cpio.gz that contains only the katana-loader binary and the
# minimum kernel modules (loop, squashfs) needed to mount a raw squashfs
# block partition.  No squashfs image is embedded — the disk-boot loader reads
# `katana.squashfs=/dev/sdaX` from the kernel cmdline and mounts ROOT-A
# directly.  This initrd is embedded in the squashfs rootfs at
# /usr/lib/katana/kernel/initrd so the installer can copy it to the ESP.
echo "==> Building disk-boot initrd (no squashfs embedded)..."
DISK_INITRD_DIR="${BUILD_DIR}/disk-initrd"
DISK_INITRD="${BUILD_DIR}/katana-disk.initrd"
if [ -e "${DISK_INITRD_DIR}" ]; then
    chmod -R u+w "${DISK_INITRD_DIR}" 2>/dev/null || true
    if ! rm -rf "${DISK_INITRD_DIR}" 2>/dev/null; then
        sudo rm -rf "${DISK_INITRD_DIR}" 2>/dev/null ||
            mv "${DISK_INITRD_DIR}" "${DISK_INITRD_DIR}.stale.$$"
    fi
fi
mkdir -p \
    "${DISK_INITRD_DIR}/mnt/root" \
    "${DISK_INITRD_DIR}/proc" \
    "${DISK_INITRD_DIR}/sys" \
    "${DISK_INITRD_DIR}/dev" \
    "${DISK_INITRD_DIR}/usr/local/bin"

cp "${_MUSL_BIN}" "${DISK_INITRD_DIR}/usr/local/bin/katana-loader"
chmod +x "${DISK_INITRD_DIR}/usr/local/bin/katana-loader"
( cd "${DISK_INITRD_DIR}" && ln -sf usr/local/bin/katana-loader init )

# Monolithic kernel: loop and squashfs are built-in (=y) — no .ko bundling needed.

( cd "${DISK_INITRD_DIR}" && find . -mindepth 1 | LC_ALL=C sort | \
    cpio -H newc -o 2>/dev/null | gzip -9 > "${DISK_INITRD}" )
echo "  disk-initrd size: $(du -sh "${DISK_INITRD}" | awk '{print $1}')"

# Embed disk initrd in the squashfs rootfs so the installer can copy it to ESP.
mkdir -p "${ROOTFS_DIR}/usr/lib/katana/kernel"
cp "${DISK_INITRD}" "${ROOTFS_DIR}/usr/lib/katana/kernel/initrd"
echo "  embedded: disk initrd → rootfs/usr/lib/katana/kernel/initrd"

# Placeholder bind target. During ISO boot, katana-loader bind-mounts the
# initrd's embedded /rootfs.squashfs here before switch_root so the installer
# can copy the authoritative payload into ROOT-A.
: > "${ROOTFS_DIR}/usr/lib/katana/kernel/rootfs.squashfs"
echo "  embedded: rootfs squashfs payload bind target placeholder"

# Pack rootfs as squashfs.
echo "==> Packing squashfs rootfs..."
rm -f "${SQUASHFS}"
mksquashfs "${ROOTFS_DIR}" "${SQUASHFS}" \
    -comp zstd -Xcompression-level 3 \
    -noappend -quiet \
    -no-progress \
    2>/dev/null || \
mksquashfs "${ROOTFS_DIR}" "${SQUASHFS}" \
    -comp xz -noappend -quiet -no-progress
echo "==> Squashfs size: $(du -sh "${SQUASHFS}" | awk '{print $1}')"

# ── Step C3: SecureBoot SHIM preparation (optional) ──────────────────────────
#
# If shim-signed and sbsigntool are available, set up SecureBoot infrastructure:
#   - Copy shimx64.efi + mmx64.efi to a staging directory
#   - Generate a Machine Owner Key (MOK) if one doesn't exist
#   - Sign the GRUB EFI binary with the MOK
#   - Place the MOK public cert in /etc/secureboot/ for out-of-band enrollment
#
# This section is fully optional — missing tools → warning + skip.

SECUREBOOT_DIR="${ROOTFS_DIR}/etc/secureboot"
SECUREBOOT_MOK_DIR="${BUILD_DIR}/secureboot"
mkdir -p "${SECUREBOOT_MOK_DIR}"

echo "==> Checking SecureBoot tooling..."

SHIM_EFI=""
for candidate in \
    /usr/lib/shim/shimx64.efi \
    /usr/lib/shim/shimx64.efi.signed \
    /boot/efi/EFI/ubuntu/shimx64.efi; do
    [ -f "${candidate}" ] && SHIM_EFI="${candidate}" && break
done

SBSIGN_BIN="$(command -v sbsign 2>/dev/null || true)"
OPENSSL_BIN="$(command -v openssl 2>/dev/null || true)"

if [ -n "${SHIM_EFI}" ] && [ -n "${SBSIGN_BIN}" ] && [ -n "${OPENSSL_BIN}" ]; then
    echo "  SecureBoot: shim + sbsigntool found — generating MOK and signing GRUB"

    MOK_KEY="${SECUREBOOT_MOK_DIR}/mok.key"
    MOK_CRT="${SECUREBOOT_MOK_DIR}/mok.crt"
    MOK_DER="${SECUREBOOT_MOK_DIR}/mok.der"

    # Generate MOK if not already present (allows incremental rebuilds).
    if [ ! -f "${MOK_KEY}" ] || [ ! -f "${MOK_CRT}" ]; then
        echo "  SecureBoot: generating Machine Owner Key (RSA-2048, 10-year validity)..."
        "${OPENSSL_BIN}" req -new -x509 \
            -newkey rsa:2048 \
            -keyout "${MOK_KEY}" \
            -out "${MOK_CRT}" \
            -days 3650 \
            -nodes \
            -subj "/CN=Katana Machine Owner Key/O=Katana/OU=SecureBoot" \
            2>/dev/null && echo "  MOK generated: ${MOK_CRT}" \
            || { echo "  WARN: MOK key generation failed — SecureBoot signing skipped" >&2; SBSIGN_BIN=""; }
        # Convert to DER for MOK enrollment.
        if [ -n "${SBSIGN_BIN}" ] && [ -f "${MOK_CRT}" ]; then
            "${OPENSSL_BIN}" x509 -outform DER -in "${MOK_CRT}" -out "${MOK_DER}" 2>/dev/null \
                && echo "  MOK DER: ${MOK_DER}" || true
        fi
    else
        echo "  SecureBoot: using existing MOK from ${MOK_KEY}"
    fi

    if [ -n "${SBSIGN_BIN}" ] && [ -f "${MOK_KEY}" ] && [ -f "${MOK_CRT}" ]; then
        # Copy shim + MOK manager to ESP staging.
        SHIM_STAGE="${BUILD_DIR}/secureboot/efi"
        mkdir -p "${SHIM_STAGE}/EFI/BOOT"
        cp "${SHIM_EFI}" "${SHIM_STAGE}/EFI/BOOT/shimx64.efi" 2>/dev/null || true
        # mmx64.efi (MOK manager) — locate alongside shim.
        MMX_EFI="$(dirname "${SHIM_EFI}")/mmx64.efi"
        [ -f "${MMX_EFI}" ] && cp "${MMX_EFI}" "${SHIM_STAGE}/EFI/BOOT/mmx64.efi" 2>/dev/null || true

        # Sign the systemd-boot EFI binary with the MOK if available.
        if [ -n "${SDBOOT_EFI:-}" ] && [ -f "${SDBOOT_EFI}" ]; then
            SIGNED_SDBOOT="${BUILD_DIR}/secureboot/systemd-bootx64-signed.efi"
            "${SBSIGN_BIN}" \
                --key "${MOK_KEY}" \
                --cert "${MOK_CRT}" \
                --output "${SIGNED_SDBOOT}" \
                "${SDBOOT_EFI}" 2>/dev/null \
                && echo "  signed: systemd-bootx64.efi with MOK" \
                || echo "  WARN: sbsign failed for systemd-bootx64.efi" >&2
        fi

        # Install MOK public key into rootfs for operator enrollment.
        mkdir -p "${SECUREBOOT_DIR}"
        cp "${MOK_CRT}" "${SECUREBOOT_DIR}/mok.crt" 2>/dev/null || true
        [ -f "${MOK_DER}" ] && cp "${MOK_DER}" "${SECUREBOOT_DIR}/mok.der" 2>/dev/null || true
        cat > "${SECUREBOOT_DIR}/README" << 'MOKEOF'
Katana Machine Owner Key (MOK)
---------------------------------
Enroll mok.der in UEFI MOK Manager (run 'mokutil --import mok.der') to allow
SecureBoot-signed Katana binaries to run without disabling SecureBoot.

  mokutil --import /etc/secureboot/mok.der
  reboot   # MokManager will prompt for enrollment at next boot

After enrollment all Katana EFI binaries signed with this key will boot
under SecureBoot without any warnings.
MOKEOF
        echo "  SecureBoot: MOK public key in ${SECUREBOOT_DIR}"
    fi
else
    if [ -z "${SHIM_EFI}" ]; then
        echo "  INFO: shim-signed not found — SecureBoot shimx64.efi not included" >&2
        echo "        (install: apt install shim-signed)" >&2
    fi
    if [ -z "${SBSIGN_BIN}" ]; then
        echo "  INFO: sbsigntool not found — SecureBoot signing skipped" >&2
        echo "        (install: apt install sbsigntool)" >&2
    fi
    echo "  SecureBoot: optional tools missing — production ISOs will work with SecureBoot disabled"
fi

# ── Step D: Generate dm-verity hash (mandatory) ───────────────────────────────
#
# Talos-style: dm-verity is always on. The hash tree + params are embedded in
# the initrd alongside rootfs.squashfs so katana-loader can set up the
# dm-verity device before mounting. Root hash is also baked into the kernel
# cmdline and UKI cmdline as katana.verity_root=<hash> for verification.
#
# Requires: veritysetup (apt install cryptsetup-bin)

VERITY_ROOT_HASH=""
VERITY_DATA_BLOCKS=""
VERITY_HASH_START=""
VERITY_SALT=""

VERITY_CMD=""
for vcand in "${BUILD_DIR}/external/veritysetup" "$(command -v veritysetup 2>/dev/null)"; do
    [ -n "${vcand}" ] && [ -x "${vcand}" ] && VERITY_CMD="${vcand}" && break
done
if [ -z "${VERITY_CMD}" ]; then
    echo "ERROR: veritysetup not found — dm-verity is mandatory." >&2
    echo "       Install: sudo apt install cryptsetup-bin" >&2
    exit 1
fi

echo "==> Generating dm-verity hash tree (mandatory)..."
VERITY_IMG="${SQUASHFS}.verity"
VERITY_INFO="${SQUASHFS}.verity.info"
rm -f "${VERITY_IMG}" "${VERITY_INFO}"
"${VERITY_CMD}" format "${SQUASHFS}" "${VERITY_IMG}" > "${VERITY_INFO}" 2>&1
if [ ! -f "${VERITY_INFO}" ]; then
    echo "ERROR: veritysetup format failed" >&2; exit 1
fi
VERITY_ROOT_HASH="$(grep "Root hash:"    "${VERITY_INFO}" | awk '{print $NF}')"
VERITY_DATA_BLOCKS="$(grep "Data blocks:" "${VERITY_INFO}" | awk '{print $NF}')"
VERITY_SALT="$(grep "Salt:"          "${VERITY_INFO}" | awk '{print $NF}')"
# Hash start block: veritysetup always places the superblock at block 0,
# actual hash tree at block 1. Encode as "1" (standard for v1 format).
VERITY_HASH_START="1"

if [ -z "${VERITY_ROOT_HASH}" ] || [ -z "${VERITY_DATA_BLOCKS}" ]; then
    echo "ERROR: could not parse veritysetup output" >&2; exit 1
fi
echo "  dm-verity root hash:  ${VERITY_ROOT_HASH}"
echo "  dm-verity data blocks: ${VERITY_DATA_BLOCKS}"
echo "  dm-verity hash image:  $(du -sh "${VERITY_IMG}" | awk '{print $1}')"

# ── Step E: Build mini-initrd ─────────────────────────────────────────────────
#
# Talos-style: rootfs.squashfs is embedded directly in this initrd (cpio.gz).
# The /init script mounts it via losetup — no device scanning, no Phase 1/2.
# Boot works identically on USB, optical, QEMU virtio, or any other medium.
#
#   1. Mounts proc/sys/dev
#   2. Loads loop + squashfs kernel modules
#   3. losetup -r /rootfs.squashfs → mount squashfs → switch_root

echo "==> Building mini-initrd..."

if [ -e "${MINI_INITRD_DIR}" ]; then
    chmod -R u+w "${MINI_INITRD_DIR}" 2>/dev/null || true
    if ! rm -rf "${MINI_INITRD_DIR}" 2>/dev/null; then
        sudo rm -rf "${MINI_INITRD_DIR}" 2>/dev/null || \
            mv "${MINI_INITRD_DIR}" "${MINI_INITRD_DIR}.stale.$$"
    fi
fi
# Talos-style initrd: just mount points + embedded squashfs + one Rust binary as /init.
# No busybox, no shell, no kernel modules — the Rust binary handles everything.
mkdir -p \
    "${MINI_INITRD_DIR}/mnt/root" \
    "${MINI_INITRD_DIR}/proc" \
    "${MINI_INITRD_DIR}/sys" \
    "${MINI_INITRD_DIR}/dev"

# /init → usr/local/bin/katana-loader
mkdir -p "${MINI_INITRD_DIR}/usr/local/bin"
cp "${_MUSL_BIN}" "${MINI_INITRD_DIR}/usr/local/bin/katana-loader"
chmod +x "${MINI_INITRD_DIR}/usr/local/bin/katana-loader"
# Symlink created from inside the staging dir so the path is truly relative.
( cd "${MINI_INITRD_DIR}" && ln -sf usr/local/bin/katana-loader init )
echo "  /init -> usr/local/bin/katana-loader ($(du -sh "${MINI_INITRD_DIR}/usr/local/bin/katana-loader" | awk '{print $1}'))"

# Embed rootfs.squashfs + verity hash tree + params (Talos-style: all in initrd).
echo "==> Embedding rootfs.squashfs + dm-verity into mini-initrd..."
cp "${SQUASHFS}" "${MINI_INITRD_DIR}/rootfs.squashfs"
cp "${VERITY_IMG}" "${MINI_INITRD_DIR}/rootfs.squashfs.verity"
# verity.params: "data_blocks hash_start root_hash salt" — read by katana-loader.
printf '%s %s %s %s\n' \
    "${VERITY_DATA_BLOCKS}" "${VERITY_HASH_START}" \
    "${VERITY_ROOT_HASH}" "${VERITY_SALT}" \
    > "${MINI_INITRD_DIR}/verity.params"
echo "  rootfs.squashfs:       $(du -sh "${MINI_INITRD_DIR}/rootfs.squashfs" | awk '{print $1}')"
echo "  rootfs.squashfs.verity: $(du -sh "${MINI_INITRD_DIR}/rootfs.squashfs.verity" | awk '{print $1}')"
echo "  verity.params:         ${VERITY_DATA_BLOCKS} blocks / root=$(printf '%s' "${VERITY_ROOT_HASH}" | cut -c1-16)..."

# ── Kernel modules into initrd ────────────────────────────────────────────────
# Monolithic kernel (CONFIG_MODULES is not set): dm_mod, dm_bufio, dm_verity,
# loop, and squashfs are all built-in (=y) — no .ko files to bundle.
echo "==> Kernel modules into initrd..."
echo "  dm_mod, dm_bufio, dm_verity, loop, squashfs — built-in (=y), no .ko needed"

# ── NIC firmware (mini-initrd) ────────────────────────────────────────────────
#
# PCIe NICs enumerated during early boot (before switch_root / pivot_root)
# probe while the initrd is the active root — they need firmware here too.
# CONFIG_FW_LOADER searches /lib/firmware/ of the current root at probe time,
# so no udev/mdev daemon is required as long as the blobs are present.
echo "==> Installing NIC firmware into mini-initrd..."
install_firmware_to "${MINI_INITRD_DIR}/lib/firmware"
verify_realtek_firmware "${MINI_INITRD_DIR}/lib/firmware"

# Pre-pack sanity check.
if [ ! -f "${MINI_INITRD_DIR}/usr/local/bin/katana-loader" ]; then
    echo "FATAL: katana-loader missing from staging dir" >&2; exit 1
fi
if [ ! -L "${MINI_INITRD_DIR}/init" ]; then
    echo "FATAL: /init symlink missing from staging dir" >&2; exit 1
fi
echo "  staging OK: /init -> $(readlink "${MINI_INITRD_DIR}/init")"

# Build the cpio archive exactly as specified — inside the staging dir so
# paths are relative, null-delimited so filenames with spaces/newlines are
# safe, gzip-9 for maximum kernel compatibility (no zstd dependency).
echo "==> Packing mini-initrd (cpio | gzip)..."
( cd "${MINI_INITRD_DIR}" && find . -print0 | cpio --null -H newc -o | gzip -9 > "${INITRD}" )

# Verify the binary is present in the resulting archive.
if ! zcat "${INITRD}" 2>/dev/null | cpio -t --quiet 2>/dev/null | grep -q "usr/local/bin/katana-loader"; then
    echo "FATAL: katana-loader absent from final initrd archive — aborting" >&2
    exit 1
fi
echo "  verified: usr/local/bin/katana-loader present in initrd ✓"
echo "==> Mini-initrd size: $(du -sh "${INITRD}" | awk '{print $1}')"

if [ "${KATANA_ASSETS_ONLY:-0}" = "1" ]; then
    echo "==> OS asset assembly complete; skipping UKI, ESP, and ISO packaging."
    echo "    Kernel         : ${KERNEL}"
    echo "    Rootfs         : ${SQUASHFS}"
    echo "    Verity tree    : ${VERITY_IMG}"
    echo "    Verity params  : ${MINI_INITRD_DIR}/verity.params"
    echo "    Mini-initrd    : ${INITRD}"
    exit 0
fi

# BASE_OPTS — shared by UKI cmdlines, ESP loader entries, and GRUB config.
VERITY_PARAM=""
if [ -n "${VERITY_ROOT_HASH}" ]; then
    VERITY_PARAM=" katana.verity_root=${VERITY_ROOT_HASH}"
fi
BASE_OPTS="console=tty0 console=ttyS0,115200${VERITY_PARAM} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana panic=10 loglevel=7 nokaslr init=/usr/local/bin/katana-loader"

# ── Step E2: Build UKI (Unified Kernel Image) ─────────────────────────────────
#
# Talos-style production .efi containing kernel + initrd + cmdline baked in as
# PE sections. UEFI firmware or systemd-boot loads the .efi directly — no
# separate kernel/initrd files needed for direct UEFI boot.
# SecureBoot: sign the .efi with sbsign after this step (not done here yet).
#
# Tools: objcopy (binutils) + linuxx64.efi.stub (systemd-boot-efi)
# Output: dist/katana.efi (production)

echo "==> Building UKI (Unified Kernel Image)..."

UKI_DIR="${BUILD_DIR}/uki"
UKI_BUILT=false
UKI_PROD="${UKI_DIR}/katana.efi"
rm -f "${OUTPUT_DIR}/katana-dev.efi" 2>/dev/null \
    || mv "${OUTPUT_DIR}/katana-dev.efi" "${OUTPUT_DIR}/katana-dev.efi.stale.$$" 2>/dev/null \
    || true

EFISTUB=""
for _s in \
    /usr/lib/systemd/boot/efi/linuxx64.efi.stub \
    /usr/lib/gummiboot/linuxx64.efi.stub \
    /usr/lib/efi/linuxx64.efi.stub; do
    [ -f "${_s}" ] && EFISTUB="${_s}" && break
done

if [ -z "${EFISTUB}" ]; then
    echo "  WARN: linuxx64.efi.stub not found — UKI skipped" >&2
    echo "        Install: sudo apt install systemd-boot-efi" >&2
elif ! command -v objcopy >/dev/null 2>&1; then
    echo "  WARN: objcopy not found — UKI skipped (install: apt install binutils)" >&2
elif ! command -v objdump >/dev/null 2>&1; then
    echo "  WARN: objdump not found — UKI skipped (install: apt install binutils)" >&2
else
    if ! rm -rf "${UKI_DIR}" 2>/dev/null; then
        sudo rm -rf "${UKI_DIR}" 2>/dev/null || mv "${UKI_DIR}" "${UKI_DIR}.stale.$$"
    fi
    mkdir -p "${UKI_DIR}"

    # os-release embedded in each UKI.
    _OSREL=$(mktemp /tmp/katana-osrel-XXXXXX)
    printf 'NAME="Katana OS"\nID=katana\nVERSION="%s"\nBUILD_ID="%s"\nPRETTY_NAME="Katana OS %s (%s)"\n' \
        "${VERSION}" "${GIT_SHA}" "${VERSION}" "${GIT_SHA}" > "${_OSREL}"

    _IMAGE_BASE_HEX="$(objdump -p "${EFISTUB}" | awk '$1 == "ImageBase" { print $2; exit }')"
    [ -n "${_IMAGE_BASE_HEX}" ] || { echo "ERROR: cannot read PE ImageBase from ${EFISTUB}" >&2; exit 1; }
    _IMAGE_BASE=$((0x${_IMAGE_BASE_HEX}))
    _KERNEL_BYTES="$(wc -c < "${KERNEL}" | tr -d ' ')"
    _INITRD_RVA=$((0x40000 + _KERNEL_BYTES))
    [ "${_INITRD_RVA}" -ge $((0x3000000)) ] || _INITRD_RVA=$((0x3000000))
    _INITRD_RVA=$(((_INITRD_RVA + 4095) / 4096 * 4096))
    _OSREL_VMA="$(printf '0x%x' "$((_IMAGE_BASE + 0x20000))")"
    _CMDLINE_VMA="$(printf '0x%x' "$((_IMAGE_BASE + 0x30000))")"
    _LINUX_VMA="$(printf '0x%x' "$((_IMAGE_BASE + 0x40000))")"
    _INITRD_VMA="$(printf '0x%x' "$((_IMAGE_BASE + _INITRD_RVA))")"

    # Build the single production UKI.
    _make_uki() {
        local _label="$1" _cmdline="$2" _out="$3"
        local _cl; _cl=$(mktemp /tmp/katana-cl-XXXXXX)
        printf '%s' "${_cmdline}" > "${_cl}"
        objcopy \
            --add-section .osrel="${_OSREL}"  --change-section-vma .osrel="${_OSREL_VMA}" \
            --add-section .cmdline="${_cl}"   --change-section-vma .cmdline="${_CMDLINE_VMA}" \
            --add-section .linux="${KERNEL}"  --change-section-vma .linux="${_LINUX_VMA}" \
            --add-section .initrd="${INITRD}" --change-section-vma .initrd="${_INITRD_VMA}" \
            "${EFISTUB}" "${_out}" 2>/dev/null \
            && echo "  UKI [${_label}]: $(du -sh "${_out}" | awk '{print $1}')" \
            || echo "  WARN: objcopy failed for ${_label}" >&2
        rm -f "${_cl}"
    }

    _BASE="${BASE_OPTS}"
    _make_uki "production" "${_BASE}" "${UKI_PROD}"

    rm -f "${_OSREL}"

    if [ -f "${UKI_PROD}" ]; then
        rm -f "${UKI_OUT}" 2>/dev/null || mv "${UKI_OUT}" "${UKI_OUT}.stale.$$" 2>/dev/null || true
        cp "${UKI_PROD}" "${UKI_OUT}"
        UKI_BUILT=true
        echo "  -> dist/katana.efi (production)"
    fi
fi

# ── Canonical UEFI ISO packaging ─────────────────────────────────────────────
#
# `katana-factory` owns the ESP/GPT/xorriso recipe. This local build path only
# assembles the rootfs and initrd; once a UKI can be produced it stages the
# inputs and delegates packaging to exactly the same Rust implementation used
# by factory API builds.
if [ "${UKI_BUILT}" = true ] && [ "${KATANA_LEGACY_ISO_RECIPE:-0}" != "1" ]; then
    _CANON_SDBOOT=""
    for _candidate in \
        /usr/lib/systemd/boot/efi/systemd-bootx64.efi \
        /usr/lib/sd-boot/systemd-bootx64.efi \
        /usr/share/systemd/systemd-bootx64.efi; do
        if [ -f "${_candidate}" ]; then
            _CANON_SDBOOT="${_candidate}"
            break
        fi
    done
    if [ -n "${_CANON_SDBOOT}" ]; then
        CANONICAL_STAGE="${BUILD_DIR}/canonical-iso"
        if [ -e "${CANONICAL_STAGE}" ]; then
            chmod -R u+w "${CANONICAL_STAGE}" 2>/dev/null || true
            if ! rm -rf "${CANONICAL_STAGE}" 2>/dev/null; then
                sudo rm -rf "${CANONICAL_STAGE}" 2>/dev/null ||
                    mv "${CANONICAL_STAGE}" "${CANONICAL_STAGE}.stale.$$"
            fi
        fi
        mkdir -p "${CANONICAL_STAGE}"
        cp "${KERNEL}" "${CANONICAL_STAGE}/vmlinuz"
        cp "${INITRD}" "${CANONICAL_STAGE}/initrd"
        cp "${_CANON_SDBOOT}" "${CANONICAL_STAGE}/systemd-bootx64.efi"
        cp "${EFISTUB}" "${CANONICAL_STAGE}/linuxx64.efi.stub"
        printf '%s\n' "${BASE_OPTS}" > "${CANONICAL_STAGE}/uki.cmdline"
        echo "==> Delegating UEFI ISO packaging to katana-factory (uki-v1)..."
        ( cd "${WORKSPACE_ROOT}" && "${CARGO:-cargo}" run --quiet -p katana-factory -- \
            package-uki-iso "${CANONICAL_STAGE}" )
        cp "${CANONICAL_STAGE}/katana-amd64.iso" "${ISO_OUT}.tmp.$$"
        mv -f "${ISO_OUT}.tmp.$$" "${ISO_OUT}"
        cp "${CANONICAL_STAGE}/katana.efi" "${UKI_OUT}.tmp.$$"
        mv -f "${UKI_OUT}.tmp.$$" "${UKI_OUT}"
        ISO_SHA256="$(sha256sum "${ISO_OUT}" | awk '{print $1}')"
        printf '%s\n' "${ISO_SHA256}" > "${ISO_OUT}.sha256.tmp.$$"
        mv -f "${ISO_OUT}.sha256.tmp.$$" "${ISO_OUT}.sha256"
        echo "==> ISO complete: ${ISO_OUT}"
        echo "    Boot model     : uki-v1 (katana-factory canonical packager)"
        echo "    Size           : $(du -sh "${ISO_OUT}" | awk '{print $1}')"
        echo "    SHA256         : ${ISO_SHA256}"
        echo "    UKI            : ${UKI_OUT}"
        exit 0
    fi
fi

# ── Step F: Build canonical systemd-boot + UKI ESP ───────────────────────────
#
# UEFI has one boot model: firmware launches systemd-boot and systemd-boot
# discovers the Type #2 UKI at EFI/Linux/katana.efi. The kernel, initrd and
# command line never appear as separate UEFI loader-entry payloads.

ESP_IMG="${BUILD_DIR}/esp.img"
ESP_BUILT=false

# Locate systemd-boot EFI binary.
SDBOOT_EFI=""
for candidate in \
    /usr/lib/systemd/boot/efi/systemd-bootx64.efi \
    /usr/lib/sd-boot/systemd-bootx64.efi \
    /usr/share/systemd/systemd-bootx64.efi; do
    if [ -f "${candidate}" ]; then
        SDBOOT_EFI="${candidate}"
        break
    fi
done

echo "==> Building canonical systemd-boot + UKI ESP..."
if [ -n "${SDBOOT_EFI}" ] && [ "${UKI_BUILT}" = true ]; then
    UKI_MB="$(( ($(stat -c%s "${UKI_PROD}") + 1048575) / 1048576 ))"
    ESP_MB="$(( UKI_MB + 32 ))"
    [ "${ESP_MB}" -lt 64 ] && ESP_MB=64

    rm -f "${ESP_IMG}"
    dd if=/dev/zero of="${ESP_IMG}" bs=1M count="${ESP_MB}" status=none
    mkfs.fat -F 32 -n "IK-EFI" "${ESP_IMG}" >/dev/null

    mmd -i "${ESP_IMG}" \
        ::/EFI ::/EFI/BOOT ::/EFI/systemd \
        ::/EFI/Linux

    mcopy -i "${ESP_IMG}" "${SDBOOT_EFI}" ::/EFI/BOOT/BOOTX64.EFI
    mcopy -i "${ESP_IMG}" "${SDBOOT_EFI}" ::/EFI/systemd/systemd-bootx64.efi
    mcopy -i "${ESP_IMG}" "${UKI_PROD}" ::/EFI/Linux/katana.efi

    ESP_BUILT=true
    echo "  systemd-boot ESP: ${ESP_IMG} (${ESP_MB} MiB) — UKI: EFI/Linux/katana.efi"
elif [ -n "${SDBOOT_EFI}" ]; then
    echo "  WARN: UKI unavailable — UEFI systemd-boot ESP not generated" >&2
    echo "        Install systemd-boot-efi/binutils so katana.efi can be assembled" >&2
else
    echo "  WARN: systemd-bootx64.efi not found — EFI will fall back to GRUB" >&2
    echo "        (install: apt install systemd-boot)" >&2
fi

# ── Step G: Assemble ISO root ─────────────────────────────────────────────────

echo "==> Assembling ISO root..."
if ! rm -rf "${ISO_ROOT}" 2>/dev/null; then
    sudo rm -rf "${ISO_ROOT}" 2>/dev/null || mv "${ISO_ROOT}" "${ISO_ROOT}.stale.$$"
fi
mkdir -p "${ISO_ROOT}/boot/grub"

cp "${KERNEL}"   "${ISO_ROOT}/boot/vmlinuz"
cp "${INITRD}"   "${ISO_ROOT}/boot/katana.initrd"
# rootfs.squashfs is embedded inside katana.initrd (Talos-style) — not a separate file.

# GRUB config — used for the BIOS El Torito path and grub-mkrescue fallback.
# GRUB cmdline mirrors BASE_OPTS (earlycon + loglevel=7) — verity hash appended below.
BASE_CMDLINE="earlycon=uart8250,io,0x3f8,115200 console=tty0 console=ttyS0,115200 loglevel=7 nokaslr init=/usr/local/bin/katana-loader"
if [ -n "${VERITY_ROOT_HASH}" ]; then
    BASE_CMDLINE="${BASE_CMDLINE} katana.verity_root=${VERITY_ROOT_HASH}"
fi

# IK_DEV_ISO=1 → GRUB defaults to DEV MODE (for testing).
if [ "${IK_DEV_ISO}" = "1" ]; then
    GRUB_DEFAULT=1
    GRUB_TIMEOUT=5
    echo "  WARN: IK_DEV_ISO=1 — GRUB will default to DEV MODE (no mTLS)" >&2
else
    GRUB_DEFAULT=0
    GRUB_TIMEOUT=3
fi

cat > "${ISO_ROOT}/boot/grub/grub.cfg" << GRUBCFG
# Katana ${VERSION} (${GIT_SHA}) — GRUB BIOS boot menu
# Locate the Katana boot device regardless of USB/CD numbering.
search --no-floppy --file --set=root /boot/katana.initrd
if serial --speed=115200 --unit=0 --word=8 --parity=no --stop=1; then
    terminal_input  serial console
    terminal_output serial console
fi
set default=${GRUB_DEFAULT}
set timeout=${GRUB_TIMEOUT}

menuentry "Katana OS" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana panic=10
    initrd /boot/katana.initrd
}
menuentry "Katana OS — DEV" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana katana.dev=1 katana.state.encrypt=0 panic=60
    initrd /boot/katana.initrd
}
GRUBCFG

# Populate /EFI/BOOT in the ISO root so xorriso doesn't warn about the missing
# directory and Windows USB tools (Rufus, etc.) can find the EFI loader directly.
# UEFI uses the UKI inside the ESP image; these ISO-root loaders aid tooling.
if [ -n "${SDBOOT_EFI:-}" ] && [ -f "${SDBOOT_EFI}" ]; then
    mkdir -p "${ISO_ROOT}/EFI/BOOT" "${ISO_ROOT}/EFI/systemd"
    cp "${SDBOOT_EFI}" "${ISO_ROOT}/EFI/BOOT/BOOTX64.EFI"
    cp "${SDBOOT_EFI}" "${ISO_ROOT}/EFI/systemd/systemd-bootx64.efi"
    echo "  EFI/BOOT/BOOTX64.EFI added to ISO root (xorriso warning suppressed)"
fi

# ── Step H: Build ISO ─────────────────────────────────────────────────────────
#
# Strategy (in priority order):
#   1. xorriso + grub-mkstandalone: systemd-boot for UEFI, GRUB for BIOS.
#      Produces a proper dual-boot ISO with two El Torito boot catalog entries.
#   2. grub-mkrescue fallback: GRUB handles both UEFI and BIOS.
#      systemd-boot ESP embedded as boot/esp.img for manual extraction.

echo "==> Assembling ISO..."

# Remove stale root-owned output ISO/sha256 (mv-aside if rm fails).
for _out in "${ISO_OUT}" "${ISO_OUT}.sha256"; do
    rm -f "${_out}" 2>/dev/null || mv "${_out}" "${_out}.stale.$$" 2>/dev/null || true
done

ISO_METHOD="unknown"

if [ "${ESP_BUILT}" = true ] && command -v xorriso >/dev/null 2>&1; then

    # BIOS El Torito: grub-mkimage creates a compact loader (~140K) that reads
    # grub modules from the ISO filesystem (boot/grub/i386-pc/).
    # This avoids the grub-mkstandalone size limit (0x78000).
    BIOS_ELTORITO="${BUILD_DIR}/bios-eltorito.img"
    GRUB_MOD_DIR="/usr/lib/grub/i386-pc"
    BIOS_OK=false
    if [ -d "${GRUB_MOD_DIR}" ] && command -v grub-mkimage >/dev/null 2>&1; then
        if grub-mkimage \
            -O i386-pc-eltorito \
            -d "${GRUB_MOD_DIR}" \
            -o "${BIOS_ELTORITO}" \
            -p /boot/grub \
            biosdisk iso9660 linux echo search normal search_label \
            2>/dev/null; then
            # Copy grub modules into ISO root so the loader can find them.
            mkdir -p "${ISO_ROOT}/boot/grub"
            cp -r "${GRUB_MOD_DIR}" "${ISO_ROOT}/boot/grub/i386-pc"
            cp "${BIOS_ELTORITO}" "${ISO_ROOT}/boot/grub/bios-eltorito.img"
            BIOS_OK=true
            echo "  BIOS: GRUB El Torito image built (grub-mkimage, $(du -sh "${BIOS_ELTORITO}" | awk '{print $1}'))"
        else
            echo "  WARN: grub-mkimage failed — BIOS boot unavailable" >&2
        fi
    else
        echo "  WARN: grub-mkimage or ${GRUB_MOD_DIR} not found — BIOS boot unavailable" >&2
    fi

    # Hybrid MBR for USB dd support.
    HYBRID_MBR="${GRUB_MOD_DIR}/boot_hybrid.img"
    [ -f "${HYBRID_MBR}" ] || HYBRID_MBR=""

    # Copy ESP into ISO root.
    cp "${ESP_IMG}" "${ISO_ROOT}/boot/esp.img"

    if [ "${BIOS_OK}" = true ]; then
        XORRISO_CMD="xorriso -as mkisofs"
        XORRISO_CMD="${XORRISO_CMD} -iso-level 4 -r -J -V KATANA"
        XORRISO_CMD="${XORRISO_CMD} -b boot/grub/bios-eltorito.img"
        XORRISO_CMD="${XORRISO_CMD} -no-emul-boot -boot-load-size 4 -boot-info-table"
        if [ -n "${HYBRID_MBR}" ]; then
            XORRISO_CMD="${XORRISO_CMD} --embedded-boot ${HYBRID_MBR}"
        fi
        XORRISO_CMD="${XORRISO_CMD} -eltorito-alt-boot"
        XORRISO_CMD="${XORRISO_CMD} --efi-boot boot/esp.img -efi-boot-part --efi-boot-image"
        XORRISO_CMD="${XORRISO_CMD} -c boot/boot.cat"
        XORRISO_CMD="${XORRISO_CMD} -o ${ISO_OUT}"
        # shellcheck disable=SC2086
        eval ${XORRISO_CMD} "${ISO_ROOT}" 2>&1 | grep -Ev '^$' || true
        ISO_METHOD="xorriso (systemd-boot UEFI + GRUB BIOS)"
    else
        # EFI-only ISO via xorriso (no BIOS El Torito).
        xorriso -as mkisofs \
            -iso-level 4 -r -J -V KATANA \
            -eltorito-alt-boot \
            --efi-boot boot/esp.img -efi-boot-part --efi-boot-image \
            -c boot/boot.cat \
            -o "${ISO_OUT}" \
            "${ISO_ROOT}" 2>&1 | grep -Ev '^$' || true
        ISO_METHOD="xorriso (systemd-boot UEFI only — no BIOS)"
    fi

else
    # Pure grub-mkrescue fallback.
    if [ "${ESP_BUILT}" = true ]; then
        cp "${ESP_IMG}" "${ISO_ROOT}/boot/esp.img"
        echo "  NOTE: systemd-boot ESP embedded as boot/esp.img"
        echo "        (install xorriso + grub-mkstandalone for proper UEFI systemd-boot)"
    fi
    grub-mkrescue --output="${ISO_OUT}" --compress=xz "${ISO_ROOT}" 2>&1
    ISO_METHOD="grub-mkrescue"
fi

ISO_SIZE="$(du -sh "${ISO_OUT}" | awk '{print $1}')"
ISO_SHA256="$(sha256sum "${ISO_OUT}" | awk '{print $1}')"
echo "${ISO_SHA256}" > "${ISO_OUT}.sha256"

echo ""
echo "==> ISO complete: ${ISO_OUT}"
echo "    Size          : ${ISO_SIZE}"
echo "    SHA256        : ${ISO_SHA256}"
echo "    Boot method   : ${ISO_METHOD}"
echo "    Squashfs      : $(du -sh "${SQUASHFS}" | awk '{print $1}')"
echo "    Mini-initrd   : $(du -sh "${INITRD}" | awk '{print $1}')"
if [ -n "${VERITY_ROOT_HASH}" ]; then
    echo "    Verity hash   : ${VERITY_ROOT_HASH}"
fi
if [ "${ESP_BUILT}" = true ]; then
    echo "    sdboot ESP    : ${ESP_IMG} ($(du -sh "${ESP_IMG}" | awk '{print $1}'))"
fi
echo ""
echo "==> Test with QEMU (BIOS, DEV MODE = entry 3):"
echo "    dd if=/dev/zero of=${OUTPUT_DIR}/state.img bs=1M count=512 status=none && \\"
echo "        mkfs.ext4 -L KATANA_STATE -F ${OUTPUT_DIR}/state.img -q"
echo ""
echo "    qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \\"
echo "      -cdrom ${ISO_OUT} \\"
echo "      -drive file=${OUTPUT_DIR}/state.img,if=virtio,format=raw \\"
echo "      -netdev 'user,id=net0,hostfwd=tcp::15054-:50051' \\"
echo "      -device virtio-net-pci,netdev=net0 \\"
echo "      -nographic -no-reboot"
echo ""
echo "==> Test with QEMU UEFI (systemd-boot, requires OVMF):"
echo "    qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \\"
echo "      -bios /usr/share/ovmf/OVMF.fd \\"
echo "      -cdrom ${ISO_OUT} \\"
echo "      -drive file=${OUTPUT_DIR}/state.img,if=virtio,format=raw \\"
echo "      -netdev 'user,id=net0,hostfwd=tcp::15054-:50051' \\"
echo "      -device virtio-net-pci,netdev=net0 \\"
echo "      -nographic -no-reboot"
echo ""
echo "==> Write to USB (hybrid MBR — boots on both BIOS and UEFI):"
echo "    sudo dd if=${ISO_OUT} of=/dev/sdX bs=4M status=progress && sync"
echo "    # IMPORTANT: fix backup GPT so kernel accepts partition table on larger USB:"
echo "    sudo sgdisk -e /dev/sdX   # relocates backup GPT to end of USB"
