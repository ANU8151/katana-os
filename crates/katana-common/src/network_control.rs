//! Local control messages for the network reconciler.
use serde::{Deserialize, Serialize};

pub const SOCKET: &str = "/run/katana/network-control.sock";
pub const MAX_REQUEST: usize = 4096;

#[derive(Serialize, Deserialize)]
pub enum Request {
    ApplyConfig,
    SetDns(Dns),
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dns {
    pub nameservers: Vec<String>,
    pub search_domains: Vec<String>,
}

impl Dns {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.nameservers.is_empty()
            || self
                .nameservers
                .iter()
                .any(|s| s.parse::<std::net::IpAddr>().is_err())
        {
            return Err("expected one or more nameserver IP addresses");
        }
        validate_search_domains(&self.search_domains)
    }
}

/// Domains are emitted verbatim on one resolv.conf search line, including
/// when MachineConfig supplies only a search list and DHCP supplies the IPs.
pub fn validate_search_domains(domains: &[String]) -> Result<(), &'static str> {
    if domains.iter().any(|d| {
        d.is_empty()
            || d.len() > 254
            || d.strip_suffix('.')
                .unwrap_or(d)
                .split('.')
                .any(|label| label.is_empty() || label.len() > 63)
            || !d
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))
    }) {
        return Err("invalid DNS search domain");
    }
    Ok(())
}
