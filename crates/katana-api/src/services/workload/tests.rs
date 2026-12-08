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
