# Install Katana OS

Use matching amd64 installation media and operator CLI from the
[Katana OS releases](https://github.com/ANU8151/katana-os/releases). The standard
ISO carries a signed offline installer. Keep the ISO attached until installation
finishes. See [factory builds](FACTORY.md#build-the-distribution) for local media.

## Prepare the node

| Environment | Boot and virtualization | Typical install disk |
| --- | --- | --- |
| Hyper-V | Create a Generation 2 VM with a virtual DVD drive, a separate virtual disk and a reachable virtual switch. Boot `katana-metal.iso` with Secure Boot disabled. Expose nested virtualization for Kata and enable a vTPM for TPM-backed features. | `/dev/sda` |
| QEMU | Boot `katana-qemu.iso` in UEFI mode with OVMF and Secure Boot disabled. Use KVM with nested virtualization for Kata. Attach a separate writable disk. | `/dev/vda` for VirtIO block or `/dev/sda` for SCSI |
| Bare metal | Boot `katana-metal.iso` from USB or virtual media in UEFI mode. Disable Secure Boot for the standard ISO and enable hardware virtualization. | `/dev/nvme0n1` for NVMe or `/dev/sda` for SATA/SCSI |

For a complete Windows PowerShell walkthrough, including VM creation, ISO
removal, networking, persistent storage and graceful shutdown tests, see the
[Hyper-V quickstart](hyper-v-quickstart.md).

Read the maintenance IP from the node console. From your workstation, reach the
node on TCP 50000 for CA discovery, 50001 for maintenance TLS and 50051 for the
installed API. Use direct access or forward the two maintenance ports at the same
port numbers for the commands below. Generate `kataconfig` with the runtime
address and port you will actually use. The [QEMU E2E harness](https://github.com/ANU8151/katana-os/blob/main/scripts/test-qemu-e2e.sh)
also shows how to use separately assigned forwarding ports with pinned trust.

## Install and connect

Put `katanactl` (or `katanactl.exe` on Windows) on your workstation's `PATH`.
Set the node IP and the **whole disk to erase**. Confirm the disk against the
node's inventory before running `apply-config`.

```bash
NODE=192.0.2.10
INSTALL_DISK=/dev/sda
katanactl gen config katana-demo "https://${NODE}:50051" \
  --install-disk "$INSTALL_DISK"
katanactl apply-config --insecure --node "$NODE" \
  --file katana-demo/machineconfig.yaml
```

`gen config` generates the runtime PKI and embeds it in
`katana-demo/machineconfig.yaml` and `katana-demo/kataconfig`. Keep both files
private. `apply-config --insecure` discovers the temporary maintenance CA and
uses it for that TLS request. Use this first-use trust flow on a trusted
provisioning network. For fingerprint verification before submitting the
configuration, see [maintenance trust](SECURITY.md#maintenance-trust).

The node verifies the signed installer, overwrites the target disk and reboots.
Boot from the installed disk, detaching the ISO if the machine boots it again.
Check the phase over mTLS using the generated context.

```bash
katanactl --config katana-demo/kataconfig machine phase
```

When the phase is `Running`, [deploy the demo Stack](https://github.com/ANU8151/katana-os/blob/main/README.md#3-deploy-the-demo-stack).
The node needs registry access to pull workload images. See
[troubleshooting](OPERATIONS.md#troubleshooting) for install and connection failures.

## Install from a factory registry

To select an online installer, add the factory URL, schematic ID and concrete
version. `gen config` writes an `amd64` / `metal` / `uki-v1` factory contract,
so use a registered schematic with those fields for this example. For a QEMU
factory schematic, align the generated `machine.factory.schematic` fields with
the [factory contract](ARCHITECTURE.md#machineconfig-v1-contract) before applying.
The CLI resolves the installer reference and verification key from the factory.
The node then pulls and verifies the signed OCI installer.

```bash
SCHEMATIC_ID='<schematic-id>'
katanactl gen config katana-online "https://${NODE}:50051" \
  --install-disk "$INSTALL_DISK" --factory https://factory.example.com \
  --schematic-id "$SCHEMATIC_ID" --version v1.0.0
katanactl apply-config --insecure --node "$NODE" \
  --file katana-online/machineconfig.yaml
```

See [factory installer requirements](FACTORY.md#installer-oci-and-factory-flow)
for registry access and signing.

## Manage contexts

`--config` selects the generated context file. Within a file containing multiple
contexts, use `--context` for one command or `ctx use` to change the default.
Keep `--config` when overriding the node so the CLI can load the context's mTLS
credentials. The override address must match the node certificate.

```bash
katanactl --config katana-demo/kataconfig ctx list
katanactl --config katana-demo/kataconfig ctx use katana-demo
katanactl --config katana-demo/kataconfig --context katana-demo machine version
katanactl --config katana-demo/kataconfig --node "$NODE" machine version
```

See the [context command reference](cli/configuration.md#katanactl-ctx).
