# Architecture

## Features

- **API management.** Operators use `katanactl` over mTLS. Production media omit SSH and a host shell.
- **Workload isolation.** Katana Runtime runs OCI workloads in Kata Containers 4.4.0 micro-VMs using containerd, runtime-rs, Dragonball and KVM. It attaches LUKS2-backed workload volumes to guests as block devices or mounted filesystems.
- **Multi-Tenancy**: Per-tenant network isolation (netns, VXLAN) and encrypted storage.
- **Attestation and storage.** Katana uses the node's TPM 2.0 for attestation and TPM-backed secret storage. A virtualized Katana node can use a vTPM 2.0 exposed by its hypervisor. Workload volume encryption uses dm-crypt/LUKS2 with Katana's volume key derivation.
- **Networking.** The eBPF L4 gateway applies tenant ingress and egress policy on the packet path, including published workload ports. `katana-network` reconciles interfaces, addressing, routes and DNS independently of PID 1.
- **Machine Runtime**: Custom Rust PID 1 (`katana-machine`) with declarative service supervision and a resource graph. Network, API, and trust services remain separate daemons; dashboard, shutdown, and poweroff are multicall hardlink entrypoints.
- **A/B upgrades.** `katana-bootloader` manages GRUB/systemd-boot slot switching across the ROOT/VERITY A/B layout. The maintenance ISO carries a signed offline installer. Online installs and upgrades can use signed installer OCI images.
- **Image Factory**: `katana-factory` builds ISO, UKI, PXE, raw disk, and installer OCI artifacts from a content-addressed schematic. Factory metadata exposes a Talos-style boot-assets manifest, artifact matrix, and installer image reference for the same schematic/version contract.
- **System Extensions**: Runtime service YAML remains supported under `/etc/katana/extensions.d/`. Factory system extensions are OCI overlays resolved by signed catalog digest, composed into generated rootfs/initrd, and reported through `machine sbom`, `ExtensionStatus`, and support bundles with image/digest provenance.
- **VM Auto-Restart**: `RuntimeManager` supervises workloads and automatically restarts crashed VMs via containerd re-create flow.
- **Exec Streaming**: `workload exec` runs commands through the containerd Kata shim, streams stdout and stderr, and returns the command's exit status.

## Project Structure

| Crate | Role |
|-------|------|
| `katanactl` | CLI client — manages the OS via gRPC |
| `katana-api` | Runtime gRPC services and maintenance endpoints |
| `katana-machine` | PID 1/controller runtime: mounts, resource reconciliation, service supervision, graceful shutdown |
| `katana-network` | Network daemon: NIC link, DHCP, connectivity controllers |
| `katana-pki` | PKI oneshot binary: CA + leaf cert generation on boot |
| `katana-dashboard` | Five-tab Ratatui UI on the VGA console, exposed as a `katana-machine` multicall entrypoint |
| `katana-loader` | Small stage-1 initrd: discover live ISO/installed slots, dm-verity verify, squashfs mount, switch_root |
| `katana-installer` | Signed OCI installer: verified A/B disk installation and upgrades |
| `katana-bootloader` | A/B slot management (GRUB grubenv / sd-boot) |
| `katana-gateway` | eBPF L4 gateway (XDP/TC) and L7 proxy |
| `katana-runtime` | MicroVM lifecycle via containerd + runtime-rs shim |
| `katana-storage` | Volume lifecycle (LUKS2, snapshots, NAS) |
| `katana-secrets` | TPM2 attestation and secret management |
| `katana-tenant` | Multi-tenancy: netns, VXLAN, per-tenant PKI |
| `katana-trustd` | PKI daemon: CA key in memory, issues leaf certs over Unix socket |
| `katana-crypto` | PKI primitives: rcgen-based cert generation, mTLS helpers |
| `katana-common` | Shared types: MachineConfig, installer artifacts, A/B disk layout contract |
| `katana-controller` | COSI-style controller/reconciler runtime |
| `katana-platform` | Platform controllers: hardware detection, network/cluster/runtime reconciliation |
| `katana-scheduler` | Resource scheduling and cgroup management |
| `katana-factory` | Image factory: artifact builder and pull-only installer OCI registry frontend |
| `katana-proto` | Generated gRPC stubs (12 proto files) |

## Runtime and boot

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
1. Firmware/GRUB → kernel + small zstd initrd → `katana-loader`; live media supplies `/katana/rootfs.squashfs` plus its verity tree, while installed systems use A/B slot partitions.
2. `katana-machine` (PID 1): mounts proc/sys/dev/cgroup, STATE disk (LUKS2), scans PCI for NIC/storage drivers
3. Spawns `katana-dashboard` (TUI on VGA console) and `katana-network` daemon early
4. `katana-network` continuously reconciles link/DHCP/connectivity state and writes `/run/katana/network-state.json` plus readiness markers
5. `katana-pki` oneshot runs: generates CA (or uses operator CA from config) + leaf certs
6. `ServiceReconciler` starts and supervises: `ntpd`, `containerd`, `katana-trustd`, `katana-gateway`, `katana-api`
7. On first boot without a configuration, maintenance mode exposes CA discovery on TCP 50000 and accepts `apply-config` over TLS on TCP 50001.

`katana-machine` also writes an atomic live resource snapshot to
`/run/katana/machine-resources.json`. `katana-api` exposes that graph through
`ResourceService`, so operators can inspect the PID1 view of `MachineConfig`,
`BootMetadata`, `Service`, `NetworkAddress`, `StateDisk`, `PkiIdentity`,
`RuntimeStatus`, `UpgradeHealthPolicy`, and `ExtensionStatus`:

```bash
katanactl get MachineResource
katanactl get Service
katanactl get NetworkAddress
katanactl watch RuntimeStatus
katanactl inspect dependencies
```

Runtime service commands are deliberately ephemeral. `machine service-start`,
`machine service-stop`, and `machine service-restart` affect the current boot's
reconcile loop only; persistent desired state must be changed through
MachineConfig.

**Network architecture:** `katana-network` runs as a supervised daemon, owns all network state, and communicates readiness to PID 1 via filesystem markers in `/run/katana/network/`. This decouples network stack churn (DHCP renewals, link flaps) from the service supervisor loop.

## MachineConfig v1 contract

`MachineConfig` is the canonical persistent desired-state document for a node.
The v1 contract keeps install, network, PKI, factory schematic, system
extensions, and runtime policy in one YAML. This schema-valid example uses
illustrative IDs, digests and a public key. Use the values returned by your
[factory](FACTORY.md) before applying it.

```yaml
apiVersion: katana.io/v1
kind: MachineConfig
machine:
  install:
    disk: /dev/sda
    image: factory.example.com/metal-installer/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef:v1.0.0
    image_public_key: "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a"
    schematic_id: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
  factory:
    variant: production
    version: v1.0.0
    base_url: https://factory.example.com
    installer_image: factory.example.com/metal-installer/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef:v1.0.0
    schematic:
      id: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
      architecture: amd64
      platform: metal
      boot_model: uki-v1
    lock:
      boot_assets_digest: sha256:1111111111111111111111111111111111111111111111111111111111111111
      installer_manifest_digest: sha256:2222222222222222222222222222222222222222222222222222222222222222
      extension_catalog_digest: sha256:3333333333333333333333333333333333333333333333333333333333333333
      artifacts:
        iso:
          reference: https://factory.example.com/image/0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef/v1.0.0/metal-amd64.iso
          digest: sha256:4444444444444444444444444444444444444444444444444444444444444444
  extensions:
    catalog: https://factory.example.com/version/v1.0.0/extensions/official
    items:
      - name: katana/network-tools
        image: ghcr.io/example/network-tools:v1.0.0
        digest: sha256:5555555555555555555555555555555555555555555555555555555555555555
  runtime:
    default_runtime: kata
    nested_compatibility: true
    reserved_cpu: 0.5
    reserved_memory_mib: 512
    overcommit: 1.5
  upgrade:
    health_policy:
      require_api: true
      require_runtime: true
      require_network: false
      min_uptime_secs: 10
      timeout_secs: 300
```

`katanactl machine gen-config` and `katanactl config generate` build this YAML
from the shared `katana-common` schema rather than hand-written templates.
`machine.install.schematic_id` and `machine.factory.schematic.id` should match
to preserve the Talos-like guarantee that the live boot artifacts and installer
OCI came from the same schematic.

## Resource and extension contracts

- **Resource graph first:** PID 1 publishes `MachineConfig`, `BootMetadata`,
  `FactoryArtifact`, `NetworkLink`, `NetworkLease`, `NetworkAddress`,
  `StateDisk`, `PkiIdentity`, `RuntimeClass`, `UpgradeHealthPolicy`,
  `RuntimeStatus`, and `Service` resources through
  `/run/katana/machine-resources.json` and `ResourceService`.
- **Extension provenance:** factory extensions come from versioned catalogs and
  are reported with image/digest/version provenance through resources, SBOM, and
  support bundles.
