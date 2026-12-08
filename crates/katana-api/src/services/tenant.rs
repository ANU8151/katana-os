use std::sync::Arc;

use tonic::{Request, Response, Status};

use katana_proto::tenant::tenant_service_server::TenantService;
use katana_proto::tenant::*;
use katana_runtime::runtime::WorkloadSummary;
use katana_runtime::RuntimeManager;
use katana_tenant::TenantManager;

pub struct TenantServiceImpl {
    manager: Arc<TenantManager>,
    runtime: Arc<RuntimeManager>,
    gateway: Arc<katana_gateway::RuleEngine>,
}

impl TenantServiceImpl {
    pub fn new(
        manager: Arc<TenantManager>,
        runtime: Arc<RuntimeManager>,
        gateway: Arc<katana_gateway::RuleEngine>,
    ) -> Self {
        Self {
            manager,
            runtime,
            gateway,
        }
    }
}

#[tonic::async_trait]
impl TenantService for TenantServiceImpl {
    async fn create_tenant(
        &self,
        req: Request<CreateTenantRequest>,
    ) -> Result<Response<CreateTenantResponse>, Status> {
        let r = req.into_inner();

        let cidr = if r.network_cidr.is_empty() {
            None
        } else {
            Some(r.network_cidr)
        };

        let _lifecycle = self.manager.lock_workload_lifecycle().await;
        let tenant_id = self
            .manager
            .create(
                r.name,
                cidr,
                r.max_vcpus,
                r.max_memory_mb,
                r.max_storage_gib,
            )
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(CreateTenantResponse { tenant_id }))
    }

    async fn delete_tenant(
        &self,
        req: Request<DeleteTenantRequest>,
    ) -> Result<Response<DeleteTenantResponse>, Status> {
        let r = req.into_inner();

        let manager = Arc::clone(&self.manager);
        let runtime = Arc::clone(&self.runtime);
        let gateway = Arc::clone(&self.gateway);
        tokio::spawn(async move {
            let _lifecycle = manager.lock_workload_lifecycle().await;
            let tenant = manager
                .get_status(&r.tenant_id)
                .await
                .map_err(tenant_error)?;
            let id = tenant.id.to_string();
            let workloads = runtime.list_workloads(None).await;
            let workloads: Vec<_> = workloads
                .iter()
                .filter(|workload| belongs_to(workload, &tenant.name, &id))
                .collect();
            if !r.force && !workloads.is_empty() {
                return Err(Status::failed_precondition("tenant still has workloads"));
            }
            for workload in workloads {
                match runtime.delete_workload(&workload.vm_id).await {
                    Ok(())
                    | Err(katana_runtime::error::KatanaRuntimeError::WorkloadNotFound(_)) => {}
                    Err(error) => return Err(Status::internal(error.to_string())),
                }
            }
            gateway
                .remove_tenant(tenant.vni)
                .await
                .map_err(|error| Status::internal(error.to_string()))?;
            manager.delete(&id, r.force).await.map_err(tenant_error)
        })
        .await
        .map_err(|error| Status::internal(error.to_string()))??;

        Ok(Response::new(DeleteTenantResponse {}))
    }

    async fn list_tenants(
        &self,
        _req: Request<ListTenantsRequest>,
    ) -> Result<Response<ListTenantsResponse>, Status> {
        let records = self.manager.list().await;
        let workloads = self.runtime.list_workloads(None).await;

        let tenants = records
            .into_iter()
            .map(|r| TenantStatus {
                tenant_id: r.id.to_string(),
                vm_count: running_count(&workloads, &r.name, &r.id.to_string()),
                name: r.name,
                network_cidr: r.subnet.to_string(),
                cpu_used: 0.0,
                ram_used_gib: 0.0,
                storage_used_gib: 0.0,
                health: store_health_to_proto(r.health),
                max_vcpus: r.max_vcpus,
                max_memory_mb: r.max_memory_mb,
                max_storage_gib: r.max_storage_gib,
            })
            .collect();

        Ok(Response::new(ListTenantsResponse { tenants }))
    }

    async fn get_tenant_status(
        &self,
        req: Request<GetTenantStatusRequest>,
    ) -> Result<Response<GetTenantStatusResponse>, Status> {
        let r = req.into_inner();

        let record = self
            .manager
            .get_status(&r.tenant_id)
            .await
            .map_err(|e| match &e {
                katana_tenant::TenantError::NotFound { .. } => Status::not_found(e.to_string()),
                _ => Status::internal(e.to_string()),
            })?;

        let workloads = self.runtime.list_workloads(None).await;
        let status = TenantStatus {
            tenant_id: record.id.to_string(),
            vm_count: running_count(&workloads, &record.name, &record.id.to_string()),
            name: record.name,
            network_cidr: record.subnet.to_string(),
            cpu_used: 0.0,
            ram_used_gib: 0.0,
            storage_used_gib: 0.0,
            health: store_health_to_proto(record.health),
            max_vcpus: record.max_vcpus,
            max_memory_mb: record.max_memory_mb,
            max_storage_gib: record.max_storage_gib,
        };

        Ok(Response::new(GetTenantStatusResponse {
            status: Some(status),
        }))
    }

    async fn rotate_tenant_key(
        &self,
        req: Request<RotateTenantKeyRequest>,
    ) -> Result<Response<RotateTenantKeyResponse>, Status> {
        let r = req.into_inner();

        let fingerprint = self
            .manager
            .rotate_key(&r.tenant_id)
            .await
            .map_err(|e| match &e {
                katana_tenant::TenantError::NotFound { .. } => Status::not_found(e.to_string()),
                _ => Status::internal(e.to_string()),
            })?;

        Ok(Response::new(RotateTenantKeyResponse {
            new_ca_fingerprint: fingerprint,
        }))
    }
}

fn store_health_to_proto(h: katana_tenant::store::TenantHealth) -> i32 {
    match h {
        katana_tenant::store::TenantHealth::Healthy => 0,
        katana_tenant::store::TenantHealth::Degraded => 1,
        katana_tenant::store::TenantHealth::Failed => 2,
    }
}

pub(super) fn tenant_error(error: katana_tenant::TenantError) -> Status {
    match error {
        katana_tenant::TenantError::NotFound { .. } => Status::not_found(error.to_string()),
        _ => Status::internal(error.to_string()),
    }
}

fn belongs_to(workload: &WorkloadSummary, name: &str, id: &str) -> bool {
    workload.tenant == name || workload.tenant == id
}

fn running_count(workloads: &[WorkloadSummary], name: &str, id: &str) -> u32 {
    workloads
        .iter()
        .filter(|workload| workload.state == "Running" && belongs_to(workload, name, id))
        .count() as u32
}
