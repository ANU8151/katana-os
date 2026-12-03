use super::*;
use crate::containerd::{build_oci_spec, ImageConfig};

fn vm_fixture() -> MicroVm {
    serde_json::from_value(serde_json::json!({
        "id": Uuid::new_v4(),
        "tenant": "tenant",
        "workload_name": "nginx",
        "vcpus": 1,
        "memory_mb_min": 64,
        "memory_mb_max": 128,
        "hugepages": false,
        "balloon": false,
        "tier": "Guaranteed",
        "vsock_cid": 42,
        "image": "docker.io/library/nginx:alpine",
        "command": [],
        "env": [],
        "launch_attempted": false,
        "deleting": false,
        "netns_path": "/run/netns/test",
        "cgroup_path": "/sys/fs/cgroup/katana/tenant/nginx",
        "volume_mounts": []
    }))
    .unwrap()
}

fn image_fixture(process_config: serde_json::Value) -> ImageConfig {
    serde_json::from_value(serde_json::json!({
        "config": process_config,
        "rootfs": { "type": "layers", "diff_ids": ["sha256:layer"] }
    }))
    .unwrap()
}

#[test]
fn oci_process_uses_entrypoint_then_cmd_and_honors_workload_command() {
    let mut vm = vm_fixture();
    let image = image_fixture(serde_json::json!({
        "Entrypoint": ["/docker-entrypoint.sh"],
        "Cmd": ["nginx", "-g", "daemon off;"]
    }));
    let spec = build_oci_spec(&vm, &image).unwrap();
    assert_eq!(
        spec["process"]["args"],
        serde_json::json!(["/docker-entrypoint.sh", "nginx", "-g", "daemon off;"])
    );
    assert_eq!(image.snapshot_parent().unwrap(), "sha256:layer");

    vm.command = vec!["/usr/bin/custom".into(), "--check".into()];
    let spec = build_oci_spec(&vm, &image).unwrap();
    assert_eq!(spec["process"]["args"], serde_json::json!(vm.command));
}

#[test]
fn oci_process_accepts_either_image_command_field_and_requires_an_executable() {
    let vm = vm_fixture();
    for config in [
        serde_json::json!({ "Entrypoint": null, "Cmd": ["nginx"] }),
        serde_json::json!({ "Entrypoint": ["nginx"] }),
    ] {
        let spec = build_oci_spec(&vm, &image_fixture(config)).unwrap();
        assert_eq!(spec["process"]["args"], serde_json::json!(["nginx"]));
    }
    let image = image_fixture(serde_json::json!({ "Entrypoint": [], "Cmd": null }));
    assert!(matches!(
        build_oci_spec(&vm, &image),
        Err(KatanaRuntimeError::InvalidWorkload(_))
    ));
}

#[test]
fn oci_process_grants_default_capabilities_without_published_ports() {
    let spec = build_oci_spec(
        &vm_fixture(),
        &image_fixture(serde_json::json!({ "Cmd": ["nginx"] })),
    )
    .unwrap();
    let capabilities = &spec["process"]["capabilities"];
    let expected = serde_json::json!([
        "CAP_CHOWN",
        "CAP_DAC_OVERRIDE",
        "CAP_FSETID",
        "CAP_FOWNER",
        "CAP_SETGID",
        "CAP_SETUID",
        "CAP_NET_BIND_SERVICE",
        "CAP_KILL"
    ]);
    for set in ["bounding", "effective", "permitted"] {
        assert_eq!(capabilities[set], expected);
    }
    for set in ["ambient", "inheritable"] {
        assert_eq!(capabilities[set], serde_json::json!([]));
    }
}

#[test]
fn oci_spec_mounts_posix_shared_memory_by_default() {
    let vm = vm_fixture();
    let image = image_fixture(serde_json::json!({ "Cmd": ["nginx"] }));
    let spec =
        crate::containerd::build_oci_spec_with_block_probe(&vm, &image, |_| Ok(true)).unwrap();
    let mounts = spec["mounts"].as_array().unwrap();

    assert_eq!(mounts.len(), 4);
    assert_eq!(mounts[2]["destination"], "/dev");
    assert_eq!(
        mounts[3],
        serde_json::json!({
            "destination": "/dev/shm",
            "type": "tmpfs",
            "source": "shm",
            "options": ["nosuid", "noexec", "nodev", "mode=1777", "size=65536k"]
        })
    );
}

#[test]
fn oci_storage_mounts_hotplug_raw_and_formatted_volumes_without_linux_devices() {
    let mut vm = vm_fixture();
    vm.block_devices = [
        ("/dev/mapper/raw", "/dev/vdb", true),
        ("/dev/mapper/data", "/data", false),
    ]
    .map(|(path, destination, read_only)| BlockDevice {
        path: path.into(),
        guest_path: destination.into(),
        read_only,
        serial: destination.into(),
    })
    .to_vec();
    let image = image_fixture(serde_json::json!({ "Cmd": ["nginx"] }));
    let spec =
        crate::containerd::build_oci_spec_with_block_probe(&vm, &image, |_| Ok(true)).unwrap();
    assert_eq!(spec["linux"]["devices"], serde_json::json!([]));
    assert_eq!(spec["linux"]["resources"]["devices"], serde_json::json!([]));
    let mounts = spec["mounts"].as_array().unwrap();
    assert_eq!(
        &mounts[4..],
        &[
            serde_json::json!({
                "destination": "/dev/vdb", "type": "bind", "source": "/dev/mapper/raw",
                "options": ["bind", "nosuid", "noexec", "ro"]
            }),
            serde_json::json!({
                "destination": "/data", "type": "bind", "source": "/dev/mapper/data",
                "options": ["bind", "nosuid", "noexec", "rw"]
            }),
        ]
    );

    vm.block_devices[1].guest_path = "/dev//vdb".into();
    assert!(crate::containerd::build_oci_spec_with_block_probe(&vm, &image, |_| Ok(true)).is_err());
    assert!(
        crate::containerd::build_oci_spec_with_block_probe(&vm, &image, |_| Ok(false)).is_err()
    );
}

#[derive(Clone)]
struct ContainerdFixture<const N: u8> {
    calls: Arc<std::sync::Mutex<Vec<String>>>,
    get_error: containerd_client::tonic::Code,
}

impl<const N: u8> containerd_client::tonic::server::NamedService for ContainerdFixture<N> {
    const NAME: &'static str = match N {
        0 => "containerd.services.tasks.v1.Tasks",
        1 => "containerd.services.containers.v1.Containers",
        _ => "containerd.services.snapshots.v1.Snapshots",
    };
}

impl<const N: u8, B>
    containerd_client::tonic::codegen::Service<containerd_client::tonic::codegen::http::Request<B>>
    for ContainerdFixture<N>
{
    type Response =
        containerd_client::tonic::codegen::http::Response<containerd_client::tonic::body::BoxBody>;
    type Error = std::convert::Infallible;
    type Future = std::future::Ready<std::result::Result<Self::Response, Self::Error>>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(
        &mut self,
        request: containerd_client::tonic::codegen::http::Request<B>,
    ) -> Self::Future {
        use containerd_client::tonic::Status;
        let path = request.uri().path();
        assert_eq!(request.headers()["containerd-namespace"], "katana");
        self.calls.lock().unwrap().push(path.to_owned());
        let status = if path.ends_with("/Get") {
            Status::new(
                self.get_error,
                "ttrpc: shim get state context deadline exceeded",
            )
        } else {
            Status::not_found("already removed after shim disconnected")
        };
        std::future::ready(Ok(status.to_http()))
    }
}

#[tokio::test]
async fn reconcile_finalizes_persisted_deletion_after_shim_failure() {
    use containerd_client::tonic::{transport::Server, Code};
    use tokio_stream::wrappers::UnixListenerStream;

    for get_error in [Code::DeadlineExceeded, Code::Unknown, Code::NotFound] {
        let temp = tempfile::tempdir().unwrap();
        let socket = temp.path().join("containerd.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = tokio::spawn(
            Server::builder()
                .add_service(ContainerdFixture::<0> {
                    calls: calls.clone(),
                    get_error,
                })
                .add_service(ContainerdFixture::<1> {
                    calls: calls.clone(),
                    get_error,
                })
                .add_service(ContainerdFixture::<2> {
                    calls: calls.clone(),
                    get_error,
                })
                .serve_with_incoming(UnixListenerStream::new(listener)),
        );
        let client = ContainerdClient::connect(socket.to_str().unwrap(), "katana")
            .await
            .unwrap();
        let storage = Arc::new(
            StorageManager::new(katana_storage::StorageConfig {
                tenant_data_dir: temp.path().join("volumes"),
                virtiofsd_socket_dir: temp.path().join("sockets"),
                state_file: temp.path().join("storage.json"),
                ..Default::default()
            })
            .await
            .unwrap(),
        );
        let mut vm = vm_fixture();
        vm.deleting = true;
        vm.launch_attempted = true;
        vm.cgroup_path = temp.path().join("gone-cgroup");
        let state_dir = temp.path().join("workloads");
        fs::create_dir(&state_dir).unwrap();
        let record = state_dir.join(format!("{}.json", vm.id));
        serde_json::to_writer(fs::File::create(&record).unwrap(), &vm).unwrap();
        let runtime = RuntimeManager::load(
            DragonballConfig::default(),
            state_dir,
            storage,
            Arc::new(RwLock::new(VirtMode::HardwareAccelerated)),
            Some(Arc::new(client)),
        )
        .unwrap();
        assert_eq!(
            runtime.get_workload(&vm.id).await.unwrap().state,
            "Stopping"
        );
        tokio::time::timeout(Duration::from_secs(3), runtime.reconcile_workload(&vm.id))
            .await
            .unwrap()
            .unwrap();
        assert!(!record.exists());
        assert!(runtime.list_workloads(None).await.is_empty());
        assert_eq!(
            *calls.lock().unwrap(),
            [
                "/containerd.services.tasks.v1.Tasks/Get",
                "/containerd.services.tasks.v1.Tasks/Delete",
                "/containerd.services.containers.v1.Containers/Delete",
                "/containerd.services.snapshots.v1.Snapshots/Remove",
            ]
        );
        server.abort();
    }
}

#[tokio::test]
async fn queued_workload_survives_api_restart_and_deletes_without_containerd() {
    let temp = tempfile::tempdir().unwrap();
    let state_dir = temp.path().join("workloads");
    let storage = Arc::new(
        StorageManager::new(katana_storage::StorageConfig {
            tenant_data_dir: temp.path().join("volumes"),
            virtiofsd_socket_dir: temp.path().join("sockets"),
            state_file: temp.path().join("storage.json"),
            ..Default::default()
        })
        .await
        .unwrap(),
    );
    let open_runtime = || {
        RuntimeManager::load(
            DragonballConfig::default(),
            state_dir.clone(),
            Arc::clone(&storage),
            Arc::new(RwLock::new(VirtMode::HardwareAccelerated)),
            None,
        )
        .unwrap()
    };
    let runtime = open_runtime();
    let tenant = TenantRecord {
        id: Uuid::new_v4(),
        name: "tenant".into(),
        subnet: "10.42.0.0/24".parse().unwrap(),
        vni: 42,
        netns_name: "test".into(),
        ca_fingerprint: String::new(),
        created_at: Default::default(),
        health: katana_tenant::store::TenantHealth::Healthy,
        max_vcpus: 0,
        max_memory_mb: 0,
        max_storage_gib: 0,
    };
    let request = CreateWorkloadRequest {
        name: "demo".into(),
        tenant: "tenant".into(),
        image: "docker.io/library/busybox:latest".into(),
        ..Default::default()
    };
    let id = runtime
        .create_workload(request.clone(), &tenant, vec![])
        .await
        .unwrap();
    let record = state_dir.join(format!("{id}.json"));
    assert!(record.is_file());
    drop(runtime);

    let runtime = open_runtime();
    let summary = runtime.get_workload(&id).await.unwrap();
    assert_eq!(summary.state, "Pending");
    assert_eq!(summary.image, request.image);
    assert!(matches!(
        runtime.create_workload(request, &tenant, vec![]).await,
        Err(KatanaRuntimeError::WorkloadExists { .. })
    ));

    // A failed image pull also leaves a record but no containerd task.
    runtime.workload(&id).await.unwrap().vm.lock().await.state =
        VmState::Failed("image pull failed".into());
    runtime.delete_workload(&id).await.unwrap();
    assert!(!record.exists());
    assert!(runtime.list_workloads(None).await.is_empty());
}

#[test]
fn nested_config_patches_dragonball_and_removes_obsolete_block_device_option() {
    let content = r#"[hypervisor.dragonball]
disable_nesting_checks = false
disable_block_device_use = false
enable_iommu = true

[runtime]
enable_debug = false
"#;
    let patched = nested_kata_config(content).unwrap();
    let (hypervisor, runtime) = patched.split_once("[runtime]").unwrap();
    assert!(hypervisor.contains("disable_nesting_checks = true"));
    assert!(!hypervisor.contains("enable_iommu"));
    assert!(!patched.contains("disable_block_device_use"));
    assert_eq!(runtime.trim(), "enable_debug = false");
}
