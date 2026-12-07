use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::Command,
};

use tracing::info;

use crate::models::BuildError;

const ISO_VOLUME_ID: &str = "KATANA_OS";
const ESP_BUFFER_BYTES: u64 = 50 * 1024 * 1024;
const ESP_MIN_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_UKI_CMDLINE: &str =
    "console=tty0 console=ttyS0 init=/init RUST_BACKTRACE=1 mds=full,nosmt";
const UKI_OS_RELEASE: &str = "NAME=\"Katana OS\"\nID=katana\nPRETTY_NAME=\"Katana OS\"\n";

pub async fn build_hybrid_iso(build_dir: &Path) -> Result<PathBuf, BuildError> {
    build_hybrid_iso_for_arch(build_dir, "amd64").await
}

pub async fn build_hybrid_iso_for_arch(
    build_dir: &Path,
    architecture: &str,
) -> Result<PathBuf, BuildError> {
    build_hybrid_iso_mode(build_dir, architecture, false).await
}

pub async fn build_secureboot_iso(
    build_dir: &Path,
    architecture: &str,
) -> Result<PathBuf, BuildError> {
    build_hybrid_iso_mode(build_dir, architecture, true).await
}

async fn build_hybrid_iso_mode(
    build_dir: &Path,
    architecture: &str,
    secure_boot: bool,
) -> Result<PathBuf, BuildError> {
    let build_dir = build_dir.to_path_buf();
    let architecture = architecture.to_string();
    tokio::task::spawn_blocking(move || {
        build_hybrid_iso_blocking(&build_dir, &architecture, secure_boot)
    })
    .await
    .map_err(|e| BuildError::new(format!("join ISO generation task: {e}")))?
}

fn build_hybrid_iso_blocking(
    build_dir: &Path,
    architecture: &str,
    secure_boot: bool,
) -> Result<PathBuf, BuildError> {
    let removable_boot_path = match architecture {
        "amd64" => "BOOTX64.EFI",
        "arm64" => "BOOTAA64.EFI",
        other => {
            return Err(BuildError::new(format!(
                "unsupported ISO architecture {other}"
            )))
        }
    };
    prepare_build_dir(build_dir)?;

    let iso_root = build_dir.join("iso_root");
    let efi_boot_dir = iso_root.join("EFI/BOOT");
    let efi_linux_dir = iso_root.join("EFI/Linux");
    let katana_dir = iso_root.join("katana");
    let installer_dir = katana_dir.join("installer");
    let efiboot_img = build_dir.join("efiboot.img");
    let staged_efiboot_img = efi_boot_dir.join("efiboot.img");
    let output_path = build_dir.join(format!("katana-{architecture}.iso"));
    let kernel_path = build_dir.join("vmlinuz");
    let initrd_path = build_dir.join("initrd");
    let mut bootloader_path = build_dir.join("systemd-bootx64.efi");
    let stub_path = build_dir.join("linuxx64.efi.stub");
    let uki_path = build_dir.join("katana.efi");
    let mut cmdline = std::fs::read_to_string(build_dir.join("uki.cmdline"))
        .unwrap_or_else(|_| DEFAULT_UKI_CMDLINE.to_string());

    reset_dir(&iso_root)?;
    create_dir(&efi_boot_dir)?;
    create_dir(&efi_linux_dir)?;
    create_dir(&katana_dir)?;
    create_dir(&installer_dir)?;
    copy_file(
        build_dir.join("rootfs.squashfs"),
        katana_dir.join("rootfs.squashfs"),
    )?;
    copy_file(
        build_dir.join("rootfs.squashfs.verity"),
        katana_dir.join("rootfs.squashfs.verity"),
    )?;
    copy_file(
        build_dir.join("verity.params"),
        katana_dir.join("verity.params"),
    )?;
    for filename in [
        katana_common::installer_artifact::KERNEL_FILE,
        katana_common::installer_artifact::INITRD_FILE,
        katana_common::installer_artifact::SYSTEMD_BOOT_FILE,
        katana_common::installer_artifact::UKI_STUB_FILE,
        katana_common::installer_artifact::MANIFEST_FILE,
        katana_common::installer_artifact::SIGNATURE_FILE,
        "installer-public-key.hex",
    ] {
        copy_file(build_dir.join(filename), installer_dir.join(filename))?;
    }
    for (target, filename) in [
        (
            "../rootfs.squashfs",
            katana_common::installer_artifact::ROOTFS_FILE,
        ),
        (
            "../rootfs.squashfs.verity",
            katana_common::installer_artifact::VERITY_FILE,
        ),
        (
            "../verity.params",
            katana_common::installer_artifact::VERITY_PARAMS_FILE,
        ),
    ] {
        std::os::unix::fs::symlink(target, installer_dir.join(filename)).map_err(|error| {
            BuildError::new(format!(
                "link offline installer payload {filename}: {error}"
            ))
        })?;
    }
    let installer_public_key = std::fs::read_to_string(build_dir.join("installer-public-key.hex"))
        .map_err(|error| BuildError::new(format!("read offline installer public key: {error}")))?;
    let installer_public_key = installer_public_key.trim();
    if installer_public_key.len() != 64
        || !installer_public_key
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(BuildError::new("offline installer public key is invalid"));
    }
    if cmdline
        .split_whitespace()
        .any(|argument| argument.starts_with("katana.installer_key="))
    {
        return Err(BuildError::new(
            "uki.cmdline must not override factory-owned katana.installer_key",
        ));
    }
    cmdline.push_str(" katana.installer_key=");
    cmdline.push_str(installer_public_key);

    build_uki(
        &kernel_path,
        &initrd_path,
        &stub_path,
        &uki_path,
        cmdline.trim(),
    )?;
    if secure_boot {
        sign_secureboot_efi(&uki_path)?;
        let signed_bootloader = build_dir.join("systemd-boot-secureboot.efi");
        sign_secureboot_efi_to(&bootloader_path, &signed_bootloader)?;
        bootloader_path = signed_bootloader;
        let certificate = std::env::var("KATANA_FACTORY_SECUREBOOT_SIGNING_CERT")
            .map_err(|_| BuildError::new("KATANA_FACTORY_SECUREBOOT_SIGNING_CERT is required"))?;
        copy_file(certificate, katana_dir.join("secureboot-signing-cert.pem"))?;
    }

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

    let esp_size_mib = esp_image_size_mib(&[&uki_path, &bootloader_path])?;
    run(Command::new("truncate")
        .arg("-s")
        .arg(format!("{esp_size_mib}M"))
        .arg(&efiboot_img))?;
    run(Command::new("mkfs.fat")
        .arg("-F")
        .arg("32")
        .arg("-n")
        .arg("KATANA_EFI")
        .arg(&efiboot_img))?;
    verify_efi_boot_image_is_fat32(&efiboot_img)?;
    run(Command::new("mmd")
        .arg("-i")
        .arg(&efiboot_img)
        .arg("::/EFI"))?;
    run(Command::new("mmd")
        .arg("-i")
        .arg(&efiboot_img)
        .arg("::/EFI/BOOT"))?;
    run(Command::new("mmd")
        .arg("-i")
        .arg(&efiboot_img)
        .arg("::/EFI/Linux"))?;
    run(Command::new("mcopy")
        .arg("-i")
        .arg(&efiboot_img)
        .arg(&bootloader_path)
        .arg(format!("::/EFI/BOOT/{removable_boot_path}")))?;
    run(Command::new("mcopy")
        .arg("-i")
        .arg(&efiboot_img)
        .arg(&uki_path)
        .arg("::/EFI/Linux/katana.efi"))?;
    verify_efi_boot_path(&efiboot_img, removable_boot_path)?;
    copy_file(&efiboot_img, &staged_efiboot_img)?;

    run(Command::new("xorriso")
        .arg("-as")
        .arg("mkisofs")
        .arg("-iso-level")
        .arg("4")
        .arg("-r")
        .arg("-J")
        .arg("-V")
        .arg(ISO_VOLUME_ID)
        .arg("-o")
        .arg(&output_path)
        .arg("-c")
        .arg("boot.catalog")
        .arg("-e")
        .arg("EFI/BOOT/efiboot.img")
        .arg("-no-emul-boot")
        .arg("-efi-boot-part")
        .arg("--efi-boot-image")
        .arg(&iso_root))?;
    verify_iso_system_area(&output_path)?;

    info!(
        iso = %output_path.display(),
        iso_root = %iso_root.display(),
        uki = %uki_path.display(),
        "generated UKI-based UEFI hybrid Katana ISO"
    );

    Ok(output_path)
}

fn sign_secureboot_efi(uki_path: &Path) -> Result<(), BuildError> {
    let signed = uki_path.with_extension("secureboot.efi");
    sign_secureboot_efi_to(uki_path, &signed)?;
    std::fs::rename(&signed, uki_path)
        .map_err(|error| BuildError::new(format!("install signed UKI: {error}")))?;
    info!(uki = %uki_path.display(), "signed Secure Boot UKI");
    Ok(())
}

fn sign_secureboot_efi_to(source: &Path, destination: &Path) -> Result<(), BuildError> {
    let key = std::env::var("KATANA_FACTORY_SECUREBOOT_SIGNING_KEY")
        .map_err(|_| BuildError::new("KATANA_FACTORY_SECUREBOOT_SIGNING_KEY is required"))?;
    let certificate = std::env::var("KATANA_FACTORY_SECUREBOOT_SIGNING_CERT")
        .map_err(|_| BuildError::new("KATANA_FACTORY_SECUREBOOT_SIGNING_CERT is required"))?;
    run(Command::new("sbsign")
        .args(["--key", &key, "--cert", &certificate, "--output"])
        .arg(destination)
        .arg(source))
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

fn build_uki(
    kernel_path: &Path,
    initrd_path: &Path,
    stub_path: &Path,
    output_path: &Path,
    cmdline: &str,
) -> Result<(), BuildError> {
    let os_release_path = output_path.with_extension("os-release");
    let cmdline_path = output_path.with_extension("cmdline");
    let image_base = pe_image_base(stub_path)?;
    let kernel_len = std::fs::metadata(kernel_path)
        .map_err(|e| BuildError::new(format!("inspect UKI kernel payload: {e}")))?
        .len();
    let osrel_vma = image_base + 0x20_000;
    let cmdline_vma = image_base + 0x30_000;
    let linux_vma = image_base + 0x40_000;
    let initrd_rva = align_up((0x40_000_u64 + kernel_len).max(0x300_0000), 0x1000);
    let initrd_vma = image_base + initrd_rva;
    std::fs::write(&os_release_path, UKI_OS_RELEASE)
        .map_err(|e| BuildError::new(format!("write UKI os-release: {e}")))?;
    std::fs::write(&cmdline_path, cmdline)
        .map_err(|e| BuildError::new(format!("write UKI cmdline: {e}")))?;

    run(Command::new("objcopy")
        .arg(format!(
            "--add-section=.osrel={}",
            os_release_path.display()
        ))
        .arg(format!("--change-section-vma=.osrel=0x{osrel_vma:x}"))
        .arg(format!("--add-section=.cmdline={}", cmdline_path.display()))
        .arg(format!("--change-section-vma=.cmdline=0x{cmdline_vma:x}"))
        .arg(format!("--add-section=.linux={}", kernel_path.display()))
        .arg(format!("--change-section-vma=.linux=0x{linux_vma:x}"))
        .arg(format!("--add-section=.initrd={}", initrd_path.display()))
        .arg(format!("--change-section-vma=.initrd=0x{initrd_vma:x}"))
        .arg(stub_path)
        .arg(output_path))?;

    let metadata = std::fs::metadata(output_path).map_err(|e| {
        BuildError::new(format!(
            "inspect generated UKI {}: {e}",
            output_path.display()
        ))
    })?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(BuildError::new(format!(
            "generated UKI {} is missing or empty",
            output_path.display()
        )));
    }
    info!(
        uki = %output_path.display(),
        bytes = metadata.len(),
        image_base = format_args!("0x{image_base:x}"),
        initrd_rva = format_args!("0x{initrd_rva:x}"),
        cmdline,
        "assembled canonical Katana UKI"
    );
    Ok(())
}

fn pe_image_base(stub_path: &Path) -> Result<u64, BuildError> {
    let bytes = std::fs::read(stub_path).map_err(|e| {
        BuildError::new(format!(
            "read UKI PE stub {} for image base: {e}",
            stub_path.display()
        ))
    })?;
    let pe_offset = bytes
        .get(0x3c..0x40)
        .and_then(|field| field.try_into().ok())
        .map(u32::from_le_bytes)
        .map(u32::from)
        .ok_or_else(|| BuildError::new("UKI PE stub has no DOS PE header pointer"))?
        as usize;
    let optional = pe_offset
        .checked_add(24)
        .ok_or_else(|| BuildError::new("UKI PE stub optional header offset overflow"))?;
    if bytes.get(pe_offset..pe_offset + 4) != Some(b"PE\0\0") {
        return Err(BuildError::new("UKI stub is not a valid PE executable"));
    }
    if bytes.get(optional..optional + 2) != Some(&[0x0b, 0x02]) {
        return Err(BuildError::new("UKI stub is not a PE32+ EFI executable"));
    }
    bytes
        .get(optional + 24..optional + 32)
        .and_then(|field| field.try_into().ok())
        .map(u64::from_le_bytes)
        .ok_or_else(|| BuildError::new("UKI PE stub has no readable image base"))
}

fn align_up(value: u64, alignment: u64) -> u64 {
    value.div_ceil(alignment) * alignment
}

fn esp_image_size_mib(paths: &[&Path]) -> Result<u64, BuildError> {
    let mut payload_bytes = ESP_BUFFER_BYTES;
    for path in paths {
        let metadata = std::fs::metadata(path).map_err(|e| {
            BuildError::new(format!(
                "inspect ESP payload file {} for sizing: {e}",
                path.display()
            ))
        })?;
        if !metadata.is_file() {
            return Err(BuildError::new(format!(
                "ESP payload path {} is not a regular file",
                path.display()
            )));
        }
        payload_bytes = payload_bytes
            .checked_add(metadata.len())
            .ok_or_else(|| BuildError::new("ESP payload size overflow while sizing efiboot.img"))?;
    }

    let size_bytes = payload_bytes.max(ESP_MIN_BYTES);
    let size_mib = size_bytes.div_ceil(1024 * 1024);

    info!(
        payload_bytes,
        size_mib, "sized FAT32 EFI boot image for systemd-boot and UKI payload"
    );

    Ok(size_mib)
}

fn verify_efi_boot_path(efiboot_img: &Path, removable_boot_path: &str) -> Result<(), BuildError> {
    verify_mtools_path_exists(efiboot_img, &format!("::/EFI/BOOT/{removable_boot_path}"))?;
    verify_mtools_path_exists(efiboot_img, "::/EFI/Linux/katana.efi")?;
    Ok(())
}

fn verify_mtools_path_exists(efiboot_img: &Path, image_path: &str) -> Result<(), BuildError> {
    let output = run_output(
        Command::new("mdir")
            .arg("-i")
            .arg(efiboot_img)
            .arg(image_path),
    )?;
    if !output.status.success() {
        return Err(format_failed_command(
            format!("verify {image_path} exists inside EFI boot image"),
            &output,
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let listing = format!("{stdout}\n{stderr}");

    info!(
        efiboot_img = %efiboot_img.display(),
        image_path,
        listing = %listing,
        "verified file inside FAT EFI boot image"
    );

    Ok(())
}

fn verify_efi_boot_image_is_fat32(efiboot_img: &Path) -> Result<(), BuildError> {
    let output = run_output(
        Command::new("fsck.fat")
            .arg("-n")
            .arg("-v")
            .arg(efiboot_img),
    )?;
    if !output.status.success() {
        return Err(format_failed_command(
            "verify EFI boot image FAT type",
            &output,
        ));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let report = format!("{stdout}\n{stderr}");

    info!(
        efiboot_img = %efiboot_img.display(),
        report = %report,
        "verified EFI boot image FAT filesystem"
    );

    if !report.contains("32 bit entries") {
        return Err(BuildError::new(format!(
            "efiboot.img was not formatted as FAT32\nfsck.fat report:\n{report}"
        )));
    }

    Ok(())
}

fn verify_iso_system_area(iso_path: &Path) -> Result<(), BuildError> {
    let output = run_output(
        Command::new("xorriso")
            .arg("-indev")
            .arg(iso_path)
            .arg("-report_system_area")
            .arg("plain"),
    )?;
    if !output.status.success() {
        return Err(format_failed_command("inspect ISO system area", &output));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let report = format!("{stdout}\n{stderr}");

    info!(
        iso = %iso_path.display(),
        report = %report,
        "verified ISO system area"
    );

    if !report_has_protective_mbr(&report) || !report_contains_gpt(&report) {
        return Err(BuildError::new(format!(
            "generated ISO does not contain a protective MBR with GPT\nxorriso report:\n{report}"
        )));
    }

    if !report_has_gpt_partition_field(
        &report,
        &["GPT", "type", "GUID"],
        "2",
        "28732ac11ff8d211ba4b00a0c93ec93b",
    ) || !report_has_gpt_partition_field(
        &report,
        &["GPT", "partition", "path"],
        "2",
        "/EFI/BOOT/efiboot.img",
    ) {
        return Err(BuildError::new(format!(
            "generated ISO does not expose its El Torito EFI image as GPT EFI System Partition 2\nxorriso report:\n{report}"
        )));
    }

    Ok(())
}

fn report_has_protective_mbr(report: &str) -> bool {
    report
        .lines()
        .map(report_tokens)
        .any(|tokens| tokens.windows(2).any(|pair| pair == ["0x00", "0xee"]))
}

fn report_contains_gpt(report: &str) -> bool {
    report.lines().map(report_tokens).any(|tokens| {
        tokens
            .first()
            .is_some_and(|token| token.eq_ignore_ascii_case("GPT"))
    })
}

fn report_has_gpt_partition_field(
    report: &str,
    field: &[&str],
    partition: &str,
    expected_value: &str,
) -> bool {
    report.lines().map(report_tokens).any(|tokens| {
        let Some(colon_index) = tokens.iter().position(|token| *token == ":") else {
            return false;
        };
        if tokens[..colon_index] != *field {
            return false;
        }

        tokens
            .get(colon_index + 1)
            .is_some_and(|token| *token == partition)
            && tokens
                .get(colon_index + 2)
                .is_some_and(|token| token.eq_ignore_ascii_case(expected_value))
    })
}

fn report_tokens(line: &str) -> Vec<&str> {
    line.split_whitespace().collect()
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
