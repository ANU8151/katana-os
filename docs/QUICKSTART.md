# Install Katana OS

Use matching amd64 ISO and operator CLI artifacts from the [Katana OS releases](https://github.com/ANU8151/katana-os/releases). The standard maintenance ISO carries a signed offline installer. Keep it attached until installation completes.

## Prepare the node

| Environment | Setup |
| --- | --- |
| Bare metal | Boot `katana-metal.iso` from USB or virtual media in UEFI mode. Use Secure Boot Off for the standard ISO, enable CPU virtualization, and identify the whole target disk. Typical targets are `/dev/nvme0n1` or `/dev/sda`. |
| Hyper-V | Use a Generation 2 VM with `katana-metal.iso` attached to the virtual DVD drive and a separate virtual disk. Use Secure Boot Off for the standard ISO. Expose nested CPU virtualization for Kata, attach a reachable virtual switch, and enable a vTPM 2.0 for TPM-backed features. Check the actual target device from the node before writing it. |
| QEMU | Boot `katana-qemu.iso` under OVMF, attach a writable VirtIO disk such as `/dev/vda`, and use KVM with nested virtualization for Kata. Make the maintenance CA discovery, maintenance TLS and runtime API ports reachable. The [QEMU E2E harness](../scripts/test-qemu-e2e.sh) shows UEFI firmware, installer media and loopback port forwarding for an isolated VM. |

Use the firmware console to read the maintenance IP and CA fingerprint. TCP 50000 serves CA discovery, TCP 50001 serves maintenance TLS and TCP 50051 serves the installed API. When forwarding ports, pass explicit host ports to the bootstrap and apply commands and generate the `kataconfig` for the forwarded runtime API endpoint.

To build release-matched local artifacts, run `make -C build factory-dist FACTORY_BASE_VERSION=v1.0.0-rc.1`. See [factory build and signing](FACTORY.md#build-the-distribution) for output paths and signing keys.

## Install and connect

1. On your workstation, extract the matching `katanactl` release binary for your platform and put it on your `PATH`. Find the node's maintenance IP on its console. Set the IP and the **whole disk** you intend to erase in the following example. `gen config` creates `katana-metal/machineconfig.yaml` and the mTLS client configuration `katana-metal/kataconfig`. Keep both files private.

   ```bash
   NODE=192.0.2.10
   INSTALL_DISK=/dev/nvme0n1
   katanactl gen config katana-metal "https://${NODE}:50051" \
     --install-disk "$INSTALL_DISK"
   katanactl machine bootstrap --node "$NODE" --out katana-metal/maintenance-ca.crt
   ```

2. Compare the printed CA fingerprint with the fingerprint from the node's boot console. Applying the configuration verifies the ISO's signed installer and **overwrites the selected disk**. Let installation finish, then boot from the installed disk. Remove the ISO if the machine starts from it again.

   ```bash
   katanactl --ca katana-metal/maintenance-ca.crt apply-config \
     --node "$NODE" --file katana-metal/machineconfig.yaml
   katanactl --config katana-metal/kataconfig machine phase
   ```

3. Once the phase is `Running`, generate and deploy the demo Stack. The node needs registry access to pull the demo image. Check the workload list until `app` reaches `Running`.

   ```bash
   katanactl template stack --output katana-compose.yaml
   katanactl --config katana-metal/kataconfig compose up --file katana-compose.yaml
   katanactl --config katana-metal/kataconfig workload list --tenant demo
   ```

4. Remove the demo. `compose down` also deletes its declared volume and data.

   ```bash
   katanactl --config katana-metal/kataconfig compose down --file katana-compose.yaml
   ```

## First-use trust and online installation

```bash
NODE=192.0.2.10
katanactl gen config katana-prod "https://${NODE}:50051" \
  --install-disk /dev/vda
# → for a USB/Ventoy boot, the signed installer bundle is resolved directly
#   from the attached Katana ISO, without a factory or registry connection.

katanactl apply-config --insecure --node "$NODE" \
  --file katana-prod/machineconfig.yaml
# → explicit first-use trust, signed installer verification, disk write, reboot.

katanactl --config katana-prod/kataconfig machine version
```

For maintenance `apply-config`, `--insecure` accepts the discovered CA on first
use, prints its fingerprint and pins it for the request. The installer still
verifies the signed payload. The [pinned setup above](#install-and-connect) uses `machine bootstrap`
and `--ca` to verify the fingerprint before applying configuration.

For an online Factory-pinned install, add `--factory <URL>`,
`--schematic-id <ID>`, and `--version <VERSION>` to `gen config`. That path resolves and verifies the OCI
installer instead of the ISO-local bundle.

## Manage contexts and mTLS credentials

`gen config` writes `machineconfig.yaml` with node PKI material and a private `kataconfig` containing the client CA, certificate and key. Use the generated configuration to connect or override only its endpoint with `--node`. To load a different context, use `--context` for one invocation or `ctx use` to change the active context.

```bash
katanactl --config katana-prod/kataconfig ctx list
katanactl --config katana-prod/kataconfig ctx use katana-prod
katanactl --config katana-prod/kataconfig --context katana-prod machine version
katanactl --config katana-prod/kataconfig --node "$NODE" machine version
```

An existing CA and client identity can populate a context. Use `--crt`, `--key` and `--ca` on `ctx add`. Use `--cert` and `--key` together when overriding runtime client credentials on a command. Keep CA and client private keys on authorized systems.

```bash
katanactl --config kataconfig ctx add katana-prod "https://${NODE}:50051" \
  --crt client.crt --key client.key --ca ca.crt
katanactl --node "https://${NODE}:50051" --ca ca.crt \
  --cert client.crt --key client.key machine version
```

See the [CLI reference](CLI.md#ctx--context-management-local) for context commands and the [operations guide](OPERATIONS.md#troubleshooting) for connection and boot failures.
