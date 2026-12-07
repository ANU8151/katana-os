#![deny(unsafe_code)]

pub mod runtime;
pub mod store;
pub mod tenant_controller;
pub mod volume_controller;
pub mod workload_controller;

pub use store::{ResourceEntry, ResourceEvent, ResourceKey, ResourceStore};

use async_trait::async_trait;
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum ReconcileTrigger {
    ResourceCreated(String),
    ResourceUpdated(String),
    ResourceDeleted(String),
    Periodic,
    StoreEvent(Box<ResourceEvent>),
}

#[derive(Debug)]
pub enum ReconcileResult {
    Ok,
    Requeue(Duration),
    Terminal,
}

#[derive(Debug, thiserror::Error)]
pub enum ControllerError {
    #[error("reconcile failed: {0}")]
    ReconcileFailed(String),
}

#[async_trait]
pub trait Controller: Send + Sync + 'static {
    fn name(&self) -> &'static str;

    /// Resource types this controller reads / watches (inputs).
    fn inputs(&self) -> &'static [&'static str] {
        &[]
    }

    /// Coalesce store changes into a reconcile for controllers that reread their inputs.
    fn coalesce_store_events(&self) -> bool {
        false
    }

    /// Resource types this controller creates / mutates (outputs).
    fn outputs(&self) -> &'static [&'static str] {
        &[]
    }

    async fn reconcile(
        &self,
        trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError>;
}

/// A recorded edge in the controller → resource dependency graph.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DependencyEdge {
    pub controller: String,
    /// "input" or "output"
    pub kind: String,
    pub resource_type: String,
}
