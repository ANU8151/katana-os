use std::{
    io::{self, Cursor},
    path::{Path, PathBuf},
};

use cpio::{newc::ModeFileType, NewcBuilder};
use flate2::read::GzDecoder;
use oci_distribution::{
    client::{Client, ImageLayer},
    secrets::RegistryAuth,
    Reference,
};
use tokio::process::Command;
use tracing::{info, warn};

use crate::models::{BuildImageResponse, Schematic};

const FACTORY_ASSET_DIR: &str = "build/_factory/assets";
const DEFAULT_BASE_IMAGE_REPOSITORY: &str = "ghcr.io/katana-os/base";
const GRUB_MOD_DIR: &str = "/usr/lib/grub/i386-pc";

#[derive(Debug)]
pub struct BuildError {
    pub message: String,
}

impl BuildError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

pub async fn build_image(
    id: &str,
    format: &str,
    schematic: &Schematic,
) -> Result<BuildImageResponse, BuildError> {
    let workspace = workspace_root();
    let factory_dir = workspace.join("build/_factory");
    let schematic_dir = factory_dir.join("schematics");
    let artifact_dir = workspace.join("build/dist");
    let asset_dir = workspace.join(FACTORY_ASSET_DIR);
    let work_dir = std::env::temp_dir().join(format!("katana-factory-{id}"));

    ensure_dir(&schematic_dir).await?;
    ensure_dir(&artifact_dir).await?;
    reset_dir(&work_dir).await?;

    let schematic_path = schematic_dir.join(format!("{id}.json"));
    let schematic_json = serde_json::to_vec_pretty(schematic)
        .map_err(|e| BuildError::new(format!("serialize schematic: {e}")))?;
    tokio::fs::write(&schematic_path, schematic_json)
        .await
        .map_err(|e| BuildError::new(format!("write schematic: {e}")))?;

    let resolved_asset_dir = resolve_asset_dir(schematic, &asset_dir, &work_dir).await?;

    let artifact_path = match format {
        "iso" => assemble_iso(id, schematic, &resolved_asset_dir, &work_dir, &artifact_dir).await?,
        "kernel" => {
            copy_cached_asset(
                &resolved_asset_dir,
                &artifact_dir.join(format!("katana-custom-{id}-vmlinuz")),
                &["vmlinuz", "kernel", "bzImage"],
            )
            .await?
        }
        "initramfs" | "initrd" => {
            let initrd_path = work_dir.join("katana-custom.initrd");
            assemble_initrd(schematic, &resolved_asset_dir, &initrd_path).await?;
            let output_path = artifact_dir.join(format!("katana-custom-{id}.initrd"));
            tokio::fs::copy(&initrd_path, &output_path)
                .await
                .map_err(|e| {
                    BuildError::new(format!(
                        "copy initrd {} -> {}: {e}",
                        initrd_path.display(),
                        output_path.display()
                    ))
                })?;
            output_path
        }
        other => {
            return Err(BuildError::new(format!(
                "unsupported image format {other}; supported formats: iso, kernel, initramfs"
            )));
        }
    };

    Ok(BuildImageResponse {
        id: id.to_string(),
        format: format.to_string(),
        artifact_path: artifact_path.display().to_string(),
        schematic_path: schematic_path.display().to_string(),
    })
}

async fn resolve_asset_dir(
    schematic: &Schematic,
    local_asset_dir: &Path,
    work_dir: &Path,
) -> Result<PathBuf, BuildError> {
    if std::env::var("KATANA_FACTORY_LOCAL_MODE").as_deref() == Ok("1") {
        info!(
            asset_dir = %local_asset_dir.display(),
            "KATANA_FACTORY_LOCAL_MODE=1; using local factory assets"
        );
        return Ok(local_asset_dir.to_path_buf());
    }

    match pull_oci_assets(schematic, work_dir).await {
        Ok(asset_dir) => Ok(asset_dir),
        Err(err) => {
            warn!(
                error = %err.message,
                asset_dir = %local_asset_dir.display(),
                "OCI base artifact pull failed; falling back to local factory assets"
            );
            Ok(local_asset_dir.to_path_buf())
        }
    }
}

async fn pull_oci_assets(schematic: &Schematic, work_dir: &Path) -> Result<PathBuf, BuildError> {
    let base_version = schematic.base_version.trim();
    let base_version = if base_version.is_empty() {
        "latest"
    } else {
        base_version
    };
    let image_ref = std::env::var("KATANA_FACTORY_BASE_IMAGE")
        .unwrap_or_else(|_| format!("{DEFAULT_BASE_IMAGE_REPOSITORY}:{base_version}"));
    let reference: Reference = image_ref
        .parse()
        .map_err(|e| BuildError::new(format!("parse OCI image reference {image_ref}: {e}")))?;

    let layer_dir = work_dir.join("oci-layers");
    let asset_dir = work_dir.join("oci-assets");
    reset_dir(&layer_dir).await?;
    reset_dir(&asset_dir).await?;

    info!(
        image = %image_ref,
        base_version = %base_version,
        "pulling Katana base artifacts from OCI registry"
    );

    let client = Client::default();
    let image = client
        .pull(
            &reference,
            &RegistryAuth::Anonymous,
            vec![
                "application/vnd.oci.image.layer.v1.tar",
                "application/vnd.oci.image.layer.v1.tar+gzip",
                "application/vnd.docker.image.rootfs.diff.tar.gzip",
            ],
        )
        .await
        .map_err(|e| BuildError::new(format!("pull OCI image {image_ref}: {e}")))?;

    if image.layers.is_empty() {
        return Err(BuildError::new(format!(
            "OCI image {image_ref} contained no layers"
        )));
    }

    for (idx, layer) in image.layers.iter().enumerate() {
        let suffix = if layer.media_type.ends_with("+gzip") || layer.media_type.ends_with(".gzip") {
            "tar.gz"
        } else {
            "tar"
        };
        let layer_path = layer_dir.join(format!("layer-{idx}.{suffix}"));
        tokio::fs::write(&layer_path, &layer.data)
            .await
            .map_err(|e| {
                BuildError::new(format!("write OCI layer {}: {e}", layer_path.display()))
            })?;
        extract_oci_layer(layer, &asset_dir).await?;
    }

    validate_asset_dir(&asset_dir).await?;
    info!(
        image = %image_ref,
        asset_dir = %asset_dir.display(),
        "OCI base artifacts ready"
    );
    Ok(asset_dir)
}

async fn validate_asset_dir(asset_dir: &Path) -> Result<(), BuildError> {
    find_asset(asset_dir, &["vmlinuz", "kernel", "bzImage"]).await?;
    find_asset(asset_dir, &["rootfs.squashfs"]).await?;
    find_asset(asset_dir, &["initrd", "katana.initrd", "base.initrd"]).await?;
    Ok(())
}

async fn extract_oci_layer(layer: &ImageLayer, target_dir: &Path) -> Result<(), BuildError> {
    let media_type = layer.media_type.clone();
    let data = layer.data.clone();
    let target_dir = target_dir.to_path_buf();

    tokio::task::spawn_blocking(move || {
        if media_type.ends_with("+gzip") || media_type.ends_with(".gzip") {
            let decoder = GzDecoder::new(Cursor::new(data));
            let mut archive = tar::Archive::new(decoder);
            archive.unpack(&target_dir).map_err(|e| {
                BuildError::new(format!(
                    "extract gzip OCI layer into {}: {e}",
                    target_dir.display()
                ))
            })?;
        } else if media_type.ends_with(".tar") || media_type.ends_with("v1.tar") {
            let mut archive = tar::Archive::new(Cursor::new(data));
            archive.unpack(&target_dir).map_err(|e| {
                BuildError::new(format!(
                    "extract tar OCI layer into {}: {e}",
                    target_dir.display()
                ))
            })?;
        } else {
            return Err(BuildError::new(format!(
                "unsupported OCI layer media type {media_type}"
            )));
        }
        Ok(())
    })
    .await
    .map_err(|e| BuildError::new(format!("join OCI layer extraction task: {e}")))?
}

async fn assemble_iso(
    id: &str,
    schematic: &Schematic,
    asset_dir: &Path,
    work_dir: &Path,
    artifact_dir: &Path,
) -> Result<PathBuf, BuildError> {
    let iso_root = work_dir.join("iso-root");
    let boot_dir = iso_root.join("boot");
    let grub_dir = boot_dir.join("grub");
    let loader_entries_dir = iso_root.join("loader/entries");
    let output_path = artifact_dir.join(format!("katana-custom-{id}.iso"));

    ensure_dir(&grub_dir).await?;
    ensure_dir(&loader_entries_dir).await?;

    let kernel_src = find_asset(asset_dir, &["vmlinuz", "kernel", "bzImage"]).await?;
    let rootfs_src = find_asset(asset_dir, &["rootfs.squashfs"]).await?;
    let initrd_path = work_dir.join("katana.initrd");

    tokio::fs::copy(&kernel_src, boot_dir.join("vmlinuz"))
        .await
        .map_err(|e| BuildError::new(format!("copy kernel asset: {e}")))?;
    tokio::fs::copy(&rootfs_src, boot_dir.join("rootfs.squashfs"))
        .await
        .map_err(|e| BuildError::new(format!("copy rootfs asset: {e}")))?;
    assemble_initrd(schematic, asset_dir, &initrd_path).await?;
    tokio::fs::copy(&initrd_path, boot_dir.join("katana.initrd"))
        .await
        .map_err(|e| BuildError::new(format!("copy assembled initrd: {e}")))?;

    let kernel_args = kernel_cmdline(schematic);
    write_bootloader_configs(&iso_root, &kernel_args).await?;
    copy_optional_efi_assets(asset_dir, &iso_root).await?;
    let bios_boot = prepare_bios_boot(asset_dir, &iso_root, work_dir).await?;

    let mut cmd = Command::new("xorriso");
    cmd.arg("-as")
        .arg("mkisofs")
        .arg("-iso-level")
        .arg("4")
        .arg("-r")
        .arg("-J")
        .arg("-V")
        .arg("KATANA");

    if bios_boot {
        cmd.arg("-b")
            .arg("boot/grub/bios-eltorito.img")
            .arg("-no-emul-boot")
            .arg("-boot-load-size")
            .arg("4")
            .arg("-boot-info-table");

        let hybrid_mbr = Path::new(GRUB_MOD_DIR).join("boot_hybrid.img");
        if hybrid_mbr.is_file() {
            cmd.arg("--embedded-boot").arg(hybrid_mbr);
        }
    }

    let esp_img = iso_root.join("boot/esp.img");
    if esp_img.exists() {
        cmd.arg("-eltorito-alt-boot")
            .arg("--efi-boot")
            .arg("boot/esp.img")
            .arg("-efi-boot-part")
            .arg("--efi-boot-image");
    }

    cmd.arg("-c")
        .arg("boot/boot.cat")
        .arg("-o")
        .arg(&output_path)
        .arg(&iso_root);

    let output = cmd
        .output()
        .await
        .map_err(|e| BuildError::new(format!("execute xorriso: {e}")))?;
    if !output.status.success() {
        return Err(BuildError::new(format!(
            "xorriso failed with status {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    Ok(output_path)
}

async fn prepare_bios_boot(
    asset_dir: &Path,
    iso_root: &Path,
    work_dir: &Path,
) -> Result<bool, BuildError> {
    let grub_dir = iso_root.join("boot/grub");
    let bios_img_dst = grub_dir.join("bios-eltorito.img");

    if let Some(cached_bios_img) = find_optional_asset(asset_dir, &["bios-eltorito.img"]).await? {
        tokio::fs::copy(&cached_bios_img, &bios_img_dst)
            .await
            .map_err(|e| BuildError::new(format!("copy cached BIOS El Torito image: {e}")))?;
        info!(
            source = %cached_bios_img.display(),
            "using cached GRUB BIOS El Torito image"
        );
        return Ok(true);
    }

    let grub_mod_dir = Path::new(GRUB_MOD_DIR);
    if !grub_mod_dir.is_dir() {
        warn!(
            grub_mod_dir = GRUB_MOD_DIR,
            "GRUB i386-pc module directory not found; generated ISO will not BIOS boot"
        );
        return Ok(false);
    }

    let bios_img = work_dir.join("bios-eltorito.img");
    let output = Command::new("grub-mkimage")
        .arg("-O")
        .arg("i386-pc-eltorito")
        .arg("-d")
        .arg(grub_mod_dir)
        .arg("-o")
        .arg(&bios_img)
        .arg("-p")
        .arg("/boot/grub")
        .args([
            "biosdisk",
            "iso9660",
            "linux",
            "echo",
            "search",
            "normal",
            "search_label",
        ])
        .output()
        .await;

    match output {
        Ok(output) if output.status.success() => {
            copy_dir_recursive(grub_mod_dir, &grub_dir.join("i386-pc")).await?;
            tokio::fs::copy(&bios_img, &bios_img_dst)
                .await
                .map_err(|e| {
                    BuildError::new(format!("copy generated BIOS El Torito image: {e}"))
                })?;
            info!(
                image = %bios_img.display(),
                "generated GRUB BIOS El Torito image"
            );
            Ok(true)
        }
        Ok(output) => {
            warn!(
                status = %output.status,
                stderr = %String::from_utf8_lossy(&output.stderr),
                "grub-mkimage failed; generated ISO will not BIOS boot"
            );
            Ok(false)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!("grub-mkimage not found; generated ISO will not BIOS boot");
            Ok(false)
        }
        Err(e) => Err(BuildError::new(format!("execute grub-mkimage: {e}"))),
    }
}

async fn assemble_initrd(
    schematic: &Schematic,
    asset_dir: &Path,
    output_path: &Path,
) -> Result<(), BuildError> {
    let base_initrd = find_asset(asset_dir, &["initrd", "katana.initrd", "base.initrd"]).await?;
    let base_bytes = tokio::fs::read(&base_initrd)
        .await
        .map_err(|e| BuildError::new(format!("read base initrd {}: {e}", base_initrd.display())))?;

    let Some(machine_config) = schematic.machine_config.as_deref() else {
        tokio::fs::write(output_path, &base_bytes)
            .await
            .map_err(|e| BuildError::new(format!("write base initrd: {e}")))?;
        return Ok(());
    };

    let decoded = decode_base64(machine_config)?;
    let layer = build_machine_config_cpio(&decoded)?;
    let compression = detect_initrd_compression(&base_bytes);

    match compression {
        InitrdCompression::Gzip
        | InitrdCompression::Zstd
        | InitrdCompression::Xz
        | InitrdCompression::Bzip2
        | InitrdCompression::Lz4 => {
            let mut assembled = Vec::with_capacity(layer.len() + base_bytes.len());
            assembled.extend_from_slice(&layer);
            assembled.extend_from_slice(&base_bytes);
            tokio::fs::write(output_path, assembled)
                .await
                .map_err(|e| {
                    BuildError::new(format!(
                        "write prepended machine config initrd {}: {e}",
                        output_path.display()
                    ))
                })?;
            info!(
                compression = compression.name(),
                "prepended uncompressed machine config CPIO layer before compressed base initrd"
            );
        }
        InitrdCompression::UncompressedCpio | InitrdCompression::Unknown => {
            tokio::fs::write(output_path, &base_bytes)
                .await
                .map_err(|e| BuildError::new(format!("write base initrd: {e}")))?;
            let mut initrd = tokio::fs::OpenOptions::new()
                .append(true)
                .open(output_path)
                .await
                .map_err(|e| BuildError::new(format!("open assembled initrd: {e}")))?;
            tokio::io::AsyncWriteExt::write_all(&mut initrd, &layer)
                .await
                .map_err(|e| BuildError::new(format!("append machine config initrd layer: {e}")))?;
            info!(
                compression = compression.name(),
                "appended machine config CPIO layer to uncompressed base initrd"
            );
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum InitrdCompression {
    Gzip,
    Zstd,
    Xz,
    Bzip2,
    Lz4,
    UncompressedCpio,
    Unknown,
}

impl InitrdCompression {
    fn name(self) -> &'static str {
        match self {
            Self::Gzip => "gzip",
            Self::Zstd => "zstd",
            Self::Xz => "xz",
            Self::Bzip2 => "bzip2",
            Self::Lz4 => "lz4",
            Self::UncompressedCpio => "newc",
            Self::Unknown => "unknown",
        }
    }
}

fn detect_initrd_compression(bytes: &[u8]) -> InitrdCompression {
    if bytes.starts_with(&[0x1f, 0x8b]) {
        InitrdCompression::Gzip
    } else if bytes.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
        InitrdCompression::Zstd
    } else if bytes.starts_with(&[0xfd, b'7', b'z', b'X', b'Z', 0x00]) {
        InitrdCompression::Xz
    } else if bytes.starts_with(b"BZh") {
        InitrdCompression::Bzip2
    } else if bytes.starts_with(&[0x04, 0x22, 0x4d, 0x18]) {
        InitrdCompression::Lz4
    } else if bytes.starts_with(b"070701") || bytes.starts_with(b"070702") {
        InitrdCompression::UncompressedCpio
    } else {
        InitrdCompression::Unknown
    }
}

async fn write_bootloader_configs(iso_root: &Path, kernel_args: &str) -> Result<(), BuildError> {
    let loader_conf = "default        katana.conf\ntimeout        3\neditor         yes\nauto-firmware  yes\nconsole-mode   keep\n";
    let entry_conf = format!(
        "title   Katana OS\nlinux   /boot/vmlinuz\ninitrd  /boot/katana.initrd\noptions {kernel_args}\n"
    );
    let grub_cfg = format!(
        "search --no-floppy --file --set=root /boot/katana.initrd\n\
         if serial --speed=115200 --unit=0 --word=8 --parity=no --stop=1; then\n\
         \x20   terminal_input  serial console\n\
         \x20   terminal_output serial console\n\
         fi\n\
         set default=0\n\
         set timeout=3\n\
         menuentry \"Katana OS\" {{\n\
         \x20   linux  /boot/vmlinuz {kernel_args}\n\
         \x20   initrd /boot/katana.initrd\n\
         }}\n"
    );

    tokio::fs::write(iso_root.join("loader/loader.conf"), loader_conf)
        .await
        .map_err(|e| BuildError::new(format!("write loader.conf: {e}")))?;
    tokio::fs::write(iso_root.join("loader/entries/katana.conf"), entry_conf)
        .await
        .map_err(|e| BuildError::new(format!("write systemd-boot entry: {e}")))?;
    tokio::fs::write(iso_root.join("boot/grub/grub.cfg"), grub_cfg)
        .await
        .map_err(|e| BuildError::new(format!("write grub.cfg: {e}")))?;

    Ok(())
}

async fn copy_optional_efi_assets(asset_dir: &Path, iso_root: &Path) -> Result<(), BuildError> {
    if let Some(esp_img) = find_optional_asset(asset_dir, &["esp.img"]).await? {
        ensure_dir(&iso_root.join("boot")).await?;
        tokio::fs::copy(&esp_img, iso_root.join("boot/esp.img"))
            .await
            .map_err(|e| BuildError::new(format!("copy cached ESP image: {e}")))?;
    }

    if let Some(bootx64) =
        find_optional_asset(asset_dir, &["BOOTX64.EFI", "systemd-bootx64.efi"]).await?
    {
        ensure_dir(&iso_root.join("EFI/BOOT")).await?;
        ensure_dir(&iso_root.join("EFI/systemd")).await?;
        tokio::fs::copy(&bootx64, iso_root.join("EFI/BOOT/BOOTX64.EFI"))
            .await
            .map_err(|e| BuildError::new(format!("copy BOOTX64.EFI: {e}")))?;
        tokio::fs::copy(&bootx64, iso_root.join("EFI/systemd/systemd-bootx64.efi"))
            .await
            .map_err(|e| BuildError::new(format!("copy systemd-bootx64.efi: {e}")))?;
    }

    Ok(())
}

async fn copy_cached_asset(
    asset_dir: &Path,
    output_path: &Path,
    names: &[&str],
) -> Result<PathBuf, BuildError> {
    let source_path = find_asset(asset_dir, names).await?;
    if let Some(parent) = output_path.parent() {
        ensure_dir(parent).await?;
    }
    tokio::fs::copy(&source_path, output_path)
        .await
        .map_err(|e| {
            BuildError::new(format!(
                "copy cached asset {} -> {}: {e}",
                source_path.display(),
                output_path.display()
            ))
        })?;
    Ok(output_path.to_path_buf())
}

async fn find_asset(asset_dir: &Path, names: &[&str]) -> Result<PathBuf, BuildError> {
    find_optional_asset(asset_dir, names).await?.ok_or_else(|| {
        BuildError::new(format!(
            "missing factory asset in {}: expected one of {}",
            asset_dir.display(),
            names.join(", ")
        ))
    })
}

async fn find_optional_asset(
    asset_dir: &Path,
    names: &[&str],
) -> Result<Option<PathBuf>, BuildError> {
    for name in names {
        let path = asset_dir.join(name);
        match tokio::fs::metadata(&path).await {
            Ok(metadata) if metadata.is_file() => return Ok(Some(path)),
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(BuildError::new(format!(
                    "inspect factory asset {}: {e}",
                    path.display()
                )));
            }
        }
    }

    let names = names
        .iter()
        .map(|name| name.to_string())
        .collect::<Vec<_>>();
    let asset_dir = asset_dir.to_path_buf();
    tokio::task::spawn_blocking(move || find_asset_recursive(&asset_dir, &names))
        .await
        .map_err(|e| BuildError::new(format!("join recursive asset lookup task: {e}")))?
}

fn find_asset_recursive(asset_dir: &Path, names: &[String]) -> Result<Option<PathBuf>, BuildError> {
    let mut stack = vec![asset_dir.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(BuildError::new(format!(
                    "read factory asset directory {}: {e}",
                    dir.display()
                )));
            }
        };

        for entry in entries {
            let entry = entry.map_err(|e| {
                BuildError::new(format!(
                    "read factory asset entry in {}: {e}",
                    dir.display()
                ))
            })?;
            let path = entry.path();
            let file_type = entry.file_type().map_err(|e| {
                BuildError::new(format!("inspect factory asset {}: {e}", path.display()))
            })?;

            if file_type.is_dir() {
                stack.push(path);
                continue;
            }

            if file_type.is_file() {
                let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                if names.iter().any(|name| name == file_name) {
                    return Ok(Some(path));
                }
            }
        }
    }

    Ok(None)
}

fn kernel_cmdline(schematic: &Schematic) -> String {
    let mut args = vec![
        "earlycon=uart8250,io,0x3f8,115200".to_string(),
        "console=tty1".to_string(),
        "console=ttyS0,115200".to_string(),
        "loglevel=7".to_string(),
        "nokaslr".to_string(),
        "init=/usr/local/bin/katana-loader".to_string(),
        "KATANA_CGROUP_DIR=/sys/fs/cgroup/katana".to_string(),
        "panic=10".to_string(),
    ];
    args.extend(schematic.customization.kernel_args.iter().cloned());
    args.join(" ")
}

fn build_machine_config_cpio(config: &[u8]) -> Result<Vec<u8>, BuildError> {
    let output = Vec::new();

    let directory = NewcBuilder::new("etc-katana")
        .ino(1)
        .uid(0)
        .gid(0)
        .mode(0o755)
        .set_mode_file_type(ModeFileType::Directory);
    let writer = directory.write(output, 0);
    let output = writer
        .finish()
        .map_err(|e| BuildError::new(format!("finish cpio directory entry: {e}")))?;

    let mut input = Cursor::new(config);
    let file = NewcBuilder::new("etc-katana/config.yaml")
        .ino(2)
        .uid(0)
        .gid(0)
        .mode(0o100644);
    let mut writer = file.write(output, config.len() as u32);
    io::copy(&mut input, &mut writer)
        .map_err(|e| BuildError::new(format!("write machine config cpio entry: {e}")))?;
    let output = writer
        .finish()
        .map_err(|e| BuildError::new(format!("finish machine config cpio entry: {e}")))?;

    cpio::newc::trailer(output).map_err(|e| BuildError::new(format!("write cpio trailer: {e}")))
}

fn decode_base64(input: &str) -> Result<Vec<u8>, BuildError> {
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let mut chunk = [0u8; 4];
    let mut chunk_len = 0usize;

    for byte in input.bytes().filter(|b| !b.is_ascii_whitespace()) {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => 64,
            _ => return Err(BuildError::new("machine_config is not valid base64")),
        };

        chunk[chunk_len] = value;
        chunk_len += 1;
        if chunk_len == 4 {
            decode_base64_chunk(&chunk, &mut out)?;
            chunk_len = 0;
        }
    }

    if chunk_len != 0 {
        return Err(BuildError::new("machine_config base64 has invalid padding"));
    }

    Ok(out)
}

fn decode_base64_chunk(chunk: &[u8; 4], out: &mut Vec<u8>) -> Result<(), BuildError> {
    if chunk[0] == 64 || chunk[1] == 64 {
        return Err(BuildError::new("machine_config base64 has invalid padding"));
    }

    let triple = ((chunk[0] as u32) << 18)
        | ((chunk[1] as u32) << 12)
        | (if chunk[2] == 64 {
            0
        } else {
            (chunk[2] as u32) << 6
        })
        | (if chunk[3] == 64 { 0 } else { chunk[3] as u32 });

    out.push(((triple >> 16) & 0xff) as u8);
    if chunk[2] != 64 {
        out.push(((triple >> 8) & 0xff) as u8);
    }
    if chunk[3] != 64 {
        out.push((triple & 0xff) as u8);
    }

    Ok(())
}

async fn ensure_dir(path: &Path) -> Result<(), BuildError> {
    tokio::fs::create_dir_all(path)
        .await
        .map_err(|e| BuildError::new(format!("create directory {}: {e}", path.display())))
}

async fn reset_dir(path: &Path) -> Result<(), BuildError> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(BuildError::new(format!(
                "remove stale build directory {}: {e}",
                path.display()
            )));
        }
    }
    ensure_dir(path).await
}

async fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<(), BuildError> {
    let source = source.to_path_buf();
    let destination = destination.to_path_buf();

    tokio::task::spawn_blocking(move || {
        if destination.exists() {
            std::fs::remove_dir_all(&destination).map_err(|e| {
                BuildError::new(format!(
                    "remove stale directory {}: {e}",
                    destination.display()
                ))
            })?;
        }
        std::fs::create_dir_all(&destination).map_err(|e| {
            BuildError::new(format!("create directory {}: {e}", destination.display()))
        })?;

        let mut stack = vec![(source.clone(), destination.clone())];
        while let Some((src_dir, dst_dir)) = stack.pop() {
            for entry in std::fs::read_dir(&src_dir).map_err(|e| {
                BuildError::new(format!("read directory {}: {e}", src_dir.display()))
            })? {
                let entry = entry.map_err(|e| {
                    BuildError::new(format!(
                        "read directory entry in {}: {e}",
                        src_dir.display()
                    ))
                })?;
                let src_path = entry.path();
                let dst_path = dst_dir.join(entry.file_name());
                let file_type = entry.file_type().map_err(|e| {
                    BuildError::new(format!(
                        "inspect directory entry {}: {e}",
                        src_path.display()
                    ))
                })?;

                if file_type.is_dir() {
                    std::fs::create_dir_all(&dst_path).map_err(|e| {
                        BuildError::new(format!("create directory {}: {e}", dst_path.display()))
                    })?;
                    stack.push((src_path, dst_path));
                } else if file_type.is_file() {
                    std::fs::copy(&src_path, &dst_path).map_err(|e| {
                        BuildError::new(format!(
                            "copy {} -> {}: {e}",
                            src_path.display(),
                            dst_path.display()
                        ))
                    })?;
                }
            }
        }

        Ok(())
    })
    .await
    .map_err(|e| BuildError::new(format!("join recursive directory copy task: {e}")))?
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("katana-factory lives under crates/")
        .to_path_buf()
}
