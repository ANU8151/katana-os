use std::collections::HashMap;
use std::io::{BufRead, Seek};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;

use futures::Stream;
use nix::sys::inotify::{AddWatchFlags, InitFlags, Inotify};
use serde::Deserialize;
use serde_json::Value;
use tonic::{Request, Response, Status};

use katana_controller::DependencyEdge;
use katana_controller::{ResourceEntry, ResourceStore};
use katana_proto::resource::resource_service_server::ResourceService;
use katana_proto::resource::*;
use katana_runtime::RuntimeManager;
use katana_scheduler::error::SchedulerError;
use katana_scheduler::ResourceScheduler;
use katana_storage::StorageManager;
use katana_tenant::TenantManager;

const MACHINE_RESOURCES_PATH: &str = "/run/katana/machine-resources.json";
const MACHINE_RESOURCE_EVENTS_PATH: &str = "/run/katana/machine-resource-events.jsonl";
const MACHINE_RESOURCE_EVENTS_ROTATED_PATH: &str = "/run/katana/machine-resource-events.jsonl.1";
const MACHINE_RESOURCE_EVENTS_STATE_PATH: &str = "/run/katana/machine-resource-events.state.json";
const MACHINE_RESOURCE_EVENTS_INDEX_PATH: &str = "/run/katana/machine-resource-events.index.json";
const PERSISTENT_EVENT_STORE_ENV: &str = "KATANA_RESOURCE_EVENT_STORE_DIR";

pub struct ResourceServiceImpl {
    scheduler: Arc<ResourceScheduler>,
    runtime: Arc<RuntimeManager>,
    tenant: Arc<TenantManager>,
    storage: Arc<StorageManager>,
    /// Snapshot of the controller dependency graph collected at startup.
    dep_graph: Vec<DependencyEdge>,
    /// COSI resource store.
    store: Arc<ResourceStore>,
}

impl ResourceServiceImpl {
    pub fn new(
        scheduler: Arc<ResourceScheduler>,
        runtime: Arc<RuntimeManager>,
        tenant: Arc<TenantManager>,
        storage: Arc<StorageManager>,
    ) -> Self {
        Self {
            scheduler,
            runtime,
            tenant,
            storage,
            dep_graph: Vec::new(),
            store: Arc::new(ResourceStore::new()),
        }
    }

    pub fn with_dep_graph(mut self, edges: Vec<DependencyEdge>) -> Self {
        self.dep_graph = edges;
        self
    }

    pub fn with_store(mut self, store: Arc<ResourceStore>) -> Self {
        self.store = store;
        self
    }
}

fn entry_to_proto(entry: ResourceEntry) -> Resource {
    entry_to_proto_ref(&entry)
}

fn entry_to_proto_ref(entry: &ResourceEntry) -> Resource {
    Resource {
        r#type: entry.key.kind.clone(),
        id: entry.key.name.clone(),
        name: entry.key.name.clone(),
        phase: entry.phase.clone(),
        spec_json: entry.spec_json.to_string(),
        namespace: entry.key.namespace.clone(),
        generation: entry.generation,
        labels: std::collections::HashMap::new(),
    }
}

#[tonic::async_trait]
impl ResourceService for ResourceServiceImpl {
    async fn get_node_resources(
        &self,
        _req: Request<NodeResourcesRequest>,
    ) -> Result<Response<NodeResourcesResponse>, Status> {
        let node = self.scheduler.get_node_resources().await;

        Ok(Response::new(NodeResourcesResponse {
            total_cpu: node.total_cpu as u32,
            used_cpu: node.allocated_cpu as f32,
            total_ram_gib: node.total_ram_gib,
            used_ram_gib: node.allocated_ram_gib,
            system_reserved_cpu: node.system_reserved_cpu as f32,
            system_reserved_ram_gib: node.system_reserved_ram_gib,
            tenant_count: 0,
        }))
    }

    async fn get_tenant_quota(
        &self,
        req: Request<TenantQuotaRequest>,
    ) -> Result<Response<TenantQuotaResponse>, Status> {
        let r = req.into_inner();

        let quota = match self.scheduler.get_tenant_quota(&r.tenant_id).await {
            Ok(quota) => quota,
            Err(SchedulerError::TenantNotFound(_)) => {
                let tenant = self
                    .tenant
                    .get_status(&r.tenant_id)
                    .await
                    .map_err(|e| match &e {
                        katana_tenant::TenantError::NotFound { .. } => {
                            Status::not_found(e.to_string())
                        }
                        _ => Status::internal(e.to_string()),
                    })?;

                return Ok(Response::new(TenantQuotaResponse {
                    tenant_id: r.tenant_id,
                    max_vcpus: tenant.max_vcpus,
                    max_memory_mb: tenant.max_memory_mb,
                    max_storage_gib: tenant.max_storage_gib,
                    used_vcpus: 0.0,
                    used_memory_mb: 0,
                    used_storage_gib: 0,
                }));
            }
            Err(e) => return Err(Status::internal(e.to_string())),
        };

        Ok(Response::new(TenantQuotaResponse {
            tenant_id: r.tenant_id,
            max_vcpus: quota.max_cpu as u32,
            max_memory_mb: (quota.max_ram_gib * 1024.0) as u64,
            max_storage_gib: 0,
            used_vcpus: quota.used_cpu as f32,
            used_memory_mb: (quota.used_ram_gib * 1024.0) as u64,
            used_storage_gib: 0,
        }))
    }

    async fn set_tenant_quota(
        &self,
        req: Request<SetTenantQuotaRequest>,
    ) -> Result<Response<SetTenantQuotaResponse>, Status> {
        let r = req.into_inner();

        let cpu = r.max_vcpus as f64;
        let ram_gib = r.max_memory_mb as f64 / 1024.0;

        self.scheduler
            .set_tenant_quota(&r.tenant_id, cpu, ram_gib)
            .await
            .map_err(|e| Status::resource_exhausted(e.to_string()))?;

        Ok(Response::new(SetTenantQuotaResponse {}))
    }

    async fn get_workload_usage(
        &self,
        req: Request<WorkloadUsageRequest>,
    ) -> Result<Response<WorkloadUsageResponse>, Status> {
        let r = req.into_inner();

        let usage = self
            .scheduler
            .get_workload_usage(&r.workload_id)
            .await
            .map_err(|e| Status::not_found(e.to_string()))?;

        Ok(Response::new(WorkloadUsageResponse {
            workload_id: r.workload_id,
            cpu_usage: (usage.cpu_usage_usec as f64 / 1_000_000.0) as f32,
            memory_used_mb: usage.memory_current_bytes / (1024 * 1024),
            memory_limit_mb: usage.memory_peak_bytes / (1024 * 1024),
            storage_used_gib: 0,
        }))
    }

    async fn list_resource_pressure(
        &self,
        _req: Request<ResourcePressureRequest>,
    ) -> Result<Response<ResourcePressureResponse>, Status> {
        let reports = self.scheduler.list_pressure().await;

        let mut cpu_pct: f64 = 0.0;
        let mut mem_pct: f64 = 0.0;

        for report in &reports {
            match report.resource.as_str() {
                "cpu" => cpu_pct = cpu_pct.max(report.used_pct),
                "memory" => mem_pct = mem_pct.max(report.used_pct),
                _ => {}
            }
        }

        let (io_some_avg10, _) = read_psi_io();

        Ok(Response::new(ResourcePressureResponse {
            cpu_pressure: pct_to_level(cpu_pct),
            memory_pressure: pct_to_level(mem_pct),
            io_pressure: pct_to_level(io_some_avg10),
            cpu_some_avg10: cpu_pct as f32,
            memory_some_avg10: mem_pct as f32,
            io_some_avg10: io_some_avg10 as f32,
        }))
    }

    async fn get_resource(
        &self,
        req: Request<GetResourceRequest>,
    ) -> Result<Response<GetResourceResponse>, Status> {
        let r = req.into_inner();
        if r.r#type.trim().is_empty() {
            let machine_resources = query_machine_resources("", &r.id).unwrap_or_default();
            return Ok(Response::new(GetResourceResponse {
                resources: machine_resources,
            }));
        }

        // First, try the COSI store. For PID1 machine resource kinds, merge
        // store entries with the richer PID1 snapshot so `MachineConfig/current`
        // does not hide status/dependency metadata.
        let store_entries = self.store.list(&r.r#type).await;
        let store_resources: Vec<Resource> = store_entries
            .into_iter()
            .filter(|e| r.id.is_empty() || e.key.name == r.id)
            .map(entry_to_proto)
            .collect();

        if is_machine_resource_kind(normalize_resource_kind(&r.r#type)) {
            let machine_resources = query_machine_resources(&r.r#type, &r.id).unwrap_or_default();
            return Ok(Response::new(GetResourceResponse {
                resources: merge_resources(store_resources, machine_resources),
            }));
        }

        if !store_resources.is_empty() {
            return Ok(Response::new(GetResourceResponse {
                resources: store_resources,
            }));
        }

        // Fallback: legacy manager queries for well-known types.
        let resources = match r.r#type.as_str() {
            "Workload" => {
                let filter = if r.id.is_empty() {
                    None
                } else {
                    Some(r.id.as_str())
                };
                self.runtime
                    .list_workloads(filter)
                    .await
                    .into_iter()
                    .map(|w| Resource {
                        r#type: "Workload".into(),
                        id: w.vm_id,
                        name: w.workload_name,
                        phase: w.state,
                        spec_json: format!(
                            r#"{{"tenant":"{}","vcpus":{},"memory_mb":{}}}"#,
                            w.tenant, w.vcpus, w.memory_mb
                        ),
                        namespace: String::new(),
                        generation: 0,
                        labels: std::collections::HashMap::new(),
                    })
                    .collect()
            }
            "Tenant" => self
                .tenant
                .list()
                .await
                .into_iter()
                .filter(|t| r.id.is_empty() || t.id.to_string() == r.id || t.name == r.id)
                .map(|t| Resource {
                    r#type: "Tenant".into(),
                    id: t.id.to_string(),
                    name: t.name,
                    phase: "Active".into(),
                    spec_json: format!(
                        r#"{{"max_vcpus":{},"max_memory_mb":{}}}"#,
                        t.max_vcpus, t.max_memory_mb
                    ),
                    namespace: String::new(),
                    generation: 0,
                    labels: std::collections::HashMap::new(),
                })
                .collect(),
            "Volume" => self
                .storage
                .list_volumes("")
                .await
                .into_iter()
                .filter(|v| r.id.is_empty() || v.id == r.id || v.name == r.id)
                .map(|v| Resource {
                    r#type: "Volume".into(),
                    id: v.id.clone(),
                    name: v.name.clone(),
                    phase: format!("{:?}", v.state),
                    spec_json: format!(
                        r#"{{"size_gib":{},"encrypted":{}}}"#,
                        v.size_gib, v.encrypted
                    ),
                    namespace: String::new(),
                    generation: 0,
                    labels: std::collections::HashMap::new(),
                })
                .collect(),
            other => {
                return Err(Status::invalid_argument(format!(
                    "unknown resource type: {other}"
                )));
            }
        };
        Ok(Response::new(GetResourceResponse { resources }))
    }

    async fn inspect_dependencies(
        &self,
        _req: Request<InspectDepsRequest>,
    ) -> Result<Response<InspectDepsResponse>, Status> {
        let mut edges: Vec<_> = self
            .dep_graph
            .iter()
            .map(|e| katana_proto::resource::DependencyEdge {
                controller: e.controller.clone(),
                kind: e.kind.clone(),
                resource_type: e.resource_type.clone(),
            })
            .collect();
        edges.extend(machine_resource_dependency_edges());
        Ok(Response::new(InspectDepsResponse { edges }))
    }

    type WatchResourcesStream = Pin<Box<dyn Stream<Item = Result<ResourceEvent, Status>> + Send>>;

    async fn watch_resources(
        &self,
        request: Request<WatchResourcesRequest>,
    ) -> Result<Response<Self::WatchResourcesStream>, Status> {
        let req = request.into_inner();
        let kind = req.kind.clone();
        let namespace_filter = req.namespace.clone();
        let resume_after_sequence = parse_machine_resource_resume_token(&req.resume_token)
            .unwrap_or(req.resume_after_sequence);

        if kind.is_empty() {
            return Ok(Response::new(machine_resource_watch_stream(
                String::new(),
                namespace_filter,
                resume_after_sequence,
            )));
        }

        if is_machine_resource_kind(normalize_resource_kind(&kind)) {
            return Ok(Response::new(machine_resource_watch_stream(
                kind,
                namespace_filter,
                resume_after_sequence,
            )));
        }

        let mut rx = self.store.watch(&kind).await;

        let stream = async_stream::stream! {
            let mut sequence = resume_after_sequence;
            loop {
                match rx.recv().await {
                    Ok(ctrl_event) => {
                        // Apply namespace filter if set.
                        let entry = ctrl_event.entry();
                        if !namespace_filter.is_empty()
                            && entry.key.namespace != namespace_filter
                        {
                            continue;
                        }

                        sequence = sequence.saturating_add(1);
                        let resume_token = machine_resource_resume_token(sequence);
                        let proto_event = match &ctrl_event {
                            katana_controller::ResourceEvent::Created(e) => {
                                ResourceEvent {
                                    event_type: ResourceEventType::ResourceCreated as i32,
                                    resource: Some(entry_to_proto_ref(e)),
                                    old_resource: None,
                                    sequence,
                                    resume_token: resume_token.clone(),
                                }
                            }
                            katana_controller::ResourceEvent::Updated { old, new } => {
                                ResourceEvent {
                                    event_type: ResourceEventType::ResourceUpdated as i32,
                                    resource: Some(entry_to_proto_ref(new)),
                                    old_resource: Some(entry_to_proto_ref(old)),
                                    sequence,
                                    resume_token: resume_token.clone(),
                                }
                            }
                            katana_controller::ResourceEvent::Deleted(e) => {
                                ResourceEvent {
                                    event_type: ResourceEventType::ResourceDeleted as i32,
                                    resource: Some(entry_to_proto_ref(e)),
                                    old_resource: None,
                                    sequence,
                                    resume_token,
                                }
                            }
                        };

                        yield Ok(proto_event);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!(kind = %kind, skipped = n, "watch stream lagged");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        };

        Ok(Response::new(Box::pin(stream)))
    }

    async fn get_resource_history(
        &self,
        request: Request<ResourceHistoryRequest>,
    ) -> Result<Response<ResourceHistoryResponse>, Status> {
        let req = request.into_inner();
        let resume_after_sequence =
            parse_machine_resource_resume_token(&req.resume_token).unwrap_or(req.since_sequence);
        let limit = if req.limit == 0 {
            256
        } else {
            req.limit.min(2048)
        } as usize;
        let mut events = load_machine_resource_journal(&req.kind, "", resume_after_sequence)
            .into_iter()
            .filter(|event| {
                req.name.trim().is_empty()
                    || event.resource.as_ref().is_some_and(|resource| {
                        resource.name == req.name || resource.id == req.name
                    })
            })
            .take(limit)
            .collect::<Vec<_>>();
        let next_resume_sequence = events
            .last()
            .map(|event| event.sequence)
            .unwrap_or(resume_after_sequence);
        let next_resume_token = machine_resource_resume_token(next_resume_sequence);
        Ok(Response::new(ResourceHistoryResponse {
            events: std::mem::take(&mut events),
            next_resume_sequence,
            next_resume_token,
        }))
    }
}

fn machine_resource_watch_stream(
    kind: String,
    namespace_filter: String,
    resume_after_sequence: u64,
) -> Pin<Box<dyn Stream<Item = Result<ResourceEvent, Status>> + Send>> {
    let stream = async_stream::stream! {
        let mut last_sequence = resume_after_sequence;
        for event in load_machine_resource_journal(&kind, &namespace_filter, resume_after_sequence) {
            last_sequence = last_sequence.max(event.sequence);
            yield Ok(event);
        }

        let mut cursor = MachineResourceJournalCursor::open(last_sequence);
        let mut journal_watcher = JournalInotifyWatcher::open().ok();
        loop {
            match cursor.read_next_matching(&kind, &namespace_filter) {
                Ok(Some(event)) => {
                    last_sequence = last_sequence.max(event.sequence);
                    yield Ok(event);
                }
                Ok(None) => {
                    if let Some(watcher) = journal_watcher.as_mut() {
                        if let Err(error) = watcher.wait_for_change().await {
                            tracing::warn!(%error, "machine resource journal inotify wait failed");
                            journal_watcher = JournalInotifyWatcher::open().ok();
                            if journal_watcher.is_none() {
                                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                            }
                        }
                    } else {
                        journal_watcher = JournalInotifyWatcher::open().ok();
                        if journal_watcher.is_none() {
                            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(%error, "machine resource journal watch read failed");
                    cursor = MachineResourceJournalCursor::open(last_sequence);
                    if let Some(watcher) = journal_watcher.as_mut() {
                        let _ = watcher.wait_for_change().await;
                    } else {
                        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    }
                }
            }
        }
    };

    Box::pin(stream)
}

struct JournalInotifyWatcher {
    inotify: Arc<Mutex<Inotify>>,
}

impl JournalInotifyWatcher {
    fn open() -> std::io::Result<Self> {
        let inotify = Inotify::init(InitFlags::IN_CLOEXEC)
            .map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
        inotify
            .add_watch(
                "/run/katana",
                AddWatchFlags::IN_CREATE
                    | AddWatchFlags::IN_MODIFY
                    | AddWatchFlags::IN_MOVED_TO
                    | AddWatchFlags::IN_CLOSE_WRITE
                    | AddWatchFlags::IN_DELETE_SELF
                    | AddWatchFlags::IN_MOVE_SELF,
            )
            .map_err(|error| std::io::Error::from_raw_os_error(error as i32))?;
        Ok(Self {
            inotify: Arc::new(Mutex::new(inotify)),
        })
    }

    async fn wait_for_change(&mut self) -> std::io::Result<()> {
        let inotify = Arc::clone(&self.inotify);
        tokio::task::spawn_blocking(move || {
            let guard = inotify
                .lock()
                .map_err(|_| std::io::Error::other("inotify lock poisoned"))?;
            guard
                .read_events()
                .map(|_| ())
                .map_err(|error| std::io::Error::from_raw_os_error(error as i32))
        })
        .await
        .map_err(|error| std::io::Error::other(format!("inotify wait task failed: {error}")))?
    }
}

struct MachineResourceJournalCursor {
    active_path: std::path::PathBuf,
    rotated_path: std::path::PathBuf,
    active_position: u64,
    rotated_position: Option<u64>,
    last_sequence: u64,
}

impl MachineResourceJournalCursor {
    fn open(last_sequence: u64) -> Self {
        Self::open_at(
            std::path::PathBuf::from(MACHINE_RESOURCE_EVENTS_PATH),
            std::path::PathBuf::from(MACHINE_RESOURCE_EVENTS_ROTATED_PATH),
            last_sequence,
        )
    }

    fn open_at(
        active_path: std::path::PathBuf,
        rotated_path: std::path::PathBuf,
        last_sequence: u64,
    ) -> Self {
        let active_position = std::fs::metadata(&active_path)
            .map(|meta| meta.len())
            .unwrap_or(0);
        Self {
            active_path,
            rotated_path,
            active_position,
            rotated_position: None,
            last_sequence,
        }
    }

    fn read_next_matching(
        &mut self,
        kind: &str,
        namespace_filter: &str,
    ) -> std::io::Result<Option<ResourceEvent>> {
        if !namespace_filter.is_empty() {
            return Ok(None);
        }

        if let Some(event) = self.read_rotated_tail(kind)? {
            return Ok(Some(event));
        }

        let file = match std::fs::OpenOptions::new()
            .read(true)
            .open(&self.active_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let len = file.metadata()?.len();
        if len < self.active_position {
            self.rotated_position = Some(self.active_position);
            self.active_position = 0;
            if let Some(event) = self.read_rotated_tail(kind)? {
                return Ok(Some(event));
            }
        }
        if len == self.active_position {
            return Ok(None);
        }

        Self::read_next_matching_from_reader(
            file,
            &mut self.active_position,
            &mut self.last_sequence,
            kind,
        )
    }

    fn read_rotated_tail(&mut self, kind: &str) -> std::io::Result<Option<ResourceEvent>> {
        let Some(position) = self.rotated_position.as_mut() else {
            return Ok(None);
        };
        let file = match std::fs::OpenOptions::new()
            .read(true)
            .open(&self.rotated_path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.rotated_position = None;
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let len = file.metadata()?.len();
        if len <= *position {
            self.rotated_position = None;
            return Ok(None);
        }
        let result =
            Self::read_next_matching_from_reader(file, position, &mut self.last_sequence, kind)?;
        if result.is_none() {
            self.rotated_position = None;
        }
        Ok(result)
    }

    fn read_next_matching_from_reader(
        file: std::fs::File,
        position: &mut u64,
        last_sequence: &mut u64,
        kind: &str,
    ) -> std::io::Result<Option<ResourceEvent>> {
        let mut reader = std::io::BufReader::new(file);
        reader.seek(std::io::SeekFrom::Start(*position))?;
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line)?;
            if read == 0 {
                *position = reader.stream_position()?;
                return Ok(None);
            }
            *position = reader.stream_position()?;

            let Ok(event) = serde_json::from_str::<MachineResourceJournalEvent>(line.trim_end())
            else {
                continue;
            };
            if event.sequence <= *last_sequence {
                continue;
            }
            if !kind.is_empty()
                && normalize_resource_kind(kind) != "machineresource"
                && normalize_resource_kind(&event.kind) != normalize_resource_kind(kind)
            {
                continue;
            }
            let Some(proto) = machine_resource_journal_event_to_proto(event) else {
                continue;
            };
            *last_sequence = proto.sequence;
            return Ok(Some(proto));
        }
    }
}

fn merge_resources(base: Vec<Resource>, overlay: Vec<Resource>) -> Vec<Resource> {
    let mut by_key = HashMap::new();
    let mut order = Vec::new();
    for resource in base.into_iter().chain(overlay) {
        let key = format!("{}/{}", resource.r#type, resource.id);
        if !by_key.contains_key(&key) {
            order.push(key.clone());
        }
        by_key.insert(key, resource);
    }
    order
        .into_iter()
        .filter_map(|key| by_key.remove(&key))
        .collect()
}

#[derive(Debug, Deserialize)]
struct MachineResourceSnapshot {
    kind: String,
    name: String,
    phase: String,
    observed_at: String,
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    last_transition_at: String,
    #[serde(default)]
    controller_owner: Option<String>,
    #[serde(default)]
    history: Vec<MachineResourceHistoryEvent>,
    #[serde(default)]
    dependencies: Vec<MachineResourceDependency>,
    #[serde(default)]
    conditions: Vec<MachineResourceCondition>,
    spec: Option<Value>,
    status: Option<Value>,
    details: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct MachineResourceHistoryEvent {
    observed_at: String,
    phase: String,
    reason: String,
}

#[derive(Debug, Deserialize)]
struct MachineResourceDependency {
    resource: MachineResourceRef,
    required_phase: String,
}

#[derive(Debug, Deserialize)]
struct MachineResourceCondition {
    #[serde(rename = "type")]
    type_: String,
    status: String,
    reason: String,
    message: String,
    last_transition_at: String,
}

#[derive(Debug, Deserialize)]
struct MachineResourceRef {
    kind: String,
    name: String,
}

#[derive(Debug, Deserialize)]
struct MachineResourceJournalEvent {
    #[serde(default)]
    sequence: u64,
    #[serde(default)]
    resume_token: String,
    event_type: String,
    kind: String,
    name: String,
    phase: String,
    #[serde(default)]
    generation: u64,
    #[serde(default)]
    controller_owner: Option<String>,
    #[serde(default)]
    observed_at: String,
    #[serde(default)]
    previous: Option<MachineResourceJournalPrevious>,
}

#[derive(Debug, Deserialize)]
struct MachineResourceJournalPrevious {
    phase: String,
    #[serde(default)]
    generation: u64,
}

fn load_machine_resource_snapshot() -> Vec<MachineResourceSnapshot> {
    let Ok(bytes) = std::fs::read(MACHINE_RESOURCES_PATH) else {
        return Vec::new();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn load_machine_resource_journal(
    kind: &str,
    namespace_filter: &str,
    resume_after_sequence: u64,
) -> Vec<ResourceEvent> {
    if !namespace_filter.is_empty() {
        return Vec::new();
    }
    resource_event_journal_lines()
        .into_iter()
        .filter_map(|line| serde_json::from_str::<MachineResourceJournalEvent>(&line).ok())
        .filter(|event| event.sequence > resume_after_sequence)
        .filter(|event| {
            kind.is_empty()
                || normalize_resource_kind(kind) == "machineresource"
                || normalize_resource_kind(&event.kind) == normalize_resource_kind(kind)
        })
        .filter_map(machine_resource_journal_event_to_proto)
        .collect()
}

fn parse_machine_resource_resume_token(token: &str) -> Option<u64> {
    token
        .strip_prefix("machine-resource-events:")
        .and_then(|sequence| sequence.parse::<u64>().ok())
}

fn machine_resource_resume_token(sequence: u64) -> String {
    format!("machine-resource-events:{sequence}")
}

fn resource_event_journal_lines() -> Vec<String> {
    resource_event_journal_paths()
        .into_iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .flat_map(|data| data.lines().map(str::to_string).collect::<Vec<_>>())
        .collect()
}

fn resource_event_journal_paths() -> Vec<std::path::PathBuf> {
    let mut paths = vec![
        std::path::PathBuf::from(MACHINE_RESOURCE_EVENTS_ROTATED_PATH),
        std::path::PathBuf::from(MACHINE_RESOURCE_EVENTS_PATH),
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

fn machine_resource_journal_event_to_proto(
    event: MachineResourceJournalEvent,
) -> Option<ResourceEvent> {
    let event_type = match event.event_type.as_str() {
        "created" => ResourceEventType::ResourceCreated as i32,
        "updated" => ResourceEventType::ResourceUpdated as i32,
        "deleted" => ResourceEventType::ResourceDeleted as i32,
        _ => return None,
    };
    let resource = journal_resource_to_proto(
        &event.kind,
        &event.name,
        &event.phase,
        event.generation,
        event.controller_owner.clone(),
        &event.observed_at,
        &event.resume_token,
    );
    let old_resource = event.previous.as_ref().map(|previous| {
        journal_resource_to_proto(
            &event.kind,
            &event.name,
            &previous.phase,
            previous.generation,
            event.controller_owner,
            &event.observed_at,
            &event.resume_token,
        )
    });
    Some(ResourceEvent {
        event_type,
        resource: Some(resource),
        old_resource,
        sequence: event.sequence,
        resume_token: event.resume_token,
    })
}

fn journal_resource_to_proto(
    kind: &str,
    name: &str,
    phase: &str,
    generation: u64,
    controller_owner: Option<String>,
    observed_at: &str,
    resume_token: &str,
) -> Resource {
    Resource {
        r#type: resource_kind_label(kind).to_string(),
        id: name.to_string(),
        name: name.to_string(),
        phase: phase_label(phase).to_string(),
        spec_json: serde_json::json!({
            "metadata": {
                "generation": generation,
                "controller_owner": controller_owner,
                "observed_at": observed_at,
                "resume_token": resume_token,
                "replayed_from": "machine-resource-events.jsonl",
            }
        })
        .to_string(),
        namespace: String::new(),
        generation,
        labels: std::collections::HashMap::new(),
    }
}

fn query_machine_resources(kind: &str, id: &str) -> Option<Vec<Resource>> {
    let requested = normalize_resource_kind(kind);
    if !requested.is_empty() && !is_machine_resource_kind(requested) {
        return None;
    }

    let mut resources = load_machine_resource_snapshot()
        .into_iter()
        .filter(|resource| {
            requested.is_empty()
                || requested == "machineresource"
                || normalize_resource_kind(&resource.kind) == requested
        })
        .filter(|resource| id.is_empty() || resource.name == id)
        .map(machine_resource_to_proto)
        .collect::<Vec<_>>();

    if (requested.is_empty() || requested == "resourceeventstore")
        && (id.is_empty() || id == "current")
    {
        if let Some(store) = resource_event_store_resource() {
            resources.push(store);
        }
    }
    Some(resources)
}

fn resource_event_store_resource() -> Option<Resource> {
    let state = read_resource_event_store_file(
        "machine-resource-events.state.json",
        MACHINE_RESOURCE_EVENTS_STATE_PATH,
    )
    .ok()
    .and_then(|data| serde_json::from_str::<serde_json::Value>(&data).ok())
    .unwrap_or_else(|| {
        serde_json::json!({
            "schema_version": "katana.io/resource-event-journal/v1alpha1",
            "backend": "bounded-jsonl",
            "state": "not_initialized",
            "active_path": MACHINE_RESOURCE_EVENTS_PATH,
            "rotated_path": MACHINE_RESOURCE_EVENTS_ROTATED_PATH,
            "history_index_path": MACHINE_RESOURCE_EVENTS_INDEX_PATH,
            "current_sequence": 0,
            "resume_token_prefix": "machine-resource-events:",
            "durability": {
                "mode": "tmpfs_journal",
                "ordering": "monotonic_sequence",
                "watch_contract": "inotify_directory_wakeup_with_cursor_replay",
            },
        })
    });
    let history_index = read_resource_event_store_file(
        "machine-resource-events.index.json",
        MACHINE_RESOURCE_EVENTS_INDEX_PATH,
    )
    .ok()
    .and_then(|data| serde_json::from_str::<serde_json::Value>(&data).ok());
    let persistent_mirror = persistent_event_store_dir()
        .map(|path| {
            serde_json::json!({
                "path": path.display().to_string(),
                "active_path": path.join("machine-resource-events.jsonl").display().to_string(),
                "state_path": path.join("machine-resource-events.state.json").display().to_string(),
                "history_index_path": path.join("machine-resource-events.index.json").display().to_string(),
                "configured_by": PERSISTENT_EVENT_STORE_ENV,
            })
        });
    let generation = state
        .get("current_sequence")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or_default();
    let phase = if state
        .get("state")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|state| state == "not_initialized")
    {
        "Degraded"
    } else {
        "Running"
    };
    Some(Resource {
        r#type: "ResourceEventStore".into(),
        id: "current".into(),
        name: "current".into(),
        phase: phase.into(),
        spec_json: serde_json::json!({
            "spec": {
                "backend": "bounded-jsonl",
                "resume_token_prefix": "machine-resource-events:",
                "resume_token_contract": "machine-resource-events:<last-seen-sequence>",
                "watch_mode": "inotify-directory-wakeup-with-cursor-replay",
                "history_index_path": MACHINE_RESOURCE_EVENTS_INDEX_PATH,
                "persistent_mirror_env": PERSISTENT_EVENT_STORE_ENV,
                "compaction_policy": {
                    "strategy": "single_rotation",
                    "retention_scope": "current_boot",
                },
            },
            "status": {
                "journal": state,
                "history_index": history_index,
                "persistent_mirror": persistent_mirror,
            },
            "metadata": {
                "generation": generation,
                "controller_owner": "ResourceEventJournal",
            }
        })
        .to_string(),
        namespace: String::new(),
        generation,
        labels: std::collections::HashMap::new(),
    })
}

fn read_resource_event_store_file(filename: &str, runtime_path: &str) -> std::io::Result<String> {
    std::fs::read_to_string(runtime_path).or_else(|runtime_error| {
        persistent_event_store_dir()
            .map(|dir| std::fs::read_to_string(dir.join(filename)))
            .unwrap_or(Err(runtime_error))
    })
}

fn persistent_event_store_dir() -> Option<std::path::PathBuf> {
    std::env::var(PERSISTENT_EVENT_STORE_ENV)
        .ok()
        .map(|value| std::path::PathBuf::from(value.trim()))
        .filter(|path| !path.as_os_str().is_empty())
}

fn machine_resource_to_proto(resource: MachineResourceSnapshot) -> Resource {
    let kind = resource_kind_label(&resource.kind).to_string();
    let phase = phase_label(&resource.phase).to_string();
    let status = resource.status.or(resource.details);
    let spec_json = serde_json::json!({
        "spec": resource.spec,
        "status": status,
        "metadata": {
            "generation": resource.generation,
            "controller_owner": resource.controller_owner,
            "observed_at": resource.observed_at,
            "last_transition_at": if resource.last_transition_at.is_empty() {
                serde_json::Value::Null
            } else {
                serde_json::Value::String(resource.last_transition_at.clone())
            },
            "history": resource.history.iter().map(|event| serde_json::json!({
                "observed_at": event.observed_at,
                "phase": phase_label(&event.phase),
                "reason": event.reason,
            })).collect::<Vec<_>>(),
            "conditions": resource.conditions.iter().map(|condition| serde_json::json!({
                "type": condition.type_,
                "status": condition.status,
                "reason": condition.reason,
                "message": condition.message,
                "last_transition_at": condition.last_transition_at,
            })).collect::<Vec<_>>(),
        },
        "dependencies": resource.dependencies.iter().map(|dep| serde_json::json!({
            "kind": resource_kind_label(&dep.resource.kind),
            "name": dep.resource.name,
            "required_phase": phase_label(&dep.required_phase),
        })).collect::<Vec<_>>(),
        "observed_at": resource.observed_at,
    })
    .to_string();

    Resource {
        r#type: kind,
        id: resource.name.clone(),
        name: resource.name,
        phase,
        spec_json,
        namespace: String::new(),
        generation: resource.generation,
        labels: std::collections::HashMap::new(),
    }
}

fn machine_resource_dependency_edges() -> Vec<katana_proto::resource::DependencyEdge> {
    load_machine_resource_snapshot()
        .into_iter()
        .flat_map(|resource| {
            let controller = format!("{}/{}", resource_kind_label(&resource.kind), resource.name);
            resource.dependencies.into_iter().map(move |dep| {
                katana_proto::resource::DependencyEdge {
                    controller: controller.clone(),
                    kind: "input".to_string(),
                    resource_type: format!(
                        "{}/{}:{}",
                        resource_kind_label(&dep.resource.kind),
                        dep.resource.name,
                        phase_label(&dep.required_phase)
                    ),
                }
            })
        })
        .collect()
}

fn is_machine_resource_kind(kind: &str) -> bool {
    matches!(
        normalize_resource_kind(kind),
        "machineresource"
            | "machineconfig"
            | "bootmetadata"
            | "bootmeasurement"
            | "service"
            | "networklink"
            | "networkaddress"
            | "networklease"
            | "statedisk"
            | "pkiidentity"
            | "runtimestatus"
            | "runtimeclass"
            | "factoryartifact"
            | "upgradehealthpolicy"
            | "extensionstatus"
            | "resourceeventstore"
    )
}

fn normalize_resource_kind(kind: &str) -> &str {
    match kind {
        "MachineResource" | "MachineResources" | "machine_resource" | "machineresource"
        | "machineresources" | "resources" => "machineresource",
        "MachineConfig" | "machine_config" | "machineconfig" => "machineconfig",
        "BootMetadata" | "boot_metadata" | "bootmetadata" => "bootmetadata",
        "BootMeasurement" | "boot_measurement" | "bootmeasurement" => "bootmeasurement",
        "Service" | "service" => "service",
        "NetworkLink" | "network_link" | "networklink" => "networklink",
        "NetworkAddress" | "network_address" | "networkaddress" => "networkaddress",
        "NetworkLease" | "network_lease" | "networklease" => "networklease",
        "StateDisk" | "state_disk" | "statedisk" => "statedisk",
        "PkiIdentity" | "pki_identity" | "pkiidentity" | "PKIIdentity" => "pkiidentity",
        "RuntimeStatus" | "runtime_status" | "runtimestatus" => "runtimestatus",
        "RuntimeClass" | "runtime_class" | "runtimeclass" => "runtimeclass",
        "FactoryArtifact" | "factory_artifact" | "factoryartifact" => "factoryartifact",
        "UpgradeHealthPolicy" | "upgrade_health_policy" | "upgradehealthpolicy" => {
            "upgradehealthpolicy"
        }
        "ExtensionStatus" | "extension_status" | "extensionstatus" => "extensionstatus",
        "ResourceEventStore" | "resource_event_store" | "resourceeventstore" => {
            "resourceeventstore"
        }
        other => other,
    }
}

fn resource_kind_label(kind: &str) -> &'static str {
    match normalize_resource_kind(kind) {
        "machineresource" => "MachineResource",
        "machineconfig" => "MachineConfig",
        "bootmetadata" => "BootMetadata",
        "bootmeasurement" => "BootMeasurement",
        "service" => "Service",
        "networklink" => "NetworkLink",
        "networkaddress" => "NetworkAddress",
        "networklease" => "NetworkLease",
        "statedisk" => "StateDisk",
        "pkiidentity" => "PkiIdentity",
        "runtimestatus" => "RuntimeStatus",
        "runtimeclass" => "RuntimeClass",
        "factoryartifact" => "FactoryArtifact",
        "upgradehealthpolicy" => "UpgradeHealthPolicy",
        "extensionstatus" => "ExtensionStatus",
        "resourceeventstore" => "ResourceEventStore",
        _ => "Unknown",
    }
}

fn phase_label(phase: &str) -> &'static str {
    match phase {
        "pending" | "Pending" => "Pending",
        "running" | "Running" => "Running",
        "reconciling" | "Reconciling" => "Reconciling",
        "degraded" | "Degraded" => "Degraded",
        "failed" | "Failed" => "Failed",
        "stopped" | "Stopped" => "Stopped",
        _ => "Unknown",
    }
}

/// Read IO PSI avg10 values from `/proc/pressure/io`.
/// Returns `(some_avg10, full_avg10)`.  Graceful fallback to `(0.0, 0.0)` on
/// pre-4.20 kernels or if the file doesn't exist.
fn read_psi_io() -> (f64, f64) {
    let content = match std::fs::read_to_string("/proc/pressure/io") {
        Ok(c) => c,
        Err(_) => return (0.0, 0.0),
    };
    let extract_avg10 = |line: &str| -> f64 {
        for token in line.split_whitespace() {
            if let Some(v) = token.strip_prefix("avg10=") {
                return v.parse().unwrap_or(0.0);
            }
        }
        0.0
    };
    let mut some = 0.0f64;
    let mut full = 0.0f64;
    for line in content.lines() {
        if line.starts_with("some") {
            some = extract_avg10(line);
        } else if line.starts_with("full") {
            full = extract_avg10(line);
        }
    }
    (some, full)
}

fn pct_to_level(pct: f64) -> i32 {
    if pct >= 95.0 {
        4 // CRITICAL
    } else if pct >= 90.0 {
        3 // HIGH
    } else if pct >= 80.0 {
        2 // MEDIUM
    } else if pct >= 50.0 {
        1 // LOW
    } else {
        0 // NONE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_machine_resource_aliases() {
        assert_eq!(
            normalize_resource_kind("MachineResource"),
            "machineresource"
        );
        assert_eq!(normalize_resource_kind("resources"), "machineresource");
        assert_eq!(normalize_resource_kind("NetworkAddress"), "networkaddress");
        assert_eq!(
            normalize_resource_kind("BootMeasurement"),
            "bootmeasurement"
        );
        assert_eq!(
            normalize_resource_kind("ResourceEventStore"),
            "resourceeventstore"
        );
        assert!(is_machine_resource_kind("MachineResource"));
        assert!(is_machine_resource_kind("BootMeasurement"));
        assert!(is_machine_resource_kind("Service"));
        assert!(is_machine_resource_kind("ResourceEventStore"));
        assert!(!is_machine_resource_kind("Workload"));
    }

    #[test]
    fn merge_resources_prefers_overlay_for_same_key() {
        let base = Resource {
            r#type: "MachineConfig".to_string(),
            id: "current".to_string(),
            name: "current".to_string(),
            phase: "Ready".to_string(),
            spec_json: "{}".to_string(),
            namespace: String::new(),
            generation: 1,
            labels: Default::default(),
        };
        let overlay = Resource {
            phase: "Running".to_string(),
            spec_json: r#"{"status":{"configured":true}}"#.to_string(),
            ..base.clone()
        };

        let merged = merge_resources(vec![base], vec![overlay]);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].phase, "Running");
        assert!(merged[0].spec_json.contains("configured"));
    }

    #[test]
    fn machine_resource_cursor_replays_rotated_tail_before_new_active() {
        let dir = match tempfile::tempdir() {
            Ok(dir) => dir,
            Err(error) => {
                assert!(false, "tempdir: {error}");
                return;
            }
        };
        let active = dir.path().join("machine-resource-events.jsonl");
        let rotated = dir.path().join("machine-resource-events.jsonl.1");
        if let Err(error) = std::fs::write(
            &active,
            format!(
                "{}\n",
                test_journal_event_with_padding(1, "MachineConfig", "current")
            ),
        ) {
            assert!(false, "write initial active: {error}");
            return;
        }

        let mut cursor = MachineResourceJournalCursor::open_at(active.clone(), rotated.clone(), 1);

        if let Err(error) = std::fs::write(
            &active,
            format!(
                "{}\n{}\n",
                test_journal_event_with_padding(1, "MachineConfig", "current"),
                test_journal_event(2, "NetworkAddress", "primary")
            ),
        ) {
            assert!(false, "write expanded active: {error}");
            return;
        }
        if let Err(error) = std::fs::rename(&active, &rotated) {
            assert!(false, "rotate journal: {error}");
            return;
        }
        if let Err(error) = std::fs::write(
            &active,
            format!("{}\n", test_journal_event(3, "Service", "katana-api")),
        ) {
            assert!(false, "write new active: {error}");
            return;
        }

        let first = match cursor.read_next_matching("", "") {
            Ok(Some(event)) => event,
            Ok(None) => {
                assert!(false, "rotated event missing");
                return;
            }
            Err(error) => {
                assert!(false, "read rotated tail: {error}");
                return;
            }
        };
        assert_eq!(first.sequence, 2);
        let Some(first_resource) = first.resource.as_ref() else {
            assert!(false, "first event has no resource");
            return;
        };
        assert_eq!(first_resource.r#type, "NetworkAddress");

        let second = match cursor.read_next_matching("", "") {
            Ok(Some(event)) => event,
            Ok(None) => {
                assert!(false, "active event missing");
                return;
            }
            Err(error) => {
                assert!(false, "read new active: {error}");
                return;
            }
        };
        assert_eq!(second.sequence, 3);
        let Some(second_resource) = second.resource.as_ref() else {
            assert!(false, "second event has no resource");
            return;
        };
        assert_eq!(second_resource.r#type, "Service");
    }

    fn test_journal_event(sequence: u64, kind: &str, name: &str) -> String {
        serde_json::json!({
            "sequence": sequence,
            "resume_token": format!("machine-resource-events:{sequence}"),
            "event_type": "updated",
            "kind": kind,
            "name": name,
            "phase": "Running",
            "generation": sequence,
            "observed_at": "2026-06-16T00:00:00Z"
        })
        .to_string()
    }

    fn test_journal_event_with_padding(sequence: u64, kind: &str, name: &str) -> String {
        let mut value = serde_json::json!({
            "sequence": sequence,
            "resume_token": format!("machine-resource-events:{sequence}"),
            "event_type": "updated",
            "kind": kind,
            "name": name,
            "phase": "Running",
            "generation": sequence,
            "observed_at": "2026-06-16T00:00:00Z"
        });
        value["padding"] = serde_json::json!("x".repeat(4096));
        value.to_string()
    }
}
