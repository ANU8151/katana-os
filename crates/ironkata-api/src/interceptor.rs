use tonic::{Request, Status};
use tracing::warn;

/// Identity extracted from the client's mTLS certificate.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct CallerIdentity {
    pub common_name: String,
}

/// Auth interceptor that extracts client cert CN and enforces access control.
///
/// The CN is passed via the `x-client-cert-cn` metadata header, which is set by
/// the mTLS termination layer. If `allowed_cns` is non-empty, only listed CNs
/// are accepted.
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
                // In dev mode (no TLS), allow unauthenticated access.
                req.extensions_mut().insert(CallerIdentity {
                    common_name: "dev-client".to_string(),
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

        req.extensions_mut()
            .insert(CallerIdentity { common_name: cn });

        Ok(req)
    }
}

fn peer_addr_str<T>(req: &Request<T>) -> String {
    req.remote_addr()
        .map(|a| a.to_string())
        .unwrap_or_else(|| "unknown".into())
}
