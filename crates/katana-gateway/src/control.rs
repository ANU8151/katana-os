use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

pub const SOCKET: &str = "/run/katana/gateway.sock";
pub const STATUS_PATH: &str = "/run/katana/gateway-status.json";
pub const SYNC_INTERFACES: u8 = 1;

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
