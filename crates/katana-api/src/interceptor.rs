use tonic::{Request, Status};
use tracing::warn;
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::*;

use crate::rbac::Role;

/// Identity extracted from the client's mTLS certificate.
#[derive(Debug, Clone)]
pub struct CallerIdentity {
    #[allow(dead_code)]
    pub identity: String,
    /// Role parsed from the cert Subject Organization (O) field. `None` means
    /// no recognized role was presented.
    pub role: Option<Role>,
}

/// Auth interceptor that extracts client identity from mTLS peer certificates.
///
/// In dev mode (no mTLS), no peer certificate is present and we auto-inject an
/// `os:admin` CallerIdentity so all RPCs succeed without authentication.
#[allow(clippy::result_large_err)]
pub fn make_auth_interceptor(
    allowed_sans: Vec<String>,
    dev_mode: bool,
) -> impl Fn(Request<()>) -> Result<Request<()>, Status> + Clone + Send + Sync + 'static {
    move |mut req: Request<()>| {
        let Some(peer_certs) = req.peer_certs() else {
            if dev_mode {
                // Dev mode: no TLS — grant full admin access automatically.
                // Emit a warning so every unauthenticated request is visible in logs.
                let peer = peer_addr_str(&req);
                warn!(
                    peer,
                    "DEV MODE: granting Admin to unauthenticated request (katana.dev=1)"
                );
                req.extensions_mut().insert(CallerIdentity {
                    identity: "dev-client".to_string(),
                    role: Some(Role::Admin),
                });
                return Ok(req);
            }
            let peer = peer_addr_str(&req);
            warn!(peer, "rejected request: no client certificate");
            return Err(Status::unauthenticated("missing client certificate"));
        };

        let Some(client_cert) = peer_certs.first() else {
            let peer = peer_addr_str(&req);
            warn!(peer, "rejected request: empty client certificate chain");
            return Err(Status::unauthenticated("missing client certificate"));
        };

        let (san_identities, role) = match extract_cert_identity(client_cert.as_ref()) {
            Ok(identity) => identity,
            Err(e) => {
                let peer = peer_addr_str(&req);
                warn!(peer, error = %e, "rejected request: invalid client certificate SAN");
                return Err(Status::unauthenticated("invalid client certificate SAN"));
            }
        };

        if san_identities.is_empty() {
            let peer = peer_addr_str(&req);
            warn!(
                peer,
                "rejected request: no DNS or URI SAN in client certificate"
            );
            return Err(Status::unauthenticated("missing client certificate SAN"));
        }

        if !allowed_sans.is_empty()
            && !san_identities
                .iter()
                .any(|identity| allowed_sans.contains(identity))
        {
            let peer = peer_addr_str(&req);
            warn!(peer, identities = ?san_identities, "rejected request: SAN not in allowed list");
            return Err(Status::permission_denied(
                "client SAN identity not authorized",
            ));
        }

        req.extensions_mut().insert(CallerIdentity {
            identity: san_identities[0].clone(),
            role,
        });

        Ok(req)
    }
}

fn peer_addr_str<T>(req: &Request<T>) -> String {
    req.remote_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|| "unknown".into())
}

fn extract_cert_identity(cert_der: &[u8]) -> Result<(Vec<String>, Option<Role>), String> {
    let (_, cert) = parse_x509_certificate(cert_der).map_err(|e| e.to_string())?;
    let Some(san) = cert.subject_alternative_name().map_err(|e| e.to_string())? else {
        return Ok((Vec::new(), None));
    };

    let mut identities = Vec::new();
    for name in &san.value.general_names {
        match name {
            GeneralName::DNSName(dns) => identities.push(format!("DNS:{dns}")),
            GeneralName::URI(uri) => identities.push(format!("URI:{uri}")),
            _ => {}
        }
    }

    let role = cert
        .subject()
        .iter()
        .flat_map(|rdn| rdn.iter())
        .find_map(|attr| {
            // OID 2.5.4.10 = id-at-organizationName
            (attr.attr_type().to_id_string() == "2.5.4.10")
                .then(|| attr.as_str().ok())
                .flatten()
        })
        .and_then(Role::from_org);

    Ok((identities, role))
}
