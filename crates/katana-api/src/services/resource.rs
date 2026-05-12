use std::pin::Pin;
use std::sync::Arc;

use futures::Stream;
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

        // First, try the COSI store for this kind.
        let store_entries = self.store.list(&r.r#type).await;
        if !store_entries.is_empty() {
            let resources: Vec<Resource> = store_entries
                .into_iter()
                .filter(|e| r.id.is_empty() || e.key.name == r.id)
                .map(entry_to_proto)
                .collect();
            return Ok(Response::new(GetResourceResponse { resources }));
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
        let edges = self
            .dep_graph
            .iter()
            .map(|e| katana_proto::resource::DependencyEdge {
                controller: e.controller.clone(),
                kind: e.kind.clone(),
                resource_type: e.resource_type.clone(),
            })
            .collect();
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

        // If kind is empty, we watch a synthetic "all" channel — but the store
        // only supports per-kind watches. We use a special sentinel kind "" to
        // mean "subscribe to nothing useful". For a real all-kinds watch the
        // caller should supply a specific kind. Return Unimplemented for empty
        // kind to keep the contract clear.
        if kind.is_empty() {
            return Err(Status::unimplemented(
                "watching all kinds is not yet supported; please specify a kind",
            ));
        }

        let mut rx = self.store.watch(&kind).await;

        let stream = async_stream::stream! {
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

                        let proto_event = match &ctrl_event {
                            katana_controller::ResourceEvent::Created(e) => {
                                ResourceEvent {
                                    event_type: ResourceEventType::ResourceCreated as i32,
                                    resource: Some(entry_to_proto_ref(e)),
                                    old_resource: None,
                                }
                            }
                            katana_controller::ResourceEvent::Updated { old, new } => {
                                ResourceEvent {
                                    event_type: ResourceEventType::ResourceUpdated as i32,
                                    resource: Some(entry_to_proto_ref(new)),
                                    old_resource: Some(entry_to_proto_ref(old)),
                                }
                            }
                            katana_controller::ResourceEvent::Deleted(e) => {
                                ResourceEvent {
                                    event_type: ResourceEventType::ResourceDeleted as i32,
                                    resource: Some(entry_to_proto_ref(e)),
                                    old_resource: None,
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
