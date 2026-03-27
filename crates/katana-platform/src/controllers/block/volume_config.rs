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

/// Well-known bind mounts from STATE partition subdirectories.
const STATE_BIND_MOUNTS: &[(&str, &str)] = &[
    ("containerd", "/var/lib/containerd"),
    ("etc-katana", "/etc/katana"),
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

        info!(
            controller = "block.volume_config",
            state_dev = %sys_disk.dev_path,
            bind_mounts = STATE_BIND_MOUNTS.len(),
            "volume config published"
        );

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
    }
}
