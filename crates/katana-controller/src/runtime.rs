use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::time::Duration;
use tracing::{info, warn};

use crate::{Controller, DependencyEdge, ReconcileResult, ReconcileTrigger, ResourceStore};

pub struct ControllerRuntime {
    controllers: Vec<Arc<dyn Controller>>,
    tx: broadcast::Sender<ReconcileTrigger>,
    store: Arc<ResourceStore>,
}

impl ControllerRuntime {
    /// Create a new runtime with a fresh in-memory resource store.
    pub fn new() -> Self {
        Self::new_with_store(Arc::new(ResourceStore::new()))
    }

    /// Create a new runtime sharing an existing resource store.
    pub fn new_with_store(store: Arc<ResourceStore>) -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            controllers: Vec::new(),
            tx,
            store,
        }
    }

    pub fn register<C: Controller>(&mut self, c: C) {
        self.controllers.push(Arc::new(c));
    }

    pub fn register_boxed(&mut self, c: Box<dyn Controller>) {
        self.controllers.push(Arc::from(c));
    }

    pub fn trigger(&self, trigger: ReconcileTrigger) {
        let _ = self.tx.send(trigger);
    }

    pub fn trigger_sender(&self) -> broadcast::Sender<ReconcileTrigger> {
        self.tx.clone()
    }

    /// Return a clone of the shared resource store handle.
    pub fn store(&self) -> Arc<ResourceStore> {
        self.store.clone()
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
        let store = self.store.clone();

        for controller in self.controllers {
            let mut rx = self.tx.subscribe();
            let c = controller.clone();

            // Subscribe to store events for each input kind this controller watches.
            let mut store_rxs: Vec<broadcast::Receiver<crate::ResourceEvent>> = Vec::new();
            for kind in c.inputs() {
                store_rxs.push(store.watch(kind).await);
            }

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
                    // Build select arms dynamically: first check the main trigger channel,
                    // then drain any pending store events via try_recv before blocking.
                    // For simplicity, interleave store events by try_recv each iteration.
                    for store_rx in &mut store_rxs {
                        loop {
                            match store_rx.try_recv() {
                                Ok(event) => {
                                    match c
                                        .reconcile(ReconcileTrigger::StoreEvent(Box::new(event)))
                                        .await
                                    {
                                        Ok(ReconcileResult::Ok) => {}
                                        Ok(ReconcileResult::Requeue(d)) => {
                                            tokio::time::sleep(d).await;
                                        }
                                        Ok(ReconcileResult::Terminal) => return,
                                        Err(e) => {
                                            warn!(controller = c.name(), error = %e, "store reconcile failed")
                                        }
                                    }
                                }
                                Err(broadcast::error::TryRecvError::Empty) => break,
                                Err(broadcast::error::TryRecvError::Closed) => break,
                                Err(broadcast::error::TryRecvError::Lagged(n)) => {
                                    warn!(
                                        controller = c.name(),
                                        skipped = n,
                                        "store event queue lagged"
                                    );
                                    break;
                                }
                            }
                        }
                    }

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
