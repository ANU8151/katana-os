/// Sysctl controller — applies declarative kernel parameter overrides from
/// MachineConfig and loads kernel modules listed in `machine.kernel_modules`.
///
/// Sysctl keys use dot notation (e.g. `net.ipv4.ip_forward`). They are
/// translated to `/proc/sys/<key-as-path>` by replacing `.` with `/`.
///
/// Original values are saved to `/run/katana/sysctl-originals.json` before
/// overriding, so they can be inspected (and restored if needed).
use std::collections::HashMap;

use katana_common::machine_config::MachineSpec;
use katana_controller::{ResourceKey, ResourceStore};
use tracing::{info, warn};

/// Apply sysctls and load modules from a `MachineSpec`.
/// Called once at startup and again on NO_REBOOT config apply.
pub async fn apply(store: &ResourceStore, spec: &MachineSpec) {
    apply_sysctls(&spec.sysctls);
    load_modules(&spec.kernel_modules);
    // Publish state to resource store.
    let _ = store
        .put(
            ResourceKey::global("SysctlState", "applied"),
            "Applied",
            serde_json::json!({
                "sysctls": spec.sysctls,
                "modules": spec.kernel_modules,
            }),
        )
        .await;
}

fn apply_sysctls(sysctls: &HashMap<String, String>) {
    if sysctls.is_empty() {
        return;
    }
    let mut originals: HashMap<String, String> = HashMap::new();

    for (key, value) in sysctls {
        // Convert dot-notation key to /proc/sys path.
        let path = format!("/proc/sys/{}", key.replace('.', "/"));
        if path == "/proc/sys/kernel/ctrl-alt-del" {
            continue; // PID 1 owns the host's CAD safety policy.
        }
        // Save original value.
        if let Ok(orig) = std::fs::read_to_string(&path) {
            originals.insert(key.clone(), orig.trim().to_string());
        }
        match std::fs::write(&path, format!("{value}\n")) {
            Ok(()) => info!(key, value, "sysctl applied"),
            Err(e) => warn!(key, value, error = %e, "sysctl write failed"),
        }
    }

    // Persist originals for audit / restore.
    if let Ok(json) = serde_json::to_string(&originals) {
        let _ = std::fs::create_dir_all("/run/katana");
        let _ = std::fs::write("/run/katana/sysctl-originals.json", json);
    }
}

fn load_modules(modules: &[String]) {
    for module in modules {
        let status = std::process::Command::new("modprobe").arg(module).status();
        match status {
            Ok(s) if s.success() => info!(module, "kernel module loaded"),
            Ok(s) => warn!(module, exit_code = ?s.code(), "modprobe failed"),
            Err(e) => warn!(module, error = %e, "modprobe not available"),
        }
    }
}

/// Spawn a reactive sysctl controller that watches canonical MachineConfig changes.
pub fn spawn(store: std::sync::Arc<ResourceStore>) {
    tokio::spawn(async move {
        let mut rx = store.watch("MachineConfig").await;
        // Apply current state on startup.
        if let Some(entry) = store
            .get(&ResourceKey::global("MachineConfig", "current"))
            .await
        {
            if let Ok(spec) = serde_json::from_value::<MachineSpec>(entry.spec_json) {
                apply_sysctls(&spec.sysctls);
                load_modules(&spec.kernel_modules);
            }
        }
        // React to future changes.
        while let Ok(event) = rx.recv().await {
            use katana_controller::ResourceEvent;
            let entry = match event {
                ResourceEvent::Created(e) | ResourceEvent::Updated { new: e, .. } => e,
                ResourceEvent::Deleted(_) => continue,
            };
            if let Ok(spec) = serde_json::from_value::<MachineSpec>(entry.spec_json) {
                info!("sysctl controller: MachineConfig updated — reapplying sysctls");
                apply_sysctls(&spec.sysctls);
                load_modules(&spec.kernel_modules);
            }
        }
    });
}
