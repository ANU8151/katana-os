//! CpuController — detects CPU features, topology, and virtualization support.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::info;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{CpuInfoSpec, RES_CPU_INFO};

pub struct CpuController {
    store: Arc<ResourceStore>,
}

impl CpuController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn parse_cpuinfo() -> CpuInfoSpec {
    let content = std::fs::read_to_string("/proc/cpuinfo").unwrap_or_default();

    let mut model_name = String::new();
    let mut vendor = String::new();
    let mut flags = String::new();
    let mut frequency_mhz = 0u64;
    let mut processor_count = 0u32;
    let mut cores = 0u32;

    for line in content.lines() {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            let value = value.trim();
            match key {
                "processor" => processor_count += 1,
                "model name" if model_name.is_empty() => model_name = value.to_string(),
                "vendor_id" if vendor.is_empty() => vendor = value.to_string(),
                "flags" if flags.is_empty() => flags = value.to_string(),
                "cpu MHz" if frequency_mhz == 0 => {
                    frequency_mhz = value.parse::<f64>().unwrap_or(0.0) as u64;
                }
                "cpu cores" if cores == 0 => {
                    cores = value.parse().unwrap_or(0);
                }
                _ => {}
            }
        }
    }

    let flag_set: std::collections::HashSet<&str> = flags.split_whitespace().collect();
    let has_vmx = flag_set.contains("vmx");
    let has_svm = flag_set.contains("svm");
    let has_aes = flag_set.contains("aes");

    // x86-64 microarchitecture level detection.
    let microarch_level = if flag_set.contains("avx512f") {
        4
    } else if flag_set.contains("avx2") {
        3
    } else if flag_set.contains("sse4_2") && flag_set.contains("popcnt") {
        2
    } else {
        1
    };

    CpuInfoSpec {
        model_name,
        vendor,
        cores: if cores > 0 { cores } else { processor_count },
        threads: processor_count,
        has_vmx,
        has_svm,
        has_aes,
        microarch_level,
        frequency_mhz,
    }
}

#[async_trait]
impl Controller for CpuController {
    fn name(&self) -> &'static str {
        "hardware.cpu"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_CPU_INFO]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let spec = parse_cpuinfo();

        info!(
            controller = "hardware.cpu",
            model = %spec.model_name,
            cores = spec.cores,
            threads = spec.threads,
            vmx = spec.has_vmx,
            svm = spec.has_svm,
            level = spec.microarch_level,
            "CPU info collected"
        );

        let _ = self
            .store
            .put_typed(ResourceKey::global(RES_CPU_INFO, "system"), "ready", &spec)
            .await;

        // CPU is static — run once.
        Ok(ReconcileResult::Terminal)
    }
}
