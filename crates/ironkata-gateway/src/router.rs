#![allow(unsafe_code)]

use std::net::SocketAddr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::info;

/// A single L7 routing rule mapping a host pattern to an upstream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Route {
    /// Tenant this route belongs to.
    pub tenant: String,

    /// Host pattern (glob — only `*` wildcard supported).
    /// Example: `*.baghebi.ironkata.local`
    pub host_pattern: String,

    /// Upstream backend address.
    pub upstream: SocketAddr,

    /// Optional path prefix to strip before forwarding.
    pub strip_prefix: Option<String>,

    /// Whether the upstream connection uses TLS.
    pub tls_upstream: bool,
}

/// Per-tenant L7 routing table.
pub struct TenantRouter {
    routes: Arc<RwLock<Vec<Route>>>,
}

impl Default for TenantRouter {
    fn default() -> Self {
        Self::new()
    }
}

impl TenantRouter {
    pub fn new() -> Self {
        Self {
            routes: Arc::new(RwLock::new(Vec::new())),
        }
    }

    /// Add a route to the routing table.
    pub async fn add_route(&self, route: Route) {
        let mut routes = self.routes.write().await;
        info!(
            tenant = %route.tenant,
            host = %route.host_pattern,
            upstream = %route.upstream,
            "route added"
        );
        routes.push(route);
    }

    /// Remove all routes for a given tenant.
    pub async fn remove_tenant_routes(&self, tenant: &str) {
        let mut routes = self.routes.write().await;
        let before = routes.len();
        routes.retain(|r| r.tenant != tenant);
        let removed = before - routes.len();
        if removed > 0 {
            info!(tenant, removed, "tenant routes removed");
        }
    }

    /// Resolve a host + tenant to a matching route.
    pub async fn resolve(&self, host: &str, tenant: &str) -> Option<Route> {
        let routes = self.routes.read().await;
        routes
            .iter()
            .filter(|r| r.tenant == tenant)
            .find(|r| glob_match(&r.host_pattern, host))
            .cloned()
    }

    /// List all routes.
    pub async fn list_routes(&self) -> Vec<Route> {
        self.routes.read().await.clone()
    }

    /// List routes for a specific tenant.
    pub async fn list_tenant_routes(&self, tenant: &str) -> Vec<Route> {
        self.routes
            .read()
            .await
            .iter()
            .filter(|r| r.tenant == tenant)
            .cloned()
            .collect()
    }
}

/// Simple glob matcher supporting `*` wildcard only.
///
/// `*` matches any sequence of characters (including empty).
/// Pattern is matched case-insensitively.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.to_lowercase();
    let text = text.to_lowercase();

    let mut p_idx = 0;
    let mut t_idx = 0;
    let p_bytes = pattern.as_bytes();
    let t_bytes = text.as_bytes();
    let mut star_p = usize::MAX;
    let mut star_t = 0;

    while t_idx < t_bytes.len() {
        if p_idx < p_bytes.len() && (p_bytes[p_idx] == b'*') {
            star_p = p_idx;
            star_t = t_idx;
            p_idx += 1;
        } else if p_idx < p_bytes.len()
            && (p_bytes[p_idx] == b'?' || p_bytes[p_idx] == t_bytes[t_idx])
        {
            p_idx += 1;
            t_idx += 1;
        } else if star_p != usize::MAX {
            p_idx = star_p + 1;
            star_t += 1;
            t_idx = star_t;
        } else {
            return false;
        }
    }

    while p_idx < p_bytes.len() && p_bytes[p_idx] == b'*' {
        p_idx += 1;
    }

    p_idx == p_bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_glob_match() {
        assert!(glob_match("*.example.com", "foo.example.com"));
        assert!(glob_match("*.example.com", "bar.example.com"));
        assert!(!glob_match("*.example.com", "example.com"));
        assert!(glob_match("*", "anything"));
        assert!(glob_match("exact.match", "exact.match"));
        assert!(!glob_match("exact.match", "wrong.match"));
    }
}
