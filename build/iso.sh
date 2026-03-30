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
#   - busybox-static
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

echo "==> Building Katana ISO (Talos-style squashfs+mini-initrd)..."
echo "    Version : ${VERSION} (${GIT_SHA})"

# ── Kernel version (must be set before Step A) ────────────────────────────────
#
# KATANA_KERNEL_VER pins the kernel to a specific version for reproducible
# builds (e.g. KATANA_KERNEL_VER=6.8.0-57-generic for Ubuntu 24.04 LTS).
# Defaults to the running kernel so dev builds work out of the box.
if [ -n "${KATANA_KERNEL_VER:-}" ]; then
    HOST_KVER="${KATANA_KERNEL_VER}"
else
    # Resolve linux-image-generic metapackage → actual versioned kernel package.
    # This gives a generic kernel with all common drivers (NIC, NVMe, SATA, USB)
    # that works on real hardware, not just the build machine.
    GENERIC_DEP=$(apt-cache depends linux-image-generic 2>/dev/null \
        | awk '/Depends:/{print $2}' | grep '^linux-image-' | head -1)
    if [ -n "${GENERIC_DEP}" ]; then
        HOST_KVER="${GENERIC_DEP#linux-image-}"
        echo "    Kernel  : ${HOST_KVER} (linux-image-generic)"
    else
        HOST_KVER="$(uname -r)"
        echo "    Kernel  : ${HOST_KVER} (host fallback — linux-image-generic not resolvable)"
    fi
fi

# ── Step A: Locate kernel (prefer pinned deb extract) ────────────────────────
#
# Priority:
#   1. Explicit $5 kernel argument
#   2. _build/external/vmlinuz-${HOST_KVER} (extracted from deb — reproducible)
#   3. _build/vmlinuz (pre-placed production kernel)
#   4. Host /boot/vmlinuz-$(uname -r) (dev fallback, never used in CI)
#
# For priority 2 we download the kernel deb on demand and cache it so
# subsequent builds are instant.  The extracted kernel + its modules are
# self-consistent regardless of what is installed on the build machine.

KERNEL_CACHE="${BUILD_DIR}/external/kernel-${HOST_KVER}"
KERNEL_EXTRACTED="${BUILD_DIR}/external/vmlinuz-${HOST_KVER}"

if [ ! -f "${KERNEL_EXTRACTED}" ]; then
    echo "==> Downloading kernel deb for ${HOST_KVER}..."
    KERNEL_DEB="${BUILD_DIR}/external/linux-image-${HOST_KVER}.deb"
    if [ ! -f "${KERNEL_DEB}" ]; then
        mkdir -p "${BUILD_DIR}/external"
        # apt-get download always writes to CWD — cd into external/ first.
        ( cd "${BUILD_DIR}/external" && \
          for pkg in "linux-image-${HOST_KVER}" "linux-image-unsigned-${HOST_KVER}"; do
              if apt-get download "${pkg}" 2>/dev/null; then
                  found_deb="$(find . -maxdepth 1 -name "linux-image*.deb" 2>/dev/null | head -1)"
                  if [ -n "${found_deb}" ]; then
                      mv "${found_deb}" "$(basename "${KERNEL_DEB}")"
                      break
                  fi
              fi
          done
        )
    fi
    if [ -f "${KERNEL_DEB}" ]; then
        rm -rf "${KERNEL_CACHE}"; mkdir -p "${KERNEL_CACHE}"
        dpkg-deb -x "${KERNEL_DEB}" "${KERNEL_CACHE}"
        for vpath in \
            "${KERNEL_CACHE}/boot/vmlinuz-${HOST_KVER}" \
            "${KERNEL_CACHE}/boot/vmlinux-${HOST_KVER}"; do
            if [ -f "${vpath}" ]; then
                cp "${vpath}" "${KERNEL_EXTRACTED}"
                echo "  extracted: vmlinuz-${HOST_KVER} ($(du -sh "${KERNEL_EXTRACTED}" | awk '{print $1}'))"
                break
            fi
        done
        # Build module dependency database so modprobe -b works.
        if [ -d "${KERNEL_CACHE}/lib/modules/${HOST_KVER}" ]; then
            depmod -b "${KERNEL_CACHE}" "${HOST_KVER}" 2>/dev/null \
                && echo "  depmod: module dependencies built for ${HOST_KVER}" \
                || echo "  WARN: depmod failed — falling back to host module paths" >&2
        fi
    else
        echo "  WARN: kernel deb not found for ${HOST_KVER} — falling back to host kernel" >&2
    fi
fi

# Download linux-modules-extra for broader hardware driver coverage
# (NVMe, less common NICs, USB storage, etc.).
MODULES_EXTRA_DEB_GLOB="${BUILD_DIR}/external/linux-modules-extra-${HOST_KVER}_"*.deb
if ! ls ${MODULES_EXTRA_DEB_GLOB} 2>/dev/null | head -1 | grep -q .; then
    echo "==> Downloading linux-modules-extra-${HOST_KVER}..."
    ( cd "${BUILD_DIR}/external" && \
      apt-get download "linux-modules-extra-${HOST_KVER}" 2>/dev/null ) || \
      echo "  WARN: linux-modules-extra not available for ${HOST_KVER}" >&2
fi
MODULES_EXTRA_DEB="$(ls ${MODULES_EXTRA_DEB_GLOB} 2>/dev/null | head -1 || true)"
if [ -f "${MODULES_EXTRA_DEB:-}" ] && [ -d "${KERNEL_CACHE}" ]; then
    dpkg-deb -x "${MODULES_EXTRA_DEB}" "${KERNEL_CACHE}" 2>/dev/null && \
        echo "  modules-extra merged into kernel cache" || true
fi

# Prefer extracted deb kernel; fall back to legacy paths.
if [ -z "${KERNEL}" ]; then
    if [ -f "${KERNEL_EXTRACTED}" ]; then
        KERNEL="${KERNEL_EXTRACTED}"
    elif [ -f "${BUILD_DIR}/vmlinuz" ]; then
        KERNEL="${BUILD_DIR}/vmlinuz"
    elif [ -f "/tmp/katana-vmlinuz" ]; then
        KERNEL="/tmp/katana-vmlinuz"
    else
        HOST_KERNEL="/boot/vmlinuz-${HOST_KVER}"
        if [ -f "${HOST_KERNEL}" ]; then
            echo "WARN: Using host kernel ${HOST_KERNEL} for testing" >&2
            if [ ! -r "${HOST_KERNEL}" ]; then
                if sudo -n cp "${HOST_KERNEL}" /tmp/katana-vmlinuz 2>/dev/null; then
                    KERNEL="/tmp/katana-vmlinuz"
                else
                    echo "ERROR: Cannot read ${HOST_KERNEL}." >&2
                    echo "  Fix: sudo cp ${HOST_KERNEL} /tmp/katana-vmlinuz" >&2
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
echo "==> Kernel: ${KERNEL} (${HOST_KVER})"

# ── Step B: Verify Katana binaries ─────────────────────────────────────────

REQUIRED_BINS="katana-init katana-api katana-gateway katana-trustd katana-dashboard"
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
# Try unprivileged removal first; fall back to sudo if needed.
if [ -e "${ROOTFS_DIR}" ]; then
    chmod -R u+w "${ROOTFS_DIR}" 2>/dev/null || true
    rm -rf "${ROOTFS_DIR}" 2>/dev/null || sudo rm -rf "${ROOTFS_DIR}"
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
# /var/run → /run symlink (modern Linux convention; netns bind-mounts go here)
ln -sfn /run "${ROOTFS_DIR}/var/run"

# Katana service binaries.
for bin in katana-init katana-api katana-gateway katana-trustd katana-dashboard; do
    cp "${CARGO_RELEASE}/${bin}" "${ROOTFS_DIR}/usr/local/bin/${bin}"
done
# Optional extras.
for bin in katactl; do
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

# Copy all glibc/shared-library dependencies of containerd into the rootfs.
# Without these, containerd will SIGILL/SIGSEGV immediately on exec.
if [ -f "${ROOTFS_DIR}/usr/local/bin/containerd" ]; then
    echo "  Resolving containerd shared library dependencies..."
    ldd "${ROOTFS_DIR}/usr/local/bin/containerd" 2>/dev/null \
        | grep -oE '/[^ ]+\.so[^ ]*' \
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
# virtiofsd is a static Rust binary — no shared lib deps needed.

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
    cp "${BUILD_DIR}/external/kata-vmlinux.bin" "${ROOTFS_DIR}/usr/lib/katana/kernel/vmlinux.bin"
    echo "  bundled: kata guest kernel ($(du -sh "${BUILD_DIR}/external/kata-vmlinux.bin" | awk '{print $1}'))"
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
hypervisor_name = "dragonball"
agent_name = "kata"
disable_guest_seccomp = true
sandbox_cgroup_only = true
use_passfd_io = true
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
    # udhcpc removed: DHCP is now handled by the native Rust client in katana-platform.
    for tool in sh ip insmod modprobe blkid switch_root mount umount ntpd; do
        ln -sf busybox "${ROOTFS_DIR}/bin/${tool}"
    done
    echo "  bundled: busybox (static) with symlinks (no udhcpc — Rust DHCP client used)"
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
boot_timeout_ms: 60000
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
    nameservers:
      - 1.1.1.1
      - 8.8.8.8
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

# Kernel modules — bundle into rootfs /lib/modules/<kver>/.
# The mini-initrd loads loop+squashfs itself; everything else (vxlan, kvm, …)
# is loaded from the rootfs after switch_root, by katana-init.
#
# If the kernel was extracted from a deb (KERNEL_CACHE), use `modprobe -b` so
# module resolution uses the extracted modules dir instead of the host's
# /lib/modules.  This makes the module set self-consistent with the ISO kernel.
KMOD_DIR="${ROOTFS_DIR}/lib/modules/${HOST_KVER}"
mkdir -p "${KMOD_DIR}"

# Decide modprobe invocation.
if [ -f "${KERNEL_CACHE}/lib/modules/${HOST_KVER}/modules.dep" ]; then
    MODPROBE_CMD="modprobe -b ${KERNEL_CACHE} -S ${HOST_KVER}"
else
    MODPROBE_CMD="modprobe -S ${HOST_KVER}"
fi

# Kernel modules to bundle in the squashfs rootfs.
# Each entry is resolved with modprobe --show-depends so all transitive
# dependencies are pulled in automatically.
#
# NIC drivers: covers Intel (e1000e/igb/ixgbe/i40e), Realtek (r8169),
#   Broadcom (tg3/bnxt_en), VMware (vmxnet3), AWS (ena), Mellanox (mlx4/mlx5),
#   plus virtio for QEMU/KVM guests.
# Storage: ahci (SATA), nvme, virtio-blk/scsi, sd_mod (SCSI disk).
# USB: xhci for USB3 keyboards/storage at boot.
KMODS="loop squashfs isofs overlay udp_tunnel ip6_udp_tunnel vxlan irqbypass kvm kvm_intel kvm_amd virtio virtio_pci virtio_ring virtio_net virtio_blk virtio_scsi e1000 e1000e igb igbvf ixgbe ixgbevf i40e r8169 tg3 bnxt_en bnx2 vmxnet3 vmw_pvscsi ena mlx4_core mlx4_en mlx5_core be2net ahci libahci nvme nvme_core nvme_pci sd_mod xhci_hcd xhci_pci efivarfs thermal fan button acpi_power_meter"

# Build a set of modules that are compiled into the kernel (not loadable).
# These show up in modules.builtin — skip them without a WARN.
BUILTIN_MODS=""
_builtin_file="/lib/modules/${HOST_KVER}/modules.builtin"
[ -f "${_builtin_file}" ] || _builtin_file="${KERNEL_CACHE}/lib/modules/${HOST_KVER}/modules.builtin"
if [ -f "${_builtin_file}" ]; then
    BUILTIN_MODS="$(sed 's|.*/||; s|\.ko$||; s|-|_|g' "${_builtin_file}" 2>/dev/null | tr '\n' ' ')"
fi

_is_builtin() {
    local mod_name
    mod_name="$(echo "$1" | tr '-' '_')"
    case " ${BUILTIN_MODS} " in *" ${mod_name} "*) return 0 ;; esac
    return 1
}

for mod in ${KMODS}; do
    dep_paths="$(${MODPROBE_CMD} --show-depends "${mod}" 2>/dev/null | grep "^insmod" | awk '{print $2}')" || true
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
        if _is_builtin "${mod}"; then
            echo "  builtin module: ${mod} (compiled into kernel — no .ko needed)"
        else
            echo "  WARN: kernel module not found: ${mod}"
        fi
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

# Copy all glibc/shared-library dependencies of containerd into the rootfs.
if [ -f "${ROOTFS_DIR}/usr/local/bin/containerd" ]; then
    echo "  Resolving containerd shared library dependencies..."
    ldd "${ROOTFS_DIR}/usr/local/bin/containerd" 2>/dev/null \
        | grep -oE '/[^ ]+\.so[^ ]*' \
        | while read -r lib; do
        [ -f "${lib}" ] || continue
        libname="$(basename "${lib}")"
        dest="${ROOTFS_DIR}/lib/x86_64-linux-gnu/${libname}"
        [ -f "${dest}" ] || { cp "${lib}" "${dest}"; echo "    dep: ${libname}"; }
    done
fi

# dm-crypt, dm-snapshot, dm-bufio kernel modules (required for LUKS + COW snapshots).
for dm_mod in dm-crypt dm-snapshot dm-bufio; do
    dep_paths="$(${MODPROBE_CMD} --show-depends "${dm_mod}" 2>/dev/null | grep "^insmod" | awk '{print $2}')" || true
    if [ -n "${dep_paths}" ]; then
        echo "${dep_paths}" | while read dep_path; do
            [ -f "${dep_path}" ] || continue
            dep_rel="${dep_path#/lib/modules/${HOST_KVER}/}"
            dep_basename="$(basename "${dep_rel}")"
            dep_dir="$(dirname "${dep_rel}")"
            dep_ko="${dep_basename%.zst}"; dep_ko="${dep_ko%.xz}"; dep_ko="${dep_ko%.gz}"
            mkdir -p "${KMOD_DIR}/${dep_dir}"
            dest="${KMOD_DIR}/${dep_dir}/${dep_ko}"
            [ -f "${dest}" ] && continue
            case "${dep_path}" in
                *.zst) zstd -d -q "${dep_path}" -o "${dest}" 2>/dev/null || cp "${dep_path}" "${KMOD_DIR}/${dep_rel}" ;;
                *.xz)  xz -d -k "${dep_path}" -c > "${dest}" 2>/dev/null || cp "${dep_path}" "${KMOD_DIR}/${dep_rel}" ;;
                *.gz)  gunzip -c "${dep_path}" > "${dest}" 2>/dev/null || cp "${dep_path}" "${KMOD_DIR}/${dep_rel}" ;;
                *)     cp "${dep_path}" "${dest}" ;;
            esac
        done
        echo "  bundled module: ${dm_mod} (dm-crypt/snapshot)"
    else
        echo "  WARN: kernel module not found: ${dm_mod}" >&2
    fi
done

# Generate modules.dep + modules.alias for the rootfs module subset.
depmod -b "${ROOTFS_DIR}" "${HOST_KVER}" 2>/dev/null \
    && echo "  depmod: module database built for rootfs" \
    || echo "  WARN: depmod failed — NIC auto-load may not work on real hardware" >&2

# /sbin/modprobe — kernel calls this path (call_usermodehelper) for hotplug.
mkdir -p "${ROOTFS_DIR}/sbin"
ln -sf /bin/modprobe "${ROOTFS_DIR}/sbin/modprobe" 2>/dev/null || true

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
VIRTIOFSD_VERSION="${VIRTIOFSD_VERSION:-1.11.0}"
KATA_VERSION="${KATA_VERSION:-3.10.0}"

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
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katana-api "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katana-api"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katana-gateway "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katana-gateway"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katana-trustd "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katana-trustd"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katana-dashboard "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katana-dashboard"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg katactl "${VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/katactl"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg containerd "${CONTAINERD_VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/containerd"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg virtiofsd "${VIRTIOFSD_VERSION}" "Apache-2.0 OR BSD-3-Clause" "${ROOTFS_DIR}/usr/local/bin/virtiofsd"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg kata-runtime-rs "${KATA_VERSION}" Apache-2.0 "${ROOTFS_DIR}/usr/local/bin/containerd-shim-kata-v2"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg busybox "${_BB_VER}" GPL-2.0-only "${ROOTFS_DIR}/bin/busybox"),"
_SBOM_PKGS="${_SBOM_PKGS}$(spdx_pkg linux-kernel "${HOST_KVER}" GPL-2.0-only "${KERNEL}")"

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

# Installer tools: sfdisk (GPT partitioning) + mkfs.fat (ESP formatting).
for sfdisk_candidate in /usr/sbin/sfdisk /sbin/sfdisk /usr/bin/sfdisk; do
    if [ -x "${sfdisk_candidate}" ]; then
        copy_elf "${sfdisk_candidate}" 2>/dev/null && echo "  bundled: sfdisk" || true
        break
    fi
done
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

# ── Step D: Generate dm-verity hash ──────────────────────────────────────────
#
# Produces a companion .verity hash device image and embeds the root hash in
# the kernel cmdline so the mini-initrd can set up dm-verity before mounting.
# Gracefully skipped if veritysetup is not installed.

VERITY_ROOT_HASH=""
# Find veritysetup: prefer cached extracted binary, then system PATH.
VERITY_CMD=""
for vcand in "${BUILD_DIR}/external/veritysetup" "$(command -v veritysetup 2>/dev/null)"; do
    [ -n "${vcand}" ] && [ -x "${vcand}" ] && VERITY_CMD="${vcand}" && break
done
if [ -n "${VERITY_CMD}" ]; then
    echo "==> Generating dm-verity hash tree..."
    VERITY_IMG="${SQUASHFS}.verity"
    VERITY_INFO="${SQUASHFS}.verity.info"
    rm -f "${VERITY_IMG}" "${VERITY_INFO}"
    "${VERITY_CMD}" format "${SQUASHFS}" "${VERITY_IMG}" > "${VERITY_INFO}" 2>&1 || true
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
#   3. Finds the ISO (reads katana.squashfs= from cmdline, falls back to /dev/sr0)
#   4. Mounts the ISO, then mounts rootfs.squashfs from it
#   5. Falls back to an embedded /rootfs.squashfs if the ISO cannot be found
#   6. exec switch_root into the squashfs rootfs

echo "==> Building mini-initrd..."

if [ -e "${MINI_INITRD_DIR}" ]; then
    chmod -R u+w "${MINI_INITRD_DIR}" 2>/dev/null || true
    rm -rf "${MINI_INITRD_DIR}" 2>/dev/null || sudo rm -rf "${MINI_INITRD_DIR}"
fi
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
                find cat echo ls mkdir mknod sleep uname ip udhcpc losetup od dd; do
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
for early_mod in loop squashfs isofs; do
    # Try to reuse already-decompressed modules from the rootfs build.
    src_find=$(find "${KMOD_DIR}" -name "${early_mod}.ko" 2>/dev/null | head -1)
    if [ -n "${src_find}" ]; then
        cp "${src_find}" "${MINI_KMOD_DIR}/${early_mod}.ko"
        echo "  mini-initrd module: ${early_mod}.ko (from rootfs build)"
    else
        # Fall back to host modules path.
        raw_path="$(modprobe --show-depends "${early_mod}" 2>/dev/null | grep "^insmod" | tail -1 | awk '{print $2}')" || true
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
            if _is_builtin "${early_mod}"; then
                echo "  mini-initrd module: ${early_mod} (builtin — no .ko needed)"
            else
                echo "  WARN: mini-initrd: ${early_mod}.ko not found — switch_root may fail" >&2
            fi
        fi
    fi
done

# Write the mini-initrd /init script.
cat > "${MINI_INITRD_DIR}/init" << 'MINI_INIT_EOF'
#!/bin/sh
# Katana mini-initrd /init
# Loads squashfs, finds the ISO, mounts the rootfs squashfs, switch_root.

log() { echo "katana-init: $*" >/dev/console 2>/dev/null || true; }

# Mount essential pseudo-filesystems.
mount -t proc proc /proc 2>/dev/null || true
mount -t sysfs sysfs /sys 2>/dev/null || true
mount -t devtmpfs devtmpfs /dev 2>/dev/null || true
mkdir -p /dev/pts
mount -t devpts devpts /dev/pts 2>/dev/null || true

KVER=$(uname -r)

# Load loop, squashfs, and isofs (iso9660) modules.
# isofs is needed to mount the ISO CD-ROM (/dev/sr0) in UEFI boot mode.
for mod in loop squashfs isofs; do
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
# USB optical drives (sr*) can take 6-8 seconds to settle after devtmpfs.
sleep 8

# ── Find the squashfs source ──────────────────────────────────────────────────
#
# Priority:
#   1. katana.squashfs=<device> kernel cmdline param
#   2. ISO device detected by scanning all block devices for rootfs.squashfs
#      (blkid label scan + explicit /dev/sd*, /dev/nvme*, /dev/vd*, optical)
#   3. /rootfs.squashfs embedded directly in this initrd (fallback)

SQUASHFS_DEV=""
SQUASHFS_PATH=""

# Parse kernel cmdline for katana.squashfs=<dev> and katana.verity_root=<hash>.
CMDLINE=$(cat /proc/cmdline 2>/dev/null || true)
for param in ${CMDLINE}; do
    case "${param}" in
        katana.squashfs=*) SQUASHFS_DEV="${param#katana.squashfs=}" ;;
        katana.verity_root=*) VERITY_ROOT="${param#katana.verity_root=}" ;;
    esac
done

if [ -n "${SQUASHFS_DEV}" ] && [ -b "${SQUASHFS_DEV}" ]; then
    log "mounting ISO from cmdline device: ${SQUASHFS_DEV}"
    mount -t iso9660 -o ro "${SQUASHFS_DEV}" /mnt/iso 2>/dev/null && \
        SQUASHFS_PATH="/mnt/iso/rootfs.squashfs"
fi

# Auto-detect ISO by scanning block devices.
#
# Strategy:
#   1. blkid label match  → iso9660 mount  (fastest, works when udev ran)
#   2. Optical drives     → iso9660 mount  (always whole-device, retries OK)
#   3. USB/SATA/NVMe      → losetup direct (GPT+ISO hybrid confuses iso9660;
#                           read raw bytes at known offset, bypass VFS entirely)
#
# Partitions (/dev/sda1, /dev/nvme0n1p1 …) are NEVER tried for iso9660 — they
# are GPT partitions (ESP, slots) and will never contain the full ISO image.
if [ -z "${SQUASHFS_PATH}" ] || [ ! -f "${SQUASHFS_PATH}" ]; then
    log "auto-detecting ISO device..."
    log "block devices: $(ls /dev/sd* /dev/nvme* /dev/vd* /dev/sr* /dev/mmcblk* 2>/dev/null | tr '\n' ' ' || echo none)"

    # ── Phase 1: blkid label + optical drives via iso9660 mount ─────────────
    BLKID_HIT="$(blkid -L KATANA 2>/dev/null || true)"
    BLKID_HIT_A="$(blkid -L KATANA_BOOT_A 2>/dev/null || true)"
    BLKID_HIT_B="$(blkid -L KATANA_BOOT_B 2>/dev/null || true)"
    for candidate in \
        ${BLKID_HIT} ${BLKID_HIT_A} ${BLKID_HIT_B} \
        /dev/sr0 /dev/sr1 /dev/sr2 /dev/sr3 /dev/sr4 \
        /dev/sr5 /dev/sr6 /dev/sr7 /dev/sr8 /dev/sr9 \
        /dev/cdrom /dev/dvd; do
        [ -n "${candidate}" ] && [ -b "${candidate}" ] || continue
        umount /mnt/iso 2>/dev/null || true
        # Retry up to 3 times with 3s gap — optical drives can be slow to open.
        _retries=3
        _mounted=0
        while [ "${_retries}" -gt 0 ]; do
            log "trying ${candidate} (attempts left: ${_retries})..."
            if mount -t iso9660 -o ro "${candidate}" /mnt/iso 2>/dev/null; then
                _mounted=1
                break
            fi
            _retries=$((_retries - 1))
            [ "${_retries}" -gt 0 ] && sleep 3
        done
        if [ "${_mounted}" = "1" ]; then
            if [ -f "/mnt/iso/rootfs.squashfs" ]; then
                log "ISO mounted from ${candidate}"
                SQUASHFS_PATH="/mnt/iso/rootfs.squashfs"
                break
            else
                log "${candidate}: mounted but no rootfs.squashfs"
                umount /mnt/iso 2>/dev/null || true
            fi
        else
            log "${candidate}: mount -t iso9660 failed after retries"
        fi
    done
fi

# ── Direct squashfs mount (losetup — primary path for USB/SATA/NVMe) ─────────
#
# GPT+ISO hybrid written with dd: the kernel sees the GPT at sector 0 and
# refuses to mount the whole disk as iso9660.  We bypass the VFS entirely:
# parse the ISO9660 PVD from raw bytes (dd+od), compute the squashfs LBA,
# and map it directly with losetup.
#
# This runs for ALL whole-disk block devices — optical drives were already
# handled above, so only USB/SATA/NVMe/virtio/mmcblk reach this path.
ROOTFS_DIRECT_MOUNTED=0
if [ -z "${SQUASHFS_PATH}" ] || [ ! -f "${SQUASHFS_PATH}" ]; then
    log "trying direct squashfs losetup (USB/SATA/NVMe whole-disk)..."
    # Retry loop: USB storage can take >8s to enumerate on real hardware.
    # We try up to 5 times with 8s gaps (total up to ~40s extra wait).
    _phase2_try=0
    while [ "${ROOTFS_DIRECT_MOUNTED}" = "0" ] && [ "${_phase2_try}" -lt 5 ]; do
        _phase2_try=$((_phase2_try + 1))
        if [ "${_phase2_try}" -gt 1 ]; then
            log "Phase2 attempt ${_phase2_try}/5 — waiting 8s for USB to enumerate..."
            sleep 8
        fi
        log "Phase2 devices: $(ls /dev/sd* /dev/vd* /dev/nvme* /dev/mmcblk* 2>/dev/null | tr '\n' ' ' || echo none)"
    for _dev in \
        /dev/sda /dev/sdb /dev/sdc /dev/sdd /dev/sde /dev/sdf \
        /dev/vda /dev/vdb /dev/vdc \
        /dev/nvme0n1 /dev/nvme1n1 /dev/nvme2n1 \
        /dev/mmcblk0 /dev/mmcblk1 \
        /dev/sr0 /dev/sr1 /dev/sr2 /dev/sr3 /dev/sr4 \
        /dev/sr5 /dev/sr6 /dev/sr7 /dev/sr8 /dev/sr9; do
        [ -b "${_dev}" ] || continue
        log "Phase2: probing ${_dev}..."
        # Read the entire PVD sector (sector 16, 2048 bytes) in ONE aligned read.
        # bs=1 skip=32769 required 32769 single-byte seeks — far too slow on USB
        # and unreliable on some firmware.  bs=2048 skip=16 is a single seek+read.
        _pvd_tmp="/tmp/pvd$$"
        if ! dd if="${_dev}" bs=2048 skip=16 count=1 of="${_pvd_tmp}" 2>/dev/null; then
            log "${_dev}: cannot read PVD sector, skipping"
            rm -f "${_pvd_tmp}"
            continue
        fi
        # Bytes 1-5 of the PVD sector are the standard identifier "CD001".
        _pvdid=$(dd if="${_pvd_tmp}" bs=1 skip=1 count=5 2>/dev/null)
        if [ "${_pvdid}" != "CD001" ]; then
            log "${_dev}: no ISO9660 (got: ${_pvdid:-<empty>}), skipping"
            rm -f "${_pvd_tmp}"
            continue
        fi
        log "${_dev}: ISO9660 signature found, locating rootfs.squashfs..."

        # Root directory LBA: little-endian u32 at PVD byte 158 (PVD-relative).
        _root_lba=$(dd if="${_pvd_tmp}" bs=1 skip=158 count=4 2>/dev/null \
                    | od -An -tu4 | tr -d ' \n')
        rm -f "${_pvd_tmp}"
        _root_lba=$((_root_lba + 0))
        [ "${_root_lba}" -gt 0 ] 2>/dev/null || { log "${_dev}: root LBA=0, skipping"; continue; }

        # Dump the root directory sector (2048 bytes) to a temp file.
        _tmpf="/tmp/rd$$"
        dd if="${_dev}" bs=2048 skip="${_root_lba}" count=1 of="${_tmpf}" 2>/dev/null \
            || { log "${_dev}: cannot read root dir sector"; continue; }

        # Walk ISO9660 directory records to find ROOTFS.SQUASHFS (or ROOTFS.SQUASHFS;1).
        # Each record: byte 0 = record length, +2 = LBA (u32 LE), +10 = size (u32 LE),
        #              +32 = name length, +33 = name.
        # We read the name as raw ASCII — ISO9660 filenames are printable ASCII.
        _pos=0; _sqfs_lba=0; _sqfs_size=0
        while [ "${_pos}" -lt 2048 ]; do
            _dr=$(dd if="${_tmpf}" bs=1 skip="${_pos}" count=1 2>/dev/null \
                  | od -An -tu1 | tr -d ' \n')
            [ -z "${_dr}" ] || [ "${_dr}" -le 1 ] 2>/dev/null && break
            _nl=$(dd if="${_tmpf}" bs=1 skip=$((_pos+32)) count=1 2>/dev/null \
                  | od -An -tu1 | tr -d ' \n')
            if [ -n "${_nl}" ] && [ "${_nl}" -gt 0 ] 2>/dev/null; then
                # Read raw ASCII name — no od needed, ISO9660 names are printable.
                _name=$(dd if="${_tmpf}" bs=1 skip=$((_pos+33)) count="${_nl}" 2>/dev/null \
                        | tr '[:lower:]' '[:upper:]')
                case "${_name}" in
                    ROOTFS.SQUASHFS*)
                        _sqfs_lba=$(dd if="${_tmpf}" bs=1 skip=$((_pos+2))  count=4 2>/dev/null \
                                    | od -An -tu4 | tr -d ' \n')
                        _sqfs_size=$(dd if="${_tmpf}" bs=1 skip=$((_pos+10)) count=4 2>/dev/null \
                                     | od -An -tu4 | tr -d ' \n')
                        break ;;
                esac
            fi
            _pos=$((_pos+_dr))
        done
        rm -f "${_tmpf}" 2>/dev/null

        [ "${_sqfs_lba}" -gt 0 ] 2>/dev/null \
            || { log "${_dev}: ROOTFS.SQUASHFS not found in root dir"; continue; }

        _offset=$((_sqfs_lba * 2048))
        log "${_dev}: squashfs at lba=${_sqfs_lba} offset=${_offset} size=${_sqfs_size}"

        # Map squashfs slice with losetup, then mount.
        # Use losetup -f to find the first free loop device (avoids loop0 conflicts).
        _lodev=$(losetup -f 2>/dev/null || echo /dev/loop0)
        losetup -d "${_lodev}" 2>/dev/null || true
        if losetup -o "${_offset}" --sizelimit "${_sqfs_size}" "${_lodev}" "${_dev}" 2>/dev/null \
           || losetup -o "${_offset}" "${_lodev}" "${_dev}" 2>/dev/null; then
            if mount -t squashfs -o ro "${_lodev}" /mnt/root 2>/dev/null; then
                log "squashfs mounted via losetup on ${_dev} (${_lodev})"
                ROOTFS_DIRECT_MOUNTED=1
                break
            fi
            losetup -d "${_lodev}" 2>/dev/null || true
        else
            log "${_dev}: losetup failed"
        fi
    done
    done  # end Phase2 retry while loop
fi

# Fallback: squashfs embedded directly in the initrd.
if [ "${ROOTFS_DIRECT_MOUNTED}" = "0" ] && { [ -z "${SQUASHFS_PATH}" ] || [ ! -f "${SQUASHFS_PATH}" ]; }; then
    if [ -f "/rootfs.squashfs" ]; then
        log "using embedded /rootfs.squashfs fallback"
        SQUASHFS_PATH="/rootfs.squashfs"
    else
        log "FATAL: cannot find rootfs.squashfs — dropping to emergency shell"
        exec /bin/sh
    fi
fi

if [ "${ROOTFS_DIRECT_MOUNTED}" = "0" ]; then
    log "mounting squashfs from ${SQUASHFS_PATH}"
    mount -o ro,loop "${SQUASHFS_PATH}" /mnt/root 2>/dev/null || \
        mount -t squashfs -o ro,loop "${SQUASHFS_PATH}" /mnt/root
fi

if [ ! -f "/mnt/root/usr/local/bin/katana-init" ]; then
    log "FATAL: squashfs mounted but katana-init not found — dropping to shell"
    exec /bin/sh
fi

# Load additional modules from the rootfs before switch_root.
# irqbypass must be loaded before kvm (kvm depends on it).
for mod in overlay udp_tunnel ip6_udp_tunnel vxlan irqbypass kvm; do
    modpath="$(find /mnt/root/lib/modules/${KVER} -name "${mod}.ko" 2>/dev/null | head -1)"
    if [ -n "${modpath}" ]; then
        insmod "${modpath}" 2>/dev/null \
            && log "insmod ${mod}: ok" \
            || log "insmod ${mod}: already loaded or skipped"
    fi
done
# Load CPU-specific KVM module (Intel or AMD only — skip the wrong one silently).
if grep -q "^flags.*\bvmx\b" /proc/cpuinfo 2>/dev/null; then
    modpath="$(find /mnt/root/lib/modules/${KVER} -name "kvm_intel.ko" 2>/dev/null | head -1)"
    [ -n "${modpath}" ] && insmod "${modpath}" 2>/dev/null && log "insmod kvm_intel: ok" || true
elif grep -q "^flags.*\bsvm\b" /proc/cpuinfo 2>/dev/null; then
    modpath="$(find /mnt/root/lib/modules/${KVER} -name "kvm_amd.ko" 2>/dev/null | head -1)"
    [ -n "${modpath}" ] && insmod "${modpath}" 2>/dev/null && log "insmod kvm_amd: ok" || true
else
    log "WARN: no VMX/SVM in CPU flags — KVM unavailable, using TCG"
fi

# KVM device node fallback.
if [ ! -c /dev/kvm ]; then
    mknod /dev/kvm c 10 232 2>/dev/null \
        && log "/dev/kvm created via mknod" \
        || log "/dev/kvm not available (TCG fallback)"
fi

# Bring up loopback.
/bin/ip link set lo up 2>/dev/null || true

# Configure network via DHCP — tries all common ethernet interface names.
# Works on physical hardware (enp3s0, ens3, …) and QEMU (eth0, virtio-net).
_net_up=0
for _iface in eth0 ens3 ens4 ens5 enp0s3 enp1s0 enp2s0 enp3s0 enp4s0; do
    /bin/ip link show "${_iface}" >/dev/null 2>&1 || continue
    /bin/ip link set "${_iface}" up 2>/dev/null || continue
    log "DHCP: trying ${_iface}..."
    if /bin/udhcpc -i "${_iface}" -s /etc/udhcpc/default.script -q -t 5 2>/dev/null; then
        log "DHCP on ${_iface}: ok"
        _net_up=1
        break
    fi
done
[ "${_net_up}" -eq 0 ] && log "WARN: DHCP failed on all interfaces — network unavailable"

# Save installer artifacts so the disk installer can copy them to the target
# ESP without needing to re-mount the ISO after switch_root.
if [ -d /mnt/iso ]; then
    mkdir -p /mnt/root/run/katana/installer
    [ -f /mnt/iso/boot/vmlinuz ] && \
        cp /mnt/iso/boot/vmlinuz /mnt/root/run/katana/installer/vmlinuz 2>/dev/null && \
        log "installer: saved vmlinuz" || true
    [ -f /mnt/iso/boot/katana.initrd ] && \
        cp /mnt/iso/boot/katana.initrd /mnt/root/run/katana/installer/initrd 2>/dev/null && \
        log "installer: saved initrd" || true
fi

log "switch_root -> /mnt/root /usr/local/bin/katana-init"
exec switch_root /mnt/root /usr/local/bin/katana-init
MINI_INIT_EOF
chmod +x "${MINI_INITRD_DIR}/init"

# udhcpc script needed inside mini-initrd for DHCP to configure the interface.
mkdir -p "${MINI_INITRD_DIR}/etc/udhcpc"
cat > "${MINI_INITRD_DIR}/etc/udhcpc/default.script" << 'MINI_UDHCPC_EOF'
#!/bin/sh
case "$1" in
    bound|renew)
        ip addr flush dev "$interface" 2>/dev/null
        ip addr add "${ip}/${mask}" dev "$interface"
        [ -n "$router" ] && ip route add default via "$router" dev "$interface"
        ;;
    deconfig)
        ip addr flush dev "$interface" 2>/dev/null
        ;;
esac
MINI_UDHCPC_EOF
chmod +x "${MINI_INITRD_DIR}/etc/udhcpc/default.script"

# Pack mini-initrd as cpio.gz.
echo "==> Packing mini-initrd..."
( cd "${MINI_INITRD_DIR}" && find . | cpio -o -H newc --quiet | gzip -9 > "${INITRD}" )
echo "==> Mini-initrd size: $(du -sh "${INITRD}" | awk '{print $1}')"

# ── Step F: Build systemd-boot ESP (FAT32 image for UEFI El Torito) ──────────
#
# Creates a self-contained FAT32 ESP image containing:
#   EFI/BOOT/BOOTX64.EFI            — systemd-boot binary (UEFI loads this)
#   EFI/systemd/systemd-bootx64.efi — canonical path (for bootctl)
#   loader/loader.conf               — default entry + timeout
#   loader/entries/katana-*.conf   — slot-a, slot-b, dev mode entries
#   katana/vmlinuz                 — kernel
#   katana/initrd                  — mini-initrd
#
# xorriso embeds this image as the El Torito EFI boot entry so UEFI firmware
# mounts it as a virtual FAT ESP and executes EFI/BOOT/BOOTX64.EFI directly.

ESP_IMG="${BUILD_DIR}/esp.img"
ESP_BUILT=false

VERITY_PARAM=""
if [ -n "${VERITY_ROOT_HASH}" ]; then
    VERITY_PARAM=" katana.verity_root=${VERITY_ROOT_HASH}"
fi
BASE_OPTS="console=ttyS0,115200 console=tty0${VERITY_PARAM} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana panic=10 loglevel=3"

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

echo "==> Building systemd-boot ESP..."
if [ -n "${SDBOOT_EFI}" ]; then
    KERNEL_MB="$(( ($(stat -c%s "${KERNEL}") + 1048575) / 1048576 ))"
    INITRD_MB="$(( ($(stat -c%s "${INITRD}") + 1048575) / 1048576 ))"
    ESP_MB="$(( KERNEL_MB + INITRD_MB + 16 ))"
    [ "${ESP_MB}" -lt 48 ] && ESP_MB=48

    rm -f "${ESP_IMG}"
    dd if=/dev/zero of="${ESP_IMG}" bs=1M count="${ESP_MB}" status=none
    mkfs.fat -F 32 -n "IK-EFI" "${ESP_IMG}" >/dev/null

    mmd -i "${ESP_IMG}" \
        ::/EFI ::/EFI/BOOT ::/EFI/systemd \
        ::/loader ::/loader/entries ::/katana

    mcopy -i "${ESP_IMG}" "${SDBOOT_EFI}" ::/EFI/BOOT/BOOTX64.EFI
    mcopy -i "${ESP_IMG}" "${SDBOOT_EFI}" ::/EFI/systemd/systemd-bootx64.efi

    IK_LOADER_CONF="$(mktemp /tmp/ik-loader-XXXXXX.conf)"
    IK_ENTRY_CONF="$(mktemp /tmp/ik-entry-XXXXXX.conf)"

    printf 'default        katana-slot-a.conf\ntimeout        3\neditor         yes\nauto-firmware  yes\nconsole-mode   keep\n' \
        > "${IK_LOADER_CONF}"
    mcopy -i "${ESP_IMG}" "${IK_LOADER_CONF}" ::/loader/loader.conf

    printf 'title   Katana %s [slot-a] (%s)\nlinux   /katana/vmlinuz\ninitrd  /katana/initrd\noptions %s katana.slot=a\n' \
        "${VERSION}" "${GIT_SHA}" "${BASE_OPTS}" > "${IK_ENTRY_CONF}"
    mcopy -i "${ESP_IMG}" "${IK_ENTRY_CONF}" ::/loader/entries/katana-slot-a.conf

    printf 'title   Katana %s [slot-b]\nlinux   /katana/vmlinuz\ninitrd  /katana/initrd\noptions %s katana.slot=b\n' \
        "${VERSION}" "${BASE_OPTS}" > "${IK_ENTRY_CONF}"
    mcopy -i "${ESP_IMG}" "${IK_ENTRY_CONF}" ::/loader/entries/katana-slot-b.conf

    printf 'title   Katana %s — DEV MODE (no mTLS)\nlinux   /katana/vmlinuz\ninitrd  /katana/initrd\noptions %s katana.dev=1 panic=60\n' \
        "${VERSION}" "${BASE_OPTS}" > "${IK_ENTRY_CONF}"
    mcopy -i "${ESP_IMG}" "${IK_ENTRY_CONF}" ::/loader/entries/katana-dev.conf

    mcopy -i "${ESP_IMG}" "${KERNEL}" ::/katana/vmlinuz
    mcopy -i "${ESP_IMG}" "${INITRD}" ::/katana/initrd

    ESP_BUILT=true
    echo "  systemd-boot ESP: ${ESP_IMG} (${ESP_MB} MiB) — entries: slot-a, slot-b, dev"
else
    echo "  WARN: systemd-bootx64.efi not found — EFI will fall back to GRUB" >&2
    echo "        (install: apt install systemd-boot)" >&2
fi

# ── Step G: Assemble ISO root ─────────────────────────────────────────────────

echo "==> Assembling ISO root..."
rm -rf "${ISO_ROOT}"
mkdir -p "${ISO_ROOT}/boot/grub"

cp "${KERNEL}"   "${ISO_ROOT}/boot/vmlinuz"
cp "${INITRD}"   "${ISO_ROOT}/boot/katana.initrd"
cp "${SQUASHFS}" "${ISO_ROOT}/rootfs.squashfs"

if [ -f "${SQUASHFS}.verity" ]; then
    cp "${SQUASHFS}.verity" "${ISO_ROOT}/rootfs.squashfs.verity"
    echo "  included: dm-verity hash image"
fi

# GRUB config — used for the BIOS El Torito path and grub-mkrescue fallback.
BASE_CMDLINE="console=ttyS0,115200 console=tty0 loglevel=3"
if [ -n "${VERITY_ROOT_HASH}" ]; then
    BASE_CMDLINE="${BASE_CMDLINE} katana.verity_root=${VERITY_ROOT_HASH}"
fi

# Production ISO boots Slot-A by default.  IK_DEV_ISO=1 switches to DEV MODE.
if [ "${IK_DEV_ISO}" = "1" ]; then
    GRUB_DEFAULT=2   # DEV MODE entry index (0-based)
    GRUB_TIMEOUT=10
    echo "  WARN: IK_DEV_ISO=1 — GRUB will default to DEV MODE (no mTLS)" >&2
else
    GRUB_DEFAULT=0   # Slot-A (production)
    GRUB_TIMEOUT=5
fi

cat > "${ISO_ROOT}/boot/grub/grub.cfg" << GRUBCFG
# Katana ${VERSION} (${GIT_SHA}) — GRUB BIOS boot menu
serial --speed=115200 --unit=0 --word=8 --parity=no --stop=1
terminal_input  serial console
terminal_output serial console
set default=${GRUB_DEFAULT}
set timeout=${GRUB_TIMEOUT}

menuentry "Katana ${VERSION} [slot-a] (${GIT_SHA})" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana katana.slot=a panic=10 loglevel=7
    initrd /boot/katana.initrd
}
menuentry "Katana ${VERSION} [slot-b]" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana katana.slot=b panic=10 loglevel=7
    initrd /boot/katana.initrd
}
menuentry "Katana ${VERSION} — DEV MODE (no mTLS, plain gRPC)" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana katana.dev=1 panic=60 loglevel=7
    initrd /boot/katana.initrd
}
menuentry "Katana ${VERSION} — debug console (verbose)" {
    linux  /boot/vmlinuz ${BASE_CMDLINE} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana panic=60
    initrd /boot/katana.initrd
}
GRUBCFG

# ── Step H: Build ISO ─────────────────────────────────────────────────────────
#
# Strategy (in priority order):
#   1. xorriso + grub-mkstandalone: systemd-boot for UEFI, GRUB for BIOS.
#      Produces a proper dual-boot ISO with two El Torito boot catalog entries.
#   2. grub-mkrescue fallback: GRUB handles both UEFI and BIOS.
#      systemd-boot ESP embedded as boot/esp.img for manual extraction.

echo "==> Assembling ISO..."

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
        XORRISO_CMD="${XORRISO_CMD} -iso-level 3 -r -J -V KATANA"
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
            -iso-level 3 -r -J -V KATANA \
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
