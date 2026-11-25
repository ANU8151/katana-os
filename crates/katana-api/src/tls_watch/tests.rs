use super::*;
use futures::StreamExt;
use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, PKCS_ED25519};
use tonic::transport::server::Connected;
use tonic::Request;

#[tokio::test]
async fn reloadable_tls_exposes_verified_client_certificate_to_tonic() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let ca_key = KeyPair::generate_for(&PKCS_ED25519).unwrap();
    let mut ca_params = CertificateParams::new(vec!["test-ca".into()]).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca = ca_params.self_signed(&ca_key).unwrap();
    let sign_leaf = |name: &str, usage| {
        let key = KeyPair::generate_for(&PKCS_ED25519).unwrap();
        let mut params = CertificateParams::new(vec![name.into()]).unwrap();
        params.extended_key_usages = vec![usage];
        (params.signed_by(&key, &ca, &ca_key).unwrap(), key)
    };
    let (server_cert, server_key) = sign_leaf("localhost", ExtendedKeyUsagePurpose::ServerAuth);
    let (client_cert, client_key) = sign_leaf("operator", ExtendedKeyUsagePurpose::ClientAuth);

    let dir = tempfile::tempdir().unwrap();
    let cert_path = dir.path().join("server.crt");
    let key_path = dir.path().join("server.key");
    let ca_path = dir.path().join("ca.crt");
    std::fs::write(&cert_path, server_cert.pem()).unwrap();
    std::fs::write(&key_path, server_key.serialize_pem()).unwrap();
    std::fs::write(&ca_path, ca.pem()).unwrap();
    let config = ReloadingServerConfig::load(TlsIncomingConfig {
        cert_path,
        key_path,
        client_ca_path: Some(ca_path),
        require_client_auth: true,
        reload_marker_path: None,
    })
    .await
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut incoming = TlsIncoming::new(listener, config);
    let mut roots = RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();
    let client_config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_client_auth_cert(
            vec![client_cert.der().clone()],
            PrivateKeyDer::Pkcs8(client_key.serialize_der().into()),
        )
        .unwrap();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let tcp = TcpStream::connect(addr).await.unwrap();
    let (stream, client) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            incoming.next(),
            connector.connect("localhost".try_into().unwrap(), tcp)
        )
    })
    .await
    .unwrap();
    let _client = client.unwrap();
    let mut request = Request::new(());
    request
        .extensions_mut()
        .insert(stream.unwrap().unwrap().connect_info());
    let peer_certs = request.peer_certs().expect("TLS peer certificate metadata");
    assert_eq!(peer_certs.first(), Some(client_cert.der()));
}
