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
        [ -d "${FW_EXTRACT}/lib/firmware/${_e}" ] || { _all_present=0; break; }
    done < "${FIRMWARE_LIST}"
    [ "${_all_present}" = "1" ] && return 0

    echo "==> Populating firmware build cache..."
    mkdir -p "${FW_EXTRACT}/lib/firmware"

    # Fast path: copy from the build machine's own /lib/firmware/ (no download).
    while IFS= read -r _e || [ -n "${_e}" ]; do
        _e="$(echo "${_e%%#*}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
        [ -z "${_e}" ] && continue
        [ -d "${FW_EXTRACT}/lib/firmware/${_e}" ] && continue
        if [ -d "/lib/firmware/${_e}" ]; then
            mkdir -p "${FW_EXTRACT}/lib/firmware/$(dirname "${_e}")"
            cp -r "/lib/firmware/${_e}" "${FW_EXTRACT}/lib/firmware/$(dirname "${_e}")/"
            echo "  cached from host: ${_e}"
        fi
    done < "${FIRMWARE_LIST}"

    # Slow path: download linux-firmware deb for anything still missing.
    local _still_missing=0
    while IFS= read -r _e || [ -n "${_e}" ]; do
        _e="$(echo "${_e%%#*}" | sed 's/^[[:space:]]*//;s/[[:space:]]*$//')"
        [ -z "${_e}" ] && continue
        [ -d "${FW_EXTRACT}/lib/firmware/${_e}" ] || { _still_missing=1; break; }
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
        if [ -d "${FW_EXTRACT}/lib/firmware/${_e}" ]; then
            mkdir -p "${_dest}/$(dirname "${_e}")"
            cp -r "${FW_EXTRACT}/lib/firmware/${_e}" "${_dest}/$(dirname "${_e}")/"
            _fw_count="$(ls "${FW_EXTRACT}/lib/firmware/${_e}" 2>/dev/null | wc -l)"
            echo "  bundled: ${_e}/ (${_fw_count} files) → ${_dest}"
        else
            echo "  WARN: firmware ${_e} not found in cache — skipping" >&2
        fi
    done < "${FIRMWARE_LIST}"
}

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

# Download linux-modules (dm-mod, dm-bufio, loop, squashfs, etc. — core kernel modules).
# CRITICAL: dm_mod and dm_bufio live here, NOT in linux-modules-extra.
# Without this package in KERNEL_CACHE, the dm-verity module copy loop finds nothing
# and the initrd boots without DM support → ENXIO on /dev/mapper/control.
MODULES_DEB_GLOB="${BUILD_DIR}/external/linux-modules-${HOST_KVER}_"*.deb
if ! ls ${MODULES_DEB_GLOB} 2>/dev/null | head -1 | grep -q .; then
    echo "==> Downloading linux-modules-${HOST_KVER} (dm_mod, dm_bufio, loop, squashfs)..."
    ( cd "${BUILD_DIR}/external" && \
      apt-get download "linux-modules-${HOST_KVER}" 2>/dev/null ) || \
      echo "  WARN: linux-modules not available for ${HOST_KVER}" >&2
fi
MODULES_DEB="$(ls ${MODULES_DEB_GLOB} 2>/dev/null | head -1 || true)"
if [ -f "${MODULES_DEB:-}" ] && [ -d "${KERNEL_CACHE}" ]; then
    dpkg-deb -x "${MODULES_DEB}" "${KERNEL_CACHE}" 2>/dev/null && \
        echo "  linux-modules merged into kernel cache" || true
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
    for tool in sh ip insmod modprobe blkid switch_root mount umount udhcpc; do
        ln -sf busybox "${ROOTFS_DIR}/bin/${tool}"
    done
    # ntpd: only create symlink if the applet is compiled into this busybox binary.
    # Busybox exits 127 when an applet is not found — that would cause ntpd to crash-loop.
    if "${BUSYBOX}" ntpd --help 2>&1 | grep -qi "usage\|NTP\|ntp client"; then
        ln -sf busybox "${ROOTFS_DIR}/bin/ntpd"
        echo "  bundled: busybox (static) with symlinks (incl. ntpd)"
    else
        echo "  WARN: busybox ntpd applet not available — time sync service disabled" >&2
        echo "  bundled: busybox (static) with symlinks (ntpd excluded)"
    fi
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
# The mini-initrd loads only loop+squashfs (squashfs is embedded in initrd).
# Everything else (vxlan, kvm, usb_storage, …) is loaded from the rootfs after switch_root.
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
KMODS="loop squashfs isofs overlay udp_tunnel ip6_udp_tunnel vxlan irqbypass kvm kvm_intel kvm_amd virtio virtio_pci virtio_ring virtio_net virtio_blk virtio_scsi e1000 e1000e igb igbvf ixgbe ixgbevf i40e r8169 tg3 bnxt_en bnx2 vmxnet3 vmw_pvscsi ena mlx4_core mlx4_en mlx5_core be2net ahci libahci nvme nvme_core nvme_pci sd_mod usb_common usbcore xhci_hcd xhci_pci ehci_hcd ehci_pci ohci_hcd ohci_pci uhci_hcd hid usbhid hid_generic evdev usb_storage uas efivarfs thermal fan button acpi_power_meter"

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

# ── NIC firmware (rootfs) ─────────────────────────────────────────────────────
#
# Drivers that probe after pivot_root find firmware in /lib/firmware/ of the
# squashfs rootfs.  Entries are listed in build/firmware.list — add a line
# there to bundle firmware for additional hardware without editing this script.
echo "==> Installing NIC firmware into rootfs..."
install_firmware_to "${ROOTFS_DIR}/lib/firmware"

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

# ── Disk-boot initrd ──────────────────────────────────────────────────────────
#
# A lightweight cpio.gz that contains only the katana-loader binary and the
# minimum kernel modules (loop, squashfs) needed to mount a raw squashfs
# block partition.  No squashfs image is embedded — the disk-boot loader reads
# `katana.squashfs=/dev/sdaX` from the kernel cmdline and mounts BOOT-A
# directly.  This initrd is embedded in the squashfs rootfs at
# /usr/lib/katana/kernel/initrd so the installer can copy it to the ESP.
echo "==> Building disk-boot initrd (no squashfs embedded)..."
DISK_INITRD_DIR="${BUILD_DIR}/disk-initrd"
DISK_INITRD="${BUILD_DIR}/katana-disk.initrd"
if [ -e "${DISK_INITRD_DIR}" ]; then
    chmod -R u+w "${DISK_INITRD_DIR}" 2>/dev/null || true
    rm -rf "${DISK_INITRD_DIR}" 2>/dev/null || true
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

# Bundle squashfs + loop modules so the disk-boot loader can mount BOOT-A.
# (Skipped for monolithic kernels where these are built-in.)
if [ "${_KERNEL_IS_MONOLITHIC:-false}" != "true" ]; then
    _disk_mods_dir="${DISK_INITRD_DIR}/lib/modules/${HOST_KVER}"
    mkdir -p "${_disk_mods_dir}"
    for _mod in loop squashfs; do
        _mod_dash="$(printf '%s' "${_mod}" | tr '_' '-')"
        for _ext in ko ko.zst ko.xz; do
            _ko="$(find "${KERNEL_CACHE}/lib/modules/${HOST_KVER}" \
                \( -name "${_mod}.${_ext}" -o -name "${_mod_dash}.${_ext}" \) \
                2>/dev/null | head -1 || true)"
            [ -z "${_ko}" ] && continue
            _dest="${_disk_mods_dir}/${_mod}.ko"
            if [ "${_ext}" = "ko.zst" ]; then
                zstd -d -q "${_ko}" -o "${_dest}" 2>/dev/null && break || true
            elif [ "${_ext}" = "ko.xz" ]; then
                xz -dk --stdout "${_ko}" > "${_dest}" 2>/dev/null && break || true
            else
                cp "${_ko}" "${_dest}" && break || true
            fi
        done
        [ -f "${_disk_mods_dir}/${_mod}.ko" ] && \
            echo "  disk-initrd: ${_mod}: ok" || \
            echo "  disk-initrd: ${_mod}: not found (may be built-in)"
    done
    depmod -b "${DISK_INITRD_DIR}" "${HOST_KVER}" 2>/dev/null || true
fi

( cd "${DISK_INITRD_DIR}" && find . -mindepth 1 | LC_ALL=C sort | \
    cpio -H newc -o 2>/dev/null | gzip -9 > "${DISK_INITRD}" )
echo "  disk-initrd size: $(du -sh "${DISK_INITRD}" | awk '{print $1}')"

# Embed disk initrd in the squashfs rootfs so the installer can copy it to ESP.
mkdir -p "${ROOTFS_DIR}/usr/lib/katana/kernel"
cp "${DISK_INITRD}" "${ROOTFS_DIR}/usr/lib/katana/kernel/initrd"
echo "  embedded: disk initrd → rootfs/usr/lib/katana/kernel/initrd"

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
# Verify it really is a static binary before embedding.
if command -v file >/dev/null 2>&1; then
    _FILE_OUT="$(file "${_MUSL_BIN}")"
    if echo "${_FILE_OUT}" | grep -q "dynamically linked"; then
        echo "FATAL: ${_MUSL_BIN} is dynamically linked — initramfs would get ENOEXEC" >&2
        echo "       ${_FILE_OUT}" >&2
        exit 1
    fi
    echo "  binary: ${_FILE_OUT##*: }"
fi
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

# ── Copy essential kernel modules into initrd ─────────────────────────────────
# With the Katana custom kernel (CONFIG_MODULES is not set), all critical
# drivers (dm_mod, dm_bufio, dm_verity, loop, squashfs) are built-in (=y).
# No modules need to be copied — initrd.rs detects their absence and assumes
# they are built-in, which is correct.
#
# With an Ubuntu generic kernel, these are =m and MUST be in the initrd.
# iso.sh copies them from the linux-modules-${HOST_KVER}.deb cache.
#
# Detect monolithic kernel: if kernel.config says "# CONFIG_MODULES is not set",
# skip the module copy and just log each as built-in.
_KATANA_KCONFIG="${WORKSPACE_ROOT}/build/kernel.config"
_KERNEL_IS_MONOLITHIC=false
if grep -q "^# CONFIG_MODULES is not set" "${_KATANA_KCONFIG}" 2>/dev/null; then
    # Custom Katana kernel: monolithic — all dm-verity / squashfs / loop are =y.
    # Only use this shortcut when the custom vmlinuz is actually what we're booting.
    if [ -n "${KERNEL:-}" ] && [ "${KERNEL}" = "${BUILD_DIR}/vmlinuz" ]; then
        _KERNEL_IS_MONOLITHIC=true
    fi
fi

echo "==> Kernel modules into initrd..."
if [ "${_KERNEL_IS_MONOLITHIC}" = "true" ]; then
    echo "  Custom Katana kernel (monolithic): dm_mod, dm_bufio, dm_verity, loop, squashfs — all built-in (=y)"
    echo "  Skipping .ko copy — no module loading needed at boot."
else
echo "==> Copying dm-verity modules into initrd (${HOST_KVER})..."
_mods_dir="${MINI_INITRD_DIR}/lib/modules/${HOST_KVER}"
mkdir -p "${_mods_dir}"
_mods_ok=0
for _mod in loop squashfs dm_mod dm_bufio dm_verity; do
    # Linux module files may use dashes instead of underscores (e.g. dm-verity.ko).
    _mod_dash="$(printf '%s' "${_mod}" | tr '_' '-')"
    _found=false
    for _ext in ko ko.zst ko.xz; do
        # Use || true to prevent pipefail from killing the script when find
        # exits 1 on a non-existent directory.
        _ko="$(find "${KERNEL_CACHE}/lib/modules/${HOST_KVER}" \
            \( -name "${_mod}.${_ext}" -o -name "${_mod_dash}.${_ext}" \) \
            2>/dev/null | head -1 || true)"
        # Fallback: host /lib/modules/ (build machine has same kernel installed).
        if [ -z "${_ko}" ]; then
            _ko="$(find "/lib/modules/${HOST_KVER}" \
                \( -name "${_mod}.${_ext}" -o -name "${_mod_dash}.${_ext}" \) \
                2>/dev/null | head -1 || true)"
        fi
        [ -z "${_ko}" ] && continue
        _rel="${_ko#${KERNEL_CACHE}/lib/modules/${HOST_KVER}/}"
        _rel="${_rel#/lib/modules/${HOST_KVER}/}"
        _subdir="${_mods_dir}/$(dirname "${_rel}")"
        mkdir -p "${_subdir}"
        _dest="${_subdir}/${_mod}.ko"
        if [ "${_ext}" = "ko.zst" ]; then
            zstd -d -q "${_ko}" -o "${_dest}" 2>/dev/null && _found=true && break || true
        elif [ "${_ext}" = "ko.xz" ]; then
            xz -dk --stdout "${_ko}" > "${_dest}" 2>/dev/null && _found=true && break || true
        else
            cp "${_ko}" "${_dest}" && _found=true && break || true
        fi
    done
    if [ "${_found}" = true ]; then
        echo "  ${_mod}: ok (module)"
        _mods_ok=$((_mods_ok + 1))
    else
        # Verify it's actually built into the kernel before silently continuing.
        # CONFIG name: underscores → uppercase, dm_mod → BLK_DEV_DM (special case).
        case "${_mod}" in
            dm_mod)   _cfg="CONFIG_BLK_DEV_DM" ;;
            loop)     _cfg="CONFIG_BLK_DEV_LOOP" ;;
            squashfs) _cfg="CONFIG_SQUASHFS" ;;
            *)        _cfg="CONFIG_$(printf '%s' "${_mod}" | tr 'a-z' 'A-Z')" ;;
        esac
        _kconfig="/boot/config-${HOST_KVER}"
        if grep -q "^${_cfg}=y" "${_kconfig}" 2>/dev/null; then
            echo "  ${_mod}: built-in (${_cfg}=y)"
        else
            echo "  WARN: ${_mod} not found as .ko and not confirmed built-in — dm-verity may fail at boot" >&2
        fi
    fi
done
depmod -b "${MINI_INITRD_DIR}" "${HOST_KVER}" 2>/dev/null && \
    echo "  depmod: ${_mods_ok} modules indexed for initrd" || true
fi  # end of Ubuntu-kernel module copy branch

# ── NIC firmware (mini-initrd) ────────────────────────────────────────────────
#
# PCIe NICs enumerated during early boot (before switch_root / pivot_root)
# probe while the initrd is the active root — they need firmware here too.
# CONFIG_FW_LOADER searches /lib/firmware/ of the current root at probe time,
# so no udev/mdev daemon is required as long as the blobs are present.
echo "==> Installing NIC firmware into mini-initrd..."
install_firmware_to "${MINI_INITRD_DIR}/lib/firmware"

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

# BASE_OPTS — shared by UKI cmdlines, ESP loader entries, and GRUB config.
VERITY_PARAM=""
if [ -n "${VERITY_ROOT_HASH}" ]; then
    VERITY_PARAM=" katana.verity_root=${VERITY_ROOT_HASH}"
fi
BASE_OPTS="console=tty1 console=ttyS0,115200${VERITY_PARAM} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana panic=10 loglevel=7 nokaslr init=/usr/local/bin/katana-loader"

# ── Step E2: Build UKI (Unified Kernel Images) ────────────────────────────────
#
# Talos-style: one .efi per boot personality, containing kernel + initrd +
# cmdline baked in as PE sections.  UEFI firmware or systemd-boot loads the
# .efi directly — no separate kernel/initrd files needed for UEFI boot.
# SecureBoot: sign the .efi with sbsign after this step (not done here yet).
#
# Tools: objcopy (binutils) + linuxx64.efi.stub (systemd-boot-efi)
# Output: dist/katana.efi (production), dist/katana-dev.efi (dev mode)

echo "==> Building UKI (Unified Kernel Images)..."

UKI_DIR="${BUILD_DIR}/uki"
UKI_BUILT=false
UKI_PROD="${UKI_DIR}/katana.efi"
UKI_DEV="${UKI_DIR}/katana-dev.efi"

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
else
    if ! rm -rf "${UKI_DIR}" 2>/dev/null; then
        sudo rm -rf "${UKI_DIR}" 2>/dev/null || mv "${UKI_DIR}" "${UKI_DIR}.stale.$$"
    fi
    mkdir -p "${UKI_DIR}"

    # os-release embedded in each UKI.
    _OSREL=$(mktemp /tmp/katana-osrel-XXXXXX)
    printf 'NAME="Katana OS"\nID=katana\nVERSION="%s"\nBUILD_ID="%s"\nPRETTY_NAME="Katana OS %s (%s)"\n' \
        "${VERSION}" "${GIT_SHA}" "${VERSION}" "${GIT_SHA}" > "${_OSREL}"

    # Build one UKI per boot personality.
    _make_uki() {
        local _label="$1" _cmdline="$2" _out="$3"
        local _cl; _cl=$(mktemp /tmp/katana-cl-XXXXXX)
        printf '%s' "${_cmdline}" > "${_cl}"
        objcopy \
            --add-section .osrel="${_OSREL}"  --change-section-vma .osrel=0x20000 \
            --add-section .cmdline="${_cl}"   --change-section-vma .cmdline=0x30000 \
            --add-section .linux="${KERNEL}"  --change-section-vma .linux=0x40000 \
            --add-section .initrd="${INITRD}" --change-section-vma .initrd=0x3000000 \
            "${EFISTUB}" "${_out}" 2>/dev/null \
            && echo "  UKI [${_label}]: $(du -sh "${_out}" | awk '{print $1}')" \
            || echo "  WARN: objcopy failed for ${_label}" >&2
        rm -f "${_cl}"
    }

    _BASE="${BASE_OPTS}"
    _make_uki "production" "${_BASE} panic=10"          "${UKI_PROD}"
    _make_uki "dev"        "${_BASE} katana.dev=1 katana.state.encrypt=0 panic=60" "${UKI_DEV}"

    rm -f "${_OSREL}"

    if [ -f "${UKI_PROD}" ]; then
        rm -f "${UKI_OUT}" 2>/dev/null || mv "${UKI_OUT}" "${UKI_OUT}.stale.$$" 2>/dev/null || true
        cp "${UKI_PROD}" "${UKI_OUT}"
        _DEV_OUT="${OUTPUT_DIR}/katana-dev.efi"
        rm -f "${_DEV_OUT}" 2>/dev/null || mv "${_DEV_OUT}" "${_DEV_OUT}.stale.$$" 2>/dev/null || true
        cp "${UKI_DEV}" "${_DEV_OUT}" 2>/dev/null || true
        UKI_BUILT=true
        echo "  → dist/katana.efi (production), dist/katana-dev.efi"
    fi
fi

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
    # ESP holds: systemd-boot + vmlinuz + initrd + loader entries. UKIs are NOT
    # embedded here — they are generated as standalone dist/ artifacts to avoid
    # tripling the ISO size (each UKI ≈ kernel+initrd ≈ 130 MiB).
    ESP_MB="$(( KERNEL_MB + INITRD_MB + 32 ))"
    [ "${ESP_MB}" -lt 64 ] && ESP_MB=64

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

    printf 'default        katana.conf\ntimeout        3\neditor         yes\nauto-firmware  yes\nconsole-mode   keep\n' \
        > "${IK_LOADER_CONF}"
    mcopy -i "${ESP_IMG}" "${IK_LOADER_CONF}" ::/loader/loader.conf

    # Production entry — slot is tracked internally by katactl upgrade, not shown to user.
    printf 'title   Katana OS\nlinux   /katana/vmlinuz\ninitrd  /katana/initrd\noptions %s\n' \
        "${BASE_OPTS}" > "${IK_ENTRY_CONF}"
    mcopy -i "${ESP_IMG}" "${IK_ENTRY_CONF}" ::/loader/entries/katana.conf

    # Dev mode entry — plain gRPC, no mTLS (for testing/recovery).
    printf 'title   Katana OS — DEV\nlinux   /katana/vmlinuz\ninitrd  /katana/initrd\noptions %s katana.dev=1 katana.state.encrypt=0 panic=60\n' \
        "${BASE_OPTS}" > "${IK_ENTRY_CONF}"
    mcopy -i "${ESP_IMG}" "${IK_ENTRY_CONF}" ::/loader/entries/katana-dev.conf

    mcopy -i "${ESP_IMG}" "${KERNEL}" ::/katana/vmlinuz
    mcopy -i "${ESP_IMG}" "${INITRD}" ::/katana/initrd

    # UKIs are NOT embedded in the ESP to keep the ISO manageable.
    # Each UKI (kernel + initrd) ≈ 130 MiB; 3 UKIs would add ~390 MiB.
    # They are available as standalone dist/ artifacts (dist/katana.efi etc.)
    # for use on dedicated UEFI USB sticks or Secure Boot deployments.
    # systemd-boot uses the loader/entries/*.conf + /katana/{vmlinuz,initrd} instead.
    if [ "${UKI_BUILT}" = true ]; then
        echo "  UKIs: dist/katana.efi / katana-dev.efi (standalone, not in ISO ESP)"
    fi

    ESP_BUILT=true
    echo "  systemd-boot ESP: ${ESP_IMG} (${ESP_MB} MiB) — entries: Katana OS, Katana OS DEV"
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
BASE_CMDLINE="earlycon=uart8250,io,0x3f8,115200 console=tty1 console=ttyS0,115200 loglevel=7 nokaslr init=/usr/local/bin/katana-loader"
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
# UKIs stay only inside the ESP image to avoid doubling the ISO size.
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
