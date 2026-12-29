# Repository Guidelines

## Project Structure & Module Organization

This repository is a Rust workspace for Katana OS. Workspace crates live under `crates/`: core configuration and shared contracts are in `katana-common`; PID1/controller-runtime code is the `katana-init` crate, whose production binary is `katana-machine`; node services live in `katana-api`, `katana-network`, `katana-trustd`, `katana-pki`, `katana-gateway`, and `katana-dashboard`; installation/boot code lives in `katana-installer`, `katana-loader`, and `katana-bootloader`; image production lives in `katana-factory`. CLI functionality lives in `crates/katanactl`.

Protocol definitions are in `proto/*.proto`; update generated consumers by rebuilding the workspace. OS image tooling, kernel configuration, rootfs assembly, and disk-image scripts are in `build/`. Integration tests currently live in paths such as `crates/katana-storage/tests/`.

## Build, Test, and Development Commands

- `sh build/setup-ebpf.sh`: run before workspace, network, or API checks on fresh Linux x86_64 or arm64 hosts. It prepares nightly Rust with `rust-src` and builds both eBPF objects with a checksum-verified standalone linker.
- `cargo check --workspace`: fast compile validation for all crates.
- `cargo build --workspace`: build development binaries.
- `cargo test --workspace`: run unit and integration tests.
- `cargo fmt --all -- --check`: enforce Rust formatting before submission.
- `make -C build iso`: assemble a bootable ISO.
- `sudo make -C build disk`: create a raw disk image; requires loop/device tooling.
- `make -C build factory-dist`: build OS runtime binaries, signed local factory ISO/installer OCI artifacts, and a standalone local `katanactl`; does not embed `katanactl`.
- `make -C build katanactl-dist`: build full standalone operator CLI distribution binaries.
- `make -C build qemu-uefi`: boot the image under QEMU/OVMF for manual validation.

Image builds may require `mksquashfs`, `veritysetup`, `systemd-boot`, OVMF, and registry credentials.

## Talos-Style Architecture Contract

Katana is intentionally close to Talos in operating model: immutable production rootfs, API-only management, maintenance-first bootstrap, a single MachineConfig desired-state document, content-addressed factory artifacts, signed installer payloads, A/B boot metadata, and a PID1-published resource graph. Keep changes aligned with that direction.

The main architectural difference is runtime focus: Talos centers Kubernetes, while Katana centers Kata/Dragonball microVM workloads, tenant isolation, attestation/secrets, and encrypted storage. Do not copy Kubernetes-specific Talos patterns unless they map cleanly to Katana's workload model.

`katana-machine` should remain the PID1/machine controller surface. Keep daemon split explicit: `katana-network`, `katana-api`, `katana-trustd`, `katana-gateway`, and `containerd` stay separate supervised services. Multicall/hardlink behavior is appropriate for lightweight local entrypoints such as `init`, `katana-dashboard`, `poweroff`, and `shutdown`, not for collapsing every daemon into PID1.

Prefer resource/controller semantics over one-shot boot logic. Long-running concerns such as networking, block discovery, PKI identity state, runtime readiness, extension status, upgrade health, and factory artifact status should be represented as resources and reconciled continuously or periodically. Avoid blocking PID1 on DHCP, hardware late-arrival, external registry access, or network availability.

PID1 resource output should move toward typed controller ownership, not wider
snapshot glue. Every machine resource should expose stable `spec`, `status`,
`metadata.generation`, `metadata.controller_owner`, `metadata.conditions`,
history, and dependencies. When changing the machine resource graph, preserve
`katanactl get/watch/inspect` compatibility and avoid schema churn unless the
MachineConfig/resource schema version is also updated.

Machine resource eventing is a compatibility surface. Preserve the
`machine-resource-events:<sequence>` resume-token contract, the
`ResourceEventStore/current` resource, the journal state manifest, and the
history index when changing PID1 resource publication. New watch behavior
should prefer direct event wakeups or cursor-backed replay over polling-only
snapshot loops.

When durable resource history is required, use the
`KATANA_RESOURCE_EVENT_STORE_DIR` persistent mirror contract rather than
inventing another resource event path. The live `/run/katana` journal remains
the fast current-boot stream; persistent mirrors are for release validation,
support evidence, and post-reboot diagnostics.

Keep PID1 machine resource controllers in explicit controller modules rather
than embedding them in service supervisor code. `ServiceController`,
`MachineConfigController`, `NetworkStatusController`, `PKIIdentityController`,
`BootMetadataController`, `FactoryArtifactController`, and related owners
should be visible in resource metadata so support bundles and `katanactl
inspect` can explain ownership.

## Coding Style & Naming Conventions

Use Rust 2021 conventions and `rustfmt` defaults: four-space indentation, `snake_case` modules/functions, `UpperCamelCase` types, and `SCREAMING_SNAKE_CASE` constants. Keep shared disk, artifact, and machine-config contracts in `katana-common` instead of duplicating policy across binaries or shell scripts. Prefer `tracing` for operational logs and `anyhow`/typed errors following nearby code.

Treat `MachineConfig/current` as the canonical persistent desired-state resource. Service start/stop/restart APIs are runtime-only controls for the current boot and must not silently become persistence mechanisms. When adding PID1-observed state, publish it through the machine resource graph (`/run/katana/machine-resources.json`) with explicit `spec`, `status`, and dependency metadata so `katanactl get/watch` and support bundles stay useful.

MachineConfig v1 is the single node desired-state contract for install disk,
network, PKI, factory schematic, extensions, and runtime policy. Keep schema
types in `katana-common::machine_config`, and make generators serialize the
shared structs instead of constructing YAML with string templates. Keep
`machine.factory.lock`, `machine.factory.variant`, and
`machine.upgrade.health_policy` backward-compatible; old configs must parse to
safe defaults and new strict checks should only reject explicitly invalid pins
or policies.

MachineConfig compatibility changes should go through the migration registry,
not one-off parse-time rewrites. Migration reports should include applied step
IDs, warnings, and normalized output so `katanactl config migrate/schema` can
remain stable as v1alpha1 evolves toward v1beta1 and v1.

`machine.install.disk` by itself is valid for Talos-style maintenance bootstrap.
Do not require `machine.install.image` merely because an install disk is
selected. If `machine.install.image` is set, then
`machine.install.image_public_key` is required and install/upgrade verification
must enforce the signed installer manifest contract before any disk write.

Factory changes should preserve the schematic contract: one content-addressed schematic plus version must resolve to the same ISO/UKI/PXE/raw/installer/manifest artifact matrix. Prefer extending `SchematicContract` or `BootAssetsManifest` over inventing one-off URLs or response shapes.

Factory release-channel changes must preserve supply-chain immutability:
channels resolve to concrete versions before cache lookup; generated blobs
must be backed by source signing metadata, installer manifest signatures, and
optional cosign provenance when configured. Do not publish channel aliases,
CDN redirects, or cache hits that cannot be verified locally against the
schematic/version/artifact digest contract.

Factory promotion output must be auditable. Promotion manifests should carry a
transaction ID, resolved immutable version, source readiness/catalog digests,
artifact matrix digest, and final manifest digest. Release jobs should run the
artifact provenance hygiene gate from a clean checkout so local `build/_build`,
`build/_factory`, or `build/dist` outputs cannot influence published media.
Factory services should keep `/api/v1/releases/promotions` aligned with
`hack/promote-factory-release.sh`; both must require concrete versions and a
complete verified artifact matrix before any channel transaction is considered
ready.
Promotion commits must remain explicit and transactional: default API behavior
is dry-run/preflight, while channel pointer mutation requires `commit=true`,
`KATANA_FACTORY_ENABLE_CHANNEL_MUTATION=1`, and
`KATANA_FACTORY_CHANNELS_FILE`. Committed promotions should atomically update
channel state and append an audit event; release automation must not mutate
channels by accident.

Install and upgrade code must verify signed installer manifests against the
MachineConfig factory/install contract before writing disks: schematic ID,
version, architecture, platform, and installer image reference should remain in
lockstep. When `machine.factory.lock.installer_manifest_digest` is present, the
signed manifest digest must also match before any disk write.

Production rootfs changes must preserve no-shell discipline. Do not add
`/bin/sh`, `/bin/ash`, `/bin/bash`, BusyBox shell entrypoints, or shell-script
runtime dependencies to production images; use Rust services, control sockets,
or authenticated APIs for mutations. Debug images must be represented as an
explicit `machine.factory.variant=debug` contract and must not be signed or
published as production media.

Production image builders must run the rootfs audit gate. `build/audit-rootfs.sh`
is the canonical check for forbidden shell/debug/operator tools, and production
ISO/factory paths should fail hard if it detects `/bin/sh`, BusyBox shell
entrypoints, `katanactl`, SSH daemons, DHCP shell clients, or shell scripts in
runtime locations. Keep `katanactl` as a dist artifact only.

Production builders must also fail hard when required external runtime
artifacts are missing. Do not create empty placeholders for `containerd`,
`virtiofsd`, Kata shim/runtime binaries, guest kernels, guest initrds, or other
runtime-critical payloads in production media. Placeholder files are only
acceptable in an explicitly debug/dev variant and must be visibly marked as
non-production.

`katana-network` is the authoritative declarative network reconciler. Avoid
adding new mutating network ownership to `katana-platform` unless it is a
pure helper API used by `katana-network`. Static IPv4/IPv6, DHCP hotplug,
VLANs, bonds, routes, route metrics, VIPs, DNS, hostname, and policy routing
should converge through the same background network resource lifecycle with
apply/revert state recorded under `/run/katana`.

Measured boot work must tie TPM quote data back to factory and boot metadata.
Machine-level quote APIs should include caller nonces, selected PCR values,
AK identity metadata, and enough verifier context to compare against the
factory lock, UKI/rootfs/verity digests, and boot measurement resources.
Do not treat a quote as trusted merely because `tpm2_checkquote` succeeds;
policy verification must bind it to expected release artifacts.

TPM/FDE code must use the canonical TPM backend and must not silently fall back
to plaintext software sealing in production. Software fallback is only allowed
behind an explicit insecure development opt-in, and sealed records should carry
enough metadata to distinguish TPM-bound material from fallback material.
Production TPM/FDE lifecycle checks should flow through
`katana_crypto::tpm::fde_lifecycle_policy` and
`katana_crypto::tpm::validate_fde_lifecycle_policy`: AK registry, PCR-bound seal
policy, seal handle, rotation generation, and recovery state belong in one
canonical policy surface.
`katanactl machine quote --policy-output` may create a baseline PCR policy, but
release verification must still bind that policy to factory lock and boot asset
digests before trusting a node.

Early boot and initrd code is panic-sensitive. Static musl or `panic=abort`
builds turn unchecked `unwrap()`/`expect()` calls into SIGABRT with little
diagnostic context, so initrd/PID1 boot paths should return errors or call the
structured fatal logger instead of panicking.

Keep the live-boot UKI small. The UKI initrd should contain only
`katana-loader`, verity metadata, mount points, and explicitly boot-critical
wired-NIC firmware. Store `rootfs.squashfs` and its verity tree once under the
ISO `/katana` payload and let `katana-loader` discover the ISO9660 medium.
Never add vendor-wide firmware directories such as all of `intel/` to the
initrd; list exact device-family paths in `build/firmware.list`. Initrd
transforms must accept legacy gzip inputs but emit zstd for fast decompression.

`katanactl` is an operator utility, not an OS runtime binary. `factory-dist`
should rebuild it as a standalone `build/dist/katanactl` artifact for local
operator convenience, but ISO/rootfs builders must not copy it into production
media or list it in the OS SBOM.

Canonical build scripts are `build/iso.sh`, `build/disk.sh`, `build/rootfs.sh`,
`build/sign.sh`, and `build/Makefile`. Do not reintroduce legacy shell
provisioning paths such as split image wrappers or first-boot shell scripts;
first-boot behavior belongs in Rust services, MachineConfig application,
factory/install contracts, or authenticated control APIs.

Support and recovery output must be safe to attach to issues. Redact tokens,
private keys, CA keys, client keys, passwords, credentials, and embedded
MachineConfig secrets before writing support bundles or recovery reports.

When changing `katanactl factory`, keep the CLI aligned with the factory REST
surface and README command reference. Factory CLI commands are local REST
workflows, should honor `--factory`, `--token`, and `KATANA_FACTORY_AUTH_TOKEN`,
and should support `--format table|json|yaml` where they print structured
metadata.

## Testing Guidelines

Place focused unit tests next to code in `#[cfg(test)]` modules; use crate-level `tests/` for integration behavior. Name tests by expected behavior, for example `signed_installer_manifest_detects_payload_tampering`. For boot, installer, factory, or partition changes, run workspace checks plus the relevant image/QEMU validation when host tooling is available.

For machine-resource, boot metadata, or factory contract changes, include focused tests for parsing/serialization behavior and run at least `cargo check --workspace` plus the touched crate tests.

For Talos-style architecture work, run `make -C build talos-gates` when host
tooling is available. It exercises formatting, workspace checks, contract
tests, smoke-script syntax, and production rootfs audit if a rootfs has been
built. For release candidates, add QEMU UEFI/BIOS, SecureBoot, installer OCI,
A/B rollback, network hotplug/static, manifest tamper, and TPM quote smoke
validation as environment-dependent evidence.

The `.github/workflows/talos-matrix.yaml` workflow is the canonical automated
matrix skeleton for Talos-level validation. Keep new release gates wired there
or in `make -C build talos-gates`; do not let production-only checks live only
as undocumented local commands.

For MachineConfig schema or generator changes, include parsing/validation tests
in `katana-common` and run `cargo test -p katana-common` plus
`cargo check -p katanactl`.

For `katanactl factory` changes, run `cargo fmt --all -- --check`,
`cargo check -p katanactl`, and `cargo test -p katanactl`. Add focused unit
tests for local helpers such as schematic templates, artifact naming, terminal
job status handling, and request/response shaping where practical.

## Commit & Pull Request Guidelines

History follows scoped Conventional Commit-style subjects: `feat(os): ...`, `fix(factory): ...`, `feat(boot): ...`. Keep commits narrowly focused and include generated artifacts only when explicitly required.

Pull requests should describe behavior changes, security or boot-path impact, verification commands run, and any environment-dependent checks not run. Attach logs or screenshots for UI, boot, or QEMU-visible changes.

## Security & Configuration

Do not commit signing keys, registry tokens, machine credentials, or generated image caches. Treat installer verification, dm-verity, A/B metadata, and factory artifact serving as security-sensitive paths; changes require explicit test evidence.

Do not trust extension overlays unless they flow through the signed installer catalog/manifest path. Extension status should preserve provenance such as image reference, digest, and compatible version whenever that information is available.
