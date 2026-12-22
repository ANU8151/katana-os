use super::*;

#[tokio::test]
async fn kernel_poweroff_signal_dispatches_graceful_host_command() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    spawn_signal_handler(tx).unwrap();
    // Exercise the same SIGTERM used by the poweroff applet against this
    // test process, without signaling the host's PID1.
    signal_poweroff(nix::unistd::getpid()).unwrap();
    let command = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap();
    assert_eq!(command, Some(HostControlCommand::Poweroff));
}

#[test]
fn cad_disable_writes_soft_cad_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ctrl-alt-del");
    std::fs::write(&path, "1\n").unwrap();
    disable_cad(&path).unwrap();
    assert_eq!(std::fs::read_to_string(path).unwrap(), "0\n");
}

#[tokio::test]
async fn host_drain_waits_for_api_acknowledgement() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("drain.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let (release, wait) = tokio::sync::oneshot::channel();
    let (received, observe) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut command = [0; 6];
        stream.read_exact(&mut command).await.unwrap();
        assert_eq!(command, *b"drain\n");
        received.send(()).unwrap();
        wait.await.unwrap();
        stream.write_all(b"ok\n").await.unwrap();
    });
    let drain = tokio::spawn(async move { request_drain(&path).await });
    observe.await.unwrap();
    assert!(!drain.is_finished());
    release.send(()).unwrap();
    drain.await.unwrap().unwrap();
    server.await.unwrap();
}
