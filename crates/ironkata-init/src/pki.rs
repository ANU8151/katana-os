use std::fs;
use std::net::IpAddr;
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

/// Bootstrap node PKI.
///
/// - CA (`ca.crt` / `ca.key`): generated once on first boot; never overwritten.
///   This is the stable trust anchor that clients pin via `katactl ctx add`.
///
/// - Leaf certs (`server.crt`, `gateway.crt`): regenerated on **every** boot.
///   This guarantees the SAN always contains the current DHCP-assigned IP, so
///   remote clients can connect by IP regardless of DHCP reassignments.
///
/// Returns `true` on first boot (CA generated), `false` on subsequent boots
/// (CA already present, only leaf certs refreshed).
pub fn bootstrap() -> Result<bool, PkiError> {
    let pki_dir = Path::new(PKI_DIR);

    // PKI dir should exist from STATE mount, but create defensively.
    if !pki_dir.exists() {
        fs::create_dir_all(pki_dir).map_err(|e| PkiError::Write {
            path: PKI_DIR.into(),
            source: e,
        })?;
    }

    let hostname = read_hostname();
    let node_ips = collect_node_ips();

    let first_boot = !pki_dir.join(CA_MARKER).exists();

    if first_boot {
        info!(
            target: "pki",
            hostname = %hostname,
            ip_count = node_ips.len(),
            "first boot — generating node PKI (CA + leaf certs)"
        );
        let pki = ironkata_crypto::pki::generate_node_pki(&hostname, &node_ips)?;
        write_cert(pki_dir.join("ca.crt"), &pki.ca_cert_pem)?;
        write_key(pki_dir.join("ca.key"), &pki.ca_key_pem)?;
        write_cert(pki_dir.join("server.crt"), &pki.server_cert_pem)?;
        write_key(pki_dir.join("server.key"), &pki.server_key_pem)?;
        write_cert(pki_dir.join("gateway.crt"), &pki.gateway_cert_pem)?;
        write_key(pki_dir.join("gateway.key"), &pki.gateway_key_pem)?;
        info!(target: "pki", pki_dir = PKI_DIR, "PKI bootstrap complete");
    } else {
        // CA stays — only regenerate leaf certs so the SAN reflects the current IP.
        // Also check if existing certs are expiring within 30 days.
        let server_cert_pem = fs::read_to_string(pki_dir.join("server.crt")).unwrap_or_default();
        let days_left = ironkata_crypto::pki::cert_expiry_days(&server_cert_pem).unwrap_or(0);
        if days_left < 30 {
            info!(
                target: "pki",
                days_left,
                "leaf cert expires soon — refreshing"
            );
        }
        info!(
            target: "pki",
            hostname = %hostname,
            ip_count = node_ips.len(),
            days_left,
            "refreshing leaf certs with current node IPs"
        );
        let ca_cert_pem =
            fs::read_to_string(pki_dir.join("ca.crt")).map_err(|e| PkiError::Write {
                path: pki_dir.join("ca.crt").display().to_string(),
                source: e,
            })?;
        let ca_key_pem =
            fs::read_to_string(pki_dir.join("ca.key")).map_err(|e| PkiError::Write {
                path: pki_dir.join("ca.key").display().to_string(),
                source: e,
            })?;
        let (server_cert_pem, server_key_pem, gateway_cert_pem, gateway_key_pem) =
            ironkata_crypto::pki::refresh_leaf_certs(
                &hostname,
                &node_ips,
                &ca_cert_pem,
                &ca_key_pem,
            )?;
        write_cert(pki_dir.join("server.crt"), &server_cert_pem)?;
        write_key(pki_dir.join("server.key"), &server_key_pem)?;
        write_cert(pki_dir.join("gateway.crt"), &gateway_cert_pem)?;
        write_key(pki_dir.join("gateway.key"), &gateway_key_pem)?;
        info!(target: "pki", "leaf certs refreshed — mTLS active with current IPs");
    }

    Ok(first_boot)
}

// ── Internal helpers ──────────────────────────────────────────────────────────

/// Enumerate non-loopback interface addresses assigned after DHCP.
///
/// These are added to the server cert SAN so that remote `katactl` clients
/// connecting by IP (e.g. `https://192.168.1.10:50051`) pass TLS verification.
fn collect_node_ips() -> Vec<IpAddr> {
    use nix::sys::socket::SockaddrLike;
    let mut ips = Vec::new();
    if let Ok(addrs) = nix::ifaddrs::getifaddrs() {
        for ifaddr in addrs {
            let is_loopback = ifaddr
                .flags
                .contains(nix::net::if_::InterfaceFlags::IFF_LOOPBACK);
            if is_loopback {
                continue;
            }
            if let Some(addr) = ifaddr.address {
                match addr.family() {
                    Some(nix::sys::socket::AddressFamily::Inet) => {
                        if let Some(s) = addr.as_sockaddr_in() {
                            ips.push(IpAddr::V4(s.ip()));
                        }
                    }
                    Some(nix::sys::socket::AddressFamily::Inet6) => {
                        if let Some(s) = addr.as_sockaddr_in6() {
                            let raw = s.ip();
                            // Skip link-local (fe80::/10)
                            if !raw.is_loopback() && (raw.segments()[0] & 0xffc0 != 0xfe80) {
                                ips.push(IpAddr::V6(raw));
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    if !ips.is_empty() {
        info!(target: "pki", ?ips, "node IPs included in server cert SAN");
    } else {
        warn!(target: "pki", "no non-loopback IPs found — server cert SAN will only cover localhost");
    }
    ips
}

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
