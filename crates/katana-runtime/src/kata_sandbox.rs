use std::fs::{self, File};
use std::io::BufReader;
use std::path::{Component, Path};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct KataSandboxMeta {
    pub vsock_cid: Option<u32>,
    pub started_at_unix: Option<i64>,
}

pub(crate) fn read_kata_sandbox_meta(vm_id: &str, vmm_pid: Option<u32>) -> KataSandboxMeta {
    read_sandbox_meta(
        vm_id,
        vmm_pid,
        &[Path::new("/run/kata"), Path::new("/run/vc/sbs")],
        Path::new("/proc"),
    )
}

pub(crate) fn unix_seconds(time: SystemTime) -> Option<i64> {
    i64::try_from(time.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()
}

fn read_sandbox_meta(
    vm_id: &str,
    vmm_pid: Option<u32>,
    state_dirs: &[&Path],
    proc_dir: &Path,
) -> KataSandboxMeta {
    let mut components = Path::new(vm_id).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        return KataSandboxMeta::default();
    }

    let file = state_dirs.iter().find_map(|dir| {
        let file = File::open(dir.join(vm_id).join("state.json")).ok()?;
        file.metadata().ok()?.is_file().then_some(file)
    });
    let started_at_unix = file
        .as_ref()
        .and_then(|file| unix_seconds(file.metadata().ok()?.modified().ok()?));
    let state: Option<Value> =
        file.and_then(|file| serde_json::from_reader(BufReader::new(file)).ok());
    let vsock_cid = state
        .as_ref()
        .and_then(state_cid)
        .or_else(|| proc_cid(proc_dir, vm_id, vmm_pid))
        .or_else(|| {
            // Kata 4.4 runtime-rs persists the Dragonball type but omits the
            // hybrid VSOCK config. prepare_vm_socket_config supplies CID 3
            // for that hypervisor's per-sandbox Unix socket transport.
            let kind = state.as_ref()?.pointer("/hypervisor/hypervisor_type")?;
            (kind.as_str() == Some("dragonball")).then_some(3)
        });

    KataSandboxMeta {
        vsock_cid,
        started_at_unix,
    }
}

fn state_cid(state: &Value) -> Option<u32> {
    [
        "/hypervisor/state/guest_cid",
        "/hypervisor/guest_cid",
        "/state/guest_cid",
        "/config/hypervisor_config/guest_cid",
    ]
    .into_iter()
    .find_map(|pointer| {
        u32::try_from(state.pointer(pointer)?.as_u64()?)
            .ok()
            .filter(valid_guest_cid)
    })
}

fn valid_guest_cid(cid: &u32) -> bool {
    (3..u32::MAX).contains(cid)
}

fn cmdline_cid(cmdline: &[u8]) -> Option<u32> {
    // A QEMU -device argument is one NUL-delimited argument containing
    // comma-delimited properties, e.g. vhost-vsock-pci,id=vsock,guest-cid=42.
    cmdline
        .split(|byte| matches!(*byte, 0 | b','))
        .find_map(|field| {
            let value = field.strip_prefix(b"guest-cid=")?;
            std::str::from_utf8(value)
                .ok()?
                .parse()
                .ok()
                .filter(valid_guest_cid)
        })
}

fn proc_cid(proc_dir: &Path, vm_id: &str, vmm_pid: Option<u32>) -> Option<u32> {
    if let Some(cid) = vmm_pid
        .and_then(|pid| fs::read(proc_dir.join(pid.to_string()).join("cmdline")).ok())
        .and_then(|cmdline| cmdline_cid(&cmdline))
    {
        return Some(cid);
    }

    // Containerd can report the shim PID. Locate the VMM via its sandbox ID
    // argument or a sandbox-specific path in its command line.
    fs::read_dir(proc_dir).ok()?.flatten().find_map(|entry| {
        let pid = entry.file_name().to_str()?.parse::<u32>().ok()?;
        if vmm_pid == Some(pid) {
            return None;
        }
        let cmdline = fs::read(entry.path().join("cmdline")).ok()?;
        let same_sandbox = cmdline
            .split(|byte| matches!(*byte, 0 | b'/' | b',' | b'=' | b':'))
            .any(|part| part == vm_id.as_bytes());
        same_sandbox.then(|| cmdline_cid(&cmdline)).flatten()
    })
}

#[cfg(test)]
mod tests;
