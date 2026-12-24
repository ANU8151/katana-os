# Export the rootfs, build-info.json and standalone katanactl from a build:
# make -C build builder-image

FROM rust:1-bookworm AS rust-builder

RUN apt-get update && apt-get install -y --no-install-recommends \
    bc bison ca-certificates chrony cpio cryptsetup-bin curl e2fsprogs file findutils flex git \
    iproute2 libelf-dev libssl-dev make musl-tools nftables openssl pkg-config protobuf-compiler \
    python3 squashfs-tools tpm2-tools unzip util-linux zstd \
    && rm -rf /var/lib/apt/lists/*

RUN rustup target add x86_64-unknown-linux-musl \
    && rustup toolchain install nightly --profile minimal --component rust-src \
    && cargo install bpf-linker --locked

WORKDIR /build/katana

ARG SOURCE_DATE_EPOCH
ARG KATANA_GIT_SHA
ARG KATANA_BUILD_DATE
ENV SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH} \
    KATANA_GIT_SHA=${KATANA_GIT_SHA} \
    KATANA_BUILD_DATE=${KATANA_BUILD_DATE}

COPY Cargo.toml Cargo.lock ./
COPY proto/ proto/
COPY crates/ crates/
COPY build/ build/
COPY LICENSE THIRD_PARTY_LICENSES.md ./
COPY licenses/ licenses/

# Prebuild eBPF with nightly before building the stable Rust workspace.
RUN export LD_LIBRARY_PATH="$(rustc +nightly --print sysroot)/lib" \
    && for crate in katana-network katana-gateway; do \
        (cd "crates/${crate}/ebpf" && cargo +nightly build --locked \
            --target bpfel-unknown-none -Z build-std=core --release) || exit 1; \
    done

RUN make -C build rootfs katanactl CARGO=cargo

FROM scratch AS output
COPY --from=rust-builder /build/katana/build/_build/rootfs.squashfs /dist/rootfs.squashfs
COPY --from=rust-builder /build/katana/build/_build/build-info.json /dist/build-info.json
COPY --from=rust-builder /build/katana/build/dist/katanactl /dist/katanactl
