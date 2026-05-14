#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{KatanaError, Result};

/// katanactl CLI configuration — talosconfig-compatible layout.
///
/// File: `~/.katana/config.yaml`  (override with `IKATA_CONFIG` env var).
///
/// ```yaml
/// context: my-cluster
/// contexts:
///   my-cluster:
///     endpoints:
///       - https://192.168.0.10:50051
///     nodes:
///       - 192.168.0.10
///     ca:  <base64-encoded PEM>
///     crt: <base64-encoded PEM>
///     key: <base64-encoded PEM>
/// ```
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KatanaConfig {
    /// Active context name.  Accepts both `active_context` and `context` keys.
    #[serde(alias = "context", default)]
    pub active_context: String,
    pub contexts: HashMap<String, NodeContext>,
}

/// A single node context.
///
/// Cert fields (`ca`, `crt`, `key`) accept three formats, tried in order:
///   1. Inline PEM  — value starts with `-----BEGIN`
///   2. Base64      — decoded; result must start with `-----BEGIN`
///   3. File path   — value is read from disk
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeContext {
    /// gRPC endpoints.  Accepts a single string (`endpoint: "..."`) or a list.
    /// The first entry is used as the primary; others are kept for future
    /// load-balancing / failover support.
    #[serde(
        deserialize_with = "deserialize_string_or_vec",
        alias = "endpoint",
        default
    )]
    pub endpoints: Vec<String>,

    /// Default target nodes for multi-node fan-out (IP addresses without port).
    #[serde(default)]
    pub nodes: Vec<String>,

    /// CA cert: base64-encoded PEM, inline PEM, or file path.
    #[serde(alias = "ca_cert", default)]
    pub ca: String,

    /// Client cert: base64-encoded PEM, inline PEM, or file path.
    #[serde(alias = "client_cert", alias = "cert", default)]
    pub crt: String,

    /// Client key: base64-encoded PEM, inline PEM, or file path.
    #[serde(alias = "client_key", default)]
    pub key: String,
}

impl NodeContext {
    /// Primary gRPC endpoint (first in the list).
    pub fn primary_endpoint(&self) -> &str {
        self.endpoints.first().map(String::as_str).unwrap_or("")
    }

    /// Read the CA cert PEM.
    pub fn read_ca(&self) -> Result<String> {
        read_pem_field(&self.ca, "ca")
    }

    /// Read the client cert PEM.
    pub fn read_crt(&self) -> Result<String> {
        read_pem_field(&self.crt, "crt")
    }

    /// Read the client key PEM.
    pub fn read_key(&self) -> Result<String> {
        read_pem_field(&self.key, "key")
    }
}

/// Resolve a cert field value to PEM:
///   1. Inline PEM  (`-----BEGIN …`)
///   2. Base64-encoded PEM
///   3. File path
fn read_pem_field(value: &str, label: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(KatanaError::ConnectionFailed {
            endpoint: String::new(),
            reason: format!(
                "{label} is empty — run 'katanactl machine gen-config' to pre-generate certs"
            ),
        });
    }

    // 1. Inline PEM.
    if trimmed.starts_with("-----BEGIN") {
        return Ok(trimmed.to_string());
    }

    // 2. Base64 — decode and check for PEM header.
    if let Ok(decoded) = base64_decode(trimmed) {
        let pem = String::from_utf8(decoded).unwrap_or_default();
        if pem.trim_start().starts_with("-----BEGIN") {
            return Ok(pem);
        }
    }

    // 3. File path.
    std::fs::read_to_string(trimmed).map_err(|e| KatanaError::ConnectionFailed {
        endpoint: String::new(),
        reason: format!("read {label} from {trimmed}: {e}"),
    })
}

/// Standard Base64 decode (no padding required).
fn base64_decode(s: &str) -> std::result::Result<Vec<u8>, ()> {
    // Use only the alphabet chars; ignore whitespace.
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    // Pad to a multiple of 4.
    let pad = (4 - clean.len() % 4) % 4;
    let padded = format!("{}{}", clean, "=".repeat(pad));
    let mut buf = Vec::new();
    if base64_decode_inner(padded.as_bytes(), &mut buf).is_ok() {
        Ok(buf)
    } else {
        Err(())
    }
}

fn base64_decode_inner(input: &[u8], out: &mut Vec<u8>) -> std::result::Result<(), ()> {
    // Minimal RFC 4648 base64 decoder — avoids adding a dep just for this.
    const TABLE: &[u8; 128] = b"\
        \xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\
        \xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\
        \xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\xff\x3e\xff\xff\xff\x3f\
        \x34\x35\x36\x37\x38\x39\x3a\x3b\x3c\x3d\xff\xff\xff\xff\xff\xff\
        \xff\x00\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\
        \x0f\x10\x11\x12\x13\x14\x15\x16\x17\x18\x19\xff\xff\xff\xff\xff\
        \xff\x1a\x1b\x1c\x1d\x1e\x1f\x20\x21\x22\x23\x24\x25\x26\x27\x28\
        \x29\x2a\x2b\x2c\x2d\x2e\x2f\x30\x31\x32\x33\xff\xff\xff\xff\xff";

    let mut i = 0;
    while i + 3 < input.len() {
        let a = input[i];
        let b = input[i + 1];
        let c = input[i + 2];
        let d = input[i + 3];
        if a >= 128 || b >= 128 {
            return Err(());
        }
        let va = TABLE[a as usize];
        let vb = TABLE[b as usize];
        if va == 0xff || vb == 0xff {
            return Err(());
        }
        out.push((va << 2) | (vb >> 4));
        if c != b'=' {
            if c >= 128 {
                return Err(());
            }
            let vc = TABLE[c as usize];
            if vc == 0xff {
                return Err(());
            }
            out.push((vb << 4) | (vc >> 2));
            if d != b'=' {
                if d >= 128 {
                    return Err(());
                }
                let vd = TABLE[d as usize];
                if vd == 0xff {
                    return Err(());
                }
                out.push((vc << 6) | vd);
            }
        }
        i += 4;
    }
    Ok(())
}

/// Encode bytes as standard Base64 (no line wrapping).
pub fn base64_encode(data: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = if chunk.len() > 1 {
            chunk[1] as usize
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            chunk[2] as usize
        } else {
            0
        };
        out.push(ALPHABET[b0 >> 2] as char);
        out.push(ALPHABET[((b0 & 3) << 4) | (b1 >> 4)] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[((b1 & 0xf) << 2) | (b2 >> 6)] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[b2 & 0x3f] as char
        } else {
            '='
        });
    }
    out
}

/// Deserialise a field that can be either a single string or a list of strings.
fn deserialize_string_or_vec<'de, D>(d: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct Visitor;

    impl<'de> serde::de::Visitor<'de> for Visitor {
        type Value = Vec<String>;

        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "a string or a sequence of strings")
        }

        fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<Vec<String>, E> {
            Ok(vec![v.to_string()])
        }

        fn visit_string<E: serde::de::Error>(
            self,
            v: String,
        ) -> std::result::Result<Vec<String>, E> {
            Ok(vec![v])
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> std::result::Result<Vec<String>, A::Error> {
            let mut v = Vec::new();
            while let Some(s) = seq.next_element::<String>()? {
                v.push(s);
            }
            Ok(v)
        }
    }

    d.deserialize_any(Visitor)
}

impl KatanaConfig {
    /// Default config file path: `~/.katana/config.yaml` or `IKATA_CONFIG` env var.
    pub fn config_path() -> PathBuf {
        if let Ok(p) = std::env::var("IKATA_CONFIG") {
            return PathBuf::from(p);
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        PathBuf::from(home).join(".katana").join("config.yaml")
    }

    /// Load configuration from disk.
    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        Self::load_from(&path)
    }

    /// Load from a specific path.
    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(KatanaError::NoConfig(format!(
                "Config file not found at {}. Run 'katanactl ctx add' or 'katanactl machine gen-config' to create one.",
                path.display()
            )));
        }

        let content = std::fs::read_to_string(path)?;
        serde_yaml::from_str(&content).map_err(|e| KatanaError::InvalidFile {
            path: path.to_path_buf(),
            reason: format!("YAML parse error: {e}"),
        })
    }

    /// Save configuration to disk.
    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        self.save_to(&path)
    }

    /// Save to a specific path.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = serde_yaml::to_string(self).map_err(|e| KatanaError::InvalidFile {
            path: path.to_path_buf(),
            reason: format!("YAML serialize error: {e}"),
        })?;
        std::fs::write(path, content)?;
        Ok(())
    }

    /// Get the currently active context.
    pub fn active_context(&self) -> Result<&NodeContext> {
        self.contexts
            .get(&self.active_context)
            .ok_or_else(|| KatanaError::ContextNotFound(self.active_context.clone()))
    }

    /// Get a named context.
    pub fn get_context(&self, name: &str) -> Result<&NodeContext> {
        self.contexts
            .get(name)
            .ok_or_else(|| KatanaError::ContextNotFound(name.to_string()))
    }
}
