# Katana OS — Reproducible Kernel Build
#
# Builds Linux 6.12.x LTS with Katana's custom config inside Alpine Linux.
# Alpine gives us a clean, pinned build environment independent of the host.
#
# Usage (called by Makefile `kernel-image` target):
#   docker build \
#     --build-arg KERNEL_VERSION=6.12.47 \
#     -f build/kernel/Dockerfile \
#     -t katana-kernel-builder \
#     --output type=local,dest=build/_build/kernel-out \
#     build/
#
# Output files (in build/_build/kernel-out/):
#   vmlinuz          — compressed kernel image (bzImage)
#   System.map       — kernel symbol map (for debugging)
#   config           — the exact .config used (for reference)
#

ARG KERNEL_VERSION=6.12.47

# ── Stage 1: Download + verify kernel source ─────────────────────────────────
FROM alpine:3.22 AS downloader

ARG KERNEL_VERSION
RUN apk add --no-cache curl xz

WORKDIR /src
RUN MAJOR=$(echo "${KERNEL_VERSION}" | cut -d. -f1) && \
    curl -fSL --retry 3 \
      "https://cdn.kernel.org/pub/linux/kernel/v${MAJOR}.x/linux-${KERNEL_VERSION}.tar.xz" \
      -o linux.tar.xz && \
    tar xf linux.tar.xz && \
    mv linux-${KERNEL_VERSION} linux

# ── Stage 2: Build kernel ────────────────────────────────────────────────────
FROM alpine:3.22 AS builder

ARG KERNEL_VERSION

# Kernel build tools.
RUN apk add --no-cache \
    build-base \
    bc \
    bison \
    flex \
    openssl-dev \
    openssl \
    elfutils-dev \
    perl \
    bash \
    python3 \
    xz \
    cpio \
    zstd \
    findutils \
    pahole \
    kmod

COPY --from=downloader /src/linux /src/linux

# Inject Katana kernel config.
COPY kernel.config /src/linux/.config

WORKDIR /src/linux

# Resolve any missing config symbols to their defaults.
RUN make ARCH=x86_64 olddefconfig

# Reject config drift after olddefconfig. Katana ships one immutable kernel, so
# host virtualization and its mandatory dependency chain must be built in.
RUN for opt in \
      CONFIG_VIRTUALIZATION CONFIG_MMU CONFIG_IA32_FEAT_CTL \
      CONFIG_KVM CONFIG_KVM_X86 CONFIG_KVM_COMMON CONFIG_KVM_INTEL CONFIG_KVM_AMD \
      CONFIG_PREEMPT_NOTIFIERS CONFIG_MMU_NOTIFIER \
      CONFIG_VHOST CONFIG_VHOST_NET CONFIG_VHOST_VSOCK \
      CONFIG_ACPI_BUTTON CONFIG_INPUT_EVDEV CONFIG_HYPERV CONFIG_HYPERV_UTILS; do \
      grep -qx "${opt}=y" .config || { \
        echo "ERROR: ${opt} must be built into the Katana kernel (=y)"; \
        exit 1; \
      }; \
    done && \
    ! grep -qx "CONFIG_MODULES=y" .config

# Build the kernel.
# -j$(nproc): use all available CPUs.
# bzImage: compressed EFI-stub bootable kernel image.
RUN make ARCH=x86_64 -j$(nproc) bzImage

# ── Stage 3: Collect outputs ─────────────────────────────────────────────────
FROM scratch AS output

COPY --from=builder /src/linux/arch/x86/boot/bzImage  /vmlinuz
COPY --from=builder /src/linux/System.map              /System.map
COPY --from=builder /src/linux/.config                 /config
