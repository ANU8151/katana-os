//! Initial provisioning configuration and the API-to-PID-1 handoff.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use nix::sys::stat::{major, minor};
use serde::{Deserialize, Serialize};

pub use katana_common::machine_config::ConfigError;

pub const INSTALL_PENDING_PATH: &str = "/run/katana/install-pending.json";
pub const INSTALL_IN_PROGRESS_PATH: &str = "/run/katana/install-in-progress.json";
const MIN_INSTALL_SECTORS: u64 = 33_554_432;

pub use katana_common::machine_config::provisioning::{
    Cluster, Install, Machine, MachineRole, Network,
};

/// The shared provisioning schema with validation against this node.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(transparent)]
pub struct MachineConfig(pub katana_common::machine_config::provisioning::MachineConfig);

impl std::ops::Deref for MachineConfig {
    type Target = katana_common::machine_config::provisioning::MachineConfig;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PendingInstall {
    pub config: MachineConfig,
    pub apply_mode: String,
    pub requested_at_unix_secs: u64,
}

pub fn install_queued() -> io::Result<bool> {
    // The controller moves pending to in-progress in a single rename.
    Ok(Path::new(INSTALL_PENDING_PATH).try_exists()?
        || Path::new(INSTALL_IN_PROGRESS_PATH).try_exists()?)
}

pub struct InstallDisk {
    pub sectors: u64,
    pub model: Option<String>,
}

impl MachineConfig {
    /// Validate the configuration against the target node's block devices.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.inspect_install_disk().map(|_| ())
    }

    pub fn inspect_install_disk(&self) -> Result<InstallDisk, ConfigError> {
        self.validate_schema()?;
        let disk = &self.machine.install.disk;
        let metadata = fs::metadata(disk)
            .map_err(|err| ConfigError::Validation(format!("cannot inspect {disk}: {err}")))?;
        if !metadata.file_type().is_block_device() {
            return Err(ConfigError::Validation(format!(
                "{disk} is not a block device"
            )));
        }
        let dev_id = format!("{}:{}", major(metadata.rdev()), minor(metadata.rdev()));
        let mountinfo = read_install_attribute(Path::new("/proc/self/mountinfo"))?;
        self.check_install_disk(Path::new("/sys"), &dev_id, &mountinfo)
    }

    fn check_install_disk(
        &self,
        sys: &Path,
        dev_id: &str,
        mountinfo: &str,
    ) -> Result<InstallDisk, ConfigError> {
        let disk = &self.machine.install.disk;
        let block = sys.join("block").join(self.disk_name()?);
        let target = fs::canonicalize(&block).map_err(|err| {
            ConfigError::Validation(format!(
                "{disk} must be a whole block device in /sys/block ({}): {err}",
                block.display()
            ))
        })?;
        if read_install_attribute(&target.join("dev"))?.trim() != dev_id {
            return Err(ConfigError::Validation(format!(
                "{disk} does not match its kernel block device"
            )));
        }
        let mut target_devices = HashSet::new();
        collect_disks(target.clone(), &mut target_devices)?;
        let mut boot_devices = HashSet::new();
        for dev_id in boot_mount_devices(mountinfo) {
            let path = sys.join("dev/block").join(dev_id);
            match fs::canonicalize(&path) {
                Ok(device) => collect_disks(device, &mut boot_devices)?,
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(
                        install_path_error("resolve mounted block device", &path, err).into(),
                    )
                }
            }
        }
        if !boot_devices.is_disjoint(&target_devices) {
            return Err(ConfigError::Validation(format!(
                "{disk} backs the active boot medium"
            )));
        }
        let size_path = target.join("size");
        let sectors: u64 = read_install_attribute(&size_path)?
            .trim()
            .parse()
            .map_err(|_| {
                ConfigError::Validation(format!(
                    "invalid sector count for {disk} at {}",
                    size_path.display()
                ))
            })?;
        if sectors < MIN_INSTALL_SECTORS {
            return Err(ConfigError::Validation(format!(
                "{disk} has {sectors} sectors; at least {MIN_INSTALL_SECTORS} are required (16 GiB)"
            )));
        }
        let model = fs::read_to_string(target.join("device/model"))
            .ok()
            .map(|model| model.trim().to_owned())
            .filter(|model| !model.is_empty());
        Ok(InstallDisk { sectors, model })
    }
}

fn install_path_error(operation: &str, path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!("{operation} {}: {error}", path.display()),
    )
}

fn read_install_attribute(path: &Path) -> io::Result<String> {
    fs::read_to_string(path).map_err(|err| install_path_error("read", path, err))
}

fn boot_mount_devices(mountinfo: &str) -> impl Iterator<Item = &str> {
    mountinfo.lines().filter_map(|line| {
        let (mount, filesystem) = line.split_once(" - ")?;
        let mut fields = mount.split_whitespace().skip(2);
        let device = fields.next()?;
        let mountpoint = Path::new(fields.nth(1)?);
        let filesystem = filesystem.split_whitespace().next()?;
        (mountpoint == Path::new("/")
            || mountpoint.starts_with("/run/katana")
            || filesystem == "iso9660")
            .then_some(device)
    })
}

fn collect_disks(device: PathBuf, disks: &mut HashSet<PathBuf>) -> io::Result<()> {
    if !disks.insert(device.clone()) {
        return Ok(());
    }
    // The canonical sysfs path for a partition is a child of its whole disk.
    let attribute = device.join("partition");
    if attribute
        .try_exists()
        .map_err(|err| install_path_error("check partition attribute", &attribute, err))?
    {
        if let Some(parent) = device.parent() {
            collect_disks(parent.to_path_buf(), disks)?;
        }
    } else {
        let slaves = device.join("slaves");
        for slave in fs::read_dir(&slaves)
            .map_err(|err| install_path_error("list backing devices in", &slaves, err))?
        {
            let link = slave
                .map_err(|err| install_path_error("read backing device entry in", &slaves, err))?
                .path();
            let backing = fs::canonicalize(&link)
                .map_err(|err| install_path_error("resolve backing device", &link, err))?;
            collect_disks(backing, disks)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    const VALID: &str = "version: v1alpha1
machine:
  type: controlplane
  install:
    disk: /dev/sda
  network:
    hostname: node-one
cluster:
  name: example
  endpoint: https://example.invalid
";

    fn sysfs() -> tempfile::TempDir {
        let sys = tempfile::tempdir().unwrap();
        let disk = sys.path().join("devices/block/sda");
        fs::create_dir_all(disk.join("slaves")).unwrap();
        fs::create_dir_all(disk.join("device")).unwrap();
        fs::write(disk.join("dev"), "8:0\n").unwrap();
        fs::write(disk.join("size"), MIN_INSTALL_SECTORS.to_string()).unwrap();
        fs::write(disk.join("device/model"), " Example disk \n").unwrap();
        fs::create_dir_all(sys.path().join("block")).unwrap();
        symlink(&disk, sys.path().join("block/sda")).unwrap();
        let partition = disk.join("sda1");
        fs::create_dir(&partition).unwrap();
        fs::write(partition.join("partition"), "1\n").unwrap();
        fs::create_dir_all(sys.path().join("dev/block")).unwrap();
        symlink(partition, sys.path().join("dev/block/8:1")).unwrap();
        sys
    }

    #[test]
    fn validates_whole_disk_at_minimum_size_and_round_trips() {
        let sys = sysfs();
        let cfg: MachineConfig = serde_yaml::from_str(VALID).unwrap();
        assert_eq!(cfg.machine.role, MachineRole::Controlplane);
        assert!(cfg.machine.install.wipe);
        cfg.validate_schema().unwrap();
        let disk = cfg.check_install_disk(sys.path(), "8:0", "").unwrap();
        assert_eq!(disk.sectors, MIN_INSTALL_SECTORS);
        assert_eq!(disk.model.as_deref(), Some("Example disk"));
        let json = serde_json::to_string(&cfg).unwrap();
        assert_eq!(serde_json::from_str::<MachineConfig>(&json).unwrap(), cfg);
        let yaml = serde_yaml::to_string(&cfg).unwrap();
        assert_eq!(serde_yaml::from_str::<MachineConfig>(&yaml).unwrap(), cfg);
    }

    #[test]
    fn accepts_a_worker_with_optional_sections_omitted() {
        let cfg: MachineConfig = serde_yaml::from_str(
            "version: v1alpha1\nmachine:\n  type: worker\n  install:\n    disk: /dev/nvme0n1\n    wipe: false\n",
        )
        .unwrap();
        cfg.validate_schema().unwrap();
        assert_eq!(cfg.machine.role, MachineRole::Worker);
        assert!(!cfg.machine.install.wipe);
        assert!(cfg.machine.network.is_none());
        assert!(cfg.cluster.is_none());
    }

    #[test]
    fn rejects_partition_paths() {
        let sys = sysfs();
        for path in ["/dev/sda1", "/dev/nvme0n1p1"] {
            let cfg: MachineConfig =
                serde_yaml::from_str(&VALID.replace("/dev/sda", path)).unwrap();
            let err = cfg.check_install_disk(sys.path(), "8:1", "").err().unwrap();
            assert!(err.to_string().contains("whole block device"));
        }
    }

    #[test]
    fn rejects_unknown_fields_at_each_level() {
        for (field, invalid) in [
            ("version: v1alpha1", "version: v1alpha1\nextra: true"),
            ("type: controlplane", "type: controlplane\n  extra: true"),
            ("disk: /dev/sda", "disk: /dev/sda\n    extra: true"),
            ("hostname: node-one", "hostname: node-one\n    extra: true"),
            ("name: example", "name: example\n  extra: true"),
        ] {
            let err =
                serde_yaml::from_str::<MachineConfig>(&VALID.replace(field, invalid)).unwrap_err();
            assert!(err.to_string().contains("unknown field"));
        }
    }

    #[test]
    fn rejects_invalid_versions_before_inspecting_hardware() {
        let cfg: MachineConfig =
            serde_yaml::from_str(&VALID.replace("v1alpha1", "v1beta1")).unwrap();
        assert!(cfg
            .validate()
            .unwrap_err()
            .to_string()
            .contains("version must be v1alpha1"));
    }

    #[test]
    fn rejects_disks_below_the_minimum_size() {
        let sys = sysfs();
        fs::write(
            sys.path().join("block/sda/size"),
            (MIN_INSTALL_SECTORS - 1).to_string(),
        )
        .unwrap();
        let cfg: MachineConfig = serde_yaml::from_str(VALID).unwrap();
        let err = cfg.check_install_disk(sys.path(), "8:0", "").err().unwrap();
        assert!(err.to_string().contains("16 GiB"));
    }

    #[test]
    fn protects_the_whole_disk_of_a_mounted_boot_partition() {
        let sys = sysfs();
        fs::write(sys.path().join("block/sda/size"), "524288").unwrap();
        let cfg: MachineConfig = serde_yaml::from_str(VALID).unwrap();
        for (mountpoint, filesystem) in [
            ("/media/boot", "iso9660"),
            ("/run/katana/live-boot-media", "exfat"),
        ] {
            let mountinfo = format!("21 20 8:1 / {mountpoint} ro - {filesystem} /dev/sda1 ro");
            let err = cfg
                .check_install_disk(sys.path(), "8:0", &mountinfo)
                .err()
                .unwrap();
            assert!(err.to_string().contains("active boot medium"));
        }
    }
}
