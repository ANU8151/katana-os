use std::{
    collections::VecDeque,
    net::Ipv4Addr,
    sync::{Arc, Mutex},
};

use serde::Serialize;
use tracing::warn;

pub const DEFAULT_CAPACITY: usize = 4096;
pub const SNAPSHOT_SOCKET_PATH: &str = "/run/katana/network-flight-recorder.sock";

#[derive(Clone, Debug, Serialize)]
pub struct ConnectionEvent {
    pub timestamp_ns: u64,
    pub pid: u32,
    pub tgid: u32,
    pub event_type: EventType,
    pub protocol: Protocol,
    pub family: u16,
    pub dst_addr: Ipv4Addr,
    pub dst_port: u16,
    pub payload_len: u32,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EventType {
    Connect,
    UdpSendTo,
    DnsQuery,
    Unknown,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Protocol {
    Tcp,
    Udp,
    Unknown,
}

#[derive(Clone)]
pub struct FlightRecorder {
    capacity: usize,
    events: Arc<Mutex<VecDeque<ConnectionEvent>>>,
}

impl FlightRecorder {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            events: Arc::new(Mutex::new(VecDeque::with_capacity(capacity.max(1)))),
        }
    }

    pub fn push(&self, event: ConnectionEvent) {
        let Ok(mut events) = self.events.lock() else {
            warn!("network flight recorder lock poisoned; dropping event");
            return;
        };
        if events.len() == self.capacity {
            events.pop_front();
        }
        events.push_back(event);
    }

    pub fn snapshot(&self) -> Vec<ConnectionEvent> {
        let Ok(events) = self.events.lock() else {
            warn!("network flight recorder lock poisoned; returning empty snapshot");
            return Vec::new();
        };

        events.iter().cloned().collect()
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RawConnectionEvent {
    pub timestamp_ns: u64,
    pub pid: u32,
    pub tgid: u32,
    pub event_type: u8,
    pub protocol: u8,
    pub family: u16,
    pub dst_port: u16,
    pub _pad: u16,
    pub dst_addr: u32,
    pub payload_len: u32,
}

impl RawConnectionEvent {
    pub const BYTE_LEN: usize = 32;

    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < Self::BYTE_LEN {
            return None;
        }

        Some(Self {
            timestamp_ns: u64::from_ne_bytes(bytes[0..8].try_into().ok()?),
            pid: u32::from_ne_bytes(bytes[8..12].try_into().ok()?),
            tgid: u32::from_ne_bytes(bytes[12..16].try_into().ok()?),
            event_type: bytes[16],
            protocol: bytes[17],
            family: u16::from_ne_bytes(bytes[18..20].try_into().ok()?),
            dst_port: u16::from_ne_bytes(bytes[20..22].try_into().ok()?),
            _pad: u16::from_ne_bytes(bytes[22..24].try_into().ok()?),
            dst_addr: u32::from_be_bytes(bytes[24..28].try_into().ok()?),
            payload_len: u32::from_ne_bytes(bytes[28..32].try_into().ok()?),
        })
    }
}

impl From<RawConnectionEvent> for ConnectionEvent {
    fn from(raw: RawConnectionEvent) -> Self {
        Self {
            timestamp_ns: raw.timestamp_ns,
            pid: raw.pid,
            tgid: raw.tgid,
            event_type: match raw.event_type {
                1 => EventType::Connect,
                2 => EventType::UdpSendTo,
                3 => EventType::DnsQuery,
                _ => EventType::Unknown,
            },
            protocol: match raw.protocol {
                6 => Protocol::Tcp,
                17 => Protocol::Udp,
                _ => Protocol::Unknown,
            },
            family: raw.family,
            dst_addr: Ipv4Addr::from(raw.dst_addr),
            dst_port: raw.dst_port,
            payload_len: raw.payload_len,
        }
    }
}

pub fn configured_capacity() -> usize {
    std::env::var("KATANA_NETWORK_FLIGHT_RECORDER_CAPACITY")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(DEFAULT_CAPACITY)
}
