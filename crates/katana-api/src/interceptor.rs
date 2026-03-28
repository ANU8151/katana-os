use tonic::{Request, Status};
use tracing::warn;

use crate::rbac::Role;

/// Identity extracted from the client's mTLS certificate.
#[derive(Debug, Clone)]
pub struct CallerIdentity {
    #[allow(dead_code)]
    pub common_name: String,
    /// Role parsed from the cert Subject Organization (O) field, injected by the
    /// TLS layer as `x-client-cert-org`. `None` means no role was presented.
    pub role: Option<Role>,
}

/// Auth interceptor that extracts client identity from mTLS metadata headers.
///
/// Two headers are consumed:
///   `x-client-cert-cn`  — Subject Common Name (set by TLS layer)
///   `x-client-cert-org` — Subject Organization (set by TLS layer; maps to Role)
///
/// In dev mode (no mTLS), both headers are absent and we auto-inject an
/// `os:admin` CallerIdentity so all RPCs succeed without authentication.
#[allow(clippy::result_large_err)]
pub fn make_auth_interceptor(
    allowed_cns: Vec<String>,
    dev_mode: bool,
) -> impl Fn(Request<()>) -> Result<Request<()>, Status> + Clone + Send + Sync + 'static {
    move |mut req: Request<()>| {
        let cn = req
            .metadata()
            .get("x-client-cert-cn")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        if cn.is_empty() {
            if dev_mode {
                // Dev mode: no TLS — grant full admin access automatically.
                // Emit a warning so every unauthenticated request is visible in logs.
                let peer = peer_addr_str(&req);
                warn!(
                    peer,
                    "DEV MODE: granting Admin to unauthenticated request (katana.dev=1)"
                );
                req.extensions_mut().insert(CallerIdentity {
                    common_name: "dev-client".to_string(),
                    role: Some(Role::Admin),
                });
                return Ok(req);
            }
            let peer = peer_addr_str(&req);
            warn!(peer, "rejected request: no client certificate CN");
            return Err(Status::unauthenticated("missing client certificate"));
        }

        if !allowed_cns.is_empty() && !allowed_cns.contains(&cn) {
            let peer = peer_addr_str(&req);
            warn!(peer, cn, "rejected request: CN not in allowed list");
            return Err(Status::permission_denied(format!(
                "client CN '{cn}' not authorized"
            )));
        }

        // Parse role from the Organization header injected by the TLS layer.
        let role = req
            .metadata()
            .get("x-client-cert-org")
            .and_then(|v| v.to_str().ok())
            .and_then(Role::from_org);

        req.extensions_mut().insert(CallerIdentity {
            common_name: cn,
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
