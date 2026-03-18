# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build & Test Commands

```bash
# Full workspace check (fastest feedback loop)
cargo check --workspace

# Build all crates (debug)
cargo build --workspace

# Build release binaries (static musl)
cargo build --workspace --release --target x86_64-unknown-linux-musl

# Run all tests
cargo test --workspace

# Run a single crate's tests
cargo test -p ironkata-storage

# Run a specific test by name
cargo test -p ironkata-storage --test nas_integration test_nas_store_crud

# Lint (CI enforces zero warnings)
cargo clippy --workspace -- -D warnings

# Format check
cargo fmt --check

# Full CI check sequence
cargo fmt --check && cargo clippy --workspace -- -D warnings && cargo test --workspace

# Build OS image (requires Docker)
make -C build all
```

**Binaries produced:** `ironkata-init` (PID 1), `ironkata-api` (gRPC server), `ironkata-gateway` (eBPF), `katactl` (CLI)

**Proto compilation:** `crates/ironkata-proto/build.rs` compiles all 9 `.proto` files from `proto/` via `tonic_build`. Adding a new proto requires updating both `build.rs` (add to `protos` array) and `crates/ironkata-proto/src/lib.rs` (add `tonic::include_proto!` module).

## Architecture

IronKata is a Talos Linux-inspired immutable OS. Everything is API-driven — no SSH, no shell. The system runs workloads in Kata/Dragonball microVMs (via runtime-rs, the Rust-based Kata shim) with per-tenant network isolation, dm-crypt encrypted storage, and eBPF-based networking.

### Data Flow

```
katactl CLI ──gRPC/mTLS──► ironkata-api ──► manager crates ──► Linux kernel
                              │
                    ┌─────────┼─────────────┐
                    ▼         ▼             ▼
              TenantManager  StorageManager  RuntimeManager
              (netns,VXLAN)  (dm-crypt,NAS)  (microVM,vsock)
```

### Crate Dependency Graph (simplified)

```
ironkata-proto  ◄── ironkata-api ──► ironkata-tenant
                         │          ironkata-scheduler
                         │          ironkata-storage
                         │          ironkata-gateway
                         │          ironkata-secrets
                         │
ironkata-proto  ◄── katactl (CLI client)

ironkata-init (standalone PID 1, no gRPC dependency)
```

### Key Crates

- **ironkata-api** — gRPC server with 9 services. `main.rs` initializes all managers, builds TLS config, registers services with an auth interceptor, and runs `serve_with_shutdown`. Dev mode: if TLS certs don't exist, runs without mTLS and the interceptor auto-injects a `dev-client` identity. `WorkloadServiceImpl` holds `policy_store` + `dev_mode` fields: `create_workload` returns `FailedPrecondition` if the tenant has no attestation policies (bypassed in dev mode). `exec_in_workload` streams stdout from kata-agent over vsock using `async_stream`.

- **ironkata-proto** — Generated code only. Each proto gets its own module (`machine`, `network`, `workload`, `gateway`, `tenant`, `resource`, `storage`, `attestation`, `secret`). Client and server stubs are both generated.

- **ironkata-runtime** — MicroVM lifecycle manager. `runtime.rs` orchestrates create/start/stop/supervise via containerd. `containerd.rs` is the gRPC client to containerd (OCI spec builder with Dragonball annotations, chain ID computation, task lifecycle). `agent.rs` speaks directly to kata-agent over AF_VSOCK (port 1024, ttrpc). Runtime flow: `containerd → containerd-shim-kata-v2 (runtime-rs, Rust, static-pie) → Dragonball VMM → Linux 6.12 guest + kata-agent`. Guest kernel: Dragonball-experimental 6.12.47; shared FS: `inline-virtio-fs` (embedded in shim, no separate virtiofsd). Runtime config: `/etc/ironkata/runtime.yaml`; Kata config: `/etc/kata-containers/configuration.toml`. Runtime class: `io.containerd.kata.v2`. Key features: block device hot-plug (dm-crypt volumes passed as bind mounts + cgroup allowlist entries in OCI spec), VM auto-restart on crash (`supervise()` detects `Failed` state and calls `restart_workload()`; requires `register_arc()` call after `Arc::new()`), exec streaming (`get_vsock_cid()` + `AgentClient::exec()` + `ExecStream::read_chunk()` over vsock).

- **ironkata-secrets** — Attestation + secret management. `AttestationVerifier` validates TPM2 quotes and issues Ed25519-signed tokens (15min TTL). `SecretManager` gates secret access on valid tokens. Secrets are TPM2-sealed at rest (file-based fallback when TPM unavailable).

- **ironkata-storage** — Volume lifecycle (dm-crypt LUKS2), snapshots (dm-snapshot), NAS (NFS/SMB/iSCSI). `NasManager` orchestrates attach/detach with virtiofsd for VM sharing. `SecretStore` handles NAS credentials separately from the attestation-gated secrets.

- **ironkata-gateway** — eBPF programs (XDP ingress, TC egress) loaded via aya. Contains an embedded `ebpf/` subcrate compiled to BPF bytecode. The L7 proxy uses hyper+rustls.

- **ironkata-init** — PID 1 process with ratatui TUI dashboard. Manages system mounts, service supervision with exponential backoff restart, SIGCHLD reaping, and graceful shutdown.

- **katactl** — CLI with 12 subcommand groups. `IkataClient` aggregates all 9 gRPC service stubs. `--node http://[::1]:50051` bypasses mTLS for dev testing. Output supports table/json/yaml via the `Printable` trait.

### Patterns & Conventions

- **Error handling:** `thiserror` for all domain errors, never `Box<dyn Error>`. Each crate defines its own `Error` enum and `Result<T>` alias. API services convert domain errors to `tonic::Status`.

- **Unsafe code:** `#![deny(unsafe_code)]` is the default. Only 3 crates opt out: `ironkata-init` (signal handling), `ironkata-gateway` (eBPF), `ironkata-runtime` (AF_VSOCK). Never add `allow(unsafe_code)` to other crates.

- **Async:** All async code uses tokio. Manager structs are wrapped in `Arc<>` and shared across services. Internal state uses `tokio::sync::RwLock` (not `std::sync`).

- **gRPC services:** Each service impl struct wraps `Arc<Manager>`. Register with `XxxServiceServer::with_interceptor(impl, auth_interceptor.clone())` in `main.rs`. Streaming RPCs use `type XxxStream = Pin<Box<dyn Stream<...> + Send>>`.

- **Secrets/credentials:** Values must never appear in logs or on disk in plaintext. Use `zeroize::ZeroizeOnDrop` on any type holding secret data. Proto bytes containing secrets must be zeroized after copying to the response.

- **Persistence:** Manager state is stored as per-tenant JSON files under `/var/lib/ironkata/`. Records are keyed by `<tenant>/<name>` in `HashMap` caches backed by file persistence.

- **CLI commands:** Each subcommand module exports a `handle()` async fn. Output types implement `Printable` (for table) + `serde::Serialize` (for json/yaml). Hidden input uses `rpassword::read_password()`.

- **Proto field naming:** Several proto fields have non-obvious names documented in memory. Check the actual `.proto` file before assuming field names (e.g., `build_hash` not `git_sha`, `ram_used_gib` not `memory_used_mb`).

### Dev Mode Testing

```bash
# Start API server without mTLS (auto-detects missing certs)
./target/debug/ironkata-api &

# Test with CLI
./target/debug/katactl --node http://[::1]:50051 machine version
./target/debug/katactl --node http://[::1]:50051 secret list --tenant alpha
./target/debug/katactl --node http://[::1]:50051 attestation policy list --tenant alpha

# WSL2 prerequisites (if cgroup is read-only)
sudo mount -o remount,rw /sys/fs/cgroup
sudo mkdir -p /sys/fs/cgroup/ironkata /var/lib/ironkata /run/ironkata
sudo chown -R $(whoami) /sys/fs/cgroup/ironkata /var/lib/ironkata /run/ironkata
```

### QEMU Testing (ISO)

```bash
# Build ISO
make -C build iso

# Reset state disk and boot (2G RAM — runtime-rs reserves 256 MiB per VM)
dd if=/dev/zero of=build/dist/state.img bs=1M count=512 status=none && \
    mkfs.ext4 -L IRONKATA_STATE -F build/dist/state.img -q

qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \
  -cdrom build/dist/ironkata.iso \
  -drive file=build/dist/state.img,if=virtio,format=raw \
  -netdev user,id=net0,hostfwd=tcp::15054-:50051 \
  -device virtio-net-pci,netdev=net0 \
  -nographic -no-reboot

# Test API (after ~30s boot, DEV MODE is default GRUB entry)
./target/x86_64-unknown-linux-musl/release/katactl --node http://localhost:15054 machine version
```

**Runtime architecture:** `containerd → containerd-shim-kata-v2 (runtime-rs) → Dragonball VMM → Linux 6.12 guest`. Guest kernel and initrd are pre-built artifacts extracted from `build/_build/external/kata-static.tar.zst`. Kernel/initrd live at `/usr/lib/ironkata/kernel/` (not `/var/lib/` — STATE mount would hide them).
