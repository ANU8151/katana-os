use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tokio::sync::Mutex;

use crate::FactoryError;

const DEFAULT_RATE_LIMIT_PER_MINUTE: u32 = 120;

#[derive(Clone)]
pub struct SecurityPolicy {
    bearer_token: Option<String>,
    trust_forwarded_proto: bool,
    require_https: bool,
    tls_cert: Option<String>,
    tls_key: Option<String>,
    rate_limit_per_minute: u32,
    clients: Arc<Mutex<HashMap<IpAddr, RateWindow>>>,
}

#[derive(Debug, Clone, Copy)]
struct RateWindow {
    started_at: Instant,
    requests: u32,
}

impl SecurityPolicy {
    pub fn from_env() -> anyhow::Result<Self> {
        let bearer_token = env_var("KATANA_FACTORY_AUTH_TOKEN");
        let tls_cert = env_var("KATANA_FACTORY_TLS_CERT");
        let tls_key = env_var("KATANA_FACTORY_TLS_KEY");
        if tls_cert.is_some() != tls_key.is_some() {
            anyhow::bail!(
                "KATANA_FACTORY_TLS_CERT and KATANA_FACTORY_TLS_KEY must be set together"
            );
        }
        let rate_limit_per_minute = env_var("KATANA_FACTORY_RATE_LIMIT_PER_MINUTE")
            .map(|value| value.parse::<u32>())
            .transpose()?
            .unwrap_or(DEFAULT_RATE_LIMIT_PER_MINUTE);
        if rate_limit_per_minute == 0 {
            anyhow::bail!("KATANA_FACTORY_RATE_LIMIT_PER_MINUTE must be greater than zero");
        }

        Ok(Self {
            bearer_token,
            trust_forwarded_proto: env_flag("KATANA_FACTORY_TRUST_FORWARDED_PROTO"),
            require_https: env_flag("KATANA_FACTORY_REQUIRE_HTTPS"),
            tls_cert,
            tls_key,
            rate_limit_per_minute,
            clients: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn auth_configured(&self) -> bool {
        self.bearer_token.is_some()
    }

    pub fn https_policy_satisfied(&self) -> bool {
        !self.require_https || self.tls_cert.is_some() || self.trust_forwarded_proto
    }

    pub fn rate_limit_per_minute(&self) -> u32 {
        self.rate_limit_per_minute
    }

    pub fn tls_paths(&self) -> Option<(&str, &str)> {
        Some((self.tls_cert.as_deref()?, self.tls_key.as_deref()?))
    }

    async fn check_rate_limit(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        let mut clients = self.clients.lock().await;
        clients
            .retain(|_, window| now.duration_since(window.started_at) < Duration::from_secs(120));
        let window = clients.entry(ip).or_insert(RateWindow {
            started_at: now,
            requests: 0,
        });
        if now.duration_since(window.started_at) >= Duration::from_secs(60) {
            *window = RateWindow {
                started_at: now,
                requests: 0,
            };
        }
        if window.requests >= self.rate_limit_per_minute {
            return false;
        }
        window.requests += 1;
        true
    }
}

pub async fn enforce(
    State(policy): State<SecurityPolicy>,
    ConnectInfo(peer): ConnectInfo<std::net::SocketAddr>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    if path == "/healthz" || path == "/readyz" {
        return next.run(request).await;
    }
    let client_ip = if policy.trust_forwarded_proto {
        request
            .headers()
            .get("x-forwarded-for")
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.split(',').next())
            .map(str::trim)
            .and_then(|value| value.parse::<IpAddr>().ok())
            .unwrap_or_else(|| peer.ip())
    } else {
        peer.ip()
    };
    if !policy.check_rate_limit(client_ip).await {
        return FactoryError::too_many_requests("rate limit exceeded".into()).into_response();
    }
    if policy.require_https
        && policy.tls_paths().is_none()
        && (!policy.trust_forwarded_proto
            || request
                .headers()
                .get("x-forwarded-proto")
                .and_then(|value| value.to_str().ok())
                != Some("https"))
    {
        return FactoryError::upgrade_required(
            "HTTPS is required; terminate TLS at the configured ingress".into(),
        )
        .into_response();
    }
    if let Some(expected) = policy.bearer_token.as_deref() {
        let authorized = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.strip_prefix("Bearer "))
            .is_some_and(|value| constant_time_eq(value.as_bytes(), expected.as_bytes()));
        if !authorized {
            let mut response = FactoryError::unauthorized("missing or invalid bearer token".into())
                .into_response();
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                HeaderValue::from_static("Bearer realm=\"katana-factory\""),
            );
            return response;
        }
    }
    next.run(request).await
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |diff, (left, right)| diff | (left ^ right))
        == 0
}

fn env_flag(name: &str) -> bool {
    env_var(name).as_deref() == Some("1")
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}
