use super::*;
use std::os::unix::fs::PermissionsExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[tokio::test]
async fn apply_config_keeps_secrets_out_of_diagnostics_and_preserves_staged_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let canonical = root.join("config.yaml");
    let staged = root.join("install-config");
    let mut api = MaintenanceServiceImpl::new(
        root.join("ca.crt"),
        root.join("ca.key"),
        canonical.clone(),
        root.into(),
        true,
    );
    api.run_dir = root.into();
    std::fs::write(root.join("maintenance"), "1").unwrap();
    let sentinel = "unique-config-sentinel";
    let valid = format!("# install: is deliberately omitted\nmachine:\n  security:\n    ca: {{crt: cert, key: {sentinel}}}\n");
    let request = |data: &str| {
        Request::new(ApplyConfigRequest {
            data: data.as_bytes().to_vec(),
        })
    };
    let capture = root.join("trace");
    let subscriber = tracing_subscriber::fmt()
        .with_writer(std::sync::Mutex::new(
            std::fs::File::create(&capture).unwrap(),
        ))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    for rejected in [
        format!("machine: {{install: {{disk: [{sentinel}]}}}}"),
        format!("{valid}  install: {{disk: /dev/vda, image: registry.example/os:v1}}\n"),
        format!("{valid}  install: null\n"),
        format!("{valid}  'install' : ~\n"),
        format!("{valid}  install: {{disk: /dev/vda}}\n---\nmachine: {{install: null}}"),
        format!("{valid}  install: {{disk: \"/dev/vda\\n{sentinel}\"}}"),
        format!("{valid}install: {{disk: /dev/vda}}"),
    ] {
        std::fs::write(&staged, "old stage").unwrap();
        std::fs::write(&canonical, "old config").unwrap();
        let status = api.apply_config(request(&rejected)).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(!status.message().contains(sentinel));
        assert_eq!(std::fs::read(&staged).unwrap(), b"old stage");
        assert_eq!(std::fs::read(&canonical).unwrap(), b"old config");
    }
    // A rejected command must leave the previous config and bootstrap identity usable.
    for name in ["ca.crt", "ca.key", "bootstrap-token", "boot-phase"] {
        std::fs::write(root.join(name), "previous").unwrap();
    }
    let unavailable = api.apply_config(request(&valid)).await.unwrap_err();
    assert_eq!(unavailable.code(), tonic::Code::Unavailable);
    assert_eq!(std::fs::read(&canonical).unwrap(), b"old config");
    assert_eq!(std::fs::read(&staged).unwrap(), b"old stage");

    let socket = tokio::net::UnixListener::bind(root.join("init.sock")).unwrap();
    let install = format!("{valid}  install: {{disk: /dev/vda}}\n");
    for reply in [
        r#"{"ok":false,"message":"unique-config-sentinel","nested":{"ok":true}}"#,
        "invalid",
    ] {
        let reject = async {
            let (stream, _) = socket.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            assert_eq!(line, "install /dev/vda\n");
            assert_eq!(std::fs::read(&staged).unwrap(), install.as_bytes());
            stream.write_all(reply.as_bytes()).await.unwrap();
        };
        let (result, ()) = tokio::join!(api.apply_config(request(&install)), reject);
        let status = result.unwrap_err();
        assert_eq!(status.code(), tonic::Code::Internal);
        assert!(!status.message().contains(sentinel));
        assert_eq!(std::fs::read(&canonical).unwrap(), b"old config");
        assert_eq!(std::fs::read(&staged).unwrap(), b"old stage");
        for name in ["ca.crt", "ca.key", "bootstrap-token", "boot-phase"] {
            assert_eq!(std::fs::read(root.join(name)).unwrap(), b"previous");
        }
        assert!(!root.join("node-configured").exists());
    }

    let pid1 = tokio::spawn(async move {
        let (stream, _) = socket.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        assert_eq!(line, "reboot\n");
        stream.write_all(br#"{"ok":true}"#).await.unwrap();
    });
    api.apply_config(request(&valid)).await.unwrap();
    pid1.await.unwrap();
    assert!(!root.join("ca.crt").exists());
    assert!(!root.join("ca.key").exists());
    assert!(!root.join("bootstrap-token").exists());
    assert!(root.join("node-configured").exists());
    for path in [staged, canonical] {
        assert_eq!(std::fs::read(&path).unwrap(), valid.as_bytes());
        assert_eq!(
            std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert!(!root.join("apply-config-debug.yaml").exists());
    assert!(!std::fs::read_to_string(capture).unwrap().contains(sentinel));
}

#[tokio::test]
async fn only_live_install_may_proceed_without_a_writable_canonical_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut api = MaintenanceServiceImpl::new(
        root.join("ca.crt"),
        root.join("ca.key"),
        root.to_owned(), // A directory cannot be replaced by a configuration file.
        root.into(),
        true,
    );
    api.run_dir = root.into();
    std::fs::write(root.join("maintenance"), "1").unwrap();
    let request = |data: &[u8]| {
        Request::new(ApplyConfigRequest {
            data: data.to_vec(),
        })
    };
    let staged = root.join("install-config");
    let error = api
        .apply_config(request(b"machine: {hostname: node}"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), tonic::Code::Internal);
    assert!(!staged.exists());

    let socket = tokio::net::UnixListener::bind(root.join("init.sock")).unwrap();
    let install = b"machine: {install: {disk: /dev/vda}}";
    let accept = async {
        let (stream, _) = socket.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut line = String::new();
        stream.read_line(&mut line).await.unwrap();
        assert_eq!(line, "install /dev/vda\n");
        stream.write_all(br#"{"ok": true}"#).await.unwrap();
    };
    let (result, ()) = tokio::join!(api.apply_config(request(install)), accept);
    result.unwrap();
    assert_eq!(std::fs::read(staged).unwrap(), install);
}
