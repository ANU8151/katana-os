# Iron-Kata-OS

Iron-Kata-OS is a Talos Linux-inspired immutable operating system designed for running secure workloads. It focuses on API-driven management, microVM isolation, and eBPF-based networking.

## Features

- **Immutable Design**: No SSH, no shell — everything is managed via a gRPC API.
- **Workload Isolation**: Runs workloads in Kata/Dragonball microVMs via runtime-rs (Rust-based Kata shim). Block devices (dm-crypt LUKS2 volumes) are hot-plugged into VMs via OCI spec bind mounts and cgroup device allowlist entries.
- **Multi-Tenancy**: Per-tenant network isolation (netns, VXLAN) and encrypted storage.
- **Security**: TPM2-based attestation, dm-crypt encrypted storage, and mTLS for API communication. `workload create` is gated behind an attestation policy check — tenants must have at least one policy registered before launching workloads (bypassed in dev mode).
- **Networking**: High-performance eBPF-based networking (XDP/TC) and L7 proxying.
- **Init System**: Custom Rust-based PID 1 (`ironkata-init`) with a Ratatui TUI dashboard.
- **VM Auto-Restart**: `RuntimeManager` supervises workloads and automatically restarts crashed VMs via containerd re-create flow.
- **Exec Streaming**: `workload exec` streams stdout from kata-agent over AF_VSOCK using a length-prefixed ttrpc framing.

## Project Structure

The workspace is divided into several specialized crates:

- **`ikata`**: CLI client for managing the OS.
- **`ironkata-api`**: The core gRPC server implementing management services.
- **`ironkata-init`**: The system's PID 1 process, managing mounts and service supervision.
- **`ironkata-gateway`**: eBPF-based network gateway and L7 proxy.
- **`ironkata-runtime`**: MicroVM runtime management. Orchestrates Dragonball microVMs via containerd + runtime-rs shim. Communicates with kata-agent over AF_VSOCK. Supports block device hot-plug, VM auto-restart on crash, and exec streaming.
- **`ironkata-storage`**: Storage lifecycle management (LUKS2, snapshots, NAS).
- **`ironkata-secrets`**: Attestation and secret management service.
- **`ironkata-tenant`**: Multi-tenancy and network isolation logic.
- **`ironkata-proto`**: Generated gRPC client and server stubs.

## Getting Started

### Prerequisites

- Rust (latest stable)
- Docker (for building the OS image)
- `musl-tools` (for static compilation)
- `protoc` — if not installed system-wide, download to `/tmp/protoc/` and prefix commands: `PROTOC=/tmp/protoc/bin/protoc cargo ...`

### Build Commands

```bash
# Check the workspace
cargo check --workspace

# Build all crates (debug)
cargo build --workspace

# Build release binaries (static musl)
cargo build --workspace --release --target x86_64-unknown-linux-musl

# Build the full OS image (requires Docker)
make -C build all
```

### Testing

```bash
# Run all tests
cargo test --workspace

# Run tests for a specific crate
cargo test -p ironkata-storage
```

## Architecture

```
ikata CLI ──gRPC/mTLS──► ironkata-api ──► manager crates ──► Linux kernel
                              │
                    ┌─────────┼─────────────┐
                    ▼         ▼             ▼
              TenantManager  StorageManager  RuntimeManager
              (netns,VXLAN)  (dm-crypt,NAS)  (microVM,vsock)
                                                   │
                                             containerd
                                                   │
                                    containerd-shim-kata-v2
                                       (runtime-rs, Rust)
                                                   │
                                           Dragonball VMM
                                                   │
                                      Linux 6.12 guest + kata-agent
```

**Workload runtime flow:** `RuntimeManager` sends OCI specs with Dragonball annotations to containerd. containerd invokes `containerd-shim-kata-v2` (runtime-rs, statically linked Rust binary). The shim boots a Dragonball microVM with the pre-built Dragonball-experimental kernel (6.12.47) and kata-alpine initrd. kata-agent runs as PID 1 inside the guest and is reachable over AF_VSOCK (port 1024). dm-crypt volumes are passed as block device bind mounts in the OCI spec. `supervise()` detects VM crashes and triggers `restart_workload()` automatically. `exec_in_workload` streams command output via AF_VSOCK using `ExecStream::read_chunk()`.

## License

This project is licensed under the terms of the MIT/Apache-2.0 license (see `Cargo.toml` for details).
