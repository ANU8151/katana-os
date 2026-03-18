/// Role-based access control for the IronKata gRPC API.
///
/// Roles are encoded in the client's mTLS certificate Subject Organization (O)
/// field — the same approach used by Talos Linux. The TLS layer injects the org
/// value as the `x-client-cert-org` gRPC metadata header before the interceptor
/// runs.
///
/// Role hierarchy (highest to lowest): Admin > Operator > Reader
///
/// | Role          | Organization field value | Access                          |
/// |---------------|--------------------------|---------------------------------|
/// | `os:admin`    | os:admin                 | All RPCs                        |
/// | `os:operator` | os:operator              | Reader + reboot/shutdown/upgrade|
/// | `os:reader`   | os:reader                | Safe read-only RPCs             |
use tonic::Status;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Reader = 1,
    Operator = 2,
    Admin = 3,
}

impl Role {
    pub fn from_org(org: &str) -> Option<Self> {
        match org.trim() {
            "os:admin" => Some(Role::Admin),
            "os:operator" => Some(Role::Operator),
            "os:reader" => Some(Role::Reader),
            _ => None,
        }
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Role::Admin => write!(f, "os:admin"),
            Role::Operator => write!(f, "os:operator"),
            Role::Reader => write!(f, "os:reader"),
        }
    }
}

/// Require that `caller_role >= min_role`. Returns `PermissionDenied` otherwise.
///
/// Pass `None` for `caller_role` to indicate no role was presented (unauthenticated
/// in non-dev context — interceptor should have already rejected the request, but
/// this is a defense-in-depth check).
#[allow(clippy::result_large_err)]
pub fn require_role(caller_role: Option<Role>, min_role: Role) -> Result<(), Status> {
    match caller_role {
        Some(r) if r >= min_role => Ok(()),
        Some(r) => Err(Status::permission_denied(format!(
            "role '{r}' insufficient — need '{min_role}' or higher"
        ))),
        None => Err(Status::unauthenticated("no role in caller identity")),
    }
}
