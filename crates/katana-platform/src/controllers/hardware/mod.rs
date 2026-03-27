//! Hardware controllers (Talos-style).
//!
//! - [`SmbiosController`] — reads DMI/SMBIOS data (manufacturer, product, serial).
//! - [`PciController`] — enumerates PCI devices and loads modalias modules.
//! - [`CpuController`] — detects CPU features (VMX/SVM, topology, microarch).
//! - [`MemoryController`] — tracks total/available RAM.

mod cpu;
mod memory;
mod pci;
mod smbios;

pub use cpu::CpuController;
pub use memory::MemoryController;
pub use pci::PciController;
pub use smbios::SmbiosController;

use serde::{Deserialize, Serialize};

pub const RES_SMBIOS: &str = "SMBIOS";
pub const RES_PCI_DEVICE: &str = "PCIDevice";
pub const RES_CPU_INFO: &str = "CPUInfo";
pub const RES_MEMORY_INFO: &str = "MemoryInfo";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SmbiosSpec {
    pub manufacturer: String,
    pub product_name: String,
    pub serial_number: String,
    pub uuid: String,
    pub bios_vendor: String,
    pub bios_version: String,
    pub board_name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PciDeviceSpec {
    pub slot: String,      // e.g. "0000:00:02.0"
    pub class: String,     // e.g. "0300" (VGA)
    pub vendor_id: String, // e.g. "8086"
    pub device_id: String, // e.g. "1234"
    pub driver: String,
    pub modalias: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CpuInfoSpec {
    pub model_name: String,
    pub vendor: String,
    pub cores: u32,
    pub threads: u32,
    pub has_vmx: bool,
    pub has_svm: bool,
    pub has_aes: bool,
    pub microarch_level: u8, // x86-64-v1, v2, v3, v4
    pub frequency_mhz: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryInfoSpec {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub swap_total_bytes: u64,
    pub swap_free_bytes: u64,
}
