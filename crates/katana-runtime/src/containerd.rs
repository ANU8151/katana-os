//! Containerd gRPC client for managing Kata/Dragonball microVM workloads.
//!
//! Uses containerd's low-level API (images, content, snapshots, containers, tasks)
//! to run OCI containers with the `io.containerd.kata.v2` runtime.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use containerd_client::services::v1::snapshots::{
    snapshots_client::SnapshotsClient, MountsRequest, PrepareSnapshotRequest, RemoveSnapshotRequest,
};
use containerd_client::services::v1::{
    container, containers_client::ContainersClient, content_client::ContentClient,
    images_client::ImagesClient, tasks_client::TasksClient, Container, CreateContainerRequest,
    CreateTaskRequest, DeleteContainerRequest, DeleteTaskRequest, GetImageRequest,
    InfoRequest as ContentInfoRequest, KillRequest, ReadContentRequest, StartRequest,
};
use containerd_client::tonic::transport::Channel;
use containerd_client::tonic::{Code, Request, Status};
use containerd_client::types::Mount;
use prost_types::Any;
use sha2::{Digest as Sha2Digest, Sha256};
use tracing::info;

use crate::error::{KatanaRuntimeError, Result};
use crate::vm::{MicroVm, WorkloadTierExt};

pub const KATA_RUNTIME: &str = "io.containerd.kata.v2";
/// Native runc runtime — used when KVM is entirely unavailable (VirtMode::RuncFallback).
pub const RUNC_RUNTIME: &str = "io.containerd.runc.v2";
pub const CONTAINERD_SOCK: &str = "/run/containerd/containerd.sock";
pub const CONTAINERD_ADDR: &str = "unix:///run/containerd/containerd.sock";
pub const NAMESPACE: &str = "katana";
pub const SNAPSHOTTER: &str = "overlayfs";

const OCI_SPEC_TYPE_URL: &str = "types.containerd.io/opencontainers/runtime-spec/1/Spec";
const NS_HEADER: &str = "containerd-namespace";

/// Status of a containerd task.
#[derive(Debug, Clone, PartialEq)]
pub enum TaskStatus {
    Running { pid: u32 },
    Stopped,
    Created,
    Unknown,
}

/// Thin async wrapper around containerd's gRPC API.
#[derive(Clone)]
pub struct ContainerdClient {
    channel: Channel,
    namespace: String,
}

impl ContainerdClient {
    /// Connect to containerd Unix socket.
    pub async fn connect(socket_addr: &str, namespace: &str) -> Result<Self> {
        let socket_path = normalize_socket_path(socket_addr);
        let channel = containerd_client::connect(&socket_path)
            .await
            .map_err(|e| KatanaRuntimeError::ContainerdConnect(e.to_string()))?;
        Ok(Self {
            channel,
            namespace: namespace.to_string(),
        })
    }

    /// Connect to containerd with bounded retry for boot-time races.
    pub async fn connect_with_retry(
        socket_addr: &str,
        namespace: &str,
        timeout: Duration,
        interval: Duration,
    ) -> Result<Self> {
        let started = Instant::now();

        loop {
            match Self::connect(socket_addr, namespace).await {
                Ok(client) => return Ok(client),
                Err(e) => {
                    if started.elapsed() >= timeout {
                        return Err(e);
                    }
                    tokio::time::sleep(interval).await;
                }
            }
        }
    }

    fn with_ns<T>(&self, payload: T) -> Result<Request<T>> {
        let mut req = Request::new(payload);
        let namespace = self.namespace.parse().map_err(|error| {
            KatanaRuntimeError::ContainerdApi(format!(
                "invalid containerd namespace metadata '{}': {error}",
                self.namespace
            ))
        })?;
        req.metadata_mut().insert(NS_HEADER, namespace);
        Ok(req)
    }

    /// Ensure an image is available in containerd.
    ///
    /// Resolution order:
    /// 1. Already present in containerd → return immediately.
    /// 2. Network pull via `ctr images pull` (requires WAN access).
    pub async fn ensure_image(&self, image_ref: &str) -> Result<()> {
        let mut client = ImagesClient::new(self.channel.clone());
        let req = self.with_ns(GetImageRequest {
            name: image_ref.to_string(),
        })?;
        match client.get(req).await {
            Ok(_) => {
                info!(image = image_ref, "image present in containerd");
                return Ok(());
            }
            Err(s) if s.code() == containerd_client::tonic::Code::NotFound => {}
            Err(s) => return Err(KatanaRuntimeError::ContainerdApi(s.to_string())),
        }

        info!(
            image = image_ref,
            "image not found locally, pulling via ctr"
        );
        self.pull_image(image_ref).await
    }

    /// Pull an image by invoking ctr as a subprocess.
    async fn pull_image(&self, image_ref: &str) -> Result<()> {
        let out = tokio::process::Command::new("/usr/local/bin/ctr")
            .args(["-n", &self.namespace, "images", "pull", "--", image_ref])
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| KatanaRuntimeError::ContainerdApi(format!("ctr pull: {e}")))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            return Err(KatanaRuntimeError::ContainerdApi(format!(
                "image pull failed for {image_ref}: exit {:?}\nstdout: {stdout}\nstderr: {stderr}",
                out.status.code()
            )));
        }
        info!(image = image_ref, "image pulled successfully");
        Ok(())
    }

    /// Compute the overlayfs snapshot parent key for an image.
    async fn get_snapshot_parent(&self, image_ref: &str) -> Result<String> {
        // 1. Get image to find manifest digest.
        let mut images = ImagesClient::new(self.channel.clone());
        let image = images
            .get(self.with_ns(GetImageRequest {
                name: image_ref.to_string(),
            })?)
            .await
            .map_err(|s| KatanaRuntimeError::ContainerdApi(s.to_string()))?
            .into_inner()
            .image
            .ok_or_else(|| KatanaRuntimeError::ContainerdApi("no image in response".into()))?;

        let top_digest = image
            .target
            .as_ref()
            .ok_or_else(|| KatanaRuntimeError::ContainerdApi("image has no target".into()))?
            .digest
            .clone();

        // 2. Read the top-level manifest/index from content store.
        let top_bytes = self.read_content(&top_digest).await?;
        let top_manifest: serde_json::Value = serde_json::from_slice(&top_bytes)
            .map_err(|e| KatanaRuntimeError::ContainerdApi(format!("manifest parse: {e}")))?;

        // 3. Resolve manifest list → platform-specific manifest if needed.
        //    OCI image index has "manifests" array; Docker manifest list has same structure.
        let manifest_digest = if let Some(manifests) = top_manifest["manifests"].as_array() {
            // Multi-arch index: pick linux/amd64.
            let platform_digest = manifests
                .iter()
                .find_map(|m| {
                    let os = m["platform"]["os"].as_str().unwrap_or("");
                    let arch = m["platform"]["architecture"].as_str().unwrap_or("");
                    if os == "linux" && arch == "amd64" {
                        m["digest"].as_str().map(|s| s.to_string())
                    } else {
                        None
                    }
                })
                .ok_or_else(|| {
                    KatanaRuntimeError::ContainerdApi(
                        "no linux/amd64 manifest found in image index".into(),
                    )
                })?;

            // Read the platform-specific manifest.
            let manifest_bytes = self.read_content(&platform_digest).await?;
            let _manifest: serde_json::Value = serde_json::from_slice(&manifest_bytes)
                .map_err(|e| KatanaRuntimeError::ContainerdApi(format!("manifest parse: {e}")))?;
            (platform_digest, manifest_bytes)
        } else {
            (top_digest, top_bytes)
        };

        let (_, manifest_bytes) = manifest_digest;
        let manifest: serde_json::Value = serde_json::from_slice(&manifest_bytes)
            .map_err(|e| KatanaRuntimeError::ContainerdApi(format!("manifest parse: {e}")))?;

        // 4. Find config digest and read image config.
        let config_digest = manifest["config"]["digest"]
            .as_str()
            .ok_or_else(|| {
                KatanaRuntimeError::ContainerdApi("manifest has no config digest".into())
            })?
            .to_string();

        let config_bytes = self.read_content(&config_digest).await?;
        let config: serde_json::Value = serde_json::from_slice(&config_bytes)
            .map_err(|e| KatanaRuntimeError::ContainerdApi(format!("config parse: {e}")))?;

        // 5. Extract DiffIDs and compute chain ID.
        let diff_ids: Vec<String> = config["rootfs"]["diff_ids"]
            .as_array()
            .ok_or_else(|| KatanaRuntimeError::ContainerdApi("no diff_ids in config".into()))?
            .iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect();

        if diff_ids.is_empty() {
            return Err(KatanaRuntimeError::ContainerdApi(
                "image has no layers".into(),
            ));
        }

        Ok(compute_chain_id(&diff_ids))
    }

    /// Read content bytes from containerd's content store by digest.
    async fn read_content(&self, digest: &str) -> Result<Vec<u8>> {
        let mut client = ContentClient::new(self.channel.clone());

        // First, get the size.
        let info = client
            .info(self.with_ns(ContentInfoRequest {
                digest: digest.to_string(),
            })?)
            .await
            .map_err(|s| KatanaRuntimeError::ContainerdApi(format!("content info {digest}: {s}")))?
            .into_inner()
            .info
            .ok_or_else(|| KatanaRuntimeError::ContainerdApi("no content info".into()))?;

        let size = info.size;

        // Read the content.
        let mut stream = client
            .read(self.with_ns(ReadContentRequest {
                digest: digest.to_string(),
                offset: 0,
                size,
            })?)
            .await
            .map_err(|s| KatanaRuntimeError::ContainerdApi(format!("content read {digest}: {s}")))?
            .into_inner();

        let mut buf = Vec::with_capacity(size as usize);
        while let Some(msg) = {
            use tokio_stream::StreamExt;
            stream.next().await
        } {
            let msg = msg.map_err(|s| KatanaRuntimeError::ContainerdApi(s.to_string()))?;
            buf.extend_from_slice(&msg.data);
        }
        Ok(buf)
    }

    /// Prepare a writable overlayfs snapshot for a container.
    ///
    /// Returns the mounts that should be passed to `create_task`.
    pub async fn prepare_snapshot(
        &self,
        container_id: &str,
        image_ref: &str,
    ) -> Result<Vec<Mount>> {
        let parent = self.get_snapshot_parent(image_ref).await?;

        let mut client = SnapshotsClient::new(self.channel.clone());

        // Remove stale snapshot if it exists.
        let _ = client
            .remove(self.with_ns(RemoveSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_string(),
                key: container_id.to_string(),
            })?)
            .await;

        // Prepare writable snapshot.
        client
            .prepare(self.with_ns(PrepareSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_string(),
                key: container_id.to_string(),
                parent,
                labels: HashMap::new(),
            })?)
            .await
            .map_err(|s| KatanaRuntimeError::ContainerdApi(format!("snapshot prepare: {s}")))?;

        // Get mounts.
        let mounts = client
            .mounts(self.with_ns(MountsRequest {
                snapshotter: SNAPSHOTTER.to_string(),
                key: container_id.to_string(),
            })?)
            .await
            .map_err(|s| KatanaRuntimeError::ContainerdApi(format!("snapshot mounts: {s}")))?
            .into_inner()
            .mounts;

        info!(container_id, mounts = mounts.len(), "snapshot prepared");
        Ok(mounts)
    }

    /// Create a container record in containerd.
    ///
    /// `runtime_name` selects the OCI runtime shim — use `KATA_RUNTIME` for
    /// Kata/Dragonball microVMs or `RUNC_RUNTIME` for native runc fallback when
    /// KVM is unavailable (`VirtMode::RuncFallback`).
    pub async fn create_container(
        &self,
        id: &str,
        image_ref: &str,
        snapshot_key: &str,
        oci_spec_bytes: Vec<u8>,
        runtime_name: &str,
    ) -> Result<()> {
        let spec = Any {
            type_url: OCI_SPEC_TYPE_URL.to_string(),
            value: oci_spec_bytes,
        };

        let container = Container {
            id: id.to_string(),
            image: image_ref.to_string(),
            snapshot_key: snapshot_key.to_string(),
            snapshotter: SNAPSHOTTER.to_string(),
            runtime: Some(container::Runtime {
                name: runtime_name.to_string(),
                options: None,
            }),
            spec: Some(spec),
            ..Default::default()
        };

        let mut client = ContainersClient::new(self.channel.clone());
        client
            .create(self.with_ns(CreateContainerRequest {
                container: Some(container),
            })?)
            .await
            .map_err(|s| {
                KatanaRuntimeError::ContainerdApi(format!("create container {id}: {s}"))
            })?;

        info!(
            container_id = id,
            runtime = runtime_name,
            "containerd container created"
        );
        Ok(())
    }

    /// Create the task — containerd invokes the kata shim.
    pub async fn create_task(&self, container_id: &str, rootfs: Vec<Mount>) -> Result<u32> {
        let mut client = TasksClient::new(self.channel.clone());
        let resp = client
            .create(self.with_ns(CreateTaskRequest {
                container_id: container_id.to_string(),
                rootfs,
                ..Default::default()
            })?)
            .await
            .map_err(|s| {
                KatanaRuntimeError::ContainerdApi(format!("create task {container_id}: {s}"))
            })?;

        let pid = resp.into_inner().pid;
        info!(container_id, pid, "containerd task created");
        Ok(pid)
    }

    /// Start the task — boots the Dragonball microVM.
    pub async fn start_task(&self, container_id: &str) -> Result<()> {
        let mut client = TasksClient::new(self.channel.clone());
        client
            .start(self.with_ns(StartRequest {
                container_id: container_id.to_string(),
                exec_id: String::new(),
            })?)
            .await
            .map_err(|s| {
                KatanaRuntimeError::ContainerdApi(format!("start task {container_id}: {s}"))
            })?;

        info!(container_id, "containerd task started");
        Ok(())
    }

    /// Run a process through the task's shim, which owns the guest agent connection.
    pub fn exec_task(
        &self,
        container_id: &str,
        command: &[String],
    ) -> Result<tokio::process::Child> {
        let exec_id = uuid::Uuid::new_v4().to_string();
        let child = tokio::process::Command::new("/usr/local/bin/ctr")
            .args([
                "-n",
                &self.namespace,
                "tasks",
                "exec",
                "--exec-id",
                &exec_id,
                "--",
                container_id,
            ])
            .args(command)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        Ok(child)
    }

    /// Query current task status.
    pub async fn task_status(&self, container_id: &str) -> Result<TaskStatus> {
        let mut client = TasksClient::new(self.channel.clone());
        let resp = client
            .get(self.with_ns(containerd_client::services::v1::GetRequest {
                container_id: container_id.to_string(),
                exec_id: String::new(),
            })?)
            .await;

        match resp {
            Err(s) if s.code() == containerd_client::tonic::Code::NotFound => {
                Ok(TaskStatus::Stopped)
            }
            Err(s) => Err(KatanaRuntimeError::ContainerdApi(s.to_string())),
            Ok(r) => {
                // containerd status: UNKNOWN=0, CREATED=1, RUNNING=2, STOPPED=3, PAUSED=4
                let Some(process) = r.into_inner().process else {
                    return Ok(TaskStatus::Unknown);
                };
                Ok(match process.status {
                    2 => TaskStatus::Running { pid: process.pid },
                    3 => TaskStatus::Stopped,
                    1 => TaskStatus::Created,
                    _ => TaskStatus::Unknown,
                })
            }
        }
    }

    /// Stop a running task and remove its record. A missing task is already stopped.
    pub async fn stop_task(&self, container_id: &str) -> Result<()> {
        if self.task_status(container_id).await? == TaskStatus::Created {
            return self.delete_task(container_id).await;
        }
        for (signal, grace) in [(15, Duration::from_secs(3)), (9, Duration::from_secs(1))] {
            if self.task_status(container_id).await? == TaskStatus::Stopped {
                return self.delete_task(container_id).await;
            }
            if let Err(error) = self.kill_task(container_id, signal).await {
                if self.task_status(container_id).await? == TaskStatus::Stopped {
                    return self.delete_task(container_id).await;
                }
                return Err(error);
            }
            let deadline = Instant::now() + grace;
            while Instant::now() < deadline {
                if self.task_status(container_id).await? == TaskStatus::Stopped {
                    return self.delete_task(container_id).await;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        if self.task_status(container_id).await? != TaskStatus::Stopped {
            return Err(KatanaRuntimeError::VmStop {
                vm_id: container_id.to_string(),
                reason: "task still present after SIGKILL".into(),
            });
        }
        self.delete_task(container_id).await
    }

    async fn kill_task(&self, container_id: &str, signal: u32) -> Result<()> {
        let mut client = TasksClient::new(self.channel.clone());
        client
            .kill(self.with_ns(KillRequest {
                container_id: container_id.to_string(),
                exec_id: String::new(),
                signal,
                all: true,
            })?)
            .await
            .map(|_| ())
            .or_else(ignore_not_found)
    }

    /// Delete the task record.
    async fn delete_task(&self, container_id: &str) -> Result<()> {
        let mut client = TasksClient::new(self.channel.clone());
        client
            .delete(self.with_ns(DeleteTaskRequest {
                container_id: container_id.to_string(),
            })?)
            .await
            .map(|_| ())
            .or_else(ignore_not_found)
    }

    /// Remove the writable snapshot.
    pub async fn remove_snapshot(&self, key: &str) -> Result<()> {
        let mut client = SnapshotsClient::new(self.channel.clone());
        client
            .remove(self.with_ns(RemoveSnapshotRequest {
                snapshotter: SNAPSHOTTER.to_string(),
                key: key.to_string(),
            })?)
            .await
            .map(|_| ())
            .or_else(ignore_not_found)
    }

    /// Delete the container record.
    pub async fn delete_container(&self, id: &str) -> Result<()> {
        let mut client = ContainersClient::new(self.channel.clone());
        client
            .delete(self.with_ns(DeleteContainerRequest { id: id.to_string() })?)
            .await
            .map(|_| ())
            .or_else(ignore_not_found)
    }
}

fn ignore_not_found(status: Status) -> Result<()> {
    if status.code() == Code::NotFound {
        Ok(())
    } else {
        Err(KatanaRuntimeError::ContainerdApi(status.to_string()))
    }
}

fn normalize_socket_path(socket_addr: &str) -> String {
    socket_addr
        .strip_prefix("unix://")
        .unwrap_or(socket_addr)
        .to_string()
}

/// Compute the overlayfs chain ID for a set of DiffIDs.
///
/// Algorithm from OCI spec:
/// - Single layer: chainID = diffID
/// - Multiple layers: chainID(n) = sha256("sha256:<chainID(n-1)> sha256:<diffID(n)>")
fn compute_chain_id(diff_ids: &[String]) -> String {
    assert!(!diff_ids.is_empty());

    let mut chain = diff_ids[0].clone();
    for diff_id in &diff_ids[1..] {
        let input = format!("{chain} {diff_id}");
        let hash = Sha256::digest(input.as_bytes());
        chain = format!("sha256:{}", hex::encode(hash));
    }
    chain
}

/// Build the OCI runtime spec for a kata/Dragonball workload.
pub fn build_oci_spec(vm: &MicroVm) -> Result<serde_json::Value> {
    use nix::sys::stat::stat as nix_stat;
    use std::os::unix::fs::FileTypeExt;

    let memory_limit = (vm.memory_mb_max as i64) * 1024 * 1024;
    let cpu_quota = (vm.vcpus as i64) * 100_000;
    let cpu_shares = vm.tier.cpu_weight() as u64;
    let capabilities = if vm.ports.iter().any(|port| port.guest < 1024) {
        &["CAP_NET_BIND_SERVICE"][..]
    } else {
        &[][..]
    };

    let args: Vec<String> = if vm.command.is_empty() {
        vec!["/bin/sh".to_string()]
    } else {
        vm.command.clone()
    };
    let mut env: Vec<String> = vm
        .env
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    if !vm.env.iter().any(|(key, _)| key == "PATH") {
        env.push("PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into());
    }

    // Build base mounts list.
    let mut mounts: Vec<serde_json::Value> = vec![
        serde_json::json!({ "destination": "/proc",  "type": "proc",    "source": "proc" }),
        serde_json::json!({ "destination": "/sys",   "type": "sysfs",   "source": "sysfs",
          "options": ["nosuid","noexec","nodev","ro"] }),
        serde_json::json!({ "destination": "/dev",   "type": "tmpfs",   "source": "tmpfs",
          "options": ["nosuid","strictatime","mode=755","size=65536k"] }),
    ];

    // Block device entries.
    let mut linux_devices: Vec<serde_json::Value> = Vec::new();
    let mut cgroup_devices: Vec<serde_json::Value> = Vec::new();

    for (i, bd) in vm.block_devices.iter().enumerate() {
        let metadata = std::fs::metadata(&bd.path).map_err(|e| {
            KatanaRuntimeError::BlockDeviceSetup(format!("metadata {}: {e}", bd.path.display()))
        })?;
        let dest = if bd.guest_path.as_os_str().is_empty() {
            format!("/dev/katana-volume-{i}")
        } else {
            bd.guest_path.to_string_lossy().into_owned()
        };

        if !dest.starts_with('/') {
            return Err(KatanaRuntimeError::BlockDeviceSetup(format!(
                "volume {} guest path must be absolute: {dest}",
                bd.serial
            )));
        }

        let mut options = vec!["rbind", "nosuid", "noexec"];
        options.push(if bd.read_only { "ro" } else { "rw" });

        mounts.push(serde_json::json!({
            "destination": dest,
            "type": "bind",
            "source": bd.path.to_string_lossy(),
            "options": options
        }));

        if !metadata.file_type().is_block_device() {
            return Err(KatanaRuntimeError::BlockDeviceSetup(format!(
                "volume {} must be exposed as a host block device before Kata attach: {}",
                bd.serial,
                bd.path.display()
            )));
        }

        // Host loop/dm devices are declared as OCI block devices. The kata shim
        // consumes these entries and hot-plugs them into the guest as virtio
        // disks at the requested /dev/vd* path.
        let stat = nix_stat(&bd.path).map_err(|e| {
            KatanaRuntimeError::BlockDeviceSetup(format!("stat {}: {e}", bd.path.display()))
        })?;

        let major = nix::sys::stat::major(stat.st_rdev);
        let minor = nix::sys::stat::minor(stat.st_rdev);
        let access = if bd.read_only { "r" } else { "rwm" };

        // linux.devices entry.
        linux_devices.push(serde_json::json!({
            "path": dest,
            "type": "b",
            "major": major,
            "minor": minor,
            "fileMode": if bd.read_only { 0o440u32 } else { 0o660u32 },
            "uid": 0,
            "gid": 0
        }));

        // cgroup devices allowlist entry.
        cgroup_devices.push(serde_json::json!({
            "allow": true,
            "type": "b",
            "major": major,
            "minor": minor,
            "access": access
        }));
    }

    // OCI cgroupsPath is relative to the cgroup v2 mount. This resolves to the
    // same hierarchy created by MicroVm::setup_cgroup(), so the in-process
    // Dragonball VMM and its sandbox remain under Katana's workload budget.
    let cgroups_path = vm
        .cgroup_path
        .strip_prefix("/sys/fs/cgroup")
        .unwrap_or(&vm.cgroup_path)
        .to_string_lossy();

    // The active Kata TOML supplies the verity parameters for the packaged
    // guest image. Persistent runtime.yaml can come from an older slot.
    Ok(serde_json::json!({
        "ociVersion": "1.0.2-dev",
        "process": {
            "terminal": false,
            "user": { "uid": 0, "gid": 0 },
            "args": args,
            "env": env,
            // Kata's agent requires an explicit capability policy to start a process.
            "capabilities": {
                "bounding": capabilities, "effective": capabilities, "permitted": capabilities,
                "inheritable": [], "ambient": []
            },
            "cwd": "/"
        },
        "root": { "path": "rootfs", "readonly": false },
        "mounts": mounts,
        "linux": {
            "cgroupsPath": cgroups_path,
            "namespaces": [
                { "type": "pid" },
                { "type": "network", "path": vm.netns_path.to_string_lossy() },
                { "type": "ipc" },
                { "type": "uts" },
                { "type": "mount" }
            ],
            "resources": {
                "cpu": { "shares": cpu_shares, "quota": cpu_quota, "period": 100000u64 },
                "memory": { "limit": memory_limit },
                "devices": cgroup_devices
            },
            "devices": linux_devices
        },
        "annotations": {
            "io.katacontainers.config.hypervisor.name": "dragonball",
            "io.katacontainers.config.hypervisor.default_vcpus": vm.vcpus.to_string()
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_accepts_missing_containerd_resources_only() {
        assert!(ignore_not_found(Status::not_found("no task")).is_ok());
        assert!(ignore_not_found(Status::permission_denied("cannot delete")).is_err());
    }
}
