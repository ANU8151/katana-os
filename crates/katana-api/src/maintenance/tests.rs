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
    let valid = format!("machine:\n  security:\n    ca: {{crt: cert, key: {sentinel}}}\n");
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
    ] {
        std::fs::write(&staged, "old stage").unwrap();
        std::fs::write(&canonical, "old config").unwrap();
        let status = api.apply_config(request(&rejected)).await.unwrap_err();
        assert_eq!(status.code(), tonic::Code::InvalidArgument);
        assert!(!status.message().contains(sentinel));
        assert_eq!(std::fs::read(&staged).unwrap(), b"old stage");
        assert_eq!(std::fs::read(&canonical).unwrap(), b"old config");
    }
    let socket = tokio::net::UnixListener::bind(root.join("init.sock")).unwrap();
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
