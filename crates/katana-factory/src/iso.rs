use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};

use tracing::info;

use crate::models::BuildError;

const ISO_VOLUME_ID: &str = "KATANA_OS";
const LOADER_CONF: &str = "default katana-live\ntimeout 3\n";
const LIVE_ENTRY_CONF: &str = "title Katana OS (Live/Install)\n\
linux /katana/vmlinuz\n\
initrd /katana/initrd\n\
options console=tty0 console=ttyS0,115200 katana.squashfs=/katana/rootfs.squashfs init=/usr/local/bin/katana-loader loglevel=7\n";

pub async fn build_hybrid_iso(build_dir: &Path) -> Result<PathBuf, BuildError> {
    let build_dir = build_dir.to_path_buf();
    tokio::task::spawn_blocking(move || build_hybrid_iso_blocking(&build_dir))
        .await
        .map_err(|e| BuildError::new(format!("join ISO generation task: {e}")))?
}

fn build_hybrid_iso_blocking(build_dir: &Path) -> Result<PathBuf, BuildError> {
    prepare_build_dir(build_dir)?;

    let iso_root = build_dir.join("iso_root");
    let efi_boot_dir = iso_root.join("EFI/BOOT");
    let loader_dir = iso_root.join("loader");
    let loader_entries_dir = loader_dir.join("entries");
    let katana_dir = iso_root.join("katana");
    let efiboot_img = build_dir.join("efiboot.img");
    let staged_efiboot_img = efi_boot_dir.join("efiboot.img");
    let output_path = build_dir.join("katana-amd64.iso");

    reset_dir(&iso_root)?;
    create_dir(&efi_boot_dir)?;
    create_dir(&loader_entries_dir)?;
    create_dir(&katana_dir)?;

    copy_file(build_dir.join("vmlinuz"), katana_dir.join("vmlinuz"))?;
    copy_file(build_dir.join("initrd"), katana_dir.join("initrd"))?;
    copy_file(
        build_dir.join("rootfs.squashfs"),
        katana_dir.join("rootfs.squashfs"),
    )?;

    std::fs::write(loader_dir.join("loader.conf"), LOADER_CONF)
        .map_err(|e| BuildError::new(format!("write loader.conf: {e}")))?;
    std::fs::write(loader_entries_dir.join("katana-live.conf"), LIVE_ENTRY_CONF)
        .map_err(|e| BuildError::new(format!("write katana-live.conf: {e}")))?;

    if efiboot_img.exists() {
        std::fs::remove_file(&efiboot_img).map_err(|e| {
            BuildError::new(format!(
                "remove stale EFI boot image {}: {e}",
                efiboot_img.display()
            ))
        })?;
    }
    if output_path.exists() {
        std::fs::remove_file(&output_path).map_err(|e| {
            BuildError::new(format!(
                "remove stale ISO artifact {}: {e}",
                output_path.display()
            ))
        })?;
    }

    run(Command::new("dd")
        .arg("if=/dev/zero")
        .arg(format!("of={}", efiboot_img.display()))
        .arg("bs=1M")
        .arg("count=32"))?;
    run(Command::new("mkfs.fat")
        .arg("-F")
        .arg("32")
        .arg(&efiboot_img))?;
    run(Command::new("mmd")
        .arg("-i")
        .arg(&efiboot_img)
        .arg("::/EFI"))?;
    run(Command::new("mmd")
        .arg("-i")
        .arg(&efiboot_img)
        .arg("::/EFI/BOOT"))?;
    run(Command::new("mcopy")
        .arg("-i")
        .arg(&efiboot_img)
        .arg(build_dir.join("systemd-bootx64.efi"))
        .arg("::/EFI/BOOT/BOOTX64.EFI"))?;
    run(Command::new("mcopy")
        .arg("-i")
        .arg(&efiboot_img)
        .arg("-s")
        .arg(iso_root.join("loader"))
        .arg("::"))?;
    verify_efi_boot_path(&efiboot_img)?;
    copy_file(&efiboot_img, &staged_efiboot_img)?;

    run(Command::new("xorriso")
        .arg("-as")
        .arg("mkisofs")
        .arg("-V")
        .arg(ISO_VOLUME_ID)
        .arg("-o")
        .arg(&output_path)
        .arg("-no-emul-boot")
        .arg("-boot-load-size")
        .arg("4")
        .arg("-boot-info-table")
        .arg("--efi-boot")
        .arg("EFI/BOOT/efiboot.img")
        .arg("-isohybrid-gpt-basdat")
        .arg("-append_partition")
        .arg("2")
        .arg("0xef")
        .arg(&efiboot_img)
        .arg(&iso_root))?;

    info!(
        iso = %output_path.display(),
        iso_root = %iso_root.display(),
        "generated UEFI hybrid Katana ISO"
    );

    Ok(output_path)
}

fn prepare_build_dir(build_dir: &Path) -> Result<(), BuildError> {
    create_dir(build_dir)?;

    let metadata = std::fs::metadata(build_dir).map_err(|e| {
        BuildError::new(format!(
            "inspect build directory {}: {e}",
            build_dir.display()
        ))
    })?;
    if !metadata.is_dir() {
        return Err(BuildError::new(format!(
            "build path {} exists but is not a directory",
            build_dir.display()
        )));
    }

    let probe = build_dir.join(".katana-factory-write-test");
    std::fs::write(&probe, b"ok").map_err(|e| {
        BuildError::new(format!(
            "build directory {} is not writable: {e}",
            build_dir.display()
        ))
    })?;
    std::fs::remove_file(&probe).map_err(|e| {
        BuildError::new(format!(
            "remove build directory write probe {}: {e}",
            probe.display()
        ))
    })?;

    Ok(())
}

fn reset_dir(path: &Path) -> Result<(), BuildError> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(BuildError::new(format!(
                "remove stale ISO staging directory {}: {e}",
                path.display()
            )));
        }
    }
    create_dir(path)
}

fn create_dir(path: &Path) -> Result<(), BuildError> {
    std::fs::create_dir_all(path)
        .map_err(|e| BuildError::new(format!("create directory {}: {e}", path.display())))
}

fn copy_file(source: impl AsRef<Path>, destination: impl AsRef<Path>) -> Result<(), BuildError> {
    let source = source.as_ref();
    let destination = destination.as_ref();
    std::fs::copy(source, destination).map_err(|e| {
        BuildError::new(format!(
            "copy {} -> {}: {e}",
            source.display(),
            destination.display()
        ))
    })?;
    Ok(())
}

fn verify_efi_boot_path(efiboot_img: &Path) -> Result<(), BuildError> {
    let output = run_output(
        Command::new("mdir")
            .arg("-i")
            .arg(efiboot_img)
            .arg("::/EFI/BOOT/"),
    )?;
    if !output.status.success() {
        return Err(format_failed_command(
            "verify EFI boot directory with mdir",
            &output,
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    info!(
        efiboot_img = %efiboot_img.display(),
        stdout = %stdout,
        stderr = %stderr,
        "verified EFI boot directory inside FAT image with mdir"
    );

    let normalized_listing = stdout.to_ascii_uppercase().replace(' ', "");
    if !normalized_listing.contains("BOOTX64EFI") {
        return Err(BuildError::new(format!(
            "efiboot.img does not contain ::/EFI/BOOT/BOOTX64.EFI\nstdout:\n{stdout}\nstderr:\n{stderr}"
        )));
    }

    Ok(())
}

fn run(command: &mut Command) -> Result<(), BuildError> {
    let output = run_output(command)?;

    if output.status.success() {
        return Ok(());
    }

    Err(format_failed_command(command_display(command), &output))
}

fn run_output(command: &mut Command) -> Result<std::process::Output, BuildError> {
    let program = command.get_program().to_owned();
    let args = command
        .get_args()
        .map(OsStr::to_string_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    let output = command.output().map_err(|e| {
        BuildError::new(format!(
            "execute {} {}: {e}",
            program.to_string_lossy(),
            args
        ))
    })?;
    Ok(output)
}

fn command_display(command: &Command) -> String {
    let program = command.get_program().to_owned();
    let args = command
        .get_args()
        .map(OsStr::to_string_lossy)
        .collect::<Vec<_>>()
        .join(" ");
    format!("{} {}", program.to_string_lossy(), args)
}

fn format_failed_command(command: impl AsRef<str>, output: &std::process::Output) -> BuildError {
    BuildError::new(format!(
        "{} failed with status {}\nstdout:\n{}\nstderr:\n{}",
        command.as_ref(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    ))
}
