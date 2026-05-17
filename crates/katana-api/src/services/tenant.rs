use std::sync::Arc;

use tonic::{Request, Response, Status};

use katana_proto::tenant::tenant_service_server::TenantService;
use katana_proto::tenant::*;
use katana_tenant::TenantManager;

pub struct TenantServiceImpl {
    manager: Arc<TenantManager>,
}

impl TenantServiceImpl {
    pub fn new(manager: Arc<TenantManager>) -> Self {
        Self { manager }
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

        self.manager
            .delete(&r.tenant_id, r.force)
            .await
            .map_err(|e| match &e {
                katana_tenant::TenantError::NotFound { .. } => Status::not_found(e.to_string()),
                _ => Status::internal(e.to_string()),
            })?;

        Ok(Response::new(DeleteTenantResponse {}))
    }

    async fn list_tenants(
        &self,
        _req: Request<ListTenantsRequest>,
    ) -> Result<Response<ListTenantsResponse>, Status> {
        let records = self.manager.list().await;

        let tenants = records
            .into_iter()
            .map(|r| TenantStatus {
                tenant_id: r.id.to_string(),
                name: r.name,
                network_cidr: r.subnet.to_string(),
                vm_count: 0,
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

        let status = TenantStatus {
            tenant_id: record.id.to_string(),
            name: record.name,
            network_cidr: record.subnet.to_string(),
            vm_count: 0,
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
