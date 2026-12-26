use super::storage_mount_path;
use std::path::Path;

#[test]
fn workload_memory_below_kata_floor_maps_to_invalid_argument() {
    let reason = katana_common::workload_resources::validate_kata_memory_min(255).unwrap_err();
    let status = super::runtime_err(super::KatanaRuntimeError::InvalidWorkload(reason));
    assert_eq!(status.code(), tonic::Code::InvalidArgument);
    assert!(status
        .message()
        .contains("Kata micro-VMs require at least 256 MiB RAM"));
}

#[test]
fn storage_mounts_preserve_raw_and_formatted_guest_destinations() {
    assert_eq!(storage_mount_path("", 1).unwrap(), Path::new("/dev/vdc"));
    for (request, destination) in [
        ("/dev/vdb", "/dev/vdb"),
        ("/data", "/data"),
        ("/var//lib/app/", "/var/lib/app"),
    ] {
        assert_eq!(
            storage_mount_path(request, 1).unwrap(),
            Path::new(destination)
        );
    }
    for request in [
        "data",
        "/../escape",
        "/data/../etc",
        "/",
        "/dev",
        "/proc",
        "/sys",
        "/data\0",
    ] {
        assert!(storage_mount_path(request, 1).is_err(), "{request:?}");
    }
}

#[test]
fn exec_state_guard_maps_startup_phases_to_failed_precondition() {
    for state in ["Pulling", "Creating"] {
        let error = super::runtime_err(super::KatanaRuntimeError::ExecNotRunning {
            name: "redis".into(),
            state: state.into(),
        });
        assert_eq!(error.code(), tonic::Code::FailedPrecondition);
        assert_eq!(error.message(), format!("workload 'redis' is in '{state}' state; wait until 'Running' before executing commands"));
    }
}

#[test]
fn workload_age_advances_from_a_persisted_start_and_clamps_future_timestamps() {
    assert_eq!(super::workload_age(Some(1000), 1015), Some(15));
    assert_eq!(super::workload_age(Some(1000), 1180), Some(180));
    assert_eq!(super::workload_age(Some(1000), 4600), Some(3600));
    assert_eq!(super::workload_age(Some(1000), 999), Some(0));
    assert_eq!(super::workload_age(None, 4600), None);
}

#[test]
fn workload_info_keeps_the_compatibility_timestamp_and_reports_runtime_metadata() {
    let summary = super::WorkloadSummary {
        vm_id: "workload-id".into(),
        tenant: "test".into(),
        workload_name: "app".into(),
        image: "example".into(),
        state: "Running".into(),
        vcpus: 1,
        memory_mb: 256,
        vsock_cid: Some(42),
        started_at_unix: Some(1000),
        volume_ids: vec![],
        ip: "10.100.0.2".into(),
        ports: vec![],
    };
    let info = super::summary_to_info(summary, 1015);
    assert_eq!(info.ip, "10.100.0.2");
    assert_eq!(info.vsock_cid, Some(42));
    assert_eq!(info.started_at_unix, Some(1000));
    assert_eq!(info.age_seconds, Some(15));
    assert_eq!(info.created_at_ns, 1_000_000_000_000);
}
