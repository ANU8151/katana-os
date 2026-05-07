//! Maintenance gRPC service (port 50000, plain gRPC — no TLS).
//!
//! Analogous to Talos's machined maintenance API.  Exposed only until the
//! node is fully bootstrapped; the only surface reachable by an operator
//! who does not yet hold a client certificate.
//!
//! Three RPCs:
//! - `ApplyConfig`        — write machineconfig.yaml; only in maintenance mode.
//! - `GetCACert`          — return the node CA cert PEM; always available.
//! - `IssueCertificate`   — issue a signed client cert for mTLS; always available.

use std::path::PathBuf;

use katana_proto::maintenance::{
    maintenance_service_server::MaintenanceService, ApplyConfigRequest, ApplyConfigResponse,
    GetCaCertRequest, GetCaCertResponse, IssueCertificateRequest, IssueCertificateResponse,
};
use tonic::{Request, Response, Status};
use tracing::info;

pub struct MaintenanceServiceImpl {
    ca_path: PathBuf,
    ca_key_path: PathBuf,
    config_path: PathBuf,
}

impl MaintenanceServiceImpl {
    pub fn new(ca_path: PathBuf, ca_key_path: PathBuf, config_path: PathBuf) -> Self {
        Self {
            ca_path,
            ca_key_path,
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

        let cfg = katana_common::machine_config::parse_machine_config(&yaml)
            .map_err(|e| Status::invalid_argument(format!("config validation failed: {e}")))?;

        // Always stage the config to /run/katana/install-config first.
        // /run is mounted as tmpfs early in boot — unconditionally writable on
        // both live ISO and disk-booted nodes.  The installer reads from this
        // path and persists the config to the STATE partition.
        //
        // Also attempt to write to the canonical path (/etc/katana/config.yaml)
        // so that a reboot-after-apply (non-install) path works on disk-booted
        // nodes where STATE is bind-mounted over /etc/katana.
        const INSTALL_CONFIG: &str = "/run/katana/install-config";
        let _ = std::fs::create_dir_all("/run/katana");
        tokio::fs::write(INSTALL_CONFIG, &data)
            .await
            .map_err(|e| Status::internal(format!("cannot stage config to /run/katana: {e}")))?;
        info!(peer, "maintenance: config staged to {INSTALL_CONFIG}");

        let tmp = self.config_path.with_extension("yaml.tmp");
        let wrote_canonical = async {
            if let Some(parent) = self.config_path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(&tmp, &data).await?;
            tokio::fs::rename(&tmp, &self.config_path).await
        }
        .await
        .is_ok();

        if wrote_canonical {
            info!(peer, config = %self.config_path.display(), "maintenance: config saved to canonical path");
        } else {
            info!(peer, "maintenance: /etc/katana read-only (live ISO) — using staged config at {INSTALL_CONFIG}");
        }

        // If config includes an operator CA, remove the self-generated ca.crt so
        // that pki.rs treats the next boot as first-boot and installs the operator CA.
        if cfg.machine.security.ca.is_some() {
            let _ = tokio::fs::remove_file(&self.ca_path).await;
            let _ = tokio::fs::remove_file(&self.ca_key_path).await;
            info!(peer, "maintenance: removed self-generated CA — operator CA will be installed on reboot");

            // Write a persistent flag on the STATE partition so pki.rs installing
            // the operator CA on the next boot (first_boot=true) does NOT trigger
            // maintenance mode — this is a configured reboot, not a genuine first boot.
            let flag_path = self
                .ca_path
                .parent()
                .and_then(|p| p.parent())
                .map(|p| p.join("node-configured"));
            if let Some(flag) = flag_path {
                let _ = tokio::fs::write(flag, b"1").await;
            }
        }

        if let Some(disk) = cfg.machine.install.disk {
            let _ = std::fs::write("/run/katana/install-pending", &disk);
            info!(peer, disk, "maintenance: disk installer triggered");
        } else {
            // Config applied — signal katana-init to reboot so the new config
            // (including any operator CA) takes effect.  Analogous to Talos's
            // apply-config auto-reboot on first boot.
            let _ = std::fs::write("/run/katana/reboot-after-apply", "1");
            info!(peer, "maintenance: reboot-after-apply signalled");
        }

        Ok(Response::new(ApplyConfigResponse { warnings: vec![] }))
    }

    async fn issue_certificate(
        &self,
        req: Request<IssueCertificateRequest>,
    ) -> Result<Response<IssueCertificateResponse>, Status> {
        let peer = req
            .remote_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "unknown".into());
        let params = req.into_inner();

        let client_id = params.client_id.trim().to_string();
        if client_id.is_empty() {
            return Err(Status::invalid_argument("client_id must not be empty"));
        }

        let role = match params.role.as_str() {
            "os:admin" | "os:operator" | "os:reader" => params.role.clone(),
            other => {
                return Err(Status::invalid_argument(format!(
                    "invalid role '{other}': must be os:admin, os:operator, or os:reader"
                )))
            }
        };

        let validity_days = if params.validity_days == 0 {
            365
        } else {
            params.validity_days
        };

        let ca_cert_pem = tokio::fs::read_to_string(&self.ca_path).await.map_err(|e| {
            Status::unavailable(format!("CA cert not ready: {e}"))
        })?;
        let ca_key_pem = tokio::fs::read_to_string(&self.ca_key_path)
            .await
            .map_err(|e| Status::unavailable(format!("CA key not ready: {e}")))?;

        let (client_cert_pem, client_key_pem) =
            crate::certs::issue_client_cert(&ca_key_pem, &ca_cert_pem, &client_id, &role, validity_days)
                .map_err(|e| Status::internal(format!("cert issuance failed: {e}")))?;

        info!(peer, client_id, role, validity_days, "maintenance: IssueCertificate");

        Ok(Response::new(IssueCertificateResponse {
            client_cert_pem: client_cert_pem.into_bytes(),
            client_key_pem: client_key_pem.into_bytes(),
            ca_cert_pem: ca_cert_pem.into_bytes(),
        }))
    }
}
