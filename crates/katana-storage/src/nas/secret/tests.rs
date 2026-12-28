use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
struct TestTpm {
    available: AtomicBool,
    vault: std::sync::Mutex<Vec<Vec<u8>>>,
    fail_verify: AtomicBool,
    fail_evict: AtomicBool,
    legacy: std::sync::Mutex<std::collections::HashMap<u32, Vec<u8>>>,
    legacy_reads: std::sync::atomic::AtomicUsize,
}

impl Backend for std::sync::Arc<TestTpm> {
    fn available(&self) -> bool {
        self.available.load(Ordering::SeqCst)
    }
    fn seal(&self, data: &[u8]) -> Result<SealedRecord> {
        let mut vault = self.vault.lock().unwrap();
        vault.push(data.to_vec());
        Ok(SealedRecord {
            public: vec![1],
            private: vec![vault.len() as u8],
        })
    }
    fn unseal(&self, record: &SealedRecord) -> Result<Vec<u8>> {
        if self.fail_verify.load(Ordering::SeqCst) {
            return Ok(b"incorrect payload".to_vec());
        }
        Ok(self.vault.lock().unwrap()[record.private[0] as usize - 1].clone())
    }

    fn read_legacy(&self, handle: u32) -> Result<Vec<u8>> {
        self.legacy_reads.fetch_add(1, Ordering::SeqCst);
        self.legacy
            .lock()
            .unwrap()
            .get(&handle)
            .cloned()
            .ok_or_else(|| StorageError::TpmFailed("missing test handle".into()))
    }

    fn evict_legacy(&self, handle: u32) -> Result<()> {
        if self.fail_evict.load(Ordering::SeqCst) {
            return Err(StorageError::TpmFailed("eviction failed".into()));
        }
        self.legacy.lock().unwrap().remove(&handle);
        Ok(())
    }
}

#[tokio::test]
async fn nas_migration_and_rotation_never_fall_back_or_publish_plaintext() {
    let dir = tempfile::tempdir().unwrap();
    let tpm = std::sync::Arc::new(TestTpm::default());
    let mut store = SecretStore::new(dir.path().into());
    store.backend = Box::new(tpm.clone());
    let cfg = StorageConfig::default();
    let mut credentials = NasCredentials {
        username: "admin".into(),
        password: "legacy-sentinel".into(),
    };
    let root = store.secrets_dir("demo");
    let legacy = root.join("nas.sealed");
    let record = root.join("nas.tpm");
    assert!(store
        .store_credentials("nas", "demo", &credentials, &cfg)
        .await
        .is_err());
    assert!(!root.exists());
    std::fs::create_dir_all(&root).unwrap();
    let old = serde_json::to_vec(&credentials).unwrap();
    std::fs::write(&legacy, &old).unwrap();
    assert!(store.load_credentials("nas", "demo", &cfg).await.is_err());
    assert_eq!(std::fs::read(&legacy).unwrap(), old);
    tpm.available.store(true, Ordering::SeqCst);
    assert_eq!(
        store
            .load_credentials("nas", "demo", &cfg)
            .await
            .unwrap()
            .password,
        credentials.password
    );
    assert!(!legacy.exists());
    assert!(!std::fs::read_to_string(&record)
        .unwrap()
        .contains("sentinel"));
    std::fs::write(&legacy, &old).unwrap();
    credentials.password = "rotated-sentinel".into();
    store
        .store_credentials("nas", "demo", &credentials, &cfg)
        .await
        .unwrap();
    assert!(!legacy.exists());
    assert_eq!(store.list_secrets("demo"), ["nas"]);
    assert!(!std::fs::read_to_string(&record)
        .unwrap()
        .contains("sentinel"));
    std::fs::write(&legacy, &old).unwrap();
    tpm.available.store(false, Ordering::SeqCst);
    assert!(store.load_credentials("nas", "demo", &cfg).await.is_err());
    assert!(store
        .store_credentials("nas", "demo", &credentials, &cfg)
        .await
        .is_err());
    tpm.available.store(true, Ordering::SeqCst);
    assert_eq!(
        store
            .load_credentials("nas", "demo", &cfg)
            .await
            .unwrap()
            .password,
        credentials.password
    );
    assert!(!legacy.exists());
    store.delete_secret("nas", "demo", &cfg).await.unwrap();
    assert!(!store.secret_exists("nas", "demo"));
}

fn fixture() -> (tempfile::TempDir, SecretStore, std::sync::Arc<TestTpm>) {
    let dir = tempfile::tempdir().unwrap();
    let tpm = std::sync::Arc::new(TestTpm::default());
    tpm.available.store(true, Ordering::SeqCst);
    let mut store = SecretStore::new(dir.path().into());
    store.backend = Box::new(tpm.clone());
    (dir, store, tpm)
}

fn credentials() -> NasCredentials {
    NasCredentials {
        username: "admin".into(),
        password: "private-sentinel".into(),
    }
}

#[tokio::test]
async fn sealed_records_reject_tenant_and_name_substitution_even_with_plaintext_present() {
    let (_dir, store, _) = fixture();
    let cfg = StorageConfig::default();
    let creds = credentials();
    store
        .store_credentials("share", "one", &creds, &cfg)
        .await
        .unwrap();
    let original = store.secrets_dir("one").join("share.tpm");
    for (tenant, name) in [("two", "share"), ("one", "other")] {
        let root = store.secrets_dir(tenant);
        fs::create_dir_all(&root).unwrap();
        fs::copy(&original, root.join(format!("{name}.tpm"))).unwrap();
        fs::write(
            root.join(format!("{name}.sealed")),
            serde_json::to_vec(&creds).unwrap(),
        )
        .unwrap();
        assert!(store.load_credentials(name, tenant, &cfg).await.is_err());
    }
    assert_eq!(
        store
            .load_credentials("share", "one", &cfg)
            .await
            .unwrap()
            .password,
        creds.password
    );
}

#[tokio::test]
async fn legacy_handles_are_validated_before_use_or_eviction() {
    let (root, store, tpm) = fixture();
    let cfg = StorageConfig {
        state_file: root.path().join("volumes.json"),
        ..Default::default()
    };
    let handle = cfg.tpm_handle_base + 0x1000;
    let dir = store.secrets_dir("one");
    fs::create_dir_all(&dir).unwrap();
    let sidecar = dir.join("share.handle");
    let creds = credentials();
    tpm.legacy
        .lock()
        .unwrap()
        .insert(handle, serde_json::to_vec(&creds).unwrap());
    for bad in [0, cfg.tpm_handle_base, u32::MAX] {
        fs::write(&sidecar, bad.to_string()).unwrap();
        assert!(store.load_credentials("share", "one", &cfg).await.is_err());
        assert!(store
            .store_credentials("share", "one", &creds, &cfg)
            .await
            .is_err());
        assert!(store.delete_secret("share", "one", &cfg).await.is_err());
        assert!(!dir.join("share.tpm").exists());
    }
    fs::write(&sidecar, handle.to_string()).unwrap();
    let disabled = StorageConfig {
        tpm_enabled: false,
        ..cfg.clone()
    };
    assert!(store
        .load_credentials("share", "one", &disabled)
        .await
        .is_err());
    assert!(store
        .delete_secret("share", "one", &disabled)
        .await
        .is_err());
    let other = store.secrets_dir("two");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("other.handle"), handle.to_string()).unwrap();
    assert!(store.load_credentials("share", "one", &cfg).await.is_err());
    assert!(store.delete_secret("other", "two", &cfg).await.is_err());
    assert_eq!(tpm.legacy_reads.load(Ordering::SeqCst), 0);
    assert!(tpm.legacy.lock().unwrap().contains_key(&handle));
    fs::remove_file(other.join("other.handle")).unwrap();
    tpm.legacy
        .lock()
        .unwrap()
        .insert(handle, b"private-sentinel".to_vec());
    let error = store.delete_secret("share", "one", &cfg).await.unwrap_err();
    assert!(!error.to_string().contains("private-sentinel"));
    assert!(tpm.legacy.lock().unwrap().contains_key(&handle));
    assert!(sidecar.exists());
}

#[tokio::test]
async fn legacy_handle_survives_failed_verification_and_cleanup_can_retry() {
    let (root, store, tpm) = fixture();
    let cfg = StorageConfig {
        state_file: root.path().join("volumes.json"),
        ..Default::default()
    };
    let dir = store.secrets_dir("one");
    fs::create_dir_all(&dir).unwrap();
    let handle = cfg.tpm_handle_base + 0x1000;
    let sidecar = dir.join("share.handle");
    let record = dir.join("share.tpm");
    let creds = credentials();
    tpm.legacy
        .lock()
        .unwrap()
        .insert(handle, serde_json::to_vec(&creds).unwrap());
    fs::write(&sidecar, handle.to_string()).unwrap();
    tpm.fail_verify.store(true, Ordering::SeqCst);
    assert!(store.load_credentials("share", "one", &cfg).await.is_err());
    assert!(!record.exists());
    assert!(sidecar.exists());
    assert!(tpm.legacy.lock().unwrap().contains_key(&handle));
    tpm.fail_verify.store(false, Ordering::SeqCst);
    tpm.fail_evict.store(true, Ordering::SeqCst);
    assert!(store.load_credentials("share", "one", &cfg).await.is_err());
    let stored = fs::read(&record).unwrap();
    assert!(!String::from_utf8_lossy(&stored).contains("sentinel"));
    assert!(sidecar.exists());
    tpm.fail_evict.store(false, Ordering::SeqCst);
    assert_eq!(
        store
            .load_credentials("share", "one", &cfg)
            .await
            .unwrap()
            .password,
        creds.password
    );
    assert_eq!(fs::read(record).unwrap(), stored);
    assert!(!sidecar.exists());
    assert!(tpm.legacy.lock().unwrap().is_empty());
}

#[tokio::test]
async fn old_unbound_object_is_upgraded_and_damaged_records_never_downgrade() {
    let (_dir, store, tpm) = fixture();
    let cfg = StorageConfig::default();
    let dir = store.secrets_dir("one");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("share.tpm");
    let creds = credentials();
    let raw = serde_json::to_vec(&creds).unwrap();
    let old = serde_json::to_vec(&tpm.seal(&raw).unwrap()).unwrap();
    fs::write(&path, &old).unwrap();
    assert_eq!(
        store
            .load_credentials("share", "one", &cfg)
            .await
            .unwrap()
            .password,
        creds.password
    );
    assert_ne!(fs::read(&path).unwrap(), old);
    let legacy = dir.join("share.sealed");
    fs::write(&legacy, raw).unwrap();
    fs::write(&path, b"invalid").unwrap();
    assert!(store.load_credentials("share", "one", &cfg).await.is_err());
    assert_eq!(fs::read(&path).unwrap(), b"invalid");
    fs::remove_file(&path).unwrap();
    std::os::unix::fs::symlink(dir.join("missing"), &path).unwrap();
    assert!(store.load_credentials("share", "one", &cfg).await.is_err());
    assert!(path.is_symlink());
    assert!(legacy.exists());
}

#[tokio::test]
async fn rotation_and_delete_retire_only_the_validated_legacy_key() {
    let (root, store, tpm) = fixture();
    let cfg = StorageConfig {
        state_file: root.path().join("volumes.json"),
        ..Default::default()
    };
    let handle = cfg.tpm_handle_base + 0x1000;
    let dir = store.secrets_dir("demo");
    fs::create_dir_all(&dir).unwrap();
    let old = serde_json::to_vec(&credentials()).unwrap();
    for name in ["rotate", "delete"] {
        let sidecar = dir.join(format!("{name}.handle"));
        let plaintext = dir.join(format!("{name}.sealed"));
        let record = dir.join(format!("{name}.tpm"));
        fs::write(&sidecar, handle.to_string()).unwrap();
        fs::write(&plaintext, &old).unwrap();
        tpm.legacy.lock().unwrap().insert(handle, old.clone());
        if name == "rotate" {
            let mut rotated = credentials();
            rotated.password = "new-sentinel".into();
            store
                .store_credentials(name, "demo", &rotated, &cfg)
                .await
                .unwrap();
            let data = fs::read_to_string(&record).unwrap();
            assert!(!data.contains("sentinel"));
            tpm.fail_verify.store(true, Ordering::SeqCst);
            assert!(store
                .store_credentials(name, "demo", &credentials(), &cfg)
                .await
                .is_err());
            assert_eq!(fs::read_to_string(&record).unwrap(), data);
            tpm.fail_verify.store(false, Ordering::SeqCst);
            assert_eq!(
                store
                    .load_credentials(name, "demo", &cfg)
                    .await
                    .unwrap()
                    .password,
                rotated.password
            );
        } else {
            store.delete_secret(name, "demo", &cfg).await.unwrap();
            assert!(!store.secret_exists(name, "demo"));
        }
        assert!(!plaintext.exists() && !sidecar.exists());
        assert!(tpm.legacy.lock().unwrap().is_empty());
    }
}
