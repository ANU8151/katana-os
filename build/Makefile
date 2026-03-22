# IronKata OS — Top-level build orchestration
# Usage: make all | make kernel | make rootfs | make image | make katactl | make clean | make sign

SHELL := /bin/sh

# ── Configuration ────────────────────────────────────────────────────────────

ARCH           ?= x86_64
KERNEL_VERSION ?= 7.0
RUST_TARGET    ?= x86_64-unknown-linux-musl
OUTPUT_DIR     ?= dist
BUILD_DIR      ?= _build

# Derive major version number for kernel.org URL path (v6.x, v7.x, …).
KERNEL_MAJOR    = $(firstword $(subst ., ,$(KERNEL_VERSION)))

# Source epoch for reproducible builds (seconds since Unix epoch).
# Override with: make all SOURCE_DATE_EPOCH=1700000000
SOURCE_DATE_EPOCH ?= $(shell git log -1 --format=%ct 2>/dev/null || date +%s)
export SOURCE_DATE_EPOCH

WORKSPACE_ROOT := $(shell cd .. && pwd)
# When invoked via sudo, HOME points to /root — use the invoking user's home.
REAL_HOME      := $(shell getent passwd $${SUDO_USER:-$$USER} | cut -d: -f6)
CARGO          ?= $(REAL_HOME)/.cargo/bin/cargo
export RUSTUP_HOME ?= $(REAL_HOME)/.rustup
export CARGO_HOME  ?= $(REAL_HOME)/.cargo
KERNEL_TARBALL  = linux-$(KERNEL_VERSION).tar.xz
KERNEL_URL      = https://cdn.kernel.org/pub/linux/kernel/v$(KERNEL_MAJOR).x/$(KERNEL_TARBALL)
KERNEL_DIR      = $(BUILD_DIR)/linux-$(KERNEL_VERSION)
ROOTFS_DIR      = $(BUILD_DIR)/rootfs
SQUASHFS        = $(BUILD_DIR)/rootfs.squashfs
IMAGE           = $(OUTPUT_DIR)/ironkata.img

# Binaries produced by the Rust workspace.
IRONKATA_BINS = ironkata-init ironkata-api ironkata-gateway \
                ironkata-scheduler ironkata-runtime ironkata-storage \
                ironkata-tenant katactl

CARGO_RELEASE = $(WORKSPACE_ROOT)/target/$(RUST_TARGET)/release

# ── External runtime binary versions (pinned for reproducible builds) ─────────

CONTAINERD_VERSION ?= 1.7.22
VIRTIOFSD_VERSION  ?= 1.11.0
KATA_VERSION       ?= 3.10.0

# ── Phony targets ────────────────────────────────────────────────────────────

.PHONY: all kernel rootfs image iso uki disk verity-info katactl katactl-dist clean sign check qemu-uefi fetch-external

all: kernel rootfs image
	@echo "==> IronKata build complete. Image: $(IMAGE)"

ISO = $(OUTPUT_DIR)/ironkata.iso

# ── Check (lint + test) ──────────────────────────────────────────────────────

check:
	cd $(WORKSPACE_ROOT) && $(CARGO) fmt --check
	cd $(WORKSPACE_ROOT) && $(CARGO) clippy --workspace -- -D warnings
	cd $(WORKSPACE_ROOT) && $(CARGO) test --workspace
	cd $(WORKSPACE_ROOT) && $(CARGO) audit --deny warnings

# ── Rust binaries ────────────────────────────────────────────────────────────

$(CARGO_RELEASE)/%: FORCE
	cd $(WORKSPACE_ROOT) && $(CARGO) build --release --target $(RUST_TARGET) --workspace

FORCE:

.PHONY: rust-binaries
rust-binaries:
	cd $(WORKSPACE_ROOT) && $(CARGO) build --release --target $(RUST_TARGET) --workspace

katactl: rust-binaries
	@mkdir -p $(OUTPUT_DIR)
	cp $(CARGO_RELEASE)/katactl $(OUTPUT_DIR)/katactl
	llvm-strip --strip-all $(OUTPUT_DIR)/katactl 2>/dev/null || strip $(OUTPUT_DIR)/katactl
	@echo "==> CLI binary: $(OUTPUT_DIR)/katactl"

# ── katactl cross-platform distribution builds ───────────────────────────────
#
# Builds katactl for Linux (musl), macOS (x86_64 + arm64), and Windows (x86_64).
# Requires cargo-zigbuild + zig for macOS/Windows cross-compilation:
#   cargo install cargo-zigbuild
#   pip3 install ziglang   (or: snap install zig --classic --beta)
#
# Usage: make katactl-dist
# Output: dist/katactl-linux-amd64, dist/katactl-darwin-amd64,
#         dist/katactl-darwin-arm64, dist/katactl-windows-amd64.exe

KATACTL_TARGETS = \
	x86_64-unknown-linux-musl \
	aarch64-unknown-linux-musl \
	x86_64-apple-darwin \
	aarch64-apple-darwin \
	x86_64-pc-windows-gnu

katactl-dist:
	@mkdir -p $(OUTPUT_DIR)
	@echo "==> Building katactl for all platforms..."
	@# Linux amd64 (musl static — no zigbuild needed)
	cd $(WORKSPACE_ROOT) && $(CARGO) build -p katactl --release \
		--target x86_64-unknown-linux-musl
	cp $(WORKSPACE_ROOT)/target/x86_64-unknown-linux-musl/release/katactl \
		$(OUTPUT_DIR)/katactl-linux-amd64
	@echo "  linux-amd64 OK"

	@# Linux arm64 (musl static via zigbuild)
	cd $(WORKSPACE_ROOT) && $(CARGO) zigbuild -p katactl --release \
		--target aarch64-unknown-linux-musl
	cp $(WORKSPACE_ROOT)/target/aarch64-unknown-linux-musl/release/katactl \
		$(OUTPUT_DIR)/katactl-linux-arm64
	@echo "  linux-arm64 OK"

	@# macOS amd64 (via zigbuild — requires macOS SDK in zig sysroot)
	cd $(WORKSPACE_ROOT) && $(CARGO) zigbuild -p katactl --release \
		--target x86_64-apple-darwin
	cp $(WORKSPACE_ROOT)/target/x86_64-apple-darwin/release/katactl \
		$(OUTPUT_DIR)/katactl-darwin-amd64
	@echo "  darwin-amd64 OK"

	@# macOS arm64 (Apple Silicon via zigbuild)
	cd $(WORKSPACE_ROOT) && $(CARGO) zigbuild -p katactl --release \
		--target aarch64-apple-darwin
	cp $(WORKSPACE_ROOT)/target/aarch64-apple-darwin/release/katactl \
		$(OUTPUT_DIR)/katactl-darwin-arm64
	@echo "  darwin-arm64 OK"

	@# Windows amd64 (gnu via zigbuild)
	cd $(WORKSPACE_ROOT) && $(CARGO) zigbuild -p katactl --release \
		--target x86_64-pc-windows-gnu
	cp $(WORKSPACE_ROOT)/target/x86_64-pc-windows-gnu/release/katactl.exe \
		$(OUTPUT_DIR)/katactl-windows-amd64.exe
	@echo "  windows-amd64 OK"

	@echo "==> katactl distribution binaries:"
	@ls -lh $(OUTPUT_DIR)/katactl-*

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

$(SQUASHFS): rust-binaries
	./rootfs.sh $(WORKSPACE_ROOT) $(RUST_TARGET) $(BUILD_DIR) $(SQUASHFS) $(KERNEL_VERSION)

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

# ── STATE disk (persistent data partition for QEMU testing) ──────────────────
#
# Creates a 512 MiB raw ext4 image labeled IRONKATA_STATE.
# Pass to QEMU with: -drive file=dist/state.img,if=virtio,format=raw
# ironkata-init detects it as /dev/vdb and mounts it at /var/lib/ironkata.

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
		mkfs.ext4 -L IRONKATA_STATE -F "$(STATE_DISK)"; \
		echo "==> STATE disk ready: $(STATE_DISK)"; \
	fi

.PHONY: clean-state
clean-state:
	rm -f $(STATE_DISK)
	@echo "==> STATE disk removed."

# ── Fetch external runtime binaries ──────────────────────────────────────────
#
# Downloads containerd, virtiofsd, and kata-static.tar.zst from GitHub Releases
# and caches them in $(BUILD_DIR)/external/.
# These are required for workload runtime (microVM creation).
# Run once before building the ISO: make fetch-external && make iso

fetch-external:
	@mkdir -p $(BUILD_DIR)/external
	@echo "==> Fetching external runtime binaries..."
	@# ── containerd ────────────────────────────────────────────────────────────
	@if [ ! -f "$(BUILD_DIR)/external/containerd" ]; then \
		echo "  Downloading containerd v$(CONTAINERD_VERSION)..."; \
		curl -fSL \
		  "https://github.com/containerd/containerd/releases/download/v$(CONTAINERD_VERSION)/containerd-$(CONTAINERD_VERSION)-linux-amd64.tar.gz" \
		  -o "$(BUILD_DIR)/external/containerd.tar.gz"; \
		tar -xzf "$(BUILD_DIR)/external/containerd.tar.gz" \
		  -C "$(BUILD_DIR)/external/" \
		  --strip-components=1 bin/containerd bin/ctr; \
		echo "  containerd v$(CONTAINERD_VERSION): ok"; \
	else \
		echo "  containerd: already present ($(BUILD_DIR)/external/containerd)"; \
	fi
	@# ── virtiofsd ─────────────────────────────────────────────────────────────
	@if [ ! -f "$(BUILD_DIR)/external/virtiofsd" ]; then \
		echo "  Downloading virtiofsd v$(VIRTIOFSD_VERSION)..."; \
		VFSD_URL="https://github.com/containers/virtiofsd/releases/download/v$(VIRTIOFSD_VERSION)/virtiofsd-v$(VIRTIOFSD_VERSION).zip"; \
		curl -fSL "$$VFSD_URL" -o "$(BUILD_DIR)/external/virtiofsd.zip"; \
		unzip -q "$(BUILD_DIR)/external/virtiofsd.zip" \
		  -d "$(BUILD_DIR)/external/virtiofsd-unzip"; \
		find "$(BUILD_DIR)/external/virtiofsd-unzip" -name "virtiofsd" -type f \
		  | head -1 | xargs -I{} cp {} "$(BUILD_DIR)/external/virtiofsd"; \
		chmod 0755 "$(BUILD_DIR)/external/virtiofsd"; \
		rm -rf "$(BUILD_DIR)/external/virtiofsd-unzip" "$(BUILD_DIR)/external/virtiofsd.zip"; \
		echo "  virtiofsd v$(VIRTIOFSD_VERSION): ok"; \
	else \
		echo "  virtiofsd: already present ($(BUILD_DIR)/external/virtiofsd)"; \
	fi
	@# ── kata-static (runtime-rs shim + guest kernel + initrd) ─────────────────
	@if [ ! -f "$(BUILD_DIR)/external/kata-static.tar.zst" ]; then \
		echo "  Downloading kata-containers v$(KATA_VERSION)..."; \
		curl -fSL \
		  "https://github.com/kata-containers/kata-containers/releases/download/$(KATA_VERSION)/kata-static-$(KATA_VERSION)-amd64.tar.zst" \
		  -o "$(BUILD_DIR)/external/kata-static.tar.zst"; \
		echo "  kata-static v$(KATA_VERSION): ok"; \
		echo "  Extracting guest kernel + initrd..."; \
		zstdcat "$(BUILD_DIR)/external/kata-static.tar.zst" | tar -x \
		  -C "$(BUILD_DIR)/external/" \
		  --strip-components=4 \
		  ./opt/kata/share/kata-containers/vmlinux.container \
		  ./opt/kata/share/kata-containers/kata-containers-initrd.img \
		  2>/dev/null || true; \
		[ -f "$(BUILD_DIR)/external/vmlinux.container" ] && \
		  mv "$(BUILD_DIR)/external/vmlinux.container" "$(BUILD_DIR)/external/kata-vmlinux.bin" || true; \
		[ -f "$(BUILD_DIR)/external/kata-containers-initrd.img" ] && \
		  mv "$(BUILD_DIR)/external/kata-containers-initrd.img" "$(BUILD_DIR)/external/kata-initrd.img" || true; \
	else \
		echo "  kata-static: already present ($(BUILD_DIR)/external/kata-static.tar.zst)"; \
	fi
	@echo "==> fetch-external done. Contents of $(BUILD_DIR)/external/:"
	@ls -lh "$(BUILD_DIR)/external/" 2>/dev/null | grep -v '^total'

# ── ISO (test image — hybrid BIOS+EFI) ───────────────────────────────────────

iso: rust-binaries
	chmod +x iso.sh
	./iso.sh $(WORKSPACE_ROOT) $(RUST_TARGET) $(BUILD_DIR) $(OUTPUT_DIR) $(if $(wildcard $(BUILD_DIR)/vmlinuz),$(BUILD_DIR)/vmlinuz,)
	@echo "==> ISO: $(ISO)"

# Development ISO — GRUB defaults to DEV MODE (no mTLS, plain gRPC).
# Usage: make dev-iso
dev-iso: rust-binaries
	chmod +x iso.sh
	IK_DEV_ISO=1 ./iso.sh $(WORKSPACE_ROOT) $(RUST_TARGET) $(BUILD_DIR) $(OUTPUT_DIR) $(if $(wildcard $(BUILD_DIR)/vmlinuz),$(BUILD_DIR)/vmlinuz,)
	@echo "==> DEV ISO: $(ISO)"

# ── systemd-boot ESP info ─────────────────────────────────────────────────────
#
# iso.sh builds a FAT32 ESP image (boot/esp.img inside the ISO) containing
# systemd-boot + loader entries for slot-a, slot-b, and dev mode.
# disk.sh installs systemd-boot directly onto the EFI System Partition.

uki: iso
	@if [ -f "$(BUILD_DIR)/esp.img" ]; then \
		echo "==> systemd-boot ESP: $(BUILD_DIR)/esp.img ($(shell du -sh $(BUILD_DIR)/esp.img | awk '{print $$1}'))"; \
		echo "    Entries: slot-a, slot-b, dev mode"; \
	else \
		echo "==> systemd-boot ESP not built (install systemd-boot: apt install systemd-boot)"; \
	fi

# ── UEFI QEMU test (systemd-boot path) ───────────────────────────────────────

qemu-uefi: iso
	@if [ ! -f "/usr/share/ovmf/OVMF.fd" ] && [ ! -f "/usr/share/OVMF/OVMF_CODE.fd" ]; then \
		echo "ERROR: OVMF not found — install: apt install ovmf"; exit 1; \
	fi
	@OVMF="$$(ls /usr/share/ovmf/OVMF.fd /usr/share/OVMF/OVMF_CODE.fd 2>/dev/null | head -1)"; \
	echo "==> Booting $(ISO) with systemd-boot (UEFI via OVMF)..."; \
	echo "    DEV MODE entry: select 'IronKata ... DEV MODE' in the systemd-boot menu"; \
	qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \
	  -bios "$$OVMF" \
	  -cdrom $(ISO) \
	  -drive file=$(OUTPUT_DIR)/state.img,if=virtio,format=raw \
	  -netdev "user,id=net0,hostfwd=tcp::15054-:50051" \
	  -device virtio-net-pci,netdev=net0 \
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
	@echo "==> Disk image: $(OUTPUT_DIR)/ironkata-disk.img"

# ── Sign ─────────────────────────────────────────────────────────────────────

sign: $(IMAGE)
	./sign.sh $(OUTPUT_DIR) $(BUILD_DIR)

# ── Clean ────────────────────────────────────────────────────────────────────

clean:
	rm -rf $(BUILD_DIR) $(OUTPUT_DIR)
	cd $(WORKSPACE_ROOT) && $(CARGO) clean
	@echo "==> Clean complete."
