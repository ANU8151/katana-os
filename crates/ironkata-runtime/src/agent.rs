use std::io::{Read, Write};
use std::os::unix::io::{FromRawFd, OwnedFd};

use prost::Message;
use tracing::{debug, info};

use crate::error::{IronKataRuntimeError, Result};

/// AF_VSOCK constants.
const AF_VSOCK: i32 = 40;
const SOCK_STREAM: i32 = nix::libc::SOCK_STREAM;

/// Kata-agent default ttrpc port on vsock.
const AGENT_PORT: u32 = 1024;

/// Minimal kata-agent request/response types (prost-derived).
/// Only the fields needed for health-check, exec, and shutdown.

#[derive(Clone, PartialEq, Message)]
pub struct CheckRequest {}

#[derive(Clone, PartialEq, Message)]
pub struct HealthCheckResponse {
    #[prost(enumeration = "ServingStatus", tag = "1")]
    pub status: i32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum ServingStatus {
    #[default]
    Unknown = 0,
    Serving = 1,
    NotServing = 2,
}

impl TryFrom<i32> for ServingStatus {
    type Error = i32;
    fn try_from(v: i32) -> std::result::Result<Self, i32> {
        match v {
            0 => Ok(Self::Unknown),
            1 => Ok(Self::Serving),
            2 => Ok(Self::NotServing),
            other => Err(other),
        }
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct DestroySandboxRequest {}

#[derive(Clone, PartialEq, Message)]
pub struct ExecProcessRequest {
    #[prost(string, tag = "1")]
    pub container_id: String,
    #[prost(string, repeated, tag = "2")]
    pub command: Vec<String>,
    #[prost(string, repeated, tag = "3")]
    pub env: Vec<String>,
}

/// Stream of exec output bytes.
pub struct ExecStream {
    fd: OwnedFd,
}

impl ExecStream {
    /// Read the next length-prefixed chunk of output from the vsock fd.
    /// Returns None when the stream ends or on error.
    pub fn read_chunk(&self) -> Option<Vec<u8>> {
        use std::os::unix::io::AsRawFd;

        // SAFETY: We create a duplicate File handle from the fd for reading.
        // The fd is valid for the lifetime of ExecStream. We use dup() to
        // avoid consuming the fd so we can call read_chunk multiple times.
        let raw = self.fd.as_raw_fd();
        let dup_raw = unsafe { nix::libc::dup(raw) };
        if dup_raw < 0 {
            return None;
        }
        // SAFETY: dup_raw is a freshly dup'd valid fd; wrapping in File gives ownership.
        let mut file = unsafe { std::fs::File::from_raw_fd(dup_raw) };

        // Read 4-byte length prefix.
        let mut len_buf = [0u8; 4];
        file.read_exact(&mut len_buf).ok()?;
        let chunk_len = u32::from_be_bytes(len_buf) as usize;

        if chunk_len == 0 {
            return None;
        }

        let mut buf = vec![0u8; chunk_len];
        file.read_exact(&mut buf).ok()?;
        Some(buf)
    }
}

/// sockaddr_vm for AF_VSOCK (must match kernel struct).
#[repr(C)]
struct SockaddrVm {
    svm_family: u16,
    svm_reserved1: u16,
    svm_port: u32,
    svm_cid: u32,
    svm_zero: [u8; 4],
}

/// Client for communicating with kata-agent inside a microVM via vsock.
pub struct AgentClient {
    vsock_cid: u32,
    port: u32,
}

impl AgentClient {
    /// Connect to kata-agent at the given vsock CID.
    pub async fn connect(cid: u32) -> Result<Self> {
        // Verify we can open a vsock socket (quick sanity check).
        // Actual connections are made per-RPC to avoid holding sockets.
        let fd = create_vsock_socket().map_err(|_e| IronKataRuntimeError::VsockConnect {
            vm_id: String::new(),
            cid,
        })?;
        // Drop the test socket immediately.
        drop(fd);

        Ok(Self {
            vsock_cid: cid,
            port: AGENT_PORT,
        })
    }

    /// Ping kata-agent (health check).
    pub async fn ping(&self) -> Result<()> {
        let cid = self.vsock_cid;
        let port = self.port;

        tokio::task::spawn_blocking(move || -> Result<()> {
            let fd = connect_vsock(cid, port)?;
            let mut stream = fd_to_stream(fd);

            // Encode a CheckRequest.
            let req = CheckRequest {};
            let mut buf = Vec::new();
            req.encode(&mut buf).map_err(|e| {
                IronKataRuntimeError::Serialization(format!("encode ping: {e}"))
            })?;

            // Write length-prefixed message.
            let len = (buf.len() as u32).to_be_bytes();
            stream.write_all(&len)?;
            stream.write_all(&buf)?;

            // Read response (length prefix + body).
            let mut len_buf = [0u8; 4];
            stream.read_exact(&mut len_buf)?;
            let resp_len = u32::from_be_bytes(len_buf) as usize;

            let mut resp_buf = vec![0u8; resp_len];
            stream.read_exact(&mut resp_buf)?;

            debug!(cid, "kata-agent ping OK");
            Ok(())
        })
        .await
        .map_err(|_e| IronKataRuntimeError::AgentTimeout {
            vm_id: String::new(),
            elapsed_ms: 0,
        })?
    }

    /// Execute a process inside the VM's container.
    pub async fn exec(
        &self,
        container_id: &str,
        command: Vec<String>,
        env: Vec<String>,
    ) -> Result<ExecStream> {
        let cid = self.vsock_cid;
        let port = self.port;
        let container_id = container_id.to_string();

        let fd = tokio::task::spawn_blocking(move || {
            let fd = connect_vsock(cid, port)?;

            let req = ExecProcessRequest {
                container_id,
                command,
                env,
            };
            let mut buf = Vec::new();
            req.encode(&mut buf).map_err(|e| {
                IronKataRuntimeError::Serialization(format!("encode exec: {e}"))
            })?;

            let mut stream = fd_to_stream(fd);
            let len = (buf.len() as u32).to_be_bytes();
            stream.write_all(&len)?;
            stream.write_all(&buf)?;

            // Return the fd for streaming output.
            Ok::<OwnedFd, IronKataRuntimeError>(stream_to_fd(stream))
        })
        .await
        .map_err(|e| IronKataRuntimeError::Serialization(format!("exec join: {e}")))??;

        Ok(ExecStream { fd })
    }

    /// Request kata-agent to destroy the sandbox (graceful shutdown).
    pub async fn shutdown(&self) -> Result<()> {
        let cid = self.vsock_cid;
        let port = self.port;

        tokio::task::spawn_blocking(move || -> Result<()> {
            let fd = connect_vsock(cid, port)?;
            let mut stream = fd_to_stream(fd);

            let req = DestroySandboxRequest {};
            let mut buf = Vec::new();
            req.encode(&mut buf).map_err(|e| {
                IronKataRuntimeError::Serialization(format!("encode shutdown: {e}"))
            })?;

            let len = (buf.len() as u32).to_be_bytes();
            stream.write_all(&len)?;
            stream.write_all(&buf)?;

            // Best-effort read of ack — don't fail if the guest is already shutting down.
            let mut ack = [0u8; 4];
            let _ = stream.read(&mut ack);

            info!(cid, "kata-agent shutdown sent");
            Ok(())
        })
        .await
        .map_err(|e| IronKataRuntimeError::Serialization(format!("shutdown join: {e}")))??;

        Ok(())
    }
}

// ── Raw vsock helpers ──────────────────────────────────────────────────────

/// Create an AF_VSOCK socket.
fn create_vsock_socket() -> Result<OwnedFd> {
    // SAFETY: socket() creates a new file descriptor. AF_VSOCK + SOCK_STREAM
    // is a well-defined combination on Linux. The returned fd is wrapped in
    // OwnedFd for automatic cleanup.
    let fd = unsafe { nix::libc::socket(AF_VSOCK, SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(IronKataRuntimeError::Io(std::io::Error::last_os_error()));
    }
    // Set receive timeout before wrapping in OwnedFd.
    let timeout = nix::libc::timeval {
        tv_sec: 5,
        tv_usec: 0,
    };
    // SAFETY: setsockopt with SO_RCVTIMEO sets the receive timeout on the
    // socket. The timeval struct is stack-allocated and valid for the call.
    // fd is still a valid raw descriptor at this point.
    unsafe {
        nix::libc::setsockopt(
            fd,
            nix::libc::SOL_SOCKET,
            nix::libc::SO_RCVTIMEO,
            &timeout as *const nix::libc::timeval as *const nix::libc::c_void,
            std::mem::size_of::<nix::libc::timeval>() as nix::libc::socklen_t,
        );
    }

    // SAFETY: fd is a valid, newly created file descriptor from socket().
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };

    Ok(owned)
}

/// Connect to a vsock CID:port and return the owned fd.
fn connect_vsock(cid: u32, port: u32) -> Result<OwnedFd> {
    let fd = create_vsock_socket()?;

    let addr = SockaddrVm {
        svm_family: AF_VSOCK as u16,
        svm_reserved1: 0,
        svm_port: port,
        svm_cid: cid,
        svm_zero: [0; 4],
    };

    use std::os::unix::io::AsRawFd;
    let raw = fd.as_raw_fd();

    // SAFETY: connect() on a valid socket fd with a properly initialized
    // sockaddr_vm struct. The address struct is stack-allocated and lives
    // for the duration of the syscall.
    let ret = unsafe {
        nix::libc::connect(
            raw,
            &addr as *const SockaddrVm as *const nix::libc::sockaddr,
            std::mem::size_of::<SockaddrVm>() as nix::libc::socklen_t,
        )
    };

    if ret < 0 {
        return Err(IronKataRuntimeError::VsockConnect {
            vm_id: String::new(),
            cid,
        });
    }

    debug!(cid, port, "vsock connected");
    Ok(fd)
}

/// Convert an OwnedFd into a std::net::TcpStream-like object for read/write.
/// We use std::fs::File as the underlying I/O type since vsock fds support
/// standard read/write syscalls.
fn fd_to_stream(fd: OwnedFd) -> std::fs::File {
    use std::os::unix::io::IntoRawFd;
    let raw = fd.into_raw_fd();
    // SAFETY: raw is a valid file descriptor from a connected vsock socket.
    // We transfer ownership to File which will close it on drop.
    unsafe { std::fs::File::from_raw_fd(raw) }
}

/// Convert a std::fs::File back to OwnedFd.
fn stream_to_fd(file: std::fs::File) -> OwnedFd {
    use std::os::unix::io::IntoRawFd;
    let raw = file.into_raw_fd();
    // SAFETY: raw is a valid fd from a File we own. Transferring back to OwnedFd.
    unsafe { OwnedFd::from_raw_fd(raw) }
}
