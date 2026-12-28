//! Loopback DNS forwarder. katana-network owns resolver priority and publishes
//! the selected upstreams atomically in /run/resolv.conf. Discard cached answers
//! when that list changes, including the first query following an idle period.
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

const MAX_CACHE_ENTRIES: usize = 1024;
const DEFAULT_TTL: Duration = Duration::from_secs(300);

/// DNS cache: maps (question_bytes, qtype) → (response_bytes, insert_time).
type DnsCache = HashMap<(Vec<u8>, u16), (Vec<u8>, Instant)>;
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

    info!("DNS cache started on 127.0.0.1:53 and [::1]:53");

    let mut cache: DnsCache = HashMap::new();
    let mut upstreams = Vec::new();

    let mut buf4 = vec![0u8; DNS_BUF_SIZE];
    let mut buf6 = vec![0u8; DNS_BUF_SIZE];

    loop {
        let (socket, query, source) = tokio::select! {
            res = sock4.recv_from(&mut buf4) => {
                let (n, src) = res.map_err(|e| format!("recv: {e}"))?;
                (&sock4, &buf4[..n], src)
            }
            res = sock6.recv_from(&mut buf6) => {
                let (n, src) = res.map_err(|e| format!("recv: {e}"))?;
                (&sock6, &buf6[..n], src)
            }
        };
        let resolver = std::fs::read_to_string("/run/resolv.conf").unwrap_or_default();
        refresh_upstreams(&resolver, &mut upstreams, &mut cache);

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

        if let Some(response) = handle_query(query, &mut cache, &upstreams).await {
            let _ = socket.send_to(&response, source).await;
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
    let bind = if upstream.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let sock = UdpSocket::bind(bind).await.ok()?;
    sock.connect(upstream).await.ok()?;
    sock.send(query).await.ok()?;
    let mut buf = vec![0u8; 4096];
    let timeout = Duration::from_secs(2);
    match tokio::time::timeout(timeout, sock.recv(&mut buf)).await {
        Ok(Ok(n)) => Some(buf[..n].to_vec()),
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

fn refresh_upstreams(resolver: &str, upstreams: &mut Vec<SocketAddr>, cache: &mut DnsCache) {
    let servers: Vec<_> = resolver
        .lines()
        .filter_map(|line| line.strip_prefix("nameserver "))
        .filter_map(|server| server.trim().parse::<IpAddr>().ok())
        .map(|ip| ip.to_canonical())
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        .map(|ip| SocketAddr::new(ip, 53))
        .collect();
    if servers != *upstreams {
        *upstreams = servers;
        cache.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effective_upstreams_handle_ipv6_and_invalidate_cached_answers_on_change() {
        let mut cache = DnsCache::new();
        let mut upstreams = Vec::new();
        let servers = "nameserver 2001:db8::1\nnameserver 192.0.2.1\nsearch lan\n";
        refresh_upstreams(servers, &mut upstreams, &mut cache);
        assert_eq!(upstreams[0].to_string(), "[2001:db8::1]:53");
        assert_eq!(upstreams[1].to_string(), "192.0.2.1:53");
        cache.insert((vec![0], 1), (vec![42], Instant::now()));
        refresh_upstreams(servers, &mut upstreams, &mut cache);
        assert_eq!(cache.len(), 1);
        refresh_upstreams("nameserver 192.0.2.2\n", &mut upstreams, &mut cache);
        assert!(cache.is_empty());
        assert_eq!(upstreams[0].to_string(), "192.0.2.2:53");
        refresh_upstreams(
            "nameserver 127.0.0.1\nnameserver ::1\nnameserver ::ffff:127.0.0.1\n",
            &mut upstreams,
            &mut cache,
        );
        assert!(upstreams.is_empty());
    }
}
