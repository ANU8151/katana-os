use super::*;

#[test]
fn service_snapshot_preserves_dashboard_status_contract() {
    let mut service = ServiceInstance::new(crate::services::SERVICE_TABLE[0]);
    service.state = ServiceState::Running { pid: 42 };

    assert_eq!(
        service_status_entry(&service),
        serde_json::json!({
            "name": service.entry.name,
            "state": "running",
            "pid": 42,
            "restart_count": 0,
        })
    );
}

#[test]
fn proc_mount_parser_marks_real_block_state_as_persistent() {
    let mounts = "\
/dev/sda3 /var/lib/katana ext4 rw,relatime 0 0\n\
tmpfs /run tmpfs rw,nosuid,nodev 0 0\n";
    let entry = parse_proc_mounts(mounts, "/var/lib/katana").expect("state mount");

    assert_eq!(entry.source, "/dev/sda3");
    assert_eq!(entry.fs_type, "ext4");
    assert!(entry.is_persistent_state());
}

#[test]
fn proc_mount_parser_marks_tmpfs_state_as_ephemeral() {
    let mounts = "tmpfs /var/lib/katana tmpfs rw,nosuid,nodev,size=262144k 0 0\n";
    let entry = parse_proc_mounts(mounts, "/var/lib/katana").expect("state mount");

    assert_eq!(entry.source, "tmpfs");
    assert_eq!(entry.fs_type, "tmpfs");
    assert!(!entry.is_persistent_state());
}

#[test]
fn connectivity_and_lease_become_running_when_confirmed() {
    use crate::resources::ResourcePhase;

    assert_eq!(connectivity(false).phase, ResourcePhase::Pending);
    assert_eq!(connectivity(true).phase, ResourcePhase::Running);
    assert_eq!(
        network_lease(false, false, None).phase,
        ResourcePhase::Pending
    );
    assert_eq!(
        network_lease(false, true, None).phase,
        ResourcePhase::Reconciling
    );
    for dhcp_delegated in [true, false] {
        assert_eq!(
            network_lease(true, dhcp_delegated, None).phase,
            ResourcePhase::Running
        );
    }
}
