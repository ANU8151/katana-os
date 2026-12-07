//! KernelModuleController — loads kernel modules specified in MachineConfig.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::info;

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{KernelModuleSpec, RES_KERNEL_MODULE};

pub struct KernelModuleController {
    store: Arc<ResourceStore>,
}

impl KernelModuleController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn is_module_loaded(name: &str) -> bool {
    std::fs::read_to_string("/proc/modules")
        .unwrap_or_default()
        .lines()
        .any(|line| line.split_whitespace().next() == Some(name))
}

fn modules_available() -> bool {
    std::path::Path::new("/lib/modules").is_dir()
}

fn load_module(name: &str, params: &[String]) -> bool {
    let mut args = vec![name.to_string()];
    args.extend(params.iter().cloned());
    std::process::Command::new("modprobe")
        .args(&args)
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

#[async_trait]
impl Controller for KernelModuleController {
    fn name(&self) -> &'static str {
        "runtime.kernel_module"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_KERNEL_MODULE]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let Some(spec) = self.store.get_typed::<MachineSpec>(&key).await else {
            return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)));
        };

        // Always load essential modules for KVM.
        let mut modules: Vec<(String, Vec<String>)> = vec![
            ("kvm".into(), vec![]),
            ("kvm_intel".into(), vec![]),
            ("kvm_amd".into(), vec![]),
            ("vxlan".into(), vec![]),
        ];

        // Add modules from MachineConfig.
        for m in &spec.kernel_modules {
            if !modules.iter().any(|(n, _)| n == m) {
                modules.push((m.clone(), vec![]));
            }
        }

        let can_load_modules = modules_available();
        for (mod_name, params) in &modules {
            let already_loaded = is_module_loaded(mod_name);
            if can_load_modules && !already_loaded {
                let ok = load_module(mod_name, params);
                if ok {
                    info!(controller = "runtime.kernel_module", module = %mod_name, "loaded");
                }
                // Some modules (kvm_amd on Intel, etc.) are expected to fail — don't warn.
            }

            let loaded = is_module_loaded(mod_name);
            let spec = KernelModuleSpec {
                name: mod_name.clone(),
                loaded,
                parameters: params.clone(),
            };
            let _ = self
                .store
                .put_typed(
                    ResourceKey::global(RES_KERNEL_MODULE, mod_name),
                    if loaded { "loaded" } else { "unloaded" },
                    &spec,
                )
                .await;
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(
            120,
        )))
    }
}
