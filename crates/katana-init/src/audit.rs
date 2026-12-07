//! Linux kernel audit log consumer (J: Audit Logging).
//!
//! Opens an `AF_NETLINK` socket for `NETLINK_AUDIT`, subscribes to user-space
//! audit events (`AUDIT_USER_AUTH` through `AUDIT_LAST_USER_MSG2`), and writes
//! them to `/var/log/katana/audit.log` (or `/run/katana/audit.log`).
//!
//! Rate limit: 4096 events/second with an 8192-entry backlog ring buffer.
//!
//! Note: This requires `CAP_AUDIT_READ` which PID 1 has by default.

#![allow(unsafe_code)] // raw libc + netlink socket / sockaddr_nl construction

use std::os::unix::io::RawFd;

use tracing::{info, warn};

// Linux audit constants.
const NETLINK_AUDIT: libc::c_int = 9;
const AUDIT_USER_AUTH: u32 = 1100;
const AUDIT_LAST_USER_MSG2: u32 = 2999;
const AUDIT_STATUS_ENABLED: u32 = 1;
const AUDIT_SET: u32 = 1001;
const RATE_LIMIT: u64 = 4096;
const BACKLOG: u32 = 8192;

/// Audit netlink message header.
#[repr(C)]
struct NlMsgHdr {
    nlmsg_len: u32,
    nlmsg_type: u16,
    nlmsg_flags: u16,
    nlmsg_seq: u32,
    nlmsg_pid: u32,
}

/// Spawn the audit log consumer as a background tokio task.
pub fn spawn() {
    tokio::task::spawn_blocking(audit_loop);
}

fn audit_loop() {
    let fd = match open_audit_socket() {
        Ok(fd) => fd,
        Err(e) => {
            warn!(error = %e, "audit: cannot open netlink socket — audit logging disabled");
            return;
        }
    };

    if let Err(e) = enable_audit(fd) {
        warn!(error = %e, "audit: failed to enable audit subsystem");
    }

    info!("audit: listening for kernel audit events");

    let log_path_persistent = "/var/log/katana/audit.log";
    let log_path_ephemeral = "/run/katana/audit.log";

    let mut buf = vec![0u8; 8192];
    let mut rate_count = 0u64;
    let mut rate_window_start = std::time::Instant::now();

    loop {
        let n = unsafe { libc::recv(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len(), 0) };
        if n <= 0 {
            break;
        }
        let data = &buf[..n as usize];

        // Parse the netlink header.
        if data.len() < std::mem::size_of::<NlMsgHdr>() {
            continue;
        }
        let hdr: NlMsgHdr = unsafe { std::ptr::read_unaligned(data.as_ptr() as *const NlMsgHdr) };
        let msg_type = hdr.nlmsg_type as u32;

        // Filter: only user-space audit events.
        if !(AUDIT_USER_AUTH..=AUDIT_LAST_USER_MSG2).contains(&msg_type) {
            continue;
        }

        // Rate limit.
        rate_count += 1;
        let elapsed = rate_window_start.elapsed().as_secs();
        if elapsed >= 1 {
            rate_count = 0;
            rate_window_start = std::time::Instant::now();
        }
        if rate_count > RATE_LIMIT {
            continue;
        }

        // Extract the payload after the header.
        let payload_start = std::mem::size_of::<NlMsgHdr>();
        let payload = if data.len() > payload_start {
            String::from_utf8_lossy(&data[payload_start..]).into_owned()
        } else {
            String::new()
        };

        let line = format!(
            "type={msg_type} msg=audit({:.3}:{}): {}\n",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64(),
            hdr.nlmsg_seq,
            payload.trim()
        );

        // Write to persistent or ephemeral log.
        let log_path = if std::path::Path::new("/var/log/katana").exists() {
            log_path_persistent
        } else {
            log_path_ephemeral
        };

        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
        {
            let _ = f.write_all(line.as_bytes());
        }
    }

    unsafe { libc::close(fd) };
}

fn open_audit_socket() -> Result<RawFd, String> {
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            NETLINK_AUDIT,
        )
    };
    if fd < 0 {
        return Err(format!("socket: {}", std::io::Error::last_os_error()));
    }

    let mut addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    addr.nl_family = libc::AF_NETLINK as u16;
    addr.nl_pid = 0; // kernel assigns
    addr.nl_groups = 0;

    let ret = unsafe {
        libc::bind(
            fd,
            &addr as *const libc::sockaddr_nl as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as u32,
        )
    };
    if ret < 0 {
        unsafe { libc::close(fd) };
        return Err(format!("bind: {}", std::io::Error::last_os_error()));
    }

    Ok(fd)
}

/// Send AUDIT_SET to configure the audit daemon (backlog + rate).
fn enable_audit(fd: RawFd) -> Result<(), String> {
    // Audit status structure (simplified — matches kernel ABI).
    #[repr(C)]
    struct AuditStatus {
        mask: u32,
        enabled: u32,
        failure: u32,
        pid: u32,
        rate_limit: u32,
        backlog_limit: u32,
        lost: u32,
        backlog: u32,
    }

    let status = AuditStatus {
        mask: AUDIT_STATUS_ENABLED | 0x04 | 0x08, // enabled + rate_limit + backlog_limit
        enabled: 1,
        failure: 1,
        pid: std::process::id(),
        rate_limit: RATE_LIMIT as u32,
        backlog_limit: BACKLOG,
        lost: 0,
        backlog: 0,
    };

    let status_bytes: &[u8] = unsafe {
        std::slice::from_raw_parts(
            &status as *const AuditStatus as *const u8,
            std::mem::size_of::<AuditStatus>(),
        )
    };

    let hdr_size = std::mem::size_of::<NlMsgHdr>();
    let total = hdr_size + status_bytes.len();
    let mut msg = vec![0u8; total];

    let hdr = NlMsgHdr {
        nlmsg_len: total as u32,
        nlmsg_type: AUDIT_SET as u16,
        nlmsg_flags: (libc::NLM_F_REQUEST | libc::NLM_F_ACK) as u16,
        nlmsg_seq: 1,
        nlmsg_pid: std::process::id(),
    };

    unsafe {
        std::ptr::write_unaligned(msg.as_mut_ptr() as *mut NlMsgHdr, hdr);
    }
    msg[hdr_size..].copy_from_slice(status_bytes);

    let mut dst: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    dst.nl_family = libc::AF_NETLINK as u16;

    let ret = unsafe {
        libc::sendto(
            fd,
            msg.as_ptr() as *const libc::c_void,
            msg.len(),
            0,
            &dst as *const libc::sockaddr_nl as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as u32,
        )
    };
    if ret < 0 {
        return Err(format!(
            "sendto AUDIT_SET: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}
