#![deny(unsafe_code)]

pub mod runtime;
pub mod tenant_controller;
pub mod volume_controller;
pub mod workload_controller;

use async_trait::async_trait;
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum ReconcileTrigger {
    ResourceCreated(String),
    ResourceUpdated(String),
    ResourceDeleted(String),
    Periodic,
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
    async fn reconcile(
        &self,
        trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError>;
}
