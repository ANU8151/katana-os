use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, SanType,
};
use time::Duration;
use tracing::info;

/// PEM-encoded certificate and key material produced by [`generate_node_pki`].
pub struct NodePki {
    pub ca_cert_pem: String,
    pub ca_key_pem: String,
    pub server_cert_pem: String,
    pub server_key_pem: String,
    pub gateway_cert_pem: String,
    pub gateway_key_pem: String,
}

/// Generate the full node PKI: a self-signed CA, an API server cert, and a
/// gateway cert — all ECDSA P-256.
///
/// `hostname` is included as a SAN in the server cert so that clients can
/// connect by node name as well as `localhost`. `extra_ips` should contain
/// all non-loopback interface addresses so that remote clients connecting by
/// IP (e.g. `https://192.168.1.10:50051`) pass TLS verification.
pub fn generate_node_pki(hostname: &str, extra_ips: &[IpAddr]) -> anyhow::Result<NodePki> {
    let now = time::OffsetDateTime::now_utc();

    // ── CA (10 years) ─────────────────────────────────────────────────────────
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params
        .distinguished_name
        .push(DnType::CommonName, "Katana Node CA");
    ca_params
        .distinguished_name
        .push(DnType::OrganizationName, "Katana");
    ca_params.not_before = now;
    ca_params.not_after = now + Duration::days(3650);

    let ca_key = KeyPair::generate()?;
    let ca_cert = ca_params.self_signed(&ca_key)?;

    info!(target: "pki", "CA generated (10-year validity)");

    // ── API server cert (1 year) ──────────────────────────────────────────────
    let mut server_ips: Vec<IpAddr> = vec![
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ];
    for ip in extra_ips {
        if !server_ips.contains(ip) {
            server_ips.push(*ip);
        }
    }
    let (server_cert_pem, server_key_pem) = signed_server_cert(
        "katana-api",
        &[hostname, "localhost"],
        &server_ips,
        now,
        &ca_cert,
        &ca_key,
    )?;
    info!(target: "pki", identity = "DNS:katana-api", "server cert generated");

    // ── Gateway cert (1 year) ─────────────────────────────────────────────────
    let (gateway_cert_pem, gateway_key_pem) = signed_server_cert(
        "katana-gateway",
        &["localhost"],
        &[
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ],
        now,
        &ca_cert,
        &ca_key,
    )?;
    info!(target: "pki", identity = "DNS:katana-gateway", "gateway cert generated");

    Ok(NodePki {
        ca_cert_pem: ca_cert.pem(),
        ca_key_pem: ca_key.serialize_pem(),
        server_cert_pem,
        server_key_pem,
        gateway_cert_pem,
        gateway_key_pem,
    })
}

/// Re-issue server and gateway leaf certs from an existing CA.
///
/// Used on every boot (after first boot) to refresh leaf cert SANs with the
/// current DHCP-assigned IP without rotating the CA trust anchor.
///
/// Returns `(server_cert_pem, server_key_pem, gateway_cert_pem, gateway_key_pem)`.
pub fn refresh_leaf_certs(
    hostname: &str,
    extra_ips: &[IpAddr],
    ca_cert_pem: &str,
    ca_key_pem: &str,
) -> anyhow::Result<(String, String, String, String)> {
    let now = time::OffsetDateTime::now_utc();

    let ca_key = KeyPair::from_pem(ca_key_pem)?;
    let ca_params = CertificateParams::from_ca_cert_pem(ca_cert_pem)?;
    let ca_cert = ca_params.self_signed(&ca_key)?;

    let mut server_ips: Vec<IpAddr> = vec![
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(Ipv6Addr::LOCALHOST),
    ];
    for ip in extra_ips {
        if !server_ips.contains(ip) {
            server_ips.push(*ip);
        }
    }

    let (server_cert_pem, server_key_pem) = signed_server_cert(
        "katana-api",
        &[hostname, "localhost"],
        &server_ips,
        now,
        &ca_cert,
        &ca_key,
    )?;

    let (gateway_cert_pem, gateway_key_pem) = signed_server_cert(
        "katana-gateway",
        &["localhost"],
        &[
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ],
        now,
        &ca_cert,
        &ca_key,
    )?;

    Ok((
        server_cert_pem,
        server_key_pem,
        gateway_cert_pem,
        gateway_key_pem,
    ))
}

/// Per-tenant certificate authority for issuing mTLS certificates.
pub struct CertificateAuthority {
    key_pair: KeyPair,
    params: CertificateParams,
}

impl CertificateAuthority {
    /// Create a new self-signed root CA for a tenant.
    pub fn new_root(tenant_id: &str) -> anyhow::Result<Self> {
        let mut params = CertificateParams::default();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        params
            .distinguished_name
            .push(DnType::CommonName, format!("Katana CA - {tenant_id}"));

        let key_pair = KeyPair::generate()?;

        info!(tenant_id, "root CA key pair generated");

        Ok(Self { key_pair, params })
    }

    /// Return a reference to the CA key pair.
    pub fn key_pair(&self) -> &KeyPair {
        &self.key_pair
    }

    /// Return a reference to the certificate parameters.
    pub fn params(&self) -> &CertificateParams {
        &self.params
    }
}

/// Issue a client certificate (for mTLS or operator access) signed by the node CA.
///
/// Returns `(cert_pem, key_pem)`.
pub fn issue_client_cert(
    cn: &str,
    role: &str,
    dns_sans: &[&str],
    ip_sans: &[IpAddr],
    validity_days: u32,
    ca_cert_pem: &str,
    ca_key_pem: &str,
) -> anyhow::Result<(String, String)> {
    let now = time::OffsetDateTime::now_utc();

    let ca_key = KeyPair::from_pem(ca_key_pem)?;
    let ca_params = CertificateParams::from_ca_cert_pem(ca_cert_pem)?;
    let ca_cert = ca_params.self_signed(&ca_key)?;

    let mut params = CertificateParams::default();
    if !role.is_empty() {
        params
            .distinguished_name
            .push(DnType::OrganizationalUnitName, role);
    }
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    params.not_before = now;
    params.not_after = now + Duration::days(validity_days as i64);

    for name in dns_sans {
        if let Ok(ia5) = rcgen::Ia5String::try_from(*name) {
            params.subject_alt_names.push(SanType::DnsName(ia5));
        }
    }
    if params.subject_alt_names.is_empty() {
        if let Ok(ia5) = rcgen::Ia5String::try_from(cn) {
            params.subject_alt_names.push(SanType::DnsName(ia5));
        }
    }
    for ip in ip_sans {
        params.subject_alt_names.push(SanType::IpAddress(*ip));
    }

    let key = KeyPair::generate()?;
    let cert = params.signed_by(&key, &ca_cert, &ca_key)?;

    Ok((cert.pem(), key.serialize_pem()))
}

/// Return the number of days until the certificate expires.
///
/// Parses the `not_after` field from the PEM-encoded certificate using `rcgen`.
/// Returns `None` if the PEM cannot be parsed (e.g. empty or corrupt file).
pub fn cert_expiry_days(cert_pem: &str) -> Option<i64> {
    let params = rcgen::CertificateParams::from_ca_cert_pem(cert_pem).ok()?;
    let now = time::OffsetDateTime::now_utc();
    let expires = params.not_after;
    Some((expires - now).whole_days())
}

// ── Internal helpers ──────────────────────────────────────────────────────────

/// Generate a server cert signed by `ca_cert`/`ca_key`.
///
/// Returns `(cert_pem, key_pem)`.
fn signed_server_cert(
    cn: &str,
    dns_names: &[&str],
    ip_addrs: &[IpAddr],
    now: time::OffsetDateTime,
    ca_cert: &rcgen::Certificate,
    ca_key: &KeyPair,
) -> anyhow::Result<(String, String)> {
    let mut params = CertificateParams::default();
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params.not_before = now;
    params.not_after = now + Duration::days(90);

    for name in dns_names {
        if let Ok(ia5) = rcgen::Ia5String::try_from(*name) {
            params.subject_alt_names.push(SanType::DnsName(ia5));
        }
    }
    if params.subject_alt_names.is_empty() {
        if let Ok(ia5) = rcgen::Ia5String::try_from(cn) {
            params.subject_alt_names.push(SanType::DnsName(ia5));
        }
    }
    for ip in ip_addrs {
        params.subject_alt_names.push(SanType::IpAddress(*ip));
    }

    let key = KeyPair::generate()?;
    let cert = params.signed_by(&key, ca_cert, ca_key)?;

    Ok((cert.pem(), key.serialize_pem()))
}
