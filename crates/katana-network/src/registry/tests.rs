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

#[test]
fn network_status_uses_the_published_resolver_even_after_lease_renewal() {
    let dir = tempfile::tempdir().unwrap();
    let registry = Registry::new();
    registry.address.send_replace(AddressStatus::Assigned {
        iface: "eth0".into(),
        ip: "192.0.2.10/24".into(),
        gateway: None,
    });
    let effective = vec!["2001:db8::1".to_owned()];
    assert!(registry.publish_dns(&effective));
    registry
        .dhcp_dns
        .send_replace(Some(("eth0".into(), vec!["192.0.2.9".into()])));
    assert!(!registry.publish_dns(&effective));
    registry.sync_network_markers(dir.path());
    let status: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join(NETWORK_STATE)).unwrap()).unwrap();
    assert_eq!(
        status["address"]["dns_servers"],
        serde_json::json!(effective)
    );
    assert!(std::fs::read_to_string(dir.path().join(ADDRESS_MARKER))
        .unwrap()
        .contains("dns=2001:db8::1\n"));
}
