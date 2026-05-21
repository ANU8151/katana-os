//! TrafficMonitorController — live TCP/UDP connection tracking for the dashboard.
//!
//! Reads `/proc/net/tcp`, `/proc/net/tcp6`, `/proc/net/udp`, `/proc/net/udp6`
//! every 2 seconds and publishes parsed connection state via a `watch` channel.
//! The TUI render loop calls `rx.borrow()` synchronously — zero blocking, zero
//! allocation on the hot path.
//!
//! ## eBPF upgrade path
//! `katana-gateway` already loads an XDP program whose `CONN_TRACK_MAP` holds
//! per-connection byte counts and timestamps.  Once the gateway exposes that map
//! via a Unix socket or shared BPF pin path under `/sys/fs/bpf/katana/`, this
//! controller can switch to Aya's `HashMap::from_fd()` for packet-level detail
//! (bytes_in / bytes_out / first_seen / last_seen) without changing the TUI API.
//! For now, procfs gives us the full socket table — same data that `ss` and
//! `netstat` read — with no capability requirements beyond what PID 1 already has.

use std::net::Ipv6Addr;

use tokio::sync::watch;
use tracing::warn;

// ── Public data types ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnEntry {
    pub proto: &'static str,
    pub local_addr: String,
    pub remote_addr: String,
    pub state: ConnState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConnState {
    Listen,
    Established,
    SynSent,
    SynRecv,
    FinWait1,
    FinWait2,
    TimeWait,
    CloseWait,
    LastAck,
    Closing,
    Unknown,
}

impl ConnState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Listen => "LISTEN",
            Self::Established => "ESTABLISHED",
            Self::SynSent => "SYN_SENT",
            Self::SynRecv => "SYN_RECV",
            Self::FinWait1 => "FIN_WAIT1",
            Self::FinWait2 => "FIN_WAIT2",
            Self::TimeWait => "TIME_WAIT",
            Self::CloseWait => "CLOSE_WAIT",
            Self::LastAck => "LAST_ACK",
            Self::Closing => "CLOSING",
            Self::Unknown => "UNKNOWN",
        }
    }
}

pub type ConnWatch = watch::Receiver<Vec<ConnEntry>>;

// ── Controller ────────────────────────────────────────────────────────────────

/// Spawn the TrafficMonitorController as a background tokio task.
///
/// Returns a `watch::Receiver` the TUI borrows on every render frame.
/// The task runs until the process exits; the JoinHandle is intentionally
/// dropped (background daemon).
pub fn spawn() -> ConnWatch {
    let (tx, rx) = watch::channel(Vec::new());

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let conns = collect_connections();
            if tx.send(conns).is_err() {
                break; // receiver dropped — dashboard exited
            }
        }
    });

    rx
}

// ── Data collection ───────────────────────────────────────────────────────────

fn collect_connections() -> Vec<ConnEntry> {
    let mut entries = Vec::new();
    parse_proc_net("/proc/net/tcp", "TCP", false, &mut entries);
    parse_proc_net("/proc/net/tcp6", "TCP", true, &mut entries);
    parse_proc_net_udp("/proc/net/udp", "UDP", false, &mut entries);
    parse_proc_net_udp("/proc/net/udp6", "UDP", true, &mut entries);

    // Sort: LISTEN first, then ESTABLISHED, then everything else.
    entries.sort_unstable_by(|a, b| a.state.cmp(&b.state).then(a.local_addr.cmp(&b.local_addr)));
    entries
}

/// Parse a /proc/net/tcp or /proc/net/tcp6 file.
fn parse_proc_net(path: &str, proto: &'static str, is_v6: bool, out: &mut Vec<ConnEntry>) {
    let content = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return,
    };

    for line in content.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 {
            continue;
        }
        let state = tcp_state_from_hex(f[3]);

        // Skip kernel cleanup states — they clutter the operator view.
        if state == ConnState::TimeWait {
            continue;
        }

        // Skip fully-closed sockets — they clutter the view.
        if matches!(state, ConnState::Unknown) && f[3] == "07" {
            continue;
        }

        let local = decode_addr(f[1], is_v6);
        let remote = decode_addr(f[2], is_v6);

        // For LISTEN sockets the remote is 0.0.0.0:0 — clean it up.
        let remote_display = if state == ConnState::Listen {
            "—".to_string()
        } else {
            remote
        };

        out.push(ConnEntry {
            proto,
            local_addr: local,
            remote_addr: remote_display,
            state,
        });
    }
}

/// Parse /proc/net/udp or /proc/net/udp6.
/// UDP has no connection state; show all open sockets as "UDP".
fn parse_proc_net_udp(path: &str, proto: &'static str, is_v6: bool, out: &mut Vec<ConnEntry>) {
    let content = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(_) => return,
    };

    for line in content.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 3 {
            continue;
        }
        let local = decode_addr(f[1], is_v6);
        let remote = decode_addr(f[2], is_v6);

        // Skip unbound (0.0.0.0:0) or inode-less sockets.
        if local.ends_with(":0") {
            continue;
        }

        let remote_display = if remote.ends_with(":0") {
            "—".to_string()
        } else {
            remote
        };

        out.push(ConnEntry {
            proto,
            local_addr: local,
            remote_addr: remote_display,
            state: ConnState::Established, // sort bucket for UDP
        });
    }
}

// ── Decoding helpers ──────────────────────────────────────────────────────────

/// Decode a /proc/net hex address (little-endian) to "a.b.c.d:port".
/// For IPv6 the address field is 32 hex chars representing 4 little-endian u32 words.
fn decode_addr(hex: &str, is_v6: bool) -> String {
    let Some(colon) = hex.rfind(':') else {
        return hex.to_string();
    };
    let addr_hex = &hex[..colon];
    let port_hex = &hex[colon + 1..];
    let port = u16::from_str_radix(port_hex, 16).unwrap_or(0);

    if is_v6 {
        if addr_hex.len() == 32 {
            let mut bytes = [0u8; 16];
            for i in 0..4 {
                let chunk = &addr_hex[i * 8..(i + 1) * 8];
                if let Ok(word) = u32::from_str_radix(chunk, 16) {
                    let le = word.to_le_bytes();
                    bytes[i * 4..(i + 1) * 4].copy_from_slice(&le);
                }
            }
            let addr = Ipv6Addr::from(bytes);
            if let Some(v4) = addr.to_ipv4_mapped() {
                return format!("{v4}:{port}");
            }
            return format!("[{addr}]:{port}");
        }
        warn!(addr = hex, "unexpected IPv6 address length in /proc/net");
        return hex.to_string();
    }

    u32::from_str_radix(addr_hex, 16)
        .map(|v| {
            let b = v.to_le_bytes();
            format!("{}.{}.{}.{}:{}", b[0], b[1], b[2], b[3], port)
        })
        .unwrap_or_else(|_| hex.to_string())
}

fn tcp_state_from_hex(s: &str) -> ConnState {
    match s {
        "01" => ConnState::Established,
        "02" => ConnState::SynSent,
        "03" => ConnState::SynRecv,
        "04" => ConnState::FinWait1,
        "05" => ConnState::FinWait2,
        "06" => ConnState::TimeWait,
        "08" => ConnState::CloseWait,
        "09" => ConnState::LastAck,
        "0A" | "0a" => ConnState::Listen,
        "0B" | "0b" => ConnState::Closing,
        _ => ConnState::Unknown,
    }
}
