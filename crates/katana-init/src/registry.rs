use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{watch, RwLock};

// ── Registry ──────────────────────────────────────────────────────────────────

/// Shared system state.  All controllers read and write through this struct.
///
/// Each field is a `watch::Sender`; subscribers call `.subscribe()` and then
/// `.changed().await` for zero-CPU event-driven updates — no polling, no sleep.
///
/// `health_gen` is the universal wake-up counter.  Any controller that changes
/// meaningful state MUST call `registry.health_gen.send_modify(|v| *v =
/// v.wrapping_add(1))` after updating its channel. This lets
/// `wait_for_deps()` in the `ServiceReconciler` wake without subscribing to
/// every individual channel.
pub struct Registry {
    /// Per-service health-check results: `true` = healthy.
    pub service_health: Arc<RwLock<HashMap<&'static str, bool>>>,
    /// Universal wake-up counter.  Incremented on every meaningful state change
    /// (currently service health and control events). Subscribe once; never sleep.
    pub health_gen: watch::Sender<u64>,
}

impl Registry {
    pub fn new() -> Arc<Self> {
        let (health_gen_tx, _) = watch::channel(0u64);
        Arc::new(Self {
            service_health: Arc::new(RwLock::new(HashMap::new())),
            health_gen: health_gen_tx,
        })
    }

    /// Bump the universal wake-up counter, waking all `wait_for_deps()` callers.
    pub fn notify(&self) {
        self.health_gen.send_modify(|v| *v = v.wrapping_add(1));
    }
}
