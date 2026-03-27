use crate::{
    aws::AwsPlatform, azure::AzurePlatform, digitalocean::DigitalOceanPlatform, gcp::GcpPlatform,
    hetzner::HetznerPlatform, metal::BareMetalPlatform, nocloud::NoCloudPlatform,
    qemu::QemuPlatform, vmware::VmwarePlatform, Platform,
};

/// Detect the current platform by reading DMI identity files from sysfs.
///
/// Resolution order (matches Talos logic):
///   1. Amazon       (bios_vendor or sys_vendor contains "Amazon")
///   2. Azure        (chassis_vendor contains "Microsoft")
///   3. GCP          (sys_vendor or bios_vendor contains "Google")
///   4. Hetzner      (sys_vendor contains "Hetzner")
///   5. DigitalOcean (sys_vendor contains "DigitalOcean")
///   6. VMware       (sys_vendor contains "VMware")
///   7. QEMU         (bios_vendor or sys_vendor contains "QEMU")
///   8. NoCloud      (cidata volume mounted)
///   9. Bare metal   (fallback)
pub fn detect() -> Box<dyn Platform> {
    let bios_vendor = read_dmi("bios_vendor");
    let chassis_vendor = read_dmi("chassis_vendor");
    let sys_vendor = read_dmi("sys_vendor");
    let product_name = read_dmi("product_name");

    if bios_vendor.contains("Amazon") || sys_vendor.contains("Amazon") {
        tracing::info!(platform = "aws", "platform detected");
        return Box::new(AwsPlatform);
    }
    if chassis_vendor.contains("Microsoft") {
        tracing::info!(platform = "azure", "platform detected");
        return Box::new(AzurePlatform);
    }
    if sys_vendor.contains("Google") || bios_vendor.contains("Google") {
        tracing::info!(platform = "gcp", "platform detected");
        return Box::new(GcpPlatform);
    }
    if sys_vendor.contains("Hetzner") {
        tracing::info!(platform = "hetzner", "platform detected");
        return Box::new(HetznerPlatform);
    }
    if sys_vendor.contains("DigitalOcean") || product_name.contains("Droplet") {
        tracing::info!(platform = "digitalocean", "platform detected");
        return Box::new(DigitalOceanPlatform);
    }
    if sys_vendor.contains("VMware") || product_name.contains("VMware") {
        tracing::info!(platform = "vmware", "platform detected");
        return Box::new(VmwarePlatform);
    }
    if bios_vendor.contains("QEMU") || sys_vendor.contains("QEMU") {
        tracing::info!(platform = "qemu", "platform detected");
        return Box::new(QemuPlatform);
    }

    // Check for NoCloud cidata volume before falling back to bare metal.
    if has_nocloud_data() {
        tracing::info!(platform = "nocloud", "platform detected");
        return Box::new(NoCloudPlatform);
    }

    tracing::info!(platform = "metal", "platform detected");
    Box::new(BareMetalPlatform)
}

/// Check if a NoCloud cidata volume is present.
fn has_nocloud_data() -> bool {
    ["/run/katana/cidata", "/media/cidata", "/mnt/cidata"]
        .iter()
        .any(|p| std::path::Path::new(p).join("meta-data").exists())
}

fn read_dmi(field: &str) -> String {
    std::fs::read_to_string(format!("/sys/class/dmi/id/{field}"))
        .unwrap_or_default()
        .trim()
        .to_string()
}
