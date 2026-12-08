# Contributing to Katana OS

Community tests of `v1.0.0-rc.1` are welcome, including successful boots and
workload runs on hardware that others may be considering.

## Test the release candidate

1. Download the ISO and matching `katanactl` or `katanactl.exe` from the
   [v1.0.0-rc.1 release](https://github.com/ANU8151/katana-os/releases/tag/v1.0.0-rc.1).
   Compare both downloads with `SHA256SUMS.txt` from the same release.
2. Boot the standard ISO in UEFI mode with Secure Boot disabled. Enable CPU
   virtualization for Kata workloads.
   - **Hyper-V Gen2** uses `katana-metal.iso` in a Generation 2 VM. Expose
     nested virtualization and attach a separate virtual disk. Add a vTPM if
     testing TPM-backed features.
   - **Proxmox VE or QEMU/KVM** uses `katana-qemu.iso` with OVMF firmware. Use a
     separate virtual disk and expose hardware virtualization to the guest.
   - **Bare metal** uses `katana-metal.iso` on a USB drive or virtual media. Select
     the UEFI boot entry and identify the target disk before installing.
3. Follow the [installation guide](docs/QUICKSTART.md#install-and-connect) on a
   disposable disk. Installation erases the selected disk. Confirm the machine
   reaches maintenance mode, installs, and reaches `Running` after booting from
   disk. Then [deploy the demo Stack](README.md#3-deploy-the-demo-stack) and record
   whether the workload reaches `Running`.

## Report results

Open the [GitHub issue chooser](https://github.com/ANU8151/katana-os/issues/new/choose).
Use **Hardware compatibility report** for results on a specific machine or VM.
Use **Bug report** for a reproducible problem, with the actual and expected
behavior and the smallest useful set of steps. If the forms are unavailable,
use a blank issue and include the same details. Include the release, ISO,
hypervisor or system model, CPU and virtualization settings, disk controller and
device, and NIC model or driver. Record the last stage that worked.

If the node API is reachable, run diagnostics using the configuration generated
during installation.

```bash
katanactl --config katana-demo/kataconfig machine diagnostics
```

For early failures, attach the serial log or a VGA console screenshot. Include
the relevant Linux hypervisor `journalctl` output if the fault is on the host.
See [troubleshooting](docs/TROUBLESHOOTING.md) for more evidence to collect.
Review attachments for secrets. Keep `kataconfig`, unredacted MachineConfig,
tokens and private keys out of issues.

## Submit a pull request

Branch from `dev` and open the pull request against **`dev`**. Link the issue,
describe the change and include the checks you ran. Run `cargo test --workspace`
before submitting.
