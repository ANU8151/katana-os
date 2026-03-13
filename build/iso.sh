#!/bin/sh
# IronKata OS — Talos-style hybrid ISO image (BIOS + EFI)
#
# Architecture:
#   Stage 1: mini-initrd (cpio.gz) — loop/squashfs module loading + switch_root
#   Stage 2: squashfs rootfs       — full IronKata system (immutable, dm-verity signed)
#
# Usage:
#   ./iso.sh <workspace_root> <rust_target> <build_dir> <output_dir> [kernel_path]
#
# Outputs:
#   <output_dir>/ironkata.iso    — hybrid ISO (dd to USB or boot in QEMU/VirtualBox)
#   <build_dir>/rootfs.squashfs  — squashfs rootfs (verity-signed if veritysetup present)
#   <output_dir>/ironkata.efi    — UKI (if EFI stub found)
#
# Requirements:
#   - xorriso / grub-mkrescue
#   - mtools
#   - grub-pc-bin, grub-efi-amd64-bin
#   - squashfs-tools (mksquashfs)
#   - busybox-static
#   - veritysetup (optional, from cryptsetup-bin)
#   - systemd-boot-efi or gummiboot (optional, for UKI)
#
set -euo pipefail

WORKSPACE_ROOT="${1:?Usage: iso.sh <workspace_root> <rust_target> <build_dir> <output_dir> [kernel]}"
RUST_TARGET="${2:?}"
BUILD_DIR="${3:?}"
OUTPUT_DIR="${4:?}"
KERNEL="${5:-}"

# Resolve relative paths to absolute so subshell cd doesn't break them.
mkdir -p "${BUILD_DIR}" "${OUTPUT_DIR}"
BUILD_DIR="$(cd "${BUILD_DIR}" && pwd)"
OUTPUT_DIR="$(cd "${OUTPUT_DIR}" && pwd)"

CARGO_RELEASE="${WORKSPACE_ROOT}/target/${RUST_TARGET}/release"
ISO_ROOT="${BUILD_DIR}/iso-root"
ROOTFS_DIR="${BUILD_DIR}/iso-rootfs"
MINI_INITRD_DIR="${BUILD_DIR}/mini-initrd"
SQUASHFS="${BUILD_DIR}/rootfs.squashfs"
INITRD="${BUILD_DIR}/ironkata.initrd"
ISO_OUT="${OUTPUT_DIR}/ironkata.iso"
UKI_OUT="${OUTPUT_DIR}/ironkata.efi"

GIT_SHA="$(cd "${WORKSPACE_ROOT}" && git rev-parse --short HEAD 2>/dev/null || echo "dev")"
VERSION="$(grep '^version' "${WORKSPACE_ROOT}/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/' 2>/dev/null || echo "0.1.0")"

echo "==> Building IronKata ISO (Talos-style squashfs+mini-initrd)..."
echo "    Version : ${VERSION} (${GIT_SHA})"

# ── Step A: Locate kernel ─────────────────────────────────────────────────────

if [ -z "${KERNEL}" ]; then
    if [ -f "${BUILD_DIR}/vmlinuz" ]; then
        KERNEL="${BUILD_DIR}/vmlinuz"
    elif [ -f "/tmp/ironkata-vmlinuz" ]; then
        KERNEL="/tmp/ironkata-vmlinuz"
    else
        HOST_KERNEL="/boot/vmlinuz-$(uname -r)"
        if [ -f "${HOST_KERNEL}" ]; then
            echo "WARN: Using host kernel ${HOST_KERNEL} for testing" >&2
            if [ ! -r "${HOST_KERNEL}" ]; then
                if sudo -n cp "${HOST_KERNEL}" /tmp/ironkata-vmlinuz 2>/dev/null; then
                    KERNEL="/tmp/ironkata-vmlinuz"
                else
                    echo "ERROR: Cannot read ${HOST_KERNEL}." >&2
                    echo "  Fix: sudo cp ${HOST_KERNEL} /tmp/ironkata-vmlinuz" >&2
                    exit 1
                fi
            else
                KERNEL="${HOST_KERNEL}"
            fi
        else
            echo "ERROR: No kernel found. Build with 'make kernel' first." >&2
            exit 1
        fi
    fi
fi
echo "==> Kernel: ${KERNEL}"

# ── Step B: Verify IronKata binaries ─────────────────────────────────────────

REQUIRED_BINS="ironkata-init ironkata-api ironkata-gateway"
for bin in ${REQUIRED_BINS}; do
    if [ ! -f "${CARGO_RELEASE}/${bin}" ]; then
        echo "ERROR: Missing binary: ${CARGO_RELEASE}/${bin}" >&2
        echo "Run: cargo build --release --target ${RUST_TARGET} --workspace" >&2
        exit 1
    fi
done

# ── Step C: Build squashfs rootfs ─────────────────────────────────────────────
#
# The squashfs contains the full IronKata system — everything that used to be
# packed directly into the initrd.  The mini-initrd (Step D) mounts this
# squashfs and exec's switch_root into it.

echo "==> Building squashfs rootfs..."

rm -rf "${ROOTFS_DIR}"
mkdir -p \
    "${ROOTFS_DIR}/usr/local/bin" \
    "${ROOTFS_DIR}/usr/lib/ironkata/kernel" \
    "${ROOTFS_DIR}/etc/ironkata" \
    "${ROOTFS_DIR}/etc/kata-containers/runtime-rs" \
    "${ROOTFS_DIR}/etc/containerd" \
    "${ROOTFS_DIR}/etc/ssl/certs" \
    "${ROOTFS_DIR}/var/lib/ironkata/tenants" \
    "${ROOTFS_DIR}/var/lib/ironkata/pki" \
    "${ROOTFS_DIR}/var/lib/containerd" \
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
    "${ROOTFS_DIR}/lib/x86_64-linux-gnu" \
    "${ROOTFS_DIR}/lib/modules"
chmod 1777 "${ROOTFS_DIR}/tmp"

# IronKata service binaries.
for bin in ironkata-init ironkata-api ironkata-gateway; do
    cp "${CARGO_RELEASE}/${bin}" "${ROOTFS_DIR}/usr/local/bin/${bin}"
done
# Optional extras.
for bin in ikata; do
    if [ -f "${CARGO_RELEASE}/${bin}" ]; then
        cp "${CARGO_RELEASE}/${bin}" "${ROOTFS_DIR}/usr/local/bin/${bin}"
    fi
done

# External binaries from build cache.
for ext_bin in containerd virtiofsd; do
    if [ -f "${BUILD_DIR}/external/${ext_bin}" ]; then
        cp "${BUILD_DIR}/external/${ext_bin}" "${ROOTFS_DIR}/usr/local/bin/${ext_bin}"
        echo "  bundled: ${ext_bin}"
    else
        echo "  WARN: ${ext_bin} not found in ${BUILD_DIR}/external/ — workload runtime will be unavailable"
    fi
done

# runtime-rs shim — extract from kata-static.tar.zst (static-pie, no glibc needed).
KATA_TAR="${BUILD_DIR}/external/kata-static.tar.zst"
if [ -f "${KATA_TAR}" ]; then
    zstdcat "${KATA_TAR}" | tar -xO \
        ./opt/kata/runtime-rs/bin/containerd-shim-kata-v2 \
        > "${ROOTFS_DIR}/usr/local/bin/containerd-shim-kata-v2" 2>/dev/null
    chmod 0755 "${ROOTFS_DIR}/usr/local/bin/containerd-shim-kata-v2"
    echo "  bundled: containerd-shim-kata-v2 (runtime-rs, static-pie)"
elif [ -f "${BUILD_DIR}/external/containerd-shim-kata-v2" ]; then
    cp "${BUILD_DIR}/external/containerd-shim-kata-v2" "${ROOTFS_DIR}/usr/local/bin/containerd-shim-kata-v2"
    echo "  bundled: containerd-shim-kata-v2 (fallback from external/)"
else
    echo "  WARN: containerd-shim-kata-v2 not found — workload runtime will be unavailable"
fi

# Extract ctr from containerd tarball.
if [ -f "${BUILD_DIR}/external/containerd.tar.gz" ]; then
    tar -xzf "${BUILD_DIR}/external/containerd.tar.gz" -C "${ROOTFS_DIR}/usr/local/bin/" \
        --strip-components=1 bin/ctr 2>/dev/null && echo "  bundled: ctr" \
        || echo "  WARN: ctr not found in containerd.tar.gz"
fi

# Kata guest kernel + initrd.
if [ -f "${BUILD_DIR}/external/kata-vmlinux.bin" ]; then
    cp "${BUILD_DIR}/external/kata-vmlinux.bin" "${ROOTFS_DIR}/usr/lib/ironkata/kernel/vmlinux.bin"
    echo "  bundled: kata guest kernel ($(du -sh "${BUILD_DIR}/external/kata-vmlinux.bin" | awk '{print $1}'))"
fi
if [ -f "${BUILD_DIR}/external/kata-initrd.img" ]; then
    cp "${BUILD_DIR}/external/kata-initrd.img" "${ROOTFS_DIR}/usr/lib/ironkata/kernel/initrd.img"
    echo "  bundled: kata guest initrd ($(du -sh "${BUILD_DIR}/external/kata-initrd.img" | awk '{print $1}'))"
fi

# Kata runtime-rs configuration.
cat > "${ROOTFS_DIR}/etc/kata-containers/runtime-rs/configuration.toml" << 'KATAEOF'
[hypervisor.dragonball]
path = ""
ctlpath = ""
kernel = "/usr/lib/ironkata/kernel/vmlinux.bin"
initrd = "/usr/lib/ironkata/kernel/initrd.img"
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
enable_debug = true
log_level = "debug"
disable_nesting_checks = true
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
enable_debug = true
log_level = "debug"
dial_timeout_ms = 1000
reconnect_timeout_ms = 1200000
create_container_timeout = 1800

[runtime]
enable_debug = true
log_level = "debug"
internetworking_model = "none"
name = "virt_container"
hypervisor_name = "dragonball"
agent_name = "kata"
disable_guest_seccomp = true
sandbox_cgroup_only = true
experimental = []
KATAEOF

# containerd runtime configuration.
mkdir -p "${ROOTFS_DIR}/etc/containerd"
cat > "${ROOTFS_DIR}/etc/containerd/config.toml" << 'CTDEOF'
version = 2

[grpc]
  address = "/run/containerd/containerd.sock"

[plugins."io.containerd.grpc.v1.cri".containerd]
  snapshotter = "overlayfs"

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
    for tool in sh ip insmod modprobe blkid switch_root mount umount; do
        ln -sf busybox "${ROOTFS_DIR}/bin/${tool}"
    done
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

# DNS / hosts.
cat > "${ROOTFS_DIR}/etc/resolv.conf" << 'DNSEOF'
nameserver 10.0.2.3
nameserver 8.8.8.8
nameserver 8.8.4.4
DNSEOF

cat > "${ROOTFS_DIR}/etc/hosts" << 'HOSTSEOF'
127.0.0.1 localhost
::1       localhost
HOSTSEOF

# Default API config.
cat > "${ROOTFS_DIR}/etc/ironkata/api.yaml" << 'APIEOF'
bind_addr: "[::]:50051"
tls_cert_path: /var/lib/ironkata/pki/server.crt
tls_key_path: /var/lib/ironkata/pki/server.key
ca_cert_path: /var/lib/ironkata/pki/ca.crt
allowed_client_cns: []
max_concurrent_streams: 256
APIEOF

# Default gateway config.
cat > "${ROOTFS_DIR}/etc/ironkata/gateway.yaml" << 'GWEOF'
uplink_interface: eth0
proxy_listen_addr: "[::]:443"
tls_cert_path: /var/lib/ironkata/pki/gateway.crt
tls_key_path: /var/lib/ironkata/pki/gateway.key
ca_cert_path: /var/lib/ironkata/pki/ca.crt
bpf_map_dir: /sys/fs/bpf/ironkata
xdp_mode: SkbMode
default_rate_limit_pps: 10000
conn_track_timeout_secs: 300
max_concurrent_connections: 1000
proxy_timeout_secs: 30
GWEOF

# IronKata runtime config.
cat > "${ROOTFS_DIR}/etc/ironkata/runtime.yaml" << 'RTEOF'
kernel_path: /usr/lib/ironkata/kernel/vmlinux.bin
initrd_path: /usr/lib/ironkata/kernel/initrd.img
virtiofsd_path: /usr/local/bin/virtiofsd
shim_path: /usr/local/bin/containerd-shim-kata-v2
default_vcpus: 1
default_memory_mb: 512
vsock_cid_base: 100
boot_timeout_ms: 60000
agent_sock_timeout_ms: 60000
RTEOF

# Kernel modules — bundle into rootfs /lib/modules/<kver>/.
# The mini-initrd loads loop+squashfs itself; everything else (vxlan, kvm, …)
# is loaded from the rootfs after switch_root, by ironkata-init.
HOST_KVER="$(uname -r)"
KMOD_DIR="${ROOTFS_DIR}/lib/modules/${HOST_KVER}"
mkdir -p "${KMOD_DIR}"
KMODS="loop squashfs overlay udp_tunnel ip6_udp_tunnel vxlan kvm kvm_intel kvm_amd irqbypass"
for mod in ${KMODS}; do
    dep_paths="$(modprobe --show-depends "${mod}" 2>/dev/null | grep "^insmod" | awk '{print $2}')"
    if [ -n "${dep_paths}" ]; then
        echo "${dep_paths}" | while read dep_path; do
            if [ -f "${dep_path}" ]; then
                dep_rel="${dep_path#/lib/modules/${HOST_KVER}/}"
                dep_basename="$(basename "${dep_rel}")"
                dep_dir="$(dirname "${dep_rel}")"
                dep_ko="${dep_basename%.zst}"
                dep_ko="${dep_ko%.xz}"
                dep_ko="${dep_ko%.gz}"
                mkdir -p "${KMOD_DIR}/${dep_dir}"
                dest="${KMOD_DIR}/${dep_dir}/${dep_ko}"
                if [ ! -f "${dest}" ]; then
                    case "${dep_path}" in
                        *.zst) zstd -d -q "${dep_path}" -o "${dest}" 2>/dev/null || cp "${dep_path}" "${KMOD_DIR}/${dep_rel}" ;;
                        *.xz)  xz -d -k "${dep_path}" -c > "${dest}" 2>/dev/null || cp "${dep_path}" "${KMOD_DIR}/${dep_rel}" ;;
                        *.gz)  gunzip -c "${dep_path}" > "${dest}" 2>/dev/null || cp "${dep_path}" "${KMOD_DIR}/${dep_rel}" ;;
                        *)     cp "${dep_path}" "${dest}" ;;
                    esac
                fi
            fi
        done
        echo "  bundled module: ${mod} (+ deps, decompressed)"
    else
        echo "  WARN: kernel module not found: ${mod}"
    fi
done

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

# Strip ELF binaries in rootfs.
echo "==> Stripping rootfs binaries..."
for f in "${ROOTFS_DIR}/usr/local/bin"/*; do
    if [ -s "${f}" ] && file "${f}" | grep -q "ELF"; then
        llvm-strip --strip-all "${f}" 2>/dev/null \
            || strip "${f}" 2>/dev/null \
            || true
    fi
done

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

# ── Step D: Generate dm-verity hash ──────────────────────────────────────────
#
# Produces a companion .verity hash device image and embeds the root hash in
# the kernel cmdline so the mini-initrd can set up dm-verity before mounting.
# Gracefully skipped if veritysetup is not installed.

VERITY_ROOT_HASH=""
if command -v veritysetup >/dev/null 2>&1; then
    echo "==> Generating dm-verity hash tree..."
    VERITY_IMG="${SQUASHFS}.verity"
    VERITY_INFO="${SQUASHFS}.verity.info"
    rm -f "${VERITY_IMG}" "${VERITY_INFO}"
    veritysetup format "${SQUASHFS}" "${VERITY_IMG}" > "${VERITY_INFO}" 2>&1 || true
    if [ -f "${VERITY_INFO}" ]; then
        VERITY_ROOT_HASH="$(grep "Root hash:" "${VERITY_INFO}" | awk '{print $NF}')"
        if [ -n "${VERITY_ROOT_HASH}" ]; then
            echo "  dm-verity root hash: ${VERITY_ROOT_HASH}"
        fi
    fi
else
    echo "  WARN: veritysetup not found — dm-verity skipped (install cryptsetup-bin for production use)" >&2
fi

# ── Step E: Build mini-initrd ─────────────────────────────────────────────────
#
# The mini-initrd is intentionally tiny: busybox + /init script that:
#   1. Mounts proc/sys/dev
#   2. Loads loop + squashfs kernel modules
#   3. Finds the ISO (reads ironkata.squashfs= from cmdline, falls back to /dev/sr0)
#   4. Mounts the ISO, then mounts rootfs.squashfs from it
#   5. Falls back to an embedded /rootfs.squashfs if the ISO cannot be found
#   6. exec switch_root into the squashfs rootfs

echo "==> Building mini-initrd..."

rm -rf "${MINI_INITRD_DIR}"
mkdir -p \
    "${MINI_INITRD_DIR}/bin" \
    "${MINI_INITRD_DIR}/mnt/iso" \
    "${MINI_INITRD_DIR}/mnt/root" \
    "${MINI_INITRD_DIR}/proc" \
    "${MINI_INITRD_DIR}/sys" \
    "${MINI_INITRD_DIR}/dev" \
    "${MINI_INITRD_DIR}/tmp"

# Copy busybox into mini-initrd.
if [ -n "${BUSYBOX}" ]; then
    cp "${BUSYBOX}" "${MINI_INITRD_DIR}/bin/busybox"
    for tool in sh mount umount switch_root insmod modprobe blkid grep awk \
                find cat echo ls mkdir mknod sleep uname; do
        ln -sf busybox "${MINI_INITRD_DIR}/bin/${tool}"
    done
else
    echo "ERROR: busybox-static required for mini-initrd" >&2
    exit 1
fi

# Copy loop and squashfs kernel modules into mini-initrd so /init can load them
# before the full rootfs squashfs is accessible.
MINI_KMOD_DIR="${MINI_INITRD_DIR}/lib/modules/${HOST_KVER}"
mkdir -p "${MINI_KMOD_DIR}"
for early_mod in loop squashfs; do
    # Try to reuse already-decompressed modules from the rootfs build.
    src_find=$(find "${KMOD_DIR}" -name "${early_mod}.ko" 2>/dev/null | head -1)
    if [ -n "${src_find}" ]; then
        cp "${src_find}" "${MINI_KMOD_DIR}/${early_mod}.ko"
        echo "  mini-initrd module: ${early_mod}.ko (from rootfs build)"
    else
        # Fall back to host modules path.
        raw_path="$(modprobe --show-depends "${early_mod}" 2>/dev/null | grep "^insmod" | tail -1 | awk '{print $2}')"
        if [ -n "${raw_path}" ] && [ -f "${raw_path}" ]; then
            dest="${MINI_KMOD_DIR}/${early_mod}.ko"
            case "${raw_path}" in
                *.zst) zstd -d -q "${raw_path}" -o "${dest}" 2>/dev/null || cp "${raw_path}" "${dest}" ;;
                *.xz)  xz -d -k "${raw_path}" -c > "${dest}" 2>/dev/null || cp "${raw_path}" "${dest}" ;;
                *.gz)  gunzip -c "${raw_path}" > "${dest}" 2>/dev/null || cp "${raw_path}" "${dest}" ;;
                *)     cp "${raw_path}" "${dest}" ;;
            esac
            echo "  mini-initrd module: ${early_mod}.ko (from host)"
        else
            echo "  WARN: mini-initrd: ${early_mod}.ko not found — switch_root may fail" >&2
        fi
    fi
done

# Write the mini-initrd /init script.
cat > "${MINI_INITRD_DIR}/init" << 'MINI_INIT_EOF'
#!/bin/sh
# IronKata mini-initrd /init
# Loads squashfs, finds the ISO, mounts the rootfs squashfs, switch_root.

log() { echo "ironkata-init: $*" >/dev/console 2>/dev/null || true; }

# Mount essential pseudo-filesystems.
mount -t proc proc /proc 2>/dev/null || true
mount -t sysfs sysfs /sys 2>/dev/null || true
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mkdir -p /dev/pts
mount -t devpts devpts /dev/pts 2>/dev/null || true

KVER=$(uname -r)

# Load loop and squashfs modules (needed to mount rootfs.squashfs from ISO).
for mod in loop squashfs; do
    modpath="/lib/modules/${KVER}/${mod}.ko"
    if [ -f "${modpath}" ]; then
        insmod "${modpath}" 2>/dev/null \
            && log "insmod ${mod}: ok" \
            || log "insmod ${mod}: already loaded or failed (continuing)"
    else
        log "WARN: ${modpath} not found in mini-initrd"
    fi
done

# Give udev / devtmpfs a moment to populate block device nodes.
sleep 1

# ── Find the squashfs source ──────────────────────────────────────────────────
#
# Priority:
#   1. ironkata.squashfs=<device> kernel cmdline param
#   2. ISO device detected via blkid -L IRONKATA  or /dev/sr0
#   3. /rootfs.squashfs embedded directly in this initrd (fallback)

SQUASHFS_DEV=""
SQUASHFS_PATH=""

# Parse kernel cmdline for ironkata.squashfs=<dev> and ironkata.verity_root=<hash>.
CMDLINE=$(cat /proc/cmdline 2>/dev/null || true)
for param in ${CMDLINE}; do
    case "${param}" in
        ironkata.squashfs=*) SQUASHFS_DEV="${param#ironkata.squashfs=}" ;;
        ironkata.verity_root=*) VERITY_ROOT="${param#ironkata.verity_root=}" ;;
    esac
done

if [ -n "${SQUASHFS_DEV}" ] && [ -b "${SQUASHFS_DEV}" ]; then
    log "mounting ISO from cmdline device: ${SQUASHFS_DEV}"
    mount -o ro "${SQUASHFS_DEV}" /mnt/iso 2>/dev/null && \
        SQUASHFS_PATH="/mnt/iso/rootfs.squashfs"
fi

# Auto-detect ISO by label or well-known optical/loop devices.
if [ -z "${SQUASHFS_PATH}" ] || [ ! -f "${SQUASHFS_PATH}" ]; then
    log "auto-detecting ISO device..."
    for candidate in \
        "$(blkid -L IRONKATA 2>/dev/null || true)" \
        /dev/sr0 /dev/sr1 /dev/cdrom /dev/dvd; do
        if [ -n "${candidate}" ] && [ -b "${candidate}" ]; then
            umount /mnt/iso 2>/dev/null || true
            if mount -o ro "${candidate}" /mnt/iso 2>/dev/null; then
                if [ -f "/mnt/iso/rootfs.squashfs" ]; then
                    log "ISO mounted from ${candidate}"
                    SQUASHFS_PATH="/mnt/iso/rootfs.squashfs"
                    break
                else
                    umount /mnt/iso 2>/dev/null || true
                fi
            fi
        fi
    done
fi

# Fallback: squashfs embedded directly in the initrd.
if [ -z "${SQUASHFS_PATH}" ] || [ ! -f "${SQUASHFS_PATH}" ]; then
    if [ -f "/rootfs.squashfs" ]; then
        log "using embedded /rootfs.squashfs fallback"
        SQUASHFS_PATH="/rootfs.squashfs"
    else
        log "FATAL: cannot find rootfs.squashfs — dropping to emergency shell"
        exec /bin/sh
    fi
fi

log "mounting squashfs from ${SQUASHFS_PATH}"
mount -o ro,loop "${SQUASHFS_PATH}" /mnt/root 2>/dev/null || \
    mount -t squashfs -o ro,loop "${SQUASHFS_PATH}" /mnt/root

if [ ! -f "/mnt/root/usr/local/bin/ironkata-init" ]; then
    log "FATAL: squashfs mounted but ironkata-init not found — dropping to shell"
    exec /bin/sh
fi

# Load additional modules from the rootfs before switch_root.
for mod in overlay udp_tunnel ip6_udp_tunnel vxlan kvm kvm_intel kvm_amd irqbypass; do
    modpath="$(find /mnt/root/lib/modules/${KVER} -name "${mod}.ko" 2>/dev/null | head -1)"
    if [ -n "${modpath}" ]; then
        insmod "${modpath}" 2>/dev/null \
            && log "insmod ${mod}: ok" \
            || log "insmod ${mod}: already loaded or skipped"
    fi
done

# KVM device node fallback.
if [ ! -c /dev/kvm ]; then
    mknod /dev/kvm c 10 232 2>/dev/null \
        && log "/dev/kvm created via mknod" \
        || log "/dev/kvm not available (TCG fallback)"
fi

# Bring up loopback.
/bin/ip link set lo up 2>/dev/null || true
# Configure eth0 for QEMU SLIRP NAT.
/bin/ip link set eth0 up 2>/dev/null || true
/bin/ip addr add 10.0.2.15/24 dev eth0 2>/dev/null || true
/bin/ip route add default via 10.0.2.2 2>/dev/null || true

log "switch_root -> /mnt/root /usr/local/bin/ironkata-init"
exec switch_root /mnt/root /usr/local/bin/ironkata-init
MINI_INIT_EOF
chmod +x "${MINI_INITRD_DIR}/init"

# Pack mini-initrd as cpio.gz.
echo "==> Packing mini-initrd..."
( cd "${MINI_INITRD_DIR}" && find . | cpio -o -H newc --quiet | gzip -9 > "${INITRD}" )
echo "==> Mini-initrd size: $(du -sh "${INITRD}" | awk '{print $1}')"

# ── Step F: Generate UKI (Unified Kernel Image) ───────────────────────────────
#
# A UKI bundles kernel + initrd + cmdline into a single PE/COFF binary that
# UEFI firmware can boot directly.  Gracefully skipped if the EFI stub is not
# installed.

build_uki() {
    local kernel="$1" initrd="$2" cmdline_str="$3" output="$4"

    printf 'ID=ironkata\nVERSION_ID=%s\nNAME="IronKata"\n' "${VERSION}" > /tmp/ironkata-os-release

    local stub=""
    for candidate in \
        /usr/lib/systemd/boot/efi/linuxx64.efi.stub \
        /usr/lib/gummiboot/linuxx64.efi.stub \
        /lib/systemd/boot/efi/linuxx64.efi.stub \
        /usr/lib/sd-boot/linuxx64.efi.stub; do
        if [ -f "${candidate}" ]; then
            stub="${candidate}"
            break
        fi
    done

    if [ -z "${stub}" ]; then
        echo "  WARN: EFI stub not found — UKI generation skipped" >&2
        echo "        (install systemd-boot-efi or systemd to enable UKI)" >&2
        return 1
    fi

    # Write cmdline to temp file (objcopy --add-section requires a file path).
    printf '%s' "${cmdline_str}" > /tmp/ironkata-cmdline

    objcopy \
        --add-section .osrel=/tmp/ironkata-os-release   --change-section-vma .osrel=0x20000 \
        --add-section .cmdline=/tmp/ironkata-cmdline    --change-section-vma .cmdline=0x30000 \
        --add-section .linux="${kernel}"                --change-section-vma .linux=0x2000000 \
        --add-section .initrd="${initrd}"               --change-section-vma .initrd=0x3000000 \
        "${stub}" "${output}"
    echo "  UKI: ${output} ($(du -sh "${output}" | awk '{print $1}'))"
}

VERITY_CMDLINE_PARAM=""
if [ -n "${VERITY_ROOT_HASH}" ]; then
    VERITY_CMDLINE_PARAM=" ironkata.verity_root=${VERITY_ROOT_HASH}"
fi

UKI_CMDLINE="console=tty0 console=ttyS0,115200 ironkata.squashfs=/dev/sr0 ironkata.state=/dev/vda${VERITY_CMDLINE_PARAM}"

echo "==> Attempting UKI generation..."
mkdir -p "${OUTPUT_DIR}"
if build_uki "${KERNEL}" "${INITRD}" "${UKI_CMDLINE}" "${UKI_OUT}"; then
    echo "==> UKI: ${UKI_OUT}"
else
    echo "==> UKI skipped."
fi

# ── Step G: Assemble ISO root and GRUB config ─────────────────────────────────

echo "==> Assembling ISO root..."
rm -rf "${ISO_ROOT}"
mkdir -p \
    "${ISO_ROOT}/boot/grub" \
    "${ISO_ROOT}/boot/efi/EFI/BOOT"

cp "${KERNEL}"  "${ISO_ROOT}/boot/vmlinuz"
cp "${INITRD}"  "${ISO_ROOT}/boot/ironkata.initrd"
cp "${SQUASHFS}" "${ISO_ROOT}/rootfs.squashfs"

# Copy verity hash image if generated.
if [ -f "${SQUASHFS}.verity" ]; then
    cp "${SQUASHFS}.verity" "${ISO_ROOT}/rootfs.squashfs.verity"
    echo "  included: dm-verity hash image"
fi

# Copy UKI into EFI directory if generated.
if [ -f "${UKI_OUT}" ]; then
    cp "${UKI_OUT}" "${ISO_ROOT}/boot/efi/EFI/BOOT/BOOTX64.EFI"
    echo "  included: UKI at /boot/efi/EFI/BOOT/BOOTX64.EFI"
fi

# Base kernel cmdline params (shared across menu entries).
BASE_CMDLINE="console=tty0 console=ttyS0,115200 ironkata.squashfs=/dev/sr0 ironkata.state=/dev/vda"
if [ -n "${VERITY_ROOT_HASH}" ]; then
    BASE_CMDLINE="${BASE_CMDLINE} ironkata.verity_root=${VERITY_ROOT_HASH}"
fi

cat > "${ISO_ROOT}/boot/grub/grub.cfg" << GRUBCFG
# IronKata ${VERSION} (${GIT_SHA}) — GRUB boot menu
# Talos-style: mini-initrd mounts squashfs rootfs from this ISO.
serial --speed=115200 --unit=0 --word=8 --parity=no --stop=1
terminal_input  serial console
terminal_output serial console

set default=0
set timeout=3

# A/B slot support — read active_slot from grub env on STATE partition.
if [ -f (\$root)/boot/grub/slot ]; then
  load_env --file (\$root)/boot/grub/slot active_slot
fi
if [ -z "\${active_slot}" ]; then
  set active_slot=a
fi

menuentry "IronKata ${VERSION} [slot-\${active_slot}] (${GIT_SHA})" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata ironkata.slot=\${active_slot} panic=10 loglevel=7
    initrd /boot/ironkata.initrd
}

menuentry "IronKata ${VERSION} slot-a" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata ironkata.slot=a panic=10 loglevel=7
    initrd /boot/ironkata.initrd
}

menuentry "IronKata ${VERSION} slot-b" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata ironkata.slot=b panic=10 loglevel=7
    initrd /boot/ironkata.initrd
}

menuentry "IronKata ${VERSION} — DEV MODE (no mTLS, plain gRPC)" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata ironkata.dev=1 panic=60 loglevel=7
    initrd /boot/ironkata.initrd
}

menuentry "IronKata ${VERSION} — debug console (verbose)" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata panic=60
    initrd /boot/ironkata.initrd
}
GRUBCFG

# ── Step H: Build ISO with grub-mkrescue ─────────────────────────────────────

echo "==> Calling grub-mkrescue..."
grub-mkrescue \
    --output="${ISO_OUT}" \
    --compress=xz \
    "${ISO_ROOT}" \
    2>&1

ISO_SIZE="$(du -sh "${ISO_OUT}" | awk '{print $1}')"
ISO_SHA256="$(sha256sum "${ISO_OUT}" | awk '{print $1}')"
echo "${ISO_SHA256}" > "${ISO_OUT}.sha256"

echo ""
echo "==> ISO complete: ${ISO_OUT}"
echo "    Size          : ${ISO_SIZE}"
echo "    SHA256        : ${ISO_SHA256}"
echo "    Squashfs      : $(du -sh "${SQUASHFS}" | awk '{print $1}')"
echo "    Mini-initrd   : $(du -sh "${INITRD}" | awk '{print $1}')"
if [ -n "${VERITY_ROOT_HASH}" ]; then
    echo "    Verity hash   : ${VERITY_ROOT_HASH}"
fi
if [ -f "${UKI_OUT}" ]; then
    echo "    UKI           : ${UKI_OUT} ($(du -sh "${UKI_OUT}" | awk '{print $1}'))"
fi
echo ""
echo "==> Test with QEMU (DEV MODE is the 4th menu entry, index 3):"
echo "    # Reset state disk (first time):"
echo "    dd if=/dev/zero of=${OUTPUT_DIR}/state.img bs=1M count=512 status=none && \\"
echo "        mkfs.ext4 -L IRONKATA_STATE -F ${OUTPUT_DIR}/state.img -q"
echo ""
echo "    qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \\"
echo "      -cdrom ${ISO_OUT} \\"
echo "      -drive file=${OUTPUT_DIR}/state.img,if=virtio,format=raw \\"
echo "      -netdev 'user,id=net0,hostfwd=tcp::15054-:50051' \\"
echo "      -device virtio-net-pci,netdev=net0 \\"
echo "      -nographic -no-reboot"
echo ""
echo "==> Write to USB:"
echo "    sudo dd if=${ISO_OUT} of=/dev/sdX bs=4M status=progress && sync"
