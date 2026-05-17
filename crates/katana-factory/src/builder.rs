use std::path::{Path, PathBuf};

use tokio::process::Command;

use crate::models::{BuildImageResponse, Schematic};

const FACTORY_ASSET_DIR: &str = "build/_factory/assets";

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

    let artifact_path = match format {
        "iso" => assemble_iso(id, schematic, &asset_dir, &work_dir, &artifact_dir).await?,
        "kernel" => {
            copy_cached_asset(
                &asset_dir,
                &artifact_dir.join(format!("katana-custom-{id}-vmlinuz")),
                &["vmlinuz", "kernel", "bzImage"],
            )
            .await?
        }
        "initramfs" | "initrd" => {
            let initrd_path = work_dir.join("katana-custom.initrd");
            assemble_initrd(schematic, &asset_dir, &initrd_path).await?;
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

    let mut cmd = Command::new("xorriso");
    cmd.arg("-as")
        .arg("mkisofs")
        .arg("-iso-level")
        .arg("4")
        .arg("-r")
        .arg("-J")
        .arg("-V")
        .arg("KATANA")
        .arg("-c")
        .arg("boot/boot.cat");

    let esp_img = iso_root.join("boot/esp.img");
    if esp_img.exists() {
        cmd.arg("-eltorito-alt-boot")
            .arg("--efi-boot")
            .arg("boot/esp.img")
            .arg("-efi-boot-part")
            .arg("--efi-boot-image");
    }

    cmd.arg("-o").arg(&output_path).arg(&iso_root);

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

async fn assemble_initrd(
    schematic: &Schematic,
    asset_dir: &Path,
    output_path: &Path,
) -> Result<(), BuildError> {
    let base_initrd = find_asset(asset_dir, &["initrd", "katana.initrd", "base.initrd"]).await?;
    tokio::fs::copy(&base_initrd, output_path)
        .await
        .map_err(|e| BuildError::new(format!("copy base initrd: {e}")))?;

    if let Some(machine_config) = schematic.machine_config.as_deref() {
        let decoded = decode_base64(machine_config)?;
        let layer = build_machine_config_cpio(&decoded);
        let mut initrd = tokio::fs::OpenOptions::new()
            .append(true)
            .open(output_path)
            .await
            .map_err(|e| BuildError::new(format!("open assembled initrd: {e}")))?;
        tokio::io::AsyncWriteExt::write_all(&mut initrd, &layer)
            .await
            .map_err(|e| BuildError::new(format!("append machine config initrd layer: {e}")))?;
    }

    Ok(())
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

fn build_machine_config_cpio(config: &[u8]) -> Vec<u8> {
    let mut archive = Vec::new();
    append_newc_entry(&mut archive, "etc-katana", 0o040755, &[]);
    append_newc_entry(&mut archive, "etc-katana/config.yaml", 0o100644, config);
    append_newc_entry(&mut archive, "TRAILER!!!", 0, &[]);
    pad_to_4(&mut archive);
    archive
}

fn append_newc_entry(archive: &mut Vec<u8>, name: &str, mode: u32, data: &[u8]) {
    let namesize = name.len() + 1;
    let filesize = data.len();
    let header = format!(
        "070701{ino:08x}{mode:08x}{uid:08x}{gid:08x}{nlink:08x}{mtime:08x}{filesize:08x}{devmajor:08x}{devminor:08x}{rdevmajor:08x}{rdevminor:08x}{namesize:08x}{check:08x}",
        ino = 1,
        mode = mode,
        uid = 0,
        gid = 0,
        nlink = 1,
        mtime = 0,
        filesize = filesize,
        devmajor = 0,
        devminor = 0,
        rdevmajor = 0,
        rdevminor = 0,
        namesize = namesize,
        check = 0,
    );
    archive.extend_from_slice(header.as_bytes());
    archive.extend_from_slice(name.as_bytes());
    archive.push(0);
    pad_to_4(archive);
    archive.extend_from_slice(data);
    pad_to_4(archive);
}

fn pad_to_4(bytes: &mut Vec<u8>) {
    while bytes.len() % 4 != 0 {
        bytes.push(0);
    }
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

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("katana-factory lives under crates/")
        .to_path_buf()
}
