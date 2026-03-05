//! Integration test for NAS module — runs entirely in /tmp, no root needed.

use std::path::PathBuf;

use ironkata_storage::config::StorageConfig;
use ironkata_storage::nas::record::*;
use ironkata_storage::nas::secret::{NasCredentials, SecretStore};

fn test_config() -> StorageConfig {
    let base = PathBuf::from("/tmp/ironkata-nas-test");
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&base).unwrap();

    StorageConfig {
        tenant_data_dir: base.clone(),
        dm_device_prefix: "ik-test-".to_string(),
        luks_cipher: "aes-xts-plain64".to_string(),
        luks_key_bits: 256,
        luks_hash: "sha256".to_string(),
        virtiofsd_path: PathBuf::from("/usr/libexec/virtiofsd"),
        virtiofsd_socket_dir: base.join("virtiofsd"),
        tpm_enabled: false,
        tpm_handle_base: 0x81010000,
        state_file: base.join("state.json"),
    }
}

#[test]
fn test_nas_store_crud() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let cfg = test_config();
        let store = NasStore::new(cfg.tenant_data_dir.clone()).unwrap();

        // Insert a NAS record
        let record = NasRecord {
            id: "nas-001".to_string(),
            name: "media-share".to_string(),
            tenant: "tenant-a".to_string(),
            nas_type: NasType::Nfs,
            config: NasConfig::Nfs(NfsConfig {
                server: "192.168.1.100".to_string(),
                export: "/volume1/media".to_string(),
                mount_path_in_vm: PathBuf::from("/mnt/media"),
                options: "vers=4.1,noatime".to_string(),
                use_krb5: false,
            }),
            state: NasState::Disconnected,
            attached_to: Vec::new(),
            created_at: chrono::Utc::now(),
            mount_point: None,
        };

        store.insert(record.clone()).await.unwrap();

        // Get by tenant/name
        let fetched = store.get("tenant-a", "media-share").await.unwrap();
        assert_eq!(fetched.id, "nas-001");
        assert_eq!(fetched.nas_type, NasType::Nfs);

        // Get by ID
        let by_id = store.get_by_id("nas-001").await.unwrap();
        assert_eq!(by_id.name, "media-share");

        // List by tenant
        let list = store.list_by_tenant(Some("tenant-a")).await;
        assert_eq!(list.len(), 1);

        let empty = store.list_by_tenant(Some("tenant-b")).await;
        assert_eq!(empty.len(), 0);

        // Duplicate insert should fail
        let dup_result = store.insert(record).await;
        assert!(dup_result.is_err());

        // Verify persistence — re-load from disk
        let store2 = NasStore::new(cfg.tenant_data_dir.clone()).unwrap();
        let reloaded = store2.get("tenant-a", "media-share").await.unwrap();
        assert_eq!(reloaded.id, "nas-001");

        // Remove
        let removed = store.remove("tenant-a", "media-share").await.unwrap();
        assert_eq!(removed.id, "nas-001");

        // Should be gone now
        let gone = store.get("tenant-a", "media-share").await;
        assert!(gone.is_err());
    });
}

#[test]
fn test_nas_store_multiple_tenants() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let base = PathBuf::from("/tmp/ironkata-nas-test-multi");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let store = NasStore::new(base).unwrap();

        // Two tenants, each with a NAS
        for (tenant, name) in &[("alpha", "share-1"), ("beta", "share-2")] {
            let record = NasRecord {
                id: format!("nas-{tenant}"),
                name: name.to_string(),
                tenant: tenant.to_string(),
                nas_type: NasType::Smb,
                config: NasConfig::Smb(SmbConfig {
                    server: "10.0.0.1".to_string(),
                    share: "data".to_string(),
                    mount_path_in_vm: PathBuf::from("/mnt/data"),
                    domain: Some("WORKGROUP".to_string()),
                    credentials_secret: "smb-creds".to_string(),
                }),
                state: NasState::Disconnected,
                attached_to: Vec::new(),
                created_at: chrono::Utc::now(),
                mount_point: None,
            };
            store.insert(record).await.unwrap();
        }

        // Each tenant sees only their own
        let alpha = store.list_by_tenant(Some("alpha")).await;
        assert_eq!(alpha.len(), 1);
        assert_eq!(alpha[0].tenant, "alpha");

        let beta = store.list_by_tenant(Some("beta")).await;
        assert_eq!(beta.len(), 1);

        // List all
        let all = store.list_by_tenant(None).await;
        assert_eq!(all.len(), 2);
    });
}

#[test]
fn test_secret_store_crud() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let base = PathBuf::from("/tmp/ironkata-nas-test-secrets");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let cfg = StorageConfig {
            tenant_data_dir: base.clone(),
            tpm_enabled: false,
            ..test_config()
        };

        let store = SecretStore::new(base);

        // Store credentials (no TPM in test)
        let creds = NasCredentials {
            username: "admin".to_string(),
            password: "s3cr3t!".to_string(),
        };

        store
            .store_credentials("smb-backup", "tenant-a", &creds, &cfg)
            .await
            .unwrap();

        // Verify exists
        assert!(store.secret_exists("smb-backup", "tenant-a"));
        assert!(!store.secret_exists("nonexistent", "tenant-a"));

        // Load credentials back
        let loaded = store
            .load_credentials("smb-backup", "tenant-a", &cfg)
            .await
            .unwrap();
        assert_eq!(loaded.username, "admin");
        assert_eq!(loaded.password, "s3cr3t!");

        // List
        let names = store.list_secrets("tenant-a");
        assert!(names.contains(&"smb-backup".to_string()));

        // Delete
        store
            .delete_secret("smb-backup", "tenant-a", &cfg)
            .await
            .unwrap();
        assert!(!store.secret_exists("smb-backup", "tenant-a"));
    });
}

#[test]
fn test_nas_state_display() {
    assert_eq!(NasState::Disconnected.to_string(), "Disconnected");
    assert_eq!(
        NasState::MountedOnHost {
            mount_point: PathBuf::from("/mnt/test")
        }
        .to_string(),
        "MountedOnHost"
    );
    assert_eq!(
        NasState::AttachedToVm {
            workload_id: "wl-123".to_string()
        }
        .to_string(),
        "AttachedToVm(wl-123)"
    );
    assert_eq!(
        NasState::Failed("timeout".to_string()).to_string(),
        "Failed: timeout"
    );
}

#[test]
fn test_nas_type_display() {
    assert_eq!(NasType::Nfs.to_string(), "NFS");
    assert_eq!(NasType::Smb.to_string(), "SMB");
    assert_eq!(NasType::Iscsi.to_string(), "iSCSI");
}

#[test]
fn test_smb_share_validation() {
    use ironkata_storage::nas::smb::validate_smb_share_name;

    assert!(validate_smb_share_name("backup").is_ok());
    assert!(validate_smb_share_name("my-share").is_ok());

    assert!(validate_smb_share_name("").is_err());
    assert!(validate_smb_share_name("../etc").is_err());
    assert!(validate_smb_share_name("foo/bar").is_err());
    assert!(validate_smb_share_name("foo\\bar").is_err());
}

#[test]
fn test_iscsi_initiator_name_format() {
    use ironkata_storage::nas::iscsi::generate_initiator_name;

    let name = generate_initiator_name();
    assert!(name.starts_with("iqn.2024-01.io.ironkata:node-"));
    assert!(name.len() > 40);
}

#[test]
fn test_nas_config_serde_roundtrip() {
    let nfs = NasConfig::Nfs(NfsConfig {
        server: "10.0.0.1".to_string(),
        export: "/data".to_string(),
        mount_path_in_vm: PathBuf::from("/mnt"),
        options: String::new(),
        use_krb5: false,
    });

    let iscsi = NasConfig::Iscsi(IscsiConfig {
        portal: "10.0.0.2:3260".to_string(),
        iqn: "iqn.2024-01.com.example:target".to_string(),
        lun: 0,
        initiator_name: "iqn.2024-01.io.ironkata:node-abc".to_string(),
        credentials_secret: None,
    });

    let smb = NasConfig::Smb(SmbConfig {
        server: "10.0.0.3".to_string(),
        share: "backup".to_string(),
        mount_path_in_vm: PathBuf::from("/mnt/backup"),
        domain: Some("AD.CORP".to_string()),
        credentials_secret: "smb-creds".to_string(),
    });

    for config in &[nfs, iscsi, smb] {
        let json = serde_json::to_string(config).unwrap();
        let _: NasConfig = serde_json::from_str(&json).unwrap();
    }
}

#[test]
fn test_nas_record_serde_roundtrip() {
    let record = NasRecord {
        id: "nas-test-001".to_string(),
        name: "test-share".to_string(),
        tenant: "tenant-x".to_string(),
        nas_type: NasType::Nfs,
        config: NasConfig::Nfs(NfsConfig {
            server: "nfs.local".to_string(),
            export: "/exports/test".to_string(),
            mount_path_in_vm: PathBuf::from("/mnt/test"),
            options: "vers=4.1".to_string(),
            use_krb5: false,
        }),
        state: NasState::MountedOnHost {
            mount_point: PathBuf::from("/run/ironkata/nas/tenant-x/test-share"),
        },
        attached_to: vec!["wl-1".to_string()],
        created_at: chrono::Utc::now(),
        mount_point: Some(PathBuf::from("/run/ironkata/nas/tenant-x/test-share")),
    };

    let json = serde_json::to_string_pretty(&record).unwrap();
    let deserialized: NasRecord = serde_json::from_str(&json).unwrap();

    assert_eq!(deserialized.id, record.id);
    assert_eq!(deserialized.tenant, record.tenant);
    assert_eq!(deserialized.nas_type, NasType::Nfs);
    assert_eq!(deserialized.attached_to, vec!["wl-1"]);
}
