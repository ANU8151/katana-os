#!/bin/sh
# Katana OS — Rootfs construction script
# Usage: ./rootfs.sh <workspace_root> <rust_target> <build_dir> <output_squashfs>
set -euo pipefail

WORKSPACE_ROOT="${1:?Usage: rootfs.sh <workspace_root> <rust_target> <build_dir> <output_squashfs>}"
RUST_TARGET="${2:?}"
BUILD_DIR="${3:?}"
OUTPUT="${4:?}"
KERNEL_VERSION="${5:-7.0}"

CARGO_RELEASE="${WORKSPACE_ROOT}/target/${RUST_TARGET}/release"
ROOTFS="${BUILD_DIR}/rootfs"

echo "==> Building rootfs..."

# ── Step A: Verify Rust binaries exist ───────────────────────────────────────

KATANA_BINS="katana-init katana-pki katana-network katana-api katana-gateway katana-trustd \
               katana-dashboard katanactl"

for bin in ${KATANA_BINS}; do
    if [ ! -f "${CARGO_RELEASE}/${bin}" ]; then
        echo "ERROR: Missing binary: ${CARGO_RELEASE}/${bin}" >&2
        echo "Run: cargo build --release --target ${RUST_TARGET} --workspace" >&2
        exit 1
    fi
done

# ── Step B: Create rootfs directory tree ─────────────────────────────────────

rm -rf "${ROOTFS}"
mkdir -p "${ROOTFS}"

# Configuration
mkdir -p "${ROOTFS}/etc/katana"

# Default API config
cat > "${ROOTFS}/etc/katana/api.yaml" << 'APIEOF'
# Katana API server configuration
listen_addr: "[::]:50051"
tls:
  cert_path: /var/lib/katana/pki/server.crt
  key_path: /var/lib/katana/pki/server.key
  ca_path: /var/lib/katana/pki/ca.crt
  client_auth: true
allowed_client_cns: []
dev_mode: false
APIEOF

# Default runtime config
cat > "${ROOTFS}/etc/katana/runtime.yaml" << 'RTEOF'
# Katana runtime-rs configuration
kernel_path: /usr/lib/katana/kernel/vmlinux.bin
initrd_path: /usr/lib/katana/kernel/initrd.img
kernel_params: "console=ttyS1 agent.log_vport=1025"
virtiofsd_path: /usr/local/bin/virtiofsd
shim_path: /usr/local/bin/containerd-shim-kata-v2
kata_runtime_path: /usr/local/bin/kata-runtime
default_vcpus: 1
default_memory_mb: 256
vsock_cid_base: 100
boot_timeout_ms: 600000
agent_sock_timeout_ms: 5000
RTEOF

mkdir -p "${ROOTFS}/etc/containerd"
cat > "${ROOTFS}/etc/containerd/config.toml" << 'CTDEOF'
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

mkdir -p "${ROOTFS}/etc/kata-containers/runtime-rs"
cat > "${ROOTFS}/etc/kata-containers/runtime-rs/configuration.toml" << 'KATAEOF'
[hypervisor.dragonball]
path = ""
ctlpath = ""
kernel = "/usr/lib/katana/kernel/vmlinux.bin"
initrd = "/usr/lib/katana/kernel/initrd.img"
rootfs_type = "ext4"
vm_rootfs_driver = "virtio-blk-pci"
valid_hypervisor_paths = []
valid_ctlpaths = []
kernel_params = "console=ttyS1 agent.log_vport=1025"
firmware = ""
default_vcpus = 1
default_maxvcpus = 0
default_bridges = 0
default_memory = 256
default_maxmemory = 0
block_device_driver = "virtio-blk-pci"
enable_debug = false
log_level = "info"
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
enable_debug = false
log_level = "info"
dial_timeout_ms = 1000
reconnect_timeout_ms = 1200000
create_container_timeout = 1800

[runtime]
default_hypervisor = "dragonball"
hypervisor_name = "dragonball"
agent_name = "kata"
internetworking_model = "none"
name = "virt_container"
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
' "${ROOTFS}/etc/kata-containers/runtime-rs/configuration.toml" > "${ROOTFS}/etc/kata-containers/runtime-rs/configuration.toml.tmp"
mv "${ROOTFS}/etc/kata-containers/runtime-rs/configuration.toml.tmp" "${ROOTFS}/etc/kata-containers/runtime-rs/configuration.toml"
ln -sf runtime-rs/configuration.toml "${ROOTFS}/etc/kata-containers/configuration.toml"
if grep -Eq '^\[hypervisor\.(qemu|cloud-hypervisor|firecracker)\]' "${ROOTFS}/etc/kata-containers/runtime-rs/configuration.toml"; then
    echo "ERROR: forbidden Kata hypervisor section in configuration.toml" >&2
    exit 1
fi
for required in \
    'disable_nested_virtualization = true' \
    'enable_virtio_fs = true' \
    'enable_iommu = false' \
    'init_timeout = 300'; do
    if ! grep -Fqx "${required}" "${ROOTFS}/etc/kata-containers/runtime-rs/configuration.toml"; then
        echo "ERROR: missing Kata runtime setting: ${required}" >&2
        exit 1
    fi
done

# Immutable-OS symlinks — both files live on tmpfs; symlinks live in the
# read-only squashfs so the paths always resolve regardless of root fs state.
#   /etc/resolv.conf  → /run/resolv.conf        (written by DhcpController)
#   /etc/machine-id   → /run/katana/machine-id  (generated by katana-init on first boot)
ln -sf /run/resolv.conf       "${ROOTFS}/etc/resolv.conf"
ln -sf /run/katana/machine-id "${ROOTFS}/etc/machine-id"

# Binaries
mkdir -p "${ROOTFS}/usr/local/bin" "${ROOTFS}/lib/x86_64-linux-gnu"
for bin in ${KATANA_BINS}; do
    cp "${CARGO_RELEASE}/${bin}" "${ROOTFS}/usr/local/bin/${bin}"
done

elf_dep_paths() {
    bin_path="$1"
    # ldd finds DT_NEEDED libraries; readelf finds the ELF interpreter, which
    # ldd output can omit on some libc/toolchain combinations.
    readelf_cmd=""
    if command -v readelf >/dev/null 2>&1; then
        readelf_cmd="$(command -v readelf)"
    elif command -v eu-readelf >/dev/null 2>&1; then
        readelf_cmd="$(command -v eu-readelf)"
    fi
    {
        ldd "${bin_path}" 2>/dev/null || true
        if [ -n "${readelf_cmd}" ]; then
            "${readelf_cmd}" -l "${bin_path}" 2>/dev/null | grep 'Requesting program interpreter' || true
        fi
    } | (grep -oE '/[^ ]+' || true) | sed 's/[])]*$//' | while read -r dep; do
        [ -f "${dep}" ] && printf '%s\n' "${dep}"
    done
}

copy_runtime_lib_deps() {
    bin_path="$1"
    [ -s "${bin_path}" ] || return 0
    file "${bin_path}" | grep -q "ELF" || return 0
    file "${bin_path}" | grep -q "statically linked" && return 0

    dep_queue="${BUILD_DIR}/.rootfs-deps-queue.$$"
    dep_seen="${BUILD_DIR}/.rootfs-deps-seen.$$"
    : > "${dep_queue}"
    : > "${dep_seen}"

    elf_dep_paths "${bin_path}" >> "${dep_queue}"
    while [ -s "${dep_queue}" ]; do
        dep="$(head -n 1 "${dep_queue}")"
        tail -n +2 "${dep_queue}" > "${dep_queue}.next" || true
        mv "${dep_queue}.next" "${dep_queue}"

        [ -f "${dep}" ] || continue
        grep -Fxq "${dep}" "${dep_seen}" && continue
        printf '%s\n' "${dep}" >> "${dep_seen}"

        dest="${ROOTFS}${dep}"
        mkdir -p "$(dirname "${dest}")"
        if [ ! -f "${dest}" ]; then
            cp "${dep}" "${dest}"
            echo "  dep: ${dep}"
        fi

        # Keep the legacy lib dir populated too; older rootfs code expected
        # dynamic dependencies there, while the runtime linker needs original
        # absolute paths like /lib64/ld-linux-x86-64.so.2.
        compat_dest="${ROOTFS}/lib/x86_64-linux-gnu/$(basename "${dep}")"
        mkdir -p "$(dirname "${compat_dest}")"
        [ -f "${compat_dest}" ] || cp "${dep}" "${compat_dest}"

        if file "${dep}" | grep -q "ELF" && ! file "${dep}" | grep -q "statically linked"; then
            elf_dep_paths "${dep}" >> "${dep_queue}"
        fi
    done

    rm -f "${dep_queue}" "${dep_queue}.next" "${dep_seen}"
}

copy_shared_lib_deps() {
    copy_runtime_lib_deps "$1"
}

bundle_external_binary() {
    name="$1"
    dest="${ROOTFS}/usr/local/bin/${name}"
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
    dest="${ROOTFS}/usr/local/bin/${name}"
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

bundle_host_tool() {
    name="$1"
    shift

    src=""
    if command -v "${name}" >/dev/null 2>&1; then
        src="$(command -v "${name}")"
    fi
    for candidate in "$@"; do
        [ -n "${src}" ] && break
        if [ -f "${candidate}" ]; then
            src="${candidate}"
            break
        fi
    done

    if [ -z "${src}" ] || [ ! -f "${src}" ]; then
        if [ "${name}" = "cryptsetup" ]; then
            echo "ERROR: cryptsetup is required on the host to build the rootfs." >&2
            echo "       Install cryptsetup (for example: apt install cryptsetup-bin, apk add cryptsetup)." >&2
            exit 1
        fi
        echo "WARN: ${name} not found — storage feature may be unavailable" >&2
        return 0
    fi

    dest="${ROOTFS}/usr/local/bin/${name}"
    cp "${src}" "${dest}"
    chmod 0755 "${dest}"
    copy_runtime_lib_deps "${dest}"
    ln -sf "../local/bin/${name}" "${ROOTFS}/usr/sbin/${name}"
    echo "  bundled: ${name} (${src})"

    for extra_dir in "/usr/lib/${name}" "/lib/${name}" "/etc/${name}"; do
        if [ -d "${extra_dir}" ]; then
            mkdir -p "${ROOTFS}$(dirname "${extra_dir}")"
            cp -a "${extra_dir}" "${ROOTFS}${extra_dir}"
            echo "  bundled: ${extra_dir}/"
            find "${extra_dir}" -type f | while read -r extra_file; do
                copy_runtime_lib_deps "${extra_file}"
            done
        fi
    done
}

host_tool_available() {
    name="$1"
    shift

    command -v "${name}" >/dev/null 2>&1 && return 0
    for candidate in "$@"; do
        [ -f "${candidate}" ] && return 0
    done
    return 1
}

strip_kata_kernel_debug() {
    kernel_path="$1"
    [ -s "${kernel_path}" ] || return 0
    before="$(du -h "${kernel_path}" | awk '{print $1}')"
    if command -v x86_64-linux-musl-strip >/dev/null 2>&1; then
        x86_64-linux-musl-strip -g "${kernel_path}" 2>/dev/null || true
    elif command -v strip >/dev/null 2>&1; then
        strip -g "${kernel_path}" 2>/dev/null || true
    elif command -v objcopy >/dev/null 2>&1; then
        objcopy --strip-debug "${kernel_path}" 2>/dev/null || true
    else
        echo "WARN: no strip/objcopy found; Kata guest kernel remains unstripped" >&2
        return 0
    fi
    after="$(du -h "${kernel_path}" | awk '{print $1}')"
    echo "  stripped: kata guest kernel debug symbols (${before} -> ${after})"
}

# External binaries (placeholders — these are downloaded in Dockerfile.builder)
for ext_bin in containerd virtiofsd; do
    if [ -f "${BUILD_DIR}/external/${ext_bin}" ]; then
        cp "${BUILD_DIR}/external/${ext_bin}" "${ROOTFS}/usr/local/bin/${ext_bin}"
        copy_shared_lib_deps "${ROOTFS}/usr/local/bin/${ext_bin}"
    else
        echo "WARN: External binary not found: ${ext_bin} (placeholder created)" >&2
        touch "${ROOTFS}/usr/local/bin/${ext_bin}"
        chmod 0755 "${ROOTFS}/usr/local/bin/${ext_bin}"
    fi
done

# Production storage tools. katana-storage spawns these by basename, so place
# them in /usr/local/bin where Katana services already run from, and expose
# /usr/sbin symlinks for helper scripts.
case "$-" in
    *x*) _storage_xtrace_was_on=1 ;;
    *) _storage_xtrace_was_on=0; set -x ;;
esac
mkdir -p "${ROOTFS}/usr/sbin" "${ROOTFS}/usr/bin"
bundle_host_tool cryptsetup \
    "${BUILD_DIR}/external/cryptsetup" \
    /usr/sbin/cryptsetup \
    /sbin/cryptsetup \
    /usr/bin/cryptsetup
bundle_host_tool dmsetup \
    "${BUILD_DIR}/external/dmsetup" \
    /usr/sbin/dmsetup \
    /sbin/dmsetup \
    /usr/bin/dmsetup
bundle_host_tool mkfs.ext4 \
    "${BUILD_DIR}/external/mkfs.ext4" \
    /usr/sbin/mkfs.ext4 \
    /sbin/mkfs.ext4 \
    /usr/bin/mkfs.ext4
bundle_host_tool mke2fs \
    "${BUILD_DIR}/external/mke2fs" \
    /usr/sbin/mke2fs \
    /sbin/mke2fs \
    /usr/bin/mke2fs
bundle_host_tool blockdev \
    "${BUILD_DIR}/external/blockdev" \
    /usr/sbin/blockdev \
    /sbin/blockdev \
    /usr/bin/blockdev
bundle_host_tool losetup \
    "${BUILD_DIR}/external/losetup" \
    /usr/sbin/losetup \
    /sbin/losetup \
    /usr/bin/losetup
if [ "${_storage_xtrace_was_on}" -eq 0 ]; then
    set +x
fi
unset _storage_xtrace_was_on

# Kata runtime binaries — extract from kata-static.tar.zst when available,
# otherwise fall back to pre-extracted files in build/external.
KATA_TAR="${BUILD_DIR}/external/kata-static.tar.zst"
for kata_bin in containerd-shim-kata-v2 kata-runtime; do
    if ! bundle_kata_binary "${kata_bin}"; then
        echo "WARN: ${kata_bin} not found (placeholder created)" >&2
        touch "${ROOTFS}/usr/local/bin/${kata_bin}"
        chmod 0755 "${ROOTFS}/usr/local/bin/${kata_bin}"
    fi
done
rm -f "${ROOTFS}/usr/local/bin/cloud-hypervisor" \
    "${ROOTFS}/usr/local/bin/qemu-system-x86_64" \
    "${ROOTFS}/usr/local/bin/firecracker" \
    "${ROOTFS}/usr/local/bin/dragonball"

# Kata guest kernel + initrd
# NOTE: /usr/lib/ not /var/lib/ — STATE ext4 is mounted at /var/lib/katana at
# boot and would hide files placed there before the mount.
mkdir -p "${ROOTFS}/usr/lib/katana/kernel"
if [ -f "${BUILD_DIR}/external/kata-vmlinux.bin" ]; then
    cp "${BUILD_DIR}/external/kata-vmlinux.bin" "${ROOTFS}/usr/lib/katana/kernel/vmlinux.bin"
    strip_kata_kernel_debug "${ROOTFS}/usr/lib/katana/kernel/vmlinux.bin"
    echo "  bundled: kata guest kernel ($(du -sh "${ROOTFS}/usr/lib/katana/kernel/vmlinux.bin" | awk '{print $1}'))"
else
    echo "WARN: Kata guest kernel not found (placeholder created)" >&2
    touch "${ROOTFS}/usr/lib/katana/kernel/vmlinux.bin"
fi
if [ -f "${BUILD_DIR}/external/kata-initrd.img" ]; then
    cp "${BUILD_DIR}/external/kata-initrd.img" "${ROOTFS}/usr/lib/katana/kernel/initrd.img"
    echo "  bundled: kata guest initrd ($(du -sh "${BUILD_DIR}/external/kata-initrd.img" | awk '{print $1}'))"
else
    echo "WARN: Kata guest initrd not found (placeholder created)" >&2
    touch "${ROOTFS}/usr/lib/katana/kernel/initrd.img"
fi

# Runtime directories (empty, populated at runtime)
mkdir -p "${ROOTFS}/var/lib/katana/tenants"
mkdir -p "${ROOTFS}/var/lib/katana/pki"

# Bind-mount targets — these must exist in squashfs so that mount_state() can
# bind-mount writable STATE subdirs over them without calling create_dir_all on
# the read-only squashfs (which would fail with EROFS).
mkdir -p "${ROOTFS}/var/log/katana"
mkdir -p "${ROOTFS}/var/lib/containerd"
mkdir -p "${ROOTFS}/bin"

# Standard mountpoints
mkdir -p "${ROOTFS}/proc"
mkdir -p "${ROOTFS}/sys"
mkdir -p "${ROOTFS}/dev"
mkdir -p "${ROOTFS}/run"
mkdir    "${ROOTFS}/tmp"
chmod 1777 "${ROOTFS}/tmp"

# ── Step C: Generate build-info.json ─────────────────────────────────────────

GIT_SHA="$(cd "${WORKSPACE_ROOT}" && git rev-parse HEAD 2>/dev/null || echo "unknown")"
BUILD_DATE="$(date -u -d "@${SOURCE_DATE_EPOCH:-$(date +%s)}" +%Y-%m-%dT%H:%M:%SZ 2>/dev/null \
              || date -u +%Y-%m-%dT%H:%M:%SZ)"
RUST_VERSION="$(rustc --version 2>/dev/null || echo "unknown")"
CARGO_VERSION="$(grep '^version' "${WORKSPACE_ROOT}/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/' 2>/dev/null || echo "0.1.0")"

# Placeholder — verity root hash is computed after squashfs is built.
cat > "${ROOTFS}/etc/katana/build-info.json" << BIEOF
{
  "version": "${CARGO_VERSION}",
  "git_sha": "${GIT_SHA}",
  "build_date": "${BUILD_DATE}",
  "kernel_version": "${KERNEL_VERSION}",
  "rust_version": "${RUST_VERSION}",
  "target": "${RUST_TARGET}",
  "rootfs_sha256": "computed-after-squashfs",
  "verity_roothash": "computed-after-verity-setup"
}
BIEOF

# ── Step C2: Bundle busybox + network tools ──────────────────────────────────
# busybox provides: sh, ip, udhcpc, ntpd, modprobe, blkid, mount, umount, etc.
# Required at runtime for DHCP, module loading, and time sync.

BUSYBOX_BIN=""
for candidate in /usr/bin/busybox /bin/busybox; do
    if [ -f "${candidate}" ] && file "${candidate}" | grep -q "statically linked"; then
        BUSYBOX_BIN="${candidate}"
        break
    fi
done

if [ -n "${BUSYBOX_BIN}" ]; then
    cp "${BUSYBOX_BIN}" "${ROOTFS}/bin/busybox"
    chmod 0755 "${ROOTFS}/bin/busybox"
    for tool in sh ip insmod modprobe blkid switch_root mount umount udhcpc; do
        ln -sf busybox "${ROOTFS}/bin/${tool}"
    done
    # Only add ntpd symlink if busybox has the applet (exits 127 otherwise).
    if "${BUSYBOX_BIN}" ntpd --help 2>&1 | grep -qi "usage\|NTP\|ntp client"; then
        ln -sf busybox "${ROOTFS}/bin/ntpd"
        echo "  bundled: busybox (static) with symlinks (incl. ntpd)"
    else
        echo "  bundled: busybox (static) with symlinks (ntpd excluded — applet absent)"
    fi
else
    echo "WARN: busybox-static not found — shell and network tools missing from rootfs" >&2
fi

# Time synchronization daemon. Prefer the busybox ntpd applet when available;
# otherwise bundle a real host daemon and its runtime library closure.
NTP_BACKEND=""
if [ -x "${ROOTFS}/bin/ntpd" ]; then
    NTP_BACKEND="busybox-ntpd"
elif host_tool_available chronyd /usr/sbin/chronyd /usr/bin/chronyd /sbin/chronyd; then
    bundle_host_tool chronyd /usr/sbin/chronyd /usr/bin/chronyd /sbin/chronyd
    NTP_BACKEND="chronyd"
elif host_tool_available ntpd /usr/sbin/ntpd /usr/bin/ntpd /sbin/ntpd; then
    bundle_host_tool ntpd /usr/sbin/ntpd /usr/bin/ntpd /sbin/ntpd
    NTP_BACKEND="ntpd"
else
    echo "ERROR: no NTP daemon available for rootfs." >&2
    echo "       Install busybox-static with ntpd, chrony, or ntp on the build host." >&2
    exit 1
fi

mkdir -p "${ROOTFS}/etc/chrony"
cat > "${ROOTFS}/etc/chrony/chrony.conf" << 'CHRONYEOF'
pool 0.pool.ntp.org iburst
pool 1.pool.ntp.org iburst
pool 2.pool.ntp.org iburst
pool 3.pool.ntp.org iburst
driftfile /var/lib/chrony/drift
makestep 1.0 3
rtcsync
CHRONYEOF

cat > "${ROOTFS}/etc/ntp.conf" << 'NTPEOF'
pool 0.pool.ntp.org iburst
pool 1.pool.ntp.org iburst
pool 2.pool.ntp.org iburst
pool 3.pool.ntp.org iburst
driftfile /var/lib/ntp/ntp.drift
NTPEOF

cat > "${ROOTFS}/etc/ntpd.conf" << 'OPENNTPDEOF'
servers 0.pool.ntp.org
servers 1.pool.ntp.org
servers 2.pool.ntp.org
servers 3.pool.ntp.org
OPENNTPDEOF

cat > "${ROOTFS}/usr/local/bin/katana-ntpd" << 'KATANANTPEOF'
#!/bin/sh
set -eu

if [ -x /bin/ntpd ]; then
    exec /bin/ntpd -n -N \
        -p 0.pool.ntp.org \
        -p 1.pool.ntp.org \
        -p 2.pool.ntp.org \
        -p 3.pool.ntp.org
fi

if [ -x /usr/local/bin/chronyd ]; then
    mkdir -p /var/lib/chrony
    exec /usr/local/bin/chronyd -d -f /etc/chrony/chrony.conf
fi

if [ -x /usr/local/bin/ntpd ]; then
    help="$(/usr/local/bin/ntpd -h 2>&1 || /usr/local/bin/ntpd --help 2>&1 || true)"
    if printf '%s\n' "${help}" | grep -Eqi 'openntpd|\[-dnSsv\]'; then
        exec /usr/local/bin/ntpd -d -s -f /etc/ntpd.conf
    fi
    mkdir -p /var/lib/ntp
    exec /usr/local/bin/ntpd -n -g -c /etc/ntp.conf
fi

echo "katana-ntpd: no NTP daemon found" >&2
exit 127
KATANANTPEOF
chmod 0755 "${ROOTFS}/usr/local/bin/katana-ntpd"
echo "  bundled: katana-ntpd wrapper (${NTP_BACKEND})"

# udhcpc default script — configures IP+route+DNS after DHCP lease.
mkdir -p "${ROOTFS}/etc/udhcpc"
cat > "${ROOTFS}/etc/udhcpc/default.script" << 'UDHCPCEOF'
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
chmod 0755 "${ROOTFS}/etc/udhcpc/default.script"


# ── Step C3: Bundle network firmware ─────────────────────────────────────────
# Copy firmware blobs listed in firmware.list into /lib/firmware/ so NIC
# drivers (r8169, bnx2x, igc, …) can load them at boot without udev.
#
# Source priority:
#   1. _build/external/linux-firmware-extract/lib/firmware  (iso.sh cache — instant)
#   2. /lib/firmware on the build host  (linux-firmware package — instant if installed)
#
# Optional families warn if no source is available; the listed Realtek boot NIC
# payload is checked below and fails the build if absent.

_SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
_FIRMWARE_LIST="${_SCRIPT_DIR}/firmware.list"
_FW_SRC=""

if [ -d "${BUILD_DIR}/external/linux-firmware-extract/lib/firmware" ]; then
    _FW_SRC="${BUILD_DIR}/external/linux-firmware-extract/lib/firmware"
elif [ -d "/lib/firmware" ]; then
    _FW_SRC="/lib/firmware"
fi

if [ -f "${_FIRMWARE_LIST}" ] && [ -n "${_FW_SRC}" ]; then
    echo "==> Bundling network firmware (source: ${_FW_SRC})..."
    mkdir -p "${ROOTFS}/lib/firmware"
    while IFS= read -r _fw_entry || [ -n "${_fw_entry}" ]; do
        _fw_entry="$(echo "${_fw_entry%%#*}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
        [ -z "${_fw_entry}" ] && continue
        if [ -e "${_FW_SRC}/${_fw_entry}" ]; then
            mkdir -p "${ROOTFS}/lib/firmware/$(dirname "${_fw_entry}")"
            cp -a "${_FW_SRC}/${_fw_entry}" "${ROOTFS}/lib/firmware/$(dirname "${_fw_entry}")/"
            _fw_n="$(find "${ROOTFS}/lib/firmware/${_fw_entry}" -type f 2>/dev/null | wc -l)"
            echo "  bundled: ${_fw_entry} (${_fw_n} files)"
        else
            echo "  WARN: firmware ${_fw_entry} not found in source — skipping" >&2
        fi
    done < "${_FIRMWARE_LIST}"
elif [ ! -f "${_FIRMWARE_LIST}" ]; then
    echo "  INFO: no firmware.list found — skipping firmware bundle"
else
    echo "  WARN: no firmware source found (install linux-firmware on host) — skipping" >&2
fi

if grep -Eq '^[[:space:]]*rtl_nic([[:space:]#]|$)' "${_FIRMWARE_LIST}" &&
    [ ! -f "${ROOTFS}/lib/firmware/rtl_nic/rtl8168g-2.fw" ] &&
    [ ! -f "${ROOTFS}/lib/firmware/rtl_nic/rtl8168g-2.fw.zst" ]; then
    echo "FATAL: required Realtek firmware rtl_nic/rtl8168g-2.fw(.zst) is absent from rootfs" >&2
    exit 1
fi

# ── Step D: Strip all binaries ───────────────────────────────────────────────

echo "==> Stripping binaries..."
for bin_path in "${ROOTFS}"/usr/local/bin/*; do
    if [ -s "${bin_path}" ] && file "${bin_path}" | grep -q "ELF"; then
        llvm-strip --strip-all "${bin_path}" 2>/dev/null \
            || strip "${bin_path}" 2>/dev/null \
            || true
    fi
done

# ── Step E: Verify dynamic external binaries have bundled libraries ─────────

echo "==> Verifying binary linkage..."
LINK_FAIL=0
for bin_path in "${ROOTFS}"/usr/local/bin/*; do
    if [ -s "${bin_path}" ] && file "${bin_path}" | grep -q "ELF"; then
        LDD_OUT="$(ldd "${bin_path}" 2>&1 || true)"
        if echo "${LDD_OUT}" | grep -q "not found"; then
            echo "ERROR: ${bin_path} has unresolved shared library dependencies:" >&2
            echo "${LDD_OUT}" >&2
            LINK_FAIL=1
        fi
    fi
done
if [ "${LINK_FAIL}" -eq 1 ]; then
    echo "ERROR: unresolved shared library dependencies. Aborting." >&2
    exit 1
fi

# ── Step F: Build squashfs ───────────────────────────────────────────────────

echo "==> Building squashfs..."
env -u SOURCE_DATE_EPOCH mksquashfs "${ROOTFS}" "${OUTPUT}" \
    -comp xz \
    -Xbcj x86 \
    -b 1048576 \
    -noappend \
    -no-exports \
    -no-progress \
    -all-root \
    -mkfs-time 0 \
    -all-time 0

# Update build-info.json with squashfs hash (also write to external dist).
ROOTFS_SHA256="$(sha256sum "${OUTPUT}" | awk '{print $1}')"
echo "==> rootfs.squashfs SHA256: ${ROOTFS_SHA256}"

# Rewrite build-info with real hash (this won't change squashfs content —
# the copy inside squashfs has a placeholder, the dist/ copy has the real hash).
mkdir -p "$(dirname "${OUTPUT}")/../dist"
cat > "${BUILD_DIR}/build-info.json" << BIEOF
{
  "version": "${CARGO_VERSION}",
  "git_sha": "${GIT_SHA}",
  "build_date": "${BUILD_DATE}",
  "kernel_version": "${KERNEL_VERSION}",
  "rust_version": "${RUST_VERSION}",
  "target": "${RUST_TARGET}",
  "rootfs_sha256": "${ROOTFS_SHA256}",
  "verity_roothash": "computed-after-verity-setup"
}
BIEOF

echo "==> Rootfs complete: ${OUTPUT} ($(du -h "${OUTPUT}" | awk '{print $1}'))"
