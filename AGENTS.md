# Repository Guidelines

## Project Structure & Module Organization

This repository is a Rust workspace for Katana OS. Workspace crates live under `crates/`: core configuration and shared contracts are in `katana-common`, node services in `katana-api` and `katana-init`, installation/boot code in `katana-installer`, `katana-loader`, and `katana-bootloader`, and image production in `katana-factory` and `katana-uploader`. CLI functionality lives in `crates/katanactl`.

Protocol definitions are in `proto/*.proto`; update generated consumers by rebuilding the workspace. OS image tooling, kernel configuration, rootfs assembly, and disk-image scripts are in `build/`. Integration tests currently live in paths such as `crates/katana-storage/tests/`.

## Build, Test, and Development Commands

- `cargo check --workspace`: fast compile validation for all crates.
- `cargo build --workspace`: build development binaries.
- `cargo test --workspace`: run unit and integration tests.
- `cargo fmt --all -- --check`: enforce Rust formatting before submission.
- `make -C build iso`: assemble a bootable ISO.
- `sudo make -C build disk`: create a raw disk image; requires loop/device tooling.
- `make -C build qemu-uefi`: boot the image under QEMU/OVMF for manual validation.

Image builds may require `mksquashfs`, `veritysetup`, `systemd-boot`, OVMF, and registry credentials.

## Coding Style & Naming Conventions

Use Rust 2021 conventions and `rustfmt` defaults: four-space indentation, `snake_case` modules/functions, `UpperCamelCase` types, and `SCREAMING_SNAKE_CASE` constants. Keep shared disk, artifact, and machine-config contracts in `katana-common` instead of duplicating policy across binaries or shell scripts. Prefer `tracing` for operational logs and `anyhow`/typed errors following nearby code.

Treat `MachineConfig/current` as the canonical persistent desired-state resource. Service start/stop/restart APIs are runtime-only controls for the current boot and must not silently become persistence mechanisms. When adding PID1-observed state, publish it through the machine resource graph (`/run/katana/machine-resources.json`) with explicit `spec`, `status`, and dependency metadata so `katanactl get/watch` and support bundles stay useful.

Factory changes should preserve the schematic contract: one content-addressed schematic plus version must resolve to the same ISO/UKI/PXE/raw/installer/manifest artifact matrix. Prefer extending `SchematicContract` or `BootAssetsManifest` over inventing one-off URLs or response shapes.

When changing `katanactl factory`, keep the CLI aligned with the factory REST
surface and README command reference. Factory CLI commands are local REST
workflows, should honor `--factory`, `--token`, and `KATANA_FACTORY_AUTH_TOKEN`,
and should support `--format table|json|yaml` where they print structured
metadata.

## Testing Guidelines

Place focused unit tests next to code in `#[cfg(test)]` modules; use crate-level `tests/` for integration behavior. Name tests by expected behavior, for example `signed_installer_manifest_detects_payload_tampering`. For boot, installer, factory, or partition changes, run workspace checks plus the relevant image/QEMU validation when host tooling is available.

For machine-resource, boot metadata, or factory contract changes, include focused tests for parsing/serialization behavior and run at least `cargo check --workspace` plus the touched crate tests.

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
