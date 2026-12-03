#![deny(unsafe_code)]

use std::collections::HashMap;
use std::sync::Arc;

use serde::{de::DeserializeOwned, Serialize};
use tokio::sync::{broadcast, RwLock};
use tracing::{debug, warn};

use crate::runtime::EVENT_QUEUE_CAPACITY;

/// Unique key for a resource in the store.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResourceKey {
    pub kind: String,
    pub namespace: String,
    pub name: String,
}

impl ResourceKey {
    pub fn new(
        kind: impl Into<String>,
        namespace: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Self {
            kind: kind.into(),
            namespace: namespace.into(),
            name: name.into(),
        }
    }
    pub fn global(kind: impl Into<String>, name: impl Into<String>) -> Self {
        Self::new(kind, "", name)
    }
}

/// A single resource entry in the store.
#[derive(Debug, Clone)]
pub struct ResourceEntry {
    pub key: ResourceKey,
    pub phase: String,
    pub generation: u64,
    pub spec_json: serde_json::Value,
}

/// Events emitted when a resource changes.
#[derive(Debug, Clone)]
pub enum ResourceEvent {
    Created(ResourceEntry),
    Updated {
        old: ResourceEntry,
        new: ResourceEntry,
    },
    Deleted(ResourceEntry),
}

impl ResourceEvent {
    pub fn kind(&self) -> &str {
        match self {
            Self::Created(e) | Self::Deleted(e) => &e.key.kind,
            Self::Updated { new, .. } => &new.key.kind,
        }
    }
    pub fn entry(&self) -> &ResourceEntry {
        match self {
            Self::Created(e) | Self::Deleted(e) => e,
            Self::Updated { new, .. } => new,
        }
    }
}

struct StoreInner {
    entries: HashMap<ResourceKey, ResourceEntry>,
    /// One broadcast channel per resource kind for watch semantics.
    kind_channels: HashMap<String, broadcast::Sender<ResourceEvent>>,
}

impl StoreInner {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            kind_channels: HashMap::new(),
        }
    }

    fn channel_for(&mut self, kind: &str) -> broadcast::Sender<ResourceEvent> {
        self.kind_channels
            .entry(kind.to_string())
            .or_insert_with(|| broadcast::channel(EVENT_QUEUE_CAPACITY).0)
            .clone()
    }

    fn emit(&mut self, event: ResourceEvent) {
        let kind = event.kind().to_string();
        let tx = self.channel_for(&kind);
        if let Err(e) = tx.send(event) {
            debug!(kind, "no watchers for resource kind ({})", e);
        }
    }
}

/// Thread-safe, in-memory typed resource store with watch semantics.
///
/// Resources are keyed by `(kind, namespace, name)`. Each kind has its own
/// broadcast channel so controllers can watch only the kinds they care about.
#[derive(Clone)]
pub struct ResourceStore {
    inner: Arc<RwLock<StoreInner>>,
}

impl ResourceStore {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(StoreInner::new())),
        }
    }

    /// Insert or update a resource. Emits Created or Updated event.
    pub async fn put(&self, key: ResourceKey, phase: impl Into<String>, spec: serde_json::Value) {
        let mut inner = self.inner.write().await;
        let phase = phase.into();
        if let Some(old) = inner.entries.get(&key).cloned() {
            let new = ResourceEntry {
                key: key.clone(),
                phase: phase.clone(),
                generation: old.generation + 1,
                spec_json: spec,
            };
            inner.entries.insert(key, new.clone());
            inner.emit(ResourceEvent::Updated { old, new });
        } else {
            let entry = ResourceEntry {
                key: key.clone(),
                phase,
                generation: 1,
                spec_json: spec,
            };
            inner.entries.insert(key, entry.clone());
            inner.emit(ResourceEvent::Created(entry));
        }
    }

    /// Delete a resource. Emits Deleted event. No-op if not found.
    pub async fn delete(&self, key: &ResourceKey) {
        let mut inner = self.inner.write().await;
        if let Some(entry) = inner.entries.remove(key) {
            inner.emit(ResourceEvent::Deleted(entry));
        }
    }

    /// Get a single resource by key.
    pub async fn get(&self, key: &ResourceKey) -> Option<ResourceEntry> {
        self.inner.read().await.entries.get(key).cloned()
    }

    /// List all resources of a given kind across all namespaces.
    pub async fn list(&self, kind: &str) -> Vec<ResourceEntry> {
        self.inner
            .read()
            .await
            .entries
            .values()
            .filter(|e| e.key.kind == kind)
            .cloned()
            .collect()
    }

    /// List resources of a given kind within a namespace.
    pub async fn list_ns(&self, kind: &str, namespace: &str) -> Vec<ResourceEntry> {
        self.inner
            .read()
            .await
            .entries
            .values()
            .filter(|e| e.key.kind == kind && e.key.namespace == namespace)
            .cloned()
            .collect()
    }

    /// Subscribe to events for a specific resource kind.
    /// Returns a broadcast receiver — clone it for each watcher.
    pub async fn watch(&self, kind: &str) -> broadcast::Receiver<ResourceEvent> {
        let mut inner = self.inner.write().await;
        inner.channel_for(kind).subscribe()
    }

    /// Convenience: put a typed value serialized as JSON.
    pub async fn put_typed<T: Serialize>(
        &self,
        key: ResourceKey,
        phase: impl Into<String>,
        value: &T,
    ) -> Result<(), serde_json::Error> {
        let spec = serde_json::to_value(value)?;
        self.put(key, phase, spec).await;
        Ok(())
    }

    /// Convenience: get a typed value deserialized from JSON.
    pub async fn get_typed<T: DeserializeOwned>(&self, key: &ResourceKey) -> Option<T> {
        let entry = self.get(key).await?;
        match serde_json::from_value(entry.spec_json) {
            Ok(v) => Some(v),
            Err(e) => {
                warn!(kind = %key.kind, name = %key.name, error = %e, "failed to deserialize resource");
                None
            }
        }
    }
}

impl Default for ResourceStore {
    fn default() -> Self {
        Self::new()
    }
}
