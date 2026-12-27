use super::DeclarativeNetworkState;
use katana_common::network_control::{Dns, Request, MAX_REQUEST, SOCKET};
use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use tokio::io::AsyncReadExt;
use tokio::net::{UnixListener, UnixStream};

pub(super) fn listen() -> io::Result<UnixListener> {
    fs::create_dir_all("/run/katana")?;
    if let Err(e) = fs::remove_file(SOCKET) {
        if e.kind() != io::ErrorKind::NotFound {
            return Err(e);
        }
    }
    let socket = UnixListener::bind(SOCKET)?;
    fs::set_permissions(SOCKET, Permissions::from_mode(0o600))?;
    Ok(socket)
}

pub(super) async fn receive(stream: &mut UnixStream) -> anyhow::Result<Request> {
    anyhow::ensure!(
        stream.peer_cred()?.uid() == 0,
        "network control requires root"
    );
    let mut data = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(1),
        stream.take(MAX_REQUEST as u64 + 1).read_to_end(&mut data),
    )
    .await??;
    anyhow::ensure!(
        data.len() <= MAX_REQUEST,
        "network control message too large"
    );
    Ok(serde_json::from_slice(&data)?)
}

fn publish(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    if fs::read(path).is_ok_and(|current| current == contents) {
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(
        path.parent()
            .ok_or_else(|| io::Error::other("missing parent"))?,
    )?;
    file.write_all(contents)?;
    file.as_file()
        .set_permissions(Permissions::from_mode(mode))?;
    file.persist(path)?;
    Ok(())
}

/// Only katana-network writes the tmpfs targets. The rootfs symlinks are immutable.
pub(super) fn apply(
    run: &Path,
    kernel: &Path,
    config_digest: &str,
    state: &mut DeclarativeNetworkState,
    lease: &[String],
    request: Option<Request>,
) -> anyhow::Result<()> {
    let path = run.join("katana/dns-override.json");
    // Preserve SetDns across daemon restarts within this boot. Invalidate on
    // config replacement even if the API couldn't reach the control socket.
    let override_dns = match request {
        Some(Request::SetDns(dns)) => {
            dns.validate().map_err(anyhow::Error::msg)?;
            publish(&path, &serde_json::to_vec(&(config_digest, &dns))?, 0o600)?;
            Some(dns)
        }
        Some(Request::ApplyConfig) => None,
        None => match fs::read(&path) {
            Ok(data) => {
                let (digest, dns): (String, Dns) = serde_json::from_slice(&data)?;
                (digest == config_digest).then_some(dns)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        },
    };
    if let Some(dns) = override_dns {
        state.dns_servers = dns.nameservers;
        state.search_domains = dns.search_domains;
    } else {
        if let Err(e) = fs::remove_file(path) {
            if e.kind() != io::ErrorKind::NotFound {
                return Err(e.into());
            }
        }
        if state.dns_servers.is_empty() {
            state.dns_servers = lease.to_vec();
        }
    }
    let mut content = String::new();
    for server in &state.dns_servers {
        content.push_str(&format!("nameserver {server}\n"));
    }
    if !state.search_domains.is_empty() {
        content.push_str(&format!("search {}\n", state.search_domains.join(" ")));
    }
    publish(&run.join("resolv.conf"), content.as_bytes(), 0o644)?;
    if let Some(host) = &state.hostname {
        if fs::read_to_string(kernel)?.trim() != host {
            fs::write(kernel, host)?;
        }
        publish(&run.join("hostname"), format!("{host}\n").as_bytes(), 0o644)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
