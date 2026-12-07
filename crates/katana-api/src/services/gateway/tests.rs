use super::*;

#[test]
fn gateway_rpc_accepts_named_protocols_and_single_ports() {
    let spec = GatewayRule {
        tenant: "demo".into(),
        action: 1,
        proto: "tcp".into(),
        port_range: "8080".into(),
        ..Default::default()
    };
    let rule = from_proto_rule(spec.clone()).unwrap();
    assert!(matches!(rule.action, Action::Drop));
    assert_eq!(rule.proto, Some(6));
    assert_eq!(rule.port_range, Some((8080, 8080)));
    assert!(from_proto_rule(GatewayRule {
        proto: "invalid".into(),
        ..spec
    })
    .is_err());
}

#[test]
fn inspection_response_reports_kernel_metadata_and_raw_entries() {
    let response = map_response(MapSnapshot {
        name: "STATS_MAP".into(),
        map_type: 2,
        capacity: 3,
        entries: vec![(1u32.to_ne_bytes().to_vec(), 42u64.to_ne_bytes().to_vec())],
    });
    assert_eq!(response.map_name, "STATS_MAP");
    assert_eq!(response.map_type, 2);
    assert_eq!(response.max_entries, 3);
    assert_eq!(response.entries[0].key, 1u32.to_ne_bytes());
    assert_eq!(response.entries[0].value, 42u64.to_ne_bytes());
}
