use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, Notify};
use tokio::time::{Duration, Instant};
use tokio_stream::wrappers::{errors::BroadcastStreamRecvError, BroadcastStream};
use tokio_stream::{StreamExt, StreamMap};
use tracing::{info, warn};

use crate::{Controller, DependencyEdge, ReconcileResult, ReconcileTrigger, ResourceStore};

pub(crate) const EVENT_QUEUE_CAPACITY: usize = 1024;
const RECONCILE_INTERVAL: Duration = Duration::from_secs(30);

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
        let (tx, _) = broadcast::channel(EVENT_QUEUE_CAPACITY);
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
        let mut controllers = tokio::task::JoinSet::new();

        for controller in self.controllers {
            let triggers = BroadcastStream::new(self.tx.subscribe());
            let mut events = StreamMap::new();
            for &kind in controller.inputs() {
                events.insert(kind, BroadcastStream::new(self.store.watch(kind).await));
            }
            controllers.spawn(run_controller(controller, triggers, events));
        }

        while let Some(result) = controllers.join_next().await {
            if let Err(error) = result {
                warn!(%error, "controller task failed");
            }
        }
    }
}

async fn run_controller(
    controller: Arc<dyn Controller>,
    mut triggers: BroadcastStream<ReconcileTrigger>,
    mut events: StreamMap<&'static str, BroadcastStream<crate::ResourceEvent>>,
) {
    let name = controller.name();
    let coalesce_store_events = controller.coalesce_store_events();
    let (tx, mut rx) = mpsc::channel(EVENT_QUEUE_CAPACITY);
    let resync = Arc::new(Notify::new());
    let ingress_resync = Arc::clone(&resync);
    // Receive events even while reconciliation is waiting on I/O. Reconciliation
    // itself stays serial, and an overflow requests a fresh read of the store.
    let ingress = tokio::spawn(async move {
        let mut overflow = false;
        loop {
            let trigger = tokio::select! {
                _ = tx.closed() => break,
                Some(trigger) = triggers.next() => trigger,
                Some((_, event)) = events.next() => {
                    if coalesce_store_events && event.is_ok() {
                        ingress_resync.notify_one();
                        continue;
                    }
                    event.map(|event| ReconcileTrigger::StoreEvent(Box::new(event)))
                }
            };
            match trigger {
                Ok(trigger) => match tx.try_send(trigger) {
                    Ok(()) => overflow = false,
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        if !overflow {
                            warn!(controller = name, "reconcile queue full");
                            overflow = true;
                        }
                        ingress_resync.notify_one();
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                },
                Err(BroadcastStreamRecvError::Lagged(skipped)) => {
                    warn!(controller = name, skipped, "controller event queue lagged");
                    ingress_resync.notify_one();
                }
            }
        }
    });

    info!(controller = name, "controller started");
    let mut next_periodic = Instant::now() + RECONCILE_INTERVAL;
    let mut trigger = ReconcileTrigger::Periodic;
    loop {
        let periodic = matches!(trigger, ReconcileTrigger::Periodic);
        let result = controller.reconcile(trigger).await;
        if periodic {
            next_periodic = Instant::now() + RECONCILE_INTERVAL;
        }
        match result {
            Ok(ReconcileResult::Requeue(delay)) => {
                let requeue = Instant::now() + delay;
                next_periodic = if periodic {
                    requeue
                } else {
                    next_periodic.min(requeue)
                };
            }
            Ok(ReconcileResult::Terminal) => break,
            Ok(ReconcileResult::Ok) => {}
            Err(error) => warn!(controller = name, %error, "reconcile failed"),
        }
        trigger = tokio::select! {
            _ = tokio::time::sleep_until(next_periodic) => ReconcileTrigger::Periodic,
            _ = resync.notified() => ReconcileTrigger::Periodic,
            Some(trigger) = rx.recv() => trigger,
        };
    }
    drop(rx);
    let _ = ingress.await;
    info!(controller = name, "controller stopped");
}

impl Default for ControllerRuntime {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ControllerError, ResourceKey};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const BURST_SIZE: usize = 800;

    struct SlowController {
        started: Arc<Notify>,
        release: Arc<Notify>,
        received: Arc<AtomicUsize>,
        coalesce: bool,
    }

    #[async_trait::async_trait]
    impl Controller for SlowController {
        fn name(&self) -> &'static str {
            "test.slow"
        }

        fn inputs(&self) -> &'static [&'static str] {
            &["watched"]
        }

        fn coalesce_store_events(&self) -> bool {
            self.coalesce
        }

        async fn reconcile(
            &self,
            trigger: ReconcileTrigger,
        ) -> Result<ReconcileResult, ControllerError> {
            match trigger {
                ReconcileTrigger::Periodic => {
                    if self.coalesce && self.received.fetch_add(1, Ordering::Relaxed) > 0 {
                        return Ok(ReconcileResult::Terminal);
                    }
                    self.started.notify_one();
                    self.release.notified().await;
                    Ok(ReconcileResult::Requeue(Duration::from_secs(60)))
                }
                ReconcileTrigger::StoreEvent(_) => {
                    assert!(!self.coalesce);
                    if self.received.fetch_add(1, Ordering::Relaxed) + 1 == BURST_SIZE {
                        return Ok(ReconcileResult::Terminal);
                    }
                    Ok(ReconcileResult::Ok)
                }
                _ => unreachable!(),
            }
        }
    }

    #[tokio::test]
    async fn store_events_are_drained_while_reconciler_is_busy_and_wake_it_during_requeue() {
        assert_eq!(reconcile_store_burst(false).await, BURST_SIZE);
    }

    #[tokio::test]
    async fn state_based_controller_coalesces_store_bursts_into_reconcile_wakeups() {
        assert_eq!(reconcile_store_burst(true).await, 2);
    }

    async fn reconcile_store_burst(coalesce: bool) -> usize {
        let mut runtime = ControllerRuntime::new();
        let store = runtime.store();
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let received = Arc::new(AtomicUsize::new(0));
        runtime.register(SlowController {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
            received: Arc::clone(&received),
            coalesce,
        });
        tokio::time::timeout(Duration::from_secs(3), async {
            let run = tokio::spawn(runtime.run());
            started.notified().await;
            for i in 0..BURST_SIZE {
                store
                    .put(ResourceKey::global("watched", "disk"), "ready", i.into())
                    .await;
            }
            release.notify_one();
            run.await.unwrap();
        })
        .await
        .unwrap();
        received.load(Ordering::Relaxed)
    }
}
