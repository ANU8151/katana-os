//! Containerd gRPC client for managing Kata/Dragonball microVM workloads.
//!
//! Uses containerd's low-level API (images, content, snapshots, containers, tasks)
//! to run OCI containers with the `io.containerd.kata.v2` runtime.

use std::collections::HashMap;
use std::io;

mod exec;
pub(crate) mod output;
pub use exec::TaskExec;
use std::path::Path;
use std::time::{Duration, Instant};

use containerd_client::services::v1::snapshots::{
    snapshots_client::SnapshotsClient, MountsRequest, PrepareSnapshotRequest, RemoveSnapshotRequest,
};
use containerd_client::services::v1::{
    container, containers_client::ContainersClient, content_client::ContentClient,
    images_client::ImagesClient, tasks_client::TasksClient, CloseIoRequest, Container,
    CreateContainerRequest, CreateTaskRequest, DeleteContainerRequest, DeleteTaskRequest,
    GetImageRequest, InfoRequest as ContentInfoRequest, KillRequest, ReadContentRequest,
    StartRequest,
};
use containerd_client::tonic::transport::Channel;
use containerd_client::tonic::{Code, Request, Status};
use containerd_client::types::Mount;
use oci_spec::runtime::{Capabilities, Capability, LinuxCapabilities, User};
use prost_types::Any;
use serde::Deserialize;
use sha2::{Digest as Sha2Digest, Sha256};
use tracing::{info, warn};
use uuid::Uuid;

use crate::error::{KatanaRuntimeError, Result};
use crate::identity::normalize_capability;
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
const SHIM_STATE_DIR: &str = "/run/containerd/io.containerd.runtime.v2.task";
const KATA_SHIM_BINARY: &str = "/usr/bin/containerd-shim-kata-v2";
const DEFAULT_CAPABILITIES: &[Capability] = &[
    Capability::Chown,
    Capability::DacOverride,
    Capability::Fsetid,
    Capability::Fowner,
    Capability::Setgid,
    Capability::Setuid,
    Capability::NetBindService,
    Capability::Kill,
];

#[derive(Deserialize)]
pub(crate) struct ImageConfig {
    rootfs: ImageRootfs,
    config: Option<ImageProcessConfig>,
}

#[derive(Deserialize)]
struct ImageRootfs {
    diff_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ImageProcessConfig {
    entrypoint: Option<Vec<String>>,
    cmd: Option<Vec<String>>,
    env: Option<Vec<String>>,
    user: Option<String>,
    working_dir: Option<String>,
}

impl ImageConfig {
    pub(crate) fn snapshot_parent(&self) -> Result<String> {
        let Some((first, remaining)) = self.rootfs.diff_ids.split_first() else {
            return Err(KatanaRuntimeError::ContainerdApi(
                "image has no layers".into(),
            ));
        };
        Ok(compute_chain_id(first, remaining))
    }

    pub(crate) fn user<'a>(&'a self, workload_user: &'a str) -> &'a str {
        if workload_user.is_empty() {
            self.config
                .as_ref()
                .and_then(|config| config.user.as_deref())
                .unwrap_or_default()
        } else {
            workload_user
        }
    }

    pub(crate) fn working_dir(&self) -> Result<&str> {
        let cwd = self
            .config
            .as_ref()
            .and_then(|config| config.working_dir.as_deref())
            .filter(|dir| !dir.is_empty())
            .unwrap_or("/");
        if !Path::new(cwd).is_absolute() || cwd.contains('\0') {
            return Err(KatanaRuntimeError::InvalidWorkload(format!(
                "invalid OCI image WorkingDir {cwd:?}"
            )));
        }
        Ok(cwd)
    }

    fn process_env(&self, vm: &MicroVm) -> Vec<String> {
        let mut env = std::collections::BTreeMap::new();
        if let Some(image_env) = self.config.as_ref().and_then(|config| config.env.as_ref()) {
            env.extend(image_env.iter().filter_map(|entry| entry.split_once('=')));
        }
        env.extend(
            vm.env
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        );
        env.entry("PATH")
            .or_insert("/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
        env.into_iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect()
    }

    fn process_args(&self, vm: &MicroVm) -> Result<Vec<String>> {
        let mut args = vm.command.clone();
        if args.is_empty() {
            if let Some(config) = &self.config {
                args.extend(config.entrypoint.iter().flatten().cloned());
                if vm.args.is_empty() {
                    args.extend(config.cmd.iter().flatten().cloned());
                }
            }
        }
        args.extend_from_slice(&vm.args);
        if args.first().is_none_or(String::is_empty) {
            return Err(KatanaRuntimeError::InvalidWorkload(format!(
                "image {} has no executable in Entrypoint or Cmd; specify a workload command",
                vm.image
            )));
        }
        Ok(args)
    }
}

// Give the shim time to respond while a guest is still completing startup.
const TASK_STATE_TIMEOUT: Duration = Duration::from_secs(60);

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

    /// Read the config for the same image manifest used to unpack the snapshot.
    pub(crate) async fn image_config(&self, image_ref: &str) -> Result<ImageConfig> {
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
        let mut manifest: serde_json::Value = serde_json::from_slice(&top_bytes)
            .map_err(|e| KatanaRuntimeError::ContainerdApi(format!("manifest parse: {e}")))?;

        // 3. Resolve manifest list → platform-specific manifest if needed.
        //    OCI image index has "manifests" array; Docker manifest list has same structure.
        if let Some(manifests) = manifest["manifests"].as_array() {
            // Multi-arch index: pick linux/amd64.
            let platform_digest = manifests
                .iter()
                .find_map(|m| {
                    let os = m["platform"]["os"].as_str().unwrap_or("");
                    let arch = m["platform"]["architecture"].as_str().unwrap_or("");
                    if os == "linux" && arch == "amd64" {
                        m["digest"].as_str()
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
            let manifest_bytes = self.read_content(platform_digest).await?;
            manifest = serde_json::from_slice(&manifest_bytes)
                .map_err(|e| KatanaRuntimeError::ContainerdApi(format!("manifest parse: {e}")))?;
        }

        // 4. Find config digest and read image config.
        let config_digest = manifest["config"]["digest"].as_str().ok_or_else(|| {
            KatanaRuntimeError::ContainerdApi("manifest has no config digest".into())
        })?;

        let config_bytes = self.read_content(config_digest).await?;
        serde_json::from_slice(&config_bytes)
            .map_err(|e| KatanaRuntimeError::ContainerdApi(format!("config parse: {e}")))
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
    pub async fn prepare_snapshot(&self, container_id: &str, parent: String) -> Result<Vec<Mount>> {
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
    pub(crate) async fn create_task(
        &self,
        container_id: &str,
        rootfs: Vec<Mount>,
        stdin: Option<&StdinFifo>,
        output: &output::TaskOutput,
    ) -> Result<u32> {
        let mut client = TasksClient::new(self.channel.clone());
        let resp = client
            .create(self.with_ns(create_task_request(container_id, rootfs, stdin, output))?)
            .await
            .map_err(|status| {
                KatanaRuntimeError::ContainerdApi(format!("create task {container_id}: {status}"))
            })?;

        let pid = resp.into_inner().pid;
        info!(container_id, pid, "containerd task created");
        Ok(pid)
    }

    /// Start a non-interactive task process and deliver EOF to its stdin.
    pub(crate) async fn start_process(
        &self,
        container_id: &str,
        exec_id: &str,
        stdin: Option<StdinFifo>,
    ) -> std::result::Result<(), Status> {
        let mut client = TasksClient::new(self.channel.clone());
        client
            .start(
                self.with_ns(StartRequest {
                    container_id: container_id.into(),
                    exec_id: exec_id.into(),
                })
                .map_err(|error| Status::internal(error.to_string()))?,
            )
            .await?;
        drop(stdin);
        self.close_stdin(container_id, exec_id).await
    }

    pub(crate) async fn close_stdin(
        &self,
        container_id: &str,
        exec_id: &str,
    ) -> std::result::Result<(), Status> {
        let mut request = self
            .with_ns(close_stdin_request(container_id, exec_id))
            .map_err(|error| Status::internal(error.to_string()))?;
        request.set_timeout(Duration::from_secs(5));
        match TasksClient::new(self.channel.clone())
            .close_io(request)
            .await
        {
            Ok(_) => Ok(()),
            Err(status) if status.code() == Code::NotFound => Ok(()),
            Err(status) => Err(status),
        }
    }

    /// Query current task status.
    pub async fn task_status(&self, container_id: &str) -> Result<TaskStatus> {
        Ok(self
            .get_task_status(container_id, TASK_STATE_TIMEOUT)
            .await?
            .unwrap_or(TaskStatus::Stopped))
    }

    async fn get_task_status(
        &self,
        container_id: &str,
        timeout: Duration,
    ) -> Result<Option<TaskStatus>> {
        let mut client = TasksClient::new(self.channel.clone());
        let mut request = self.with_ns(containerd_client::services::v1::GetRequest {
            container_id: container_id.to_string(),
            exec_id: String::new(),
        })?;
        request.set_timeout(timeout);

        match client.get(request).await {
            Err(s) if s.code() == Code::NotFound => Ok(None),
            Err(s)
                if matches!(s.code(), Code::DeadlineExceeded | Code::Unavailable)
                    && timeout == TASK_STATE_TIMEOUT =>
            {
                tracing::debug!(container_id, error = %s, "containerd task state temporarily unavailable");
                Ok(Some(TaskStatus::Unknown))
            }
            Err(s) => Err(KatanaRuntimeError::ContainerdApi(s.to_string())),
            Ok(r) => {
                // containerd status: UNKNOWN=0, CREATED=1, RUNNING=2, STOPPED=3, PAUSED=4
                let Some(process) = r.into_inner().process else {
                    return Ok(Some(TaskStatus::Unknown));
                };
                Ok(Some(match process.status {
                    2 => TaskStatus::Running { pid: process.pid },
                    3 => TaskStatus::Stopped,
                    1 => TaskStatus::Created,
                    _ => TaskStatus::Unknown,
                }))
            }
        }
    }

    /// Stop a running task and delete its record. A vanished task may still have a live shim.
    pub(crate) async fn stop_task(
        &self,
        container_id: &str,
        host_grace: Option<Duration>,
    ) -> Result<bool> {
        let mut status = match self
            .get_task_status(container_id, Duration::from_secs(3))
            .await
        {
            Ok(status) => status,
            Err(error) if host_grace.is_some() => {
                warn!(container_id, %error, "task status unavailable at shutdown; attempting SIGTERM");
                Some(TaskStatus::Unknown)
            }
            Err(error) => return Err(error),
        };
        for (signal, grace) in [
            (15, host_grace.unwrap_or(Duration::from_secs(3))),
            (9, Duration::from_secs(1)),
        ] {
            match status {
                None => return Ok(false),
                Some(TaskStatus::Created | TaskStatus::Stopped) => {
                    return self.delete_task(container_id).await;
                }
                _ => {
                    info!(container_id, signal, "signaling workload task");
                    if let Err(error) = self.kill_task(container_id, signal).await {
                        if host_grace.is_none() {
                            return Err(error);
                        }
                        warn!(container_id, signal, %error, "task signal not acknowledged");
                    }
                }
            }
            let deadline = Instant::now() + grace;
            while Instant::now() < deadline {
                status = match self
                    .get_task_status(
                        container_id,
                        deadline
                            .saturating_duration_since(Instant::now())
                            .min(Duration::from_secs(3)),
                    )
                    .await
                {
                    Ok(status) => status,
                    Err(error) if host_grace.is_some() => {
                        tracing::debug!(container_id, %error, "waiting for task to stop");
                        Some(TaskStatus::Unknown)
                    }
                    Err(error) => return Err(error),
                };
                match status {
                    None => return Ok(false),
                    Some(TaskStatus::Stopped) => return self.delete_task(container_id).await,
                    _ => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        }
        Err(KatanaRuntimeError::VmStop {
            vm_id: container_id.to_string(),
            reason: "task still present after SIGKILL".into(),
        })
    }

    async fn kill_task(&self, container_id: &str, signal: u32) -> Result<()> {
        let mut client = TasksClient::new(self.channel.clone());
        let mut request = self.with_ns(KillRequest {
            container_id: container_id.to_string(),
            exec_id: String::new(),
            signal,
            // Allow the container's init process to coordinate the clean exit.
            // A forced stop must terminate the entire container.
            all: signal == 9,
        })?;
        request.set_timeout(Duration::from_secs(5));
        client
            .kill(request)
            .await
            .map(|_| ())
            .map_err(|status| KatanaRuntimeError::ContainerdApi(status.to_string()))
    }

    /// Delete the task record.
    async fn delete_task(&self, container_id: &str) -> Result<bool> {
        let mut client = TasksClient::new(self.channel.clone());
        let mut request = self.with_ns(DeleteTaskRequest {
            container_id: container_id.to_string(),
        })?;
        request.set_timeout(Duration::from_secs(5));
        match client.delete(request).await {
            Ok(_) => Ok(true),
            Err(status) if status.code() == Code::NotFound => Ok(false),
            Err(status) => Err(KatanaRuntimeError::ContainerdApi(status.to_string())),
        }
    }

    pub(crate) fn kill_kata_shim(&self, id: Uuid) -> Result<()> {
        let bundle = Path::new(SHIM_STATE_DIR)
            .join(&self.namespace)
            .join(id.to_string());
        match kill_kata_shim(
            &bundle,
            &self.namespace,
            &id.to_string(),
            Path::new(KATA_SHIM_BINARY),
        ) {
            Ok(true) => {
                info!(vm_id = %id, "sent SIGKILL to Kata shim");
                Ok(())
            }
            Ok(false) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(KatanaRuntimeError::VmStop {
                vm_id: id.to_string(),
                reason: format!("terminate Kata shim: {error}"),
            }),
        }
    }

    /// After host-side SIGKILL, allow containerd time to handle the shim disconnect.
    pub(crate) async fn delete_disconnected_task(&self, id: &str) -> Result<()> {
        loop {
            match self.delete_task(id).await {
                Ok(_) => return Ok(()),
                Err(error) => {
                    tracing::debug!(vm_id = id, %error, "waiting for containerd to release task");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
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

/// Kata's passfd transport polls stdin, and its agent creates a guest pipe
/// even if the request omits stdin. Use a pollable FIFO and close both our
/// writer and the shim's keeper once the container or exec has started.
pub(crate) struct StdinFifo {
    _dir: tempfile::TempDir,
    path: String,
    _writer: std::fs::File,
}

impl StdinFifo {
    pub(crate) fn for_runtime(runtime: &str) -> Result<Option<Self>> {
        // runc already supplies null stdin for an empty path.
        if runtime != KATA_RUNTIME {
            return Ok(None);
        }
        use std::os::unix::fs::OpenOptionsExt;
        let dir = tempfile::Builder::new().prefix("katana-stdin-").tempdir()?;
        let path = dir.path().join("stdin");
        nix::unistd::mkfifo(
            &path,
            nix::sys::stat::Mode::S_IRUSR | nix::sys::stat::Mode::S_IWUSR,
        )
        .map_err(io::Error::from)?;
        let reader = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(&path)?;
        let writer = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(&path)?;
        drop(reader);
        Ok(Some(Self {
            _dir: dir,
            path: path.to_string_lossy().into_owned(),
            _writer: writer,
        }))
    }
}

fn create_task_request(
    container_id: &str,
    rootfs: Vec<Mount>,
    stdin: Option<&StdinFifo>,
    output: &output::TaskOutput,
) -> CreateTaskRequest {
    CreateTaskRequest {
        container_id: container_id.to_string(),
        rootfs,
        stdin: stdin.map(|io| io.path.clone()).unwrap_or_default(),
        stdout: output.stdout().to_string_lossy().into_owned(),
        stderr: output.stderr().to_string_lossy().into_owned(),
        terminal: false,
        ..Default::default()
    }
}

fn close_stdin_request(container_id: &str, exec_id: &str) -> CloseIoRequest {
    CloseIoRequest {
        container_id: container_id.into(),
        exec_id: exec_id.into(),
        stdin: true,
    }
}

fn kill_kata_shim(bundle: &Path, namespace: &str, id: &str, binary: &Path) -> io::Result<bool> {
    use rustix::process::{pidfd_open, pidfd_send_signal, Pid, PidfdFlags, Signal};

    let pid = std::fs::read_to_string(bundle.join("shim.pid"))?;
    let pid = pid
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|pid| *pid > 0)
        .and_then(Pid::from_raw)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid Kata shim PID"))?;
    // Pin the process before verifying its identity so PID reuse cannot redirect SIGKILL.
    let pidfd = match pidfd_open(pid, PidfdFlags::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::SRCH) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    let proc = Path::new("/proc").join(pid.as_raw_pid().to_string());
    let exe = std::fs::read_link(proc.join("exe"))?;
    let command = std::fs::read(proc.join("cmdline"))?;
    let args: Vec<_> = command.split(|byte| *byte == 0).collect();
    let has_arg =
        |key: &[u8], value: &str| args.windows(2).any(|arg| arg == [key, value.as_bytes()]);
    if exe != binary || !has_arg(b"-id", id) || !has_arg(b"-namespace", namespace) {
        warn!(
            vm_id = id,
            pid = pid.as_raw_pid(),
            "ignoring stale Kata shim PID file"
        );
        return Ok(false);
    }
    match pidfd_send_signal(pidfd, Signal::KILL) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        Err(error) => Err(error.into()),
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
fn compute_chain_id(first: &str, remaining: &[String]) -> String {
    let mut chain = first.to_owned();
    for diff_id in remaining {
        let input = format!("{chain} {diff_id}");
        let hash = Sha256::digest(input.as_bytes());
        chain = format!("sha256:{}", hex::encode(hash));
    }
    chain
}

/// Build the OCI runtime spec for a kata/Dragonball workload.
pub(crate) fn build_oci_spec(
    vm: &MicroVm,
    image_config: &ImageConfig,
    user: &User,
    hosts: &Path,
) -> Result<serde_json::Value> {
    use std::os::unix::fs::FileTypeExt;

    build_oci_spec_with_block_probe(vm, image_config, user, hosts, |path| {
        std::fs::metadata(path).map(|metadata| metadata.file_type().is_block_device())
    })
}

pub(crate) fn build_oci_spec_with_block_probe(
    vm: &MicroVm,
    image_config: &ImageConfig,
    user: &User,
    hosts: &Path,
    is_block_device: impl Fn(&Path) -> io::Result<bool>,
) -> Result<serde_json::Value> {
    let memory_limit = (vm.memory_mb_max as i64) * 1024 * 1024;
    let cpu_quota = (vm.vcpus as i64) * 100_000;
    let cpu_shares = vm.tier.cpu_weight() as u64;
    let args = image_config.process_args(vm)?;
    let env = image_config.process_env(vm);
    let mut caps: Capabilities = DEFAULT_CAPABILITIES.iter().copied().collect();
    let mut added = Capabilities::new();
    for cap in &vm.capabilities.add {
        let cap = normalize_capability(cap)?;
        caps.insert(cap);
        added.insert(cap);
    }
    for cap in &vm.capabilities.drop {
        let cap = normalize_capability(cap)?;
        caps.remove(&cap);
        added.remove(&cap);
    }
    let mut capabilities = LinuxCapabilities::default();
    capabilities.set_bounding(Some(caps.clone()));
    capabilities.set_effective(Some(caps.clone()));
    capabilities.set_permitted(Some(caps.clone()));
    capabilities.set_inheritable(Some(added.clone()));
    capabilities.set_ambient(Some(if user.uid() == 0 {
        Capabilities::new()
    } else {
        added
    }));

    let mut devices = Vec::new();
    let mut device_rules = Vec::new();
    if caps.contains(&Capability::NetAdmin) {
        devices.push(serde_json::json!({
            "path": "/dev/net/tun", "type": "c", "major": 10, "minor": 200,
            "fileMode": 0o666, "uid": 0, "gid": 0
        }));
        device_rules.push(serde_json::json!({
            "allow": true, "type": "c", "major": 10, "minor": 200, "access": "rwm"
        }));
    }

    // Build base mounts list.
    let mut mounts: Vec<serde_json::Value> = vec![
        serde_json::json!({ "destination": "/proc",  "type": "proc",    "source": "proc" }),
        serde_json::json!({ "destination": "/sys",   "type": "sysfs",   "source": "sysfs",
          "options": ["nosuid","noexec","nodev","ro"] }),
        serde_json::json!({ "destination": "/dev",   "type": "tmpfs",   "source": "tmpfs",
          "options": ["nosuid","strictatime","mode=755","size=65536k"] }),
        serde_json::json!({ "destination": "/dev/shm", "type": "tmpfs", "source": "shm",
          "options": ["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"] }),
    ];

    for (i, bd) in vm.block_devices.iter().enumerate() {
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
        if mounts.iter().any(|mount| {
            mount["destination"]
                .as_str()
                .is_some_and(|path| Path::new(path) == Path::new(&dest))
        }) {
            return Err(KatanaRuntimeError::BlockDeviceSetup(format!(
                "duplicate mount destination for volume {}: {dest}",
                bd.serial
            )));
        }
        if !is_block_device(&bd.path).map_err(|e| {
            KatanaRuntimeError::BlockDeviceSetup(format!("metadata {}: {e}", bd.path.display()))
        })? {
            return Err(KatanaRuntimeError::BlockDeviceSetup(format!(
                "volume {} must be exposed as a host block device before Kata attach: {}",
                bd.serial,
                bd.path.display()
            )));
        }

        // Kata hotplugs the bind source and creates the guest-side mount.
        // It bind-mounts the raw node under /dev and mounts ext4 elsewhere.
        // An OCI LinuxDevice at the same destination makes the agent mknod
        // over the mount it just created.
        let mut mount_options = vec!["bind", "nosuid", "noexec"];
        if crate::vm::is_filesystem_mount(&bd.guest_path) {
            mount_options.push("relatime");
        }
        mount_options.push(if bd.read_only { "ro" } else { "rw" });
        mounts.push(serde_json::json!({
            "destination": dest,
            "type": "bind",
            "source": bd.path.to_string_lossy(),
            "options": mount_options,
        }));
    }

    if !vm.secrets.is_empty() {
        katana_proto::workload::validate_secret_mounts(&vm.secrets)
            .map_err(KatanaRuntimeError::InvalidWorkload)?;
        let id = crate::runtime::workload_uuid(&vm.id)?;
        for (index, secret) in vm.secrets.iter().enumerate() {
            let dest = secret.destination();
            if mounts
                .iter()
                .any(|mount| mount["destination"].as_str() == Some(&dest))
            {
                return Err(KatanaRuntimeError::InvalidWorkload(format!(
                    "duplicate mount destination: {dest}"
                )));
            }
            mounts.push(serde_json::json!({
                "destination": dest,
                "type": "bind",
                "source": crate::secrets::source(id, index),
                "options": ["bind", "ro", "nosuid", "nodev", "noexec"],
            }));
        }
    }

    // Explicit user mounts take precedence over the generated hosts file.
    if !mounts
        .iter()
        .any(|mount| mount["destination"] == "/etc/hosts")
    {
        mounts.push(serde_json::json!({
            "destination": "/etc/hosts",
            "type": "bind",
            "source": hosts,
            "options": ["bind", "ro", "nosuid", "nodev", "noexec"],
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
            "user": user,
            "args": args,
            "env": env,
            // Kata's agent requires an explicit capability policy to start a process.
            "capabilities": capabilities,
            "cwd": image_config.working_dir()?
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
                "devices": device_rules
            },
            "devices": devices
        },
        "annotations": {
            "io.katacontainers.config.hypervisor.name": "dragonball",
            "io.katacontainers.config.hypervisor.default_vcpus": vm.vcpus.to_string()
        }
    }))
}

#[cfg(test)]
mod tests;
