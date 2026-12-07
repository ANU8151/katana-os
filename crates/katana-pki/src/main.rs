use std::fs;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use katana_common::machine_config::{load_canonical_machine_config_or_default, CaSpec};
use thiserror::Error;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

/// Runtime dir (tmpfs, cleared on every boot).
const RUN_DIR: &str = "/run/katana";

const PKI_DIR: &str = "/var/lib/katana/pki";
const MAINTENANCE_PKI_DIR: &str = "/run/katana/maintenance-pki";
const CA_MARKER: &str = "ca.crt";

fn main() -> std::process::ExitCode {
    std::panic::set_hook(Box::new(|info| {
        eprintln!("[pki] fatal Rust panic: {info}");
        eprintln!(
            "[pki] backtrace:\n{}",
            std::backtrace::Backtrace::force_capture()
        );
    }));

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_ansi(false)
        .with_target(true)
        .init();

    match bootstrap() {
        Ok(_) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("[pki] bootstrap failed: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}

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
///   This is the stable trust anchor that clients pin via `katanactl ctx add`.
///
/// - Leaf certs (`server.crt`, `gateway.crt`): regenerated on **every** boot.
///   This guarantees the SAN always contains the current DHCP-assigned IP, so
///   remote clients can connect by IP regardless of DHCP reassignments.
///
/// Returns `true` on first boot (CA generated), `false` on subsequent boots
/// (CA already present, only leaf certs refreshed).
pub fn bootstrap() -> Result<bool, PkiError> {
    let hostname = read_hostname();
    let node_ips = collect_node_ips();
    let persistent_pki_dir = Path::new(PKI_DIR);
    let first_boot = !persistent_pki_dir.join(CA_MARKER).exists();
    let security = match load_canonical_machine_config_or_default() {
        Ok(loaded) => loaded.config.machine.security,
        Err(error) => {
            warn!(target: "pki", "could not read MachineConfig for PKI: {error}");
            Default::default()
        }
    };
    let operator_ca = if first_boot {
        security.ca.as_ref().and_then(read_operator_ca)
    } else {
        None
    };
    let transient_maintenance_identity = first_boot && operator_ca.is_none();
    let pki_dir = if transient_maintenance_identity {
        Path::new(MAINTENANCE_PKI_DIR)
    } else {
        persistent_pki_dir
    };
    let identity_exists = pki_dir.join(CA_MARKER).exists();

    ensure_dir(pki_dir)?;
    let run_dir = Path::new(RUN_DIR);
    ensure_dir(run_dir)?;
    write_file(
        &run_dir.join("pki-dir"),
        pki_dir.display().to_string().as_bytes(),
        0o600,
    )?;

    if !identity_exists {
        // Check if the machine config provides an operator CA (Talos-style gen-config).
        // If so, use it instead of generating a new one — the client already has certs.
        let (ca_cert_pem_owned, ca_key_pem_owned);
        let (ca_cert_pem, ca_key_pem) = if let Some((crt, key)) = operator_ca {
            info!(target: "pki", "using operator-supplied CA from machine config");
            ca_cert_pem_owned = crt;
            ca_key_pem_owned = key;
            (ca_cert_pem_owned.as_str(), ca_key_pem_owned.as_str())
        } else {
            info!(
                target: "pki",
                hostname = %hostname,
                ip_count = node_ips.len(),
                pki_dir = MAINTENANCE_PKI_DIR,
                "first boot — generating temporary maintenance identity"
            );
            let pki = katana_crypto::pki::generate_maintenance_pki(&hostname, &node_ips)?;
            ca_cert_pem_owned = pki.ca_cert_pem.clone();
            ca_key_pem_owned = pki.ca_key_pem.clone();
            (ca_cert_pem_owned.as_str(), ca_key_pem_owned.as_str())
        };

        write_cert(pki_dir.join("ca.crt"), ca_cert_pem)?;
        write_key(pki_dir.join("ca.key"), ca_key_pem)?;

        // Generate leaf certs from the CA (operator-supplied or self-generated).
        let (server_cert_pem, server_key_pem, gateway_cert_pem, gateway_key_pem) =
            katana_crypto::pki::refresh_leaf_certs_with_sans(
                &hostname,
                &node_ips,
                &security.cert_sans,
                ca_cert_pem,
                ca_key_pem,
            )?;
        write_cert(pki_dir.join("server.crt"), &server_cert_pem)?;
        write_key(pki_dir.join("server.key"), &server_key_pem)?;
        write_cert(pki_dir.join("gateway.crt"), &gateway_cert_pem)?;
        write_key(pki_dir.join("gateway.key"), &gateway_key_pem)?;
        info!(
            target: "pki",
            pki_dir = %pki_dir.display(),
            transient = transient_maintenance_identity,
            "PKI bootstrap complete"
        );

        let fingerprint = sha256_fingerprint_pem(ca_cert_pem);
        let banner = format!(
            "\n\
             ╔══════════════════════════════════════════════════════════════╗\n\
             ║       KATANA — FIRST BOOT — TEMPORARY MAINTENANCE TLS       ║\n\
             ║                                                              ║\n\
             ║  CA fingerprint (SHA-256):                                   ║\n\
             ║  {fingerprint:<60}  ║\n\
             ║                                                              ║\n\
             ║  Verify this matches:  katanactl machine bootstrap --node <IP> ║\n\
             ║  Apply operator config to activate persistent mTLS identity.  ║\n\
             ╚══════════════════════════════════════════════════════════════╝\n"
        );
        // Write to /dev/console so it appears on the physical screen even before
        // the TUI dashboard starts. Ignore errors (headless / serial-only nodes).
        if let Ok(mut con) = fs::OpenOptions::new().write(true).open("/dev/console") {
            let _ = con.write_all(banner.as_bytes());
        }
        // Also write the fingerprint to a file so the dashboard can display it.
        write_file(
            &run_dir.join("ca-fingerprint"),
            fingerprint.as_bytes(),
            0o600,
        )?;
    } else {
        // CA stays — only regenerate leaf certs so the SAN reflects the current IP.
        // Also check if existing certs are expiring within 30 days.
        let server_cert_pem = fs::read_to_string(pki_dir.join("server.crt")).unwrap_or_default();
        let days_left = katana_crypto::pki::cert_expiry_days(&server_cert_pem).unwrap_or(0);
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
            katana_crypto::pki::refresh_leaf_certs_with_sans(
                &hostname,
                &node_ips,
                &security.cert_sans,
                &ca_cert_pem,
                &ca_key_pem,
            )?;
        write_cert(pki_dir.join("server.crt"), &server_cert_pem)?;
        write_key(pki_dir.join("server.key"), &server_key_pem)?;
        write_cert(pki_dir.join("gateway.crt"), &gateway_cert_pem)?;
        write_key(pki_dir.join("gateway.key"), &gateway_key_pem)?;
        info!(target: "pki", "leaf certs refreshed — mTLS active with current IPs");
    }

    if first_boot {
        write_file(&run_dir.join("first-boot"), b"1", 0o600)?;
    }

    Ok(first_boot)
}

// ── Internal helpers ──────────────────────────────────────────────────────────

/// Collect addresses that are safe to put in node server certificate SANs.
///
/// Loopback addresses are always included, allowing air-gapped boots to
/// generate usable local certificates. Non-loopback addresses are appended
/// when DHCP or static configuration has made them available.
fn collect_node_ips() -> Vec<IpAddr> {
    use nix::sys::socket::SockaddrLike;
    let mut ips = vec![
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ];

    let addrs = match nix::ifaddrs::getifaddrs() {
        Ok(addrs) => addrs,
        Err(e) => {
            warn!(target: "pki", error = %e, "interface discovery failed — using loopback-only certificate SANs");
            return ips;
        }
    };

    for ifaddr in addrs {
        if ifaddr
            .flags
            .contains(nix::net::if_::InterfaceFlags::IFF_LOOPBACK)
        {
            continue;
        }
        let Some(addr) = ifaddr.address else {
            continue;
        };
        let discovered = match addr.family() {
            Some(nix::sys::socket::AddressFamily::Inet) => addr
                .as_sockaddr_in()
                .map(|socket_addr| IpAddr::V4(socket_addr.ip()))
                .filter(|ip| !ip.is_loopback()),
            Some(nix::sys::socket::AddressFamily::Inet6) => {
                addr.as_sockaddr_in6().and_then(|socket_addr| {
                    let ip = socket_addr.ip();
                    let [first_segment, ..] = ip.segments();
                    let is_link_local = first_segment & 0xffc0 == 0xfe80;
                    (!ip.is_loopback() && !is_link_local).then_some(IpAddr::V6(ip))
                })
            }
            _ => None,
        };
        if let Some(ip) = discovered {
            if !ips.contains(&ip) {
                ips.push(ip);
            }
        }
    }

    if ips.len() > 2 {
        info!(target: "pki", ?ips, "node IPs included in server cert SAN");
    } else {
        warn!(
            target: "pki",
            ?ips,
            "no non-loopback IPs found — using loopback-only certificate SANs"
        );
    }
    ips
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn certificate_sans_always_include_loopback_addresses() {
        let ips = collect_node_ips();

        assert!(ips.contains(&IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(ips.contains(&IpAddr::V6(Ipv6Addr::LOCALHOST)));
    }

    #[test]
    fn localhost_only_identity_can_be_generated() -> anyhow::Result<()> {
        let ips = [
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ];
        let pki = katana_crypto::pki::generate_node_pki("katana-node", &ips)?;

        assert!(pki.ca_cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(pki.server_cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(pki.gateway_cert_pem.contains("BEGIN CERTIFICATE"));
        Ok(())
    }

    #[test]
    fn key_write_creates_parent_with_private_mode() -> Result<(), Box<dyn std::error::Error>> {
        let root = std::env::temp_dir().join(format!("katana-pki-test-{}", std::process::id()));
        let key = root.join("nested").join("server.key");
        let _ = fs::remove_dir_all(&root);

        write_key(key.clone(), "test-private-key")?;

        assert_eq!(fs::read_to_string(&key)?, "test-private-key");
        assert_eq!(fs::metadata(&key)?.permissions().mode() & 0o777, 0o600);

        fs::remove_dir_all(&root)?;
        Ok(())
    }
}

fn read_hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "katana-node".to_string())
}

fn write_cert(path: PathBuf, pem: &str) -> Result<(), PkiError> {
    write_file(&path, pem.as_bytes(), 0o644)
}

/// Compute the SHA-256 fingerprint of a PEM certificate in colon-separated
/// hex pairs (the same format as `openssl x509 -fingerprint -sha256 -noout`).
fn sha256_fingerprint_pem(pem: &str) -> String {
    // Strip PEM header/footer and base64-decode to DER.
    let b64: String = pem
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");

    let der = match decode_base64(&b64) {
        Some(d) => d,
        None => return "<fingerprint-unavailable>".to_string(),
    };

    // Keep fingerprinting self-contained so this oneshot does not need another
    // direct crypto dependency just to print the first-boot CA fingerprint.
    sha256_hex(&der)
}

/// Pure-Rust SHA-256 over raw bytes, returned as `AA:BB:CC:...` colon pairs.
fn sha256_hex(data: &[u8]) -> String {
    let digest = sha256_impl(data);
    digest
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn decode_base64(s: &str) -> Option<Vec<u8>> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut map = [0xffu8; 256];
    for (i, &c) in TABLE.iter().enumerate() {
        map[c as usize] = i as u8;
    }
    let bytes: Vec<u8> = s
        .bytes()
        .filter(|&b| b != b'=' && b != b'\n' && b != b'\r')
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i + 4 <= bytes.len() {
        let a = map[bytes[i] as usize];
        let b = map[bytes[i + 1] as usize];
        let c = map[bytes[i + 2] as usize];
        let d = map[bytes[i + 3] as usize];
        if a == 0xff || b == 0xff {
            return None;
        }
        out.push((a << 2) | (b >> 4));
        if c != 0xff {
            out.push((b << 4) | (c >> 2));
        }
        if d != 0xff {
            out.push((c << 6) | d);
        }
        i += 4;
    }
    // Handle trailing bytes from stripped padding (base64 with = padding removed).
    // rem==2: encodes 1 byte; rem==3: encodes 2 bytes.
    let rem = bytes.len() - i;
    if rem == 2 {
        let a = map[bytes[i] as usize];
        let b = map[bytes[i + 1] as usize];
        if a == 0xff || b == 0xff {
            return None;
        }
        out.push((a << 2) | (b >> 4));
    } else if rem == 3 {
        let a = map[bytes[i] as usize];
        let b = map[bytes[i + 1] as usize];
        let c = map[bytes[i + 2] as usize];
        if a == 0xff || b == 0xff {
            return None;
        }
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
    }
    Some(out)
}

/// SHA-256 implementation (FIPS 180-4).  Only called once at first boot.
fn sha256_impl(msg: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    // Pre-processing: padding
    let bit_len = (msg.len() as u64).wrapping_mul(8);
    let mut padded = msg.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    // Process each 64-byte block
    for block in padded.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] =
            [h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]];
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// Read the operator-supplied CA from `/etc/katana/config.yaml` (if present).
///
/// Returns `Some((cert_pem, key_pem))` when `machine.security.ca` is set in
/// the machine config — i.e. the operator ran `katanactl gen-config` and pushed
/// the resulting `machineconfig.yaml` before first boot.
///
/// Returns `None` when the config file is absent, unparseable, or contains no
/// `ca` block — in that case the node self-generates its own CA.
fn read_operator_ca(ca_spec: &CaSpec) -> Option<(String, String)> {
    let crt_pem =
        decode_base64(ca_spec.crt.trim()).and_then(|bytes| String::from_utf8(bytes).ok())?;
    let key_pem =
        decode_base64(ca_spec.key.trim()).and_then(|bytes| String::from_utf8(bytes).ok())?;

    Some((crt_pem, key_pem))
}

fn write_key(path: PathBuf, pem: &str) -> Result<(), PkiError> {
    write_file(&path, pem.as_bytes(), 0o600)?;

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

fn ensure_dir(path: &Path) -> Result<(), PkiError> {
    fs::create_dir_all(path).map_err(|e| PkiError::Write {
        path: path.display().to_string(),
        source: e,
    })
}

fn write_file(path: &Path, contents: &[u8], mode: u32) -> Result<(), PkiError> {
    if let Some(parent) = path.parent() {
        ensure_dir(parent)?;
    }

    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)
        .map_err(|e| PkiError::Write {
            path: path.display().to_string(),
            source: e,
        })?;
    file.write_all(contents).map_err(|e| PkiError::Write {
        path: path.display().to_string(),
        source: e,
    })?;
    file.sync_all().map_err(|e| PkiError::Write {
        path: path.display().to_string(),
        source: e,
    })?;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(|e| PkiError::Write {
        path: path.display().to_string(),
        source: e,
    })?;
    Ok(())
}
