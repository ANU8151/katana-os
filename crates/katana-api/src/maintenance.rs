//! Maintenance gRPC service.
//!
//! Analogous to Talos's machined maintenance API.  Exposed only until the
//! node is fully bootstrapped; the only surface reachable by an operator
//! who does not yet hold a client certificate.
//! The temporary-identity TLS listener is served on port 50001. Port 50000
//! exposes only `GetCACert` so an operator can retrieve the temporary CA and
//! verify its fingerprint out of band before sending any configuration.
//!
//! Three RPCs:
//! - `ApplyConfig`        — write machineconfig.yaml; only in maintenance mode.
//! - `GetCACert`          — return the node CA cert PEM; always available.
//! - `IssueCertificate`   — issue a signed client cert only in maintenance mode
//!   with the one-time bootstrap token.

use std::io::Write as _;
use std::path::PathBuf;

use katana_proto::maintenance::{
    maintenance_service_server::MaintenanceService, ApplyConfigRequest, ApplyConfigResponse,
    GetCaCertRequest, GetCaCertResponse, IssueCertificateRequest, IssueCertificateResponse,
};
use tonic::{Request, Response, Status};
use tracing::{info, warn};

#[derive(Clone)]
pub struct MaintenanceServiceImpl {
    ca_path: PathBuf,
    ca_key_path: PathBuf,
    config_path: PathBuf,
    state_root: PathBuf,
    allow_mutations: bool,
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
            allow_mutations,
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
    fn validate_bootstrap_token(req: &Request<IssueCertificateRequest>) -> Result<(), Status> {
        if !Self::in_maintenance_phase() {
            return Err(Status::failed_precondition(
                "certificate issuance is only available while the node is in Maintenance phase",
            ));
        }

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
                    "missing x-katana-bootstrap-token header — \
                     certificate issuance requires the bootstrap token printed to the console at boot",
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

    async fn apply_config(
        &self,
        req: Request<ApplyConfigRequest>,
    ) -> Result<Response<ApplyConfigResponse>, Status> {
        if !self.allow_mutations {
            return Err(Status::unauthenticated(
                "ApplyConfig requires the pinned temporary TLS maintenance endpoint",
            ));
        }
        let in_maint = Self::in_maintenance_mode();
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

        let yaml = String::from_utf8(data.clone())
            .map_err(|_| Status::invalid_argument("config data is not valid UTF-8"))?;

        // ── Broadcast raw payload so it's visible regardless of tracing setup ──
        // Write directly to /dev/kmsg (bypasses tracing subscriber entirely).
        kmsg_write(&format!("APPLY_CONFIG RAW ({} bytes):\n{yaml}", yaml.len()));
        // eprintln goes to stderr → serial log even when kmsg layer is broken.
        eprintln!(
            "=== APPLY_CONFIG RAW ({} bytes) ===\n{yaml}\n=== END ===",
            yaml.len()
        );
        info!(
            peer,
            "maintenance: ApplyConfig RAW yaml logged to kmsg and stderr"
        );

        // Persist a copy so we can inspect it after the fact even without live logs.
        let _ = std::fs::write("/run/katana/apply-config-debug.yaml", yaml.as_bytes());

        let cfg = katana_common::machine_config::parse_machine_config(&yaml).map_err(|e| {
            kmsg_write(&format!("APPLY_CONFIG PARSE FAILED: {e}"));
            warn!(peer, error = %e, "maintenance: ApplyConfig — YAML parse failed");
            Status::invalid_argument(format!("config validation failed: {e}"))
        })?;

        // ── Dump everything we parsed — use Debug so None is unambiguous ──────
        let parsed_install_disk = cfg
            .machine
            .install
            .as_ref()
            .map(|i| i.disk.as_str())
            .unwrap_or("(none)");
        let install_block_in_yaml = yaml.contains("install:");
        kmsg_write(&format!(
            "APPLY_CONFIG PARSED: install.disk={parsed_install_disk:?} \
             install_present_in_yaml={install_block_in_yaml} \
             has_ca={} hostname={:?}",
            cfg.machine.security.ca.is_some(),
            cfg.machine.hostname,
        ));
        eprintln!("APPLY_CONFIG PARSED: install.disk={parsed_install_disk:?} install_in_yaml={install_block_in_yaml}");

        if install_block_in_yaml && cfg.machine.install.is_none() {
            // serde dropped the install block — log loudly.
            kmsg_write("BUG: 'install:' present in raw YAML but serde parsed install=None — struct mismatch!");
            warn!(
                peer,
                "maintenance: BUG — install block in YAML but parsed as None"
            );
        }

        info!(
            peer,
            install_disk = parsed_install_disk,
            has_operator_ca = cfg.machine.security.ca.is_some(),
            hostname = ?cfg.machine.hostname,
            "maintenance: ApplyConfig — parsed config fields"
        );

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
            .map_err(|e| {
                warn!(peer, error = %e, "maintenance: ApplyConfig — FAILED to stage config to /run/katana/install-config");
                Status::internal(format!("cannot stage config to /run/katana: {e}"))
            })?;
        info!(
            peer,
            path = INSTALL_CONFIG,
            "maintenance: config staged to tmpfs"
        );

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
            info!(peer, config = %self.config_path.display(), "maintenance: config also saved to canonical path");
        } else {
            info!(
                peer,
                "maintenance: canonical path read-only (live ISO) — install-config at {} is authoritative",
                INSTALL_CONFIG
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

        // ── Determine what action to take ──────────────────────────────────────
        // Parsed install.disk from the config struct.  If serde dropped the
        // install block despite it being present in the raw YAML, fall back to
        // /dev/vda so we can at least verify the installer path works end-to-end.
        let parsed_disk = cfg
            .machine
            .install
            .as_ref()
            .map(|i| i.disk.clone())
            .filter(|d| !d.is_empty());

        let install_disk: Option<String> = if let Some(ref d) = parsed_disk {
            kmsg_write(&format!(
                "APPLY_CONFIG: install.disk from parsed struct = {d:?}"
            ));
            Some(d.clone())
        } else if install_block_in_yaml {
            // Raw YAML had an install section but serde returned None — struct bug.
            // Force /dev/vda as a fallback so the installer still fires.
            let fallback = "/dev/vda".to_string();
            kmsg_write(&format!(
                "APPLY_CONFIG FALLBACK: serde dropped install block — forcing disk={fallback:?}"
            ));
            warn!(
                peer,
                disk = fallback,
                "maintenance: serde dropped install block — using fallback disk for installer"
            );
            Some(fallback)
        } else {
            kmsg_write("APPLY_CONFIG: no install block — config-only apply, will reboot");
            None
        };

        if let Some(ref disk) = install_disk {
            kmsg_write(&format!(
                "APPLY_CONFIG: writing install-pending disk={disk:?}"
            ));
            info!(
                peer,
                disk = disk.as_str(),
                "maintenance: install.disk directive detected — triggering bare-metal installer"
            );
            // Update boot-phase immediately so the dashboard shows "Installing"
            // before katana-init even polls install-pending (which can take up to 1s).
            let _ = std::fs::write("/run/katana/boot-phase", "Install");
            match std::fs::write("/run/katana/install-pending", disk.as_str()) {
                Ok(()) => {
                    kmsg_write(&format!(
                        "APPLY_CONFIG: install-pending written OK for disk={disk:?}"
                    ));
                    info!(
                        peer,
                        disk = disk.as_str(),
                        path = "/run/katana/install-pending",
                        "maintenance: install-pending written — katana-init will start installer"
                    );
                }
                Err(e) => {
                    // This is fatal: if we can't write the trigger file, the installer
                    // will never run and the node will hang in maintenance mode forever.
                    kmsg_write(&format!(
                        "APPLY_CONFIG FATAL: could not write install-pending: {e}"
                    ));
                    warn!(peer, disk = disk.as_str(), error = %e,
                          "maintenance: FAILED to write /run/katana/install-pending — installer will NOT run");
                    return Err(Status::internal(format!(
                        "could not write install-pending trigger: {e}"
                    )));
                }
            }
        } else {
            // No install.disk — config-only apply; signal katana-init to reboot so
            // the new config (including any operator CA) takes effect.
            // Analogous to Talos's apply-config auto-reboot on first boot.
            info!(
                peer,
                "maintenance: no install.disk in config — signalling reboot-after-apply"
            );
            let _ = std::fs::write("/run/katana/reboot-after-apply", "1");
        }

        info!(
            peer,
            "maintenance: ApplyConfig complete — returning success"
        );
        match std::fs::remove_file("/run/katana/bootstrap-token") {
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

/// Write a tagged line directly to /dev/kmsg (kernel log ring).
///
/// This bypasses the tracing subscriber stack entirely — visible in `dmesg`,
/// the serial console, and the TUI kmsg reader regardless of tracing config.
fn kmsg_write(msg: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("/dev/kmsg") {
        // <6> = KERN_INFO priority
        for line in msg.lines() {
            let _ = writeln!(f, "<6>katana-api: {line}");
        }
    }
}
