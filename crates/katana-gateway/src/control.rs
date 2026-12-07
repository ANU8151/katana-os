use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::config::GatewayConfig;

pub const RUNTIME_DIR: &str = "/run/katana";
pub const LOADED_MARKER: &str = "gateway-loaded";
pub const SOCKET: &str = "/run/katana/gateway.sock";
pub const STATUS_PATH: &str = "/run/katana/gateway-status.json";
pub const SYNC_INTERFACES: u8 = 1;

/// Publication guard held by the gateway daemon while its eBPF programs are attached.
pub struct LoadedMarker(PathBuf);

impl LoadedMarker {
    pub fn clear(run_dir: &Path) -> io::Result<()> {
        remove_marker(&run_dir.join(LOADED_MARKER))
    }

    pub fn publish(run_dir: &Path, cfg: &GatewayConfig) -> io::Result<Self> {
        let attached_at_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_secs();
        let metadata = serde_json::json!({
            "attached_at_unix": attached_at_unix,
            "pid": std::process::id(),
            "interface": cfg.uplink_interface,
            "xdp_mode": cfg.xdp_mode,
        });
        let data = serde_json::to_vec(&metadata)?;
        std::fs::create_dir_all(run_dir)?;
        let path = run_dir.join(LOADED_MARKER);
        let temporary = path.with_extension(format!("{}.tmp", std::process::id()));
        if let Err(error) =
            std::fs::write(&temporary, data).and_then(|()| std::fs::rename(&temporary, &path))
        {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }
        Ok(Self(path))
    }
}

impl Drop for LoadedMarker {
    fn drop(&mut self) {
        if let Err(error) = remove_marker(&self.0) {
            tracing::warn!(%error, path = %self.0.display(), "failed to remove gateway loaded marker");
        }
    }
}

fn remove_marker(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

pub fn ebpf_loaded() -> bool {
    UnixStream::connect(SOCKET).is_ok()
        && std::fs::read(STATUS_PATH)
            .ok()
            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
            .is_some_and(|status| status["ebpf_loaded"] == true)
}

/// Install the policy hook before exposing a new workload's published ports.
/// If the independently supervised gateway is still starting, its
/// reconciliation discovers the interface when it comes up.
pub fn sync_interfaces() -> io::Result<()> {
    let mut stream = match UnixStream::connect(SOCKET) {
        Ok(stream) => stream,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Ok(())
        }
        Err(error) => return Err(error),
    };
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.write_all(&[SYNC_INTERFACES])?;
    let mut reply = [0];
    stream.read_exact(&mut reply)?;
    if reply[0] == 0 {
        Ok(())
    } else {
        Err(io::Error::other(
            "gateway failed to synchronize tenant interfaces",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loaded_marker_creates_runtime_dir_and_is_removed_on_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let run_dir = temp.path().join("katana");
        let path = run_dir.join(LOADED_MARKER);
        LoadedMarker::clear(&run_dir).unwrap();

        let marker = LoadedMarker::publish(&run_dir, &GatewayConfig::default()).unwrap();
        let content: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(content["interface"], "eth0");
        assert_eq!(content["xdp_mode"], "SkbMode");
        assert_eq!(content["pid"], std::process::id());
        assert!(content["attached_at_unix"].as_u64().unwrap() > 0);

        drop(marker);
        assert!(!path.exists());
    }

    #[test]
    fn startup_clears_stale_marker_even_without_ebpf() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(LOADED_MARKER);
        std::fs::write(&path, "stale").unwrap();
        LoadedMarker::clear(temp.path()).unwrap();
        assert!(!path.exists());
    }
}
