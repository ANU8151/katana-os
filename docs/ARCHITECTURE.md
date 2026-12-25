# Architecture

See the [overview](https://github.com/ANU8151/katana-os/blob/main/README.md#architecture) for the major layers and
[Security](SECURITY.md) for the trust boundaries.

## Project Structure

| Crate | Role |
|-------|------|
| `katanactl` | CLI client — manages the OS via gRPC |
| `katana-api` | Runtime gRPC services and maintenance endpoints |
| `katana-init` | Builds `katana-machine`, the PID 1 binary for mounts, resource reconciliation, service supervision and graceful shutdown |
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

### Boot sequence

1. UEFI or GRUB loads the kernel and small zstd initrd. `katana-loader` verifies and mounts the root. Live media supplies `/katana/rootfs.squashfs` and its verity tree. Installed nodes use the A/B root and verity partitions.
2. `katana-machine` (PID 1) mounts the system filesystems and available STATE, then starts the console and supervises the separate network daemon. Dashboard, shutdown and poweroff are multicall hardlink entrypoints.
3. `katana-network` continuously reconciles network state and writes `/run/katana/network-state.json` and readiness markers. `katana-pki` issues leaf certificates using the configured or locally generated CA.
4. The service reconciler supervises `ntpd`, `containerd`, `katana-trustd`, `katana-gateway` and `katana-api` as the node becomes ready.

Without an applied configuration, the node enters [maintenance mode](QUICKSTART.md#install-and-connect).
At runtime, Kata attaches encrypted workload storage as a raw block device or
mounted filesystem. The runtime monitors workloads and can recreate crashed VMs
through containerd. `workload exec` streams output from the command run through
the Kata shim and reports its exit status.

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

`katana-network` reports readiness to PID 1 through `/run/katana/network/`.
The gateway applies tenant L4 rules on the packet path, including published
workload ports. See the [Stack policy fields](STACK_SPEC.md#gatewayrules).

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

`katanactl gen config` and `katanactl config generate` use the shared
`katana-common` schema. This example includes optional pins supplied by the factory.
`machine.install.schematic_id` and `machine.factory.schematic.id` should match
to preserve the Talos-like guarantee that the live boot artifacts and installer
OCI came from the same schematic.

## Resource and extension contracts

Factory extensions are OCI overlays selected from signed versioned catalogs
and composed into the rootfs or initrd. `ExtensionStatus`, `machine sbom` and
support bundles carry their image, digest and version. Runtime service YAML
can still be loaded from `/etc/katana/extensions.d/`.
