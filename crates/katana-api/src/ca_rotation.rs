/// Zero-downtime CA rotation using a dual-trust-store phase protocol.
///
/// Mirrors the Talos Linux CA rotation state machine:
///
/// Phase 1 — AddNewCA:     Add new CA to accepted_cas (both CAs trusted simultaneously)
/// Phase 2 — ReissueLeaf:  Re-issue leaf certs signed by new CA; hot-reload TLS config
/// Phase 3 — SwapPrimary:  New CA becomes primary issuer; old enters accepted_cas only
/// Phase 4 — RemoveOld:    Remove old CA from accepted_cas → rotation complete
///
/// State is persisted to `/var/lib/katana/pki/ca-rotation.json` so rotation
/// can resume after a crash or restart.
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

const STATE_FILE: &str = "/var/lib/katana/pki/ca-rotation.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RotationPhase {
    Idle,
    Phase1AddNewCA,
    Phase2ReissueLeaf,
    Phase3SwapPrimary,
    Phase4RemoveOld,
    Done,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RotationState {
    pub phase: RotationPhase,
    pub new_ca_pem: String,
}

impl RotationState {
    fn load() -> Option<Self> {
        let data = std::fs::read_to_string(STATE_FILE).ok()?;
        serde_json::from_str(&data).ok()
    }

    fn save(&self) {
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::create_dir_all(
                PathBuf::from(STATE_FILE)
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new(".")),
            );
            let _ = std::fs::write(STATE_FILE, json);
        }
    }

    fn clear() {
        let _ = std::fs::remove_file(STATE_FILE);
    }
}

/// Thread-safe list of trusted CA certificates (DER-encoded).
///
/// Used to implement a dual-trust-store: during rotation both the old and the
/// new CA are trusted, preventing any connectivity gap.
#[derive(Clone)]
pub struct AcceptedCAs {
    inner: Arc<RwLock<Vec<Vec<u8>>>>,
}

impl AcceptedCAs {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RwLock::new(Vec::new())),
        }
    }

    pub fn load_from_disk() -> Self {
        let store = Self::new();
        // Load the current primary CA if present.
        if let Ok(pem) = std::fs::read_to_string("/var/lib/katana/pki/ca.crt") {
            store.add_pem(&pem);
        }
        store
    }

    pub fn add_pem(&self, pem: &str) {
        if let Ok(der) = pem_to_der(pem) {
            let Ok(mut guard) = self.inner.write() else {
                warn!("CA rotation accepted_cas lock poisoned; cannot add CA");
                return;
            };
            if !guard.contains(&der) {
                guard.push(der);
            }
        }
    }

    #[allow(dead_code)]
    pub fn remove_pem(&self, pem: &str) {
        if let Ok(der) = pem_to_der(pem) {
            let Ok(mut guard) = self.inner.write() else {
                warn!("CA rotation accepted_cas lock poisoned; cannot remove CA");
                return;
            };
            guard.retain(|c| c != &der);
        }
    }

    #[allow(dead_code)]
    pub fn all_ders(&self) -> Vec<Vec<u8>> {
        self.inner
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_else(|_| {
                warn!("CA rotation accepted_cas lock poisoned; returning empty CA list");
                Vec::new()
            })
    }
}

impl Default for AcceptedCAs {
    fn default() -> Self {
        Self::new()
    }
}

/// Progress callback: (phase_name, message, is_error)
pub type ProgressFn = Box<dyn Fn(&str, &str, bool) + Send + Sync>;

/// Execute the full CA rotation sequence, yielding progress events.
///
/// `accepted_cas` is the live dual-trust-store used by the TLS layer.
/// `progress` is called for each phase transition.
pub async fn rotate_ca(
    new_ca_pem: String,
    new_ca_key_pem: String,
    accepted_cas: AcceptedCAs,
    progress: ProgressFn,
) -> Result<(), String> {
    // Resume or start fresh.
    let mut state = RotationState::load().unwrap_or(RotationState {
        phase: RotationPhase::Idle,
        new_ca_pem: new_ca_pem.clone(),
    });

    if state.phase == RotationPhase::Idle || state.phase == RotationPhase::Done {
        state = RotationState {
            phase: RotationPhase::Phase1AddNewCA,
            new_ca_pem: new_ca_pem.clone(),
        };
        state.save();
    }

    // ── Phase 1: Add new CA to accepted_cas ──────────────────────────────────
    if state.phase == RotationPhase::Phase1AddNewCA {
        progress("Phase1AddNewCA", "adding new CA to dual-trust-store", false);
        accepted_cas.add_pem(&state.new_ca_pem);
        info!("CA rotation phase 1: new CA added to accepted_cas");
        state.phase = RotationPhase::Phase2ReissueLeaf;
        state.save();
    }

    // ── Phase 2: Re-issue leaf certs signed by new CA ─────────────────────────
    if state.phase == RotationPhase::Phase2ReissueLeaf {
        progress(
            "Phase2ReissueLeaf",
            "re-issuing server leaf cert with new CA",
            false,
        );
        match reissue_server_cert(&state.new_ca_pem, &new_ca_key_pem) {
            Ok(()) => {
                info!("CA rotation phase 2: leaf certs re-issued with new CA");
                // Signal tls_watch to reload the cert from disk.
                let _ = std::fs::write("/run/katana/tls-reload", "1");
            }
            Err(e) => {
                warn!(error = %e, "CA rotation phase 2: leaf cert re-issue failed");
                progress(
                    "Phase2ReissueLeaf",
                    &format!("leaf re-issue failed: {e}"),
                    true,
                );
                return Err(format!("leaf re-issue failed: {e}"));
            }
        }
        state.phase = RotationPhase::Phase3SwapPrimary;
        state.save();
    }

    // ── Phase 3: Swap primary CA ──────────────────────────────────────────────
    if state.phase == RotationPhase::Phase3SwapPrimary {
        progress("Phase3SwapPrimary", "swapping primary CA", false);
        // Read old CA before overwriting.
        let old_ca_pem = std::fs::read_to_string("/var/lib/katana/pki/ca.crt").unwrap_or_default();
        // Write new CA as primary.
        if let Err(e) = std::fs::write("/var/lib/katana/pki/ca.crt", &state.new_ca_pem) {
            let msg = format!("failed to write new CA: {e}");
            progress("Phase3SwapPrimary", &msg, true);
            return Err(msg);
        }
        // Keep old CA in accepted_cas so existing clients don't break yet.
        if !old_ca_pem.is_empty() {
            accepted_cas.add_pem(&old_ca_pem);
        }
        info!("CA rotation phase 3: primary CA swapped");
        state.phase = RotationPhase::Phase4RemoveOld;
        state.save();
    }

    // ── Phase 4: Remove old CA ────────────────────────────────────────────────
    if state.phase == RotationPhase::Phase4RemoveOld {
        progress("Phase4RemoveOld", "removing old CA from trust store", false);
        // The new CA is now primary; the old CA can no longer be recovered from
        // disk (we overwrote it in phase 3). Remove all DERs except the new CA.
        let new_der = pem_to_der(&state.new_ca_pem).unwrap_or_default();
        {
            let Ok(mut guard) = accepted_cas.inner.write() else {
                let msg = "accepted_cas lock poisoned while removing old CA".to_string();
                progress("Phase4RemoveOld", &msg, true);
                return Err(msg);
            };
            guard.retain(|d| d == &new_der);
        }
        info!("CA rotation phase 4: old CA removed from trust store");
        state.phase = RotationPhase::Done;
        state.save();
    }

    progress("Done", "CA rotation complete", false);
    RotationState::clear();
    Ok(())
}

/// Re-issue the server and gateway TLS leaf certificates using the new CA.
///
/// Generates fresh ECDSA P-256 leaf certs signed by the provided CA, with the
/// current hostname and non-loopback IPs in the SAN.  Writes are atomic
/// (`.new` temporary file → `rename`) so a crash mid-rotation leaves the old
/// certs in place rather than a partially-written file.
///
/// After this returns `Ok(())` the caller signals `/run/katana/tls-reload` so
/// `tls_watch` hot-reloads the new certs without restarting katana-api.
fn reissue_server_cert(new_ca_pem: &str, new_ca_key_pem: &str) -> Result<(), String> {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::os::unix::fs::PermissionsExt;

    use nix::sys::socket::SockaddrLike;
    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, SanType};

    const PKI_DIR: &str = "/var/lib/katana/pki";

    // ── Parse the new CA so we can sign leaf certs with it ───────────────────
    let ca_key = KeyPair::from_pem(new_ca_key_pem).map_err(|e| format!("parse new CA key: {e}"))?;
    let ca_params = CertificateParams::from_ca_cert_pem(new_ca_pem)
        .map_err(|e| format!("parse new CA cert: {e}"))?;
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|e| format!("reconstruct CA cert: {e}"))?;

    // ── Collect hostname + non-loopback IPs for the server cert SAN ──────────
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "katana-node".to_string());

    let mut server_ips: Vec<IpAddr> = vec![
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ];
    if let Ok(addrs) = nix::ifaddrs::getifaddrs() {
        for ifaddr in addrs {
            if ifaddr
                .flags
                .contains(nix::net::if_::InterfaceFlags::IFF_LOOPBACK)
            {
                continue;
            }
            if let Some(addr) = ifaddr.address {
                match addr.family() {
                    Some(nix::sys::socket::AddressFamily::Inet) => {
                        if let Some(s) = addr.as_sockaddr_in() {
                            let ip = IpAddr::V4(s.ip());
                            if !server_ips.contains(&ip) {
                                server_ips.push(ip);
                            }
                        }
                    }
                    Some(nix::sys::socket::AddressFamily::Inet6) => {
                        if let Some(s) = addr.as_sockaddr_in6() {
                            let raw = s.ip();
                            if !raw.is_loopback() && (raw.segments()[0] & 0xffc0 != 0xfe80) {
                                let ip = IpAddr::V6(raw);
                                if !server_ips.contains(&ip) {
                                    server_ips.push(ip);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let now = time::OffsetDateTime::now_utc();

    // ── Helper: build and sign a server-auth cert ─────────────────────────────
    let make_server_cert =
        |cn: &str, dns_names: &[&str], ips: &[IpAddr]| -> Result<(String, String), String> {
            let mut params = CertificateParams::default();
            params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
            params.not_before = now;
            params.not_after = now + time::Duration::days(90);
            for name in dns_names {
                if let Ok(ia5) = rcgen::Ia5String::try_from(*name) {
                    params.subject_alt_names.push(SanType::DnsName(ia5));
                }
            }
            if params.subject_alt_names.is_empty() {
                if let Ok(ia5) = rcgen::Ia5String::try_from(cn) {
                    params.subject_alt_names.push(SanType::DnsName(ia5));
                }
            }
            for ip in ips {
                params.subject_alt_names.push(SanType::IpAddress(*ip));
            }
            let key = KeyPair::generate().map_err(|e| format!("generate key for {cn}: {e}"))?;
            let cert = params
                .signed_by(&key, &ca_cert, &ca_key)
                .map_err(|e| format!("sign cert for {cn}: {e}"))?;
            Ok((cert.pem(), key.serialize_pem()))
        };

    let (server_cert_pem, server_key_pem) =
        make_server_cert("katana-api", &[hostname.as_str(), "localhost"], &server_ips)?;

    let gw_ips = [
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ];
    let (gateway_cert_pem, gateway_key_pem) =
        make_server_cert("katana-gateway", &["localhost"], &gw_ips)?;

    // ── Atomic write: temp file → rename ─────────────────────────────────────
    let pki = std::path::Path::new(PKI_DIR);
    let write_atomic = |stem: &str, pem: &str, mode: u32| -> Result<(), String> {
        let tmp = pki.join(format!("{stem}.new"));
        let dst = pki.join(stem);
        std::fs::write(&tmp, pem.as_bytes())
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode))
            .map_err(|e| format!("chmod {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &dst)
            .map_err(|e| format!("rename {} → {}: {e}", tmp.display(), dst.display()))?;
        Ok(())
    };

    write_atomic("server.crt", &server_cert_pem, 0o644)?;
    write_atomic("server.key", &server_key_pem, 0o600)?;
    write_atomic("gateway.crt", &gateway_cert_pem, 0o644)?;
    write_atomic("gateway.key", &gateway_key_pem, 0o600)?;

    info!(
        hostname,
        ip_count = server_ips.len(),
        "CA rotation phase 2: new server + gateway leaf certs written (90-day validity)"
    );
    Ok(())
}

fn pem_to_der(pem: &str) -> Result<Vec<u8>, String> {
    // Extract the base64 body between BEGIN/END markers and decode manually.
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    let alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut table = [0u8; 256];
    for (i, c) in alphabet.bytes().enumerate() {
        table[c as usize] = i as u8;
    }
    let bytes: Vec<u8> = body.bytes().filter(|b| *b != b'=').collect();
    let mut der = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let v: Vec<u8> = chunk.iter().map(|&b| table[b as usize]).collect();
        match chunk.len() {
            4 => {
                der.push((v[0] << 2) | (v[1] >> 4));
                der.push((v[1] << 4) | (v[2] >> 2));
                der.push((v[2] << 6) | v[3]);
            }
            3 => {
                der.push((v[0] << 2) | (v[1] >> 4));
                der.push((v[1] << 4) | (v[2] >> 2));
            }
            2 => {
                der.push((v[0] << 2) | (v[1] >> 4));
            }
            _ => {}
        }
    }
    Ok(der)
}
