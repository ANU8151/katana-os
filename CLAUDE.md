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
cargo test -p katana-storage

# Run a specific test by name
cargo test -p katana-storage --test nas_integration test_nas_store_crud

# Lint (CI enforces zero warnings)
cargo clippy --workspace -- -D warnings

# Format check
cargo fmt --check

# Full CI check sequence
cargo fmt --check && cargo clippy --workspace -- -D warnings && cargo test --workspace

# Build OS image (requires Docker)
make -C build all
```

**Binaries produced:** `katana-init` (PID 1), `katana-api` (gRPC server), `katana-gateway` (eBPF), `katana-dashboard` (TUI), `katana-trustd` (PKI daemon), `katactl` (CLI)

**Proto compilation:** `crates/katana-proto/build.rs` compiles all 9 `.proto` files from `proto/` via `tonic_build`. Adding a new proto requires updating both `build.rs` (add to `protos` array) and `crates/katana-proto/src/lib.rs` (add `tonic::include_proto!` module).

## Architecture

Katana is a Talos Linux-inspired immutable OS. Everything is API-driven — no SSH, no shell. The system runs workloads in Kata/Dragonball microVMs (via runtime-rs, the Rust-based Kata shim) with per-tenant network isolation, dm-crypt encrypted storage, and eBPF-based networking.

### Data Flow

```
katactl CLI ──gRPC/mTLS──► katana-api ──► manager crates ──► Linux kernel
                              │
                    ┌─────────┼─────────────┐
                    ▼         ▼             ▼
              TenantManager  StorageManager  RuntimeManager
              (netns,VXLAN)  (dm-crypt,NAS)  (microVM,vsock)
```

### Crate Dependency Graph (simplified)

```
katana-proto  ◄── katana-api ──► katana-tenant
                         │          katana-scheduler
                         │          katana-storage
                         │          katana-gateway
                         │          katana-secrets
                         │
katana-proto  ◄── katactl (CLI client)

katana-init (standalone PID 1, no gRPC dependency)
```

### Key Crates

- **katana-api** — gRPC server with 9 services. `main.rs` initializes all managers, builds TLS config, registers services with an auth interceptor, and runs `serve_with_shutdown`. **mTLS is mandatory**: `build_tls_config()` returns `Err` (not `Ok(None)`) if cert files are missing — the server refuses to start. Dev mode requires `katana.dev=1` on the kernel cmdline and emits a `WARN` log for every unauthenticated request. `WorkloadServiceImpl` holds `policy_store` + `dev_mode` fields: `create_workload` returns `FailedPrecondition` if the tenant has no attestation policies (bypassed in dev mode). `exec_in_workload` streams stdout from kata-agent over vsock using `async_stream`. CA rotation is a 4-phase state machine in `ca_rotation.rs`; `reissue_server_cert()` generates real ECDSA P-256 leaf certs (not a stub). `NetworkService` is fully implemented: `set_dns` writes `/etc/resolv.conf` atomically; WireGuard (`get_status`/`add_peer`/`remove_peer`) communicates via the kernel UAPI socket at `/var/run/wireguard/<iface>.sock` (line-oriented key=value protocol, keys as base64 in gRPC / hex on the wire); `list_interfaces` populates `addresses` via `nix::ifaddrs` in CIDR notation. `MaintenanceService` runs on port 50000 (plain gRPC, no auth) — exposes `ApplyConfig`/`GetCACert`/`IssueCertificate`. `ApplyConfig` saves machineconfig.yaml then writes `/run/katana/reboot-after-apply` to trigger a katana-init reboot (Talos-style auto-reboot on first-boot config apply).

- **katana-proto** — Generated code only. Each proto gets its own module (`machine`, `network`, `workload`, `gateway`, `tenant`, `resource`, `storage`, `attestation`, `secret`). Client and server stubs are both generated.

- **katana-runtime** — MicroVM lifecycle manager. `runtime.rs` orchestrates create/start/stop/supervise via containerd. `containerd.rs` is the gRPC client to containerd (OCI spec builder with Dragonball annotations, chain ID computation, task lifecycle). `agent.rs` speaks directly to kata-agent over AF_VSOCK (port 1024, ttrpc). Runtime flow: `containerd → containerd-shim-kata-v2 (runtime-rs, Rust, static-pie) → Dragonball VMM → Linux 6.12 guest + kata-agent`. Guest kernel: Dragonball-experimental 6.12.47; shared FS: `inline-virtio-fs` (embedded in shim, no separate virtiofsd). Runtime config: `/etc/katana/runtime.yaml`; Kata config: `/etc/kata-containers/configuration.toml`. Runtime class: `io.containerd.kata.v2`. Key features: block device hot-plug (dm-crypt volumes passed as bind mounts + cgroup allowlist entries in OCI spec), VM auto-restart on crash (`supervise()` detects `Failed` state and calls `restart_workload()`; requires `register_arc()` call after `Arc::new()`), exec streaming (`get_vsock_cid()` + `AgentClient::exec()` + `ExecStream::read_chunk()` over vsock).

- **katana-secrets** — Attestation + secret management. `AttestationVerifier` validates TPM2 quotes and issues Ed25519-signed tokens (15min TTL). `SecretManager` gates secret access on valid tokens. Secrets are TPM2-sealed at rest (file-based fallback when TPM unavailable).

- **katana-storage** — Volume lifecycle (dm-crypt LUKS2), snapshots (dm-snapshot), NAS (NFS/SMB/iSCSI). `NasManager` orchestrates attach/detach with virtiofsd for VM sharing. `SecretStore` handles NAS credentials separately from the attestation-gated secrets.

- **katana-gateway** — eBPF programs (XDP ingress, TC egress) loaded via aya. Contains an embedded `ebpf/` subcrate compiled to BPF bytecode. The L7 proxy uses hyper+rustls.

- **katana-init** — PID 1 process. Manages system mounts, LUKS2 STATE disk encryption (key from EFI NVRAM or cmdline; hard-fails if `/dev/urandom` unavailable), PKI bootstrap (hard-fails on error — no silent dev mode fallback), service supervision with exponential backoff restart, SIGCHLD reaping, and graceful shutdown. Spawns `katana-dashboard` as a child process with stdout redirected to `/dev/tty0`, and suppresses kernel printk to level 3 while the dashboard is running. On `katana.dev=1` cmdline: skips PKI bootstrap and services run without mTLS. **Reboot signals polled in main select loop:** `shutdown-requested` (dashboard 'q'), `reboot-after-apply` (maintenance ApplyConfig — Talos-style auto-reboot), `install-pending` (disk installer). PKI bootstrap (`pki.rs`): on first boot checks `/etc/katana/config.yaml` for `machine.security.ca` — if present (operator-supplied via `katactl gen-config`), uses that CA instead of self-generating; leaf certs (server, gateway) are always regenerated from the CA on every boot to reflect current DHCP IP in the SAN.

- **katana-dashboard** — Standalone Ratatui TUI binary. Spawned by `katana-init` with inherited `/dev/tty0` stdout. Polls `/run/katana/service-status.json` every 2 s for service state. Writes `/run/katana/shutdown-requested` when the user presses `q`; `katana-init` polls this file to trigger graceful shutdown. Exits cleanly if stdout is not a TTY (headless mode).

- **katana-trustd** — PKI daemon. CA private key lives only in memory (never written to disk after load). Issues leaf certs over a Unix socket (`/run/katana/trustd.sock`). Started by `katana-init` before `katana-api`. In maintenance mode both trustd and api start (gateway/containerd skipped). Exposes `GetCaCert` RPC via `MaintenanceService` plain gRPC on port 50000.

- **katactl** — CLI with 12 subcommand groups. `KatanaClient` aggregates all 9 gRPC service stubs. `--node http://[::1]:50051` bypasses mTLS for dev testing. Output supports table/json/yaml via the `Printable` trait. **Talos-style bootstrap flow:** `katactl machine gen-config --cluster-name <n> --endpoint <url>` generates an Ed25519 CA + operator client cert offline and writes `machineconfig.yaml` (CA embedded under `machine.security.ca`) and `kataconfig` (client cert pre-populated) — no separate bootstrap/issue-cert steps needed. Then `katactl machine apply-config --node <IP> -f machineconfig.yaml` pushes config via maintenance port 50000, triggering an automatic node reboot; after reboot `katactl --config kataconfig` connects directly with mTLS.

### Patterns & Conventions

- **Error handling:** `thiserror` for all domain errors, never `Box<dyn Error>`. Each crate defines its own `Error` enum and `Result<T>` alias. API services convert domain errors to `tonic::Status`.

- **Unsafe code:** `#![deny(unsafe_code)]` is the default. Only 4 crates opt out: `katana-init` (signal handling + libc dup2), `katana-dashboard` (libc isatty/setenv), `katana-gateway` (eBPF), `katana-runtime` (AF_VSOCK). Never add `allow(unsafe_code)` to other crates.

- **Async:** All async code uses tokio. Manager structs are wrapped in `Arc<>` and shared across services. Internal state uses `tokio::sync::RwLock` (not `std::sync`).

- **gRPC services:** Each service impl struct wraps `Arc<Manager>`. Register with `XxxServiceServer::with_interceptor(impl, auth_interceptor.clone())` in `main.rs`. Streaming RPCs use `type XxxStream = Pin<Box<dyn Stream<...> + Send>>`.

- **Secrets/credentials:** Values must never appear in logs or on disk in plaintext. Use `zeroize::ZeroizeOnDrop` on any type holding secret data. Proto bytes containing secrets must be zeroized after copying to the response.

- **Persistence:** Manager state is stored as per-tenant JSON files under `/var/lib/katana/`. Records are keyed by `<tenant>/<name>` in `HashMap` caches backed by file persistence.

- **CLI commands:** Each subcommand module exports a `handle()` async fn. Output types implement `Printable` (for table) + `serde::Serialize` (for json/yaml). Hidden input uses `rpassword::read_password()`.

- **Proto field naming:** Several proto fields have non-obvious names documented in memory. Check the actual `.proto` file before assuming field names (e.g., `build_hash` not `git_sha`, `ram_used_gib` not `memory_used_mb`).

### Dev Mode Testing (QEMU slirp — quick iteration)

**Note:** mTLS is mandatory — `katana-api` hard-fails if cert files are absent AND `katana.dev=1` is not in `/proc/cmdline`. For quick local testing use the dev-ISO GRUB entry (h2c, no certs).

```bash
# Build ISO and reset state disk
make -C build iso
dd if=/dev/zero of=build/dist/state.img bs=1M count=512 status=none && \
    mkfs.ext4 -L KATANA_STATE -F build/dist/state.img -q

# Boot (DEV MODE is default GRUB entry — h2c on port 50051, no TLS)
# NOTE: use e1000 not virtio-net-pci — virtio-net checksum offloading stalls
#       HTTP/2 SETTINGS frames through QEMU slirp NAT
qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \
  -cdrom build/dist/katana.iso \
  -drive file=build/dist/state.img,if=virtio,format=raw \
  -netdev user,id=net0,hostfwd=tcp::15054-:50051 \
  -device e1000,netdev=net0 \
  -nographic -no-reboot

# Test API (after ~30s boot)
./target/x86_64-unknown-linux-musl/release/katactl --node http://localhost:15054 machine version
./target/x86_64-unknown-linux-musl/release/katactl --node http://localhost:15054 secret list --tenant alpha
```

### Production Testing (libvirt KVM — Talos-style, mTLS)

Full integration test mirroring the real operator flow. Requires libvirt + KVM.

```bash
# Run all tests (builds ISO, boots VM, gen-config, apply-config, mTLS tests)
./tests/full_testing_flow.sh

# Skip ISO rebuild if already built
./tests/full_testing_flow.sh --no-build
```

**Flow:**
1. `katactl machine gen-config` — generates Ed25519 CA + client cert offline; writes `machineconfig.yaml` (CA embedded) and `kataconfig` (client cert pre-populated)
2. VM boots production ISO (no `katana.dev=1`) → enters maintenance mode → port 50000 ready
3. `katactl machine apply-config --node <IP> -f machineconfig.yaml` — pushes config, node auto-reboots
4. After reboot: PKI bootstrap uses operator CA; mTLS API comes up on port 50051
5. All tests run using `kataconfig` credentials — no separate bootstrap/issue-cert steps

Network: `tests/katana-kvm/katana-net.xml` (libvirt bridge `10.100.0.0/24`, NAT). Define once with `virsh net-define`.

**Runtime architecture:** `containerd → containerd-shim-kata-v2 (runtime-rs) → Dragonball VMM → Linux 6.12 guest`. Guest kernel and initrd are pre-built artifacts extracted from `build/_build/external/kata-static.tar.zst`. Kernel/initrd live at `/usr/lib/katana/kernel/` (not `/var/lib/` — STATE mount would hide them).
