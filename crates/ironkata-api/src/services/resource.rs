use std::sync::Arc;

use tonic::{Request, Response, Status};

use ironkata_controller::DependencyEdge;
use ironkata_proto::resource::resource_service_server::ResourceService;
use ironkata_proto::resource::*;
use ironkata_runtime::RuntimeManager;
use ironkata_scheduler::ResourceScheduler;
use ironkata_storage::StorageManager;
use ironkata_tenant::TenantManager;

pub struct ResourceServiceImpl {
    scheduler: Arc<ResourceScheduler>,
    runtime: Arc<RuntimeManager>,
    tenant: Arc<TenantManager>,
    storage: Arc<StorageManager>,
    /// Snapshot of the controller dependency graph collected at startup.
    dep_graph: Vec<DependencyEdge>,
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
        }
    }

    pub fn with_dep_graph(mut self, edges: Vec<DependencyEdge>) -> Self {
        self.dep_graph = edges;
        self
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

        let quota = self
            .scheduler
            .get_tenant_quota(&r.tenant_id)
            .await
            .map_err(|e| Status::not_found(e.to_string()))?;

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

        Ok(Response::new(ResourcePressureResponse {
            cpu_pressure: pct_to_level(cpu_pct),
            memory_pressure: pct_to_level(mem_pct),
            io_pressure: 0,
            cpu_some_avg10: cpu_pct as f32,
            memory_some_avg10: mem_pct as f32,
            io_some_avg10: 0.0,
        }))
    }

    async fn get_resource(
        &self,
        req: Request<GetResourceRequest>,
    ) -> Result<Response<GetResourceResponse>, Status> {
        let r = req.into_inner();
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
            .map(|e| ironkata_proto::resource::DependencyEdge {
                controller: e.controller.clone(),
                kind: e.kind.clone(),
                resource_type: e.resource_type.clone(),
            })
            .collect();
        Ok(Response::new(InspectDepsResponse { edges }))
    }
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
