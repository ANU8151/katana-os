//! Maintenance gRPC service.
//!
//! Analogous to Talos's machined maintenance API.  Exposed only until the
//! node is fully bootstrapped; the only surface reachable by an operator
//! who does not yet hold a client certificate.
//! The temporary-identity TLS listener is served on port 50001. Port 50000
//! exposes only `GetCACert` so an operator can retrieve the temporary CA and
//! verify its fingerprint out of band before sending any configuration.
//!
//! RPCs:
//! - `ApplyConfig`        — write machineconfig.yaml; only in maintenance mode.
//! - `ApplyConfiguration` — validate and queue declarative provisioning.
//! - `GetCACert`          — return the node CA cert PEM; always available.
//! - `IssueCertificate`   — issue a signed client cert only in maintenance mode
//!   with the one-time bootstrap token.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use katana_platform::machine_config::{
    install_queued, MachineConfig, PendingInstall, INSTALL_PENDING_PATH,
};
use katana_proto::machine::ApplyMode;
use katana_proto::maintenance::{
    maintenance_service_server::MaintenanceService, ApplyConfigRequest, ApplyConfigResponse,
    ApplyConfigurationRequest, ApplyConfigurationResponse, GetCaCertRequest, GetCaCertResponse,
    IssueCertificateRequest, IssueCertificateResponse,
};
use tonic::{Request, Response, Status};
use tracing::{info, warn};

#[derive(Clone)]
pub struct MaintenanceServiceImpl {
    ca_path: PathBuf,
    ca_key_path: PathBuf,
    config_path: PathBuf,
    state_root: PathBuf,
    run_dir: PathBuf,
    allow_mutations: bool,
    apply_lock: Arc<tokio::sync::Mutex<()>>,
}

impl MaintenanceServiceImpl {
    pub fn new(
        ca_path: PathBuf,
        ca_key_path: PathBuf,
        config_path: PathBuf,
        state_root: PathBuf,
        allow_mutations: bool,
    ) -> Self {
        Self {
            ca_path,
            ca_key_path,
            config_path,
            state_root,
            run_dir: PathBuf::from("/run/katana"),
            allow_mutations,
            apply_lock: Arc::default(),
        }
    }

    fn in_maintenance_mode() -> bool {
        std::path::Path::new("/run/katana/maintenance").exists()
    }

    fn in_maintenance_phase() -> bool {
        Self::in_maintenance_mode()
            && std::fs::read_to_string("/run/katana/boot-phase")
                .map(|phase| phase.trim() == "Maintenance")
                .unwrap_or(false)
    }

    #[allow(clippy::result_large_err)]
    fn validate_bootstrap_token<T>(req: &Request<T>) -> Result<(), Status> {
        let expected = std::fs::read_to_string("/run/katana/bootstrap-token")
            .map_err(|_| Status::failed_precondition("bootstrap token is not available"))?;
        let expected = expected.trim();
        if expected.is_empty() {
            return Err(Status::failed_precondition("bootstrap token is empty"));
        }

        let provided = req
            .metadata()
            .get("x-katana-bootstrap-token")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                Status::unauthenticated(
                    "missing x-katana-bootstrap-token header with the token printed at boot",
                )
            })?;

        if provided != expected {
            return Err(Status::permission_denied("invalid bootstrap token"));
        }

        Ok(())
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

    async fn apply_configuration(
        &self,
        req: Request<ApplyConfigurationRequest>,
    ) -> Result<Response<ApplyConfigurationResponse>, Status> {
        if !self.allow_mutations {
            return Err(Status::unauthenticated(
                "ApplyConfiguration requires the pinned temporary TLS maintenance endpoint",
            ));
        }
        let _guard = self.apply_lock.lock().await;
        require_install_idle()?;
        if !Self::in_maintenance_phase() {
            return Err(Status::failed_precondition(
                "initial provisioning requires Maintenance",
            ));
        }
        Self::validate_bootstrap_token(&req)?;

        let params = req.into_inner();
        let mode = ApplyMode::try_from(params.mode)
            .ok()
            .filter(|mode| *mode != ApplyMode::Staged)
            .ok_or_else(|| {
                Status::invalid_argument("expected AUTO, NO_REBOOT, REBOOT or DRY_RUN")
            })?;
        let yaml = std::str::from_utf8(&params.data)
            .map_err(|_| Status::invalid_argument("config data is not valid UTF-8"))?;
        let config: MachineConfig = serde_yaml::from_str(yaml)
            .map_err(|_| Status::invalid_argument("invalid provisioning YAML or schema"))?;
        config
            .validate()
            .map_err(|_| Status::invalid_argument("provisioning validation failed"))?;
        let diagnostics = vec![format!(
            "Validated v1alpha1 configuration and install disk {}",
            config.machine.install.disk,
        )];
        if mode == ApplyMode::DryRun {
            return Ok(Response::new(ApplyConfigurationResponse {
                status: "DryRunValidated".into(),
                diagnostics,
            }));
        }

        let pending = PendingInstall {
            config,
            apply_mode: mode.as_str_name().to_owned(),
            requested_at_unix_secs: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|e| Status::internal(format!("read request timestamp: {e}")))?
                .as_secs(),
        };
        // Publishing the marker commits the Installing stage. PID 1 publishes
        // that stage through the sequencer when it observes the marker.
        write_pending_install(&pending)
            .map_err(|e| Status::internal(format!("queue install request: {e}")))?;

        Ok(Response::new(ApplyConfigurationResponse {
            status: "Installing".into(),
            diagnostics,
        }))
    }

    async fn apply_config(
        &self,
        req: Request<ApplyConfigRequest>,
    ) -> Result<Response<ApplyConfigResponse>, Status> {
        if !self.allow_mutations {
            return Err(Status::unauthenticated(
                "ApplyConfig requires the pinned temporary TLS maintenance endpoint",
            ));
        }
        let _guard = self.apply_lock.lock().await;
        require_install_idle()?;
        let in_maint = self.run_dir.join("maintenance").exists();
        if !in_maint {
            // Log before rejecting so we can see the RPC arrived.
            warn!("ApplyConfig rejected: /run/katana/maintenance does not exist — node is not in maintenance mode");
            return Err(Status::failed_precondition(
                "node is not in maintenance mode — ApplyConfig is only accepted on first boot",
            ));
        }

        let peer = req
            .remote_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "unknown".into());
        let data = req.into_inner().data;

        info!(
            peer,
            bytes = data.len(),
            "maintenance: ApplyConfig received"
        );

        // Deserializer diagnostics may echo the offending value. Neither the
        // request nor arbitrary diagnostics may reach logs or the RPC status.
        let yaml = std::str::from_utf8(&data)
            .map_err(|_| Status::invalid_argument("config data is not valid UTF-8"))?;
        let cfg = katana_common::machine_config::parse_machine_config(yaml)
            .map_err(|_| Status::invalid_argument("invalid MachineConfig YAML or schema"))?;
        katana_common::machine_config::validate(&cfg)
            .map_err(|_| Status::invalid_argument("MachineConfig validation failed"))?;
        let install_disk = cfg.machine.install.as_ref().map(|i| i.disk.as_str());
        if install_disk.is_none() && yaml.contains("install:") {
            return Err(Status::invalid_argument("unrecognized install block"));
        }

        // Always stage the config to /run/katana/install-config first.
        // /run is mounted as tmpfs early in boot — unconditionally writable on
        // both live ISO and disk-booted nodes.  The installer reads from this
        // path and persists the config to the STATE partition.
        //
        // Also attempt to write to the canonical path (/etc/katana/config.yaml)
        // so that a config-only reboot path works on disk-booted
        // nodes where STATE is bind-mounted over /etc/katana.
        write_private_config(&self.run_dir.join("install-config"), &data)
            .map_err(|_| Status::internal("cannot stage machine configuration"))?;
        let wrote_canonical = write_private_config(&self.config_path, &data).is_ok();

        if wrote_canonical {
            info!(peer, config = %self.config_path.display(), "maintenance: config also saved to canonical path");
        } else {
            info!(
                peer,
                "maintenance: canonical path read-only (live ISO) — install-config at {} is authoritative",
                katana_common::machine_config::INSTALL_CONFIG_PATH
            );
        }

        // If config includes an operator CA, remove the self-generated ca.crt so
        // that pki.rs treats the next boot as first-boot and installs the operator CA.
        if cfg.machine.security.ca.is_some() {
            info!(peer, ca_path = %self.ca_path.display(), "maintenance: removing self-generated CA (operator CA will replace it on reboot)");
            if let Err(e) = tokio::fs::remove_file(&self.ca_path).await {
                warn!(peer, error = %e, ca = %self.ca_path.display(), "maintenance: could not remove ca.crt (non-fatal)");
            }
            if let Err(e) = tokio::fs::remove_file(&self.ca_key_path).await {
                warn!(peer, error = %e, key = %self.ca_key_path.display(), "maintenance: could not remove ca.key (non-fatal)");
            }

            // Write a persistent flag on the STATE partition so pki.rs installing
            // the operator CA on the next boot (first_boot=true) does NOT trigger
            // maintenance mode — this is a configured reboot, not a genuine first boot.
            let flag_path = self.state_root.join("node-configured");
            {
                match tokio::fs::write(&flag_path, b"1").await {
                    Ok(()) => {
                        info!(peer, path = %flag_path.display(), "maintenance: node-configured flag written")
                    }
                    Err(e) => {
                        warn!(peer, error = %e, path = %flag_path.display(), "maintenance: could not write node-configured flag (non-fatal for live ISO)")
                    }
                }
            }
        }

        if let Some(disk) = install_disk {
            info!(peer, "maintenance: queueing validated install");
            // Update boot-phase immediately so the dashboard shows "Installing"
            // while PID1 receives the typed install command.
            let _ = std::fs::write(self.run_dir.join("boot-phase"), "Install");
            let response = crate::services::machine::init_ctl_send_at(
                &self.run_dir.join("init.sock"),
                "install",
                Some(disk),
            )
            .await?;
            if !response.contains(r#""ok":true"#) {
                return Err(Status::internal("PID1 rejected install request"));
            }
            info!(peer, "maintenance: typed install command queued in PID1");
        } else {
            // No install.disk — config-only apply; signal katana-init to reboot so
            // the new config (including any operator CA) takes effect.
            // Analogous to Talos's apply-config auto-reboot on first boot.
            info!(
                peer,
                "maintenance: no install.disk in config — queueing typed PID1 reboot"
            );
            let response = crate::services::machine::init_ctl_send_at(
                &self.run_dir.join("init.sock"),
                "reboot",
                None,
            )
            .await?;
            if !response.contains(r#""ok":true"#) {
                return Err(Status::internal("PID1 rejected reboot request"));
            }
        }

        info!(
            peer,
            "maintenance: ApplyConfig complete — returning success"
        );
        match std::fs::remove_file(self.run_dir.join("bootstrap-token")) {
            Ok(()) => info!(peer, "maintenance: bootstrap token revoked"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                info!(peer, "maintenance: bootstrap token already absent")
            }
            Err(e) => {
                warn!(peer, error = %e, "maintenance: FAILED to revoke bootstrap token");
                return Err(Status::internal(format!(
                    "config applied but bootstrap token could not be revoked: {e}"
                )));
            }
        }
        Ok(Response::new(ApplyConfigResponse { warnings: vec![] }))
    }

    async fn issue_certificate(
        &self,
        req: Request<IssueCertificateRequest>,
    ) -> Result<Response<IssueCertificateResponse>, Status> {
        if !self.allow_mutations {
            return Err(Status::unauthenticated(
                "IssueCertificate requires the pinned temporary TLS maintenance endpoint",
            ));
        }
        let peer = req
            .remote_addr()
            .map(|a| a.to_string())
            .unwrap_or_else(|| "unknown".into());
        let _guard = self.apply_lock.lock().await;
        require_install_idle()?;
        if !Self::in_maintenance_phase() {
            return Err(Status::failed_precondition(
                "certificate issuance is only available while the node is in Maintenance phase",
            ));
        }
        Self::validate_bootstrap_token(&req)?;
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

        let ca_cert_pem = tokio::fs::read_to_string(&self.ca_path)
            .await
            .map_err(|e| Status::unavailable(format!("CA cert not ready: {e}")))?;
        let ca_key_pem = tokio::fs::read_to_string(&self.ca_key_path)
            .await
            .map_err(|e| Status::unavailable(format!("CA key not ready: {e}")))?;

        let (client_cert_pem, client_key_pem) = crate::certs::issue_client_cert(
            &ca_key_pem,
            &ca_cert_pem,
            &client_id,
            &role,
            validity_days,
        )
        .map_err(|e| Status::internal(format!("cert issuance failed: {e}")))?;

        info!(
            peer,
            client_id, role, validity_days, "maintenance: IssueCertificate"
        );

        Ok(Response::new(IssueCertificateResponse {
            client_cert_pem: client_cert_pem.into_bytes(),
            client_key_pem: client_key_pem.into_bytes(),
            ca_cert_pem: ca_cert_pem.into_bytes(),
        }))
    }
}

#[allow(clippy::result_large_err)]
fn require_install_idle() -> Result<(), Status> {
    match install_queued() {
        Ok(false) => Ok(()),
        Ok(true) => Err(Status::failed_precondition(
            "initial provisioning is already queued",
        )),
        Err(e) => Err(Status::internal(format!("read install status: {e}"))),
    }
}

fn write_pending_install(pending: &PendingInstall) -> std::io::Result<()> {
    let path = Path::new(INSTALL_PENDING_PATH);
    let run_dir = Path::new("/run/katana");
    let directory = std::fs::File::open(run_dir)?;
    let mut tmp = tempfile::Builder::new()
        .suffix(".tmp")
        .tempfile_in(run_dir)?;
    serde_json::to_writer(&mut tmp, pending)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    directory.sync_all()
}

fn write_private_config(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(parent)?;
    // NamedTempFile creates the replacement with mode 0600 from the start.
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

#[cfg(test)]
mod tests;
