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

fn stage(parent: &Path, contents: &[u8], mode: u32) -> io::Result<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(contents)?;
    file.as_file()
        .set_permissions(Permissions::from_mode(mode))?;
    Ok(file)
}

fn publish(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    if fs::read(path).is_ok_and(|current| current == contents) {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent"))?;
    stage(parent, contents, mode)?.persist(path)?;
    Ok(())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

// Machine.ApplyConfig replaces the config atomically. A byte-identical reapply
// must expire SetDns even when the daemon missed the control notification.
pub(super) fn revision(path: &Path, digest: &str) -> String {
    use std::os::unix::fs::MetadataExt;
    match fs::metadata(path) {
        Ok(meta) => format!(
            "{digest}:{}:{}:{}",
            meta.ino(),
            meta.ctime(),
            meta.ctime_nsec()
        ),
        Err(_) => digest.to_owned(),
    }
}

fn saved_override(path: &Path, revision: &str) -> io::Result<Option<Dns>> {
    let data = match fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    if let Ok((saved, dns)) = serde_json::from_slice::<(String, Dns)>(&data) {
        if saved == revision && dns.validate().is_ok() {
            return Ok(Some(dns));
        }
    }
    // A damaged or superseded boot override must not block reconciliation.
    remove_if_present(path)?;
    Ok(None)
}

fn resolver_contents(servers: &[String], domains: &[String]) -> String {
    let mut content = String::new();
    for server in servers {
        content.push_str(&format!("nameserver {server}\n"));
    }
    if !domains.is_empty() {
        content.push_str(&format!("search {}\n", domains.join(" ")));
    }
    content
}

fn apply_hostname(run: &Path, kernel: &Path, desired: Option<&str>) -> io::Result<String> {
    // Capture the pre-configuration name once per boot, including across
    // katana-network restarts. Removing machine.hostname restores this name.
    let initial = run.join("katana/initial-hostname");
    let current = fs::read_to_string(kernel)?;
    let baseline = match fs::read_to_string(&initial) {
        Ok(host) => host,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let host = match current.trim() {
                "" | "(none)" => "localhost",
                name => name,
            };
            publish(&initial, host.as_bytes(), 0o600)?;
            host.to_owned()
        }
        Err(error) => return Err(error),
    };
    let host = desired.unwrap_or(&baseline);
    if current.trim() != host {
        fs::write(kernel, host)?;
    }
    publish(&run.join("hostname"), format!("{host}\n").as_bytes(), 0o644)?;
    Ok(host.to_owned())
}

/// Only katana-network writes the tmpfs targets. The rootfs symlinks are immutable.
pub(super) fn apply(
    run: &Path,
    kernel: &Path,
    revision: &str,
    state: &mut DeclarativeNetworkState,
    lease: &[String],
    request: Option<Request>,
) -> anyhow::Result<()> {
    let path = run.join("katana/dns-override.json");
    let resolver = run.join("resolv.conf");
    let setting_dns = matches!(request, Some(Request::SetDns(_)));
    if !setting_dns {
        match apply_hostname(run, kernel, state.hostname.as_deref()) {
            Ok(hostname) => state.hostname = Some(hostname),
            Err(error) => {
                tracing::warn!(%error, "hostname reconciliation failed");
                state.warnings.push(format!("apply hostname: {error}"));
            }
        }
    }
    let active = match request {
        Some(Request::SetDns(dns)) => {
            dns.validate().map_err(anyhow::Error::msg)?;
            Some(dns)
        }
        Some(Request::ApplyConfig) => {
            remove_if_present(&path)?;
            None
        }
        None => saved_override(&path, revision)?,
    };
    if let Some(dns) = &active {
        state.dns_servers.clone_from(&dns.nameservers);
        state.search_domains.clone_from(&dns.search_domains);
    } else if state.dns_servers.is_empty() {
        state.dns_servers = lease.to_vec();
    }
    let content = resolver_contents(&state.dns_servers, &state.search_domains);
    if setting_dns {
        // Stage the resolver first. A failed SetDns must not install a new
        // override that unexpectedly takes effect on the next lease renewal.
        let staged = stage(run, content.as_bytes(), 0o644)?;
        let previous = match fs::read(&path) {
            Ok(data) => Some(data),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        publish(&path, &serde_json::to_vec(&(revision, active))?, 0o600)?;
        if let Err(error) = staged.persist(&resolver) {
            match previous {
                Some(data) => publish(&path, &data, 0o600)?,
                None => remove_if_present(&path)?,
            }
            return Err(error.error.into());
        }
    } else {
        publish(&resolver, content.as_bytes(), 0o644)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests;
