/// Minimal DNS caching forwarder.
///
/// Binds to `127.0.0.1:53` and `[::1]:53`, forwards queries to upstream
/// nameservers from MachineConfig, caches responses with a 300s default TTL.
/// Writes `nameserver 127.0.0.1` to `/etc/resolv.conf` once started.
///
/// Cache: LRU with 1024 entry capacity, keyed by (name, qtype).
///
/// Reload: upstream list is re-read from MachineConfig every 30 seconds.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

const MAX_CACHE_ENTRIES: usize = 1024;
const DEFAULT_TTL: Duration = Duration::from_secs(300);

/// DNS cache: maps (question_bytes, qtype) → (response_bytes, insert_time).
type DnsCache = HashMap<(Vec<u8>, u16), (Vec<u8>, Instant)>;
const UPSTREAM_RELOAD_INTERVAL: Duration = Duration::from_secs(30);
const DNS_BUF_SIZE: usize = 512;

/// Spawn the DNS caching forwarder.
pub fn spawn() {
    tokio::spawn(async move {
        if let Err(e) = run().await {
            warn!(error = %e, "DNS cache forwarder stopped");
        }
    });
}

async fn run() -> Result<(), String> {
    let sock4 = UdpSocket::bind("127.0.0.1:53")
        .await
        .map_err(|e| format!("bind 127.0.0.1:53: {e}"))?;
    let sock6 = UdpSocket::bind("[::1]:53")
        .await
        .map_err(|e| format!("bind [::1]:53: {e}"))?;

    // Write resolv.conf to point to local cache.
    update_resolv_conf();

    info!("DNS cache started on 127.0.0.1:53 and [::1]:53");

    let mut cache: DnsCache = HashMap::new();
    let mut upstreams = load_upstreams();
    let mut last_upstream_reload = Instant::now();

    let mut buf4 = vec![0u8; DNS_BUF_SIZE];
    let mut buf6 = vec![0u8; DNS_BUF_SIZE];

    loop {
        // Reload upstreams periodically.
        if last_upstream_reload.elapsed() >= UPSTREAM_RELOAD_INTERVAL {
            upstreams = load_upstreams();
            last_upstream_reload = Instant::now();
        }

        // Expire old cache entries.
        cache.retain(|_, (_, expires)| expires.elapsed() < DEFAULT_TTL);

        // Prune to max capacity (simple: drop oldest = first entry).
        while cache.len() > MAX_CACHE_ENTRIES {
            if let Some(k) = cache.keys().next().cloned() {
                cache.remove(&k);
            } else {
                break;
            }
        }

        tokio::select! {
            res = sock4.recv_from(&mut buf4) => {
                let (n, src) = res.map_err(|e| format!("recv: {e}"))?;
                let query = buf4[..n].to_vec();
                let response = handle_query(&query, &mut cache, &upstreams).await;
                if let Some(resp) = response {
                    let _ = sock4.send_to(&resp, src).await;
                }
            }
            res = sock6.recv_from(&mut buf6) => {
                let (n, src) = res.map_err(|e| format!("recv: {e}"))?;
                let query = buf6[..n].to_vec();
                let response = handle_query(&query, &mut cache, &upstreams).await;
                if let Some(resp) = response {
                    let _ = sock6.send_to(&resp, src).await;
                }
            }
        }
    }
}

/// Minimal DNS query handler: try cache first, then forward to upstream.
async fn handle_query(
    query: &[u8],
    cache: &mut DnsCache,
    upstreams: &[SocketAddr],
) -> Option<Vec<u8>> {
    // Parse DNS question: extract QNAME + QTYPE (bytes 12+ of the query).
    if query.len() < 12 {
        return None;
    }
    let question_bytes = query[12..].to_vec();
    // Extract QTYPE (last 2 bytes of the question section before QCLASS).
    let qtype = parse_qtype(query)?;
    let cache_key = (question_bytes.clone(), qtype);

    // Cache hit?
    if let Some((cached_resp, inserted)) = cache.get(&cache_key) {
        if inserted.elapsed() < DEFAULT_TTL {
            debug!("DNS cache hit");
            // Patch the transaction ID from the current query into the cached response.
            let mut resp = cached_resp.clone();
            if resp.len() >= 2 && query.len() >= 2 {
                resp[0] = query[0];
                resp[1] = query[1];
            }
            return Some(resp);
        }
    }

    // Cache miss — forward to upstream.
    let upstream = upstreams.first()?;
    let response = forward_query(query, *upstream).await?;

    // Cache the response.
    cache.insert(cache_key, (response.clone(), Instant::now()));

    Some(response)
}

/// Forward a DNS query to an upstream server and return the response.
async fn forward_query(query: &[u8], upstream: SocketAddr) -> Option<Vec<u8>> {
    let sock = UdpSocket::bind("0.0.0.0:0").await.ok()?;
    sock.send_to(query, upstream).await.ok()?;
    let mut buf = vec![0u8; 4096];
    let timeout = Duration::from_secs(2);
    match tokio::time::timeout(timeout, sock.recv_from(&mut buf)).await {
        Ok(Ok((n, _))) => Some(buf[..n].to_vec()),
        _ => None,
    }
}

/// Parse the QTYPE from a DNS query packet.
/// QTYPE is the 2 bytes immediately before QCLASS in the question section.
fn parse_qtype(packet: &[u8]) -> Option<u16> {
    if packet.len() < 12 {
        return None;
    }
    // Skip 12-byte header, walk the QNAME (ends with 0x00 length byte).
    let mut pos = 12;
    while pos < packet.len() {
        let label_len = packet[pos] as usize;
        if label_len == 0 {
            pos += 1; // skip null terminator
            break;
        }
        pos += 1 + label_len;
    }
    // QTYPE is next 2 bytes.
    if pos + 2 > packet.len() {
        return None;
    }
    Some(u16::from_be_bytes([packet[pos], packet[pos + 1]]))
}

/// Load upstream nameservers in priority order:
///   1. Operator-configured servers from MachineConfig (persisted to STATE partition).
///   2. DHCP-provided servers from `/run/resolv.conf` (written by DhcpController).
///      Loopback addresses (127.x, ::1) are filtered out — they point back to this
///      very dns_cache and would create a forwarding loop.
///
/// Returns an empty list if neither source has servers yet.  The caller retries
/// every `UPSTREAM_RELOAD_INTERVAL` seconds so DNS becomes available as soon as
/// the DHCP lease is acquired without any hardcoded fallback addresses.
fn load_upstreams() -> Vec<SocketAddr> {
    // 1. Operator nameservers take priority over DHCP.
    let yaml = std::fs::read_to_string("/etc/katana/config.yaml").unwrap_or_default();
    let config = katana_common::machine_config::parse_machine_config(&yaml).unwrap_or_default();
    if !config.machine.network.nameservers.is_empty() {
        return config
            .machine
            .network
            .nameservers
            .iter()
            .filter_map(|ns| format!("{ns}:53").parse().ok())
            .collect();
    }

    // 2. DHCP-provided DNS from /run/resolv.conf.
    //    The DhcpController writes this file whenever a lease is acquired or renewed.
    //    After update_resolv_conf() runs (once at startup), this file contains
    //    "nameserver 127.0.0.1".  Subsequent DHCP writes overwrite it with the real
    //    servers, so this fallback becomes effective within one lease cycle.
    let resolv = std::fs::read_to_string("/run/resolv.conf")
        .or_else(|_| std::fs::read_to_string("/etc/resolv.conf"))
        .unwrap_or_default();
    let dhcp: Vec<SocketAddr> = resolv
        .lines()
        .filter_map(|l| l.strip_prefix("nameserver "))
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("127.") && *s != "::1")
        .filter_map(|s| format!("{s}:53").parse().ok())
        .collect();
    if !dhcp.is_empty() {
        return dhcp;
    }

    warn!("dns_cache: no upstream nameservers yet — DHCP pending or no config applied");
    vec![]
}

/// Write `/etc/resolv.conf` pointing to the local DNS cache.
///
/// On squashfs rootfs the overlayfs upper-dir may not have an `etc/` entry yet,
/// so a direct write to `/etc/resolv.conf` can fail with EROFS/EACCES before the
/// first copy-up.  Fall back to writing `/run/katana/resolv.conf` and bind-
/// mounting it over `/etc/resolv.conf` so that existing resolvers see it.
fn update_resolv_conf() {
    let content = "# Managed by katana-init DNS cache\nnameserver 127.0.0.1\nnameserver ::1\n";

    // Primary: direct write (works once overlayfs copy-up has happened).
    if std::fs::write("/etc/resolv.conf", content).is_ok() {
        return;
    }

    // Fallback: write to tmpfs, bind-mount over /etc/resolv.conf.
    let run_path = "/run/katana/resolv.conf";
    let _ = std::fs::create_dir_all("/run/katana");
    if let Err(e) = std::fs::write(run_path, content) {
        warn!(error = %e, "DNS: failed to write {run_path}");
        return;
    }

    // Ensure /etc/resolv.conf exists as a regular file so bind-mount works.
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("/etc/resolv.conf");

    let ret = unsafe {
        libc::mount(
            run_path.as_ptr() as *const libc::c_char,
            c"/etc/resolv.conf".as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    };
    if ret != 0 {
        let e = std::io::Error::last_os_error();
        warn!(error = %e, "DNS: bind-mount of resolv.conf failed — DNS may not resolve");
    } else {
        info!("DNS: /etc/resolv.conf bind-mounted from {run_path}");
    }
}
