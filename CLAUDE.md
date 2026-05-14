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

**Binaries produced:** `katana-loader` (stage-1 initrd: verity verify + rootfs mount + switch_root), `katana-init` (PID 1), `katana-api` (gRPC server), `katana-gateway` (eBPF), `katana-dashboard` (TUI), `katana-trustd` (PKI daemon), `katanactl` (CLI)

**Proto compilation:** `crates/katana-proto/build.rs` compiles all 9 `.proto` files from `proto/` via `tonic_build`. Adding a new proto requires updating both `build.rs` (add to `protos` array) and `crates/katana-proto/src/lib.rs` (add `tonic::include_proto!` module).

## Architecture

Katana is a Talos Linux-inspired immutable OS. Everything is API-driven — no SSH, no shell. The system runs workloads in Kata/Dragonball microVMs (via runtime-rs, the Rust-based Kata shim) with per-tenant network isolation, dm-crypt encrypted storage, and eBPF-based networking.

### Data Flow

```
katanactl CLI ──gRPC/mTLS──► katana-api ──► manager crates ──► Linux kernel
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
katana-proto  ◄── katanactl (CLI client)

katana-loader (stage-1 initrd binary, standalone — no workspace dependencies)
katana-init (standalone PID 1, no gRPC dependency)
```

### Key Crates

- **katana-api** — gRPC server with 9 services. `main.rs` initializes all managers, builds TLS config, registers services with an auth interceptor, and runs `serve_with_shutdown`. **mTLS is mandatory**: `build_tls_config()` returns `Err` (not `Ok(None)`) if cert files are missing — the server refuses to start. Dev mode requires `katana.dev=1` on the kernel cmdline and emits a `WARN` log for every unauthenticated request. `WorkloadServiceImpl` holds `policy_store` + `dev_mode` fields: `create_workload` returns `FailedPrecondition` if the tenant has no attestation policies (bypassed in dev mode). `exec_in_workload` streams stdout from kata-agent over vsock using `async_stream`. CA rotation is a 4-phase state machine in `ca_rotation.rs`; `reissue_server_cert()` generates real ECDSA P-256 leaf certs (not a stub). `NetworkService` is fully implemented: `set_dns` writes `/etc/resolv.conf` atomically; WireGuard (`get_status`/`add_peer`/`remove_peer`) communicates via the kernel UAPI socket at `/var/run/wireguard/<iface>.sock` (line-oriented key=value protocol, keys as base64 in gRPC / hex on the wire); `list_interfaces` populates `addresses` via `nix::ifaddrs` in CIDR notation. `MaintenanceService` runs on port 50000 (plain gRPC, no auth) — exposes `ApplyConfig`/`GetCACert`/`IssueCertificate`. `ApplyConfig` saves machineconfig.yaml then writes `/run/katana/reboot-after-apply` to trigger a katana-init reboot (Talos-style auto-reboot on first-boot config apply).

- **katana-proto** — Generated code only. Each proto gets its own module (`machine`, `network`, `workload`, `gateway`, `tenant`, `resource`, `storage`, `attestation`, `secret`). Client and server stubs are both generated.

- **katana-runtime** — MicroVM lifecycle manager. `runtime.rs` orchestrates create/start/stop/supervise via containerd. `containerd.rs` is the gRPC client to containerd (OCI spec builder with Dragonball annotations, chain ID computation, task lifecycle). `agent.rs` speaks directly to kata-agent over AF_VSOCK (port 1024, ttrpc). Runtime flow: `containerd → containerd-shim-kata-v2 (runtime-rs, Rust, static-pie) → Dragonball VMM → Linux 6.12 guest + kata-agent`. Guest kernel: Dragonball-experimental 6.12.47; shared FS: `inline-virtio-fs` (embedded in shim, no separate virtiofsd). Runtime config: `/etc/katana/runtime.yaml`; Kata config: `/etc/kata-containers/configuration.toml`. Runtime class: `io.containerd.kata.v2`. Key features: block device hot-plug (dm-crypt volumes passed as bind mounts + cgroup allowlist entries in OCI spec), VM auto-restart on crash (`supervise()` detects `Failed` state and calls `restart_workload()`; requires `register_arc()` call after `Arc::new()`), exec streaming (`get_vsock_cid()` + `AgentClient::exec()` + `ExecStream::read_chunk()` over vsock).

- **katana-secrets** — Attestation + secret management. `AttestationVerifier` validates TPM2 quotes and issues Ed25519-signed tokens (15min TTL). `SecretManager` gates secret access on valid tokens. Secrets are TPM2-sealed at rest (file-based fallback when TPM unavailable).

- **katana-storage** — Volume lifecycle (dm-crypt LUKS2), snapshots (dm-snapshot), NAS (NFS/SMB/iSCSI). `NasManager` orchestrates attach/detach with virtiofsd for VM sharing. `SecretStore` handles NAS credentials separately from the attestation-gated secrets.

- **katana-gateway** — eBPF programs (XDP ingress, TC egress) loaded via aya. Contains an embedded `ebpf/` subcrate compiled to BPF bytecode. The L7 proxy uses hyper+rustls.

- **katana-loader** — Stage-1 initrd binary (`/init` inside the cpio.gz). Runs before `switch_root`; its responsibilities are: (1) verify the rootfs squashfs against the dm-verity root hash passed on the kernel cmdline, (2) mount the verified squashfs read-only, (3) present the disk-selection installer UI if no STATE partition is found (sets `KATANA_INSTALL_DISK` env var), (4) `execv` into `katana-init` as PID 1 via `switch_root`. Compiled as a static musl binary; no workspace crate dependencies. Source: `crates/katana-loader/`.

- **katana-init** — PID 1 process. Declarative controller architecture (see § Talos-Style Controller Architecture below). Manages system mounts, LUKS2 STATE disk encryption, PKI bootstrap, and graceful shutdown. Spawns `katana-dashboard` as a child process with stdout redirected to `/dev/tty0`. On `katana.dev=1` cmdline: skips PKI bootstrap, services run without mTLS. PKI bootstrap (`pki.rs`): on first boot checks `/etc/katana/config.yaml` for `machine.security.ca` — if present (operator-supplied via `katanactl gen-config`), uses that CA; leaf certs always regenerated from the CA on every boot to reflect the current DHCP IP in the SAN.

- **katana-dashboard** — Standalone Ratatui TUI binary. Spawned by `katana-init` with inherited `/dev/tty0` stdout. Exits cleanly if stdout is not a TTY (headless mode). Writes `/run/katana/shutdown-requested` when `q` is pressed; `katana-init` polls this file to trigger graceful shutdown.

  **UI Architecture — Fixed-Top / Tabbed-Bottom:**
  ```
  ┌─ top_bar (1 row) ─ hostname · uptime · cpu · ram ──────────────────────┐
  ├─ NODE ─────────────┬─ SERVICES ──────────┬─ NETWORK ───── (9 rows) ────┤
  ├─ CPU gauge ────────┴─ RAM gauge ──────────────────────── (3 rows) ──────┤
  ├─ [1] NODE LOGS  [2] NETWORK  [3] STORAGE  [4] SERVICES  (tab bar 1row) ┤
  ├─ tab_content (Fill — ≥70% of terminal height on 40+ row consoles) ──────┤
  └─ footer keybinds (1 row) ───────────────────────────────────────────────┘
  ```
  - **Tab 1 NODE LOGS (default):** Live `/dev/kmsg` stream. `kmsg_reader.rs` spawns a dedicated OS thread: phase 1 drains history (last 50 entries, non-blocking) → phase 2 blocks on new messages. Each tick drains `mpsc::Receiver<LogEntry>` into the `LogPanel` ring buffer (max 1000). Auto-scrolls to newest when `scroll_offset == 0`; `↑↓` to scroll manually.
  - **Tab 2 NETWORK:** Interface table (sysfs `/sys/class/net/`), routing table (`/proc/net/route`), DNS servers (`/etc/resolv.conf`).
  - **Tab 3 STORAGE:** Block devices (`/sys/block/`, detects dm-crypt LUKS / dm-verity by DM UUID prefix), filtered mount table (`/proc/mounts`, kernel pseudo-fs hidden).
  - **Tab 4 SERVICES:** Managed service processes from `/run/katana/service-status.json` + static list of katana-init internal controllers (tokio tasks in PID 1).

  **Key files:** `src/dashboard/app.rs` (`App` struct + `ActiveTab` enum), `src/dashboard/layout.rs` (single-pass layout computation), `src/dashboard/panels/{tab_bar,network_panel,storage_panel,services_panel,log_panel}.rs`, `src/kmsg_reader.rs`.

  **Data flow:** `katana-init` writes `/run/katana/service-status.json` on state changes → dashboard polls every 2 s → state-change events emitted as `LogEntry` into the log panel.

- **katana-trustd** — PKI daemon. CA private key lives only in memory (never written to disk after load). Issues leaf certs over a Unix socket (`/run/katana/trustd.sock`). Started by `katana-init` before `katana-api`. In maintenance mode both trustd and api start (gateway/containerd skipped). Exposes `GetCaCert` RPC via `MaintenanceService` plain gRPC on port 50000.

- **katanactl** — CLI with 12 subcommand groups. `KatanaClient` aggregates all 9 gRPC service stubs. `--node http://[::1]:50051` bypasses mTLS for dev testing. Output supports table/json/yaml via the `Printable` trait. **Talos-style bootstrap flow:** `katanactl machine gen-config --cluster-name <n> --endpoint <url>` generates an Ed25519 CA + operator client cert offline and writes `machineconfig.yaml` (CA embedded under `machine.security.ca`) and `kataconfig` (client cert pre-populated) — no separate bootstrap/issue-cert steps needed. Then `katanactl machine apply-config --node <IP> -f machineconfig.yaml` pushes config via maintenance port 50000, triggering an automatic node reboot; after reboot `katanactl --config kataconfig` connects directly with mTLS.

### Talos-Style Controller Architecture (MANDATORY)

`katana-init` uses a **declarative controller model** mirroring Talos Linux's `machined`.  Every controller is an independent, long-running `tokio::spawn` task.  All coordination happens through a shared `Registry` of `watch` channels — no locks, no polling sleeps, no force-spawns.

#### Registry (`src/registry.rs`)

The central shared-state bus.  `Arc<Registry>` is passed to every controller.

| Field | Type | Written by | Read by |
|---|---|---|---|
| `link` | `watch::Sender<LinkStatus>` | `NetworkLinkController` | `DhcpController`, `ServiceReconciler` |
| `address` | `watch::Sender<AddressStatus>` | `DhcpController` | `ConnectivityController`, PKI wait, `ServiceReconciler` |
| `connectivity` | `watch::Sender<ConnectivityStatus>` | `ConnectivityController` | `ServiceReconciler` |
| `service_health` | `Arc<RwLock<HashMap<&str, bool>>>` | health-watcher tasks | `ServiceReconciler` |
| `health_gen` | `watch::Sender<u64>` | ALL (via `registry.notify()`) | `ServiceReconciler::wait_for_deps()` |

**`registry.notify()`** — every controller calls this after any state change.  It increments `health_gen`, waking all `wait_for_deps()` callers instantly — zero latency, zero CPU.

#### Controllers (`src/controllers/`)

**`network_link.rs` — NetworkLinkController**
- Opens `AF_NETLINK / NETLINK_ROUTE` socket, binds to `RTMGRP_LINK` (group 1).
- Wraps fd in `tokio::io::unix::AsyncFd` — zero CPU while waiting for kernel push events.
- Parses `RTM_NEWLINK` / `RTM_DELLINK` for `IFLA_OPERSTATE` changes on non-virtual interfaces.
- Wire constants: `RTM_NEWLINK=16`, `RTM_DELLINK=17`, `IFLA_IFNAME=3`, `IFLA_OPERSTATE=16`, `IF_OPER_UP=6`.
- Fast path: sysfs check on startup (link already UP on second boot).
- Falls back to 500ms sysfs polling if socket creation fails.
- Replaces the old one-shot `wait_for_link_up()` in `main.rs` — runs **forever**, emitting both UP and DOWN events.

**`dhcp.rs` — DhcpController**
- Subscribes to `registry.link` via `watch::Receiver::changed()` — zero CPU wait.
- On `LinkStatus::Up`: calls `katana_platform::dhcp::dhcp_acquire(iface)` (native Rust DHCP, no subprocess).
- Applies lease via `ip addr add` / `ip route add default via`.  Writes `/etc/resolv.conf`.
- Updates `registry.address`, calls `registry.notify()`.
- Spawns background renewal task at 50% of lease TTL; clears address on renewal failure.
- On `LinkStatus::Down`: clears `registry.address`, calls `registry.notify()`.

**`connectivity.rs` — ConnectivityController**
- Subscribes to `registry.address`.
- On `AddressStatus::Assigned`: probes `8.8.8.8:53` via TCP every 30s (no raw socket required).
- 3 consecutive failures → `ConnectivityStatus::Degraded`.  Recovery → `Connected` immediately.
- Updates `registry.connectivity`, calls `registry.notify()`.

**`service_reconciler.rs` — ServiceReconciler**

The core controller.  Replaces the legacy `ServiceManager`.

*Dependency model* — services declare two dependency kinds in `SERVICE_TABLE` (`services.rs`):
```rust
pub struct ServiceEntry {
    pub depends_on: &'static [&'static str], // other services (health-checked)
    pub network_deps: &'static [NetworkDep], // registry state
    ...
}

pub enum NetworkDep {
    LinkUp,            // registry.link = Up
    AddressAssigned,   // registry.address = Assigned
    Connected,         // registry.connectivity = Connected
}
```

*Reconcile loop* — wakes on ANY registry state change (zero CPU between events):
```rust
tokio::select! {
    _ = gen_rx.changed()  => {}   // service health changed
    _ = link_rx.changed() => {}   // NIC link changed
    _ = addr_rx.changed() => {}   // DHCP address changed
    _ = conn_rx.changed() => {}   // connectivity changed
    _ = tick              => {}   // 1s timer for restart windows
}
// Re-evaluate all service deps; spawn/terminate as needed.
```

*`wait_for_deps()`* — blocks until ALL service health deps AND network deps are met.  Subscribes to `health_gen` before the first check (no missed wakeups).  Logs every 30s.  **Never force-spawns.**

*`check_dep_violations()`* — on every reconcile tick, verifies RUNNING services still have all deps met.  If a dep is lost (e.g., `katana-trustd` health fails, or DHCP address cleared), the service is SIGTERMed and transitioned to `Restarting` — it will not restart until the dep is satisfied again.

*`handle_restarts()`* — snapshot dep check before spawning a `Restarting` service.  Never blocks the reconcile loop.

#### Current SERVICE_TABLE (`services.rs`)

| Service | `depends_on` | `network_deps` | Notes |
|---|---|---|---|
| `ntpd` | — | `AddressAssigned` | Useless without IP; OnFailure policy |
| `containerd` | — | — | Local Unix socket only |
| `katana-trustd` | — | — | Local Unix socket only |
| `katana-api` | `katana-trustd` | — | Control plane; does NOT depend on containerd |
| `katana-gateway` | — | `AddressAssigned` | Needs node IP for eBPF forwarding rules |

#### Rules That MUST NOT Be Violated

1. **No `tokio::time::sleep()` in any dependency wait path.** Use `watch::Receiver::changed().await`.
2. **No timeout-based force-spawn.** A service stays `Pending`/`Restarting` indefinitely until deps are met.
3. **No `platform.configure_network()` call in `main.rs`.** Network configuration is owned by `DhcpController`.
4. **All controllers must call `registry.notify()` after any state write** so `wait_for_deps()` wakes.
5. **`katana-api` depends only on `katana-trustd`, never on `containerd`.** Control plane ≠ workload runtime.
6. **`setup_ephemeral_dirs()` must be called** when `mount_state()` returns false — before any service starts.
7. **All service stdout/stderr must be piped** through `Stdio::piped()` + async reader → `tracing::info!/warn!` → KmsgLayer → `/dev/kmsg`. No file redirect.
8. **Adding a new service that needs writable dirs** → also add those dirs to `mounts::setup_ephemeral_dirs()` AND add appropriate `network_deps` to the `ServiceEntry`.

---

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
./target/x86_64-unknown-linux-musl/release/katanactl --node http://localhost:15054 machine version
./target/x86_64-unknown-linux-musl/release/katanactl --node http://localhost:15054 secret list --tenant alpha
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
1. `katanactl machine gen-config` — generates Ed25519 CA + client cert offline; writes `machineconfig.yaml` (CA embedded) and `kataconfig` (client cert pre-populated)
2. VM boots production ISO (no `katana.dev=1`) → enters maintenance mode → port 50000 ready
3. `katanactl machine apply-config --node <IP> -f machineconfig.yaml` — pushes config, node auto-reboots
4. After reboot: PKI bootstrap uses operator CA; mTLS API comes up on port 50051
5. All tests run using `kataconfig` credentials — no separate bootstrap/issue-cert steps

Network: `tests/katana-kvm/katana-net.xml` (libvirt bridge `10.100.0.0/24`, NAT). Define once with `virsh net-define`.

**Runtime architecture:** `containerd → containerd-shim-kata-v2 (runtime-rs) → Dragonball VMM → Linux 6.12 guest`. Guest kernel and initrd are pre-built artifacts extracted from `build/_build/external/kata-static.tar.zst`. Kernel/initrd live at `/usr/lib/katana/kernel/` (not `/var/lib/` — STATE mount would hide them).
