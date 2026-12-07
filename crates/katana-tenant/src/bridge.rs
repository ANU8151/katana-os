use std::net::Ipv4Addr;
use std::path::Path;
use std::process::Command;

use ipnet::Ipv4Net;

use crate::{TenantError, TenantResult};

pub fn name(vni: u32) -> String {
    format!("ktb{vni:x}")
}

pub fn gateway(subnet: Ipv4Net) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(subnet.network()) + 1)
}

pub fn ensure(vni: u32, subnet: Ipv4Net) -> TenantResult<()> {
    validate_subnet(subnet, &[])?;
    let name = name(vni);
    let interface = Path::new("/sys/class/net").join(&name);
    if !interface.exists() {
        ip(&["link", "add", &name, "type", "bridge"])?;
    }
    if !interface.join("bridge").is_dir() {
        return Err(TenantError::Network {
            message: format!("interface {name} is not a bridge"),
        });
    }
    let addr = format!("{}/{}", gateway(subnet), subnet.prefix_len());
    ip(&["address", "replace", &addr, "dev", &name])?;
    ip(&["link", "set", "dev", &name, "up"])
}

pub fn delete(vni: u32) -> TenantResult<()> {
    let name = name(vni);
    if Path::new("/sys/class/net")
        .join(&name)
        .join("bridge")
        .is_dir()
    {
        ip(&["link", "delete", "dev", &name])?;
    }
    Ok(())
}

pub fn overlaps(a: Ipv4Net, b: Ipv4Net) -> bool {
    a.contains(&b.network()) || b.contains(&a.network())
}

pub fn validate_subnet(subnet: Ipv4Net, allocated: &[Ipv4Net]) -> TenantResult<()> {
    if subnet.prefix_len() > 30 || allocated.iter().any(|other| overlaps(subnet, *other)) {
        return Err(TenantError::Network {
            message: format!("tenant subnet {subnet} must have room for a gateway and workload and must not overlap another tenant"),
        });
    }
    Ok(())
}

pub fn ip(args: &[&str]) -> TenantResult<()> {
    let output = Command::new("ip").args(args).output()?;
    if !output.status.success() {
        return Err(TenantError::Network {
            message: format!(
                "ip {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    Ok(())
}
