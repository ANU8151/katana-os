//! PciController — enumerates PCI devices and loads modalias modules on modular kernels.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, info};

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{PciDeviceSpec, RES_PCI_DEVICE};

pub struct PciController {
    store: Arc<ResourceStore>,
}

impl PciController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn read_sysfs(path: &str) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn scan_pci_devices() -> Vec<PciDeviceSpec> {
    let mut devices = Vec::new();
    let Ok(pci_dir) = std::fs::read_dir("/sys/bus/pci/devices") else {
        return devices;
    };

    for entry in pci_dir.flatten() {
        let slot = entry.file_name().to_string_lossy().to_string();
        let base = format!("/sys/bus/pci/devices/{slot}");

        let class = read_sysfs(&format!("{base}/class"));
        let vendor = read_sysfs(&format!("{base}/vendor")).replace("0x", "");
        let device = read_sysfs(&format!("{base}/device")).replace("0x", "");
        let modalias = read_sysfs(&format!("{base}/modalias"));
        let driver = std::fs::read_link(format!("{base}/driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_default();

        devices.push(PciDeviceSpec {
            slot,
            class,
            vendor_id: vendor,
            device_id: device,
            driver,
            modalias,
        });
    }

    devices
}

fn modules_available() -> bool {
    std::path::Path::new("/lib/modules").is_dir()
}

fn load_modalias(alias: &str) -> bool {
    if alias.is_empty() {
        return false;
    }
    std::process::Command::new("modprobe")
        .arg(alias)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

#[async_trait]
impl Controller for PciController {
    fn name(&self) -> &'static str {
        "hardware.pci"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_PCI_DEVICE]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let devices = scan_pci_devices();
        let mut loaded = 0;
        let can_load_modules = modules_available();

        for dev in &devices {
            // The Katana production kernel is monolithic; only modular builds
            // have a module tree and need modalias-driven loading.
            if can_load_modules
                && dev.driver.is_empty()
                && !dev.modalias.is_empty()
                && load_modalias(&dev.modalias)
            {
                loaded += 1;
            }

            let key = ResourceKey::global(RES_PCI_DEVICE, &dev.slot);
            let _ = self.store.put_typed(key, "ready", dev).await;
        }

        if loaded > 0 {
            info!(
                controller = "hardware.pci",
                loaded,
                total = devices.len(),
                "modules loaded"
            );
        }
        debug!(
            controller = "hardware.pci",
            count = devices.len(),
            "PCI scan complete"
        );

        // PCI is mostly static — slow reconcile.
        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(
            120,
        )))
    }
}
