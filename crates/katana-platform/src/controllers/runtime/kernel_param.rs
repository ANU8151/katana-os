//! KernelParamController — applies sysctl settings from MachineConfig.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{info, warn};

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{KernelParamSpec, RES_KERNEL_PARAM};

/// Default sysctl values for a secure Katana node.
const DEFAULT_SYSCTLS: &[(&str, &str)] = &[
    ("net.ipv4.ip_forward", "1"),
    ("net.ipv6.conf.all.forwarding", "1"),
    ("net.ipv4.conf.all.rp_filter", "1"),
    ("net.ipv4.tcp_syncookies", "1"),
    ("kernel.panic", "10"),
    ("kernel.panic_on_oops", "1"),
    ("kernel.ctrl-alt-del", "0"),
    ("vm.overcommit_memory", "1"),
    ("fs.inotify.max_user_instances", "8192"),
    ("fs.inotify.max_user_watches", "524288"),
];

pub struct KernelParamController {
    store: Arc<ResourceStore>,
}

impl KernelParamController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn apply_sysctl(key: &str, value: &str) -> bool {
    let path = format!("/proc/sys/{}", key.replace('.', "/"));
    match std::fs::write(&path, value) {
        Ok(()) => true,
        Err(_) => false,
    }
}

fn read_sysctl(key: &str) -> Option<String> {
    let path = format!("/proc/sys/{}", key.replace('.', "/"));
    std::fs::read_to_string(&path)
        .ok()
        .map(|s| s.trim().to_string())
}

#[async_trait]
impl Controller for KernelParamController {
    fn name(&self) -> &'static str {
        "runtime.kernel_param"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_KERNEL_PARAM]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let machine_spec = self.store.get_typed::<MachineSpec>(&key).await;

        // Merge defaults with MachineConfig sysctls.
        let mut params: Vec<(String, String)> = DEFAULT_SYSCTLS
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();

        if let Some(spec) = &machine_spec {
            for (k, v) in &spec.sysctls {
                if k.replace('.', "/") == "kernel/ctrl-alt-del" {
                    continue; // PID 1 owns the host's CAD safety policy.
                }
                // Override defaults with user-specified values.
                if let Some(existing) = params.iter_mut().find(|(ek, _)| ek == k.as_str()) {
                    existing.1.clone_from(v);
                } else {
                    params.push((k.clone(), v.clone()));
                }
            }
        }

        for (sysctl_key, desired_value) in &params {
            let current = read_sysctl(sysctl_key);
            let needs_update = current.as_deref() != Some(desired_value);

            let applied = if needs_update {
                let ok = apply_sysctl(sysctl_key, desired_value);
                if ok {
                    info!(controller = "runtime.kernel_param", key = %sysctl_key, value = %desired_value, "applied");
                } else {
                    warn!(controller = "runtime.kernel_param", key = %sysctl_key, "apply failed");
                }
                ok
            } else {
                true
            };

            let spec = KernelParamSpec {
                key: sysctl_key.clone(),
                value: desired_value.clone(),
                applied,
            };
            let rkey = ResourceKey::global(RES_KERNEL_PARAM, sysctl_key);
            let _ = self
                .store
                .put_typed(rkey, if applied { "ready" } else { "error" }, &spec)
                .await;
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(
            120,
        )))
    }
}
