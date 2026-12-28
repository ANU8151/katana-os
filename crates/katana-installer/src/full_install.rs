use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};

use anyhow::{ensure, Context};
use gpt::disk::LogicalBlockSize;
use katana_common::boot_meta::{write_boot_meta, BootMetaRecord};
use katana_common::machine_config::{self, MachineConfig};

use super::*;

const DISK_INITRD: &str = "/usr/lib/katana/kernel/initrd";
const OFFLINE_PAYLOAD: &str = "/run/katana/offline-media/installer";
const WIPEFS: &str = "/usr/sbin/wipefs";
const STATE_MOUNT: &str = "/var/lib/katana";

pub fn run_full_install(
    disk: &str,
    config_yaml: &str,
    extra_kernel_args: &[String],
    payload_dir: &Path,
) -> anyhow::Result<()> {
    let config = machine_config::parse_machine_config(config_yaml)
        .with_context(|| format!("parse MachineConfig for {disk}"))?;
    let install = config
        .machine
        .install
        .as_ref()
        .context("machine.install is required")?;
    ensure!(
        install.disk == disk,
        "installer target does not match MachineConfig"
    );
    let key = install
        .image_public_key
        .as_deref()
        .context("installer signing key is required")?;
    let manifest = installer_artifact::verify_payload_dir(payload_dir, key).with_context(|| {
        format!(
            "verify installer payload at {} for {disk}",
            payload_dir.display()
        )
    })?;
    installer_artifact::verify_manifest_matches_machine_config(
        &manifest,
        &config,
        install.image.as_deref(),
    )
    .with_context(|| {
        format!(
            "match installer payload at {} to MachineConfig for {disk}",
            payload_dir.display()
        )
    })?;
    install_verified(
        disk,
        payload_dir,
        &manifest,
        config_yaml,
        extra_kernel_args,
        None,
        true,
        config.machine.security.ca.is_some(),
        || Ok(()),
    )
}

/// Install the running, verified live release using its boot-bound installer bundle.
pub fn run_declarative_install(
    disk: &str,
    mut config: MachineConfig,
    provisioning_yaml: &str,
    wipe: bool,
    validate_target: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let payload_dir = Path::new(OFFLINE_PAYLOAD);
    let cmdline =
        fs::read_to_string("/proc/cmdline").context("read /proc/cmdline for live installer")?;
    let boot_arg = |key: &str| {
        cmdline
            .split_whitespace()
            .filter_map(|arg| arg.split_once('='))
            .find_map(|(name, value)| (name == key).then_some(value))
    };
    let key = boot_arg("katana.installer_key")
        .context("missing katana.installer_key in /proc/cmdline")?;
    let manifest = installer_artifact::verify_payload_dir(payload_dir, key).with_context(|| {
        format!("verify boot-bound installer payload at {OFFLINE_PAYLOAD} for {disk}")
    })?;
    ensure!(
        boot_arg("katana.verity_root")
            .is_some_and(|root| root.eq_ignore_ascii_case(&manifest.verity_params.root_hash)),
        "installer payload at {OFFLINE_PAYLOAD} does not match katana.verity_root in /proc/cmdline"
    );
    let install = config
        .machine
        .install
        .as_mut()
        .context("machine.install is required")?;
    ensure!(
        install.disk == disk,
        "installer target does not match MachineConfig"
    );
    install.image_public_key = Some(key.into());
    install.schematic_id = Some(manifest.schematic_id.clone());
    installer_artifact::verify_manifest_matches_machine_config(&manifest, &config, None)
        .with_context(|| {
            format!("match installer payload at {OFFLINE_PAYLOAD} to MachineConfig for {disk}")
        })?;
    machine_config::validate(&config)
        .with_context(|| format!("validate installed MachineConfig for {disk}"))?;
    let config_yaml = serde_yaml::to_string(&config)
        .with_context(|| format!("serialize installed MachineConfig for {disk}"))?;
    install_verified(
        disk,
        payload_dir,
        &manifest,
        &config_yaml,
        &[],
        Some(provisioning_yaml),
        wipe,
        true,
        validate_target,
    )
}

#[allow(clippy::too_many_arguments)]
fn install_verified(
    disk: &str,
    payload_dir: &Path,
    manifest: &installer_artifact::InstallerManifest,
    config_yaml: &str,
    extra_kernel_args: &[String],
    provisioning_yaml: Option<&str>,
    wipe: bool,
    configured: bool,
    validate_target: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let _printk = PrintkGuard::suppress();
    preflight_source_artifacts(payload_dir)?;
    pe_image_base(&payload_file(
        payload_dir,
        installer_artifact::UKI_STUB_FILE,
    ))?;
    require_formatter(SRC_OBJCOPY)?;
    let installed_initrd = provisioning_yaml.map(|_| DISK_INITRD);
    if let Some(initrd) = installed_initrd {
        let metadata = fs::metadata(initrd)
            .with_context(|| format!("inspect embedded disk initrd {initrd}"))?;
        ensure!(
            metadata.is_file() && metadata.len() > 0,
            "embedded disk initrd {initrd} must be a nonempty file"
        );
    }
    let layout = DiskLayout::for_payload(manifest.rootfs.size, manifest.verity.size);
    let sys = Path::new("/sys/block").join(disk.trim_start_matches("/dev/"));
    let sectors = read_sysfs_u64(&sys.join("size"))?;
    let block_size_path = sys.join("queue/logical_block_size");
    let block_size =
        LogicalBlockSize::try_from(read_sysfs_u64(&block_size_path)?).with_context(|| {
            format!(
                "interpret logical block size from {} for {disk}",
                block_size_path.display()
            )
        })?;
    ensure!(
        sectors.saturating_mul(512) >= layout.minimum_disk_bytes(),
        "{disk} is too small for the installer payload"
    );

    let dev = |partition| partition_dev(disk, partition);
    let (esp, root, hash, meta, state, ephemeral) =
        (dev(1), dev(2), dev(3), dev(6), dev(7), dev(8));
    let existing = if wipe {
        None
    } else {
        read_katana_gpt(disk, layout, block_size)?
    };
    let fresh_layout = existing.is_none();
    let access =
        state::StateAccess::for_install().context("authorize STATE before disk changes")?;
    let state_args = state::check_payload(&access, payload_dir, extra_kernel_args)?;
    let mounted_state = !fresh_layout && mounted_at(access.mounted_device(&state), STATE_MOUNT)?;
    if mounted_state && access.mounted_device(&state) != state {
        let mapper = fs::canonicalize(access.mounted_device(&state))?;
        let name = mapper
            .file_name()
            .context("STATE mapper lacks a device name")?;
        let slaves = Path::new("/sys/class/block").join(name).join("slaves");
        let raw = fs::canonicalize(&state)?;
        ensure!(
            slaves
                .join(raw.file_name().context("STATE lacks a device name")?)
                .is_dir(),
            "active STATE mapping belongs to a different target"
        );
    }
    verify_verity(
        &payload_file(payload_dir, installer_artifact::ROOTFS_FILE),
        &payload_file(payload_dir, installer_artifact::VERITY_FILE),
        &manifest.verity_params,
    )?;
    for dir in [MNT_EFI, MNT_STATE_CFG, UKI_STAGING_DIR] {
        prepare_install_dir(dir)?;
    }
    for (source, target) in [(&esp, MNT_EFI), (&state, MNT_STATE_CFG)] {
        ensure!(
            mount_options_for(target)?.is_none(),
            "installer mountpoint {target} is already occupied while preparing {source}"
        );
    }
    validate_target()
        .with_context(|| format!("revalidate install target {disk} before writing"))?;

    let state_device = if fresh_layout {
        require_idle(disk)?;
        require_formatter("/usr/sbin/mkfs.ext4")?;
        if !Path::new("/usr/sbin/mkfs.fat")
            .try_exists()
            .context("check installer tool /usr/sbin/mkfs.fat")?
        {
            require_formatter("/usr/sbin/mkdosfs")?;
        } else {
            require_formatter("/usr/sbin/mkfs.fat")?;
        }
        if provisioning_yaml.is_some() {
            clear_signatures(disk, &sys)?;
        }
        partition_disk(disk, layout, sectors, block_size)?;
        Some(format_partitions(disk, &access)?)
    } else {
        for target in [&esp, &root, &hash, &meta] {
            require_idle(target)?;
        }
        if !mounted_state {
            require_idle(&state)?;
        }
        // Refuse to reformat any filesystem on a retained layout. Check
        // both filesystems used by the install before overwriting slot A.
        MountGuard::mount(&esp, MNT_EFI, "vfat")?.sync_and_release()?;
        let retained = if mounted_state {
            None
        } else {
            let opened = access.open(&state, false)?;
            MountGuard::mount(&opened.path, MNT_STATE_CFG, "ext4")?.sync_and_release()?;
            Some(opened)
        };
        info!("installer: retaining existing Katana GPT and state on {disk}");
        retained
    };

    install_squashfs(payload_dir, &root, &hash, layout.root_bytes())?;
    verify_verity(&root, &hash, &manifest.verity_params)?;
    info!("installer: dm-verity readback verified on {root} and {hash}");
    install_efi(
        payload_dir,
        EfiInstallDevices {
            esp_dev: &esp,
            slot_a: (&root, &hash),
            slot_b: (&dev(4), &dev(5)),
            state_dev: &state,
            ephemeral_dev: &ephemeral,
        },
        &manifest.verity_params,
        extra_kernel_args,
        state_args,
        installed_initrd,
        fresh_layout,
    )?;
    let record = BootMetaRecord {
        schematic_id: Some(manifest.schematic_id.clone()),
        installed_version: Some(manifest.version.clone()),
        architecture: Some(manifest.architecture.clone()),
        platform: Some(manifest.platform.clone()),
        rootfs_sha256: Some(manifest.rootfs.sha256.clone()),
        verity_root_hash: Some(manifest.verity_params.root_hash.clone()),
        ..Default::default()
    };
    write_boot_meta(&meta, &record)
        .with_context(|| format!("persist install metadata on {meta}"))?;
    save_config_to_state(
        state_device
            .as_ref()
            .map_or(state.as_str(), |d| d.path.as_str()),
        mounted_state,
        config_yaml,
        provisioning_yaml,
        configured,
    )
    .with_context(|| format!("persist machine configuration on {state}"))?;
    if provisioning_yaml.is_some() {
        let result = gpt::GptConfig::new()
            .logical_block_size(block_size)
            .open(disk)
            .with_context(|| format!("read installed GPT on {disk} for UEFI registration"))
            .and_then(|table| {
                let partition = table
                    .partitions()
                    .get(&1)
                    .with_context(|| format!("ESP {esp} missing from installed GPT on {disk}"))?;
                super::efi_boot_entry::register(partition)
                    .with_context(|| format!("register {esp} on {disk} in firmware"))
            });
        if let Err(error) = result {
            warn!("installer: could not register UEFI boot entry: {error:#}");
        }
    }
    nix::unistd::sync();
    info!("installer: installation complete on {disk}");
    Ok(())
}

fn mounted_at(device: &str, target: &str) -> anyhow::Result<bool> {
    if mount_options_for(target)?.is_none() {
        return Ok(false);
    }
    let target_id = fs::metadata(target)
        .with_context(|| format!("inspect existing mount {target}"))?
        .dev();
    let device_id = fs::metadata(device)
        .with_context(|| format!("inspect existing STATE device {device}"))?
        .rdev();
    Ok(target_id == device_id)
}

fn require_idle(device: &str) -> anyhow::Result<()> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_EXCL)
        .open(device)
        .with_context(|| format!("open idle block device {device}"))?;
    ensure!(
        file.metadata()
            .with_context(|| format!("stat idle block device {device}"))?
            .file_type()
            .is_block_device(),
        "{device} is not a block device"
    );
    Ok(())
}

fn require_formatter(path: &str) -> anyhow::Result<()> {
    let meta = fs::metadata(path).with_context(|| format!("find installer tool {path}"))?;
    ensure!(
        meta.is_file() && meta.permissions().mode() & 0o111 != 0,
        "installer tool {path} is not executable"
    );
    Ok(())
}

fn existing_partitions(sys: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut partitions = Vec::new();
    for entry in
        fs::read_dir(sys).with_context(|| format!("list partitions in {}", sys.display()))?
    {
        let entry = entry.with_context(|| format!("read sysfs disk entry in {}", sys.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspect sysfs disk entry {}", path.display()))?;
        // A whole-disk sysfs directory also contains files such as uevent.
        // Probing uevent/partition would fail with ENOTDIR.
        if !file_type.is_dir() {
            continue;
        }
        let attribute = path.join("partition");
        if attribute
            .try_exists()
            .with_context(|| format!("check partition attribute {}", attribute.display()))?
        {
            partitions.push(Path::new("/dev").join(entry.file_name()));
        }
    }
    Ok(partitions)
}

fn clear_signatures(disk: &str, sys: &Path) -> anyhow::Result<()> {
    let mut devices = existing_partitions(sys)?;
    devices.push(PathBuf::from(disk));
    for device in devices {
        let output = Command::new(WIPEFS)
            .args(["--all", "--force"])
            .arg("--")
            .arg(&device)
            .output()
            .with_context(|| {
                format!(
                    "execute {WIPEFS} to clear partition signatures on {}",
                    device.display()
                )
            })?;
        ensure!(
            output.status.success(),
            "{WIPEFS} failed on {}: {}",
            device.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn read_katana_gpt(
    disk: &str,
    layout: DiskLayout,
    block_size: LogicalBlockSize,
) -> anyhow::Result<Option<GptDisk>> {
    let file =
        fs::File::open(disk).with_context(|| format!("open {disk} to inspect existing GPT"))?;
    let table = match gpt::GptConfig::new()
        .logical_block_size(block_size)
        .open_from_device(file)
    {
        Ok(table) => table,
        Err(gpt::GptError::Io(error)) => {
            return Err(error).with_context(|| format!("read existing GPT from {disk}"))
        }
        Err(_) => return Ok(None),
    };
    if table.partitions().len() != 8 {
        return Ok(None);
    }
    let spec = partition_spec(layout);
    let mut end = None;
    for (index, (name, kind, _)) in spec.iter().enumerate() {
        let Some(part) = table.partitions().get(&(index as u32 + 1)) else {
            return Ok(None);
        };
        if part.name != *name
            || part.part_type_guid.guid != kind.guid
            || part.last_lba < part.first_lba
            || end.is_some_and(|last| last >= part.first_lba)
        {
            return Ok(None);
        }
        end = Some(part.last_lba);
    }
    for (part, (name, _, minimum)) in table.partitions().values().zip(spec) {
        let capacity = part
            .bytes_len(block_size)
            .with_context(|| format!("read {name} capacity from GPT on {disk}"))?;
        ensure!(capacity >= minimum, "{disk} has an existing Katana layout but {name} is too small; explicit wipe is required to resize it");
    }
    Ok(Some(table))
}

fn verify_verity(
    data: &str,
    hash: &str,
    params: &installer_artifact::VerityDescriptor,
) -> anyhow::Result<()> {
    let veritysetup = "/usr/sbin/veritysetup";
    let offset = params
        .hash_start
        .checked_mul(4096)
        .with_context(|| format!("verity hash offset overflow for {hash}"))?;
    let output = Command::new(veritysetup)
        .args([
            "verify",
            "--no-superblock",
            "--hash=sha256",
            "--data-block-size=4096",
            "--hash-block-size=4096",
        ])
        .arg(format!("--hash-offset={offset}"))
        .arg(format!("--data-blocks={}", params.data_blocks))
        .arg(format!("--salt={}", params.salt))
        .args([data, hash, &params.root_hash])
        .output()
        .with_context(|| format!("execute {veritysetup} to verify {data} with tree {hash}"))?;
    ensure!(
        output.status.success(),
        "{veritysetup} failed to verify {data} with tree {hash}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

fn save_config_to_state(
    state: &str,
    mounted: bool,
    config_yaml: &str,
    provisioning_yaml: Option<&str>,
    configured: bool,
) -> anyhow::Result<()> {
    let (root, guard) = if mounted {
        (Path::new(STATE_MOUNT), None)
    } else {
        (
            Path::new(MNT_STATE_CFG),
            Some(MountGuard::mount(state, MNT_STATE_CFG, "ext4")?),
        )
    };
    let etc = root.join("etc-katana");
    match fs::create_dir(&etc) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            ensure!(
                fs::symlink_metadata(&etc)
                    .with_context(|| format!("inspect STATE directory {}", etc.display()))?
                    .is_dir(),
                "STATE path {} on {state} is not a real directory",
                etc.display()
            );
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("create STATE directory {} on {state}", etc.display()))
        }
    }
    fs::set_permissions(&etc, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("set permissions on STATE directory {}", etc.display()))?;
    write_private(&etc.join("config.yaml"), config_yaml.as_bytes())?;
    if let Some(yaml) = provisioning_yaml {
        write_private(&root.join("machine.yaml"), yaml.as_bytes())?;
    }
    if configured {
        write_private(&root.join("node-configured"), b"1")?;
    }
    for path in [etc.as_path(), root] {
        fs::File::open(path)
            .and_then(|file| file.sync_all())
            .with_context(|| format!("sync STATE directory {} on {state}", path.display()))?;
    }
    if let Some(guard) = guard {
        guard.sync_and_release()?;
    }
    info!("installer: configuration persisted to KATANA_STATE on {state}");
    Ok(())
}

fn write_private(path: &Path, data: &[u8]) -> anyhow::Result<()> {
    let tmp = path.with_extension("install-tmp");
    let file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| {
            format!(
                "create STATE staging file {} for {}",
                tmp.display(),
                path.display()
            )
        })?;
    let result = (|| {
        (&file)
            .write_all(data)
            .with_context(|| format!("write STATE staging file {}", tmp.display()))?;
        file.sync_all()
            .with_context(|| format!("sync STATE staging file {}", tmp.display()))?;
        fs::rename(&tmp, path).with_context(|| {
            format!(
                "rename STATE staging file {} to {}",
                tmp.display(),
                path.display()
            )
        })?;
        Ok(())
    })();
    if result.is_err() {
        if let Err(err) = fs::remove_file(&tmp) {
            warn!(
                "installer: remove STATE staging file {}: {err}",
                tmp.display()
            );
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partition_scan_skips_sysfs_files_and_nonpartition_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let disk = tmp.path().join("vda");
        fs::create_dir_all(disk.join("vda1")).unwrap();
        fs::create_dir(disk.join("queue")).unwrap();
        fs::write(disk.join("uevent"), "DEVTYPE=disk\n").unwrap();
        fs::write(disk.join("size"), "41943040\n").unwrap();
        fs::write(disk.join("vda1/partition"), "1\n").unwrap();
        std::os::unix::fs::symlink(disk.join("vda1"), disk.join("device")).unwrap();

        assert_eq!(
            disk.join("uevent/partition")
                .try_exists()
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotADirectory
        );
        assert_eq!(
            existing_partitions(&disk).unwrap(),
            [PathBuf::from("/dev/vda1")]
        );
    }

    #[test]
    fn recognizes_aligned_katana_gpt_on_both_logical_sector_sizes() {
        let layout = DiskLayout::for_payload(12 * MIB, 2 * MIB);
        for block_size in [LogicalBlockSize::Lb512, LogicalBlockSize::Lb4096] {
            let image = tempfile::NamedTempFile::new().unwrap();
            image.as_file().set_len(2 * 1024 * MIB).unwrap();
            let name = image.path().to_str().unwrap();
            assert!(read_katana_gpt(name, layout, block_size).unwrap().is_none());

            let mut table = gpt::GptConfig::new()
                .writable(true)
                .logical_block_size(block_size)
                .create_from_device(image.reopen().unwrap(), None)
                .unwrap();
            add_katana_partitions(&mut table, layout, block_size).unwrap();
            table.write().unwrap().sync_all().unwrap();

            let table = read_katana_gpt(name, layout, block_size).unwrap().unwrap();
            let specs = partition_spec(layout);
            for (part, (expected_label, expected_type, minimum)) in
                table.partitions().values().zip(specs)
            {
                assert_eq!(part.name, expected_label);
                assert_eq!(part.part_type_guid.guid, expected_type.guid);
                assert!(part.bytes_len(block_size).unwrap() >= minimum);
                assert_eq!(part.first_lba * block_size.as_u64() % MIB, 0);
            }
            let larger = DiskLayout::for_payload(20 * MIB, 2 * MIB);
            assert!(read_katana_gpt(name, larger, block_size).is_err());
        }
    }
}
