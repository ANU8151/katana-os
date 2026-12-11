# Third-party licenses

Katana OS is licensed under [Apache License 2.0](LICENSE). The bundled
components retain their own licenses and copyright notices. The full
Apache-2.0 text is in `LICENSE` and is also available from the
[Apache Software Foundation](https://www.apache.org/licenses/LICENSE-2.0).

| Component | License and upstream source |
| --- | --- |
| Kata Containers runtime-rs, Dragonball and agent | Apache-2.0. See the [Kata Containers source and license](https://github.com/kata-containers/kata-containers). See its [release assets](https://github.com/kata-containers/kata-containers/releases) for the guest image and kernel distributed with the runtime. The guest kernel and packages retain their individual licenses. |
| Linux host and Kata guest kernels | `GPL-2.0-only WITH Linux-syscall-note`. See the [kernel's licensing rules](https://www.kernel.org/doc/html/v6.12/process/license-rules.html), the [Linux stable source](https://git.kernel.org/pub/scm/linux/kernel/git/stable/linux.git/) and the [Kata guest kernel build](https://github.com/kata-containers/kata-containers/tree/main/tools/packaging/kernel). The syscall exception applies at the kernel/userspace boundary. See [GPL v2](licenses/GPL-2.0-only.txt) and the [syscall exception](licenses/Linux-syscall-note.txt). |
| systemd-boot and systemd-stub | `LGPL-2.1-or-later` with additional file-level licenses described in the [systemd license directory](https://github.com/systemd/systemd/tree/main/LICENSES). The image uses the EFI binaries supplied by the build host. See [LGPL v2.1](licenses/LGPL-2.1-or-later.txt). |
| Chrony (shipped as `katana-ntpd`) | GPL-2.0-only. See [Chrony source releases](https://chrony-project.org/download.html) and the packaged copyright at `/usr/share/doc/chrony/copyright` where provided by the build host. |
| containerd and ctr | Apache-2.0. See the [containerd source and license](https://github.com/containerd/containerd) for upstream attribution and dependency licenses. |
| virtiofsd | `Apache-2.0 OR BSD-3-Clause`. See the [virtiofsd source](https://gitlab.com/virtio-fs/virtiofsd) for the upstream license texts. |
| Rust crate dependencies | Licensing varies by crate. `rust-crates.tsv` records names, versions, sources and declared licenses from the locked workspace and eBPF Cargo graphs, including build and test dependencies. `rust-crates/` preserves the license and notice texts included in the crate archives. For archives that omit these files, consult the upstream project listed in the inventory. See the [Rust copyright and license notices](https://github.com/rust-lang/rust/blob/main/COPYRIGHT) for toolchain-provided code. |

The image can also contain firmware, distro tools and shared libraries. Those
retain their upstream terms. Distro copyright files for the bundled TPM tools
and, when available on the build host, the systemd EFI package are included in
the rootfs. The [build pins](https://github.com/ANU8151/katana-os/blob/dev/build/Makefile) and the image's SPDX SBOM at
`/usr/lib/katana/sbom/katana-os.spdx.json` identify release inputs.

In the image, this notice, the license texts and the Cargo inventory are under
`/usr/share/doc/katana-os/`. When redistributing an image, provide the exact
corresponding source where required by the component license, including any
patches, kernel configuration and build scripts. For distro-supplied binaries,
use the matching distro source package. The build records and upstream links
above help identify those sources.
