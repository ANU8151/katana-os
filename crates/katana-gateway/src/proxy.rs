#![allow(unsafe_code)]

use std::sync::Arc;

use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use rustls::ServerConfig;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tracing::{error, info, warn};

use crate::config::GatewayConfig;
use crate::error::{GatewayError, Result};
use crate::router::TenantRouter;
use crate::tls;

/// Run the L7 reverse proxy.
///
/// Accepts TLS connections, extracts tenant identity from client cert CN,
/// routes based on Host header, and forwards to upstream backends.
pub async fn run_proxy(
    cfg: &GatewayConfig,
    router: Arc<TenantRouter>,
    tls_cfg: Arc<ServerConfig>,
) -> Result<()> {
    let listener = TcpListener::bind(cfg.proxy_listen_addr)
        .await
        .map_err(|e| GatewayError::Proxy(format!("bind {}: {e}", cfg.proxy_listen_addr)))?;

    let tls_acceptor = tokio_rustls::TlsAcceptor::from(tls_cfg);
    let semaphore = Arc::new(Semaphore::new(cfg.max_concurrent_connections));
    let _timeout = std::time::Duration::from_secs(cfg.proxy_timeout_secs);

    info!(addr = %cfg.proxy_listen_addr, "L7 proxy listening");

    loop {
        let (tcp_stream, peer_addr) = listener.accept().await?;

        let acceptor = tls_acceptor.clone();
        let router = router.clone();
        let sem = semaphore.clone();

        tokio::spawn(async move {
            // Acquire connection permit.
            let _permit = match sem.acquire().await {
                Ok(p) => p,
                Err(_) => {
                    warn!(%peer_addr, "semaphore closed, dropping connection");
                    return;
                }
            };

            // TLS handshake with timeout.
            let tls_result = tokio::time::timeout(
                std::time::Duration::from_secs(10),
                acceptor.accept(tcp_stream),
            )
            .await;

            let tls_stream = match tls_result {
                Ok(Ok(stream)) => stream,
                Ok(Err(e)) => {
                    warn!(%peer_addr, error = %e, "TLS handshake failed");
                    return;
                }
                Err(_) => {
                    warn!(%peer_addr, "TLS handshake timed out");
                    return;
                }
            };

            // Extract tenant from client certificate.
            let tenant = {
                let (_, server_conn) = tls_stream.get_ref();
                server_conn
                    .peer_certificates()
                    .and_then(|certs| certs.first())
                    .and_then(|cert| tls::extract_tenant_from_cert(cert.as_ref()))
                    .unwrap_or_else(|| "unknown".to_string())
            };

            // Serve HTTP connection.
            let io = TokioIo::new(tls_stream);
            let tenant_for_svc = tenant.clone();
            let router_for_svc = router.clone();

            let service = service_fn(move |req: Request<Incoming>| {
                let tenant = tenant_for_svc.clone();
                let router = router_for_svc.clone();
                async move { handle_request(req, &router, &tenant).await }
            });

            if let Err(e) = http1::Builder::new().serve_connection(io, service).await {
                if !e.is_incomplete_message() {
                    warn!(%peer_addr, tenant = %tenant, error = %e, "HTTP connection error");
                }
            }
        });
    }
}

/// Handle a single HTTP request: route and proxy to upstream.
async fn handle_request(
    req: Request<Incoming>,
    router: &TenantRouter,
    tenant: &str,
) -> std::result::Result<Response<http_body_util::Full<bytes::Bytes>>, hyper::Error> {
    // Extract Host header.
    let host = req
        .headers()
        .get(hyper::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    // Resolve route.
    let route = match router.resolve(host, tenant).await {
        Some(r) => r,
        None => {
            return Ok(text_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "503 Service Unavailable: no route matched",
            ));
        }
    };

    // Forward to upstream.
    match forward_to_upstream(&route, &req).await {
        Ok(resp) => Ok(resp),
        Err(e) => {
            error!(
                tenant,
                host,
                upstream = %route.upstream,
                error = %e,
                "upstream forwarding failed"
            );
            Ok(text_response(StatusCode::BAD_GATEWAY, "502 Bad Gateway"))
        }
    }
}

/// Forward a request to the upstream backend.
async fn forward_to_upstream(
    route: &crate::router::Route,
    original_req: &Request<Incoming>,
) -> std::result::Result<
    Response<http_body_util::Full<bytes::Bytes>>,
    Box<dyn std::error::Error + Send + Sync>,
> {
    // Build upstream URI.
    let path = original_req
        .uri()
        .path_and_query()
        .map(|pq| {
            if let Some(ref prefix) = route.strip_prefix {
                let stripped = pq
                    .as_str()
                    .strip_prefix(prefix.as_str())
                    .unwrap_or(pq.as_str());
                if stripped.is_empty() {
                    "/"
                } else {
                    stripped
                }
            } else {
                pq.as_str()
            }
        })
        .unwrap_or("/");

    let upstream_uri = format!("http://{}{}", route.upstream, path);

    // Connect to upstream.
    let stream = tokio::net::TcpStream::connect(route.upstream).await?;
    let io = TokioIo::new(stream);

    let (mut sender, conn) = hyper::client::conn::http1::handshake(io).await?;

    // Spawn connection driver.
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            warn!(error = %e, "upstream connection error");
        }
    });

    // Build upstream request.
    let upstream_req = Request::builder()
        .method(original_req.method())
        .uri(&upstream_uri)
        .body(http_body_util::Full::new(bytes::Bytes::new()))?;

    // Send and collect response.
    let resp = sender.send_request(upstream_req).await?;
    let status = resp.status();
    let headers = resp.headers().clone();

    // Read response body.
    use http_body_util::BodyExt;
    let body_bytes = resp.into_body().collect().await?.to_bytes();

    // Build response to send back to client.
    let mut builder = Response::builder().status(status);
    for (name, value) in headers.iter() {
        builder = builder.header(name, value);
    }
    let response = builder
        .body(http_body_util::Full::new(body_bytes))
        .unwrap_or_else(|error| {
            error!(%error, "failed to build upstream response");
            text_response(StatusCode::BAD_GATEWAY, "502 Bad Gateway")
        });

    Ok(response)
}

fn text_response(
    status: StatusCode,
    body: &'static str,
) -> Response<http_body_util::Full<bytes::Bytes>> {
    Response::builder()
        .status(status)
        .body(http_body_util::Full::new(bytes::Bytes::from(body)))
        .unwrap_or_else(|error| {
            error!(%error, "failed to build static gateway response");
            Response::new(http_body_util::Full::new(bytes::Bytes::new()))
        })
}
