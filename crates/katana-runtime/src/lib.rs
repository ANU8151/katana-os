// SAFETY: This crate uses unsafe blocks in src/agent.rs for AF_VSOCK socket
// syscalls (socket, connect, setsockopt). These are clearly marked with
// per-block SAFETY comments. All other modules are safe Rust.
#![allow(unsafe_code)]

pub mod agent;
pub mod config;
pub mod containerd;
pub mod error;
mod identity;
mod kata_sandbox;
mod network;
pub mod runtime;
mod secrets;
pub mod stats;
pub mod vm;

pub use runtime::RuntimeManager;
