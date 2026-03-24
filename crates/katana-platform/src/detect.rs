use crate::{
    aws::AwsPlatform, azure::AzurePlatform, gcp::GcpPlatform, metal::BareMetalPlatform,
    qemu::QemuPlatform, Platform,
};

/// Detect the current platform by reading DMI identity files from sysfs.
///
/// Resolution order (matches Talos logic):
///   1. Amazon (bios_vendor or sys_vendor contains "Amazon")
///   2. Azure  (chassis_vendor contains "Microsoft")
///   3. GCP    (sys_vendor or bios_vendor contains "Google")
///   4. QEMU   (bios_vendor or sys_vendor contains "QEMU")
///   5. Bare metal (fallback)
pub fn detect() -> Box<dyn Platform> {
    let bios_vendor = read_dmi("bios_vendor");
    let chassis_vendor = read_dmi("chassis_vendor");
    let sys_vendor = read_dmi("sys_vendor");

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
    if bios_vendor.contains("QEMU") || sys_vendor.contains("QEMU") {
        tracing::info!(platform = "qemu", "platform detected");
        return Box::new(QemuPlatform);
    }

    tracing::info!(platform = "metal", "platform detected");
    Box::new(BareMetalPlatform)
}

fn read_dmi(field: &str) -> String {
    std::fs::read_to_string(format!("/sys/class/dmi/id/{field}"))
        .unwrap_or_default()
        .trim()
        .to_string()
}
