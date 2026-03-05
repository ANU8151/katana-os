use std::os::unix::io::{AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use nix::sys::signal::{sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::{pipe, Pid};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ReaperError {
    #[error("failed to create notification pipe: {0}")]
    Pipe(nix::Error),
    #[error("failed to install SIGCHLD handler: {0}")]
    Signal(nix::Error),
}

/// Raw fd for the write-end of the self-pipe. Accessed from signal handler context
/// where only async-signal-safe operations are allowed.
static PIPE_WR_FD: AtomicI32 = AtomicI32::new(-1);
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Signal handler for SIGCHLD.
///
/// Reaps all zombie children, then writes a single byte to the notification pipe
/// so the async runtime knows a child exited.
extern "C" fn sigchld_handler(_sig: nix::libc::c_int) {
    // Reap all zombies in a loop.
    loop {
        match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) | Err(_) => break,
            Ok(_) => {}
        }
    }

    // Notify the async side that at least one child exited.
    // SAFETY: libc::write to a pipe is async-signal-safe per POSIX.
    let fd = PIPE_WR_FD.load(Ordering::Relaxed);
    if fd >= 0 {
        unsafe {
            nix::libc::write(fd, [1u8].as_ptr().cast(), 1);
        }
    }
}

/// Async-side receiver for child-exit notifications from the signal handler.
pub struct Receiver {
    /// Read-end of the self-pipe. We own this fd.
    pipe_rd: OwnedFd,
    /// Write-end kept alive so the pipe stays open. Dropped when Receiver drops.
    _pipe_wr: OwnedFd,
}

impl Receiver {
    /// Poll (non-blocking) whether any child exits have been signaled since last drain.
    ///
    /// Returns `true` if at least one notification was read.
    pub fn try_recv(&self) -> bool {
        let mut buf = [0u8; 64];
        let fd = self.pipe_rd.as_raw_fd();
        // SAFETY: read() on a valid non-blocking fd with a valid buffer is safe.
        let n = unsafe { nix::libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        n > 0
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        // Reset the atomic so the signal handler stops writing.
        PIPE_WR_FD.store(-1, Ordering::Relaxed);
    }
}

/// Install the SIGCHLD reaper. Must be called exactly once.
///
/// Returns a [`Receiver`] that the ServiceManager polls to detect child exits.
pub fn install() -> Result<Receiver, ReaperError> {
    if INSTALLED.swap(true, Ordering::SeqCst) {
        panic!("reaper::install() called more than once");
    }

    let (pipe_rd, pipe_wr) = pipe().map_err(ReaperError::Pipe)?;

    // Make the read end non-blocking so try_recv() never blocks.
    set_nonblock(&pipe_rd);

    // Publish the raw fd to the signal handler.
    PIPE_WR_FD.store(pipe_wr.as_raw_fd(), Ordering::Release);

    // SAFETY: sigchld_handler only calls async-signal-safe functions (waitpid, write).
    // SA_NOCLDSTOP avoids spurious SIGCHLD for stopped (not exited) children.
    // SA_RESTART prevents EINTR on slow syscalls.
    let action = SigAction::new(
        SigHandler::Handler(sigchld_handler),
        SaFlags::SA_NOCLDSTOP | SaFlags::SA_RESTART,
        SigSet::empty(),
    );
    // SAFETY: The handler function is async-signal-safe.
    unsafe {
        sigaction(Signal::SIGCHLD, &action).map_err(ReaperError::Signal)?;
    }

    Ok(Receiver {
        pipe_rd,
        _pipe_wr: pipe_wr,
    })
}

fn set_nonblock(fd: &OwnedFd) {
    let raw = fd.as_raw_fd();
    // SAFETY: fcntl F_GETFL/F_SETFL on a valid fd is safe.
    unsafe {
        let flags = nix::libc::fcntl(raw, nix::libc::F_GETFL);
        nix::libc::fcntl(raw, nix::libc::F_SETFL, flags | nix::libc::O_NONBLOCK);
    }
}
