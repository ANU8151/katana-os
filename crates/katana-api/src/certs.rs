use rcgen::{
    CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose, SanType,
};
use time::OffsetDateTime;

/// Issue a client certificate signed by the node CA.
///
/// Returns `(client_cert_pem, client_key_pem)`.
pub fn issue_client_cert(
    ca_key_pem: &str,
    ca_cert_pem: &str,
    client_id: &str,
    role: &str,
    validity_days: u32,
) -> Result<(String, String), String> {
    let ca_key = KeyPair::from_pem(ca_key_pem).map_err(|e| format!("parse CA key: {e}"))?;

    let ca_params = CertificateParams::from_ca_cert_pem(ca_cert_pem)
        .map_err(|e| format!("parse CA cert: {e}"))?;
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|e| format!("reconstruct CA cert: {e}"))?;

    let client_key =
        KeyPair::generate_for(&rcgen::PKCS_ED25519).map_err(|e| format!("gen client key: {e}"))?;

    let mut dn = DistinguishedName::new();
    dn.push(DnType::OrganizationName, role);

    let now = OffsetDateTime::now_utc();
    let not_after = now + time::Duration::days(validity_days as i64);

    let mut params = CertificateParams::default();
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;
    params.not_before = now;
    params.not_after = not_after;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
    let identity = rcgen::Ia5String::try_from(client_id)
        .map_err(|e| format!("invalid client DNS SAN '{client_id}': {e}"))?;
    params.subject_alt_names.push(SanType::DnsName(identity));

    let client_cert = params
        .signed_by(&client_key, &ca_cert, &ca_key)
        .map_err(|e| format!("sign client cert: {e}"))?;

    Ok((client_cert.pem(), client_key.serialize_pem()))
}
