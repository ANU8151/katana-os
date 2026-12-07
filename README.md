# Katana OS

Release `v1.0.0-rc.1`

Katana OS is an API-managed operating system for isolated workloads. It boots an immutable, dm-verity-verified SquashFS root filesystem. Installed nodes use A/B boot slots so upgrades can stage a verified image in the inactive slot and roll back if the new boot fails its health checks.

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

## Quickstart

1. Boot the amd64 `katana-metal.iso` from USB or virtual media in **UEFI mode with Secure Boot Off**. Enable hardware virtualization for Kata. For a virtualized node, expose nested virtualization and a vTPM 2.0 if you need TPM features. Keep the ISO attached while the node installs. To build the ISO locally, run `make -C build factory-dist FACTORY_BASE_VERSION=v1.0.0-rc.1` and use `build/dist/katana-metal.iso`.
2. On your workstation, extract the matching `katanactl` release binary for your platform and put it on your `PATH`. Find the node's maintenance IP on its console. Set the IP and the **whole disk** you intend to erase in the following example. `gen config` creates `katana-metal/machineconfig.yaml` and the mTLS client configuration `katana-metal/kataconfig`. Keep both files private.

   ```bash
   NODE=192.0.2.10
   INSTALL_DISK=/dev/nvme0n1
   katanactl gen config katana-metal "https://${NODE}:50051" \
     --install-disk "$INSTALL_DISK"
   katanactl machine bootstrap --node "$NODE" --out katana-metal/maintenance-ca.crt
   ```

3. Compare the printed CA fingerprint with the fingerprint from the node's boot console. Applying the configuration verifies the ISO's signed installer and **overwrites the selected disk**. Let installation finish, then boot from the installed disk. Remove the ISO if the machine starts from it again.

   ```bash
   katanactl --ca katana-metal/maintenance-ca.crt apply-config \
     --node "$NODE" --file katana-metal/machineconfig.yaml
   katanactl --config katana-metal/kataconfig machine phase
   ```

4. Once the phase is `Running`, generate and deploy the demo Stack. The node needs registry access to pull the demo image. Check the workload list until `app` reaches `Running`.

   ```bash
   katanactl template stack --output katana-compose.yaml
   katanactl --config katana-metal/kataconfig compose up --file katana-compose.yaml
   katanactl --config katana-metal/kataconfig workload list --tenant demo
   ```

5. Remove the demo. `compose down` also deletes its declared volume and data.

   ```bash
   katanactl --config katana-metal/kataconfig compose down --file katana-compose.yaml
   ```

See the [Stack specification](docs/STACK_SPEC.md) for application manifests and the [operations guide](docs/OPERATIONS.md) for node and workload diagnostics.

## Project Structure

| Crate | Role |
|-------|------|
| `katanactl` | CLI client — manages the OS via gRPC |
| `katana-api` | Runtime gRPC services and maintenance endpoints |
| `katana-machine` | PID 1/controller runtime: mounts, resource reconciliation, service supervision, graceful shutdown |
| `katana-network` | Network daemon: NIC link, DHCP, connectivity controllers |
| `katana-pki` | PKI oneshot binary: CA + leaf cert generation on boot |
| `katana-dashboard` | Standalone TUI daemon — 5-tab Ratatui UI on VGA console |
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

## Getting Started

### Prerequisites

- Rust (latest stable) with `x86_64-unknown-linux-musl` target
- `protoc` at `/usr/bin/protoc`
- `xorriso`, `mtools`, `squashfs-tools`, `veritysetup`, `zstd` for verified image builds
- `systemd-boot` and OVMF/QEMU for disk/UEFI validation
- Optional: `cosign` when OCI signature verification is configured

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

# Build the full OS image. The build caches missing TPM2 tools from APT on Debian or Ubuntu.
make -C build iso

# Build a raw A/B disk image (requires loop-device access)
sudo make -C build disk

# Build signed factory maintenance ISOs, installer OCI archives, and local katanactl
make -C build factory-dist

# Run local Talos-style architecture gates
make -C build talos-gates

# Build the local operator CLI at build/dist/katanactl
make -C build katanactl

# Build full standalone operator CLI distribution binaries
make -C build katanactl-dist

# Additionally build preinstalled QEMU and metal raw A/B disks (requires loop devices)
sudo make -C build factory-dist-raw

# Run the image factory and installer OCI registry frontend
cargo run -p katana-factory
```

For local web-wizard development, use staged assets and the explicit in-process
imager fallback. This does not require access to the Docker daemon:

```bash
export KATANA_FACTORY_VERSIONS=v0.1.0
export KATANA_FACTORY_LOCAL_MODE=1
export KATANA_FACTORY_IMAGER_LOCAL=1
export KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX="$(cat build/_factory/assets/installer-public-key.hex)"
export KATANA_FACTORY_SIGNING_KEY_HEX="$(openssl rand -hex 32)"
cargo run -p katana-factory
```

Production Factory workers execute `katana-imager:<version>` containers and
must have permission to access their configured container runtime socket.

Production model builds run in a release-specific
`ghcr.io/anu8151/katana-imager:<version>` container. Publish it alongside the
base boot-assets image for each Katana release. `katana-factory
stage-base-assets` creates the signed kernel/initrd/rootfs/verity directory and
`Dockerfile.base` packages it as a normal Docker image. This release path builds
OS assets only; it skips UKI, ESP, and ISO packaging:

```bash
export CR_USER=anu8151
export CR_PAT='<GitHub classic PAT with write:packages>'
export FACTORY_SOURCE_SIGNING_KEY_HEX='<64 hex characters from release secret storage>'
make -C build factory-publish-release FACTORY_BASE_VERSION=v1.0.0
```

Use `make -C build factory-publish-base` to publish only
`ghcr.io/anu8151/katana:<version>`, or `make -C build factory-publish-imager`
to publish only the imager. Both targets use regular `docker push`. If Docker is
run through `sudo`, authenticate and publish through the same context:

```bash
printf '%s' "$CR_PAT" | sudo docker login ghcr.io -u "$CR_USER" --password-stdin
sudo docker push ghcr.io/anu8151/katana-imager:v1.0.0
```

Tagged CI builds publish the imager with the workflow `GITHUB_TOKEN`.
Override the image with
`KATANA_FACTORY_IMAGER_IMAGE_TEMPLATE=registry.example.com/katana/imager:{version}`.
The default base source is also versioned as `ghcr.io/anu8151/katana:{version}`;
override it with a fixed reference or a `{version}` template in
`KATANA_FACTORY_BASE_IMAGE`.
Use `KATANA_FACTORY_IMAGER_RUNTIME=podman` when required. Raw disk builds need
`KATANA_FACTORY_IMAGER_PRIVILEGED=1`. Local development and `make -C build
factory-dist` explicitly use `KATANA_FACTORY_IMAGER_LOCAL=1`.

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

The factory ISO boots into maintenance mode under OVMF. A generated
MachineConfig with `--install-disk /dev/vda` uses the signed installer embedded
in the attached ISO. An explicit `machine.install.image` selects the online OCI
installer path. The installer writes the configuration to `KATANA_STATE` and
the installed disk boots through the dm-verity-protected rootfs.

```bash
# Install from build/dist/katana-qemu.iso, reboot, and test nginx on a nested Kata VM
./scripts/test-qemu-e2e.sh

# CI-safe QEMU integration test — install phase + boot phase + mTLS bootstrap
sudo ./tests/qemu_testing_flow.sh

# Full KVM integration test — nested virtualization for Kata workload testing
sudo ./tests/kvm_testing_flow.sh [--keep-vm] [--mem MiB]
```

Requires: `qemu-system-x86_64`, `qemu-img`, OVMF firmware (`/usr/share/OVMF/OVMF_CODE.fd`), `nc`. Logs written to `/tmp/katana-test-logs/`.

For local factory artifact generation, `make -C build factory-dist` first builds
the OS runtime binaries (`katana-machine`, `katana-network`, `katana-api`,
`katana-trustd`, and related boot services) plus a standalone local
`dist/katanactl`, then writes:

```text
build/dist/katana-qemu.iso
build/dist/katana-qemu.installer.oci.tar
build/dist/katana-metal.iso
build/dist/katana-metal.installer.oci.tar
build/dist/katana-{qemu,metal}-installer-public-key.hex
build/dist/katanactl
```

`sudo make -C build factory-dist-raw` additionally writes
`build/dist/katana-qemu.raw.img` and `build/dist/katana-metal.raw.img`.
The Make targets use deterministic development signing keys by default; override
`FACTORY_SOURCE_SIGNING_KEY_HEX` and `FACTORY_OUTPUT_SIGNING_KEY_HEX` outside local testing.
`katanactl` is rebuilt by `factory-dist` as a standalone local artifact and can
be distributed fully through `make -C build katanactl-dist`; it is not part of
production ISO/rootfs media.

`make -C build talos-gates` is the local pre-release gate for architecture
contracts: Rust formatting, workspace compile checks, focused contract tests,
smoke-script syntax, and the production rootfs no-shell audit when rootfs
assets exist. Release candidates should add environment-backed QEMU,
SecureBoot, installer OCI, A/B rollback, networking, manifest tamper, and TPM
quote validation.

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

### MachineConfig v1 Contract

`MachineConfig` is the canonical persistent desired-state document for a node.
The v1 contract keeps install, network, PKI, factory schematic, system
extensions, and runtime policy in one YAML so the live boot, installed OS, and
upgrade path can be reasoned about from the same object:

```yaml
apiVersion: katana.io/v1
kind: MachineConfig
machine:
  install:
    disk: /dev/sda
    image: factory.example.com/installer/<schematic-id>:v1.0.0
    image_public_key: "<factory-ed25519-public-key>"
    schematic_id: "<schematic-id>"
  factory:
    variant: production
    version: v1.0.0
    base_url: https://factory.example.com
    installer_image: factory.example.com/installer/<schematic-id>:v1.0.0
    schematic:
      id: "<schematic-id>"
      architecture: amd64
      platform: metal
      boot_model: uki-v1
    lock:
      boot_assets_digest: sha256:<boot-assets-manifest-digest>
      installer_manifest_digest: sha256:<installer-manifest-digest>
      extension_catalog_digest: sha256:<extension-catalog-digest>
      artifacts:
        iso:
          reference: https://factory.example.com/image/<schematic-id>/v1.0.0/metal-amd64.iso
          digest: sha256:<iso-digest>
  extensions:
    catalog: https://factory.example.com/version/v1.0.0/extensions/official
    items:
      - name: katana/network-tools
        image: ghcr.io/example/network-tools:v1.0.0
        digest: sha256:<digest>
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

### Talos-style Operating Model

Katana follows the same immutable-OS invariants for production nodes:

- **Installer parity:** install and upgrade payloads are rejected unless the
  signed installer manifest matches the MachineConfig factory/install contract:
  schematic ID, version, architecture, platform, and installer image reference.
- **META partition:** `KATANA-META` stores active/next slot, boot attempts,
  last successful boot timestamp, schematic ID, installed version, platform,
  architecture, rootfs digest, dm-verity root hash, and installer image.
- **Factory lock:** `machine.factory.lock` pins boot-assets, installer manifest,
  extension catalog, and per-artifact digests. Installer verification rejects a
  payload when the signed manifest digest diverges from the lock.
- **A/B boot confirmation:** PID 1 records pending-slot boot attempts in META,
  asks the bootloader to roll back after repeated failed attempts, and commits
  the active slot only after `machine.upgrade.health_policy` gates are satisfied.
- **Resource graph first:** PID 1 publishes `MachineConfig`, `BootMetadata`,
  `FactoryArtifact`, `NetworkLink`, `NetworkLease`, `NetworkAddress`,
  `StateDisk`, `PkiIdentity`, `RuntimeClass`, `UpgradeHealthPolicy`,
  `RuntimeStatus`, and `Service` resources through
  `/run/katana/machine-resources.json` and `ResourceService`.
- **No-shell production rootfs:** build scripts reject `/bin/sh`, `/bin/ash`,
  and `/bin/bash` in production images. `machine.factory.variant=debug` is a
  distinct contract and must not be signed or published as production.
- **API-only support:** `katanactl machine support-bundle` collects machine
  resources, dependency graph, boot status, diagnostics, security, logs, mounts,
  network state, disks, and service state without requiring local shell access.
  The bundle is redacted by default before it is written.
- **Disaster recovery report:** `katanactl machine recover` produces a redacted
  maintenance-safe JSON report with META, boot status, diagnostics, factory
  artifact state, and health-policy resources.
- **Extension provenance:** factory extensions come from versioned catalogs and
  are reported with image/digest/version provenance through resources, SBOM, and
  support bundles.

### Installer OCI and Factory Flow

The factory binds outputs to a schematic, version, architecture, and platform. Artifact downloads are checked against signed factory attestations before serving. Installer images are published on demand through the OCI Distribution path `/v2/installer/<schematic>/...`.
For node consumption, expose the factory OCI endpoint behind TLS (or a TLS-terminating reverse proxy) and set `KATANA_FACTORY_REGISTRY_HOST` to that externally reachable registry host.

```bash
export KATANA_FACTORY_SIGNING_KEY_HEX='<factory-ed25519-private-key>'
export KATANA_FACTORY_VERIFY_PUBLIC_KEY_HEX='<factory-ed25519-public-key>'
export KATANA_FACTORY_TRUSTED_PUBLIC_KEY_HEX='<base-installer-public-key>'
export KATANA_FACTORY_REGISTRY_HOST=factory.example.com
# Direct TLS listener (omit behind a TLS-terminating ingress)
export KATANA_FACTORY_TLS_CERT=/etc/katana-factory/tls.crt
export KATANA_FACTORY_TLS_KEY=/etc/katana-factory/tls.key
export KATANA_FACTORY_REQUIRE_HTTPS=1
# Protect API, UI, downloads, and OCI pulls. Health/readiness remain probeable.
export KATANA_FACTORY_AUTH_TOKEN='<long-random-bearer-token>'
export KATANA_FACTORY_RATE_LIMIT_PER_MINUTE=120
# Optional shared volume for multi-replica verified artifact cache.
export KATANA_FACTORY_OBJECT_STORE_DIR=/var/lib/katana-factory/artifacts
# Share registered schematics between replicas.
export KATANA_FACTORY_SCHEMATIC_STORE_DIR=/var/lib/katana-factory/schematics
# Optional S3-compatible cache. Requires the `aws` CLI and standard AWS credentials.
export KATANA_FACTORY_S3_BUCKET=katana-factory
export KATANA_FACTORY_S3_PREFIX=artifacts
export KATANA_FACTORY_S3_ENDPOINT=https://minio.example.com
# Optional OCI-backed schematic and verified artifact repositories. Requires `oras`.
export KATANA_FACTORY_OCI_SCHEMATIC_REPOSITORY=registry.example.com/katana/schematics
export KATANA_FACTORY_OCI_CACHE_REPOSITORY=registry.example.com/katana/cache
# Development registries only:
# export KATANA_FACTORY_OCI_PLAIN_HTTP=1
# Optional shared journal for build status across factory replicas.
export KATANA_FACTORY_JOB_STORE_DIR=/var/lib/katana-factory/jobs
export KATANA_FACTORY_JOB_LEASE_TTL_SECONDS=900
# Optional CDN overlay. Artifacts are verified locally before a 307 redirect.
export KATANA_FACTORY_CDN_BASE_URL=https://cdn.example.com/katana-factory
# Optional release channels. Channel names resolve to concrete versions before cache lookup.
export KATANA_FACTORY_CHANNELS=stable=v1.0.0,beta=v1.1.0-beta.1
cargo run -p katana-factory

curl -fsS https://factory.example.com/healthz
curl -fsS https://factory.example.com/readyz
curl -fsS https://factory.example.com/api/v1/catalog \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}"

curl -sS -X POST https://factory.example.com/api/v1/schematics \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}" \
  -H 'content-type: application/json' \
  -d '{"architecture":"amd64","platform":"metal","boot_model":"uki-v1","customization":{"system_extensions":[],"kernel_args":[]}}'
# {"id":"<schematic-id>","installer_image":"factory.example.com/installer/<schematic-id>:v1.0.0"}

SCHEMATIC_ID='<schematic-id>'
JOB_ID='<job-id>'
curl -fLO "https://factory.example.com/api/v1/image/${SCHEMATIC_ID}/v1.0.0/iso" \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}"
curl -fsS "https://factory.example.com/api/v1/artifacts/${SCHEMATIC_ID}/v1.0.0/installer-oci" \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}"
curl -fsS "https://factory.example.com/api/v1/boot-assets/${SCHEMATIC_ID}/v1.0.0" \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}"

katanactl factory boot-assets "$SCHEMATIC_ID" v1.0.0 \
  --factory https://factory.example.com \
  --token "${KATANA_FACTORY_AUTH_TOKEN}"

katanactl factory submit-job "$SCHEMATIC_ID" v1.0.0 installer-oci \
  --factory https://factory.example.com \
  --token "${KATANA_FACTORY_AUTH_TOKEN}"

katanactl factory wait-job "$JOB_ID" \
  --factory https://factory.example.com \
  --timeout-secs 600

katanactl factory download "$SCHEMATIC_ID" v1.0.0 iso \
  --factory https://factory.example.com \
  --output katana-metal.iso

katanactl --format json factory schematic-template \
  --version v1.0.0 \
  --platform metal \
  --extension katana/network-tools \
  > schematic.json

curl -sS -X POST https://factory.example.com/api/v1/jobs \
  -H "authorization: Bearer ${KATANA_FACTORY_AUTH_TOKEN}" \
  -H 'content-type: application/json' \
  -d '{"schematic_id":"<schematic-id>","version":"v1.0.0","format":"installer-oci"}'
# Poll GET /api/v1/jobs/<job-id> until status is completed or failed.
```

Set `KATANA_FACTORY_COSIGN_PUBLIC_KEY` to additionally require cosign signatures when the factory pulls base or extension images.
The factory serializes concurrent builds for the same schematic and format, verifies persisted schematic hashes on lookup, and returns JSON errors for API and registry failures. `/readyz` and `/api/v1/catalog` expose artifact cache, CDN, channel, Ed25519, and cosign state so CI/CD can assert the release pipeline before publishing.
Behind a TLS-terminating ingress, omit `KATANA_FACTORY_TLS_CERT`/`KATANA_FACTORY_TLS_KEY`, set `KATANA_FACTORY_TRUST_FORWARDED_PROTO=1`, and preserve `X-Forwarded-Proto: https`.

Talos-compatible discovery and download routes are also available:

```bash
export KATANA_FACTORY_VERSIONS=v1.0.0,v1.1.0 # optional; otherwise registry tags are discovered
SCHEMATIC_ID='<schematic-id>'
curl -fsS https://factory.example.com/versions
curl -fsS https://factory.example.com/version/v1.0.0/extensions/official
curl -fsS "https://factory.example.com/image/${SCHEMATIC_ID}/v1.0.0/manifest.json"
curl -fLO "https://factory.example.com/image/${SCHEMATIC_ID}/v1.0.0/metal-amd64.iso"
curl -fsS "https://factory.example.com/pxe/${SCHEMATIC_ID}/v1.0.0/metal-amd64"
docker pull "factory.example.com/metal-installer/${SCHEMATIC_ID}:v1.0.0"
```

Schematics are version-independent: the schematic ID hashes customization,
architecture, platform, and boot model but excludes the legacy `base_version`
field. Select the release in image, PXE, OCI tag, and async-job requests.
When `KATANA_FACTORY_CHANNELS` is set, requests for `stable`, `beta`, or
`latest` resolve to concrete versions before manifest generation, installer OCI
publication, and remote cache reads/writes.

Versioned extension and overlay catalogs are JSON files under
`build/_factory/catalog/<version>/extensions.json` and `overlays.json`. Override
the root with `KATANA_FACTORY_CATALOG_DIR`. Configure
`KATANA_FACTORY_SECUREBOOT_SIGNING_CERT` and
`KATANA_FACTORY_COSIGN_SIGNING_PUBLIC_KEY_FILE` to expose the public enrollment
and OCI verification endpoints. Set `KATANA_FACTORY_SECUREBOOT_SIGNING_KEY` to
emit signed UKI, Secure Boot ISO, and enrollment ISO variants. Set
`KATANA_FACTORY_COSIGN_SIGNING_KEY` as well
to emit and verify detached cosign signatures for generated factory blobs.
Mirror base OCI images and catalog extension/overlay references into an air-gapped
registry with `hack/mirror-factory-artifacts.sh <source> <destination> <version>...`.
Run `hack/test-factory-registry.sh` to validate OCI push/pull against a disposable
local registry before deploying registry-backed persistence.

Hardware and factory release smoke checks:

```bash
# On a TPM2 node, provision a machine AK for measured-boot quotes.
sudo hack/provision-tpm-ak.sh

# From an operator machine, request a signed TPM quote and verify with the AK public key
# plus the AK enrollment registry digest.
KATANACTL=build/dist/katanactl \
KATANACTL_NODE_ARGS="--context katana-prod" \
AK_PUBLIC=/var/lib/katana/tpm/ak.pub \
AK_REGISTRY=/var/lib/katana/tpm/ak-registry.json \
hack/smoke-tpm-quote.sh

# Against a deployed factory, verify readyz/catalog supply-chain state and channel metadata.
FACTORY_URL=https://factory.example.com \
FACTORY_TOKEN="${KATANA_FACTORY_AUTH_TOKEN}" \
CHANNEL=stable \
hack/smoke-factory-infra.sh

# Add SCHEMATIC_ID and BUILD=1 to force a channel build/download smoke.
FACTORY_URL=https://factory.example.com \
FACTORY_TOKEN="${KATANA_FACTORY_AUTH_TOKEN}" \
SCHEMATIC_ID='<schematic-id>' \
CHANNEL=stable \
FORMAT=iso \
BUILD=1 \
hack/smoke-factory-infra.sh
```

### Operator Installation and Upgrade

```bash
NODE=192.0.2.10
katanactl gen config katana-prod "https://${NODE}:50051" \
  --install-disk /dev/vda
# → for a USB/Ventoy boot, the signed installer bundle is resolved directly
#   from the attached Katana ISO; Factory and network access are not required.

katanactl apply-config --insecure --node "$NODE" \
  --file katana-prod/machineconfig.yaml
# → explicit first-use trust, signed installer verification, disk write, reboot.

katanactl --config katana-prod/kataconfig machine version

katanactl --config katana-prod/kataconfig machine upgrade \
  'factory.example.com/installer/<new-schematic-id>:v1.1.0'
# → node verifies the new image and writes the inactive ROOT/VERITY slot
```

For maintenance `apply-config`, `--insecure` accepts the discovered CA on first
use, prints its fingerprint and pins it for the request. The installer still
verifies the signed payload. The [quickstart](#quickstart) uses `machine bootstrap`
and `--ca` to verify the fingerprint before applying configuration.

For an online Factory-pinned install, add `--factory <URL>`,
`--schematic-id <ID>`, and `--version <VERSION>` to `gen config`. That path resolves and verifies the OCI
installer instead of the ISO-local bundle.

To require cosign verification on a node, set `machine.install.image_cosign_public_key` in MachineConfig to a PEM public key. The Katana installer manifest signature remains required.

**Security model:** mTLS is mandatory — `build_tls_config()` hard-fails if certs are absent. Client identity is verified via DNS/URI SAN entries (not Subject CN). Installation and upgrades verify signed OCI payloads before disk writes; disk boot mounts a dm-verity-verified rootfs. Dev mode (`katana.dev=1` on kernel cmdline or `KATANA_DEV=1` env) is the only API bypass and emits a `WARN` per request. PKI bootstrap failure halts boot.

**CA rotation:** 4-phase zero-downtime rotation (AddNewCA → ReissueLeaf → SwapPrimary → RemoveOld). State persisted to `/var/lib/katana/pki/ca-rotation.json` for crash recovery.

**Network architecture:** `katana-network` runs as a supervised daemon, owns all network state, and communicates readiness to PID 1 via filesystem markers in `/run/katana/network/`. This decouples network stack churn (DHCP renewals, link flaps) from the service supervisor loop.

## katanactl Command Reference

Global options include `--config <kataconfig>`, `--node <endpoint>` and `--nodes n1,n2`. Commands that render structured output use `--format table|json|yaml`, with format support varying by command. Commands marked *local* run without a node gRPC connection.

Primary installation commands:

| Command | Description |
|---|---|
| `gen config <cluster> <endpoint> --install-disk D` | *local* — generate MachineConfig and kataconfig; USB boots resolve the signed installer directly from the ISO, while Factory pinning is optional |
| `apply-config --insecure --nodes <IP> --file <machineconfig>` | Apply config in maintenance mode using explicit first-use CA trust; node installs and reboots. Both `apply-config` forms accept `-f` for `--file`. |

### `machine` — Node management

| Command | Description |
|---|---|
| `machine version` | Show node Katana version and build hash |
| `machine phase` | Show current boot phase |
| `get machinestatus` | Show the current boot phase in the selected output format |
| `machine platform` | Show detected platform (qemu, hetzner, digitalocean, vmware) |
| `machine stats` | Live CPU/RAM/disk utilisation |
| `machine logs [--service <name>] [--tail N] [--follow]` | Stream supervised node service logs |
| `machine dmesg [--tail N] [--follow]` | Stream kernel ring buffer |
| `machine mounts` | List active mounts |
| `machine df [<path>...]` | Show disk usage for the supplied paths or the node defaults |
| `machine net-stats` | Network interface statistics |
| `machine service-list` (alias `machine services`) | List supervised services and their state |
| `machine service-start <svc>` | Start a supervised service for this boot only |
| `machine service-stop <svc>` | Stop a supervised service for this boot only |
| `machine service-restart <svc>` | Restart a supervised service for this boot only |
| `machine security` | Show security status (TPM, SecureBoot, mTLS) |
| `machine quote --nonce-hex HEX [--pcrs 0,2,4,7,9,10] [--output katana-tpm-quote.json] [--ak-public ak.pub] [--ak-registry ak-registry.json] [--eventlog binary_bios_measurements]` | Request a machine TPM2 quote, verify it locally with `tpm2_checkquote`, bind it to an enrolled AK registry, and replay supported SHA256 TPM eventlogs into PCR policy metadata |
| `machine diagnostics` | Run system diagnostics |
| `machine boot-status` | Show A/B slot boot status |
| `machine sbom` | Show software bill of materials and installed system extensions |
| `machine members` | Show cluster members |
| `machine audit-log [--lines N]` | Show recent audit log entries |
| `machine events` | Replay system events |
| `machine reboot [--force]` | Reboot the node. Use `--force` to skip the prompt. |
| `machine shutdown` | Shutdown the node |
| `machine upgrade <installer-oci-ref>` | Verify and apply a new OCI payload to the inactive A/B slot |
| `machine rotate-ca --ca-cert <cert.pem> --ca-key <key.pem>` | Rotate the API CA |
| `machine reset [--wipe-data]` | Factory reset |
| `machine maintenance [--enter\|--exit]` | Enter/exit maintenance mode |
| `machine gen-config <cluster> <endpoint> [--install-disk D] [--installer-image REF --installer-public-key HEX --schematic-id ID --factory-version V --factory-url URL --factory-variant production\|debug --extension EXT] [--out DIR]` | *local* — generate canonical MachineConfig v1 YAML + `kataconfig`; installer image pinning is optional |
| `machine apply-config --node <IP> --token <token> --file <f> [--dry-run]` | Validate or queue a `v1alpha1` provisioning document over maintenance TLS. Use global `--ca` to pin the node CA or explicit `--insecure` for first-use trust. Phase 1 records the install plan for PID 1. |
| `apply-config --insecure --nodes <IP> --file <f>` | Apply MachineConfig over maintenance TLS using first-use trust. Both `apply-config` and `machine apply-config` accept `--node` or `--nodes`. |
| `machine config --file <f>` | Apply MachineConfig via authenticated mTLS API |
| `machine bootstrap --node <IP>` | Fetch CA cert from maintenance endpoint |
| `machine issue-cert --node <IP> --ca <node-ca.crt> --client-id <id> --role <r> --bootstrap-token <token>` | Issue a leaf cert over pinned maintenance TLS |
| `machine support-bundle [-o file]` | Write a redacted API-only support bundle |
| `machine recover [-o file]` | Write a redacted disaster recovery report from META/resources |

### `tenant` — Tenant lifecycle

| Command | Description |
|---|---|
| `tenant create --file <f>` | Create a tenant from YAML spec |
| `tenant list` | List all tenants |
| `tenant status <name>` | Show tenant status and resource usage |
| `tenant delete <name> [--force]` | Delete a tenant |
| `tenant rotate-key <name>` | Rotate the tenant's network encryption key |

### `workload` — MicroVM lifecycle

| Command | Description |
|---|---|
| `workload create --tenant <t> --file <f>` | Create a Kata/Dragonball microVM workload |
| `workload list [--tenant <t>]` | List workloads and their IDs |
| `workload delete [--tenant <t>] <name-or-id>` | Delete a workload |
| `workload stats [--tenant <t>] <name-or-id> [--format table\|json\|yaml]` | Stream workload CPU, memory, disk, and network counters |
| `workload exec [--tenant <t>] <name-or-id> -- <cmd…>` | Execute a command in a workload |

`workload list` shows the VM ID in the `ID` column and as `id` in JSON and YAML.
Use that ID with `exec`, `stats`, or `delete` to target a specific workload.
UUIDs go directly to the API. For other inputs, the CLI checks for an exact ID
match before looking up the workload name. `--tenant` scopes the lookup. If a
name matches multiple workloads, specify a tenant or use the VM ID.

With an active `kataconfig`, list workloads in `demo` and run `id` inside `app`.

```bash
katanactl workload list --tenant demo
katanactl --format json workload list --tenant demo
katanactl workload exec app --tenant demo -- id
```

### `network` — Network management

| Command | Description |
|---|---|
| `network list` | List network interfaces with CIDR addresses |
| `network set-dns <server>...` | Set DNS resolvers |
| `network flight-recorder` | Snapshot the network flight recorder |
| `network wireguard status` | Show WireGuard interface status |
| `network wireguard add-peer <pubkey> <allowed-ips>` | Add a WireGuard peer |
| `network wireguard remove-peer <pubkey>` | Remove a WireGuard peer |

### `storage` — Volume, snapshot, and NAS

| Command | Description |
|---|---|
| `storage volume create --name N --tenant T --type block --size G [--encrypted]` | Create a LUKS2 block volume |
| `storage volume list [--tenant T]` | List volumes |
| `storage volume delete --tenant T <volume-id>` | Delete a volume |
| `storage volume attach --tenant T --workload W <volume-id> [--mount-path P]` | Attach a volume to a workload |
| `storage snapshot create --tenant T <volume-id> [--name N]` | Create a snapshot |
| `storage snapshot list [--tenant T]` | List snapshots |
| `storage snapshot restore --tenant T <snapshot-id> [--name N]` | Restore a snapshot as a new volume |
| `storage nas attach --tenant T --file <f>` | Attach NAS (NFS/SMB/iSCSI) |
| `storage nas detach --tenant T <nas-id>` | Detach NAS |
| `storage nas list [--tenant T]` | List NAS attachments |
| `storage secret add --tenant T --secret N --username U` | Add NAS credentials |
| `storage secret list --tenant T` | List NAS credential entries |
| `storage secret delete --tenant T <secret>` | Delete a NAS credential |

### `gateway` — eBPF firewall

| Command | Description |
|---|---|
| `gateway status` | Show gateway health and BPF map pin status |
| `gateway rules list [--tenant T]` | List firewall rules |
| `gateway rules add --file <f>` | Add a firewall rule from YAML |
| `gateway rules remove <rule-id>` | Remove a firewall rule |
| `gateway bpf maps --inspect <map>` | Inspect a pinned BPF map |

### `resources` — Resource usage and quotas

| Command | Description |
|---|---|
| `resources node` | Node CPU/RAM/disk utilisation |
| `resources tenant <name>` | Tenant resource consumption |
| `resources workload --tenant T <name>` | Workload resource consumption |
| `resources quota set <tenant> --cpu N --memory G` | Set tenant vCPU and memory GiB quotas |

### `logs` — Log streaming

| Command | Description |
|---|---|
| `logs node [--tail N] [--severity LEVEL] [--follow]` | Stream supervised node logs |

### `attestation` — TPM2 attestation

Machine-level measured boot uses `machine quote`: the node signs a caller nonce
over selected SHA-256 PCRs with its configured AK context
(`KATANA_TPM_AK_CONTEXT`, default `/var/lib/katana/tpm/ak.ctx`). The JSON bundle
contains quote, signature, PCR digest, PCR values, and verifier metadata. Pass
`--ak-public` to have `katanactl` run `tpm2_checkquote` locally. Workload-level
attestation remains under the `attestation` command group and issues short-lived
tokens after policy verification.

| Command | Description |
|---|---|
| `attestation status --tenant T --workload W` | Show attestation status |
| `attestation revoke --token TOKEN` | Revoke an attestation token |
| `attestation policy set --tenant T --workload W [--pcr INDEX=HEX]` | Set an attestation policy |
| `attestation policy get --tenant T --workload W` | Get an attestation policy |
| `attestation policy list --tenant T` | List attestation policies |
| `attestation policy delete --tenant T --workload W` | Delete an attestation policy |

### `secret` — TPM2-sealed secrets

| Command | Description |
|---|---|
| `secret create --tenant T --name N` | Prompt for a secret value and create a TPM2-sealed secret |
| `secret list --tenant T` | List secrets |
| `secret delete --tenant T --name N` | Delete a secret |
| `secret rotate --tenant T --name N` | Rotate a secret value |
| `secret show --tenant T --name N --token TOKEN` | Show a secret using a valid attestation token |

### `config` — Local config generation

| Command | Description |
|---|---|
| `config generate <cluster> <endpoint> [--output-dir DIR]` | *local* — Generate MachineConfig and kataconfig |

### `factory` — Image Factory discovery

Factory commands are local REST calls and do not require a node gRPC
connection. Pass `--factory <url>` or use the default `http://localhost:8080`.
Bearer auth is accepted through `--token` or `KATANA_FACTORY_AUTH_TOKEN`.

| Command | Description |
|---|---|
| `factory catalog` | Show supported formats, platforms, architectures, and boot models |
| `factory versions` | List factory versions |
| `factory boot-assets <schematic-id> <version>` | Show the Talos-style boot-assets manifest for one schematic/version |
| `factory artifact <schematic-id> <version> <format>` | Show artifact metadata, cache verification state, and sibling artifact matrix |
| `factory create-schematic --file <schematic.json>` | Register a schematic and print its content-addressed contract |
| `factory submit-job <schematic-id> <version> <format>` | Submit an asynchronous factory build job |
| `factory job <job-id>` | Show an asynchronous factory build job |
| `factory wait-job <job-id> [--timeout-secs N] [--interval-secs N]` | Poll an asynchronous factory build job until it reaches a terminal state |
| `factory download <schematic-id> <version> <format> [--output PATH]` | Download a generated artifact to disk |
| `factory schematic-template [--version V --platform P --extension E --kernel-arg A]` | Generate a schematic document locally |

### `ctx` — Context management (local)

| Command | Description |
|---|---|
| `ctx add <name> <endpoint>... [--node IP]...` | Add a named context with optional default target nodes. Use global `--config C` to select the configuration file. |
| `ctx use <name>` | Switch active context |
| `ctx list` | List all contexts |
| `ctx remove <name>` | Remove a context |

### `compose` — Declarative stack reconciliation

| Command | Description |
|---|---|
| `compose up --file <stack.yaml>` | Reconcile a Stack (`[+]` created, `[=]` unchanged) |
| `compose down --file <stack.yaml>` | Force-delete the Stack's tenant, declared volumes and associated workloads and gateway rules |

Workloads get an IPv4 address on their tenant's bridge. To expose services on
the node's IPv4 addresses, set `ports` on a Stack workload or in the
`workload create` manifest. For example, `ports: ["8080:80", "5353:53/udp"]`
publishes TCP port 80 and UDP port 53. Host bindings are unique per protocol
and are removed with the workload.

### `template` — Manifest generation

| Command | Description |
|---|---|
| `template stack [-o <file>]` | *local* — Generate a Stack manifest template |

### `get` / `watch` — ResourceStore and machine resource graph

| Command | Description |
|---|---|
| `get <Kind>` | Get resources from the controller ResourceStore or PID1 machine graph (`MachineResource`, `Service`, `NetworkAddress`, `StateDisk`, …) |
| `watch <Kind>` | Watch live resource changes via streaming RPC |
| `history <Kind> [name] [--since-sequence N] [--limit N]` | Replay retained resource events from the node journal and print the next resume sequence |

### `inspect` — Internal structure

| Command | Description |
|---|---|
| `inspect dependencies` | Show the service/controller dependency graph |

### `completion` — Shell completions

```bash
katanactl completion bash   # or zsh, fish, powershell
```

### `tui` / `dashboard` — Interactive terminal UI

```bash
katanactl dashboard
```

Use `1`–`5` or `Tab` to switch views, `j`/`k` to move, `r` to refresh,
and `q` or `Esc` to quit.

## License

Katana OS is licensed under the [Apache License 2.0](LICENSE). See [NOTICE](NOTICE) for attribution.
