use async_trait::async_trait;
use std::sync::Arc;
use tracing::{info, warn};

use katana_runtime::RuntimeManager;

use crate::{Controller, ControllerError, ReconcileResult, ReconcileTrigger};

pub struct WorkloadController {
    runtime: Arc<RuntimeManager>,
}

impl WorkloadController {
    pub fn new(runtime: Arc<RuntimeManager>) -> Self {
        Self { runtime }
    }

    fn reconcile_workload(&self, vm_id: String) {
        let runtime = Arc::clone(&self.runtime);
        tokio::spawn(async move {
            if let Err(error) = runtime.reconcile_workload(&vm_id).await {
                warn!(controller = "workload", %vm_id, %error, "workload reconcile failed");
            }
        });
    }
}

#[async_trait]
impl Controller for WorkloadController {
    fn name(&self) -> &'static str {
        "workload"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["workload-config", "tenant"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &["workload", "container", "netns"]
    }

    async fn reconcile(
        &self,
        trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        match trigger {
            ReconcileTrigger::Periodic => {
                match self.runtime.reconcile_secrets().await {
                    Ok(stale) => {
                        for id in stale {
                            self.reconcile_workload(id);
                        }
                    }
                    Err(error) => warn!(%error, "could not reconcile workload secret staging"),
                }
                let workloads = self.runtime.list_workloads(None).await;
                info!(
                    controller = "workload",
                    count = workloads.len(),
                    "periodic reconcile"
                );

                let failed = workloads.iter().filter(|w| w.state == "Failed").count();
                for w in &workloads {
                    if matches!(w.state.as_str(), "Pending" | "Failed" | "Stopping") {
                        self.reconcile_workload(w.vm_id.clone());
                    }
                }
                let marker = serde_json::json!({
                    "controller": "workload",
                    "count": workloads.len(),
                    "failed": failed,
                    "healthy": failed == 0,
                    "observed_at_unix": std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|duration| duration.as_secs())
                        .unwrap_or_default(),
                });
                let _ = std::fs::create_dir_all("/run/katana");
                if failed == 0 {
                    let _ = std::fs::write("/run/katana/workload-reconcile-ok", marker.to_string());
                } else {
                    let _ =
                        std::fs::write("/run/katana/workload-reconcile-failed", marker.to_string());
                    let _ = std::fs::remove_file("/run/katana/workload-reconcile-ok");
                }

                Ok(ReconcileResult::Ok)
            }
            ReconcileTrigger::ResourceCreated(id) | ReconcileTrigger::ResourceUpdated(id) => {
                self.reconcile_workload(id);
                Ok(ReconcileResult::Ok)
            }
            ReconcileTrigger::ResourceDeleted(id) => {
                info!(controller = "workload", id, "reconcile: workload deleted");
                Ok(ReconcileResult::Ok)
            }
            ReconcileTrigger::StoreEvent(event) => {
                info!(
                    controller = "workload",
                    kind = event.kind(),
                    name = %event.entry().key.name,
                    "store event received"
                );
                Ok(ReconcileResult::Ok)
            }
        }
    }
}
