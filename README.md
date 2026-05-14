# Katana OS

Katana OS is a Talos Linux-inspired immutable operating system designed for running secure workloads. Everything is API-driven — no SSH, no shell. The system runs workloads in Kata/Dragonball microVMs with per-tenant network isolation, dm-crypt encrypted storage, and eBPF-based networking.

## Features

- **Immutable Design**: No SSH, no shell — everything is managed via a gRPC API with mTLS.
- **Workload Isolation**: Runs workloads in Kata/Dragonball microVMs via runtime-rs (Rust-based Kata shim). Block devices (dm-crypt LUKS2 volumes) are hot-plugged into VMs via OCI spec bind mounts and cgroup device allowlist entries.
- **Multi-Tenancy**: Per-tenant network isolation (netns, VXLAN) and encrypted storage.
- **Security**: mTLS mandatory in production (hard-fail if certs missing), with client authorization based on X.509 Subject Alternative Name (SAN) identities such as `DNS:katana-operator` instead of legacy Subject CN checks. Also includes TPM2-based attestation, dm-crypt encrypted STATE disk (key from EFI NVRAM or kernel cmdline), and zero-downtime 4-phase CA rotation. `workload create` is gated behind an attestation policy check. Dev mode requires explicit `katana.dev=1` on the kernel cmdline.
- **Networking**: High-performance eBPF-based networking (XDP/TC) and L7 proxying. `NetworkService` gRPC API: interface listing (with CIDR addresses), DNS configuration (`set_dns` → `/etc/resolv.conf`), and WireGuard peer management (`add`/`remove`/`status`) via the kernel UAPI socket — no external `wg` binary required.
- **Init System**: Custom Rust PID 1 (`katana-init`) with service supervision, LUKS2 STATE disk mount, PKI bootstrap, and NTP sync. A separate `katana-dashboard` binary renders a Ratatui TUI on the VGA console.
- **VM Auto-Restart**: `RuntimeManager` supervises workloads and automatically restarts crashed VMs via containerd re-create flow.
- **Exec Streaming**: `workload exec` streams stdout from kata-agent over AF_VSOCK using a length-prefixed ttrpc framing.

## Project Structure

The workspace is divided into specialized crates:

| Crate | Role |
|-------|------|
| `katanactl` | CLI client for managing the OS |
| `katana-api` | Core gRPC server (9 services) |
| `katana-init` | PID 1: mounts, PKI bootstrap, service supervision, graceful shutdown |
| `katana-dashboard` | Standalone TUI daemon — spawned by katana-init, renders on VGA console |
| `katana-gateway` | eBPF network gateway (XDP/TC) and L7 proxy |
| `katana-runtime` | MicroVM lifecycle via containerd + runtime-rs shim |
| `katana-storage` | Volume lifecycle (LUKS2, snapshots, NAS) |
| `katana-secrets` | TPM2 attestation and secret management |
| `katana-tenant` | Multi-tenancy: netns, VXLAN, per-tenant PKI |
| `katana-trustd` | PKI daemon: CA key in memory, issues leaf certs over Unix socket |
| `katana-controller` | COSI-style controller/reconciler runtime |
| `katana-platform` | Cloud/hypervisor detection (QEMU, Hetzner, DigitalOcean, VMware, nocloud) |
| `katana-scheduler` | Resource scheduling and cgroup management |
| `katana-crypto` | PKI primitives: rcgen-based cert generation, mTLS helpers |
| `katana-common` | Shared types: MachineConfig schema, machine_config deep-merge |
| `katana-bootloader` | A/B slot management (GRUB env) |
| `katana-proto` | Generated gRPC stubs (9 proto files) |

## Getting Started

### Prerequisites

- Rust (latest stable) with `x86_64-unknown-linux-musl` target
- Docker (for building the OS image)
- `protoc` available at `/usr/bin/protoc`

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

# Build dev ISO (katana.dev=1 GRUB entry is default)
make -C build dev-iso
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
# Start API without mTLS (requires katana.dev=1 — simulated via env here)
KATANA_DATA_DIR=/tmp/katana ./target/debug/katana-api &

# Test CLI
./target/debug/katanactl --node http://[::1]:50051 machine version
./target/debug/katanactl --node http://[::1]:50051 tenant list
```

### QEMU Dev-ISO Testing (quick iteration, no mTLS)

```bash
# Reset state disk and boot into DEV MODE (katana.dev=1, h2c, no TLS)
dd if=/dev/zero of=build/dist/state.img bs=1M count=512 status=none && \
    mkfs.ext4 -L KATANA_STATE -F build/dist/state.img -q

# NOTE: use -device e1000, not virtio-net-pci — virtio-net checksum offloading
#       stalls HTTP/2 SETTINGS frames through QEMU slirp NAT
qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \
  -cdrom build/dist/katana.iso \
  -drive file=build/dist/state.img,if=virtio,format=raw \
  -netdev user,id=net0,hostfwd=tcp::15054-:50051 \
  -device e1000,netdev=net0 \
  -nographic -no-reboot

# Test API (after ~30s boot, DEV MODE is the default GRUB entry)
./target/x86_64-unknown-linux-musl/release/katanactl --node http://localhost:15054 machine version
```

### Production Testing (libvirt KVM, Talos-style mTLS)

```bash
# Full integration test — builds ISO, boots VM, runs Talos-style bootstrap flow
./tests/full_testing_flow.sh

# Skip ISO rebuild
./tests/full_testing_flow.sh --no-build
```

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
1. GRUB → kernel + initrd → `/init` (busybox)
2. `katana-init` (PID 1): mounts proc/sys/dev/cgroup, STATE disk (LUKS2), PKI bootstrap
3. PKI bootstrap: if `machine.security.ca` is present in `/etc/katana/config.yaml` (operator-supplied via `katanactl gen-config`), uses that CA; otherwise self-generates an Ed25519 CA. Leaf cert identities are encoded in SAN DNS/IP entries and regenerated on every boot to reflect current DHCP IP.
4. `katana-trustd` started (CA key in memory, issues certs over Unix socket)
5. `katana-api`, `katana-gateway`, `containerd`, `ntpd` started and supervised
6. `katana-dashboard` spawned with stdout redirected to `/dev/tty0` (VGA console)

**Talos-style operator flow:**
```
katanactl machine gen-config --cluster-name prod --endpoint https://<IP>:50051
# → machineconfig.yaml (CA embedded) + kataconfig (client cert pre-populated)
# → operator client identity is carried as DNS:katana-operator in the cert SAN

katanactl machine apply-config --node <IP> --file machineconfig.yaml
# → node saves config, auto-reboots, comes up with mTLS

katanactl --config kataconfig machine version   # direct mTLS, no bootstrap step
```

**Security model:** mTLS is mandatory — `build_tls_config()` hard-fails if certs are absent. Client identity authorization parses DNS/URI SAN entries from the peer certificate and does not rely on Subject CN. Dev mode (`katana.dev=1` on kernel cmdline) is the only bypass and emits a `WARN` log per request. PKI bootstrap failure halts boot. STATE disk encryption key sourced from kernel cmdline → EFI NVRAM → generated via `/dev/urandom` (no fallback).

**CA rotation:** 4-phase zero-downtime rotation (AddNewCA → ReissueLeaf → SwapPrimary → RemoveOld). State persisted to `/var/lib/katana/pki/ca-rotation.json` for crash recovery. `reissue_server_cert()` generates fresh ECDSA P-256 leaf certs signed by the new CA with atomic rename semantics.

## License

This project is licensed under the terms of the MIT/Apache-2.0 license (see `Cargo.toml` for details).
