# Katana OS — Top-level build orchestration
# Usage: make all | make kernel | make rootfs | make image | make katanactl | make clean | make sign

SHELL := /bin/sh

# ── Configuration ────────────────────────────────────────────────────────────

ARCH           ?= x86_64
KERNEL_VERSION ?= 6.12.47
RUST_TARGET    ?= x86_64-unknown-linux-musl
OUTPUT_DIR     ?= dist
BUILD_DIR      ?= _build
KATANA_IMAGE_VARIANT ?= production
export KATANA_IMAGE_VARIANT

# Derive major version number for kernel.org URL path (v6.x, v7.x, …).
KERNEL_MAJOR    = $(firstword $(subst ., ,$(KERNEL_VERSION)))

# Source epoch for reproducible builds (seconds since Unix epoch).
# Override with: make all SOURCE_DATE_EPOCH=1700000000
SOURCE_DATE_EPOCH ?= $(shell git log -1 --format=%ct 2>/dev/null || date +%s)
export SOURCE_DATE_EPOCH

WORKSPACE_ROOT := $(shell cd .. && pwd)
override export KATANA_GIT_SHA := $(or $(strip $(KATANA_GIT_SHA)),$(shell git rev-parse --short=12 HEAD 2>/dev/null || echo dev))
override export KATANA_BUILD_DATE := $(or $(strip $(KATANA_BUILD_DATE)),$(shell date -u +%Y-%m-%dT%H:%M:%SZ 2>/dev/null || echo unknown))
KATANA_BUILD_ARGS = --build-arg KATANA_GIT_SHA --build-arg KATANA_BUILD_DATE
# When invoked via sudo, HOME points to /root — use the invoking user's home.
REAL_HOME      := $(shell getent passwd $${SUDO_USER:-$$USER} | cut -d: -f6)
CARGO          ?= $(REAL_HOME)/.cargo/bin/cargo
export CARGO
export RUSTUP_HOME ?= $(REAL_HOME)/.rustup
export CARGO_HOME  ?= $(REAL_HOME)/.cargo
export CARGO_TARGET_DIR ?= $(WORKSPACE_ROOT)/target
KERNEL_TARBALL  = linux-$(KERNEL_VERSION).tar.xz
KERNEL_URL      = https://cdn.kernel.org/pub/linux/kernel/v$(KERNEL_MAJOR).x/$(KERNEL_TARBALL)
KERNEL_DIR      = $(BUILD_DIR)/linux-$(KERNEL_VERSION)
ROOTFS_DIR      = $(BUILD_DIR)/rootfs
ISO_ROOTFS_DIR  = $(BUILD_DIR)/iso-rootfs
SQUASHFS        = $(BUILD_DIR)/rootfs.squashfs
IMAGE           = $(OUTPUT_DIR)/katana.img

# Binaries embedded in Katana OS images. katanactl is a separate operator CLI
# and is built by the `katanactl` / `katanactl-dist` targets, not by ISO builds.
KATANA_BINS = katana-machine katana-pki katana-network katana-api katana-gateway katana-trustd katana-loader
KATANA_OS_PACKAGES = katana-init katana-pki katana-network katana-api katana-gateway katana-trustd katana-loader

CARGO_RELEASE = $(CARGO_TARGET_DIR)/$(RUST_TARGET)/release

# ── External runtime binary versions (pinned for reproducible builds) ─────────

CONTAINERD_VERSION ?= 1.7.22
VIRTIOFSD_VERSION  ?= v1.13.3
include kata-guest/versions.env
VIRTIOFSD_URL      ?= https://gitlab.com/-/project/21523468/uploads/2da76a374dc47de1cf0186724845d5e1/virtiofsd-v1.13.3.zip
KATA_STATIC_URL    ?= https://github.com/kata-containers/kata-containers/releases/download/$(KATA_VERSION)/kata-static-$(KATA_VERSION)-amd64.tar.zst

# ── Phony targets ────────────────────────────────────────────────────────────

.PHONY: all builder-image kernel kernel-image kernel-clean rootfs image os-assets audit-rootfs talos-gates iso uki disk verity-info katanactl katanactl-dist katanactl-windows clean sign check qemu-uefi qemu-bios fetch-external factory-assets factory-dist factory-dist-raw factory-dist-all factory-registry-login factory-base-image factory-publish-base factory-imager factory-publish-imager factory-publish-installer factory-publish-release

all: kernel rootfs iso disk katanactl-dist
	@echo "==> Katana build complete. Image: $(IMAGE)"

ISO = $(OUTPUT_DIR)/katana.iso

# Local factory development keys. Override both values for any non-development
# build; the defaults exist only so QEMU/metal integration artifacts are
# reproducible without secret management.
FACTORY_BASE_VERSION ?= v0.1.0
FACTORY_SOURCE_SIGNING_KEY_HEX ?= 1111111111111111111111111111111111111111111111111111111111111111
FACTORY_OUTPUT_SIGNING_KEY_HEX ?= 2222222222222222222222222222222222222222222222222222222222222222
OFFLINE_INSTALLER_SIGNING_KEY_HEX ?=
FACTORY_ASSET_DIR = $(BUILD_DIR)/../_factory/assets
FACTORY_SCHEMATIC_DIR = $(BUILD_DIR)/../_factory/input
FACTORY_REGISTRY_HOST ?= ghcr.io
FACTORY_REGISTRY_NAMESPACE ?= anu8151
FACTORY_REGISTRY ?= $(FACTORY_REGISTRY_HOST)/$(FACTORY_REGISTRY_NAMESPACE)
FACTORY_BASE_IMAGE ?= $(FACTORY_REGISTRY)/katana:$(FACTORY_BASE_VERSION)
FACTORY_IMAGER_IMAGE ?= $(FACTORY_REGISTRY)/katana-imager:$(FACTORY_BASE_VERSION)

# ── Check (lint + test) ──────────────────────────────────────────────────────

check:
	cd $(WORKSPACE_ROOT) && $(CARGO) fmt --check
	cd $(WORKSPACE_ROOT) && $(CARGO) clippy --workspace -- -D warnings
	cd $(WORKSPACE_ROOT) && $(CARGO) test --workspace
	cd $(WORKSPACE_ROOT) && $(CARGO) audit --deny warnings

audit-rootfs:
	chmod +x audit-rootfs.sh
	@if [ -d "$(ISO_ROOTFS_DIR)" ]; then \
		./audit-rootfs.sh "$(ISO_ROOTFS_DIR)"; \
	else \
		./audit-rootfs.sh "$(ROOTFS_DIR)"; \
	fi

talos-gates:
	cd $(WORKSPACE_ROOT) && sh hack/ci-talos-gates.sh

# ── Rust binaries ────────────────────────────────────────────────────────────

$(CARGO_RELEASE)/%: FORCE
	cd $(WORKSPACE_ROOT) && $(CARGO) build --release --target $(RUST_TARGET) $(foreach pkg,$(KATANA_OS_PACKAGES),-p $(pkg))

FORCE:

.PHONY: rust-binaries
rust-binaries:
	cd $(WORKSPACE_ROOT) && $(CARGO) build --release --target $(RUST_TARGET) $(foreach pkg,$(KATANA_OS_PACKAGES),-p $(pkg))

katanactl:
	@mkdir -p $(OUTPUT_DIR)
	cd $(WORKSPACE_ROOT) && $(CARGO) build -p katanactl --release --target $(RUST_TARGET)
	cp $(CARGO_RELEASE)/katanactl $(OUTPUT_DIR)/katanactl
	llvm-strip --strip-all $(OUTPUT_DIR)/katanactl 2>/dev/null || strip $(OUTPUT_DIR)/katanactl
	@echo "==> CLI binary: $(OUTPUT_DIR)/katanactl"

# ── katanactl cross-platform distribution builds ───────────────────────────────
#
# Builds katanactl for Linux (musl amd64 + arm64) and Windows (amd64).
# macOS binaries are built in CI via native GitHub Actions runners (macos-13/14).
#
# Requirements:
#   cargo install cargo-zigbuild
#   # zig: download from https://ziglang.org/download/ and add to PATH
#   rustup target add aarch64-unknown-linux-musl x86_64-pc-windows-gnu
#
# Usage: make katanactl-dist
# Output: dist/katanactl-linux-amd64  dist/katanactl-linux-arm64
#         dist/katanactl-windows-amd64.exe

ZIG ?= zig

# ── katanactl Windows binary (plain mingw-w64 cross-compilation) ───────────────
#
# Simpler alternative to katanactl-dist for producing just the Windows binary.
# Requires: apt install gcc-mingw-w64-x86-64
# Usage: make katanactl-windows
# Output: dist/katanactl.exe

katanactl-windows:
	@echo "==> Adding Rust target x86_64-pc-windows-gnu..."
	$(REAL_HOME)/.cargo/bin/rustup target add x86_64-pc-windows-gnu
	@echo "==> Cross-compiling katanactl for Windows..."
	cd $(WORKSPACE_ROOT) && AWS_LC_SYS_NO_JITTER_ENTROPY=1 $(CARGO) build -p katanactl --release \
		--target x86_64-pc-windows-gnu
	@mkdir -p $(OUTPUT_DIR)
	cp $(WORKSPACE_ROOT)/target/x86_64-pc-windows-gnu/release/katanactl.exe \
		$(OUTPUT_DIR)/katanactl.exe
	@echo "==> katanactl.exe ready: $(OUTPUT_DIR)/katanactl.exe  ($$(du -sh $(OUTPUT_DIR)/katanactl.exe | cut -f1))"

katanactl-dist:
	@mkdir -p $(OUTPUT_DIR)
	@echo "==> Building katanactl distribution binaries..."

	@# Linux amd64 — static musl (no zigbuild needed)
	cd $(WORKSPACE_ROOT) && $(CARGO) build -p katanactl --release \
		--target x86_64-unknown-linux-musl
	strip $(WORKSPACE_ROOT)/target/x86_64-unknown-linux-musl/release/katanactl \
		2>/dev/null || true
	cp $(WORKSPACE_ROOT)/target/x86_64-unknown-linux-musl/release/katanactl \
		$(OUTPUT_DIR)/katanactl-linux-amd64
	@echo "  linux-amd64  OK  $$(du -sh $(OUTPUT_DIR)/katanactl-linux-amd64 | cut -f1)"

	@# Linux arm64 — static musl via zigbuild
	cd $(WORKSPACE_ROOT) && $(CARGO) zigbuild -p katanactl --release \
		--target aarch64-unknown-linux-musl
	cp $(WORKSPACE_ROOT)/target/aarch64-unknown-linux-musl/release/katanactl \
		$(OUTPUT_DIR)/katanactl-linux-arm64
	@echo "  linux-arm64  OK  $$(du -sh $(OUTPUT_DIR)/katanactl-linux-arm64 | cut -f1)"

	@# Windows amd64 — PE32+ via zigbuild
	cd $(WORKSPACE_ROOT) && AWS_LC_SYS_NO_JITTER_ENTROPY=1 $(CARGO) zigbuild -p katanactl --release \
		--target x86_64-pc-windows-gnu
	cp $(WORKSPACE_ROOT)/target/x86_64-pc-windows-gnu/release/katanactl.exe \
		$(OUTPUT_DIR)/katanactl-windows-amd64.exe
	@echo "  windows-amd64 OK  $$(du -sh $(OUTPUT_DIR)/katanactl-windows-amd64.exe | cut -f1)"

	@echo ""
	@echo "==> katanactl distribution binaries:"
	@ls -lh $(OUTPUT_DIR)/katanactl-*
	@echo ""
	@echo "  macOS binaries: push a v* tag → GitHub Actions builds darwin-amd64/arm64"

# ── Kernel (host build — requires kernel build tools on host) ─────────────────
#
# Downloads Linux $(KERNEL_VERSION) from kernel.org, applies Katana's config,
# and compiles bzImage.  Prefer `make kernel-image` (Docker) for reproducibility.
#
# Prerequisites (Ubuntu/Debian):
#   sudo apt install build-essential bc flex bison libssl-dev libelf-dev pahole

kernel: $(BUILD_DIR)/vmlinuz
	@echo "==> Katana kernel: $(BUILD_DIR)/vmlinuz  ($(KERNEL_VERSION)-katana)"
	@du -sh $(BUILD_DIR)/vmlinuz

$(BUILD_DIR)/vmlinuz: $(KERNEL_DIR)/.config
	@echo "==> Compiling kernel $(KERNEL_VERSION)-katana..."
	$(MAKE) -C $(KERNEL_DIR) ARCH=$(ARCH) -j$$(nproc) bzImage
	cp $(KERNEL_DIR)/arch/$(ARCH)/boot/bzImage $@
	cp $(KERNEL_DIR)/System.map $(BUILD_DIR)/System.map 2>/dev/null || true
	@echo "==> bzImage: $$(du -sh $@ | cut -f1)"

$(KERNEL_DIR)/.config: kernel.config | $(KERNEL_DIR)
	cp kernel.config $(KERNEL_DIR)/.config
	$(MAKE) -C $(KERNEL_DIR) ARCH=$(ARCH) olddefconfig
	@for opt in CONFIG_VIRTUALIZATION CONFIG_MMU CONFIG_IA32_FEAT_CTL CONFIG_KVM CONFIG_KVM_X86 CONFIG_KVM_COMMON CONFIG_KVM_INTEL CONFIG_KVM_AMD CONFIG_PREEMPT_NOTIFIERS CONFIG_MMU_NOTIFIER CONFIG_VHOST CONFIG_VHOST_NET CONFIG_VHOST_VSOCK CONFIG_TCG_TPM CONFIG_TCG_CRB CONFIG_TCG_TIS CONFIG_ACPI_BUTTON CONFIG_INPUT_EVDEV CONFIG_HYPERV CONFIG_HYPERV_UTILS; do \
		if ! grep -qx "$$opt=y" $(KERNEL_DIR)/.config; then \
			echo "ERROR: $$opt must be built into the Katana kernel (=y), not disabled or modular"; \
			exit 1; \
		fi; \
	done
	@if grep -qx "CONFIG_MODULES=y" $(KERNEL_DIR)/.config; then \
		echo "ERROR: CONFIG_MODULES must remain disabled for the immutable Katana kernel"; \
		exit 1; \
	fi

$(KERNEL_DIR): | $(BUILD_DIR)
	@if [ ! -f "$(BUILD_DIR)/$(KERNEL_TARBALL)" ]; then \
		echo "==> Downloading linux-$(KERNEL_VERSION).tar.xz..."; \
		curl -fSL -o "$(BUILD_DIR)/$(KERNEL_TARBALL)" "$(KERNEL_URL)"; \
		echo "  downloaded: $$(du -sh $(BUILD_DIR)/$(KERNEL_TARBALL) | cut -f1)"; \
	fi
	@echo "==> Extracting kernel sources..."
	tar xf "$(BUILD_DIR)/$(KERNEL_TARBALL)" -C "$(BUILD_DIR)"
	@echo "  extracted: $(KERNEL_DIR)"

$(BUILD_DIR):
	mkdir -p $(BUILD_DIR)

# ── Kernel (Docker build — reproducible, no host deps needed) ─────────────────
#
# Builds the kernel inside an Alpine container.  Output is placed in
# $(BUILD_DIR)/vmlinuz (same as the host build) so `make iso` can use it.
#
# Prerequisites: docker (with BuildKit enabled)
#
# Usage:
#   make kernel-image                        # build and extract to _build/vmlinuz
#   make kernel-image KERNEL_VERSION=6.12.50 # override version

KERNEL_OUT_DIR = $(BUILD_DIR)/kernel-out

kernel-image:
	@echo "==> Building Katana kernel $(KERNEL_VERSION)-katana in Docker..."
	@mkdir -p $(KERNEL_OUT_DIR)
	DOCKER_BUILDKIT=1 docker build \
	  --build-arg KERNEL_VERSION=$(KERNEL_VERSION) \
	  --file kernel/Dockerfile \
	  --output type=local,dest=$(KERNEL_OUT_DIR) \
	  .
	@cp $(KERNEL_OUT_DIR)/vmlinuz $(BUILD_DIR)/vmlinuz
	@cp $(KERNEL_OUT_DIR)/System.map $(BUILD_DIR)/System.map 2>/dev/null || true
	@echo "==> Katana kernel ready: $(BUILD_DIR)/vmlinuz  ($$(du -sh $(BUILD_DIR)/vmlinuz | cut -f1))"

# Remove only kernel build artifacts (keep downloaded tarball for speed).
kernel-clean:
	rm -rf $(KERNEL_DIR) $(KERNEL_OUT_DIR) $(BUILD_DIR)/vmlinuz $(BUILD_DIR)/System.map
	@echo "==> Kernel build artifacts removed (tarball kept in $(BUILD_DIR)/)"

# ── Rootfs ───────────────────────────────────────────────────────────────────

rootfs: $(SQUASHFS)
	@echo "==> Rootfs built: $(SQUASHFS)"

$(SQUASHFS): rust-binaries rootfs.sh fetch-external
	./rootfs.sh $(WORKSPACE_ROOT) $(RUST_TARGET) $(BUILD_DIR) $(SQUASHFS) $(KERNEL_VERSION)

# ── Kata guest kernel + initrd ───────────────────────────────────────────────

.PHONY: kata-guest-artifacts
kata-guest-artifacts: fetch-external

# ── Disk image ───────────────────────────────────────────────────────────────

image: disk
	cp $(OUTPUT_DIR)/katana-disk.img $(IMAGE)
	@echo "==> Disk image alias: $(IMAGE) (canonical disk builder)"

$(OUTPUT_DIR):
	mkdir -p $(OUTPUT_DIR)

# ── STATE disk (persistent data partition for QEMU testing) ──────────────────
#
# Creates a 512 MiB raw ext4 image labeled KATANA_STATE.
# Pass to QEMU with: -drive file=dist/state.img,if=virtio,format=raw
# katana-machine detects it as /dev/vdb and mounts it at /var/lib/katana.

STATE_DISK ?= $(OUTPUT_DIR)/state.img
STATE_SIZE_MB ?= 512

.PHONY: state-disk
state-disk:
	@mkdir -p $(OUTPUT_DIR)
	@if [ -f "$(STATE_DISK)" ]; then \
		echo "==> STATE disk already exists: $(STATE_DISK)"; \
	else \
		echo "==> Creating STATE disk: $(STATE_DISK) ($(STATE_SIZE_MB) MiB)"; \
		dd if=/dev/zero of="$(STATE_DISK)" bs=1M count=$(STATE_SIZE_MB) status=progress; \
		mkfs.ext4 -L KATANA_STATE -F "$(STATE_DISK)"; \
		echo "==> STATE disk ready: $(STATE_DISK)"; \
	fi

.PHONY: clean-state
clean-state:
	rm -f $(STATE_DISK)
	@echo "==> STATE disk removed."

# ── Fetch external runtime binaries ──────────────────────────────────────────
#
# Downloads containerd, virtiofsd, and kata-static.tar.zst from upstream releases
# and caches them in $(BUILD_DIR)/external/.
# These are required for workload runtime (microVM creation).
# Run once before building the ISO: make fetch-external && make iso

fetch-external:
	@mkdir -p $(BUILD_DIR)/external
	@echo "==> Fetching external runtime binaries..."
	@command -v zstd >/dev/null 2>&1 || { \
		echo "ERROR: zstd is required to unpack kata-static-$(KATA_VERSION)-amd64.tar.zst" >&2; \
		exit 1; \
	}
	@echo "  Cleaning empty or HTML error downloads from $(BUILD_DIR)/external..."
	@find "$(BUILD_DIR)/external" -maxdepth 1 -type f -size 0 -delete
	@rm -f "$(BUILD_DIR)/external/virtiofsd.zip" "$(BUILD_DIR)/external/kata-static.tar.gz" "$(BUILD_DIR)/external/kata-static.tar.xz"
	@rm -f "$(BUILD_DIR)/external/cloud-hypervisor" "$(BUILD_DIR)/external/qemu-system-x86_64" "$(BUILD_DIR)/external/firecracker" "$(BUILD_DIR)/external/dragonball"
	@for f in "$(BUILD_DIR)/external"/*.zip "$(BUILD_DIR)/external"/*.tar.gz "$(BUILD_DIR)/external"/*.tar.xz "$(BUILD_DIR)/external"/*.tar.zst; do \
		[ -f "$$f" ] || continue; \
		if file "$$f" | grep -qiE 'HTML|ASCII text|Unicode text'; then \
			echo "    removing corrupt download: $$f"; \
			rm -f "$$f"; \
		fi; \
	done
	@if [ "$$(cat "$(BUILD_DIR)/external/virtiofsd.version" 2>/dev/null || true)" != "$(VIRTIOFSD_VERSION)" ]; then \
		rm -f "$(BUILD_DIR)/external/virtiofsd" "$(BUILD_DIR)/external/virtiofsd.zip"; \
	fi
	@if [ "$$(cat "$(BUILD_DIR)/external/kata-static.version" 2>/dev/null || true)" != "$(KATA_VERSION)" ]; then \
		rm -f "$(BUILD_DIR)/external/kata-static.tar.xz" "$(BUILD_DIR)/external/kata-static.tar.zst" \
		      "$(BUILD_DIR)/external/containerd-shim-kata-v2" "$(BUILD_DIR)/external/kata-runtime" \
		      "$(BUILD_DIR)/external/kata-vmlinux.bin" \
		      "$(BUILD_DIR)/external/kata-initrd.img" "$(BUILD_DIR)/external/kata-image.img" \
		      "$(BUILD_DIR)/external/kata-root-hash.txt" \
		      "$(BUILD_DIR)/external/configuration-dragonball.toml"; \
		chmod -R u+w "$(BUILD_DIR)/external/opt" 2>/dev/null || true; \
		rm -rf "$(BUILD_DIR)/external/opt" 2>/dev/null || true; \
	fi
	@# ── containerd ────────────────────────────────────────────────────────────
	@set -e; \
	if [ ! -s "$(BUILD_DIR)/external/containerd" ] || [ ! -s "$(BUILD_DIR)/external/ctr" ]; then \
		if [ ! -s "$(BUILD_DIR)/external/containerd.tar.gz" ]; then \
			echo "  Downloading containerd v$(CONTAINERD_VERSION)..."; \
			curl -fSL \
			  "https://github.com/containerd/containerd/releases/download/v$(CONTAINERD_VERSION)/containerd-static-$(CONTAINERD_VERSION)-linux-amd64.tar.gz" \
			  -o "$(BUILD_DIR)/external/containerd.tar.gz"; \
		fi; \
		tar -xzf "$(BUILD_DIR)/external/containerd.tar.gz" \
		  -C "$(BUILD_DIR)/external/" \
		  --strip-components=1 bin/containerd bin/ctr; \
		echo "  containerd v$(CONTAINERD_VERSION): ok"; \
	else \
		echo "  containerd and ctr: already present ($(BUILD_DIR)/external)"; \
	fi
	@# ── virtiofsd ─────────────────────────────────────────────────────────────
	@if [ ! -f "$(BUILD_DIR)/external/virtiofsd" ]; then \
		echo "  Downloading virtiofsd $(VIRTIOFSD_VERSION)..."; \
		rm -rf "$(BUILD_DIR)/external/virtiofsd-unzip" "$(BUILD_DIR)/external/virtiofsd.zip"; \
		curl -fSL "$(VIRTIOFSD_URL)" -o "$(BUILD_DIR)/external/virtiofsd.zip"; \
		unzip -q "$(BUILD_DIR)/external/virtiofsd.zip" \
		  -d "$(BUILD_DIR)/external/virtiofsd-unzip"; \
		find "$(BUILD_DIR)/external/virtiofsd-unzip" \( -name "virtiofsd" -o -name "virtiofsd-*" \) -type f \
		  | head -1 | xargs -I{} cp -f {} "$(BUILD_DIR)/external/virtiofsd"; \
		test -s "$(BUILD_DIR)/external/virtiofsd"; \
		chmod 0755 "$(BUILD_DIR)/external/virtiofsd"; \
		rm -rf "$(BUILD_DIR)/external/virtiofsd-unzip" "$(BUILD_DIR)/external/virtiofsd.zip"; \
		echo "$(VIRTIOFSD_VERSION)" > "$(BUILD_DIR)/external/virtiofsd.version"; \
		echo "  virtiofsd $(VIRTIOFSD_VERSION): ok"; \
	else \
		echo "  virtiofsd: already present ($(BUILD_DIR)/external/virtiofsd)"; \
	fi
	@# ── kata-static (runtime-rs shim + guest kernel + initrd) ─────────────────
	@set -e; \
	archive="$(BUILD_DIR)/external/kata-static.tar.zst"; \
	if [ ! -s "$$archive" ]; then \
		echo "  Downloading kata-containers v$(KATA_VERSION)..."; \
		download="$$(mktemp "$$archive.XXXXXX")"; \
		trap 'rm -f "$$download"' EXIT INT TERM; \
		curl -fSL --retry 2 "$(KATA_STATIC_URL)" -o "$$download"; \
		printf '%s  %s\n' "$(KATA_STATIC_SHA256)" "$$download" | sha256sum -c -; \
		chmod 0644 "$$download"; \
		mv -f "$$download" "$$archive"; \
		echo "$(KATA_VERSION)" > "$(BUILD_DIR)/external/kata-static.version"; \
		echo "  kata-static v$(KATA_VERSION): ok"; \
	else \
		echo "  kata-static: already present ($$archive)"; \
	fi
	sh ./kata-guest/build.sh "$(BUILD_DIR)"
	@echo "==> fetch-external done. Contents of $(BUILD_DIR)/external/:"
	@ls -lh "$(BUILD_DIR)/external/" 2>/dev/null | grep -v '^total'

# ── ISO (test image — hybrid BIOS+EFI) ───────────────────────────────────────

os-assets: rust-binaries $(BUILD_DIR)/vmlinuz fetch-external
	chmod +x iso.sh
	KATA_VERSION="$(KATA_VERSION)" KATANA_ASSETS_ONLY=1 ./iso.sh $(WORKSPACE_ROOT) $(RUST_TARGET) $(BUILD_DIR) $(OUTPUT_DIR) $(BUILD_DIR)/vmlinuz
	$(MAKE) audit-rootfs
	@echo "==> OS assets: $(BUILD_DIR)/{vmlinuz,katana.initrd,rootfs.squashfs,rootfs.squashfs.verity}"

iso: rust-binaries $(BUILD_DIR)/vmlinuz fetch-external
	chmod +x iso.sh
	@KEY="$(OFFLINE_INSTALLER_SIGNING_KEY_HEX)"; \
	if [ -z "$$KEY" ]; then KEY="$$(openssl rand -hex 32)"; fi; \
	KATA_VERSION="$(KATA_VERSION)" KATANA_OFFLINE_INSTALLER_SIGNING_KEY_HEX="$$KEY" ./iso.sh $(WORKSPACE_ROOT) $(RUST_TARGET) $(BUILD_DIR) $(OUTPUT_DIR) $(BUILD_DIR)/vmlinuz
	$(MAKE) audit-rootfs
	@echo "==> ISO: $(ISO)"

# Development ISO — GRUB defaults to DEV MODE (no mTLS, plain gRPC).
# Usage: make dev-iso
dev-iso: rust-binaries $(BUILD_DIR)/vmlinuz fetch-external
	chmod +x iso.sh
	@KEY="$(OFFLINE_INSTALLER_SIGNING_KEY_HEX)"; \
	if [ -z "$$KEY" ]; then KEY="$$(openssl rand -hex 32)"; fi; \
	IK_DEV_ISO=1 KATA_VERSION="$(KATA_VERSION)" KATANA_OFFLINE_INSTALLER_SIGNING_KEY_HEX="$$KEY" ./iso.sh $(WORKSPACE_ROOT) $(RUST_TARGET) $(BUILD_DIR) $(OUTPUT_DIR) $(BUILD_DIR)/vmlinuz
	@echo "==> DEV ISO: $(ISO)"

# ── systemd-boot ESP info ─────────────────────────────────────────────────────
#
# iso.sh builds a FAT32 ESP image (boot/esp.img inside the ISO) containing
# systemd-boot + the single canonical Type #2 UKI at EFI/Linux/katana.efi.
# disk.sh installs systemd-boot directly onto the EFI System Partition.

uki: iso
	@if [ -f "$(BUILD_DIR)/esp.img" ]; then \
		echo "==> systemd-boot ESP: $(BUILD_DIR)/esp.img ($(shell du -sh $(BUILD_DIR)/esp.img | awk '{print $$1}'))"; \
		echo "    UKI: EFI/Linux/katana.efi"; \
	else \
		echo "==> systemd-boot ESP not built (install systemd-boot: apt install systemd-boot)"; \
	fi

# ── UEFI QEMU test (systemd-boot path) ───────────────────────────────────────

qemu-uefi: iso
	@if [ ! -f "/usr/share/ovmf/OVMF.fd" ] && [ ! -f "/usr/share/OVMF/OVMF_CODE.fd" ] && { [ ! -f "/usr/share/OVMF/OVMF_CODE_4M.fd" ] || [ ! -f "/usr/share/OVMF/OVMF_VARS_4M.fd" ]; }; then \
		echo "ERROR: OVMF not found — install: apt install ovmf"; exit 1; \
	fi
	@OVMF_ARGS=""; \
	if [ -f "/usr/share/OVMF/OVMF_CODE_4M.fd" ] && [ -f "/usr/share/OVMF/OVMF_VARS_4M.fd" ]; then \
		cp "/usr/share/OVMF/OVMF_VARS_4M.fd" "$(BUILD_DIR)/OVMF_VARS_4M.fd"; \
		OVMF_ARGS="-drive if=pflash,format=raw,readonly=on,file=/usr/share/OVMF/OVMF_CODE_4M.fd -drive if=pflash,format=raw,file=$(BUILD_DIR)/OVMF_VARS_4M.fd"; \
	else \
		OVMF="$$(ls /usr/share/ovmf/OVMF.fd /usr/share/OVMF/OVMF_CODE.fd 2>/dev/null | head -1)"; \
		OVMF_ARGS="-bios $$OVMF"; \
	fi; \
	echo "==> Booting $(ISO) as a USB disk with systemd-boot (UEFI via OVMF)..."; \
	echo "    UEFI entry: Katana OS UKI"; \
	TPM_DIR="$${TPM_DIR:-$(CURDIR)/vtpm-state}" ../scripts/qemu-with-tpm.sh qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \
	  $$OVMF_ARGS \
	  -device qemu-xhci \
	  -drive if=none,id=installer,format=raw,file=$(ISO),readonly=on \
	  -device usb-storage,drive=installer \
	  -netdev "user,id=net0,hostfwd=tcp::15054-:50051" \
	  -device virtio-net-pci,netdev=net0 \
	  -nographic -no-reboot

# ── BIOS QEMU test (GRUB El Torito path) ─────────────────────────────────────

qemu-bios: iso
	@command -v qemu-system-x86_64 >/dev/null 2>&1 || { echo "ERROR: qemu-system-x86_64 not found — install: apt install qemu-system-x86"; exit 1; }
	@if ! xorriso -indev "$(ISO)" -report_system_area plain 2>/dev/null | grep -qi "El Torito"; then \
		echo "ERROR: $(ISO) does not contain El Torito boot metadata"; \
		echo "       Install grub-pc-bin and rebuild the ISO for BIOS boot support."; \
		exit 1; \
	fi
	@echo "==> Booting $(ISO) through legacy BIOS / GRUB El Torito..."
	TPM_DIR="$${TPM_DIR:-$(CURDIR)/vtpm-state}" ../scripts/qemu-with-tpm.sh qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \
	  -drive if=none,id=installer,media=cdrom,format=raw,file=$(ISO),readonly=on \
	  -device ide-cd,drive=installer,bootindex=1 \
	  -netdev "user,id=net0,hostfwd=tcp::15055-:50051" \
	  -device e1000,netdev=net0 \
	  -nographic -no-reboot

# ── dm-verity info ────────────────────────────────────────────────────────────

verity-info:
	@if [ -f "$(BUILD_DIR)/rootfs.squashfs.verity.info" ]; then \
		cat "$(BUILD_DIR)/rootfs.squashfs.verity.info"; \
	else \
		echo "No verity info found — run 'make iso' with veritysetup installed."; \
	fi

# ── GPT disk image with A/B slots ────────────────────────────────────────────
#
# Produces a complete bootable disk image (EFI + slot-A rootfs + slot-B + META + STATE).
# Requires root (losetup --partscan needs loop device access) or CAP_SYS_ADMIN.
# Run: sudo make disk

disk: iso
	@mkdir -p $(OUTPUT_DIR)
	chmod +x disk.sh
	./disk.sh $(BUILD_DIR) $(OUTPUT_DIR)
	@echo "==> Disk image: $(OUTPUT_DIR)/katana-disk.img"

# ── Local image-factory artifacts ────────────────────────────────────────────
#
# `factory-dist` produces maintenance media, installer OCI archives, and the
# standalone operator CLI for QEMU and bare-metal install flows. katanactl is
# built as a dist artifact only; it is never embedded in ISO/rootfs media.
# `factory-dist-raw` additionally emits already-installed disk images and needs
# loop-device privileges.

factory-assets: os-assets
	@mkdir -p $(FACTORY_ASSET_DIR)
	@SDBOOT="$$(find /usr/lib/systemd /usr/lib/sd-boot /usr/share/systemd -type f -name systemd-bootx64.efi 2>/dev/null | head -1)"; \
	STUB="$$(find /usr/lib/systemd /usr/lib/gummiboot /usr/lib/efi -type f -name linuxx64.efi.stub 2>/dev/null | head -1)"; \
	if [ -z "$$SDBOOT" ] || [ -z "$$STUB" ]; then \
		echo "ERROR: systemd-bootx64.efi and linuxx64.efi.stub are required (install systemd-boot-efi)" >&2; \
		exit 1; \
	fi; \
	cd $(WORKSPACE_ROOT) && KATANA_ARTIFACT_SIGNING_KEY_HEX="$(FACTORY_SOURCE_SIGNING_KEY_HEX)" $(CARGO) run --quiet -p katana-factory -- \
		stage-base-assets build/_factory/assets \
		build/$(BUILD_DIR)/vmlinuz \
		build/$(BUILD_DIR)/katana.initrd \
		build/$(BUILD_DIR)/rootfs.squashfs \
		build/$(BUILD_DIR)/rootfs.squashfs.verity \
		build/$(BUILD_DIR)/mini-initrd/verity.params \
		"$$SDBOOT" \
		"$$STUB" \
		"$(FACTORY_BASE_VERSION)"
	@echo "==> Signed local factory source: $(FACTORY_ASSET_DIR)"

factory-dist: factory-assets katanactl katanactl-windows
	@mkdir -p $(FACTORY_SCHEMATIC_DIR) $(OUTPUT_DIR)
	@printf '%s\n' '{"base_version":"$(FACTORY_BASE_VERSION)","architecture":"amd64","platform":"qemu","boot_model":"uki-v1","customization":{"system_extensions":[],"kernel_args":[]},"machine_config":null,"oci_src":null}' > $(FACTORY_SCHEMATIC_DIR)/qemu.json
	@printf '%s\n' '{"base_version":"$(FACTORY_BASE_VERSION)","architecture":"amd64","platform":"metal","boot_model":"uki-v1","customization":{"system_extensions":[],"kernel_args":[]},"machine_config":null,"oci_src":null}' > $(FACTORY_SCHEMATIC_DIR)/metal.json
	cd $(WORKSPACE_ROOT) && KATANA_FACTORY_LOCAL_MODE=1 \
		KATANA_FACTORY_IMAGER_LOCAL=1 \
		KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX="$$(cat build/_factory/assets/installer-public-key.hex)" \
		KATANA_FACTORY_SIGNING_KEY_HEX="$(FACTORY_OUTPUT_SIGNING_KEY_HEX)" \
		$(CARGO) run --quiet -p katana-factory -- build-local build/_factory/input/qemu.json qemu iso installer-oci
	cd $(WORKSPACE_ROOT) && KATANA_FACTORY_LOCAL_MODE=1 \
		KATANA_FACTORY_IMAGER_LOCAL=1 \
		KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX="$$(cat build/_factory/assets/installer-public-key.hex)" \
		KATANA_FACTORY_SIGNING_KEY_HEX="$(FACTORY_OUTPUT_SIGNING_KEY_HEX)" \
		$(CARGO) run --quiet -p katana-factory -- build-local build/_factory/input/metal.json metal iso installer-oci
	@echo "==> Factory ISO/OCI artifacts: $(OUTPUT_DIR)/katana-{qemu,metal}.{iso,installer.oci.tar}"

factory-dist-raw: factory-assets
	@mkdir -p $(FACTORY_SCHEMATIC_DIR) $(OUTPUT_DIR)
	@printf '%s\n' '{"base_version":"$(FACTORY_BASE_VERSION)","architecture":"amd64","platform":"qemu","boot_model":"uki-v1","customization":{"system_extensions":[],"kernel_args":[]},"machine_config":null,"oci_src":null}' > $(FACTORY_SCHEMATIC_DIR)/qemu.json
	@printf '%s\n' '{"base_version":"$(FACTORY_BASE_VERSION)","architecture":"amd64","platform":"metal","boot_model":"uki-v1","customization":{"system_extensions":[],"kernel_args":[]},"machine_config":null,"oci_src":null}' > $(FACTORY_SCHEMATIC_DIR)/metal.json
	cd $(WORKSPACE_ROOT) && KATANA_FACTORY_LOCAL_MODE=1 \
		KATANA_FACTORY_IMAGER_LOCAL=1 \
		KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX="$$(cat build/_factory/assets/installer-public-key.hex)" \
		KATANA_FACTORY_SIGNING_KEY_HEX="$(FACTORY_OUTPUT_SIGNING_KEY_HEX)" \
		$(CARGO) run --quiet -p katana-factory -- build-local build/_factory/input/qemu.json qemu raw
	cd $(WORKSPACE_ROOT) && KATANA_FACTORY_LOCAL_MODE=1 \
		KATANA_FACTORY_IMAGER_LOCAL=1 \
		KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX="$$(cat build/_factory/assets/installer-public-key.hex)" \
		KATANA_FACTORY_SIGNING_KEY_HEX="$(FACTORY_OUTPUT_SIGNING_KEY_HEX)" \
		$(CARGO) run --quiet -p katana-factory -- build-local build/_factory/input/metal.json metal raw
	@echo "==> Factory raw disks: $(OUTPUT_DIR)/katana-{qemu,metal}.raw.img"

factory-dist-all: factory-dist factory-dist-raw

factory-registry-login:
	@test -n "$$CR_USER" || { echo "ERROR: CR_USER is required" >&2; exit 1; }
	@test -n "$$CR_PAT" || { echo "ERROR: CR_PAT is required" >&2; exit 1; }
	@printf '%s' "$$CR_PAT" | docker login $(FACTORY_REGISTRY_HOST) -u "$$CR_USER" --password-stdin

factory-base-image: factory-assets
	cd $(WORKSPACE_ROOT) && docker build \
		-f build/Dockerfile.base \
		-t $(FACTORY_BASE_IMAGE) \
		.

factory-publish-base:
	@test -n "$$CR_USER" || { echo "ERROR: CR_USER is required" >&2; exit 1; }
	@test -n "$$CR_PAT" || { echo "ERROR: CR_PAT is required" >&2; exit 1; }
	@test "$(FACTORY_SOURCE_SIGNING_KEY_HEX)" != "1111111111111111111111111111111111111111111111111111111111111111" || { echo "ERROR: override FACTORY_SOURCE_SIGNING_KEY_HEX before publishing" >&2; exit 1; }
	$(MAKE) factory-base-image
	docker push $(FACTORY_BASE_IMAGE)

builder-image:
	cd $(WORKSPACE_ROOT) && docker build \
		$(KATANA_BUILD_ARGS) --build-arg SOURCE_DATE_EPOCH \
		-f build/Dockerfile.builder --output type=local,dest="$(abspath $(BUILD_DIR))/builder" .

factory-imager:
	cd $(WORKSPACE_ROOT) && docker build \
		$(KATANA_BUILD_ARGS) \
		-f build/Dockerfile.imager \
		-t $(FACTORY_IMAGER_IMAGE) \
		.

factory-publish-imager: factory-registry-login factory-imager
	docker push $(FACTORY_IMAGER_IMAGE)

# The factory tags each source layout with its schematic ID, independently of the release tag.
factory-publish-installer: VERSION ?= $(FACTORY_BASE_VERSION)
factory-publish-installer:
	@command -v oras >/dev/null || { echo "ERROR: install the oras CLI to publish installer archives" >&2; exit 1; }
	@set -e; \
	cd "$(OUTPUT_DIR)" && { test -f katana-qemu.installer.oci.tar || test -f katana-metal.installer.oci.tar; } || \
		{ echo "ERROR: no installer OCI archives in $(OUTPUT_DIR); run make -C build factory-dist first" >&2; exit 1; }; \
	user="$$CR_USER"; token="$$CR_PAT"; \
	if [ -z "$$token" ]; then \
		test "$(FACTORY_REGISTRY_HOST)" = ghcr.io || { echo "ERROR: set CR_USER and CR_PAT for $(FACTORY_REGISTRY_HOST)" >&2; exit 1; }; \
		token=$$(gh auth token) || { echo "ERROR: run gh auth login or set CR_PAT" >&2; exit 1; }; \
		user=$${user:-$$(gh api user --jq .login)}; \
	fi; \
	test -n "$$user" || { echo "ERROR: set CR_USER to your registry username" >&2; exit 1; }; \
	printf '%s' "$$token" | oras login "$(FACTORY_REGISTRY_HOST)" -u "$$user" --password-stdin; \
	tmp=$$(mktemp -d); \
	trap 'rm -rf "$$tmp"' EXIT; \
	for platform in metal qemu; do \
		archive="katana-$$platform.installer.oci.tar"; \
		test -f "$$archive" || continue; \
		layout="$$tmp/$$platform"; \
		mkdir "$$layout"; \
		tar -xf "$$archive" -C "$$layout"; \
		tag=$$(oras repo tags --oci-layout "$$layout"); \
		test -n "$$tag" || { echo "ERROR: no OCI tag found in $$archive" >&2; exit 1; }; \
		oras cp --from-oci-layout "$$layout:$$tag" "$(FACTORY_REGISTRY)/katana-$$platform-installer:$(VERSION)"; \
	done

factory-publish-release: factory-registry-login factory-publish-base factory-publish-imager
	@echo "==> Published Katana factory release: $(FACTORY_BASE_IMAGE) and $(FACTORY_IMAGER_IMAGE)"

# ── Sign ─────────────────────────────────────────────────────────────────────

sign: image
	./sign.sh $(OUTPUT_DIR) $(BUILD_DIR)

# ── Clean ────────────────────────────────────────────────────────────────────

clean:
	rm -rf $(BUILD_DIR) $(OUTPUT_DIR)
	cd $(WORKSPACE_ROOT) && $(CARGO) clean
	@echo "==> Clean complete."
