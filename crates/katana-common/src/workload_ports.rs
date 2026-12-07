use std::collections::HashSet;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub enum PortProtocol {
    Tcp,
    Udp,
}

impl fmt::Display for PortProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PublishedPort {
    pub host: u16,
    pub guest: u16,
    pub protocol: PortProtocol,
}

impl PublishedPort {
    pub fn binding(self) -> (PortProtocol, u16) {
        (self.protocol, self.host)
    }
}

impl FromStr for PublishedPort {
    type Err = String;

    fn from_str(spec: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("invalid port mapping '{spec}', expected host:guest[/tcp|udp]");
        let (ports, protocol) = match spec.split_once('/') {
            None => (spec, PortProtocol::Tcp),
            Some((ports, "tcp")) => (ports, PortProtocol::Tcp),
            Some((ports, "udp")) => (ports, PortProtocol::Udp),
            _ => return Err(invalid()),
        };
        let (host, guest) = ports.split_once(':').ok_or_else(invalid)?;
        let number = |port: &str| {
            if !port.bytes().all(|b| b.is_ascii_digit()) {
                return Err(invalid());
            }
            port.parse::<u16>()
                .ok()
                .filter(|port| *port != 0)
                .ok_or_else(invalid)
        };
        Ok(Self {
            host: number(host)?,
            guest: number(guest)?,
            protocol,
        })
    }
}

impl fmt::Display for PublishedPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.host, self.guest)?;
        if self.protocol == PortProtocol::Udp {
            write!(f, "/udp")?;
        }
        Ok(())
    }
}

pub fn parse_published_ports(specs: &[String]) -> Result<Vec<PublishedPort>, String> {
    let mut bindings = HashSet::new();
    specs
        .iter()
        .map(|spec| {
            let port = spec.parse::<PublishedPort>()?;
            if port.protocol == PortProtocol::Tcp && matches!(port.host, 50051 | 9090) {
                return Err(format!(
                    "host TCP port {} is reserved for node management",
                    port.host
                ));
            }
            if !bindings.insert(port.binding()) {
                return Err(format!(
                    "duplicate host binding {}/{}",
                    port.host, port.protocol
                ));
            }
            Ok(port)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tcp_and_udp_and_rejects_invalid_ports() {
        let tcp: PublishedPort = "8080:80".parse().unwrap();
        assert_eq!(tcp.host, 8080);
        assert_eq!(tcp.guest, 80);
        assert_eq!(tcp.protocol, PortProtocol::Tcp);
        assert_eq!("8080:80/tcp".parse::<PublishedPort>().unwrap(), tcp);
        assert_eq!(
            "53:53/udp".parse::<PublishedPort>().unwrap().to_string(),
            "53:53/udp"
        );
        for spec in [
            "80",
            "0:80",
            "80:0",
            "65536:80",
            "+80:80",
            "1:2:3",
            "80:80/sctp",
        ] {
            assert!(spec.parse::<PublishedPort>().is_err(), "{spec}");
        }
        let parse = |specs: &[&str]| {
            parse_published_ports(&specs.iter().map(|s| s.to_string()).collect::<Vec<_>>())
        };
        assert!(parse(&["8080:80", "8080:81/tcp"]).is_err());
        assert!(parse(&["8080:80", "8080:81/udp"]).is_ok());
        assert!(parse(&["50051:80"]).is_err());
    }
}
