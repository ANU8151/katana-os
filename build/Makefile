# IronKata OS — Top-level build orchestration
# Usage: make all | make kernel | make rootfs | make image | make ikata | make clean | make sign

SHELL := /bin/sh

# ── Configuration ────────────────────────────────────────────────────────────

ARCH           ?= x86_64
KERNEL_VERSION ?= 6.6.30
RUST_TARGET    ?= x86_64-unknown-linux-musl
OUTPUT_DIR     ?= dist
BUILD_DIR      ?= _build

# Source epoch for reproducible builds (seconds since Unix epoch).
# Override with: make all SOURCE_DATE_EPOCH=1700000000
SOURCE_DATE_EPOCH ?= $(shell git log -1 --format=%ct 2>/dev/null || date +%s)
export SOURCE_DATE_EPOCH

WORKSPACE_ROOT := $(shell cd .. && pwd)
KERNEL_TARBALL  = linux-$(KERNEL_VERSION).tar.xz
KERNEL_URL      = https://cdn.kernel.org/pub/linux/kernel/v6.x/$(KERNEL_TARBALL)
KERNEL_DIR      = $(BUILD_DIR)/linux-$(KERNEL_VERSION)
ROOTFS_DIR      = $(BUILD_DIR)/rootfs
SQUASHFS        = $(BUILD_DIR)/rootfs.squashfs
IMAGE           = $(OUTPUT_DIR)/ironkata.img

# Binaries produced by the Rust workspace.
IRONKATA_BINS = ironkata-init ironkata-api ironkata-gateway \
                ironkata-scheduler ironkata-runtime ironkata-storage \
                ironkata-tenant ikata

CARGO_RELEASE = $(WORKSPACE_ROOT)/target/$(RUST_TARGET)/release

# ── Phony targets ────────────────────────────────────────────────────────────

.PHONY: all kernel rootfs image ikata clean sign check

all: kernel rootfs image
	@echo "==> IronKata build complete. Image: $(IMAGE)"

# ── Check (lint + test) ──────────────────────────────────────────────────────

check:
	cd $(WORKSPACE_ROOT) && cargo fmt --check
	cd $(WORKSPACE_ROOT) && cargo clippy --workspace -- -D warnings
	cd $(WORKSPACE_ROOT) && cargo test --workspace
	cd $(WORKSPACE_ROOT) && cargo audit --deny warnings

# ── Rust binaries ────────────────────────────────────────────────────────────

$(CARGO_RELEASE)/%: FORCE
	cd $(WORKSPACE_ROOT) && cargo build --release --target $(RUST_TARGET) --workspace

FORCE:

.PHONY: rust-binaries
rust-binaries:
	cd $(WORKSPACE_ROOT) && cargo build --release --target $(RUST_TARGET) --workspace

ikata: rust-binaries
	@mkdir -p $(OUTPUT_DIR)
	cp $(CARGO_RELEASE)/ikata $(OUTPUT_DIR)/ikata
	llvm-strip --strip-all $(OUTPUT_DIR)/ikata 2>/dev/null || strip $(OUTPUT_DIR)/ikata
	@echo "==> CLI binary: $(OUTPUT_DIR)/ikata"

# ── Kernel ───────────────────────────────────────────────────────────────────

kernel: $(BUILD_DIR)/vmlinuz
	@echo "==> Kernel built: $(BUILD_DIR)/vmlinuz"

$(BUILD_DIR)/vmlinuz: $(KERNEL_DIR)/.config
	$(MAKE) -C $(KERNEL_DIR) -j$$(nproc) bzImage
	cp $(KERNEL_DIR)/arch/$(ARCH)/boot/bzImage $@

$(KERNEL_DIR)/.config: kernel.config | $(KERNEL_DIR)
	cp kernel.config $(KERNEL_DIR)/.config
	$(MAKE) -C $(KERNEL_DIR) olddefconfig

$(KERNEL_DIR): | $(BUILD_DIR)
	@if [ ! -f "$(BUILD_DIR)/$(KERNEL_TARBALL)" ]; then \
		echo "==> Downloading kernel $(KERNEL_VERSION)..."; \
		curl -fSL -o "$(BUILD_DIR)/$(KERNEL_TARBALL)" "$(KERNEL_URL)"; \
	fi
	tar xf "$(BUILD_DIR)/$(KERNEL_TARBALL)" -C "$(BUILD_DIR)"

$(BUILD_DIR):
	mkdir -p $(BUILD_DIR)

# ── Rootfs ───────────────────────────────────────────────────────────────────

rootfs: $(SQUASHFS)
	@echo "==> Rootfs built: $(SQUASHFS)"

$(SQUASHFS): rust-binaries kata-guest-artifacts
	./rootfs.sh $(WORKSPACE_ROOT) $(RUST_TARGET) $(BUILD_DIR) $(SQUASHFS)

# ── Kata guest kernel + initrd ───────────────────────────────────────────────

.PHONY: kata-guest-artifacts
kata-guest-artifacts:
	cd kata-guest && ./build.sh $(BUILD_DIR)

# ── Disk image ───────────────────────────────────────────────────────────────

image: $(IMAGE)
	@echo "==> Disk image: $(IMAGE)"

$(IMAGE): $(SQUASHFS) $(BUILD_DIR)/vmlinuz | $(OUTPUT_DIR)
	./image.sh $(BUILD_DIR) $(OUTPUT_DIR) $(SQUASHFS) $(BUILD_DIR)/vmlinuz

$(OUTPUT_DIR):
	mkdir -p $(OUTPUT_DIR)

# ── Sign ─────────────────────────────────────────────────────────────────────

sign: $(IMAGE)
	./sign.sh $(OUTPUT_DIR) $(BUILD_DIR)

# ── Clean ────────────────────────────────────────────────────────────────────

clean:
	rm -rf $(BUILD_DIR) $(OUTPUT_DIR)
	cd $(WORKSPACE_ROOT) && cargo clean
	@echo "==> Clean complete."
