# Iron-Kata-OS

Iron-Kata-OS is a Talos Linux-inspired immutable operating system designed for running secure workloads. It focuses on API-driven management, microVM isolation, and eBPF-based networking.

## Features

- **Immutable Design**: No SSH, no shell — everything is managed via a gRPC API.
- **Workload Isolation**: Runs workloads in Kata/Dragonball microVMs.
- **Multi-Tenancy**: Per-tenant network isolation (netns, VXLAN) and encrypted storage.
- **Security**: TPM2-based attestation, dm-crypt encrypted storage, and mTLS for API communication.
- **Networking**: High-performance eBPF-based networking (XDP/TC) and L7 proxying.
- **Init System**: Custom Rust-based PID 1 (`ironkata-init`) with a Ratatui TUI dashboard.

## Project Structure

The workspace is divided into several specialized crates:

- **`ikata`**: CLI client for managing the OS.
- **`ironkata-api`**: The core gRPC server implementing management services.
- **`ironkata-init`**: The system's PID 1 process, managing mounts and service supervision.
- **`ironkata-gateway`**: eBPF-based network gateway and L7 proxy.
- **`ironkata-runtime`**: MicroVM runtime management (Kata/Dragonball).
- **`ironkata-storage`**: Storage lifecycle management (LUKS2, snapshots, NAS).
- **`ironkata-secrets`**: Attestation and secret management service.
- **`ironkata-tenant`**: Multi-tenancy and network isolation logic.
- **`ironkata-proto`**: Generated gRPC client and server stubs.

## Getting Started

### Prerequisites

- Rust (latest stable)
- Docker (for building the OS image)
- `musl-tools` (for static compilation)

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
```

## License

This project is licensed under the terms of the MIT/Apache-2.0 license (see `Cargo.toml` for details).
