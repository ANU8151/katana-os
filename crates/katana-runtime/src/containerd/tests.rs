use super::*;
use std::os::unix::process::ExitStatusExt;

#[test]
fn cleanup_accepts_missing_containerd_resources_only() {
    assert!(ignore_not_found(Status::not_found("no task")).is_ok());
    assert!(ignore_not_found(Status::permission_denied("cannot delete")).is_err());
}

#[tokio::test]
async fn force_kill_signals_only_the_shim_for_this_workload() {
    let bundle = tempfile::tempdir().unwrap();
    let binary = Path::new("/bin/sh").canonicalize().unwrap();
    let id = Uuid::new_v4().to_string();
    let mut shim = tokio::process::Command::new(&binary)
        .args([
            "-c",
            "read -r line",
            "shim",
            "-id",
            &id,
            "-namespace",
            NAMESPACE,
        ])
        .stdin(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    std::fs::write(
        bundle.path().join("shim.pid"),
        shim.id().unwrap().to_string(),
    )
    .unwrap();

    assert!(!kill_kata_shim(bundle.path(), NAMESPACE, "other-workload", &binary).unwrap());
    assert!(shim.try_wait().unwrap().is_none());
    assert!(kill_kata_shim(bundle.path(), NAMESPACE, &id, &binary).unwrap());
    let status = tokio::time::timeout(Duration::from_secs(3), shim.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.signal(), Some(nix::libc::SIGKILL));
}
