use super::*;
use serde_json::json;
use std::fs::FileTimes;
use std::time::Duration;

#[test]
fn reads_each_state_layout_and_rejects_reserved_or_out_of_range_cids() {
    for state in [
        json!({"hypervisor": {"state": {"guest_cid": 42}}}),
        json!({"hypervisor": {"guest_cid": 42}}),
        json!({"state": {"guest_cid": 42}}),
        json!({"config": {"hypervisor_config": {"guest_cid": 42}}}),
        json!({"hypervisor": {"state": {"guest_cid": 1}}, "state": {"guest_cid": 42}}),
    ] {
        assert_eq!(state_cid(&state), Some(42));
    }
    for cid in [0, 1, 2, u32::MAX as u64, u32::MAX as u64 + 1] {
        assert_eq!(state_cid(&json!({"state": {"guest_cid": cid}})), None);
    }
}

#[test]
fn parses_vsock_device_inside_a_nul_delimited_cmdline() {
    assert_eq!(
        cmdline_cid(b"qemu-system-x86_64\0-device\0vhost-vsock-pci,id=vsock,guest-cid=42\0"),
        Some(42)
    );
    assert_eq!(
        cmdline_cid(b"qemu\0-device\0vhost-vsock-pci,guest-cid=2\0"),
        None
    );
    assert_eq!(
        cmdline_cid(b"qemu\0-device\0vhost-vsock-pci,invalid-guest-cid=42\0"),
        None
    );
}

#[test]
fn takes_the_state_file_mtime_for_recovery_and_uses_dragonballs_known_guest_cid(
) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let kata = dir.path().join("kata");
    let legacy = dir.path().join("vc/sbs");
    let sandbox = kata.join("vm-id");
    fs::create_dir_all(&sandbox)?;
    let path = sandbox.join("state.json");
    fs::write(&path, r#"{"hypervisor":{"hypervisor_type":"dragonball"}}"#)?;
    let timestamp = 1_765_000_123;
    File::options()
        .write(true)
        .open(path)?
        .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(timestamp)))?;

    let proc_dir = dir.path().join("proc");
    assert_eq!(
        read_sandbox_meta("vm-id", None, &[&kata, &legacy], &proc_dir),
        KataSandboxMeta {
            vsock_cid: Some(3),
            started_at_unix: Some(timestamp as i64),
        },
    );
    Ok(())
}

#[test]
fn falls_back_from_the_shim_to_the_matching_vmm_and_prefers_state_metadata() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let proc_dir = dir.path().join("proc");
    for (pid, args) in [
        ("9", b"containerd-shim-kata-v2\0-id\0vm-id\0".as_slice()),
        (
            "10",
            b"qemu\0-name\0different-vm\0-device\0vhost-vsock-pci,guest-cid=17\0",
        ),
        (
            "11",
            b"qemu\0-qmp\0unix:/run/vc/vm/vm-id/qmp.sock\0-device\0vhost-vsock-pci,guest-cid=42\0",
        ),
    ] {
        let process = proc_dir.join(pid);
        fs::create_dir_all(&process)?;
        fs::write(process.join("cmdline"), args)?;
    }
    let legacy = dir.path().join("vc/sbs");
    let reads = |pid| read_sandbox_meta("vm-id", Some(pid), &[&legacy], &proc_dir).vsock_cid;
    assert_eq!(reads(9), Some(42));
    assert_eq!(reads(11), Some(42));

    let sandbox = legacy.join("vm-id");
    fs::create_dir_all(&sandbox)?;
    fs::write(sandbox.join("state.json"), r#"{"state":{"guest_cid":53}}"#)?;
    assert_eq!(reads(9), Some(53));
    Ok(())
}
