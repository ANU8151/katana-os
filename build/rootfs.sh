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

KATANA_BINS="katana-init katana-api katana-gateway katana-trustd katana-scheduler \
               katana-runtime katana-storage katana-tenant katana-dashboard katactl"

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
default_vcpus: 1
default_memory_mb: 256
vsock_cid_base: 100
boot_timeout_ms: 2000
agent_sock_timeout_ms: 5000
RTEOF

# Placeholder files (populated at first boot or runtime)
touch "${ROOTFS}/etc/machine-id"
touch "${ROOTFS}/etc/resolv.conf"

# Binaries
mkdir -p "${ROOTFS}/usr/local/bin"
for bin in ${KATANA_BINS}; do
    cp "${CARGO_RELEASE}/${bin}" "${ROOTFS}/usr/local/bin/${bin}"
done

# External binaries (placeholders — these are downloaded in Dockerfile.builder)
for ext_bin in containerd virtiofsd; do
    if [ -f "${BUILD_DIR}/external/${ext_bin}" ]; then
        cp "${BUILD_DIR}/external/${ext_bin}" "${ROOTFS}/usr/local/bin/${ext_bin}"
    else
        echo "WARN: External binary not found: ${ext_bin} (placeholder created)" >&2
        touch "${ROOTFS}/usr/local/bin/${ext_bin}"
        chmod 0755 "${ROOTFS}/usr/local/bin/${ext_bin}"
    fi
done

# runtime-rs shim — extract from kata-static.tar.zst (static-pie, no glibc needed).
KATA_TAR="${BUILD_DIR}/external/kata-static.tar.zst"
if [ -f "${KATA_TAR}" ]; then
    zstdcat "${KATA_TAR}" | tar -xO \
        ./opt/kata/runtime-rs/bin/containerd-shim-kata-v2 \
        > "${ROOTFS}/usr/local/bin/containerd-shim-kata-v2" 2>/dev/null
    chmod 0755 "${ROOTFS}/usr/local/bin/containerd-shim-kata-v2"
elif [ -f "${BUILD_DIR}/external/containerd-shim-kata-v2" ]; then
    cp "${BUILD_DIR}/external/containerd-shim-kata-v2" "${ROOTFS}/usr/local/bin/containerd-shim-kata-v2"
else
    echo "WARN: containerd-shim-kata-v2 not found (placeholder created)" >&2
    touch "${ROOTFS}/usr/local/bin/containerd-shim-kata-v2"
    chmod 0755 "${ROOTFS}/usr/local/bin/containerd-shim-kata-v2"
fi

# Kata guest kernel + initrd
# NOTE: /usr/lib/ not /var/lib/ — STATE ext4 is mounted at /var/lib/katana at
# boot and would hide files placed there before the mount.
mkdir -p "${ROOTFS}/usr/lib/katana/kernel"
if [ -f "${BUILD_DIR}/external/kata-vmlinux.bin" ]; then
    cp "${BUILD_DIR}/external/kata-vmlinux.bin" "${ROOTFS}/usr/lib/katana/kernel/vmlinux.bin"
    echo "  bundled: kata guest kernel ($(du -sh "${BUILD_DIR}/external/kata-vmlinux.bin" | awk '{print $1}'))"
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

# Fallback /etc/resolv.conf for before DHCP provides DNS.
cat > "${ROOTFS}/etc/resolv.conf" << 'DNSEOF'
nameserver 8.8.8.8
nameserver 8.8.4.4
DNSEOF

# ── Step C3: Bundle network firmware ─────────────────────────────────────────
# Copy firmware blobs listed in firmware.list into /lib/firmware/ so NIC
# drivers (r8169, bnx2x, igc, …) can load them at boot without udev.
#
# Source priority:
#   1. _build/external/linux-firmware-extract/lib/firmware  (iso.sh cache — instant)
#   2. /lib/firmware on the build host  (linux-firmware package — instant if installed)
#
# Silently skips if neither source is available; a warning is printed so CI
# builders can diagnose the gap (apt-get install linux-firmware on the host fixes it).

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
        if [ -d "${_FW_SRC}/${_fw_entry}" ]; then
            mkdir -p "${ROOTFS}/lib/firmware/$(dirname "${_fw_entry}")"
            cp -r "${_FW_SRC}/${_fw_entry}" "${ROOTFS}/lib/firmware/$(dirname "${_fw_entry}")/"
            _fw_n="$(ls "${_FW_SRC}/${_fw_entry}" | wc -l)"
            echo "  bundled: ${_fw_entry}/ (${_fw_n} files)"
        else
            echo "  WARN: firmware ${_fw_entry} not found in source — skipping" >&2
        fi
    done < "${_FIRMWARE_LIST}"
elif [ ! -f "${_FIRMWARE_LIST}" ]; then
    echo "  INFO: no firmware.list found — skipping firmware bundle"
else
    echo "  WARN: no firmware source found (install linux-firmware on host) — skipping" >&2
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

# ── Step E: Verify no glibc linkage ─────────────────────────────────────────

echo "==> Verifying static linkage..."
LINK_FAIL=0
for bin_path in "${ROOTFS}"/usr/local/bin/*; do
    if [ -s "${bin_path}" ] && file "${bin_path}" | grep -q "ELF"; then
        LDD_OUT="$(ldd "${bin_path}" 2>&1 || true)"
        if echo "${LDD_OUT}" | grep -q "libc.so\|libgcc_s\|libpthread\|libdl\|libm.so"; then
            echo "ERROR: ${bin_path} links to glibc:" >&2
            echo "${LDD_OUT}" >&2
            LINK_FAIL=1
        fi
    fi
done
if [ "${LINK_FAIL}" -eq 1 ]; then
    echo "ERROR: Binaries must be statically linked (musl). Aborting." >&2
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
