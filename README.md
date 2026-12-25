# Katana OS

[![Katana OS pre-release v1.0.0-rc.1](https://img.shields.io/badge/pre--release-v1.0.0--rc.1-blue)](https://github.com/ANU8151/katana-os/releases)

[Quick Start](#quick-start) · [Documentation](#documentation-index)

Katana OS runs OCI containers in isolated micro-VMs on an immutable Linux
6.12.47 host. Manage nodes and workloads through `katanactl` over mTLS.
Production images omit a host shell and SSH.

- **Verified boot and rollback.** `dm-verity` protects the SquashFS root. A/B
  slots let the node verify an upgrade and roll back if boot health checks fail.
- **Kata Containers 4.5.0.** Containerd, runtime-rs, Dragonball and KVM give
  workloads a separate guest kernel.
- **Encrypted state and workload storage.** LUKS2 protects data at rest.
  Hardware TPM 2.0 or a hypervisor-provided vTPM 2.0 supports attestation and sealing.
- **eBPF L4 gateway.** XDP and TC enforce tenant ingress and egress policy,
  including traffic to published workload ports.

## Architecture

| Layer | Components |
| --- | --- |
| Boot and install | `katana-loader` verifies the root. `katana-installer` verifies signed payloads and writes A/B slots. |
| Machine control | `katana-machine` is Rust PID 1. It supervises daemons and publishes the resource graph. `katana-api` serves operators over gRPC. |
| Workload runtime | `katana-runtime` manages Kata micro-VMs. `katana-storage` supplies encrypted block devices and mounted filesystems. |
| Networking and trust | `katana-network` reconciles links, addressing and DNS. `katana-gateway` enforces traffic policy. `katana-trustd` issues certificates. |
| Release artifacts | `katana-factory` builds ISO, UKI, PXE, raw disk and signed installer OCI artifacts from a versioned schematic. |

Katana packages the upstream static runtime-rs shim with the Dragonball
configuration and guest assets only. The shared shim includes other compiled
drivers. A source build can select Dragonball alone with
`RUNTIME_RS_BACKENDS=dragonball`. The [release pins](build/kata-guest/versions.env)
also select the matching guest kernel recipe for early dm-verity.

## Quick Start

### 1. Boot the maintenance ISO

Use `katana-metal.iso` for bare metal or Hyper-V, or `katana-qemu.iso` for QEMU
with OVMF. Boot in UEFI mode with Secure Boot off for the standard ISO. Enable
hardware virtualization and expose nested virtualization when running as a VM.
Keep the ISO attached during installation. See the [platform setup guide](docs/QUICKSTART.md#prepare-the-node)
and [factory build instructions](docs/FACTORY.md#build-the-distribution) for local artifacts.

### 2. Install and connect

Put the matching `katanactl` binary on your workstation's `PATH`. Use the
maintenance IP shown on the node console. Set the **whole disk to erase**. Use
the device the node reports, such as `/dev/sda` for Hyper-V or SCSI-backed QEMU,
`/dev/vda` for VirtIO QEMU, or `/dev/nvme0n1` for bare-metal NVMe.

```bash
NODE=192.0.2.10
INSTALL_DISK=/dev/sda
katanactl gen config katana-demo "https://${NODE}:50051" \
  --install-disk "$INSTALL_DISK"
katanactl apply-config --insecure --node "$NODE" --file katana-demo/machineconfig.yaml
```

`katanactl` generates the runtime PKI and embeds the mTLS credentials in the
generated files. On a trusted provisioning network, `apply-config --insecure`
automatically trusts the maintenance CA on first use. The node verifies the
signed installer before writing the disk. See [maintenance trust](docs/SECURITY.md#maintenance-trust)
for fingerprint verification before install.

Boot from the installed disk after installation and wait for `Running`.
Keep `machineconfig.yaml` and `kataconfig` private.

```bash
katanactl --config katana-demo/kataconfig machine phase
```

### 3. Deploy the demo Stack

The node needs access to the image registry. Generate a Stack, apply it, and
check `workload list` until `app` is `Running`.

```bash
katanactl template stack --output katana-compose.yaml
katanactl --config katana-demo/kataconfig compose up --file katana-compose.yaml
katanactl --config katana-demo/kataconfig workload list --tenant demo
```

To remove the demo, use the same Stack file. This also deletes its declared volume and data.

```bash
katanactl --config katana-demo/kataconfig compose down --file katana-compose.yaml
```

## Documentation Index

[Browse the Katana OS documentation](https://anu8151.github.io/katana-os/) for searchable guides and the CLI reference.

| Guide | Covers |
| --- | --- |
| [Quick Start](docs/QUICKSTART.md) | Bare-metal, Hyper-V and QEMU setup, installation, contexts and mTLS |
| [Hyper-V Quickstart](docs/hyper-v-quickstart.md) | Windows VM setup, offline installation, ISO removal and end-to-end workload tests |
| [Stack specification](docs/STACK_SPEC.md) | Workload YAML, 256 MiB RAM minimum, encrypted volumes and L4 policy |
| [Operations](docs/OPERATIONS.md) | A/B OTA upgrades, diagnostics, troubleshooting, builds and the E2E matrix |
| [Security](docs/SECURITY.md) | Threat model, dm-verity, LUKS2, TPM/vTPM sealing and tenant isolation |
| [Architecture](docs/ARCHITECTURE.md) | Boot sequence, runtime components, MachineConfig and resource graph |
| [Image factory](docs/FACTORY.md) | Artifact formats, signing, registry setup and release publishing |
| [CLI reference](docs/CLI.md) | Command syntax, options and examples |
| [Community testing](CONTRIBUTING.md) | Release candidate setup, hardware reports and pull requests |

## License

[Apache License 2.0](LICENSE) · [Attribution](NOTICE) · [Third-party licenses](THIRD_PARTY_LICENSES.md)
