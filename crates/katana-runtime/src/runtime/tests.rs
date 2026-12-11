use super::*;
use crate::containerd::{build_oci_spec, ImageConfig};
use oci_spec::runtime::User;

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
fn old_records_ignore_the_locally_allocated_cid_and_new_metadata_round_trips() {
    let mut vm = vm_fixture();
    assert_eq!(vm.vsock_cid, None);
    assert_eq!(vm.started_at_unix, None);
    vm.vsock_cid = Some(53);
    vm.started_at_unix = Some(1_765_000_123);
    vm.uses_kata = Some(true);

    let mut reloaded: MicroVm = serde_json::from_value(serde_json::to_value(vm).unwrap()).unwrap();
    assert_eq!(RuntimeManager::summary(&reloaded).vsock_cid, None);
    assert_eq!(reloaded.vsock_cid, Some(53));
    reloaded.state = VmState::Running {
        pid: 100,
        started_at: Instant::now(),
    };
    let summary = RuntimeManager::summary(&reloaded);
    assert_eq!(summary.vsock_cid, Some(53));
    assert_eq!(summary.started_at_unix, Some(1_765_000_123));
}

#[test]
fn oci_process_uses_entrypoint_then_cmd_and_honors_workload_command() {
    let mut vm = vm_fixture();
    let image = image_fixture(serde_json::json!({
        "Entrypoint": ["/docker-entrypoint.sh"],
        "Cmd": ["nginx", "-g", "daemon off;"]
    }));
    let spec = build_oci_spec(&vm, &image, &User::default()).unwrap();
    assert_eq!(
        spec["process"]["args"],
        serde_json::json!(["/docker-entrypoint.sh", "nginx", "-g", "daemon off;"])
    );
    assert_eq!(image.snapshot_parent().unwrap(), "sha256:layer");

    vm.command = vec!["/usr/bin/custom".into(), "--check".into()];
    let spec = build_oci_spec(&vm, &image, &User::default()).unwrap();
    assert_eq!(spec["process"]["args"], serde_json::json!(vm.command));
}

#[test]
fn oci_process_accepts_either_image_command_field_and_requires_an_executable() {
    let vm = vm_fixture();
    for config in [
        serde_json::json!({ "Entrypoint": null, "Cmd": ["nginx"] }),
        serde_json::json!({ "Entrypoint": ["nginx"] }),
    ] {
        let spec = build_oci_spec(&vm, &image_fixture(config), &User::default()).unwrap();
        assert_eq!(spec["process"]["args"], serde_json::json!(["nginx"]));
    }
    let image = image_fixture(serde_json::json!({ "Entrypoint": [], "Cmd": null }));
    assert!(matches!(
        build_oci_spec(&vm, &image, &User::default()),
        Err(KatanaRuntimeError::InvalidWorkload(_))
    ));
}

#[test]
fn oci_process_grants_default_capabilities_without_published_ports() {
    let spec = build_oci_spec(
        &vm_fixture(),
        &image_fixture(serde_json::json!({ "Cmd": ["nginx"] })),
        &User::default(),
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
        let caps = capabilities[set].as_array().unwrap();
        assert_eq!(caps.len(), expected.as_array().unwrap().len());
        assert!(expected
            .as_array()
            .unwrap()
            .iter()
            .all(|cap| caps.contains(cap)));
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
        crate::containerd::build_oci_spec_with_block_probe(&vm, &image, &User::default(), |_| {
            Ok(true)
        })
        .unwrap();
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
        crate::containerd::build_oci_spec_with_block_probe(&vm, &image, &User::default(), |_| {
            Ok(true)
        })
        .unwrap();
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
                "options": ["bind", "nosuid", "noexec", "relatime", "rw"]
            }),
        ]
    );

    vm.block_devices[1].read_only = true;
    let spec =
        crate::containerd::build_oci_spec_with_block_probe(&vm, &image, &User::default(), |_| {
            Ok(true)
        })
        .unwrap();
    assert_eq!(
        spec["mounts"][5]["options"],
        serde_json::json!(["bind", "nosuid", "noexec", "relatime", "ro"])
    );

    vm.block_devices[1].guest_path = "/dev//vdb".into();
    assert!(crate::containerd::build_oci_spec_with_block_probe(
        &vm,
        &image,
        &User::default(),
        |_| Ok(true)
    )
    .is_err());
    assert!(crate::containerd::build_oci_spec_with_block_probe(
        &vm,
        &image,
        &User::default(),
        |_| Ok(false)
    )
    .is_err());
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
            temp.path().join("logs"),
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
    use katana_proto::workload::KataResources;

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
            DragonballConfig {
                default_memory_mb: 128,
                ..Default::default()
            },
            state_dir.clone(),
            temp.path().join("logs"),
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
    let with_memory = |min, max| CreateWorkloadRequest {
        resources: Some(KataResources {
            memory_mb_min: min,
            memory_mb_max: max,
            ..Default::default()
        }),
        ..request.clone()
    };
    let error = runtime
        .create_workload(with_memory(255, 512), &tenant, vec![])
        .await
        .unwrap_err();
    assert!(matches!(error, KatanaRuntimeError::InvalidWorkload(reason)
        if reason.contains("Kata micro-VMs require at least 256 MiB RAM")));
    assert!(fs::read_dir(&state_dir).unwrap().next().is_none());
    assert_eq!(
        runtime
            .validate_workload_and_resolve_memory(&with_memory(256, 512))
            .unwrap(),
        (256, 512)
    );
    assert_eq!(
        runtime
            .validate_workload_and_resolve_memory(&with_memory(0, 512))
            .unwrap(),
        (256, 512)
    );
    assert!(runtime.validate_workload(&with_memory(0, 255)).is_err());

    let id = runtime
        .create_workload(request.clone(), &tenant, vec![])
        .await
        .unwrap();
    let record = state_dir.join(format!("{id}.json"));
    let vm: MicroVm = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert_eq!((vm.memory_mb_min, vm.memory_mb_max), (256, 256));
    let (log, _) = runtime.workload_log(&id).await.unwrap();
    let output = "2026-12-08T16:38:58.231Z stderr before restart\n";
    fs::create_dir_all(log.parent().unwrap()).unwrap();
    fs::write(&log, output).unwrap();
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
    let (reopened_log, deleted) = runtime.workload_log(&id).await.unwrap();
    assert_eq!(reopened_log, log);
    assert_eq!(fs::read_to_string(&log).unwrap(), output);
    runtime.delete_workload(&id).await.unwrap();
    assert!(*deleted.borrow());
    assert!(!log.exists());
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

#[test]
fn oci_process_uses_resolved_identity_image_env_and_requested_capabilities() {
    let mut vm = vm_fixture();
    vm.capabilities.add = vec!["NET_ADMIN".into()];
    vm.capabilities.drop = vec!["KILL".into()];
    vm.env.push(("APP_MODE".into(), "test".into()));
    let image = image_fixture(serde_json::json!({
        "Cmd": ["java"],
        "User": "1000:1000",
        "Env": ["PATH=/opt/java/openjdk/bin:/bin", "JAVA_HOME=/opt/java/openjdk", "APP_MODE=default"]
    }));
    let user = crate::identity::prepare_process_rootfs(
        image.user(&vm.user),
        std::path::Path::new("/"),
        &[],
    )
    .unwrap();
    let spec = build_oci_spec(&vm, &image, &user).unwrap();
    let process = &spec["process"];
    assert_eq!(
        process["user"],
        serde_json::json!({"uid": 1000, "gid": 1000})
    );
    assert_eq!(
        process["env"],
        serde_json::json!([
            "APP_MODE=test",
            "JAVA_HOME=/opt/java/openjdk",
            "PATH=/opt/java/openjdk/bin:/bin"
        ])
    );
    for set in [
        "bounding",
        "effective",
        "permitted",
        "inheritable",
        "ambient",
    ] {
        let caps = process["capabilities"][set].as_array().unwrap();
        assert!(caps.iter().any(|cap| cap == "CAP_NET_ADMIN"));
        assert!(!caps.iter().any(|cap| cap == "CAP_KILL"));
    }
    let devices = &spec["linux"]["devices"];
    assert_eq!(devices[0]["path"], "/dev/net/tun");
    assert_eq!(devices[0]["type"], "c");
    assert_eq!(devices[0]["major"], 10);
    assert_eq!(devices[0]["minor"], 200);

    vm.capabilities.drop.push("CAP_NET_ADMIN".into());
    let spec = build_oci_spec(&vm, &image, &user).unwrap();
    assert_eq!(spec["linux"]["devices"], serde_json::json!([]));
}

#[test]
fn workload_exec_requires_running_state() {
    let mut vm = vm_fixture();
    for (state, label) in [
        (VmState::Pulling, "Pulling"),
        (VmState::Starting, "Creating"),
    ] {
        vm.state = state;
        assert_eq!(
            vm.require_running_for_exec().unwrap_err().to_string(),
            format!("workload 'nginx' is in '{label}' state; wait until 'Running' before executing commands")
        );
    }
    vm.state = VmState::Running {
        pid: 1,
        started_at: Instant::now(),
    };
    assert!(vm.require_running_for_exec().is_ok());
    vm.deleting = true;
    assert!(vm.require_running_for_exec().is_err());
}

#[test]
fn only_writable_filesystem_mounts_receive_the_non_root_identity() {
    let mut device = BlockDevice {
        path: PathBuf::from("/dev/loop0"),
        guest_path: PathBuf::from("/data"),
        serial: "data".into(),
        read_only: false,
    };
    let group_only =
        crate::identity::prepare_process_rootfs("0:1000", std::path::Path::new("/"), &[]).unwrap();
    assert!(device.needs_filesystem_owner(&group_only));
    assert!(!device.needs_filesystem_owner(&User::default()));
    device.read_only = true;
    assert!(!device.needs_filesystem_owner(&group_only));
    device.read_only = false;
    device.guest_path = PathBuf::from("/dev/vdb");
    assert!(!device.needs_filesystem_owner(&group_only));
}

#[test]
fn oci_process_uses_image_working_directory_or_root() {
    for (config, cwd) in [
        (
            serde_json::json!({"Cmd": ["redis-server"], "WorkingDir": "/data"}),
            "/data",
        ),
        (
            serde_json::json!({"Cmd": ["redis-server"], "WorkingDir": ""}),
            "/",
        ),
        (serde_json::json!({"Cmd": ["redis-server"]}), "/"),
    ] {
        let vm = vm_fixture();
        let image = image_fixture(config);
        let spec = build_oci_spec(&vm, &image, &User::default()).unwrap();
        assert_eq!(spec["process"]["cwd"], cwd);
    }
    let image = image_fixture(serde_json::json!({"Cmd": ["redis-server"], "WorkingDir": "data"}));
    assert!(build_oci_spec(&vm_fixture(), &image, &User::default()).is_err());
}

#[test]
fn device_paths_use_raw_mode_and_directories_use_ext4() {
    for path in ["", "/dev/vdb", "/dev/disk/by-id/storage"] {
        assert!(!crate::vm::is_filesystem_mount(Path::new(path)));
    }
    for path in ["/data", "/var/lib/postgresql/data"] {
        assert!(crate::vm::is_filesystem_mount(Path::new(path)));
    }
}

#[test]
fn oci_args_replace_image_cmd_or_append_to_explicit_command() {
    let mut vm = vm_fixture();
    let image = image_fixture(serde_json::json!({"Entrypoint": ["/init"], "Cmd": ["default"]}));
    vm.args = vec!["custom".into()];
    let spec = build_oci_spec(&vm, &image, &User::default()).unwrap();
    assert_eq!(
        spec["process"]["args"],
        serde_json::json!(["/init", "custom"])
    );

    vm.command = vec!["/usr/bin/app".into()];
    let spec = build_oci_spec(&vm, &image, &User::default()).unwrap();
    assert_eq!(
        spec["process"]["args"],
        serde_json::json!(["/usr/bin/app", "custom"])
    );
}

#[test]
fn workload_comparison_detects_changed_launch_fields() {
    use katana_proto::workload::{KataResources, WorkloadCapabilities};
    let mut vm = vm_fixture();
    vm.memory_mb_min = 256;
    vm.memory_mb_max = 512;
    vm.ports = parse_published_ports(&["8000:80".into(), "5353:53/udp".into()]).unwrap();
    vm.volume_mounts = vec![VolumeMount {
        volume_id: "volume-id".into(),
        guest_path: "/data".into(),
        read_only: false,
    }];
    let r = CreateWorkloadRequest {
        image: vm.image.clone(),
        ports: vec!["5353:53/udp".into(), "8000:80/tcp".into()],
        resources: Some(KataResources {
            vcpus: 1,
            ..Default::default()
        }),
        ..Default::default()
    };
    let matches = |request: &CreateWorkloadRequest, mounts: &[VolumeMount], memory| {
        let ports = parse_published_ports(&request.ports).unwrap();
        workload_spec_matches(&vm, request, mounts, &ports, memory, 1)
    };
    assert!(matches(&r, &vm.volume_mounts, (256, 512)));
    for desired in [
        CreateWorkloadRequest {
            image: "postgres:16".into(),
            ..r.clone()
        },
        CreateWorkloadRequest {
            command: vec!["/bin/test".into()],
            ..r.clone()
        },
        CreateWorkloadRequest {
            args: vec!["--flag".into()],
            ..r.clone()
        },
        CreateWorkloadRequest {
            env: [("A".into(), "B".into())].into(),
            ..r.clone()
        },
        CreateWorkloadRequest {
            tier: 1,
            ..r.clone()
        },
        CreateWorkloadRequest {
            ports: vec!["8001:80".into()],
            ..r.clone()
        },
        CreateWorkloadRequest {
            user: "1000".into(),
            ..r.clone()
        },
        CreateWorkloadRequest {
            capabilities: Some(WorkloadCapabilities {
                add: vec!["NET_ADMIN".into()],
                ..Default::default()
            }),
            ..r.clone()
        },
        CreateWorkloadRequest {
            resources: Some(KataResources {
                vcpus: 2,
                ..Default::default()
            }),
            ..r.clone()
        },
    ] {
        assert!(!matches(&desired, &vm.volume_mounts, (256, 512)));
    }
    let mut mounts = vm.volume_mounts.clone();
    mounts[0].read_only = true;
    assert!(!matches(&r, &mounts, (256, 512)));
    assert!(!matches(&r, &vm.volume_mounts, (256, 1024)));
}
