use super::*;
use crate::containerd::ImageConfig;
use oci_spec::runtime::User;

fn build_oci_spec(vm: &MicroVm, image: &ImageConfig, user: &User) -> Result<serde_json::Value> {
    crate::containerd::build_oci_spec(vm, image, user, Path::new("/test/hosts"))
}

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

    vm.network = Some(
        WorkloadNetwork::allocate(42, "10.100.0.0/24".parse().unwrap(), &HashSet::new()).unwrap(),
    );
    let mut reloaded: MicroVm = serde_json::from_value(serde_json::to_value(vm).unwrap()).unwrap();
    assert_eq!(RuntimeManager::summary(&reloaded).vsock_cid, None);
    assert!(RuntimeManager::summary(&reloaded).ip.is_empty());
    assert_eq!(reloaded.vsock_cid, Some(53));
    reloaded.state = VmState::Running {
        pid: 100,
        started_at: Instant::now(),
    };
    let summary = RuntimeManager::summary(&reloaded);
    assert_eq!(summary.ip, "10.100.0.2");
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

async fn runtime_fixture(temp: &tempfile::TempDir) -> impl Fn() -> RuntimeManager + '_ {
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
    move || {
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
    }
}

/// Run inside a disposable Linux guest with /run on tmpfs and a TPM2 resource manager or the debug backend.
#[tokio::test]
#[ignore = "requires root, mount namespace, TPM2 or explicit debug backend"]
async fn secret_mount_nonroot_smoke() {
    use katana_secrets::{
        config::SecretsConfig,
        policy::{PolicyStore, WorkloadPolicy},
        secret::WorkloadSecrets,
        token::{TokenCache, TokenSigner},
        SecretManager,
    };
    use nix::mount::{mount, umount, MsFlags};
    use std::io::Write;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    assert!(rustix::process::geteuid().is_root());
    // The debug backend may only be used with the disposable tmpfs store below.
    assert!(
        katana_secrets::tpm::is_tpm_available()
            || katana_secrets::tpm::SecretSealingBackend::software_enabled()
    );
    nix::sched::unshare(nix::sched::CloneFlags::CLONE_NEWNS).unwrap();
    mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_PRIVATE | MsFlags::MS_REC,
        None::<&str>,
    )
    .unwrap();
    let temp = tempfile::tempdir_in("/run").unwrap();
    assert_eq!(
        nix::sys::statfs::statfs(temp.path())
            .unwrap()
            .filesystem_type(),
        nix::sys::statfs::TMPFS_MAGIC
    );
    let cfg = SecretsConfig {
        secret_store_dir: temp.path().join("sealed"),
        ..Default::default()
    };
    let signer = TokenSigner::load(&temp.path().join("token.key"), &cfg).unwrap();
    let cache = Arc::new(TokenCache::new(Arc::new(signer)));
    let store = WorkloadSecrets {
        manager: Arc::new(SecretManager::new(cfg, cache).await.unwrap()),
        policies: Arc::new(PolicyStore::new(temp.path().join("policy")).unwrap()),
    };
    let open_runtime = runtime_fixture(&temp).await;
    let runtime = open_runtime().with_workload_secrets(store.clone());
    let mut vm = vm_fixture();
    let name = "pg-test-pass";
    vm.secrets.push(katana_proto::workload::SecretMount {
        name: name.into(),
        ..Default::default()
    });
    let id = workload_uuid(&vm.id).unwrap();
    let bytes = [0x70, 0x67, 0x00, 0xff, 0x61];
    store
        .manager
        .create_secret(&vm.tenant, name, &bytes, vec![], 0)
        .await
        .unwrap();
    assert!(store
        .version("other", &vm.workload_name, name)
        .await
        .is_err());
    let workload = Arc::new(Workload::new(vm, temp.path()).unwrap());
    runtime
        .vms
        .write()
        .await
        .insert(id.to_string(), workload.clone());
    let mut vm = workload.vm.lock().await;
    let stage = crate::secrets::stage(&mut vm, &store).await.unwrap();
    stage.commit();
    let image = image_fixture(serde_json::json!({ "Cmd": ["postgres"] }));
    let spec = build_oci_spec(&vm, &image, &User::default()).unwrap();
    let binding = spec["mounts"].as_array().unwrap().last().unwrap();
    let src = PathBuf::from(binding["source"].as_str().unwrap());
    let dest = binding["destination"].as_str().unwrap().to_owned();
    assert_eq!(dest, format!("/run/secrets/{name}"));
    assert!(binding["options"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("ro")));
    let state = serde_json::to_vec(&*vm).unwrap();
    assert!(!state.windows(bytes.len()).any(|window| window == bytes));
    let target = Path::new(&dest);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    let _placeholder = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(target)
        .unwrap();
    mount(
        Some(&src),
        target,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .unwrap();
    mount(
        None::<&str>,
        target,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
        None::<&str>,
    )
    .unwrap();
    assert_eq!(target.metadata().unwrap().mode() & 0o777, 0o444);
    let mut child = Command::new("sh")
        .args([
            "-c",
            r#"cmp -s - "$1" && ! (echo x >> "$1") 2>/dev/null"#,
            "smoke",
            &dest,
        ])
        .uid(65534)
        .gid(65534)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&bytes).unwrap();
    assert!(child.wait().unwrap().success());
    assert!(fs::OpenOptions::new().write(true).open(target).is_err());
    umount(target).unwrap();
    fs::remove_file(target).unwrap();
    vm.state = VmState::Running {
        pid: 1,
        started_at: Instant::now(),
    };
    drop(vm);
    assert!(runtime.reconcile_secrets().await.unwrap().is_empty());
    let vm = workload.vm.lock().await;
    let replacement = [0, 13, 10, 10];
    store
        .manager
        .rotate_secret(&vm.tenant, name, &replacement)
        .await
        .unwrap();
    drop(vm);
    assert_eq!(runtime.reconcile_secrets().await.unwrap(), [id.to_string()]);
    runtime
        .stop_workload_resources(&workload, &id.to_string(), None)
        .await
        .unwrap();
    assert!(!src.parent().unwrap().exists());
    let mut vm = workload.vm.lock().await;
    let binding = &mut vm.secrets[0];
    binding.uid = 999;
    binding.gid = 42;
    binding.mode = Some(0o400);
    let stage = crate::secrets::stage(&mut vm, &store).await.unwrap();
    let meta = src.metadata().unwrap();
    assert_eq!(
        (meta.uid(), meta.gid(), meta.mode() & 0o777),
        (999, 42, 0o400)
    );
    assert!(fs::read(&src).unwrap() == replacement);
    drop(stage);
    assert!(!src.parent().unwrap().exists());

    let stage = crate::secrets::stage(&mut vm, &store).await.unwrap();
    stage.commit();
    let tenant = vm.tenant.clone();
    let workload_name = vm.workload_name.clone();
    drop(vm);
    assert!(runtime.secret_bindings("other").await.is_empty());
    assert_eq!(
        runtime.secret_bindings(&tenant).await[name],
        [workload_name]
    );
    runtime.delete_workload(&id.to_string()).await.unwrap();
    assert!(!src.parent().unwrap().exists());
    assert!(runtime.secret_bindings(&tenant).await.is_empty());
    let mut vm = workload.vm.lock().await;
    let policy = WorkloadPolicy {
        tenant: vm.tenant.clone(),
        workload: vm.workload_name.clone(),
        required_pcrs: vec![],
        allowed_secrets: vec!["another".into()],
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    store.policies.set_policy(policy).await.unwrap();
    assert!(matches!(
        crate::secrets::stage(&mut vm, &store).await,
        Err(KatanaRuntimeError::Secret(
            katana_secrets::error::SecretsError::AccessDenied { .. }
        ))
    ));
    assert!(!src.parent().unwrap().exists());
}

#[test]
fn oci_secrets_are_read_only_binds_and_never_process_values() {
    let mut vm = vm_fixture();
    vm.secrets = vec![
        katana_proto::workload::SecretMount {
            name: "pg-test-pass".into(),
            ..Default::default()
        },
        katana_proto::workload::SecretMount {
            name: "cert".into(),
            mount_path: "/opt/server.crt".into(),
            uid: 42,
            gid: 99,
            mode: Some(0o440),
        },
    ];
    let image = image_fixture(serde_json::json!({ "Cmd": ["postgres"] }));
    let spec = build_oci_spec(&vm, &image, &User::default()).unwrap();
    let mounts = spec["mounts"].as_array().unwrap();
    for (i, dest) in ["/run/secrets/pg-test-pass", "/opt/server.crt"]
        .iter()
        .enumerate()
    {
        let mount = mounts.iter().find(|m| m["destination"] == *dest).unwrap();
        assert_eq!(
            mount["source"],
            format!("/run/katana/secrets/{}/{i}", vm.id)
        );
        assert_eq!(mount["type"], "bind");
        let opts = mount["options"].as_array().unwrap();
        assert!(opts.contains(&serde_json::json!("ro")));
        assert!(!opts.contains(&serde_json::json!("rw")));
    }
    assert!(!spec["process"]["env"].to_string().contains("pg-test-pass"));
    let restored: MicroVm = serde_json::from_slice(&serde_json::to_vec(&vm).unwrap()).unwrap();
    assert_eq!(vm.secrets, restored.secrets);
    vm.secrets[1].mount_path = "/run/secrets/pg-test-pass".into();
    assert!(build_oci_spec(&vm, &image, &User::default()).is_err());
}

#[test]
fn oci_spec_mounts_posix_shared_memory_by_default() {
    let vm = vm_fixture();
    let image = image_fixture(serde_json::json!({ "Cmd": ["nginx"] }));
    let spec = crate::containerd::build_oci_spec_with_block_probe(
        &vm,
        &image,
        &User::default(),
        Path::new("/test/hosts"),
        |_| Ok(true),
    )
    .unwrap();
    let mounts = spec["mounts"].as_array().unwrap();

    assert_eq!(mounts.len(), 5);
    assert_eq!(mounts[4]["destination"], "/etc/hosts");
    assert_eq!(mounts[4]["source"], "/test/hosts");
    assert_eq!(mounts[4]["type"], "bind");
    assert!(mounts[4]["options"]
        .as_array()
        .unwrap()
        .contains(&serde_json::json!("ro")));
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
    let spec = crate::containerd::build_oci_spec_with_block_probe(
        &vm,
        &image,
        &User::default(),
        Path::new("/test/hosts"),
        |_| Ok(true),
    )
    .unwrap();
    assert_eq!(spec["linux"]["devices"], serde_json::json!([]));
    assert_eq!(spec["linux"]["resources"]["devices"], serde_json::json!([]));
    let mounts = spec["mounts"].as_array().unwrap();
    assert_eq!(
        &mounts[4..mounts.len() - 1],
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
    let spec = crate::containerd::build_oci_spec_with_block_probe(
        &vm,
        &image,
        &User::default(),
        Path::new("/test/hosts"),
        |_| Ok(true),
    )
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
        Path::new("/test/hosts"),
        |_| Ok(true)
    )
    .is_err());
    assert!(crate::containerd::build_oci_spec_with_block_probe(
        &vm,
        &image,
        &User::default(),
        Path::new("/test/hosts"),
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
async fn guest_hosts_are_tenant_scoped_and_reject_injected_names() {
    let temp = tempfile::tempdir().unwrap();
    let open_runtime = runtime_fixture(&temp).await;
    let runtime = open_runtime();
    for (tenant, name, ip, deleting) in [
        ("default", "pg-secret-test", "10.100.0.2", false),
        ("default", "adminer", "10.100.0.3", false),
        ("other", "pg-secret-test", "10.101.0.2", false),
        ("default", "deleted", "10.100.0.4", true),
        ("default", "bad\n10.101.0.2 injected", "10.100.0.5", false),
    ] {
        let mut vm = vm_fixture();
        vm.tenant = tenant.into();
        vm.workload_name = name.into();
        vm.deleting = deleting;
        let addr = format!("{ip}/24").parse::<ipnet::Ipv4Net>().unwrap();
        vm.network = Some(WorkloadNetwork {
            vni: if tenant == "default" { 42 } else { 43 },
            subnet: addr.trunc(),
            ip: addr.addr(),
        });
        runtime.vms.write().await.insert(
            vm.id.clone(),
            Arc::new(Workload::new(vm, temp.path()).unwrap()),
        );
    }
    let hosts = runtime.tenant_hosts("default").await;
    assert!(hosts.contains("127.0.0.1 localhost\n"));
    assert!(hosts.contains("10.100.0.2 pg-secret-test\n"));
    assert!(hosts.contains("10.100.0.3 adminer\n"));
    assert!(!hosts.contains("10.101."));
    assert!(!hosts.contains("deleted"));
    assert!(!hosts.contains("bad"));
}

#[tokio::test]
async fn queued_workload_survives_api_restart_and_deletes_without_containerd() {
    use katana_proto::workload::KataResources;

    let temp = tempfile::tempdir().unwrap();
    let state_dir = temp.path().join("workloads");
    let open_runtime = runtime_fixture(&temp).await;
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

#[derive(Clone)]
struct DrainTasks {
    calls: Arc<std::sync::Mutex<Vec<&'static str>>>,
    storage: Arc<StorageManager>,
    volume_id: String,
    exits_on_term: bool,
}

use containerd_client::services::v1::{
    DeleteResponse, DeleteTaskRequest, GetRequest, GetResponse, KillRequest,
};
use containerd_client::tonic::codegen::{http, Body, BoxFuture, Bytes, Service, StdError};
use containerd_client::tonic::server::{Grpc, NamedService, UnaryService};
use containerd_client::tonic::{Request, Response, Status};

impl NamedService for DrainTasks {
    const NAME: &'static str = "containerd.services.tasks.v1.Tasks";
}

impl<B> Service<http::Request<B>> for DrainTasks
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<StdError> + Send,
{
    type Response = http::Response<containerd_client::tonic::body::BoxBody>;
    type Error = std::convert::Infallible;
    type Future = BoxFuture<Self::Response, Self::Error>;

    fn poll_ready(
        &mut self,
        _: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::result::Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        let fixture = self.clone();
        Box::pin(async move {
            let response = match request.uri().path().rsplit('/').next() {
                Some("Get") => {
                    Grpc::new(containerd_client::tonic::codec::ProstCodec::<
                        GetResponse,
                        GetRequest,
                    >::default())
                    .unary(fixture, request)
                    .await
                }
                Some("Kill") => {
                    Grpc::new(
                        containerd_client::tonic::codec::ProstCodec::<(), KillRequest>::default(),
                    )
                    .unary(fixture, request)
                    .await
                }
                Some("Delete") => {
                    Grpc::new(containerd_client::tonic::codec::ProstCodec::<
                        DeleteResponse,
                        DeleteTaskRequest,
                    >::default())
                    .unary(fixture, request)
                    .await
                }
                _ => Status::unimplemented("unexpected task RPC").to_http(),
            };
            Ok(response)
        })
    }
}

impl UnaryService<GetRequest> for DrainTasks {
    type Response = GetResponse;
    type Future = std::future::Ready<std::result::Result<Response<GetResponse>, Status>>;
    fn call(&mut self, _: Request<GetRequest>) -> Self::Future {
        let mut calls = self.calls.lock().unwrap();
        let stopped = calls.contains(&"kill")
            || (self.exits_on_term && calls.ends_with(&["term", "running"]));
        calls.push(if stopped { "exited" } else { "running" });
        std::future::ready(Ok(Response::new(GetResponse {
            process: Some(containerd_client::types::v1::Process {
                status: if stopped { 3 } else { 2 },
                pid: 123,
                ..Default::default()
            }),
        })))
    }
}

impl UnaryService<KillRequest> for DrainTasks {
    type Response = ();
    type Future = std::future::Ready<std::result::Result<Response<()>, Status>>;
    fn call(&mut self, request: Request<KillRequest>) -> Self::Future {
        let request = request.into_inner();
        assert_eq!(request.all, request.signal == 9);
        self.calls.lock().unwrap().push(match request.signal {
            15 => "term",
            9 => "kill",
            signal => panic!("unexpected signal {signal}"),
        });
        std::future::ready(Ok(Response::new(())))
    }
}

impl UnaryService<DeleteTaskRequest> for DrainTasks {
    type Response = DeleteResponse;
    type Future = BoxFuture<Response<DeleteResponse>, Status>;
    fn call(&mut self, _: Request<DeleteTaskRequest>) -> Self::Future {
        let fixture = self.clone();
        Box::pin(async move {
            let volume = fixture
                .storage
                .get_volume_stats(&fixture.volume_id)
                .await
                .unwrap();
            assert_eq!(volume.state, katana_storage::VolumeState::Attached);
            let mut calls = fixture.calls.lock().unwrap();
            assert_eq!(calls.last(), Some(&"exited"));
            calls.push("delete");
            Ok(Response::new(DeleteResponse::default()))
        })
    }
}

#[tokio::test]
async fn host_drain_waits_for_exit_before_volume_close_and_retains_workload_for_reload() {
    use katana_storage::volume::{VolumeRecord, VolumeState, VolumeStore, VolumeType};
    for exits_on_term in [true, false] {
        let temp = tempfile::tempdir().unwrap();
        let state_dir = temp.path().join("workloads");
        let log_dir = temp.path().join("logs");
        let state_file = temp.path().join("storage.json");
        let backing = temp.path().join("app-data.img");
        fs::write(&backing, b"postgres data").unwrap();
        let volume_id = Uuid::new_v4().to_string();
        let mut store = VolumeStore::load(state_file.clone()).unwrap();
        store
            .insert_volume(VolumeRecord {
                id: volume_id.clone(),
                tenant_id: "tenant".into(),
                name: "app-data".into(),
                volume_type: VolumeType::Block,
                size_gib: 1,
                encrypted: false,
                backend: Default::default(),
                lock_to_state: false,
                state: VolumeState::Closed,
                dm_name: None,
                backing_path: backing.clone(),
                mount_path: None,
                attached_to: vec![],
                tpm_handle: None,
                created_at: Default::default(),
                updated_at: Default::default(),
            })
            .unwrap();
        let storage_config = katana_storage::StorageConfig {
            tenant_data_dir: temp.path().join("volumes"),
            virtiofsd_socket_dir: temp.path().join("sockets"),
            state_file,
            ..Default::default()
        };
        let storage = Arc::new(StorageManager::new(storage_config.clone()).await.unwrap());
        let mut vm = vm_fixture();
        vm.workload_name = "app-db".into();
        vm.image = "docker.io/library/postgres:16".into();
        vm.memory_mb_min = 256;
        vm.memory_mb_max = 256;
        vm.cgroup_path = temp.path().join("gone-cgroup");
        vm.network = Some(WorkloadNetwork {
            vni: 42,
            subnet: "10.42.0.0/24".parse().unwrap(),
            ip: "10.42.0.2".parse().unwrap(),
        });
        vm.launch_attempted = true;
        let mount = VolumeMount {
            volume_id: volume_id.clone(),
            guest_path: "/var/lib/postgresql/data".into(),
            read_only: false,
        };
        vm.volume_mounts = vec![mount.clone()];
        storage
            .attach_volume(
                &volume_id,
                &vm.id,
                &mount.guest_path.to_string_lossy(),
                false,
            )
            .await
            .unwrap();
        fs::create_dir_all(&state_dir).unwrap();
        RuntimeManager::persist(&state_dir, &vm).unwrap();

        let socket = temp.path().join("containerd.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cleanup_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = tokio::spawn(
            containerd_client::tonic::transport::Server::builder()
                .add_service(DrainTasks {
                    calls: calls.clone(),
                    storage: storage.clone(),
                    volume_id: volume_id.clone(),
                    exits_on_term,
                })
                .add_service(ContainerdFixture::<1> {
                    calls: cleanup_calls.clone(),
                    get_error: containerd_client::tonic::Code::NotFound,
                })
                .add_service(ContainerdFixture::<2> {
                    calls: cleanup_calls.clone(),
                    get_error: containerd_client::tonic::Code::NotFound,
                })
                .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener)),
        );
        let client = Arc::new(
            ContainerdClient::connect(socket.to_str().unwrap(), "katana")
                .await
                .unwrap(),
        );
        let open_runtime = |storage| {
            Arc::new(
                RuntimeManager::load(
                    DragonballConfig::default(),
                    state_dir.clone(),
                    log_dir.clone(),
                    storage,
                    Arc::new(RwLock::new(VirtMode::HardwareAccelerated)),
                    Some(client.clone()),
                )
                .unwrap(),
            )
        };
        let runtime = open_runtime(storage.clone());
        runtime
            .workload(&vm.id)
            .await
            .unwrap()
            .vm
            .lock()
            .await
            .state = VmState::Running {
            pid: 123,
            started_at: Instant::now(),
        };
        let grace = Duration::from_millis(350);
        let started = Instant::now();
        runtime.drain(grace).await.unwrap();
        assert_eq!(runtime.get_workload(&vm.id).await.unwrap().state, "Stopped");
        assert!(runtime.is_draining());
        assert!(runtime.lock_storage_mutation().await.is_err());
        let volume = storage.get_volume_stats(&volume_id).await.unwrap();
        assert_eq!(volume.state, VolumeState::Closed);
        assert!(volume.attached_to.is_empty());
        assert_eq!(fs::read(&backing).unwrap(), b"postgres data");
        let events = calls.lock().unwrap().clone();
        assert_eq!(&events[..2], ["running", "term"]);
        assert_eq!(&events[events.len() - 2..], ["exited", "delete"]);
        assert_eq!(events.contains(&"kill"), !exits_on_term);
        if !exits_on_term {
            assert!(started.elapsed() >= grace);
        }
        // Repeated drain requests never signal a stopped task again.
        runtime.drain(grace).await.unwrap();
        assert_eq!(*calls.lock().unwrap(), events);
        drop(runtime);

        let reloaded_storage = Arc::new(StorageManager::new(storage_config).await.unwrap());
        assert_eq!(
            reloaded_storage
                .get_volume_stats(&volume_id)
                .await
                .unwrap()
                .state,
            VolumeState::Closed
        );
        let runtime = open_runtime(reloaded_storage);
        let summary = runtime.get_workload(&vm.id).await.unwrap();
        assert_eq!(summary.state, "Pending");
        assert_eq!(summary.image, vm.image);
        let restored: MicroVm =
            serde_json::from_slice(&fs::read(state_dir.join(format!("{}.json", vm.id))).unwrap())
                .unwrap();
        assert_eq!(restored.volume_mounts, vec![mount]);
        assert!(!restored.launch_attempted);
        assert!(!restored.network_attempted);
        assert!(!runtime.is_draining());
        // The first controller reconciliation processes the restored record.
        // The mock lacks image RPCs, so a pull failure must leave it retryable.
        assert!(runtime.reconcile_workload(&vm.id).await.is_err());
        assert_eq!(runtime.get_workload(&vm.id).await.unwrap().state, "Failed");
        assert_eq!(runtime.list_workloads(None).await.len(), 1);
        server.abort();
    }
}
