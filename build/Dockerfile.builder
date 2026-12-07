# IronKata OS — Reproducible build environment
# Usage: docker build -f build/Dockerfile.builder -t ironkata-builder .
#        docker run --rm ironkata-builder tar -cf - dist/ | tar xf -

# ── Stage 1: Build environment ───────────────────────────────────────────────

FROM rust:1.85-alpine AS rust-builder

# Reproducible timestamps.
ARG SOURCE_DATE_EPOCH=0
ENV SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH}

# Install build dependencies.
RUN apk add --no-cache \
    musl-dev \
    llvm \
    clang \
    lld \
    squashfs-tools \
    tar \
    xz \
    zstd \
    dosfstools \
    sgdisk \
    e2fsprogs \
    cryptsetup \
    curl \
    git \
    make \
    bc \
    flex \
    bison \
    elfutils-dev \
    openssl-dev \
    openssl \
    perl \
    python3 \
    cpio \
    gzip \
    file \
    diffutils \
    findutils \
    patch \
    linux-headers \
    protobuf-dev \
    protoc

# Install Rust targets and tools.
RUN rustup target add x86_64-unknown-linux-musl && \
    cargo install cargo-auditable

# Install tonic/prost build dependencies.
ENV PROTOC=/usr/bin/protoc

# ── Stage 2: Build IronKata ─────────────────────────────────────────────────

WORKDIR /build/ironkata

# Copy workspace files (Cargo.toml, Cargo.lock first for layer caching).
COPY Cargo.toml Cargo.lock ./

# Copy crate manifests for dependency caching.
COPY crates/ironkata-common/Cargo.toml crates/ironkata-common/Cargo.toml
COPY crates/ironkata-proto/Cargo.toml crates/ironkata-proto/Cargo.toml
COPY crates/ironkata-crypto/Cargo.toml crates/ironkata-crypto/Cargo.toml
COPY crates/ironkata-api/Cargo.toml crates/ironkata-api/Cargo.toml
COPY crates/ironkata-tenant/Cargo.toml crates/ironkata-tenant/Cargo.toml
COPY crates/ironkata-runtime/Cargo.toml crates/ironkata-runtime/Cargo.toml
COPY crates/ironkata-scheduler/Cargo.toml crates/ironkata-scheduler/Cargo.toml
COPY crates/ironkata-storage/Cargo.toml crates/ironkata-storage/Cargo.toml
COPY crates/ironkata-gateway/Cargo.toml crates/ironkata-gateway/Cargo.toml
COPY crates/ironkata-init/Cargo.toml crates/ironkata-init/Cargo.toml
COPY crates/ikata/Cargo.toml crates/ikata/Cargo.toml

# Create stub lib.rs for each crate so `cargo fetch` can resolve deps.
RUN for crate in ironkata-common ironkata-proto ironkata-crypto ironkata-api \
                 ironkata-tenant ironkata-runtime ironkata-scheduler \
                 ironkata-storage ironkata-gateway ironkata-init ikata; do \
        mkdir -p "crates/${crate}/src" && \
        echo "" > "crates/${crate}/src/lib.rs"; \
    done && \
    echo "fn main() {}" > crates/ironkata-init/src/main.rs && \
    echo "fn main() {}" > crates/ironkata-api/src/main.rs && \
    echo "fn main() {}" > crates/ikata/src/main.rs

# Copy proto files (needed for ironkata-proto build.rs).
COPY proto/ proto/
COPY crates/ironkata-proto/build.rs crates/ironkata-proto/build.rs

# Fetch and cache dependencies.
RUN cargo fetch --target x86_64-unknown-linux-musl

# Now copy the full source (invalidates cache only when source changes).
COPY crates/ crates/

# Build OS runtime binaries. katanactl is distributed separately by Makefile
# targets and is intentionally not part of production rootfs media.
RUN cargo auditable build --release --target x86_64-unknown-linux-musl \
    -p katana-init \
    -p katana-pki \
    -p katana-network \
    -p katana-api \
    -p katana-gateway \
    -p katana-trustd \
    -p katana-loader

# ── Stage 3: Assemble rootfs ────────────────────────────────────────────────

COPY build/ build/

# Build rootfs (squashfs).
RUN cd build && \
    chmod +x rootfs.sh && \
    ./rootfs.sh /build/ironkata x86_64-unknown-linux-musl _build _build/rootfs.squashfs

# ── Stage 4: Output ─────────────────────────────────────────────────────────
# NOTE: Full disk assembly (disk.sh) requires loop devices and root,
# which are not available inside Docker. Run it on the host or in a privileged
# container. The Docker build produces:
#   - dist/rootfs.squashfs
#   - dist/ikata (CLI binary)
#   - dist/build-info.json

FROM scratch AS output

COPY --from=rust-builder /build/ironkata/build/_build/rootfs.squashfs /dist/rootfs.squashfs
COPY --from=rust-builder /build/ironkata/build/_build/build-info.json /dist/build-info.json
COPY --from=rust-builder /build/ironkata/target/x86_64-unknown-linux-musl/release/ikata /dist/ikata
