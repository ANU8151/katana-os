use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::time::Duration;
use tracing::{info, warn};

use crate::{Controller, DependencyEdge, ReconcileResult, ReconcileTrigger};

pub struct ControllerRuntime {
    controllers: Vec<Arc<dyn Controller>>,
    tx: broadcast::Sender<ReconcileTrigger>,
}

impl ControllerRuntime {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            controllers: Vec::new(),
            tx,
        }
    }

    pub fn register<C: Controller>(&mut self, c: C) {
        self.controllers.push(Arc::new(c));
    }

    pub fn trigger(&self, t: ReconcileTrigger) {
        let _ = self.tx.send(t);
    }

    /// Collect the full controller-resource dependency graph.
    /// Returns one edge per (controller, kind, resource_type) triple.
    pub fn dependency_graph(&self) -> Vec<DependencyEdge> {
        let mut edges = Vec::new();
        for c in &self.controllers {
            for &rt in c.inputs() {
                edges.push(DependencyEdge {
                    controller: c.name().to_string(),
                    kind: "input".to_string(),
                    resource_type: rt.to_string(),
                });
            }
            for &rt in c.outputs() {
                edges.push(DependencyEdge {
                    controller: c.name().to_string(),
                    kind: "output".to_string(),
                    resource_type: rt.to_string(),
                });
            }
        }
        edges
    }

    pub async fn run(self) {
        let mut handles = Vec::new();
        for controller in self.controllers {
            let mut rx = self.tx.subscribe();
            let c = controller.clone();
            let handle = tokio::spawn(async move {
                info!(controller = c.name(), "controller started");
                // Initial periodic reconcile
                match c.reconcile(ReconcileTrigger::Periodic).await {
                    Ok(ReconcileResult::Ok) => {}
                    Ok(ReconcileResult::Requeue(d)) => {
                        tokio::time::sleep(d).await;
                    }
                    Ok(ReconcileResult::Terminal) => return,
                    Err(e) => warn!(controller = c.name(), error = %e, "initial reconcile failed"),
                }

                loop {
                    match rx.recv().await {
                        Ok(trigger) => match c.reconcile(trigger).await {
                            Ok(ReconcileResult::Ok) => {}
                            Ok(ReconcileResult::Requeue(d)) => {
                                tokio::time::sleep(d).await;
                            }
                            Ok(ReconcileResult::Terminal) => break,
                            Err(e) => warn!(controller = c.name(), error = %e, "reconcile failed"),
                        },
                        Err(broadcast::error::RecvError::Closed) => break,
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!(controller = c.name(), skipped = n, "trigger queue lagged");
                        }
                    }
                }
                info!(controller = c.name(), "controller stopped");
            });
            handles.push(handle);
        }

        // Also run periodic reconcile every 30s
        let tx2 = self.tx.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            loop {
                interval.tick().await;
                let _ = tx2.send(ReconcileTrigger::Periodic);
            }
        });

        for h in handles {
            let _ = h.await;
        }
    }
}

impl Default for ControllerRuntime {
    fn default() -> Self {
        Self::new()
    }
}
