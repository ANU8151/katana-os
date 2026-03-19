#!/bin/sh
# IronKata OS — Hybrid ISO image (BIOS + EFI) for testing
#
# Usage:
#   ./iso.sh <workspace_root> <rust_target> <build_dir> <output_dir> [kernel_path]
#
# Outputs:
#   <output_dir>/ironkata.iso    — hybrid ISO (dd to USB or boot in QEMU/VirtualBox)
#
# Requirements:
#   - xorriso   (apt install xorriso)
#   - mtools    (apt install mtools)
#   - grub-pc-bin, grub-efi-amd64-bin
#   - busybox-static (for initrd network setup)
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
ISO_INITRD_DIR="${BUILD_DIR}/iso-initrd"
ISO_OUT="${OUTPUT_DIR}/ironkata.iso"

echo "==> Building IronKata ISO..."

# Kata runtime log level: debug for dev-iso, warn for production.
KATA_LOG_LEVEL="warn"
KATA_ENABLE_DEBUG="false"
if [ "${IK_DEV_ISO:-0}" = "1" ]; then
    KATA_LOG_LEVEL="debug"
    KATA_ENABLE_DEBUG="true"
fi

mkdir -p "${ISO_ROOT}" "${ISO_INITRD_DIR}"

# ── Step A: Locate kernel ─────────────────────────────────────────────────────

if [ -z "${KERNEL}" ]; then
    if [ -f "${BUILD_DIR}/vmlinuz" ]; then
        KERNEL="${BUILD_DIR}/vmlinuz"
    elif [ -f "/tmp/ironkata-vmlinuz" ]; then
        KERNEL="/tmp/ironkata-vmlinuz"
    else
        # Fall back to the running host kernel (for dev/test only).
        HOST_KERNEL="/boot/vmlinuz-$(uname -r)"
        if [ -f "${HOST_KERNEL}" ]; then
            echo "WARN: Using host kernel ${HOST_KERNEL} for testing" >&2
            # /boot/vmlinuz is root-readable only; try passwordless sudo copy.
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

# ── Step C: Build initrd ──────────────────────────────────────────────────────
#
# The ISO initrd IS the complete IronKata filesystem (no separate squashfs
# mount needed for testing). Structure mirrors the production rootfs but is
# packed as cpio.gz so the kernel loads it as ramfs.

echo "==> Building initrd..."

rm -rf "${ISO_INITRD_DIR}"
mkdir -p \
    "${ISO_INITRD_DIR}/bin" \
    "${ISO_INITRD_DIR}/usr/local/bin" \
    "${ISO_INITRD_DIR}/etc/ironkata" \
    "${ISO_INITRD_DIR}/var/lib/ironkata/tenants" \
    "${ISO_INITRD_DIR}/var/lib/ironkata/pki" \
    "${ISO_INITRD_DIR}/var/lib/ironkata/kata-rootfs" \
    "${ISO_INITRD_DIR}/var/lib/containerd" \
    "${ISO_INITRD_DIR}/run/kata-containers" \
    "${ISO_INITRD_DIR}/run/containerd" \
    "${ISO_INITRD_DIR}/proc" \
    "${ISO_INITRD_DIR}/sys" \
    "${ISO_INITRD_DIR}/dev" \
    "${ISO_INITRD_DIR}/run" \
    "${ISO_INITRD_DIR}/tmp"
chmod 1777 "${ISO_INITRD_DIR}/tmp"

# IronKata binaries (the three service daemons that PID 1 supervises).
for bin in ironkata-init ironkata-api ironkata-gateway; do
    cp "${CARGO_RELEASE}/${bin}" "${ISO_INITRD_DIR}/usr/local/bin/${bin}"
done
# Optional extras (present when built).
for bin in ikata; do
    if [ -f "${CARGO_RELEASE}/${bin}" ]; then
        cp "${CARGO_RELEASE}/${bin}" "${ISO_INITRD_DIR}/usr/local/bin/${bin}"
    fi
done

# External binaries from build cache (best-effort).
for ext_bin in containerd virtiofsd; do
    if [ -f "${BUILD_DIR}/external/${ext_bin}" ]; then
        cp "${BUILD_DIR}/external/${ext_bin}" "${ISO_INITRD_DIR}/usr/local/bin/${ext_bin}"
        echo "  bundled: ${ext_bin}"
    else
        echo "  WARN: ${ext_bin} not found in ${BUILD_DIR}/external/ — workload runtime will be unavailable"
    fi
done

# Copy all glibc/shared-library dependencies of containerd into the rootfs.
# Without these, containerd will SIGILL/SIGSEGV immediately on exec.
if [ -f "${ISO_INITRD_DIR}/usr/local/bin/containerd" ]; then
    echo "  Resolving containerd shared library dependencies..."
    ldd "${ISO_INITRD_DIR}/usr/local/bin/containerd" 2>/dev/null \
        | grep -oE '/[^ ]+\.so[^ ]*' \
        | while read -r lib; do
        [ -f "${lib}" ] || continue
        libname="$(basename "${lib}")"
        dest="${ISO_INITRD_DIR}/lib/x86_64-linux-gnu/${libname}"
        if [ ! -f "${dest}" ]; then
            cp "${lib}" "${dest}"
            echo "    dep: ${libname}"
        fi
    done
fi
# virtiofsd is a static Rust binary — no shared lib deps needed.

# runtime-rs shim — extract from kata-static.tar.zst (static-pie, no glibc needed).
KATA_TAR="${BUILD_DIR}/external/kata-static.tar.zst"
if [ -f "${KATA_TAR}" ]; then
    zstdcat "${KATA_TAR}" | tar -xO \
        ./opt/kata/runtime-rs/bin/containerd-shim-kata-v2 \
        > "${ISO_INITRD_DIR}/usr/local/bin/containerd-shim-kata-v2" 2>/dev/null
    chmod 0755 "${ISO_INITRD_DIR}/usr/local/bin/containerd-shim-kata-v2"
    echo "  bundled: containerd-shim-kata-v2 (runtime-rs, static-pie)"
elif [ -f "${BUILD_DIR}/external/containerd-shim-kata-v2" ]; then
    cp "${BUILD_DIR}/external/containerd-shim-kata-v2" "${ISO_INITRD_DIR}/usr/local/bin/containerd-shim-kata-v2"
    echo "  bundled: containerd-shim-kata-v2 (fallback from external/)"
else
    echo "  WARN: containerd-shim-kata-v2 not found — workload runtime will be unavailable"
fi

# Extract ctr from containerd tarball (needed for image pulls).
if [ -f "${BUILD_DIR}/external/containerd.tar.gz" ]; then
    tar -xzf "${BUILD_DIR}/external/containerd.tar.gz" -C "${ISO_INITRD_DIR}/usr/local/bin/" \
        --strip-components=1 bin/ctr 2>/dev/null && echo "  bundled: ctr" \
        || echo "  WARN: ctr not found in containerd.tar.gz"
fi

# Kata guest kernel + initrd (needed by containerd-shim-kata-v2 / Dragonball VMM).
# NOTE: stored under /usr/lib/ NOT /var/lib/ — the STATE partition is mounted at
# /var/lib/ironkata and would hide files placed there before the mount.
mkdir -p "${ISO_INITRD_DIR}/usr/lib/ironkata/kernel" \
         "${ISO_INITRD_DIR}/etc/kata-containers/runtime-rs"
if [ -f "${BUILD_DIR}/external/kata-vmlinux.bin" ]; then
    cp "${BUILD_DIR}/external/kata-vmlinux.bin" "${ISO_INITRD_DIR}/usr/lib/ironkata/kernel/vmlinux.bin"
    echo "  bundled: kata guest kernel ($(du -sh "${BUILD_DIR}/external/kata-vmlinux.bin" | awk '{print $1}'))"
fi
if [ -f "${BUILD_DIR}/external/kata-initrd.img" ]; then
    cp "${BUILD_DIR}/external/kata-initrd.img" "${ISO_INITRD_DIR}/usr/lib/ironkata/kernel/initrd.img"
    echo "  bundled: kata guest initrd ($(du -sh "${BUILD_DIR}/external/kata-initrd.img" | awk '{print $1}'))"
fi

# Kata runtime-rs configuration for Dragonball hypervisor.
# runtime-rs looks for its config at /etc/kata-containers/runtime-rs/configuration.toml
# Structure mirrors upstream configuration-dragonball.toml with local path overrides.
cat > "${ISO_INITRD_DIR}/etc/kata-containers/runtime-rs/configuration.toml" << KATAEOF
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
enable_debug = ${KATA_ENABLE_DEBUG}
log_level = "${KATA_LOG_LEVEL}"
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
enable_debug = ${KATA_ENABLE_DEBUG}
log_level = "${KATA_LOG_LEVEL}"
# dial_timeout_ms: per-attempt vsock connect timeout (10ms = default, fast retry).
# reconnect_timeout_ms: total retry window in ms. Retry count = reconnect/dial.
# With nested KVM, guest boot takes ~20-60s, so use a 3-minute window.
dial_timeout_ms = 1000
reconnect_timeout_ms = 1200000
create_container_timeout = 1800

[runtime]
enable_debug = ${KATA_ENABLE_DEBUG}
log_level = "${KATA_LOG_LEVEL}"
internetworking_model = "none"
name = "virt_container"
hypervisor_name = "dragonball"
agent_name = "kata"
disable_guest_seccomp = true
sandbox_cgroup_only = true
use_passfd_io = true
experimental = []
KATAEOF

# containerd runtime configuration — registers kata-v2 runtime.
mkdir -p "${ISO_INITRD_DIR}/etc/containerd"
cat > "${ISO_INITRD_DIR}/etc/containerd/config.toml" << 'CTDEOF'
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

# busybox for network setup and shell (static binary, no extra deps).
BUSYBOX=""
for candidate in /usr/bin/busybox /bin/busybox; do
    if [ -f "${candidate}" ] && file "${candidate}" | grep -q "statically linked"; then
        BUSYBOX="${candidate}"
        break
    fi
done
if [ -z "${BUSYBOX}" ]; then
    echo "WARN: busybox-static not found — network setup in initrd will be skipped" >&2
else
    cp "${BUSYBOX}" "${ISO_INITRD_DIR}/bin/busybox"
    ln -sf busybox "${ISO_INITRD_DIR}/bin/sh"
    ln -sf busybox "${ISO_INITRD_DIR}/bin/ip"
fi

# TLS CA certificates (for ctr image pulls from Docker Hub / OCI registries).
mkdir -p "${ISO_INITRD_DIR}/etc/ssl/certs"
for ca_bundle in /etc/ssl/certs/ca-certificates.crt /etc/pki/tls/certs/ca-bundle.crt; do
    if [ -f "${ca_bundle}" ]; then
        cp "${ca_bundle}" "${ISO_INITRD_DIR}/etc/ssl/certs/ca-certificates.crt"
        echo "  bundled: CA certificates from ${ca_bundle}"
        break
    fi
done

# DNS configuration (QEMU SLIRP default: 10.0.2.3, fallback to Google DNS).
cat > "${ISO_INITRD_DIR}/etc/resolv.conf" << 'DNSEOF'
nameserver 10.0.2.3
nameserver 8.8.8.8
nameserver 8.8.4.4
DNSEOF

# Basic /etc/hosts.
cat > "${ISO_INITRD_DIR}/etc/hosts" << 'HOSTSEOF'
127.0.0.1 localhost
::1       localhost
HOSTSEOF

# /etc/os-release — standard OS identification (read by containerd, systemd, etc.)
GIT_SHA_EARLY="$(cd "${WORKSPACE_ROOT}" && git rev-parse --short HEAD 2>/dev/null || echo "dev")"
VERSION_EARLY="$(grep '^version' "${WORKSPACE_ROOT}/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/' 2>/dev/null || echo "0.1.0")"
cat > "${ISO_INITRD_DIR}/etc/os-release" << OSEOF
NAME="IronKata OS"
VERSION="${VERSION_EARLY}"
ID=ironkata
VERSION_ID="${VERSION_EARLY}"
PRETTY_NAME="IronKata OS ${VERSION_EARLY} (${GIT_SHA_EARLY})"
BUILD_ID="${GIT_SHA_EARLY}"
VARIANT_ID=production
HOME_URL="https://github.com/ironkata/ironkata"
OSEOF
echo "  /etc/os-release: IronKata OS ${VERSION_EARLY} (${GIT_SHA_EARLY})"

# /etc/passwd and /etc/group — required by containerd and glibc name resolution.
cat > "${ISO_INITRD_DIR}/etc/passwd" << 'PWEOF'
root:x:0:0:root:/root:/bin/sh
nobody:x:65534:65534:nobody:/:/sbin/nologin
PWEOF

cat > "${ISO_INITRD_DIR}/etc/group" << 'GRPEOF'
root:x:0:root
nobody:x:65534:
GRPEOF

cat > "${ISO_INITRD_DIR}/etc/nsswitch.conf" << 'NSSEOF'
passwd:   files
group:    files
shadow:   files
hosts:    files dns
networks: files
NSSEOF
echo "  /etc/passwd, /etc/group, /etc/nsswitch.conf: ok"

# Timezone — UTC for all production nodes.
echo "UTC" > "${ISO_INITRD_DIR}/etc/timezone"
if [ -f "/usr/share/zoneinfo/UTC" ]; then
    mkdir -p "${ISO_INITRD_DIR}/usr/share/zoneinfo"
    cp "/usr/share/zoneinfo/UTC" "${ISO_INITRD_DIR}/usr/share/zoneinfo/UTC"
    ln -sf "/usr/share/zoneinfo/UTC" "${ISO_INITRD_DIR}/etc/localtime"
fi

# Default API config.
cat > "${ISO_INITRD_DIR}/etc/ironkata/api.yaml" << 'APIEOF'
bind_addr: "[::]:50051"
tls_cert_path: /var/lib/ironkata/pki/server.crt
tls_key_path: /var/lib/ironkata/pki/server.key
ca_cert_path: /var/lib/ironkata/pki/ca.crt
allowed_client_cns: []
max_concurrent_streams: 256
APIEOF

# Default gateway config.
cat > "${ISO_INITRD_DIR}/etc/ironkata/gateway.yaml" << 'GWEOF'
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

# IronKata runtime config (runtime-rs paths).
cat > "${ISO_INITRD_DIR}/etc/ironkata/runtime.yaml" << 'RTEOF'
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

# Base nftables firewall rules — loaded by ironkata-gateway/firewall controller.
# Default policy: accept all (operator applies real rules via MachineConfig).
# This file prevents nftables from erroring on first load.
mkdir -p "${ISO_INITRD_DIR}/etc/nftables"
cat > "${ISO_INITRD_DIR}/etc/nftables/base.nft" << 'NFTEOF'
#!/usr/sbin/nft -f
# IronKata base firewall ruleset
# Applied at boot by ironkata-init; refined by MachineConfig firewall settings.

table inet ironkata {
    chain input {
        type filter hook input priority 0; policy accept;
        # Management traffic allowed on all interfaces by default.
        # Restrict via MachineConfig: firewall.allowed_management_cidrs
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

# Kernel modules needed at runtime (vxlan for tenant networking).
# Bundle from the build host's running kernel — must match the ISO boot kernel.
HOST_KVER="$(uname -r)"
KMOD_DIR="${ISO_INITRD_DIR}/lib/modules/${HOST_KVER}"
mkdir -p "${KMOD_DIR}"
KMODS="udp_tunnel ip6_udp_tunnel vxlan kvm kvm_intel kvm_amd"
for mod in ${KMODS}; do
    # Bundle ALL dependencies (not just the last one) via modprobe --show-depends.
    dep_paths="$(modprobe --show-depends "${mod}" 2>/dev/null | grep "^insmod" | awk '{print $2}')"
    if [ -n "${dep_paths}" ]; then
        echo "${dep_paths}" | while read dep_path; do
            if [ -f "${dep_path}" ]; then
                dep_rel="${dep_path#/lib/modules/${HOST_KVER}/}"
                # Strip compression suffix so insmod sees plain .ko (busybox insmod
                # calls init_module() which does NOT decompress .ko.zst/.ko.xz).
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

# /init: load modules, configure network, then exec ironkata-init.
if [ -n "${BUSYBOX}" ]; then
    ln -sf busybox "${ISO_INITRD_DIR}/bin/insmod"
    cat > "${ISO_INITRD_DIR}/init" << INITEOF
#!/bin/sh
# Mount essential pseudo-filesystems first so device nodes appear as modules load.
mount -t proc proc /proc 2>/dev/null || true
mount -t sysfs sysfs /sys 2>/dev/null || true
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mkdir -p /dev/pts
mount -t devpts devpts /dev/pts 2>/dev/null || true
# Load kernel modules (devtmpfs now mounted → device nodes auto-created).
KVER=\$(uname -r)
# Show VMX flag in guest CPU before loading KVM modules.
VMX_COUNT=\$(grep -c "vmx" /proc/cpuinfo 2>/dev/null || echo 0)
echo "ironkata-init: guest VMX CPUs: \${VMX_COUNT}" >/dev/console 2>/dev/null || true
# Show initial /proc/modules (before we load anything).
echo "=INITIAL MODULES=" >/dev/console 2>/dev/null || true
grep -c "" /proc/modules 2>/dev/null >/dev/console 2>/dev/null; true
grep "^kvm\|^virt" /proc/modules 2>/dev/null >/dev/console 2>/dev/null; true
echo "=SYS MODULE KVM=" >/dev/console 2>/dev/null || true
ls /sys/module/ 2>/dev/null | grep kvm >/dev/console 2>/dev/null; true
for mod in udp_tunnel ip6_udp_tunnel vxlan irqbypass; do
    find /lib/modules/\${KVER} -name "\${mod}.ko" | while read p; do
        insmod "\$p" 2>/tmp/insmod-\${mod}.err
        rc=\$?
        errmsg="\$(cat /tmp/insmod-\${mod}.err 2>/dev/null)"
        if [ \$rc -eq 0 ]; then
            echo "ironkata-init: insmod \${mod}: ok [\${errmsg}]" >/dev/console 2>/dev/null || true
        else
            echo "ironkata-init: insmod \${mod}: FAILED [\${errmsg}]" >/dev/console 2>/dev/null || true
        fi
    done
done
# Load kvm.ko first, then check /proc/misc, then kvm-intel.
find /lib/modules/\${KVER} -name "kvm.ko" | while read p; do
    insmod "\$p" 2>/tmp/insmod-kvm.err
    rc=\$?
    errmsg="\$(cat /tmp/insmod-kvm.err 2>/dev/null)"
    echo "ironkata-init: insmod kvm: rc=\${rc} [\${errmsg}]" >/dev/console 2>/dev/null || true
done
echo "ironkata-init: /proc/misc after kvm.ko:" >/dev/console 2>/dev/null || true
grep -E "kvm|misc" /proc/misc 2>/dev/null >/dev/console 2>/dev/null; true
echo "ironkata-init: /sys/module/kvm exists: \$(ls /sys/module/kvm 2>/dev/null | head -3 || echo NOT_FOUND)" >/dev/console 2>/dev/null || true
echo "ironkata-init: /proc/modules kvm lines:" >/dev/console 2>/dev/null || true
grep "^kvm" /proc/modules 2>/dev/null >/dev/console 2>/dev/null; true
# Load kvm-intel.ko.
find /lib/modules/\${KVER} -name "kvm-intel.ko" | while read p; do
    insmod "\$p" 2>/tmp/insmod-kvm-intel.err
    rc=\$?
    errmsg="\$(cat /tmp/insmod-kvm-intel.err 2>/dev/null)"
    echo "ironkata-init: insmod kvm-intel: rc=\${rc} [\${errmsg}]" >/dev/console 2>/dev/null || true
done
sleep 2
echo "ironkata-init: /proc/misc after kvm-intel.ko:" >/dev/console 2>/dev/null || true
cat /proc/misc 2>/dev/null >/dev/console 2>/dev/null; true
echo "ironkata-init: kvm in /proc/modules after kvm-intel:" >/dev/console 2>/dev/null || true
grep '^kvm' /proc/modules 2>/dev/null >/dev/console 2>/dev/null; true
# Load kvm-amd.ko (expected to fail on Intel).
find /lib/modules/\${KVER} -name "kvm-amd.ko" | while read p; do
    insmod "\$p" 2>/tmp/insmod-kvm-amd.err
    rc=\$?
    errmsg="\$(cat /tmp/insmod-kvm-amd.err 2>/dev/null)"
    echo "ironkata-init: insmod kvm-amd: rc=\${rc} [\${errmsg}]" >/dev/console 2>/dev/null || true
done
if [ -c /dev/kvm ]; then
    echo "ironkata-init: /dev/kvm present (KVM ready)" >/dev/console 2>/dev/null || true
else
    echo "ironkata-init: /dev/kvm NOT FOUND — trying mknod fallback" >/dev/console 2>/dev/null || true
    mknod /dev/kvm c 10 232 2>/dev/null && \
        echo "ironkata-init: /dev/kvm created via mknod" >/dev/console 2>/dev/null || \
        echo "ironkata-init: mknod /dev/kvm also failed" >/dev/console 2>/dev/null || true
fi
# Bring up loopback (required for any service binding to 127.0.0.1).
/bin/ip link set lo up 2>/dev/null || true
# Configure the first ethernet interface for QEMU NAT.
/bin/ip link set eth0 up 2>/dev/null || true
/bin/ip addr add 10.0.2.15/24 dev eth0 2>/dev/null || true
/bin/ip route add default via 10.0.2.2 2>/dev/null || true
exec /usr/local/bin/ironkata-init
INITEOF
    chmod +x "${ISO_INITRD_DIR}/init"
else
    ln -sf /usr/local/bin/ironkata-init "${ISO_INITRD_DIR}/init"
fi

# Bundle glibc dynamic linker + libc for dynamically-linked external binaries
# (containerd is a glibc PIE executable; containerd-shim-kata-v2 is now runtime-rs static-pie).
GLIBC_INTERP="/lib64/ld-linux-x86-64.so.2"
GLIBC_LIBC="/lib/x86_64-linux-gnu/libc.so.6"
if [ -f "${GLIBC_INTERP}" ] && [ -f "${GLIBC_LIBC}" ]; then
    mkdir -p "${ISO_INITRD_DIR}/lib64" \
             "${ISO_INITRD_DIR}/lib/x86_64-linux-gnu"
    cp "${GLIBC_INTERP}" "${ISO_INITRD_DIR}/lib64/"
    cp "${GLIBC_LIBC}"   "${ISO_INITRD_DIR}/lib/x86_64-linux-gnu/"
    echo "  bundled: glibc dynamic linker + libc (for containerd/shim)"
else
    echo "  WARN: glibc not found — containerd/shim will fail to exec" >&2
fi

# nftables — kernel firewall management for production deployments.
for nft_candidate in /usr/sbin/nft /sbin/nft /usr/bin/nft; do
    if [ -f "${nft_candidate}" ]; then
        mkdir -p "${ISO_INITRD_DIR}/usr/sbin"
        cp "${nft_candidate}" "${ISO_INITRD_DIR}/usr/sbin/nft"
        chmod 0755 "${ISO_INITRD_DIR}/usr/sbin/nft"
        # Copy shared lib dependencies of nft.
        ldd "${nft_candidate}" 2>/dev/null | grep -oE '/[^ ]+\.so[^ ]*' | while read -r lib; do
            [ -f "${lib}" ] || continue
            dest="${ISO_INITRD_DIR}/lib/x86_64-linux-gnu/$(basename "${lib}")"
            [ -f "${dest}" ] || cp "${lib}" "${dest}"
        done
        echo "  bundled: nft (nftables firewall)"
        break
    fi
done

# grub-editenv — needed by ironkata-bootloader for A/B slot management at runtime.
# Without this binary in the rootfs, set_next_slot() and commit_slot() silently fail.
GRUB_EDITENV_BIN=""
for candidate in \
    "${BUILD_DIR}/external/grub-editenv" \
    "$(command -v grub-editenv 2>/dev/null || true)"; do
    [ -n "${candidate}" ] && [ -x "${candidate}" ] && GRUB_EDITENV_BIN="${candidate}" && break
done
if [ -z "${GRUB_EDITENV_BIN}" ]; then
    # Download grub-common deb on demand and extract grub-editenv from it.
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
        # Cache for future builds.
        [ -f "${GRUB_EDITENV_BIN}" ] && cp "${GRUB_EDITENV_BIN}" "${BUILD_DIR}/external/grub-editenv" 2>/dev/null || true
    fi
fi
if [ -n "${GRUB_EDITENV_BIN}" ] && [ -f "${GRUB_EDITENV_BIN}" ]; then
    mkdir -p "${ISO_INITRD_DIR}/usr/bin"
    cp "${GRUB_EDITENV_BIN}" "${ISO_INITRD_DIR}/usr/bin/grub-editenv"
    chmod 0755 "${ISO_INITRD_DIR}/usr/bin/grub-editenv"
    # Copy shared lib dependencies.
    ldd "${GRUB_EDITENV_BIN}" 2>/dev/null | grep -oE '/[^ ]+\.so[^ ]*' | while read -r lib; do
        [ -f "${lib}" ] || continue
        dest="${ISO_INITRD_DIR}/lib/x86_64-linux-gnu/$(basename "${lib}")"
        [ -f "${dest}" ] || cp "${lib}" "${dest}"
    done
    echo "  bundled: grub-editenv (A/B slot management)"
else
    echo "  WARN: grub-editenv not found — A/B slot management will fail at runtime" >&2
    echo "        (install: apt install grub-common)" >&2
fi

# Strip all ELF binaries to reduce initrd size.
echo "==> Stripping initrd binaries..."
for f in "${ISO_INITRD_DIR}/usr/local/bin"/*; do
    if [ -s "${f}" ] && file "${f}" | grep -q "ELF"; then
        llvm-strip --strip-all "${f}" 2>/dev/null \
            || strip "${f}" 2>/dev/null \
            || true
    fi
done

# Pack initrd as cpio.gz.
INITRD="${BUILD_DIR}/ironkata.initrd"
echo "==> Packing initrd..."
( cd "${ISO_INITRD_DIR}" && find . | cpio -o -H newc --quiet | gzip -9 > "${INITRD}" )
echo "==> Initrd size: $(du -sh "${INITRD}" | awk '{print $1}')"

# ── Step D: Assemble ISO root ────────────────────────────────────────────────

mkdir -p "${ISO_ROOT}/boot/grub"

cp "${KERNEL}" "${ISO_ROOT}/boot/vmlinuz"
cp "${INITRD}"  "${ISO_ROOT}/boot/ironkata.initrd"

# GRUB config.
GIT_SHA="$(cd "${WORKSPACE_ROOT}" && git rev-parse --short HEAD 2>/dev/null || echo "dev")"
VERSION="$(grep '^version' "${WORKSPACE_ROOT}/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/' 2>/dev/null || echo "0.1.0")"

cat > "${ISO_ROOT}/boot/grub/grub.cfg" << GRUBCFG
# IronKata ${VERSION} (${GIT_SHA}) — GRUB boot menu
serial --speed=115200 --unit=0 --word=8 --parity=no --stop=1
terminal_input  serial console
terminal_output serial console

set default=2
set timeout=0

menuentry "IronKata ${VERSION} (${GIT_SHA})" {
    linux  /boot/vmlinuz console=tty0 console=ttyS0,115200 init=/init panic=10 loglevel=7 IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata ironkata.state=/dev/vda
    initrd /boot/ironkata.initrd
}

menuentry "IronKata — debug console (verbose)" {
    linux  /boot/vmlinuz console=tty0 console=ttyS0,115200 init=/init panic=60 IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata ironkata.state=/dev/vda
    initrd /boot/ironkata.initrd
}

menuentry "IronKata — DEV MODE (no mTLS, plain gRPC)" {
    linux  /boot/vmlinuz console=tty0 console=ttyS0,115200 init=/init panic=60 loglevel=7 IRONKATA_CGROUP_DIR=/sys/fs/cgroup/ironkata ironkata.state=/dev/vda ironkata.dev=1
    initrd /boot/ironkata.initrd
}
GRUBCFG

# ── Step E: Build ISO with grub-mkrescue ─────────────────────────────────────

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
echo "    Size   : ${ISO_SIZE}"
echo "    SHA256 : ${ISO_SHA256}"
echo ""
echo "==> Test with QEMU (ephemeral — data lost on reboot):"
echo "    qemu-system-x86_64 -m 1G -smp 2 -cdrom ${ISO_OUT} \\"
echo "      -netdev 'user,id=net0,hostfwd=tcp::15054-:50051' \\"
echo "      -device virtio-net-pci,netdev=net0 \\"
echo "      -nographic -no-reboot"
echo ""
echo "==> Test with QEMU + persistent STATE disk:"
echo "    # First time: create the STATE disk"
echo "    make -C build state-disk"
echo "    # Then boot with both disks"
echo "    qemu-system-x86_64 -m 1G -smp 2 -cdrom ${ISO_OUT} \\"
echo "      -drive file=dist/state.img,if=virtio,format=raw \\"
echo "      -netdev 'user,id=net0,hostfwd=tcp::15054-:50051' \\"
echo "      -device virtio-net-pci,netdev=net0 \\"
echo "      -nographic -no-reboot"
echo ""
echo "==> Write to USB:"
echo "    sudo dd if=${ISO_OUT} of=/dev/sdX bs=4M status=progress && sync"
