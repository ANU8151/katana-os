//! TimeServerController — configures NTP time synchronization.
//!
//! Reads time server list from MachineConfig and configures the system
//! NTP client (busybox ntpd or chrony).

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{info, warn};

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

pub struct TimeServerController {
    store: Arc<ResourceStore>,
}

impl TimeServerController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn start_ntpd(servers: &[String]) {
    // Kill existing ntpd.
    let _ = std::process::Command::new("killall").arg("ntpd").output();

    if servers.is_empty() {
        return;
    }

    // Build ntpd arguments: -p <server> for each.
    let mut args: Vec<&str> = vec!["-n", "-N"]; // -n = no fork, -N = run as root
    let owned: Vec<String> = servers
        .iter()
        .flat_map(|s| vec!["-p".to_string(), s.clone()])
        .collect();
    for arg in &owned {
        args.push(arg);
    }

    let _ = std::process::Command::new("ntpd")
        .args(&args)
        .spawn()
        .map(|_| info!(servers = ?servers, "ntpd started"))
        .map_err(|e| warn!(error = %e, "failed to start ntpd"));
}

#[async_trait]
impl Controller for TimeServerController {
    fn name(&self) -> &'static str {
        "network.time_server"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &["TimeServer"]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let Some(spec) = self.store.get_typed::<MachineSpec>(&key).await else {
            // No config yet — use defaults.
            start_ntpd(&["pool.ntp.org".to_string()]);
            return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(
                300,
            )));
        };

        let servers = if spec.time.servers.is_empty() {
            vec!["pool.ntp.org".to_string()]
        } else {
            spec.time.servers.clone()
        };

        start_ntpd(&servers);

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(
            300,
        )))
    }
}
