#!/bin/sh
set -eu

ROOT="$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)"
BUILD_DIR="${BUILD_DIR:-build/_build}"
ROOTFS_DIR="${ROOTFS_DIR:-}"

cd "${ROOT}"

echo "==> fmt"
cargo fmt --all -- --check

echo "==> workspace check"
cargo check --workspace

echo "==> contract tests"
cargo test -p katana-common
cargo test -p katana-crypto
cargo test -p katana-pki
cargo test -p katana-api
cargo test -p katana-factory
cargo test -p katana-loader
cargo test -p katana-init
cargo test -p katana-installer
cargo test -p katana-storage
cargo test -p katana-network
cargo test -p katana-runtime
cargo test -p katanactl

echo "==> shell smoke syntax"
for script in \
    build/audit-rootfs.sh \
    build/kata-guest/build.sh \
    build/kata-guest/build-kernel.sh \
    build/kata-guest/check-kernel.sh \
    build/kata-guest/install.sh \
    build/render-kata-runtime-config.sh \
    hack/check-artifact-hygiene.sh \
    hack/check-production-panics.sh \
    hack/test-production-panics.sh \
    hack/check-release-infra-contracts.sh \
    hack/provision-tpm-ak.sh \
    hack/promote-factory-release.sh \
    hack/smoke-network-hotplug.sh \
    hack/smoke-factory-infra.sh \
    hack/smoke-tpm-quote.sh; do
    sh -n "${script}"
done

bash -n scripts/enroll-qemu-state.sh
bash -n scripts/test-qemu-e2e.sh

echo "==> artifact hygiene"
sh hack/check-artifact-hygiene.sh
REQUIRE_CLEAN_RELEASE_PROVENANCE=1 sh hack/check-artifact-hygiene.sh

echo "==> release infra contracts"
sh hack/check-release-infra-contracts.sh

echo "==> production panic hardening"
sh hack/test-production-panics.sh
sh hack/check-production-panics.sh

if [ -z "${ROOTFS_DIR}" ] && [ -d "${BUILD_DIR}/iso-rootfs" ]; then
    ROOTFS_DIR="${BUILD_DIR}/iso-rootfs"
elif [ -z "${ROOTFS_DIR}" ]; then
    ROOTFS_DIR="${BUILD_DIR}/rootfs"
fi

if [ -d "${ROOTFS_DIR}" ]; then
    echo "==> production rootfs audit"
    KATANA_IMAGE_VARIANT=production sh build/audit-rootfs.sh "${ROOTFS_DIR}"
else
    echo "WARN: rootfs not found at ${ROOTFS_DIR}; run make -C build os-assets to audit image contents" >&2
fi

echo "==> Talos-style local gates passed"
