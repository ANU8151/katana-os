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

## Testing Guidelines

Place focused unit tests next to code in `#[cfg(test)]` modules; use crate-level `tests/` for integration behavior. Name tests by expected behavior, for example `signed_installer_manifest_detects_payload_tampering`. For boot, installer, factory, or partition changes, run workspace checks plus the relevant image/QEMU validation when host tooling is available.

## Commit & Pull Request Guidelines

History follows scoped Conventional Commit-style subjects: `feat(os): ...`, `fix(factory): ...`, `feat(boot): ...`. Keep commits narrowly focused and include generated artifacts only when explicitly required.

Pull requests should describe behavior changes, security or boot-path impact, verification commands run, and any environment-dependent checks not run. Attach logs or screenshots for UI, boot, or QEMU-visible changes.

## Security & Configuration

Do not commit signing keys, registry tokens, machine credentials, or generated image caches. Treat installer verification, dm-verity, A/B metadata, and factory artifact serving as security-sensitive paths; changes require explicit test evidence.
