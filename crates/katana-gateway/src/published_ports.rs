//! Boot-local nftables rules for workload ingress and IPv4 egress.
use std::fmt::Write as _;
use std::io::{self, Write};
use std::net::{Ipv4Addr, TcpListener, UdpSocket};
use std::process::{Command, Stdio};

use katana_common::workload_ports::{PortProtocol, PublishedPort};
use uuid::Uuid;

pub fn prepare() -> io::Result<()> {
    // Drop routed tenant-to-tenant traffic, direct external access to guest
    // addresses, and guest access to host listeners. Host-initiated flows and
    // same-tenant L2 traffic can still pass.
    apply(
        r#"add table inet katana_workload_filter
delete table inet katana_workload_filter
table inet katana_workload_filter {
    chain input {
        type filter hook input priority filter; policy accept;
        iifname "ktb*" ct state { established, related } accept
        iifname "ktb*" ip protocol icmp accept
        iifname "ktb*" drop
    }
    chain forward {
        type filter hook forward priority filter; policy accept;
        meta nfproto ipv6 iifname "ktb*" drop
        meta nfproto ipv6 oifname "ktb*" drop
    }
}
"#,
    )?;
    if std::fs::read_to_string("/proc/sys/net/ipv4/ip_forward")?.trim() != "1" {
        std::fs::write("/proc/sys/net/ipv4/ip_forward", "1")?;
    }
    Ok(())
}

pub fn install(id: Uuid, vni: u32, ip: Ipv4Addr, ports: &[PublishedPort]) -> io::Result<()> {
    for port in ports {
        let address = (Ipv4Addr::UNSPECIFIED, port.host);
        match port.protocol {
            PortProtocol::Tcp => TcpListener::bind(address).map(drop),
            PortProtocol::Udp => UdpSocket::bind(address).map(drop),
        }
        .map_err(|error| {
            io::Error::new(
                error.kind(),
                format!(
                    "host port {}/{} is unavailable: {error}",
                    port.host, port.protocol
                ),
            )
        })?;
    }
    apply(&rules(id, vni, ip, ports))
}

pub fn remove(id: Uuid) -> io::Result<()> {
    let table = table(id);
    // nft's add (without excl) succeeds even when the table already exists.
    apply(&format!("add table ip {table}\ndelete table ip {table}\n"))
}

fn table(id: Uuid) -> String {
    format!("katana_w_{}", id.simple())
}

fn rules(id: Uuid, vni: u32, ip: Ipv4Addr, ports: &[PublishedPort]) -> String {
    let table = table(id);
    let bridge = format!("ktb{vni:x}");
    let mut script = format!("add table ip {table}\ndelete table ip {table}\n");
    let _ = writeln!(
        script,
        "table ip {table} {{\n    chain prerouting {{\n        type nat hook prerouting priority dstnat; policy accept;"
    );
    for port in ports {
        let _ = writeln!(
            script,
            "        iifname != \"ktb*\" fib daddr type local {} dport {} dnat to {ip}:{}",
            port.protocol, port.host, port.guest,
        );
    }
    let _ = writeln!(
        script,
        r#"    }}
    chain forward {{
        type filter hook forward priority filter; policy accept;
        iifname "{bridge}" fib saddr . iif oif missing drop
        iifname "{bridge}" oifname "ktb*" oifname != "{bridge}" drop
        oifname "{bridge}" iifname != "{bridge}" ip daddr {ip} ct status dnat jump published
        oifname "{bridge}" iifname != "{bridge}" ip daddr {ip} ct state {{ established, related }} accept
        oifname "{bridge}" iifname != "{bridge}" ip daddr {ip} drop
    }}
    chain published {{"#,
    );
    for port in ports {
        let _ = writeln!(
            script,
            "        meta l4proto {} ct original proto-dst {} {} dport {} accept",
            port.protocol, port.host, port.protocol, port.guest,
        );
    }
    script.push_str("        drop\n    }\n    chain output {\n        type nat hook output priority dstnat; policy accept;\n");
    for port in ports {
        let _ = writeln!(
            script,
            "        ip daddr != 127.0.0.0/8 fib daddr type local {} dport {} dnat to {ip}:{}",
            port.protocol, port.host, port.guest,
        );
    }
    script.push_str("    }\n    chain mark_published {\n        type filter hook postrouting priority filter; policy accept;\n");
    for port in ports {
        let mark = crate::policy::PUBLISHED_PORT_MARK | u32::from(port.host);
        let _ = writeln!(
            script,
            r#"        oifname "{bridge}" ip daddr {ip} ct status dnat meta l4proto {} ct original proto-dst {} {} dport {} meta mark set meta mark & 0x7fff0000 | 0x{mark:08x}"#,
            port.protocol, port.host, port.protocol, port.guest,
        );
    }
    let _ = writeln!(
        script,
        "    }}\n    chain postrouting {{\n        type nat hook postrouting priority srcnat; policy accept;\n        iifname \"{bridge}\" oifname != \"ktb*\" ip saddr {ip} masquerade\n    }}\n}}"
    );
    script
}

fn apply(script: &str) -> io::Result<()> {
    let mut child = Command::new("nft")
        .args(["-f", "-"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let input = child
        .stdin
        .take()
        .map(|mut stdin| stdin.write_all(script.as_bytes()));
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "apply workload nftables rules: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    input.transpose()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_tcp_and_udp_only_for_local_destinations() {
        let script = rules(
            Uuid::nil(),
            1000,
            "10.42.0.2".parse().unwrap(),
            &["8080:80".parse().unwrap(), "5353:53/udp".parse().unwrap()],
        );
        assert!(script.contains(
            "iifname != \"ktb*\" fib daddr type local tcp dport 8080 dnat to 10.42.0.2:80"
        ));
        assert!(script.contains("fib daddr type local udp dport 5353 dnat to 10.42.0.2:53"));
        assert!(script.contains("type filter hook postrouting priority filter"));
        assert!(script.contains("ct original proto-dst 8080 tcp dport 80 meta mark set meta mark & 0x7fff0000 | 0x80001f90"));
        assert!(
            script.contains("iifname \"ktb3e8\" oifname != \"ktb*\" ip saddr 10.42.0.2 masquerade")
        );
    }
}
