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
    #[serde(rename = "context", alias = "active_context", default)]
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

pub fn default_config_dir() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".katana")
}

/// Resolve the runtime HTTPS address. The bare-host form defaults to port 50051.
pub fn runtime_endpoint(value: &str) -> Result<tonic::transport::Uri> {
    let endpoint_error = |reason| KatanaError::ConnectionFailed {
        endpoint: value.into(),
        reason,
    };
    let parse = |endpoint: &str| {
        endpoint
            .parse::<tonic::transport::Uri>()
            .map_err(|error| endpoint_error(format!("invalid runtime endpoint: {error}")))
    };
    let uri = if value.contains("://") {
        parse(value)?
    } else {
        let authority = if value.parse::<std::net::Ipv6Addr>().is_ok() {
            format!("[{value}]")
        } else {
            value.to_owned()
        };
        let uri = parse(&format!("https://{authority}"))?;
        match uri.authority() {
            Some(authority) if authority.port().is_none() => {
                parse(&format!("https://{authority}:50051"))?
            }
            _ => uri,
        }
    };
    if uri.scheme_str() != Some("https") || uri.host().is_none() {
        return Err(endpoint_error(
            "runtime kataconfig requires an HTTPS endpoint with a host".into(),
        ));
    }
    Ok(uri)
}

impl KatanaConfig {
    /// Default config file path: `~/.katana/config.yaml` or `IKATA_CONFIG` env var.
    pub fn config_path() -> PathBuf {
        if let Some(p) = std::env::var_os("IKATA_CONFIG").filter(|p| !p.is_empty()) {
            return PathBuf::from(p);
        }
        default_config_dir().join("config.yaml")
    }

    /// Load configuration from disk.
    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        Self::load_from(&path)
    }

    /// Load from a specific path.
    pub fn load_from(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                KatanaError::NoConfig(format!(
                    "Config file not found at {}. Run 'katanactl ctx add' or 'katanactl gen config' to create one.",
                    path.display()
                ))
            } else {
                KatanaError::InvalidFile {
                    path: path.to_path_buf(),
                    reason: error.to_string(),
                }
            }
        })?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_runtime_endpoint_and_embedded_credentials_from_kataconfig() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".").join("kataconfig");
        let pem = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        let encoded = base64_encode(pem.as_bytes());
        let yaml = format!(
            "context: hyperv-lab\r\ncontexts:\r\n  hyperv-lab:\r\n    endpoint: https://172.20.10.2:50051\r\n    ca: {encoded}\r\n    crt: {encoded}\r\n    key: {encoded}\r\n"
        );
        std::fs::write(&path, yaml).unwrap();

        let config = KatanaConfig::load_from(&path).unwrap();
        let ctx = config.active_context().unwrap();
        assert_eq!(ctx.primary_endpoint(), "https://172.20.10.2:50051");
        let endpoint = runtime_endpoint(ctx.primary_endpoint()).unwrap();
        assert_eq!(endpoint.scheme_str(), Some("https"));
        assert_eq!(endpoint.host(), Some("172.20.10.2"));
        assert_eq!(endpoint.port_u16(), Some(50051));
        assert_eq!(ctx.read_ca().unwrap(), pem);
        assert_eq!(ctx.read_crt().unwrap(), pem);
        assert_eq!(ctx.read_key().unwrap(), pem);
        assert!(runtime_endpoint("http://172.20.10.2:50051").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn generated_ip_sans_verify_under_rustls_before_dhcp() {
        use rustls::client::danger::ServerCertVerifier;
        use rustls::pki_types::{ServerName, UnixTime};
        use std::sync::Arc;

        let temp = tempfile::tempdir().unwrap();
        for (ip, endpoint) in [
            ("172.20.10.2", "https://172.20.10.2:50051"),
            ("2001:db8::10", "https://[2001:db8::10]:50051"),
        ] {
            let out = temp.path().join(ip.replace(':', "-"));
            crate::commands::machine::handle_gen_config(
                "hyperv-lab",
                endpoint,
                out.to_str(),
                Some("/dev/sda"),
                crate::commands::config::FactoryArgs {
                    installer_image: None,
                    installer_public_key: None,
                    schematic_id: None,
                    factory_version: "v0.1.0",
                    factory_url: None,
                    factory_variant: "production",
                },
                Vec::new(),
                None,
            )
            .unwrap();
            let config =
                katana_common::machine_config::load_machine_config(out.join("machineconfig.yaml"))
                    .unwrap();
            let security = config.config.machine.security;
            assert!(security.cert_sans.iter().any(|name| name == ip));
            let ca_key =
                String::from_utf8(base64_decode(&security.ca.unwrap().key).unwrap()).unwrap();
            let kataconfig = KatanaConfig::load_from(&out.join("kataconfig")).unwrap();
            let ctx = kataconfig.active_context().unwrap();
            assert_eq!(ctx.primary_endpoint(), endpoint);
            let ca = ctx.read_ca().unwrap();

            let (server_pem, _, _, _) = katana_crypto::pki::refresh_leaf_certs_with_sans(
                "hyperv-lab",
                &[],
                &security.cert_sans,
                &ca,
                &ca_key,
            )
            .unwrap();
            let server = rcgen::CertificateParams::from_ca_cert_pem(&server_pem).unwrap();
            assert!(server
                .subject_alt_names
                .contains(&rcgen::SanType::IpAddress(ip.parse().unwrap())));

            let ca_der = rustls_pemfile::certs(&mut ca.as_bytes())
                .next()
                .unwrap()
                .unwrap();
            let server_der = rustls_pemfile::certs(&mut server_pem.as_bytes())
                .next()
                .unwrap()
                .unwrap();
            let mut roots = rustls::RootCertStore::empty();
            roots.add(ca_der).unwrap();
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let client_certs = rustls_pemfile::certs(&mut ctx.read_crt().unwrap().as_bytes())
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap();
            let client_key = rustls_pemfile::private_key(&mut ctx.read_key().unwrap().as_bytes())
                .unwrap()
                .unwrap();
            rustls::ClientConfig::builder_with_provider(provider.clone())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots.clone())
                .with_client_auth_cert(client_certs, client_key)
                .unwrap();
            let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
                Arc::new(roots),
                provider,
            )
            .build()
            .unwrap();
            let name = ServerName::try_from(ip).unwrap();
            verifier
                .verify_server_cert(&server_der, &[], &name, &[], UnixTime::now())
                .unwrap();
        }
    }
}
