# Katana OS

Katana OS is a Talos Linux-inspired immutable operating system designed for running secure workloads. Everything is API-driven — no SSH, no shell. The system runs workloads in Kata/Dragonball microVMs with per-tenant network isolation, dm-crypt encrypted storage, and eBPF-based networking.

## Features

- **Immutable Design**: No SSH, no shell — everything is managed via a gRPC API with mTLS.
- **Workload Isolation**: Runs workloads in Kata/Dragonball microVMs via runtime-rs (Rust-based Kata shim). Block devices (dm-crypt LUKS2 volumes) are hot-plugged into VMs via OCI spec bind mounts and cgroup device allowlist entries.
- **Multi-Tenancy**: Per-tenant network isolation (netns, VXLAN) and encrypted storage.
- **Security**: mTLS mandatory in production (hard-fail if certs missing), client authorization via X.509 SAN (`DNS:katana-operator`), TPM2-based attestation, dm-crypt encrypted STATE disk, and zero-downtime 4-phase CA rotation. `workload create` is gated behind an attestation policy check. Dev mode requires explicit `katana.dev=1` on the kernel cmdline.
- **Networking**: eBPF-based networking (XDP/TC) and L7 proxying via `katana-gateway`. A dedicated `katana-network` daemon owns NIC link monitoring, DHCP, and connectivity probing — fully decoupled from PID 1. `NetworkService` gRPC API: interface listing (CIDR addresses), DNS configuration, and WireGuard peer management via the kernel UAPI socket.
- **Init System**: Custom Rust PID 1 (`katana-init`) with declarative service supervision (event-driven, zero polling). Network stack, PKI bootstrap, and dashboard each run as independent processes. `katana-dashboard` renders a Ratatui TUI on the VGA console.
- **A/B Upgrades**: `katana-bootloader` manages GRUB/sd-boot slot switching. Staged upgrades write a record to STATE and execute on next boot. `katanactl machine upgrade` streams progress.
- **Extension Services**: Custom services can be dropped into `/etc/katana/extensions.d/` as YAML specs and are supervised by katana-init alongside built-in services.
- **VM Auto-Restart**: `RuntimeManager` supervises workloads and automatically restarts crashed VMs via containerd re-create flow.
- **Exec Streaming**: `workload exec` streams stdout from kata-agent over AF_VSOCK using length-prefixed ttrpc framing.

## Project Structure

| Crate | Role |
|-------|------|
| `katanactl` | CLI client — manages the OS via gRPC |
| `katana-api` | Core gRPC server (10 services + maintenance endpoint) |
| `katana-init` | PID 1: mounts, service supervision, graceful shutdown |
| `katana-network` | Network daemon: NIC link, DHCP, connectivity controllers |
| `katana-pki` | PKI oneshot binary: CA + leaf cert generation on boot |
| `katana-dashboard` | Standalone TUI daemon — 5-tab Ratatui UI on VGA console |
| `katana-loader` | Stage-1 initrd: dm-verity verify + squashfs mount + switch_root |
| `katana-installer` | Disk installer: GPT partition, squashfs copy, bootloader setup |
| `katana-bootloader` | A/B slot management (GRUB grubenv / sd-boot) |
| `katana-gateway` | eBPF network gateway (XDP/TC) and L7 proxy |
| `katana-runtime` | MicroVM lifecycle via containerd + runtime-rs shim |
| `katana-storage` | Volume lifecycle (LUKS2, snapshots, NAS) |
| `katana-secrets` | TPM2 attestation and secret management |
| `katana-tenant` | Multi-tenancy: netns, VXLAN, per-tenant PKI |
| `katana-trustd` | PKI daemon: CA key in memory, issues leaf certs over Unix socket |
| `katana-crypto` | PKI primitives: rcgen-based cert generation, mTLS helpers |
| `katana-common` | Shared types: MachineConfig schema, multi-doc YAML deep-merge |
| `katana-controller` | COSI-style controller/reconciler runtime |
| `katana-platform` | Cloud/hypervisor detection (QEMU, Hetzner, DigitalOcean, VMware) |
| `katana-scheduler` | Resource scheduling and cgroup management |
| `katana-proto` | Generated gRPC stubs (12 proto files) |

## Getting Started

### Prerequisites

- Rust (latest stable) with `x86_64-unknown-linux-musl` target
- `protoc` at `/usr/bin/protoc`
- `xorriso`, `mtools`, `squashfs-tools`, `zstd` for ISO builds

### Build Commands

```bash
# Check the workspace
cargo check --workspace

# Build all crates (debug)
cargo build --workspace

# Build release binaries (static musl)
cargo build --workspace --release --target x86_64-unknown-linux-musl

# Lint (CI enforces zero warnings)
cargo clippy --workspace -- -D warnings

# Build the full OS image
make -C build iso
```

### Testing

```bash
# Run all tests
cargo test --workspace

# Run tests for a specific crate
cargo test -p katana-storage
```

### Dev Mode (local, no ISO)

```bash
# Start API without mTLS (KATANA_DEV=1 simulates katana.dev=1 cmdline)
KATANA_DEV=1 KATANA_DATA_DIR=/tmp/katana ./target/debug/katana-api &

# Test CLI
./target/debug/katanactl --node http://[::1]:50051 machine version
./target/debug/katanactl --node http://[::1]:50051 tenant list
```

### QEMU Dev-ISO Testing (quick iteration, no mTLS)

```bash
# Build ISO
make -C build iso

# Boot into DEV MODE GRUB entry (katana.dev=1, plain gRPC on port 50051)
# NOTE: use -device e1000, not virtio-net-pci — virtio-net checksum offloading
#       stalls HTTP/2 SETTINGS frames through QEMU slirp NAT
qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \
  -cdrom build/dist/katana.iso \
  -netdev user,id=net0,hostfwd=tcp::15054-:50051 \
  -device e1000,netdev=net0 \
  -nographic -no-reboot

# Test API (after ~30s boot — select "Katana OS — DEV" in GRUB)
./target/x86_64-unknown-linux-musl/release/katanactl --node http://localhost:15054 machine version
```

### Production Testing (QEMU UEFI, Talos-style mTLS)

Two-phase test: the ISO installs Katana OS to a virtual disk, then the VM boots from that disk through the full Talos-style bootstrap flow.

```bash
# CI-safe QEMU integration test — install phase + boot phase + mTLS bootstrap
sudo ./tests/qemu_testing_flow.sh

# Local KVM/nested workload integration test
sudo ./tests/kvm_testing_flow.sh --keep-vm
```

Requires: `qemu-system-x86_64`, `qemu-img`, OVMF firmware (`/usr/share/OVMF/OVMF_CODE.fd`), `nc`. Logs written to `/tmp/katana-test-logs/`.

## Architecture

```
katanactl CLI ──gRPC/mTLS──► katana-api ──► manager crates ──► Linux kernel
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

**Boot sequence:**
1. GRUB → kernel + initrd → `katana-loader` (dm-verity verify, squashfs mount, switch_root)
2. `katana-init` (PID 1): mounts proc/sys/dev/cgroup, STATE disk (LUKS2), scans PCI for NIC/storage drivers
3. Spawns `katana-dashboard` (TUI on VGA console) and `katana-network` daemon early
4. `katana-network` acquires DHCP address, writes `/run/katana/network/address-assigned`
5. `katana-pki` oneshot runs: generates CA (or uses operator CA from config) + leaf certs
6. `ServiceReconciler` starts and supervises: `ntpd`, `containerd`, `katana-trustd`, `katana-gateway`, `katana-api`
7. If first boot (no config): enters **maintenance mode** on port 50000 — waits for `apply-config`

**Talos-style operator flow:**
```
katanactl machine gen-config --cluster-name prod --endpoint https://<IP>:50051
# → machineconfig.yaml (CA embedded under machine.security.ca)
# → kataconfig (client cert pre-populated, no separate bootstrap step needed)

katanactl machine apply-config --node <IP> --file machineconfig.yaml
# → node saves config, auto-reboots, comes up with mTLS on port 50051

katanactl --config kataconfig machine version   # direct mTLS
```

**Security model:** mTLS is mandatory — `build_tls_config()` hard-fails if certs are absent. Client identity is verified via DNS/URI SAN entries (not Subject CN). Dev mode (`katana.dev=1` on kernel cmdline or `KATANA_DEV=1` env) is the only bypass and emits a `WARN` per request. PKI bootstrap failure halts boot.

**CA rotation:** 4-phase zero-downtime rotation (AddNewCA → ReissueLeaf → SwapPrimary → RemoveOld). State persisted to `/var/lib/katana/pki/ca-rotation.json` for crash recovery.

**Network architecture:** `katana-network` runs as a supervised daemon, owns all network state, and communicates readiness to PID 1 via filesystem markers in `/run/katana/network/`. This decouples network stack churn (DHCP renewals, link flaps) from the service supervisor loop.

## License

This project is licensed under the terms of the MIT/Apache-2.0 license (see `Cargo.toml` for details).
