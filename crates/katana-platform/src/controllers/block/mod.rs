//! Block device controllers (Talos-style).
//!
//! - [`DeviceController`] — enumerates `/sys/block/`, publishes `BlockDevice` resources.
//! - [`DiscoveryController`] — probes devices for fs type, label, UUID, GPT partitions.
//! - [`SystemDiskController`] — detects the STATE disk and publishes `SystemDisk`.
//! - [`VolumeConfigController`] — matches MachineConfig volumes to discovered devices.
//! - [`MountController`] — mounts/unmounts volumes from `MountRequest` resources.

mod device;
mod discovery;
mod mount;
mod system_disk;
mod volume_config;

pub use device::DeviceController;
pub use discovery::DiscoveryController;
pub use mount::MountController;
pub use system_disk::SystemDiskController;
pub use volume_config::VolumeConfigController;

use serde::{Deserialize, Serialize};

// ── Resource types published by block controllers ────────────────────────────

pub const RES_BLOCK_DEVICE: &str = "BlockDevice";
pub const RES_DISCOVERED_VOLUME: &str = "DiscoveredVolume";
pub const RES_SYSTEM_DISK: &str = "SystemDisk";
pub const RES_VOLUME_CONFIG: &str = "VolumeConfig";
pub const RES_MOUNT_REQUEST: &str = "MountRequest";
pub const RES_MOUNT_STATUS: &str = "MountStatus";

/// A block device discovered on the system.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockDeviceSpec {
    /// Kernel device path, e.g. `/dev/sda`, `/dev/nvme0n1`.
    pub dev_path: String,
    /// Device name from sysfs, e.g. `sda`.
    pub name: String,
    /// Size in bytes.
    pub size_bytes: u64,
    /// Device model string (from sysfs).
    pub model: String,
    /// True if this is a whole disk (not a partition).
    pub whole_disk: bool,
    /// Parent disk name (for partitions), e.g. `sda` for `sda1`.
    pub parent: Option<String>,
    /// Partition number (1-based, None for whole disks).
    pub partition_number: Option<u32>,
    /// Bus type: `virtio`, `scsi`, `nvme`, `usb`, `mmc`, `unknown`.
    pub bus_type: String,
    /// True if this is a read-only device (e.g. CD-ROM).
    pub read_only: bool,
}

/// Filesystem/partition metadata discovered by probing a block device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredVolumeSpec {
    /// Device path.
    pub dev_path: String,
    /// Filesystem type (`ext4`, `xfs`, `vfat`, `swap`, `crypto_LUKS`, empty if unknown).
    pub fs_type: String,
    /// Filesystem label (empty if none).
    pub label: String,
    /// Filesystem UUID (empty if none).
    pub uuid: String,
    /// GPT partition name (UTF-16 decoded, empty if MBR or unnamed).
    pub gpt_name: String,
    /// GPT partition type GUID (empty if MBR).
    pub gpt_type_guid: String,
    /// Size in bytes.
    pub size_bytes: u64,
}

/// Identifies a well-known system partition (`state` or `ephemeral`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemDiskSpec {
    /// Device path of the selected partition (e.g. `/dev/sda3`).
    pub dev_path: String,
    /// How it was discovered: `cmdline`, `label`, `gpt`, `virtio-fallback`.
    pub discovery_method: String,
}

/// Desired volume configuration from MachineConfig.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VolumeConfigSpec {
    /// Volume name (e.g. `STATE`, `EPHEMERAL`, user-defined).
    pub name: String,
    /// Device path to use (resolved from discovery).
    pub dev_path: String,
    /// Target mount point.
    pub mount_point: String,
    /// Filesystem type.
    pub fs_type: String,
    /// Mount options (e.g. `ro`, `relatime`).
    pub mount_options: Vec<String>,
    /// Whether to format if no filesystem exists.
    pub format_if_empty: bool,
    /// Filesystem label to apply when formatting.
    pub format_label: String,
}

/// Mount request: the controller should mount this device.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountRequestSpec {
    pub dev_path: String,
    pub mount_point: String,
    pub fs_type: String,
    pub options: Vec<String>,
}

/// Current mount status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MountStatusSpec {
    pub dev_path: String,
    pub mount_point: String,
    pub fs_type: String,
    pub mounted: bool,
    pub error: Option<String>,
}
