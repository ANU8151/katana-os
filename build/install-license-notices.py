"""Install redistribution notices in a staged Katana root filesystem."""

import csv
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys


NOTICE_NAME = re.compile(r"^(LICEN[CS]ES?|COPYING|COPYRIGHT|NOTICE)([._-]|$)", re.I)


def install(source, destination):
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(source, destination)
    destination.chmod(0o644)


def crate_notices(package):
    root = Path(package["manifest_path"]).parent.resolve()
    candidates = list(root.iterdir())
    files = {
        path for path in candidates if path.is_file() and NOTICE_NAME.match(path.name)
    }
    for directory in candidates:
        if directory.is_dir() and NOTICE_NAME.match(directory.name):
            files.update(path for path in directory.rglob("*") if path.is_file())
    if package["license_file"]:
        files.add(Path(os.path.normpath(root / package["license_file"])))
    for source in sorted(files):
        if source.resolve().is_relative_to(root) and source.is_file():
            yield source, source.relative_to(root)


def dependency_packages(workspace, target):
    manifests = [(workspace / "Cargo.toml", target)]
    for crate in ("katana-gateway", "katana-network"):
        manifests.append((workspace / "crates" / crate / "ebpf/Cargo.toml", "bpfel-unknown-none"))

    packages = {}
    for manifest, platform in manifests:
        metadata = subprocess.check_output(
            [os.environ.get("CARGO", "cargo"), "metadata", "--locked",
             "--format-version", "1", "--manifest-path", str(manifest),
             "--filter-platform", platform],
            cwd=manifest.parent,
        )
        for package in json.loads(metadata)["packages"]:
            if package["source"] is not None:
                packages[package["id"]] = package
    return sorted(packages.values(), key=lambda p: (p["name"], p["version"], p["source"]))


def main(workspace, rootfs, target):
    doc_dir = rootfs / "usr/share/doc/katana-os"
    for name in ("LICENSE", "NOTICE", "THIRD_PARTY_LICENSES.md"):
        install(workspace / name, doc_dir / name)
    for source in sorted((workspace / "licenses").glob("*.txt")):
        install(source, doc_dir / "licenses" / source.name)

    systemd_copyright = Path("/usr/share/doc/systemd-boot-efi/copyright")
    if systemd_copyright.is_file():
        install(systemd_copyright, doc_dir / "systemd-boot-efi.copyright")

    packages = dependency_packages(workspace, target)
    inventory = doc_dir / "rust-crates.tsv"
    with inventory.open("w", encoding="utf-8", newline="") as output:
        writer = csv.writer(output, delimiter="\t", lineterminator="\n")
        writer.writerow(("crate", "version", "license", "source", "repository"))
        for package in packages:
            name, version = package["name"], package["version"]
            writer.writerow((name, version, package["license"], package["source"], package["repository"]))
            for source, relative in crate_notices(package):
                install(source, doc_dir / "rust-crates" / f"{name}-{version}" / relative)
    inventory.chmod(0o644)


if __name__ == "__main__":
    if len(sys.argv) != 4:
        sys.exit("Usage: install-license-notices.py <workspace_root> <rootfs> <rust_target>")
    main(Path(sys.argv[1]).resolve(), Path(sys.argv[2]), sys.argv[3])
