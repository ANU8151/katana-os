//! Maintenance gRPC service (port 50000, plain gRPC — no TLS).
//!
//! Analogous to Talos's machined maintenance API.  Exposed only until the
//! node is fully bootstrapped; the only surface reachable by an operator
//! who does not yet hold a client certificate.
//!
//! Two RPCs:
//! - `ApplyConfig`  — write machineconfig.yaml; only accepted in maintenance mode.
//! - `GetCACert`    — return the node CA cert PEM; available at any time.

use std::path::PathBuf;

use katana_proto::maintenance::{
    maintenance_service_server::MaintenanceService, ApplyConfigRequest, ApplyConfigResponse,
    GetCaCertRequest, GetCaCertResponse,
};
use tonic::{Request, Response, Status};
use tracing::info;

pub struct MaintenanceServiceImpl {
    ca_path: PathBuf,
    config_path: PathBuf,
}

impl MaintenanceServiceImpl {
    pub fn new(ca_path: PathBuf, config_path: PathBuf) -> Self {
        Self {
            ca_path,
            config_path,
        }
    }

    fn in_maintenance_mode() -> bool {
        std::path::Path::new("/run/katana/maintenance").exists()
    }
}

#[tonic::async_trait]
impl MaintenanceService for MaintenanceServiceImpl {
    async fn get_ca_cert(
        &self,
        req: Request<GetCaCertRequest>,
    ) -> Result<Response<GetCaCertResponse>, Status> {
        let peer = req
            .remote_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "unknown".into());
        let ca_pem = tokio::fs::read_to_string(&self.ca_path)
            .await
            .map_err(|e| Status::internal(format!("CA certificate not available yet: {e}")))?;
        info!(peer, "maintenance: GetCACert");
        Ok(Response::new(GetCaCertResponse {
            ca: ca_pem.into_bytes(),
        }))
    }

    async fn apply_config(
        &self,
        req: Request<ApplyConfigRequest>,
    ) -> Result<Response<ApplyConfigResponse>, Status> {
        if !Self::in_maintenance_mode() {
            return Err(Status::failed_precondition(
                "node is not in maintenance mode — ApplyConfig is only accepted on first boot",
            ));
        }

        let peer = req
            .remote_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "unknown".into());
        let data = req.into_inner().data;

        let yaml = String::from_utf8(data.clone())
            .map_err(|_| Status::invalid_argument("config data is not valid UTF-8"))?;

        // Validate before writing.
        let cfg = katana_common::machine_config::parse_machine_config(&yaml)
            .map_err(|e| Status::invalid_argument(format!("config validation failed: {e}")))?;

        // Atomic write: temp file → rename.
        let tmp = self.config_path.with_extension("yaml.tmp");
        if let Some(parent) = self.config_path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
        }
        tokio::fs::write(&tmp, &data)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        tokio::fs::rename(&tmp, &self.config_path)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        info!(peer, config = %self.config_path.display(), "maintenance: ApplyConfig applied");

        // If machine.install.disk is set, signal katana-init to run the disk installer.
        if let Some(disk) = cfg.machine.install.disk {
            let _ = std::fs::write("/run/katana/install-pending", &disk);
            info!(peer, disk, "maintenance: disk installer triggered");
        }

        Ok(Response::new(ApplyConfigResponse { warnings: vec![] }))
    }
}
