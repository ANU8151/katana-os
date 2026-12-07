//! File generation controllers (Talos-style).
//!
//! - [`EtcFileController`] — generates /etc/resolv.conf, /etc/hosts, /etc/hostname
//!   from resource state. Atomically writes via tempfile + rename.

mod etc;

pub use etc::EtcFileController;

use serde::{Deserialize, Serialize};

pub const RES_ETC_FILE: &str = "EtcFile";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EtcFileSpec {
    pub path: String,
    pub contents: String,
    pub mode: u32,
}
