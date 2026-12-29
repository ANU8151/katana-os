# Operations guide

Run these commands from the operator workstation using the `kataconfig`
generated during [node installation](QUICKSTART.md#install-and-connect).

```bash
KATANACONFIG=./katana-demo/kataconfig
```

## Inspect a node

```bash
katanactl --config "$KATANACONFIG" machine phase
katanactl --config "$KATANACONFIG" machine boot-status
katanactl --config "$KATANACONFIG" machine diagnostics
katanactl --config "$KATANACONFIG" machine service-list
katanactl --config "$KATANACONFIG" machine mounts
katanactl --config "$KATANACONFIG" machine logs --tail 100
```

| Command | What to check |
| --- | --- |
| `machine phase` | `Running` indicates that boot reached the installed runtime. `Maintenance` and `Installing` point to the bootstrap or installation path. |
| `machine boot-status` | Check the active, next and last boot slots, boot confirmation, attempt count, and availability of EFI and META. When available, the output includes the schematic ID, rootfs SHA-256 and verity root hash. After an upgrade, use the confirmation state and attempt count to track whether the pending slot passed its boot health gates. |
| `machine diagnostics` | Review `OK`, `WARN` and `FAIL` entries and their messages. The background checks cover server certificate age, disk usage, supervised services and, in normal runtime mode, gateway readiness. The cached checks run every 60 seconds and require two consecutive samples for a state change. The API runs fallback checks if the snapshot is empty. |
| `machine service-list` | Inspect service states, PIDs, health and restart counts. Check the logs if a service repeatedly restarts or fails. |
| `machine mounts` | Inspect sources, mountpoints, filesystem types and mount options. On an installed node, look for the verified SquashFS root and check the writable STATE and operational data mounts when diagnosing storage or log failures. |
| `machine logs` | Read supervised service output. Without a service filter, the API merges entries across services. The CLI shows 100 recent lines by default. The server caps the initial tail at 10,000 lines. |

Use `--format json` with `machine boot-status` or `machine diagnostics` to save structured output. Filter logs by supervised service name and use `--follow` to continue streaming. Press Ctrl-C to stop.

In normal runtime mode, the `ebpf-gateway` diagnostic reports `OK` when
`/run/katana/gateway-loaded` exists and `WARN` when it is missing. The gateway
writes the marker with its attach details and timestamp after eBPF L4 programs
attach, and removes it on clean shutdown. Check the gateway service logs if
the warning persists.

```bash
katanactl --config "$KATANACONFIG" --format json machine boot-status
katanactl --config "$KATANACONFIG" machine logs --service katana-api --tail 200
katanactl --config "$KATANACONFIG" machine logs --service containerd --tail 100 --follow
```

## Workload output and logs

Read captured container output by workload name or ID. The command works for
failed workloads and defaults to the last 100 lines. Use `--tail 0 --follow`
to start with new output and Ctrl+C to stop following.

```bash
katanactl --config "$KATANACONFIG" workload list --tenant demo
katanactl --config "$KATANACONFIG" workload logs --tenant demo app --tail 50
katanactl --config "$KATANACONFIG" workload logs --tenant demo app --follow --timestamps
```

Katana drains both FIFOs before the containerd task starts. Output is stored in
`/var/log/katana/workloads/<id>.log` on the node's operational storage as
RFC3339 timestamped `stdout` and `stderr` records. The latest segment is capped
at **10 MiB**. Logs survive workload retries and are removed on explicit workload
or tenant deletion. If storage is slow or unavailable, Katana keeps draining
and warns when it drops output.

For failures before the container process writes to its streams, inspect
`katana-api` and `containerd` with `machine logs`. `workload exec` streams
output from the new command it launches in a running workload.

## Troubleshooting

| Symptom | Checks |
| --- | --- |
| The ISO does not boot | Confirm UEFI mode, Secure Boot Off for the standard `katana-metal.iso`, and the USB or virtual media boot order. Use the node console for failures before the API starts. |
| Bootstrap or install cannot connect | Check the console for the node IP and the current phase. Maintenance CA discovery uses TCP 50000 and maintenance TLS uses TCP 50001. Keep the ISO accessible through installation for its signed offline payload. |
| Runtime connection or TLS fails after installation | Confirm the machine booted from the installed disk and the configured endpoint is reachable on TCP 50051. Use the generated `kataconfig` and the address used at generation time for server name verification. If overriding the node endpoint, keep the explicit `--config` so the CLI loads the mTLS credentials. |
| A slot is unconfirmed or the node rolled back | Compare active, next and last boot slots, then check attempt count, diagnostics and service states. Use the console for failures before gRPC is available. Keep the boot status, schematic and verification hashes with the incident report. |
| A workload stays pending or fails | `compose up` queues workloads. Check the workload list, `katana-api` logs and `containerd` logs for image pull, KVM, guest launch or storage errors. Verify node DNS, registry access and virtualization. Kata requires [at least 256 MiB RAM per workload](STACK_SPEC.md#resources). |
| A workload cannot open its data directory | Check the volume list for the workload's tenant. Verify the Stack uses an absolute guest mount path, the mount is writable where required and image startup has the expected permissions. A path under `/dev/` exposes a raw block device. Back up application data before changing volume parameters or running `compose down`. |
| A published port is unreachable | Confirm the workload is `Running`, the application listens on the guest port and its host binding is unique. Inspect gateway status and tenant rules. Rules with lower priority numbers run first, and published ingress rules can match the host or guest port. |
| The workload log is empty or stopped growing | Check the workload state, application output settings and node disk pressure. Search `katana-api` logs for `discarding workload output` and for failures before the process ran. |

The following example uses the tenant `nginx-prod` from the [Stack specification](STACK_SPEC.md#nginx). Substitute the affected workload name or ID and tenant for your deployment.

```bash
katanactl --config "$KATANACONFIG" machine platform
katanactl --config "$KATANACONFIG" network list
katanactl --config "$KATANACONFIG" storage volume list --tenant nginx-prod
katanactl --config "$KATANACONFIG" gateway status
katanactl --config "$KATANACONFIG" gateway rules list --tenant nginx-prod
katanactl --config "$KATANACONFIG" workload stats --tenant nginx-prod nginx --interval 2
```

For an escalation, collect the API-only support bundle. It includes machine
resources, dependency graph, boot status, diagnostics, security, logs, mounts,
network state, disks and service state. The CLI redacts configuration secrets
before writing the file.

```bash
katanactl --config "$KATANACONFIG" machine support-bundle --output katana-support-bundle.json
```

`katanactl machine recover` produces a redacted JSON report
with META, boot status, diagnostics, factory artifact state and health-policy
resources.

## A/B OTA upgrades

- **META partition:** `KATANA-META` stores active/next slot, boot attempts,
  last successful boot timestamp, schematic ID, installed version, platform,
  architecture, rootfs digest, dm-verity root hash, and installer image.
- **A/B boot confirmation:** PID 1 records pending-slot boot attempts in META,
  asks the bootloader to roll back after repeated failed attempts, and commits
  the active slot only after `machine.upgrade.health_policy` gates are satisfied.

The upgrade takes a signed installer OCI reference as `host[:port]/repository:tag` or `host[:port]/repository@sha256:<oci-manifest-digest>`. Use the concrete version from the factory's boot-assets manifest. Node pulls use anonymous HTTPS and require a certificate trusted by the node. Local `oci://` references, OCI layout tarballs and plain HTTP registries are unsupported by the node installer. See [factory build and signing](FACTORY.md#installer-oci-and-factory-flow).

Set `machine.install.image_public_key` to the factory's trusted Ed25519 public key. Align the configured `machine.install.image`, `machine.factory.installer_image`, version, schematic, architecture, platform and optional manifest digest pin with the candidate. The manifest lock names the signed installer manifest digest, while the OCI reference can pin the registry manifest digest. For optional cosign enforcement, see [boot and storage integrity](SECURITY.md#boot-and-storage-integrity).

Check the current boot slot before applying an upgrade. Katana targets B when
running A and A when running B. It logs a warning and falls back to B if the
running slot is unknown. On UEFI nodes, the Rust sd-boot backend switches slots
without `bootctl`. It reuses the ESP at `/boot/efi` or temporarily mounts the
`KATANA-EFI` or `EFI` partition and unmounts it after the operation. It sets
`LoaderEntryOneShot` for the trial and updates `loader/loader.conf` and any
existing `LoaderEntryDefault` override after health confirmation. The committed
default stays available during the trial. Factory images use `katana-a.efi`
and `katana-b.efi` UKIs. The backend also supports `katana-a.conf` and
`katana-b.conf` entries. See the
[systemd-boot variable reference](https://www.freedesktop.org/software/systemd/man/257/systemd-boot.html).

```bash
katanactl --config "$KATANACONFIG" machine boot-status
katanactl --config "$KATANACONFIG" machine upgrade \
  'factory.example.com/metal-installer/<schematic-id>:<version>'
```

Wait for `Upgrade complete — reboot to apply`. After reboot, check the active,
next and last boot slots and health confirmation.

Reboot, shutdown and ACPI power-off drain workload tasks before stopping
containerd and closing their persistent volumes. Workload definitions are
retained on STATE and reconciled on the next boot. The default SIGTERM grace
period is 30 seconds. Set `machine.runtime.shutdown_grace_seconds` in
MachineConfig to give workloads additional time to exit cleanly.

```bash
katanactl --config "$KATANACONFIG" machine reboot
katanactl --config "$KATANACONFIG" machine boot-status
```

The API writes verified rootfs and verity data to the inactive slot and builds that slot's UKI. `--stage` records the request on STATE for PID 1 to execute at the next boot.

## Build and test from source

Build from the [ANU8151/katana-os repository](https://github.com/ANU8151/katana-os).
See [image factory](FACTORY.md) for the full factory distribution, source assets,
signing, publication and installer registries.

### Prerequisites

- Rustup and stable Rust with `x86_64-unknown-linux-musl` for image builds
- `curl`, `sha256sum`, GNU tar and `zstd` for the Linux eBPF setup below
- Python 3.9 or newer to package dependency licenses and notices
- `protoc` at `/usr/bin/protoc`
- `xorriso`, `mtools`, `squashfs-tools`, `veritysetup`, `zstd` for verified image builds
- `systemd-boot-efi` for EFI boot assets and OVMF/QEMU for UEFI validation
- `chrony` for the image time daemon and `swtpm` on QEMU test hosts
- Optional: `cosign` when OCI signature verification is configured

### Build Commands

On Linux x86_64 and arm64, run the setup once per checkout and after changing
eBPF sources. It installs nightly with `rust-src` and verifies the SHA-256 of
the standalone `bpf-linker` 0.13.0 release before building both objects.
The linker lives in a temporary directory, so the host can keep LLVM 18.
For offline builds, prepare the objects before disconnecting. Other hosts
need a local `bpf-linker` compatible with their nightly compiler.

```bash
sh build/setup-ebpf.sh

# Check the workspace
cargo check --workspace

# Build all crates (debug)
cargo build --workspace

# Build release binaries (static musl)
cargo build --workspace --release --target x86_64-unknown-linux-musl

# Lint with warnings treated as errors
cargo clippy --workspace -- -D warnings

# Build the full OS image. The build caches missing TPM2 tools from APT on Debian or Ubuntu.
make -C build iso

# Build a raw A/B disk image (requires loop-device access)
sudo make -C build disk

# Build signed factory maintenance ISOs, installer OCI archives, and local katanactl
make -C build factory-dist FACTORY_BASE_VERSION=v1.0.0

# Run local Talos-style architecture gates
make -C build talos-gates

# Build the local operator CLI at build/dist/katanactl
make -C build katanactl

# Build full standalone operator CLI distribution binaries
make -C build katanactl-dist

# Additionally build preinstalled QEMU and metal raw A/B disks (requires loop devices)
sudo make -C build factory-dist-raw FACTORY_BASE_VERSION=v1.0.0

# Run the image factory and installer OCI registry frontend
cargo run -p katana-factory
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
./target/debug/katanactl --node "http://[::1]:50051" machine version
./target/debug/katanactl --node "http://[::1]:50051" tenant list
```

### QEMU development ISO

Install `grub-pc-bin` for the BIOS boot path. Select **Katana OS — DEV** in GRUB
and connect over plaintext gRPC from the local QEMU host.

```bash
# Build the development ISO
make -C build dev-iso

# Boot into DEV MODE GRUB entry (katana.dev=1, plain gRPC on port 50051)
# NOTE: use -device e1000, not virtio-net-pci — virtio-net checksum offloading
#       stalls HTTP/2 SETTINGS frames through QEMU slirp NAT
qemu-system-x86_64 -m 2G -smp 2 -enable-kvm -cpu host \
  -cdrom build/dist/katana.iso \
  -netdev user,id=net0,hostfwd=tcp:127.0.0.1:15054-:50051 \
  -device e1000,netdev=net0 \
  -nographic -no-reboot

# Test API (after ~30s boot — select "Katana OS — DEV" in GRUB)
katanactl --node http://127.0.0.1:15054 machine version
```

### Production Testing (QEMU UEFI, Talos-style mTLS)

QEMU launch targets attach a TPM 2.0 emulator when `swtpm` is installed.
`make -C build qemu-uefi` and `qemu-bios` keep TPM state in
`build/vtpm-state`. Use `TPM_DIR` to choose a separate state directory per VM
and `ENABLE_TPM=0` to boot without a virtual TPM.

The factory ISO boots into maintenance mode under OVMF. A generated
MachineConfig with `--install-disk /dev/vda` uses the signed installer embedded
in the attached ISO. An explicit `machine.install.image` selects the online OCI
installer path. The installer writes the configuration to `KATANA_STATE` and
the installed disk boots through the dm-verity-protected rootfs.

```bash
# Enroll a fresh test vTPM before building this VM's image. Use an approved
# 32-byte binary SHA-256 PCR 7 reference for the same OVMF and boot policy.
fixture=$(mktemp -d)
./scripts/enroll-qemu-state.sh "$fixture/node" /path/to/approved-pcr7.bin > "$fixture/env"
source "$fixture/env"
make -C build factory-dist

# Install, reboot, verify the encrypted mapper and reconnect over mTLS.
./scripts/test-qemu-e2e.sh --state-only
# Omit --state-only to also exercise a nested workload.
```

The harness requires matching factory artifacts, nested KVM, OVMF, QEMU and
guest registry access. It prints the temporary directory holding its logs and
uses a disposable disk. Run `./scripts/test-qemu-e2e.sh --help` for overrides.

The enrollment helper requires swtpm, tpm2-tools and its swtpm TCTI. It targets a
new private simulator over a Unix socket. Keep the vTPM state private and use
the same `TPM_DIR` for the ISO install and subsequent disk boots. The
test uses xorriso and unsquashfs to compare the three public inputs with the
ISO before launching QEMU and checks for the encrypted mapper after reboot.
PCR 7 must match on both boots. A new VM needs its own enrollment. See
[STATE provisioning](SECURITY.md#state-provisioning-and-recovery).

`make -C build talos-gates` checks formatting, workspace compilation, focused
contracts, smoke-script syntax and the production rootfs when one is built.
Use the [release matrix](https://github.com/ANU8151/katana-os/blob/main/.github/workflows/talos-matrix.yaml) to track
environment-backed QEMU, Secure Boot, installer OCI, A/B rollback, networking,
manifest tamper and TPM quote checks.

## Release verification matrix

| Environment | Recorded scope |
| --- | --- |
| Hyper-V Generation 2 | The historical [`v1.0.0-rc.1` release](https://github.com/ANU8151/katana-os/releases/tag/v1.0.0-rc.1) records E2E validation with Kata 4.4.0, vTPM 2.0, PostgreSQL 16, Redis 7 and Nginx. |
| QEMU with OVMF and nested KVM | The recorded E2E run checked installation and verified disk reboot, guest networking, `nginx:alpine` HTTP, workload stats and logs, and workload deletion. [`scripts/test-qemu-e2e.sh`](https://github.com/ANU8151/katana-os/blob/main/scripts/test-qemu-e2e.sh) reproduces the flow. |
| QEMU TCG | The isolated kernel smoke tests checked gateway packet policy and the gateway's XDP/TC loaded-marker lifecycle. |
| QEMU TCG with OVMF | An isolated sd-boot smoke test exercised A → B and B → A, a reboot after an unconfirmed trial, persistent default changes, and temporary ESP cleanup. It passed with both Type #1 `.conf` entries and Type #2 `.efi` UKIs. |
| Release CI | The [Talos-style matrix](https://github.com/ANU8151/katana-os/blob/main/.github/workflows/talos-matrix.yaml) describes the automated gates. Keep environment-dependent results tied to the exact image and test run. |

See the [PostgreSQL, Redis and Nginx manifests](STACK_SPEC.md#production-deployment-examples) for workload setup.
