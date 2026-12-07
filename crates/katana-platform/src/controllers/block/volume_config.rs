//! VolumeConfigController — generates VolumeConfig from MachineConfig + discovered devices.
//!
//! Watches `SystemDisk` and `DiscoveredVolume` resources, reads the
//! MachineConfig, and produces `VolumeConfig` + `MountRequest` resources
//! for each volume that should be mounted.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, info, warn};

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{
    MountRequestSpec, SystemDiskSpec, VolumeConfigSpec, RES_DISCOVERED_VOLUME, RES_MOUNT_REQUEST,
    RES_SYSTEM_DISK, RES_VOLUME_CONFIG,
};

pub struct VolumeConfigController {
    store: Arc<ResourceStore>,
}

impl VolumeConfigController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn is_mounted(target: &str) -> bool {
    std::fs::read_to_string("/proc/mounts")
        .map(|mounts| {
            mounts.lines().any(|line| {
                line.split_whitespace()
                    .nth(1)
                    .is_some_and(|mountpoint| mountpoint == target)
            })
        })
        .unwrap_or(false)
}

/// Identity configuration bind mount from STATE.
const STATE_BIND_MOUNTS: &[(&str, &str)] = &[("etc-katana", "/etc/katana")];

/// Operational writable paths backed only by EPHEMERAL.
const EPHEMERAL_BIND_MOUNTS: &[(&str, &str)] = &[
    ("containerd", "/var/lib/containerd"),
    ("tenants", "/var/lib/katana/tenants"),
    ("volumes", "/var/lib/katana/volumes"),
    ("kata-rootfs", "/var/lib/katana/kata-rootfs"),
    ("log", "/var/log/katana"),
];

#[async_trait]
impl Controller for VolumeConfigController {
    fn name(&self) -> &'static str {
        "block.volume_config"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &[RES_SYSTEM_DISK, RES_DISCOVERED_VOLUME]
    }

    fn coalesce_store_events(&self) -> bool {
        true
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_VOLUME_CONFIG, RES_MOUNT_REQUEST]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        // Get the system disk.
        let sys_disk_key = ResourceKey::global(RES_SYSTEM_DISK, "state");
        let Some(sys_disk) = self.store.get_typed::<SystemDiskSpec>(&sys_disk_key).await else {
            debug!(
                controller = "block.volume_config",
                "no system disk yet — waiting"
            );
            return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(10)));
        };

        // Publish VolumeConfig for the STATE partition.
        let state_vol = VolumeConfigSpec {
            name: "STATE".into(),
            dev_path: sys_disk.dev_path.clone(),
            mount_point: "/var/lib/katana".into(),
            fs_type: "ext4".into(),
            mount_options: vec!["relatime".into()],
            format_if_empty: true,
            format_label: "KATANA_STATE".into(),
        };
        if let Err(e) = self
            .store
            .put_typed(
                ResourceKey::global(RES_VOLUME_CONFIG, "STATE"),
                "ready",
                &state_vol,
            )
            .await
        {
            warn!(controller = "block.volume_config", error = %e, "failed to publish STATE config");
        }

        if !is_mounted("/var/lib/katana") {
            info!(
                controller = "block.volume_config",
                state_dev = %sys_disk.dev_path,
                "STATE discovered after bootstrap; deferring mount until selected for the next boot"
            );
            return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)));
        }

        // Publish MountRequest for STATE.
        let state_mount = MountRequestSpec {
            dev_path: sys_disk.dev_path.clone(),
            mount_point: "/var/lib/katana".into(),
            fs_type: "ext4".into(),
            options: vec!["relatime".into()],
        };
        if let Err(e) = self
            .store
            .put_typed(
                ResourceKey::global(RES_MOUNT_REQUEST, "STATE"),
                "pending",
                &state_mount,
            )
            .await
        {
            warn!(controller = "block.volume_config", error = %e, "failed to publish STATE mount request");
        }

        // Publish MountRequests for bind mounts.
        for (subdir, target) in STATE_BIND_MOUNTS {
            let bind_mount = MountRequestSpec {
                dev_path: format!("/var/lib/katana/{subdir}"),
                mount_point: target.to_string(),
                fs_type: "none".into(),
                options: vec!["bind".into()],
            };
            let name = format!("bind-{subdir}");
            if let Err(e) = self
                .store
                .put_typed(
                    ResourceKey::global(RES_MOUNT_REQUEST, &name),
                    "pending",
                    &bind_mount,
                )
                .await
            {
                warn!(controller = "block.volume_config", mount = target, error = %e, "bind mount request failed");
            }
        }

        if let Some(ephemeral) = self
            .store
            .get_typed::<SystemDiskSpec>(&ResourceKey::global(RES_SYSTEM_DISK, "ephemeral"))
            .await
        {
            let data_mount = "/var/lib/katana-data";
            let data_vol = VolumeConfigSpec {
                name: "EPHEMERAL".into(),
                dev_path: ephemeral.dev_path.clone(),
                mount_point: data_mount.into(),
                fs_type: "ext4".into(),
                mount_options: vec!["relatime".into()],
                format_if_empty: true,
                format_label: "KATANA_EPHEMERAL".into(),
            };
            let _ = self
                .store
                .put_typed(
                    ResourceKey::global(RES_VOLUME_CONFIG, "EPHEMERAL"),
                    "ready",
                    &data_vol,
                )
                .await;
            let _ = self
                .store
                .put_typed(
                    ResourceKey::global(RES_MOUNT_REQUEST, "EPHEMERAL"),
                    "pending",
                    &MountRequestSpec {
                        dev_path: ephemeral.dev_path,
                        mount_point: data_mount.into(),
                        fs_type: "ext4".into(),
                        options: vec!["relatime".into()],
                    },
                )
                .await;
            for (subdir, target) in EPHEMERAL_BIND_MOUNTS {
                let name = format!("bind-data-{subdir}");
                let _ = self
                    .store
                    .put_typed(
                        ResourceKey::global(RES_MOUNT_REQUEST, &name),
                        "pending",
                        &MountRequestSpec {
                            dev_path: format!("{data_mount}/{subdir}"),
                            mount_point: target.to_string(),
                            fs_type: "none".into(),
                            options: vec!["bind".into()],
                        },
                    )
                    .await;
            }
        }

        info!(
            controller = "block.volume_config",
            state_dev = %sys_disk.dev_path,
            state_bind_mounts = STATE_BIND_MOUNTS.len(),
            operational_bind_mounts = EPHEMERAL_BIND_MOUNTS.len(),
            "volume config published"
        );

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
    }
}
