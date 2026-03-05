// SAFETY: This crate uses unsafe blocks in src/agent.rs for AF_VSOCK socket
// syscalls (socket, connect, setsockopt). These are clearly marked with
// per-block SAFETY comments. All other modules are safe Rust.
#![allow(unsafe_code)]

pub mod agent;
pub mod config;
pub mod error;
pub mod runtime;
pub mod shim;
pub mod virtiofsd;
pub mod vm;

pub use runtime::RuntimeManager;
