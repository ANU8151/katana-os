use super::storage_mount_path;
use std::path::Path;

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
