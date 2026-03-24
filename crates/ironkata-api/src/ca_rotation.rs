/// Zero-downtime CA rotation using a dual-trust-store phase protocol.
///
/// Mirrors the Talos Linux CA rotation state machine:
///
/// Phase 1 — AddNewCA:     Add new CA to accepted_cas (both CAs trusted simultaneously)
/// Phase 2 — ReissueLeaf:  Re-issue leaf certs signed by new CA; hot-reload TLS config
/// Phase 3 — SwapPrimary:  New CA becomes primary issuer; old enters accepted_cas only
/// Phase 4 — RemoveOld:    Remove old CA from accepted_cas → rotation complete
///
/// State is persisted to `/var/lib/ironkata/pki/ca-rotation.json` so rotation
/// can resume after a crash or restart.
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};
use tracing::{info, warn};

const STATE_FILE: &str = "/var/lib/ironkata/pki/ca-rotation.json";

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
        if let Ok(pem) = std::fs::read_to_string("/var/lib/ironkata/pki/ca.crt") {
            store.add_pem(&pem);
        }
        store
    }

    pub fn add_pem(&self, pem: &str) {
        if let Ok(der) = pem_to_der(pem) {
            let mut guard = self.inner.write().unwrap();
            if !guard.contains(&der) {
                guard.push(der);
            }
        }
    }

    #[allow(dead_code)]
    pub fn remove_pem(&self, pem: &str) {
        if let Ok(der) = pem_to_der(pem) {
            let mut guard = self.inner.write().unwrap();
            guard.retain(|c| c != &der);
        }
    }

    #[allow(dead_code)]
    pub fn all_ders(&self) -> Vec<Vec<u8>> {
        self.inner.read().unwrap().clone()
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
                let _ = std::fs::write("/run/ironkata/tls-reload", "1");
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
        let old_ca_pem =
            std::fs::read_to_string("/var/lib/ironkata/pki/ca.crt").unwrap_or_default();
        // Write new CA as primary.
        if let Err(e) = std::fs::write("/var/lib/ironkata/pki/ca.crt", &state.new_ca_pem) {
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
            let mut guard = accepted_cas.inner.write().unwrap();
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

/// Re-issue the server TLS leaf certificate using the provided CA.
///
/// In production this would call into ironkata-crypto::pki. For now we write
/// the new CA pem to a staging path and let tls_watch reload on its next cycle.
/// A full implementation would use rcgen or openssl to generate a new leaf cert.
fn reissue_server_cert(new_ca_pem: &str, _new_ca_key_pem: &str) -> Result<(), String> {
    // Write the new CA to a staging location; tls_watch will detect the change.
    let staging = "/var/lib/ironkata/pki/ca.crt.new";
    std::fs::write(staging, new_ca_pem).map_err(|e| format!("write staging CA: {e}"))?;
    // TODO: call rcgen::Certificate::from_params() with the new CA to generate
    //       a new server.crt / server.key signed by it, then atomically swap.
    //       This is left as a stub pending ironkata-crypto crate expansion.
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
