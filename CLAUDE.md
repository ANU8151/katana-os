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

# Build OS image (requires root for mksquashfs/xorriso)
make -C build all
```

**Binaries produced:** `katana-loader` (stage-1 initrd), `katana-init` (PID 1), `katana-pki` (PKI oneshot), `katana-network` (network daemon), `katana-api` (gRPC server), `katana-gateway` (eBPF), `katana-trustd` (PKI daemon), `katana-dashboard` (TUI), `katana-factory` (image factory web server), `katana-uploader` (OCI uploader), `katanactl` (CLI)

**Proto compilation:** `crates/katana-proto/build.rs` compiles all 12 `.proto` files from `proto/` via `tonic_build`. Adding a new proto requires updating both `build.rs` (add to `protos` array) and `crates/katana-proto/src/lib.rs` (add `tonic::include_proto!` module). Current protos: `attestation`, `events_sink`, `gateway`, `machine`, `maintenance`, `network`, `resource`, `secret`, `storage`, `tenant`, `trustd`, `workload`.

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
katana-crypto ◄── katana-pki (standalone PKI oneshot binary)

katana-proto  ◄── katana-api ──► katana-tenant
                         │          katana-scheduler
                         │          katana-storage
                         │          katana-gateway
                         │          katana-secrets
                         │
katana-proto  ◄── katanactl (CLI client)

katana-loader   (stage-1 initrd binary, standalone — no workspace deps)
katana-init     (PID 1, depends on katana-common, katana-bootloader, katana-platform)
katana-network  (network daemon, standalone — owns DHCP/link/connectivity)
katana-factory  (image factory web server — Axum + HTMX, OCI registry client)
katana-uploader (OCI artifact uploader — pushes vmlinuz/initrd/rootfs to registry)
```

### Key Crates

- **katana-api** — gRPC server with 10 services. `main.rs` initializes all managers, builds TLS config, registers services with an auth interceptor, and runs `serve_with_shutdown`. **mTLS is mandatory**: `build_tls_config()` returns `Err` (not `Ok(None)`) if cert files are missing — the server refuses to start. Dev mode is enabled by `katana.dev=1` on kernel cmdline OR `KATANA_DEV=1` env var; emits a `WARN` for every unauthenticated request. `WorkloadServiceImpl` holds `policy_store` + `dev_mode` fields: `create_workload` returns `FailedPrecondition` if the tenant has no attestation policies (bypassed in dev mode). `exec_in_workload` streams stdout from kata-agent over vsock using `async_stream`. CA rotation is a 4-phase state machine in `ca_rotation.rs`. `NetworkService` is fully implemented: `set_dns` writes `/etc/resolv.conf` atomically; WireGuard (`get_status`/`add_peer`/`remove_peer`) communicates via the kernel UAPI socket at `/var/run/wireguard/<iface>.sock`. `MaintenanceService` runs on port 50000 (plain gRPC, no auth) — exposes `ApplyConfig`/`GetCACert`/`IssueCertificate`. `ApplyConfig` is only accepted when `/run/katana/maintenance` exists; it saves machineconfig.yaml then writes `/run/katana/reboot-after-apply` to trigger a katana-init reboot. The maintenance endpoint starts **before** TLS/manager init so it is reachable immediately on boot. `tls_watch.rs` hot-rotates TLS certs every 30s.

- **katana-proto** — Generated code only. Each proto gets its own module. Client and server stubs are both generated. `rustls::crypto::ring::default_provider().install_default()` must be called in `main()` for any binary that uses TLS (ring and aws-lc-rs are both compiled in by default).

- **katana-runtime** — MicroVM lifecycle manager. `runtime.rs` orchestrates create/start/stop/supervise via containerd. `containerd.rs` is the gRPC client to containerd (OCI spec builder with Dragonball annotations, chain ID computation, task lifecycle). `agent.rs` speaks directly to kata-agent over AF_VSOCK (port 1024, ttrpc). Runtime flow: `containerd → containerd-shim-kata-v2 (runtime-rs, Rust, static-pie) → in-process Dragonball VMM → Linux 6.18 guest + kata-agent`. Shared FS is `inline-virtio-fs` inside the shim. Runtime config: `/etc/katana/runtime.yaml`; Kata config: `/etc/kata-containers/configuration-dragonball.toml`. Runtime class: `io.containerd.kata.v2`. Key features: block device hot-plug (dm-crypt volumes passed as bind mounts + cgroup allowlist entries in OCI spec), VM auto-restart on crash (`supervise()` detects `Failed` state and calls `restart_workload()`; requires `register_arc()` call after `Arc::new()`), exec streaming (`get_vsock_cid()` + `AgentClient::exec()` + `ExecStream::read_chunk()` over vsock).

- **katana-secrets** — Attestation + secret management. `AttestationVerifier` validates TPM2 quotes and issues Ed25519-signed tokens (15min TTL). `SecretManager` gates secret access on valid tokens. Secrets are TPM2-sealed at rest (file-based fallback when TPM unavailable).

- **katana-storage** — Volume lifecycle (dm-crypt LUKS2), snapshots (dm-snapshot), NAS (NFS/SMB/iSCSI). `NasManager` orchestrates attach/detach with virtiofsd for VM sharing. `SecretStore` handles NAS credentials separately from the attestation-gated secrets.

- **katana-gateway** — eBPF programs (XDP ingress, TC egress) loaded via aya. Contains an embedded `ebpf/` subcrate compiled to BPF bytecode. Health-checked via BPF map pins at `/sys/fs/bpf/katana/`. The L7 proxy uses hyper+rustls.

- **katana-crypto** — Crypto library shared across crates. Modules: `pki` (ECDSA P-256 cert generation, `generate_node_pki()`), `mtls` (mTLS config helpers), `tpm` (TPM2 integration). Exported: `CertificateAuthority`.

- **katana-pki** — Standalone oneshot binary (`/usr/local/bin/katana-pki`). Called by `katana-init` during boot (via `pki::bootstrap()` in `katana-init/src/pki.rs`). Reads `/etc/katana/config.yaml` for operator-supplied CA (`machine.security.ca`); if present uses it, otherwise generates a self-signed CA. PKI dir: `/var/lib/katana/pki`. **CA** (`ca.crt`/`ca.key`): generated once on first boot, never overwritten. **Leaf certs** (`server.crt`, `gateway.crt`): regenerated on every boot so the SAN always reflects the current DHCP-assigned IP. Writes `/run/katana/first-boot` marker on first boot.

- **katana-bootloader** — A/B slot management. `detect()` auto-detects GRUB (`/boot/grub/grubenv` exists) or sd-boot (`/boot/efi/loader/loader.conf` exists). Trait `Bootloader`: `get_active_slot()`, `set_next_slot(Slot)`, `commit_slot(Slot)`. Slots: `Slot::A`, `Slot::B`. Used by katana-init to confirm boot and by the upgrade path to stage slot B.

- **katana-installer** — Disk installer library. Two modes: **STATE-only** (format as ext4 KATANA_STATE) and **full install** (partition disk into EFI + ROOT-A + DATA/STATE, copy squashfs + bootloader). Full install requires squashfs artifacts at `/usr/lib/katana/kernel/` (vmlinuz, initrd, rootfs.squashfs) and systemd-boot EFI at `/usr/lib/katana/efi/`. Minimum disk: 2.5 GiB. Called from katana-init when `install.disk` is set in the machine config.

- **katana-loader** — Stage-1 initrd binary (`/init` inside the cpio.gz). Written in bare Rust (no std runtime). Responsibilities: (1) mount pseudo-filesystems (proc/sysfs/devtmpfs/devpts), (2) attach rootfs.squashfs + rootfs.squashfs.verity to loop devices, (3) create dm-verity device `/dev/mapper/katana-rootfs`, (4) create `/dev/kvm` node if missing, (5) bring loopback interface up, (6) `switch_root` into `katana-init`. All drivers are compiled into the monolithic kernel — no `.ko` loading. Source: `crates/katana-loader/`. No workspace crate dependencies.

- **katana-init** — PID 1 process. Declarative controller architecture (see § below). Boot sequence: PCI modalias scan → modprobe NICs/storage → spawn `katana-network` → spawn `katana-dashboard` → wait for DHCP address assigned marker → run `katana-pki` oneshot → create `ServiceReconciler` → enter reconcile loop. Key modules: `mounts` (STATE disk detection + LUKS2 encryption + ephemeral dirs), `pki` (delegates to `/usr/local/bin/katana-pki` subprocess), `sequencer` (boot phase tracking via `/run/katana/boot-phase`), `runfs` (safe writes to `/run/katana/`), `reaper` (SIGCHLD + zombie reaping), `watchdog` (hardware watchdog), `audit` (audit log), `oom` (OOM score management), `dns_cache` (local DNS caching), `control` (Unix control socket), `initrd` (initrd cleanup), `key_manager` (disk encryption key management). On `katana.dev=1`: skips PKI, services run without mTLS. On `katana.maintenance=1`: forces maintenance mode regardless of config state.

- **katana-network** — **Standalone daemon** that owns ALL network stack management. Spawned early by katana-init as a supervised service. Runs three controllers internally (see § below). Communicates readiness to katana-init via **filesystem markers** in `/run/katana/network/`: `link-up`, `address-assigned`, `connectivity-connected`. On shutdown clears all markers. katana-init polls `address-assigned` with a 250ms sleep loop before calling `katana-pki` — this is the ONE permitted polling sleep (pre-subscriber). All other network deps use the markers.

- **katana-dashboard** — Standalone Ratatui TUI binary. Spawned by `katana-init` early (before PKI/services). Exits cleanly if stdout is not a TTY (headless mode). Writes `/run/katana/shutdown-requested` when `q` is pressed; `katana-init` polls this file to trigger graceful shutdown.

  **UI Architecture — Fixed-Top / Tabbed-Bottom:**
  ```
  ┌─ top_bar (1 row) ─ hostname · uptime · cpu · ram ──────────────────────┐
  ├─ NODE ─────────────┬─ SERVICES ──────────┬─ NETWORK ───── (9 rows) ────┤
  ├─ CPU gauge ────────┴─ RAM gauge ──────────────────────── (3 rows) ──────┤
  ├─ [1] NODE LOGS [2] NETWORK [3] STORAGE [4] SERVICES [5] CONNECTIONS ───┤
  ├─ tab_content (Fill) ────────────────────────────────────────────────────┤
  └─ footer keybinds (1 row) ───────────────────────────────────────────────┘
  ```
  - **Tab 1 NODE LOGS (default):** Live `/dev/kmsg` stream. Dedicated OS thread drains history (last 50 entries) then blocks on new messages. Ring buffer max 1000. Auto-scrolls to newest; `↑↓` manual scroll.
  - **Tab 2 NETWORK:** Interface table (sysfs), routing table (`/proc/net/route`), DNS servers (`/etc/resolv.conf`).
  - **Tab 3 STORAGE:** Block devices (`/sys/block/`, detects dm-crypt LUKS / dm-verity by DM UUID prefix), filtered mount table.
  - **Tab 4 SERVICES:** Service state from `/run/katana/service-status.json`.
  - **Tab 5 CONNECTIONS:** Active network connections (tenant/workload view).

  **Key files:** `src/dashboard/app.rs` (`App` struct + `ActiveTab` enum with 5 variants), `src/dashboard/layout.rs`, `src/dashboard/panels/{tab_bar,network_panel,storage_panel,services_panel,log_panel,connections_panel,tenant_panel,top_bar,info_panels,resource_bar,footer}.rs`.

  **Data flow:** `katana-init` writes `/run/katana/service-status.json` on state changes → dashboard polls every 2s.

- **katana-trustd** — PKI daemon. CA private key lives only in memory (never written to disk after load). Issues leaf certs over a Unix socket (`/run/katana/trustd.sock`). Started by `katana-init` before `katana-api`. In maintenance mode both trustd and api start (gateway/containerd skipped).

- **katana-factory** — Image factory web server (Axum + HTMX). Serves a wizard UI for custom Katana ISO generation. **Build process**: Wizard collects hardware target / version / extensions → computes a schematic (SHA-256 of normalized config) → `GET /image/:id/:format` builds and streams the artifact. Supported formats: `iso`, `kernel`, `initramfs`. Boot assets (vmlinuz, initrd, rootfs.squashfs) are pulled from the OCI registry (default: `ghcr.io/anu8151/katana:v0.1.0`, configurable via `BASE_OCI_IMAGE` env) using the Katana custom media types. Falls back to local factory assets at `build/_factory/assets`. Source: `crates/katana-factory/`.

- **katana-uploader** — Standalone OCI artifact uploader. Pushes vmlinuz, initrd, and rootfs.squashfs to an OCI registry using Katana custom media types (e.g., `application/vnd.katana.image.vmlinuz`, `application/vnd.katana.image.initrd`, `application/vnd.katana.image.rootfs`). Used in the CI/build pipeline to publish boot assets. Source: `crates/katana-uploader/`.

- **katana-platform** — Platform controllers for hardware and cloud environment reconciliation. Contains ~48 controller files organized by domain: `address`, `block` (device/discovery/mount/system_disk/volume_config), `cluster` (config/endpoint/local_affiliate/member/node_identity), `files/etc`, `firewall`, `hostname`, `hardware` (cpu/memory/pci/smbios), `network` (bond/link/nftables/node_address/probe/route/routing_rule/time_server/vip/vlan), `perf` (cpu/memory), `runtime` (diagnostics/events_sink/extension_status/kernel_module/kernel_param/kmsg_log/machine_status/unique_token/watchdog_ctrl), `security` (secureboot/state), `sysctl`, `time/sync`. Detects: QEMU, Hetzner, DigitalOcean, VMware.

- **katanactl** — CLI. `KatanaClient` aggregates all gRPC service stubs. `--node http://[::1]:50051` bypasses mTLS for dev testing. `--insecure` skips TLS server cert verification. Output supports table/json/yaml via the `Printable` trait. See **katanactl Command Reference** below for the full command tree. **Talos-style bootstrap flow:** `katanactl machine gen-config` generates Ed25519 CA + operator client cert offline and writes `machineconfig.yaml` (CA embedded under `machine.security.ca`) and `kataconfig` (client cert pre-populated). Then `katanactl machine apply-config --node <IP> -f machineconfig.yaml` pushes config via maintenance port 50000, triggering automatic node reboot; after reboot `katanactl --config kataconfig` connects directly with mTLS.

---

### katanactl Command Reference

All commands support `--output table|json|yaml` (`-o`) unless noted as local (no gRPC).

#### `machine` — Node management

| Command | Description |
|---|---|
| `machine version` | Show node Katana version and build hash |
| `machine phase` | Show current boot phase (`Initialize → Bootstrap → Boot → Running`) |
| `machine platform` | Show detected platform (qemu, hetzner, digitalocean, vmware) |
| `machine stats` | Show live CPU/RAM/disk utilisation |
| `machine logs` | Stream node logs |
| `machine dmesg [--tail N]` | Stream kernel ring buffer (analogous to `talosctl dmesg`) |
| `machine mounts` | List active mounts |
| `machine df [--path P]` | Disk usage per filesystem |
| `machine net-stats` | Network interface statistics |
| `machine service-list` | List supervised services and their state |
| `machine service-start <svc>` | Start a supervised service |
| `machine service-stop <svc>` | Stop a supervised service |
| `machine service-restart <svc>` | Restart a supervised service |
| `machine security` | Show security status (TPM, SecureBoot, mTLS) |
| `machine diagnostics` | Run system diagnostics |
| `machine boot-status` | Show A/B slot boot status |
| `machine sbom` | Show software bill of materials |
| `machine members` | Show cluster member list |
| `machine audit-log [--since T] [--limit N]` | Stream audit log |
| `machine events [--tail N]` | Stream system events |
| `machine reboot [--mode hard\|graceful]` | Reboot the node |
| `machine shutdown` | Shutdown the node |
| `machine upgrade --image <ref>` | Upgrade Katana OS via A/B slot (streaming progress) |
| `machine rotate-ca` | Rotate the CA (4-phase zero-downtime: AddNewCA → ReissueLeaf → SwapPrimary → RemoveOld) |
| `machine reset [--wipe-data]` | Factory reset (wipe STATE disk) |
| `machine maintenance [--enter\|--exit]` | Enter/exit maintenance mode |
| `machine gen-config <cluster> <endpoint> [--install-disk D] [--out DIR]` | Generate `machineconfig.yaml` + `kataconfig` **offline** (no node needed) |
| `machine apply-config --node <IP> --file <f>` | Push machineconfig.yaml via maintenance port 50000; node auto-reboots |
| `machine config-apply --file <f>` | Apply MachineConfig via authenticated mTLS API (post-boot) |
| `machine bootstrap --node <IP>` | Fetch CA cert from maintenance endpoint; print FNV fingerprint |
| `machine issue-cert --node <IP> --client-id <id> --role <r>` | Issue leaf cert via maintenance endpoint |

#### `tenant` — Tenant lifecycle

| Command | Description |
|---|---|
| `tenant create --file <f>` | Create a tenant from YAML spec |
| `tenant list` | List all tenants |
| `tenant status <name>` | Show tenant status and resource usage |
| `tenant delete <name> [--force]` | Delete a tenant |
| `tenant rotate-key <name>` | Rotate the tenant's network encryption key |

#### `workload` — MicroVM lifecycle

| Command | Description |
|---|---|
| `workload create --tenant <t> --file <f>` | Create a Kata/Dragonball microVM workload |
| `workload list [--tenant <t>]` | List workloads |
| `workload delete --tenant <t> <name>` | Delete a workload |
| `workload stats --tenant <t> <name>` | Show workload resource stats |
| `workload exec --tenant <t> <name> -- <cmd…>` | Exec command in workload; streams stdout over vsock |

#### `network` — Network management

| Command | Description |
|---|---|
| `network list` | List network interfaces with CIDR addresses |
| `network set-dns --servers <s1,s2>` | Set DNS resolvers (writes `/etc/resolv.conf` atomically) |
| `network flight-recorder` | Snapshot the network flight recorder |
| `network wireguard status` | Show WireGuard interface status |
| `network wireguard add-peer` | Add a WireGuard peer |
| `network wireguard remove-peer` | Remove a WireGuard peer |

#### `storage` — Volume, snapshot, and NAS

| Command | Description |
|---|---|
| `storage volume create --name N --tenant T --type block --size G [--encrypted]` | Create a LUKS2-encrypted block volume |
| `storage volume list [--tenant T]` | List volumes |
| `storage volume delete --tenant T <name>` | Delete a volume |
| `storage volume attach --tenant T --workload W --volume V --path P` | Hot-plug volume into a running workload |
| `storage snapshot create --tenant T --volume V --name N` | Create a snapshot |
| `storage snapshot list [--tenant T] [--volume V]` | List snapshots |
| `storage snapshot restore --tenant T --snapshot S --volume V` | Restore volume from snapshot |
| `storage nas attach --tenant T --file <f>` | Attach NAS (NFS/SMB/iSCSI) |
| `storage nas detach --tenant T <nas-id>` | Detach NAS |
| `storage nas list [--tenant T]` | List NAS attachments |
| `storage secret add` | Add NAS credentials |
| `storage secret list` | List NAS credential entries |
| `storage secret delete <id>` | Delete NAS credential |

#### `gateway` — eBPF firewall

| Command | Description |
|---|---|
| `gateway status` | Show gateway health and BPF map pin status |
| `gateway rules list [--tenant T]` | List firewall rules |
| `gateway rules add --file <f>` | Add a firewall rule from YAML |
| `gateway rules remove <rule-id>` | Remove a firewall rule |
| `gateway bpf maps` | Dump BPF map contents |

#### `resources` — Resource usage and quotas

| Command | Description |
|---|---|
| `resources node` | Show node CPU/RAM/disk utilisation |
| `resources tenant <name>` | Show tenant resource consumption |
| `resources workload --tenant T <name>` | Show workload resource consumption |
| `resources quota set --tenant T --vcpus N --memory-mb M --storage-gib G` | Set tenant quota |

#### `logs` — Log streaming

| Command | Description |
|---|---|
| `logs node [--tail N] [--since T]` | Stream node logs |
| `logs tenant <name> [--tail N]` | Stream tenant logs |

#### `attestation` — TPM2 attestation

| Command | Description |
|---|---|
| `attestation status --tenant T` | Show attestation status for a tenant |
| `attestation revoke --tenant T <token-id>` | Revoke an attestation token |
| `attestation policy set --tenant T --file <f>` | Set an attestation policy |
| `attestation policy get --tenant T <policy-id>` | Get an attestation policy |
| `attestation policy list --tenant T` | List attestation policies |
| `attestation policy delete --tenant T <policy-id>` | Delete an attestation policy |

#### `secret` — TPM2-sealed secrets

| Command | Description |
|---|---|
| `secret create --tenant T --name N --file <f>` | Create a secret (TPM2-sealed at rest) |
| `secret list --tenant T` | List secrets |
| `secret delete --tenant T <name>` | Delete a secret |
| `secret rotate --tenant T <name>` | Rotate a secret value |
| `secret show --tenant T <name>` | Show secret value (requires valid attestation token) |

#### `config` — Local config generation (no node)

| Command | Description |
|---|---|
| `config generate [--file <f>]` | Generate a MachineConfig YAML skeleton locally |

#### `ctx` — Context management (local, no gRPC)

| Command | Description |
|---|---|
| `ctx add <name> <endpoint>... [--node IP]...` | Add a named context with optional default target nodes. Use global `--config C` to select the configuration file. |
| `ctx use <name>` | Switch active context |
| `ctx list` | List all contexts |
| `ctx remove <name>` | Remove a context |

#### `template` — Manifest generation

| Command | Description |
|---|---|
| `template stack [-o <file>]` | Generate a Stack manifest template |

#### `compose` — Declarative stack reconciliation

| Command | Description |
|---|---|
| `compose up -f <stack.yaml>` | Reconcile a Stack (idempotent: `[+]` created, `[=]` unchanged) |
| `compose down -f <stack.yaml>` | Destroy a Stack and all its resources |

#### `get` / `watch` — ResourceStore (COSI-style)

| Command | Description |
|---|---|
| `get <Kind>` | Get resources from the controller ResourceStore (Tenant, Workload, Volume, …) |
| `watch <Kind>` | Watch live resource changes via streaming RPC |

#### `inspect` — Internal structure

| Command | Description |
|---|---|
| `inspect dependencies` | Show the service/controller dependency graph |

#### `completion` — Shell completions

| Command | Description |
|---|---|
| `completion bash\|zsh\|fish\|powershell` | Generate shell completion script |

#### `tui` — Interactive terminal UI

| Command | Description |
|---|---|
| `tui` | Open the full interactive Katana TUI (connects to the active context) |

---

### Talos-Style Controller Architecture (MANDATORY)

`katana-init` uses a **declarative controller model** mirroring Talos Linux's `machined`. Every controller is an independent, long-running task. All coordination happens through a shared `Registry` + filesystem markers — no locks, no polling sleeps, no force-spawns.

#### katana-init Registry (`crates/katana-init/src/registry.rs`)

Minimal — only service health state. Network state is tracked via FS markers owned by `katana-network`.

| Field | Type | Written by | Read by |
|---|---|---|---|
| `service_health` | `Arc<RwLock<HashMap<&str, bool>>>` | health-watcher tasks | `ServiceReconciler` |
| `health_gen` | `watch::Sender<u64>` | any state change via `registry.notify()` | `ServiceReconciler::wait_for_deps()` |

**`registry.notify()`** — increments `health_gen`, waking all `wait_for_deps()` callers instantly.

#### katana-network Registry (`crates/katana-network/src/registry.rs`)

Full network state bus — internal to the `katana-network` binary.

| Field | Type | Written by | Read by |
|---|---|---|---|
| `link` | `watch::Sender<LinkStatus>` | `NetworkLinkController` | `DhcpController` |
| `address` | `watch::Sender<AddressStatus>` | `DhcpController` | `ConnectivityController` |
| `connectivity` | `watch::Sender<ConnectivityStatus>` | `ConnectivityController` | (logged) |

On any state change, katana-network writes/removes FS markers in `/run/katana/network/`:
- `link-up` — NIC link is UP
- `address-assigned` — DHCP IP assigned (file contains the IP string)
- `connectivity-connected` — external TCP connectivity confirmed

#### katana-network Controllers (`crates/katana-network/src/controllers/`)

**`network_link.rs` — NetworkLinkController**
- Opens `AF_NETLINK / NETLINK_ROUTE` socket, binds to `RTMGRP_LINK` (group 1).
- Wraps fd in `tokio::io::unix::AsyncFd` — zero CPU while waiting for kernel push events.
- Parses `RTM_NEWLINK` / `RTM_DELLINK` for `IFLA_OPERSTATE` changes on non-virtual interfaces.
- Wire constants: `RTM_NEWLINK=16`, `RTM_DELLINK=17`, `IFLA_IFNAME=3`, `IFLA_OPERSTATE=16`, `IF_OPER_UP=6`.
- Writes/removes `link-up` marker; updates `registry.link`.

**`dhcp.rs` — DhcpController**
- Subscribes to `registry.link` via `watch::Receiver::changed()` — zero CPU wait.
- On `LinkStatus::Up`: runs native Rust DHCP acquisition (no subprocess).
- Applies lease via `ip addr add` / `ip route add default via`. Writes `/etc/resolv.conf`.
- Writes `address-assigned` marker; updates `registry.address`.
- Spawns background renewal task at 50% of lease TTL; clears marker on renewal failure.
- On `LinkStatus::Down`: clears `registry.address`, removes `address-assigned` marker.

**`connectivity.rs` — ConnectivityController**
- Subscribes to `registry.address`.
- On `AddressStatus::Assigned`: probes DNS servers from DHCP Option 6 via TCP every 30s.
- 3 consecutive failures → `Degraded`. Recovery → `Connected` immediately.
- Writes/removes `connectivity-connected` marker.

#### katana-init Controllers (`crates/katana-init/src/controllers/`)

**`power.rs`** — Watches `/dev/input/event*` for `KEY_POWER` events on a dedicated OS thread. Triggers sync + ACPI power-off.

**`service_reconciler.rs` — ServiceReconciler**

The core controller. Supervises all services from `SERVICE_TABLE`.

*Dependency model* — services declare two dependency kinds in `SERVICE_TABLE` (`services.rs`):
```rust
pub struct ServiceEntry {
    pub depends_on: &'static [&'static str], // other services (health-checked)
    pub network_deps: &'static [NetworkDep], // FS marker state
    pub health_check: Option<HealthCheckKind>, // UnixSocket | Tcp | Paths
    ...
}

pub enum NetworkDep {
    LinkUp,            // /run/katana/network/link-up exists
    AddressAssigned,   // /run/katana/network/address-assigned exists
    Connected,         // /run/katana/network/connectivity-connected exists
}
```

*Reconcile loop* — wakes on health_gen change or 1s tick:
```rust
tokio::select! {
    _ = gen_rx.changed() => {}   // service health changed
    _ = tick             => {}   // 1s timer for restart windows
}
// Check FS markers for network deps. Re-evaluate all service deps; spawn/terminate as needed.
```

*`wait_for_deps()`* — blocks until ALL service health deps AND network deps (via FS markers) are met. Logs every 30s. **Never force-spawns.**

*`check_dep_violations()`* — on every reconcile tick, verifies RUNNING services still have all deps met. If a dep is lost, the service is SIGTERMed and transitioned to `Restarting`.

#### Current SERVICE_TABLE (`crates/katana-init/src/services.rs`)

| Service | `depends_on` | `network_deps` | `health_check` | Notes |
|---|---|---|---|---|
| `katana-network` | — | — | — | Supervised like any service; writes FS markers |
| `ntpd` | — | `AddressAssigned` | — | OnFailure policy |
| `containerd` | — | — | `UnixSocket(/run/containerd/containerd.sock)` | Local only |
| `katana-trustd` | — | — | `Paths(/run/katana/trustd.sock)` | Local only |
| `katana-gateway` | — | `AddressAssigned` | `Paths(/sys/fs/bpf/katana/...)` | 3 BPF map pins |
| `katana-api` | `containerd`, `katana-trustd`, `katana-gateway` | — | `Tcp([::1]:50051)` | Control plane |

#### Boot Phases (`crates/katana-init/src/sequencer.rs`)

Written to `/run/katana/boot-phase`. Order: `Initialize → Bootstrap → [Upgrade] → Boot|Maintenance → Running|Shutdown`. `Install` phase entered when disk installation triggers. `Maintenance` is parallel to `Boot` (same ordinal 4). `katanactl machine phase` reads this file.

#### Rules That MUST NOT Be Violated

1. **No `tokio::time::sleep()` in any dependency wait path.** Use `watch::Receiver::changed().await` or FS marker polling via inotify. The one exception: katana-init polling `address-assigned` marker with 250ms sleep before PKI bootstrap (pre-subscriber, unavoidable).
2. **No timeout-based force-spawn.** A service stays `Pending`/`Restarting` indefinitely until deps are met.
3. **No direct network configuration in `katana-init/src/main.rs`.** Network configuration is owned exclusively by `katana-network`.
4. **All controllers must call `registry.notify()` after any state write** so `wait_for_deps()` wakes.
5. **`katana-api` depends on `containerd`, `katana-trustd`, AND `katana-gateway`** — all three must be healthy before the API starts.
6. **`setup_ephemeral_dirs()` must be called** before any service starts.
7. **All service stdout/stderr must be piped** through `Stdio::piped()` + async reader → `tracing::info!/warn!` → KmsgLayer → `/dev/kmsg`. No file redirect.
8. **Adding a new service that needs writable dirs** → also add those dirs to `mounts::setup_ephemeral_dirs()` AND add appropriate `network_deps` to the `ServiceEntry`.

---

### Patterns & Conventions

- **Error handling:** `thiserror` for all domain errors, never `Box<dyn Error>`. Each crate defines its own `Error` enum and `Result<T>` alias. API services convert domain errors to `tonic::Status`.

- **Unsafe code:** `#![deny(unsafe_code)]` is the default. Crates that opt out: `katana-init` (signal handling, reboot(2)), `katana-loader` (raw Linux syscalls), `katana-dashboard` (libc isatty), `katana-gateway` (eBPF), `katana-runtime` (AF_VSOCK). Never add `allow(unsafe_code)` to other crates.

- **Async:** All async code uses tokio. Manager structs are wrapped in `Arc<>` and shared across services. Internal state uses `tokio::sync::RwLock` (not `std::sync`).

- **gRPC services:** Each service impl struct wraps `Arc<Manager>`. Register with `XxxServiceServer::with_interceptor(impl, auth_interceptor.clone())` in `main.rs`. Streaming RPCs use `type XxxStream = Pin<Box<dyn Stream<...> + Send>>`.

- **Secrets/credentials:** Values must never appear in logs or on disk in plaintext. Use `zeroize::ZeroizeOnDrop` on any type holding secret data. Proto bytes containing secrets must be zeroized after copying to the response.

- **Persistence:** Manager state is stored as per-tenant JSON files under `/var/lib/katana/`. Records are keyed by `<tenant>/<name>` in `HashMap` caches backed by file persistence.

- **CLI commands:** Each subcommand module exports a `handle()` async fn. Output types implement `Printable` (for table) + `serde::Serialize` (for json/yaml). Hidden input uses `rpassword::read_password()`.

- **Proto field naming:** Several proto fields have non-obvious names. Check the actual `.proto` file before assuming field names (e.g., `build_hash` not `git_sha`, `ram_used_gib` not `memory_used_mb`).

- **MachineConfig** (`crates/katana-common/src/machine_config.rs`): top-level `MachineConfig` → `MachineSpec` with fields: `hostname`, `network` (interfaces/nameservers/search_domains/routing_rules), `time`, `security` (cert_sans, tpm_enabled, CA PEM), `features`, `install` (`Option<InstallConfig>` with required `disk` field), `logging`, `api`, `storage`, `cluster`, `reservations`, `firewall`, `labels`, `watchdog_timeout_secs`, `sysctls`, `kernel_modules`, `extensions_dir`, `oom_score_expression`, `discovery`, `events_sink`. Supports multi-document YAML with deep-merge (later docs override earlier).

### Dev Mode Testing (QEMU — quick iteration)

**Note:** mTLS is mandatory — `katana-api` hard-fails if cert files are absent AND `katana.dev=1` is not in `/proc/cmdline`. For quick local testing use the dev-ISO GRUB entry.

```bash
# Build ISO
make -C build iso

# Boot (DEV MODE GRUB entry — plain gRPC on port 50051, no TLS)
# NOTE: use e1000 not virtio-net-pci — virtio-net checksum offloading stalls
#       HTTP/2 SETTINGS frames through QEMU slirp NAT
qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \
  -cdrom build/dist/katana.iso \
  -netdev user,id=net0,hostfwd=tcp::15054-:50051 \
  -device e1000,netdev=net0 \
  -nographic -no-reboot

# Test API (after ~30s boot)
./target/x86_64-unknown-linux-musl/release/katanactl --node http://localhost:15054 machine version
```

### Production Testing (QEMU UEFI + OVMF — Talos-style, mTLS)

Full integration test with two-phase boot (install → reboot → boot from disk). Uses QEMU + OVMF (UEFI), `virtio-net-pci` (works correctly with KVM, no slirp checksum issues). Both scripts require `sudo`.

```bash
# CI-safe QEMU integration test (no nested KVM workloads)
sudo ./tests/qemu_testing_flow.sh

# Full KVM integration test — nested -cpu host,+vmx for Kata workloads
sudo ./tests/kvm_testing_flow.sh [--keep-vm] [--mem MiB]
```

**Flow:**
1. Phase 1 (install): VM boots production ISO → installer writes OS to `STATE_DISK` → VM exits (`-no-reboot`)
2. `katanactl machine gen-config` — generates Ed25519 CA + client cert offline; writes `machineconfig.yaml` + `kataconfig`
3. Phase 2 (boot): VM boots from installed disk → enters maintenance mode → port 50000 ready
4. `katanactl machine apply-config --node <IP> -f machineconfig.yaml` — pushes config via port 50000, node auto-reboots
5. Phase 3 (running): PKI bootstrap uses operator CA; mTLS API comes up on port 50051
6. All tests run using `kataconfig` credentials

**QEMU setup:** OVMF UEFI firmware required (`/usr/share/OVMF/OVMF_CODE.fd`). State disk: `qemu-img create -f raw state.img 4G`. Ports forwarded: `50000` (maintenance) and `50051` (mTLS API). Logs: `/tmp/katana-test-logs/` (serial.log, qemu.log, diagnostics.log, test-run.log). Both test scripts pass `-cpu host,+vmx` to QEMU to propagate hardware virtualization flags for nested Kata microVMs.

**Runtime architecture:** `containerd → containerd-shim-kata-v2 (runtime-rs) → in-process Dragonball VMM → Linux 6.18 guest`. The guest kernel, fallback initrd, dm-verity base image, and root-hash metadata are extracted from `build/_build/external/kata-static.tar.zst` into `/usr/share/kata-containers/`. The configured boot path uses the base image plus `kernel_verity_params`; `inline-virtio-fs` runs inside the shim.
