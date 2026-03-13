use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use thiserror::Error;
use tracing::{info, warn};

const PKI_DIR: &str = "/var/lib/ironkata/pki";
const CA_MARKER: &str = "ca.crt";

#[derive(Debug, Error)]
pub enum PkiError {
    #[error("cert generation: {0}")]
    Generate(#[from] anyhow::Error),
    #[error("write {path}: {source}")]
    Write {
        path: String,
        source: std::io::Error,
    },
}

/// Bootstrap node PKI on first boot.
///
/// Idempotent: if `PKI_DIR/ca.crt` already exists the function returns `false`
/// immediately. On first boot it generates:
/// - `ca.crt` / `ca.key`       — self-signed 10-year root CA
/// - `server.crt` / `server.key` — ironkata-api gRPC cert (1 year)
/// - `gateway.crt` / `gateway.key` — ironkata-gateway L7 proxy cert (1 year)
///
/// Returns `true` if certs were generated, `false` if already present.
pub fn bootstrap() -> Result<bool, PkiError> {
    let pki_dir = Path::new(PKI_DIR);

    if pki_dir.join(CA_MARKER).exists() {
        info!(target: "pki", "PKI already bootstrapped — skipping");
        return Ok(false);
    }

    // PKI dir should exist from STATE mount, but create defensively.
    if !pki_dir.exists() {
        fs::create_dir_all(pki_dir).map_err(|e| PkiError::Write {
            path: PKI_DIR.into(),
            source: e,
        })?;
    }

    let hostname = read_hostname();
    info!(target: "pki", hostname = %hostname, "generating node PKI");

    let pki = ironkata_crypto::pki::generate_node_pki(&hostname)?;

    write_cert(pki_dir.join("ca.crt"), &pki.ca_cert_pem)?;
    write_key(pki_dir.join("ca.key"), &pki.ca_key_pem)?;
    write_cert(pki_dir.join("server.crt"), &pki.server_cert_pem)?;
    write_key(pki_dir.join("server.key"), &pki.server_key_pem)?;
    write_cert(pki_dir.join("gateway.crt"), &pki.gateway_cert_pem)?;
    write_key(pki_dir.join("gateway.key"), &pki.gateway_key_pem)?;

    info!(
        target: "pki",
        pki_dir = PKI_DIR,
        "PKI bootstrap complete — restart will enable mTLS"
    );

    Ok(true)
}

// ── Internal helpers ──────────────────────────────────────────────────────────

fn read_hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "ironkata-node".to_string())
}

fn write_cert(path: PathBuf, pem: &str) -> Result<(), PkiError> {
    fs::write(&path, pem.as_bytes()).map_err(|e| PkiError::Write {
        path: path.display().to_string(),
        source: e,
    })?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).map_err(|e| PkiError::Write {
        path: path.display().to_string(),
        source: e,
    })?;
    Ok(())
}

fn write_key(path: PathBuf, pem: &str) -> Result<(), PkiError> {
    // Write with 0o600 from the start — never world-readable even briefly.
    fs::write(&path, pem.as_bytes()).map_err(|e| PkiError::Write {
        path: path.display().to_string(),
        source: e,
    })?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).map_err(|e| PkiError::Write {
        path: path.display().to_string(),
        source: e,
    })?;

    // Warn if permissions couldn't restrict visibility (e.g., non-Unix FS).
    if let Ok(meta) = fs::metadata(&path) {
        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o600 {
            warn!(
                target: "pki",
                path = %path.display(),
                actual_mode = format!("{mode:04o}"),
                "key file permissions not 0600 — filesystem may not support Unix permissions"
            );
        }
    }

    Ok(())
}
