use std::convert::Infallible;
use std::io::Cursor;

use base64::{engine::general_purpose::STANDARD, Engine};
use katana_proto::machine::{VersionRequest, VersionResponse};
use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, PKCS_ED25519};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::TcpListener;
use tokio::process::Command;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::body::BoxBody;
use tonic::codegen::http;
use tonic::server::{Grpc, NamedService, UnaryService};
use tonic::transport::{Certificate, Identity, Server, ServerTlsConfig};
use tonic::{Request, Response, Status};
use tower::Service;

#[derive(Clone)]
struct VersionService(CertificateDer<'static>);

impl NamedService for VersionService {
    const NAME: &'static str = "katana.machine.v1.MachineService";
}

impl Service<http::Request<BoxBody>> for VersionService {
    type Response = http::Response<BoxBody>;
    type Error = Infallible;
    type Future = tonic::codegen::BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<BoxBody>) -> Self::Future {
        assert_eq!(
            request.uri().path(),
            "/katana.machine.v1.MachineService/GetVersion"
        );
        let service = self.clone();
        Box::pin(async move {
            Ok(Grpc::new(tonic::codec::ProstCodec::default())
                .unary(service, request)
                .await)
        })
    }
}

impl UnaryService<VersionRequest> for VersionService {
    type Response = VersionResponse;
    type Future = std::future::Ready<Result<Response<Self::Response>, Status>>;

    fn call(&mut self, request: Request<VersionRequest>) -> Self::Future {
        let peer = request.peer_certs();
        let result = if peer.as_deref().and_then(|chain| chain.first()) == Some(&self.0) {
            Ok(Response::new(VersionResponse {
                version: "mtls-test-version".into(),
                ..Default::default()
            }))
        } else {
            Err(Status::unauthenticated(
                "expected generated client certificate",
            ))
        };
        std::future::ready(result)
    }
}

async fn run_cli(args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_katanactl"))
        .args(args)
        .env_remove("IKATA_CONFIG")
        .kill_on_drop(true)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[tokio::test]
async fn generated_kataconfig_presents_ed25519_client_certificate() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let endpoint = format!("https://{addr}");
    run_cli(&[
        "gen",
        "config",
        "mtls-test",
        &endpoint,
        "--output",
        dir.path().to_str().unwrap(),
    ])
    .await;

    let config_path = dir.path().join("kataconfig");
    let config: serde_yaml::Value =
        serde_yaml::from_str(&std::fs::read_to_string(&config_path).unwrap()).unwrap();
    let context = &config["contexts"]["mtls-test"];
    let ca_pem = STANDARD.decode(context["ca"].as_str().unwrap()).unwrap();
    let cert_pem = STANDARD.decode(context["crt"].as_str().unwrap()).unwrap();
    let key_pem = STANDARD.decode(context["key"].as_str().unwrap()).unwrap();
    let client_cert = rustls_pemfile::certs(&mut Cursor::new(&cert_pem))
        .next()
        .unwrap()
        .unwrap();
    assert!(matches!(
        rustls_pemfile::private_key(&mut Cursor::new(&key_pem)).unwrap(),
        Some(PrivateKeyDer::Pkcs8(_))
    ));
    let client_key = KeyPair::from_pem(std::str::from_utf8(&key_pem).unwrap()).unwrap();
    assert_eq!(client_key.algorithm(), &PKCS_ED25519);

    let machine =
        katana_common::machine_config::load_machine_config(dir.path().join("machineconfig.yaml"))
            .unwrap();
    let ca_key = STANDARD
        .decode(machine.config.machine.security.ca.unwrap().key)
        .unwrap();
    let ca_key = KeyPair::from_pem(std::str::from_utf8(&ca_key).unwrap()).unwrap();
    let ca = CertificateParams::from_ca_cert_pem(std::str::from_utf8(&ca_pem).unwrap())
        .unwrap()
        .self_signed(&ca_key)
        .unwrap();
    let server_key = KeyPair::generate_for(&PKCS_ED25519).unwrap();
    let mut server_params = CertificateParams::new(vec!["127.0.0.1".into()]).unwrap();
    server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let server_cert = server_params.signed_by(&server_key, &ca, &ca_key).unwrap();
    let tls = ServerTlsConfig::new()
        .identity(Identity::from_pem(
            server_cert.pem(),
            server_key.serialize_pem(),
        ))
        .client_ca_root(Certificate::from_pem(&ca_pem));
    let (shutdown, done) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(
        Server::builder()
            .tls_config(tls)
            .unwrap()
            .add_service(VersionService(client_cert))
            .serve_with_incoming_shutdown(TcpListenerStream::new(listener), async {
                let _ = done.await;
            }),
    );

    let path = config_path.to_str().unwrap();
    let ca_path = dir.path().join("ca.pem");
    let cert_path = dir.path().join("client.pem");
    let key_path = dir.path().join("client-key.pem");
    std::fs::write(&ca_path, ca_pem).unwrap();
    std::fs::write(&cert_path, cert_pem).unwrap();
    std::fs::write(&key_path, key_pem).unwrap();
    let nodes = format!("{addr},{endpoint}");
    for (mut args, expected_versions) in [
        (vec!["--config", path], 1),
        (vec!["--config", path, "--node", &endpoint], 1),
        (vec!["--config", path, "--nodes", &nodes], 2),
        (
            vec![
                "--node",
                &endpoint,
                "--ca",
                ca_path.to_str().unwrap(),
                "--cert",
                cert_path.to_str().unwrap(),
                "--key",
                key_path.to_str().unwrap(),
            ],
            1,
        ),
    ] {
        args.extend(["machine", "version"]);
        let output = tokio::time::timeout(std::time::Duration::from_secs(10), run_cli(&args))
            .await
            .unwrap();
        assert_eq!(
            output.matches("mtls-test-version").count(),
            expected_versions,
            "{output}"
        );
    }

    shutdown.send(()).unwrap();
    server.await.unwrap().unwrap();
}
