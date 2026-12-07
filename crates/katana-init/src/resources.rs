use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{watch, RwLock};

const MACHINE_RESOURCE_EVENTS_PATH: &str = "/run/katana/machine-resource-events.jsonl";
const MACHINE_RESOURCE_EVENTS_STATE_PATH: &str = "/run/katana/machine-resource-events.state.json";
const MACHINE_RESOURCE_EVENTS_INDEX_PATH: &str = "/run/katana/machine-resource-events.index.json";
const MAX_EVENT_JOURNAL_BYTES: u64 = 2 * 1024 * 1024;
const MAX_EVENT_JOURNAL_FILES: u64 = 2;
const RESUME_TOKEN_PREFIX: &str = "machine-resource-events:";
const PERSISTENT_EVENT_STORE_ENV: &str = "KATANA_RESOURCE_EVENT_STORE_DIR";
static EVENT_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum ResourceKind {
    MachineConfig,
    BootMetadata,
    BootMeasurement,
    Service,
    NetworkLink,
    NetworkAddress,
    NetworkLease,
    StateDisk,
    PkiIdentity,
    RuntimeStatus,
    RuntimeClass,
    FactoryArtifact,
    UpgradeHealthPolicy,
    ExtensionStatus,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[allow(dead_code)]
pub enum ResourcePhase {
    Pending,
    Running,
    Reconciling,
    Degraded,
    Failed,
    Stopped,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResourceRef {
    pub kind: ResourceKind,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResourceDependency {
    pub resource: ResourceRef,
    pub required_phase: ResourcePhase,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResourceHistoryEvent {
    pub observed_at: DateTime<Utc>,
    pub phase: ResourcePhase,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ResourceCondition {
    pub r#type: String,
    pub status: String,
    pub reason: String,
    pub message: String,
    pub last_transition_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MachineResource {
    pub kind: ResourceKind,
    pub name: String,
    pub phase: ResourcePhase,
    pub observed_at: DateTime<Utc>,
    pub generation: u64,
    pub last_transition_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub controller_owner: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub history: Vec<ResourceHistoryEvent>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub dependencies: Vec<ResourceDependency>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub conditions: Vec<ResourceCondition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl MachineResource {
    pub fn new(
        kind: ResourceKind,
        name: impl Into<String>,
        phase: ResourcePhase,
        details: Value,
    ) -> Self {
        let observed_at = Utc::now();
        Self {
            kind,
            name: name.into(),
            phase,
            observed_at,
            generation: 0,
            last_transition_at: observed_at,
            controller_owner: controller_owner_from_details(&details),
            history: Vec::new(),
            dependencies: Vec::new(),
            conditions: Vec::new(),
            spec: None,
            status: Some(details.clone()),
            details: Some(details),
        }
    }

    pub fn service(name: impl Into<String>, phase: ResourcePhase, details: Value) -> Self {
        Self::new(ResourceKind::Service, name, phase, details)
    }

    pub fn with_spec(mut self, spec: Value) -> Self {
        self.spec = Some(spec);
        self
    }

    pub fn with_dependencies(mut self, dependencies: Vec<ResourceDependency>) -> Self {
        self.dependencies = dependencies;
        self
    }

    pub fn with_controller_owner(mut self, controller_name: impl Into<String>) -> Self {
        let controller_name = controller_name.into();
        self.controller_owner = Some(controller_name.clone());
        self.details = Some(merge_controller_detail(
            self.details.take(),
            &controller_name,
        ));
        self.status = self.details.clone();
        self
    }

    #[allow(dead_code)]
    pub fn with_condition(
        mut self,
        r#type: impl Into<String>,
        status: impl Into<String>,
        reason: impl Into<String>,
        message: impl Into<String>,
    ) -> Self {
        self.conditions.push(ResourceCondition {
            r#type: r#type.into(),
            status: status.into(),
            reason: reason.into(),
            message: message.into(),
            last_transition_at: self.observed_at,
        });
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ResourceKey {
    kind: String,
    name: String,
}

impl ResourceKey {
    fn new(kind: &ResourceKind, name: &str) -> Self {
        Self {
            kind: format!("{kind:?}"),
            name: name.to_string(),
        }
    }
}

#[derive(Clone)]
pub struct ResourceStore {
    inner: Arc<RwLock<BTreeMap<ResourceKey, MachineResource>>>,
    tx: watch::Sender<u64>,
}

impl Default for ResourceStore {
    fn default() -> Self {
        let (tx, _rx) = watch::channel(0);
        Self {
            inner: Arc::new(RwLock::new(BTreeMap::new())),
            tx,
        }
    }
}

impl ResourceStore {
    #[allow(dead_code)]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.tx.subscribe()
    }

    #[allow(dead_code)]
    pub async fn upsert(&self, resource: MachineResource) {
        self.upsert_many([resource]).await;
    }

    pub async fn upsert_many<I>(&self, resources: I)
    where
        I: IntoIterator<Item = MachineResource>,
    {
        let mut guard = self.inner.write().await;
        let generation = self.tx.borrow().wrapping_add(1);
        let mut events = Vec::new();
        for mut resource in resources {
            let key = ResourceKey::new(&resource.kind, &resource.name);
            if let Some(previous) = guard.get(&key) {
                let old_phase = previous.phase.clone();
                apply_resource_metadata(&mut resource, previous, generation);
                if old_phase != resource.phase || previous.status != resource.status {
                    events.push(resource_event_json("updated", &resource, Some(previous)));
                }
            } else {
                initialize_resource_metadata(&mut resource, generation);
                events.push(resource_event_json("created", &resource, None));
            }
            guard.insert(key, resource);
        }
        drop(guard);
        append_resource_events(&events);
        self.bump_generation();
    }

    #[allow(dead_code)]
    pub async fn remove(&self, kind: ResourceKind, name: &str) {
        let key = ResourceKey::new(&kind, name);
        let removed = self.inner.write().await.remove(&key);
        if let Some(resource) = removed {
            append_resource_events(&[resource_event_json("deleted", &resource, None)]);
        }
        self.bump_generation();
    }

    pub async fn snapshot(&self) -> Vec<MachineResource> {
        self.inner.read().await.values().cloned().collect()
    }

    pub async fn publish_snapshot(&self) {
        write_snapshot(&self.snapshot().await);
    }

    fn bump_generation(&self) {
        let next = self.tx.borrow().wrapping_add(1);
        let _ = self.tx.send(next);
    }
}

fn initialize_resource_metadata(resource: &mut MachineResource, generation: u64) {
    resource.generation = generation;
    resource.last_transition_at = resource.observed_at;
    if resource.controller_owner.is_none() {
        resource.controller_owner = resource
            .details
            .as_ref()
            .and_then(controller_owner_from_details);
    }
    resource.history = vec![ResourceHistoryEvent {
        observed_at: resource.observed_at,
        phase: resource.phase.clone(),
        reason: "resource observed".into(),
    }];
    ensure_ready_condition(resource);
}

fn apply_resource_metadata(
    resource: &mut MachineResource,
    previous: &MachineResource,
    generation: u64,
) {
    resource.generation = generation;
    if resource.controller_owner.is_none() {
        resource.controller_owner = resource
            .details
            .as_ref()
            .and_then(controller_owner_from_details)
            .or_else(|| previous.controller_owner.clone());
    }

    let transitioned = resource.phase != previous.phase || resource.status != previous.status;
    resource.last_transition_at = if transitioned {
        resource.observed_at
    } else {
        previous.last_transition_at
    };
    resource.history = previous.history.clone();
    resource.conditions = reconcile_conditions(&resource.conditions, &previous.conditions);
    if transitioned {
        resource.history.push(ResourceHistoryEvent {
            observed_at: resource.observed_at,
            phase: resource.phase.clone(),
            reason: "phase or status changed".into(),
        });
    }
    ensure_ready_condition(resource);
    const MAX_HISTORY: usize = 8;
    if resource.history.len() > MAX_HISTORY {
        resource
            .history
            .drain(0..resource.history.len() - MAX_HISTORY);
    }
}

fn ensure_ready_condition(resource: &mut MachineResource) {
    if resource
        .conditions
        .iter()
        .any(|condition| condition.r#type == "Ready")
    {
        return;
    }

    let (status, reason, message) = match resource.phase {
        ResourcePhase::Running => ("True", "PhaseRunning", "resource is running"),
        ResourcePhase::Pending | ResourcePhase::Reconciling => {
            ("False", "Reconciling", "resource is still reconciling")
        }
        ResourcePhase::Degraded => ("False", "Degraded", "resource is degraded"),
        ResourcePhase::Failed => ("False", "Failed", "resource failed"),
        ResourcePhase::Stopped => ("False", "Stopped", "resource is stopped"),
        ResourcePhase::Unknown => ("Unknown", "Unknown", "resource phase is unknown"),
    };
    resource.conditions.push(ResourceCondition {
        r#type: "Ready".into(),
        status: status.into(),
        reason: reason.into(),
        message: message.into(),
        last_transition_at: resource.last_transition_at,
    });
}

fn reconcile_conditions(
    current: &[ResourceCondition],
    previous: &[ResourceCondition],
) -> Vec<ResourceCondition> {
    current
        .iter()
        .cloned()
        .map(|mut condition| {
            if let Some(prev) = previous.iter().find(|prev| prev.r#type == condition.r#type) {
                if prev.status == condition.status && prev.reason == condition.reason {
                    condition.last_transition_at = prev.last_transition_at;
                }
            }
            condition
        })
        .collect()
}

fn controller_owner_from_details(details: &Value) -> Option<String> {
    details
        .get("controller")
        .and_then(Value::as_str)
        .filter(|controller| !controller.trim().is_empty())
        .map(str::to_string)
}

pub trait ResourceController {
    fn name(&self) -> &'static str;
    fn reconcile(&self) -> Vec<MachineResource>;
}

pub struct ResourceControllerRuntime<'a> {
    controllers: Vec<&'a dyn ResourceController>,
}

impl<'a> ResourceControllerRuntime<'a> {
    pub fn new(controllers: impl IntoIterator<Item = &'a dyn ResourceController>) -> Self {
        Self {
            controllers: controllers.into_iter().collect(),
        }
    }

    pub fn reconcile_all(&self) -> Vec<MachineResource> {
        let mut resources = Vec::new();
        for controller in &self.controllers {
            for mut resource in controller.reconcile() {
                set_controller_owner(&mut resource, controller.name());
                resources.push(resource);
            }
        }
        resources
    }
}

fn set_controller_owner(resource: &mut MachineResource, controller_name: &'static str) {
    resource
        .controller_owner
        .get_or_insert_with(|| controller_name.to_string());
    resource.details = Some(merge_controller_detail(
        resource.details.take(),
        controller_name,
    ));
    resource.status = resource.details.clone();
}

fn merge_controller_detail(details: Option<Value>, controller_name: &str) -> Value {
    match details {
        Some(mut details) => {
            if let Some(object) = details.as_object_mut() {
                object.insert("controller".into(), serde_json::json!(controller_name));
            }
            details
        }
        None => serde_json::json!({ "controller": controller_name }),
    }
}

pub fn write_snapshot(resources: &[MachineResource]) {
    let Ok(json) = serde_json::to_vec_pretty(resources) else {
        return;
    };
    let _ = std::fs::create_dir_all("/run/katana");
    let tmp = format!(
        "/run/katana/.machine-resources.json.{}.tmp",
        std::process::id()
    );
    if std::fs::write(&tmp, json).is_ok() {
        let _ = std::fs::rename(tmp, "/run/katana/machine-resources.json");
    }
}

fn resource_event_json(
    event_type: &str,
    resource: &MachineResource,
    previous: Option<&MachineResource>,
) -> serde_json::Value {
    let sequence = next_event_sequence();
    serde_json::json!({
        "sequence": sequence,
        "resume_token": format!("{RESUME_TOKEN_PREFIX}{sequence}"),
        "observed_at": Utc::now(),
        "event_type": event_type,
        "kind": resource.kind,
        "name": resource.name,
        "phase": resource.phase,
        "generation": resource.generation,
        "controller_owner": resource.controller_owner,
        "previous": previous.map(|previous| serde_json::json!({
            "phase": previous.phase,
            "generation": previous.generation,
        })),
    })
}

fn next_event_sequence() -> u64 {
    if EVENT_SEQUENCE.load(Ordering::Relaxed) == 0 {
        let max_sequence = read_max_event_sequence().unwrap_or(0);
        let _ =
            EVENT_SEQUENCE.compare_exchange(0, max_sequence, Ordering::Relaxed, Ordering::Relaxed);
    }
    EVENT_SEQUENCE.fetch_add(1, Ordering::Relaxed) + 1
}

fn read_max_event_sequence() -> Option<u64> {
    resource_event_journal_paths()
        .into_iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .flat_map(|contents| {
            contents
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter_map(|event| event.get("sequence").and_then(serde_json::Value::as_u64))
                .collect::<Vec<_>>()
        })
        .max()
}

fn append_resource_events(events: &[serde_json::Value]) {
    if events.is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all("/run/katana");
    rotate_resource_event_journal_if_needed();
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(MACHINE_RESOURCE_EVENTS_PATH)
    else {
        return;
    };
    for event in events {
        if serde_json::to_writer(&mut file, event).is_ok() {
            use std::io::Write;
            let _ = file.write_all(b"\n");
        }
    }
    mirror_resource_events(events);
    write_resource_event_history_index();
    write_resource_event_journal_state();
}

fn rotate_resource_event_journal_if_needed() {
    let Ok(meta) = std::fs::metadata(MACHINE_RESOURCE_EVENTS_PATH) else {
        return;
    };
    if meta.len() <= MAX_EVENT_JOURNAL_BYTES {
        return;
    }
    let rotated = format!("{MACHINE_RESOURCE_EVENTS_PATH}.1");
    let _ = std::fs::rename(MACHINE_RESOURCE_EVENTS_PATH, rotated);
}

fn resource_event_journal_paths() -> Vec<PathBuf> {
    let mut paths = vec![
        PathBuf::from("/run/katana/machine-resource-events.jsonl.1"),
        PathBuf::from(MACHINE_RESOURCE_EVENTS_PATH),
    ];
    let run_journal_available = paths.iter().any(|path| path.exists());
    if !run_journal_available {
        if let Some(dir) = persistent_event_store_dir() {
            paths.push(dir.join("machine-resource-events.jsonl.1"));
            paths.push(dir.join("machine-resource-events.jsonl"));
        }
    }
    paths
}

fn write_resource_event_journal_state() {
    let sequence = EVENT_SEQUENCE.load(Ordering::Relaxed);
    let active_bytes = std::fs::metadata(MACHINE_RESOURCE_EVENTS_PATH)
        .map(|meta| meta.len())
        .unwrap_or(0);
    let rotated_bytes = std::fs::metadata("/run/katana/machine-resource-events.jsonl.1")
        .map(|meta| meta.len())
        .unwrap_or(0);
    let state = serde_json::json!({
        "schema_version": "katana.io/resource-event-journal/v1alpha1",
        "backend": "bounded-jsonl",
        "persistent_mirror": persistent_event_store_dir().map(|dir| serde_json::json!({
            "path": dir.display().to_string(),
            "active_path": dir.join("machine-resource-events.jsonl").display().to_string(),
            "state_path": dir.join("machine-resource-events.state.json").display().to_string(),
            "history_index_path": dir.join("machine-resource-events.index.json").display().to_string(),
        })),
        "durability": {
            "mode": if persistent_event_store_dir().is_some() { "persistent_mirrored_journal" } else { "tmpfs_journal" },
            "ordering": "monotonic_sequence",
            "write_contract": "append_then_state_manifest",
            "watch_contract": "inotify_directory_wakeup_with_cursor_replay",
            "resume_contract": "clients resume strictly after the sequence encoded in resume_token"
        },
        "active_path": MACHINE_RESOURCE_EVENTS_PATH,
        "rotated_path": "/run/katana/machine-resource-events.jsonl.1",
        "history_index_path": MACHINE_RESOURCE_EVENTS_INDEX_PATH,
        "max_active_bytes": MAX_EVENT_JOURNAL_BYTES,
        "max_journal_files": MAX_EVENT_JOURNAL_FILES,
        "compaction_policy": {
            "strategy": "single_rotation",
            "max_active_bytes": MAX_EVENT_JOURNAL_BYTES,
            "max_files": MAX_EVENT_JOURNAL_FILES,
            "retention_scope": "current_boot"
        },
        "active_bytes": active_bytes,
        "rotated_bytes": rotated_bytes,
        "current_sequence": sequence,
        "resume_token_prefix": RESUME_TOKEN_PREFIX,
        "resume_token_example": format!("{RESUME_TOKEN_PREFIX}{sequence}"),
        "updated_at": Utc::now(),
    });
    let Ok(json) = serde_json::to_vec_pretty(&state) else {
        return;
    };
    let tmp = format!(
        "/run/katana/.machine-resource-events.state.json.{}.tmp",
        std::process::id()
    );
    if std::fs::write(&tmp, json).is_ok() {
        if std::fs::rename(&tmp, MACHINE_RESOURCE_EVENTS_STATE_PATH).is_ok() {
            mirror_file_to_persistent_store(
                Path::new(MACHINE_RESOURCE_EVENTS_STATE_PATH),
                "machine-resource-events.state.json",
            );
        }
    }
}

fn write_resource_event_history_index() {
    let mut by_resource: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for path in resource_event_journal_paths() {
        let Ok(contents) = std::fs::read_to_string(path) else {
            continue;
        };
        for line in contents.lines() {
            let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
                continue;
            };
            let Some(kind) = event.get("kind").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let Some(name) = event.get("name").and_then(serde_json::Value::as_str) else {
                continue;
            };
            let sequence = event
                .get("sequence")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or_default();
            let key = format!("{kind}/{name}");
            let entry = by_resource.entry(key).or_insert_with(|| {
                serde_json::json!({
                    "first_sequence": sequence,
                    "last_sequence": sequence,
                    "event_count": 0_u64,
                })
            });
            if let Some(object) = entry.as_object_mut() {
                let first = object
                    .get("first_sequence")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(sequence)
                    .min(sequence);
                let last = object
                    .get("last_sequence")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(sequence)
                    .max(sequence);
                let count = object
                    .get("event_count")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or_default()
                    .saturating_add(1);
                object.insert("first_sequence".into(), serde_json::json!(first));
                object.insert("last_sequence".into(), serde_json::json!(last));
                object.insert("event_count".into(), serde_json::json!(count));
            }
        }
    }

    let index = serde_json::json!({
        "schema_version": "katana.io/resource-event-history-index/v1alpha1",
        "backend": "bounded-jsonl",
        "resume_token_prefix": RESUME_TOKEN_PREFIX,
        "updated_at": Utc::now(),
        "resources": by_resource,
    });
    let Ok(json) = serde_json::to_vec_pretty(&index) else {
        return;
    };
    let tmp = format!(
        "/run/katana/.machine-resource-events.index.json.{}.tmp",
        std::process::id()
    );
    if std::fs::write(&tmp, json).is_ok() {
        if std::fs::rename(&tmp, MACHINE_RESOURCE_EVENTS_INDEX_PATH).is_ok() {
            mirror_file_to_persistent_store(
                Path::new(MACHINE_RESOURCE_EVENTS_INDEX_PATH),
                "machine-resource-events.index.json",
            );
        }
    }
}

fn persistent_event_store_dir() -> Option<PathBuf> {
    std::env::var(PERSISTENT_EVENT_STORE_ENV)
        .ok()
        .map(|value| PathBuf::from(value.trim()))
        .filter(|path| !path.as_os_str().is_empty())
}

fn mirror_resource_events(events: &[serde_json::Value]) {
    let Some(dir) = persistent_event_store_dir() else {
        return;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let path = dir.join("machine-resource-events.jsonl");
    let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    else {
        return;
    };
    for event in events {
        if serde_json::to_writer(&mut file, event).is_ok() {
            use std::io::Write;
            let _ = file.write_all(b"\n");
        }
    }
}

fn mirror_file_to_persistent_store(source: &Path, filename: &str) {
    let Some(dir) = persistent_event_store_dir() else {
        return;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let destination = dir.join(filename);
    let tmp = dir.join(format!(".{filename}.{}.tmp", std::process::id()));
    if std::fs::copy(source, &tmp).is_ok() {
        let _ = std::fs::rename(tmp, destination);
    }
}

pub fn dependency(
    kind: ResourceKind,
    name: impl Into<String>,
    required_phase: ResourcePhase,
) -> ResourceDependency {
    ResourceDependency {
        resource: ResourceRef {
            kind,
            name: name.into(),
        },
        required_phase,
    }
}
