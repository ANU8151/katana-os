use super::*;

#[test]
fn connectivity_markers_follow_the_latest_status_without_watchers() {
    let run_dir = tempfile::tempdir().unwrap();
    let registry = Registry::new();
    let marker = run_dir.path().join(CONNECTIVITY_MARKER);
    registry.sync_network_markers(run_dir.path());
    assert!(!marker.exists());

    assert_eq!(registry.connectivity.receiver_count(), 0);
    registry
        .connectivity
        .send_replace(ConnectivityStatus::Connected);
    registry.sync_network_markers(run_dir.path());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "connected");
    let state: serde_json::Value =
        serde_json::from_slice(&std::fs::read(run_dir.path().join(NETWORK_STATE)).unwrap())
            .unwrap();
    assert_eq!(state["connectivity"]["status"], "connected");

    registry
        .connectivity
        .send_replace(ConnectivityStatus::Unknown);
    registry.sync_network_markers(run_dir.path());
    assert!(!marker.exists());
}
