use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Default)]
struct TestTpm {
    available: AtomicBool,
    vault: std::sync::Mutex<Vec<Vec<u8>>>,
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
        Ok(self.vault.lock().unwrap()[record.private[0] as usize - 1].clone())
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
