#!/bin/sh
# IronKata OS — Rootfs construction script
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

IRONKATA_BINS="ironkata-init ironkata-api ironkata-gateway ironkata-scheduler \
               ironkata-runtime ironkata-storage ironkata-tenant ikata"

for bin in ${IRONKATA_BINS}; do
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
mkdir -p "${ROOTFS}/etc/ironkata"

# Default API config
cat > "${ROOTFS}/etc/ironkata/api.yaml" << 'APIEOF'
# IronKata API server configuration
listen_addr: "[::]:50051"
tls:
  cert_path: /var/lib/ironkata/pki/server.crt
  key_path: /var/lib/ironkata/pki/server.key
  ca_path: /var/lib/ironkata/pki/ca.crt
  client_auth: true
allowed_client_cns: []
dev_mode: false
APIEOF

# Default runtime config
cat > "${ROOTFS}/etc/ironkata/runtime.yaml" << 'RTEOF'
# IronKata runtime-rs configuration
kernel_path: /usr/lib/ironkata/kernel/vmlinux.bin
initrd_path: /usr/lib/ironkata/kernel/initrd.img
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
for bin in ${IRONKATA_BINS}; do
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
# NOTE: /usr/lib/ not /var/lib/ — STATE ext4 is mounted at /var/lib/ironkata at
# boot and would hide files placed there before the mount.
mkdir -p "${ROOTFS}/usr/lib/ironkata/kernel"
if [ -f "${BUILD_DIR}/external/kata-vmlinux.bin" ]; then
    cp "${BUILD_DIR}/external/kata-vmlinux.bin" "${ROOTFS}/usr/lib/ironkata/kernel/vmlinux.bin"
    echo "  bundled: kata guest kernel ($(du -sh "${BUILD_DIR}/external/kata-vmlinux.bin" | awk '{print $1}'))"
else
    echo "WARN: Kata guest kernel not found (placeholder created)" >&2
    touch "${ROOTFS}/usr/lib/ironkata/kernel/vmlinux.bin"
fi
if [ -f "${BUILD_DIR}/external/kata-initrd.img" ]; then
    cp "${BUILD_DIR}/external/kata-initrd.img" "${ROOTFS}/usr/lib/ironkata/kernel/initrd.img"
    echo "  bundled: kata guest initrd ($(du -sh "${BUILD_DIR}/external/kata-initrd.img" | awk '{print $1}'))"
else
    echo "WARN: Kata guest initrd not found (placeholder created)" >&2
    touch "${ROOTFS}/usr/lib/ironkata/kernel/initrd.img"
fi

# Runtime directories (empty, populated at runtime)
mkdir -p "${ROOTFS}/var/lib/ironkata/tenants"
mkdir -p "${ROOTFS}/var/lib/ironkata/pki"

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
cat > "${ROOTFS}/etc/ironkata/build-info.json" << BIEOF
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
mksquashfs "${ROOTFS}" "${OUTPUT}" \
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
