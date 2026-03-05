use std::path::Path;

use serde_json::json;
use tokio::process::Child;
use tracing::info;

use crate::config::DragonballConfig;
use crate::error::{IronKataRuntimeError, Result};
use crate::virtiofsd;
use crate::vm::{MicroVm, WorkloadTierExt as _};

/// Generate and write an OCI runtime spec (config.json) for a Kata workload.
pub fn write_oci_spec(vm: &MicroVm, bundle_dir: &Path, cfg: &DragonballConfig) -> Result<()> {
    // Ensure bundle directory exists.
    std::fs::create_dir_all(bundle_dir)?;

    let vfs_sock = virtiofsd::socket_path(&vm.id);

    // CPU quota based on tier and vcpus.
    let cpu_quota = (vm.vcpus as i64) * 100_000; // 100ms period per vcpu
    let cpu_period = 100_000_u64;
    let cpu_shares = vm.tier.cpu_weight() as u64;
    let memory_limit = (vm.memory_mb_max as i64) * 1024 * 1024;

    let spec = json!({
        "ociVersion": "1.0.2-dev",
        "process": {
            "terminal": false,
            "user": { "uid": 0, "gid": 0 },
            "args": vm.command,
            "env": vm.env.iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>(),
            "cwd": "/"
        },
        "root": {
            "path": "rootfs",
            "readonly": true
        },
        "mounts": [
            {
                "destination": "/proc",
                "type": "proc",
                "source": "proc"
            },
            {
                "destination": "/sys",
                "type": "sysfs",
                "source": "sysfs",
                "options": ["nosuid", "noexec", "nodev", "ro"]
            },
            {
                "destination": "/dev",
                "type": "devtmpfs",
                "source": "devtmpfs",
                "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]
            },
            {
                "destination": "/rootfs",
                "type": "virtiofs",
                "source": "kataShared",
                "options": ["nodev"]
            }
        ],
        "linux": {
            "namespaces": [
                { "type": "pid" },
                { "type": "network", "path": vm.netns_path },
                { "type": "ipc" },
                { "type": "uts" },
                { "type": "mount" },
                { "type": "cgroup" }
            ],
            "resources": {
                "cpu": {
                    "shares": cpu_shares,
                    "quota": cpu_quota,
                    "period": cpu_period
                },
                "memory": {
                    "limit": memory_limit
                }
            }
        },
        "annotations": {
            "io.katacontainers.config.hypervisor.name": "dragonball",
            "io.katacontainers.config.hypervisor.kernel": cfg.kernel_path.to_string_lossy(),
            "io.katacontainers.config.hypervisor.initrd": cfg.initrd_path.to_string_lossy(),
            "io.katacontainers.config.hypervisor.default_vcpus": vm.vcpus.to_string(),
            "io.katacontainers.config.hypervisor.default_memory": vm.memory_mb_min.to_string(),
            "io.katacontainers.config.hypervisor.enable_balloon": vm.balloon.to_string(),
            "io.katacontainers.config.hypervisor.hugepages": vm.hugepages.to_string(),
            "io.katacontainers.config.hypervisor.virtio_fs_daemon": vfs_sock.to_string_lossy(),
            "io.katacontainers.config.agent.dial_timeout_ms": cfg.agent_sock_timeout_ms.to_string()
        }
    });

    let spec_path = bundle_dir.join("config.json");
    let content = serde_json::to_string_pretty(&spec).map_err(|e| {
        IronKataRuntimeError::Serialization(format!("OCI spec: {e}"))
    })?;

    std::fs::write(&spec_path, content)?;

    info!(
        vm_id = %vm.id,
        path = ?spec_path,
        "OCI spec written"
    );

    Ok(())
}

/// Invoke containerd-shim-kata-v2 for a workload.
pub async fn invoke_shim(
    vm: &MicroVm,
    bundle_dir: &Path,
    cfg: &DragonballConfig,
) -> Result<Child> {
    if !cfg.shim_path.exists() {
        return Err(IronKataRuntimeError::ShimNotFound(
            cfg.shim_path.display().to_string(),
        ));
    }

    let child = tokio::process::Command::new(&cfg.shim_path)
        .arg("-namespace")
        .arg("ironkata")
        .arg("-id")
        .arg(&vm.id)
        .arg("-bundle")
        .arg(bundle_dir)
        .arg("-address")
        .arg("/run/containerd/containerd.sock")
        .env("KATA_AGENT_VSOCK_CID", vm.vsock_cid.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| {
            IronKataRuntimeError::VmStart {
                vm_id: vm.id.clone(),
                reason: format!("shim exec: {e}"),
            }
        })?;

    info!(
        vm_id = %vm.id,
        shim = ?cfg.shim_path,
        pid = child.id().unwrap_or(0),
        "containerd-shim-kata-v2 started"
    );

    Ok(child)
}
