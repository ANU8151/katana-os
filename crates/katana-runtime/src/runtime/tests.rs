use super::*;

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
