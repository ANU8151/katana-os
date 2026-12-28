use std::path::{Path, PathBuf};

use tracing::info;
use uuid::Uuid;

use crate::models::BuildError;
use crate::oci_store::OciStore;

#[derive(Clone)]
pub struct ArtifactStore {
    root: Option<PathBuf>,
    cdn_base_url: Option<String>,
    s3: Option<S3Store>,
    oci: Option<OciStore>,
}

#[derive(Clone)]
struct S3Store {
    bucket: String,
    prefix: String,
    endpoint: Option<String>,
}

// Readiness checks run concurrently with each other and with release preflight.
pub(crate) async fn probe_directory(root: &Path) -> Result<(), BuildError> {
    let root = root.to_owned();
    tokio::task::spawn_blocking(move || -> std::io::Result<()> {
        use std::io::Write;
        std::fs::create_dir_all(&root)?;
        let mut probe = tempfile::Builder::new()
            .prefix(".readyz-")
            .tempfile_in(root)?;
        probe.write_all(b"ready")?;
        probe.close()
    })
    .await
    .map_err(|e| BuildError::new(format!("join readiness probe: {e}")))?
    .map_err(|e| BuildError::new(format!("probe directory: {e}")))
}

impl ArtifactStore {
    pub fn from_env() -> Self {
        let s3 = std::env::var("KATANA_FACTORY_S3_BUCKET")
            .ok()
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .map(|bucket| S3Store {
                bucket,
                prefix: std::env::var("KATANA_FACTORY_S3_PREFIX")
                    .unwrap_or_else(|_| "katana-factory".into())
                    .trim_matches('/')
                    .to_string(),
                endpoint: std::env::var("KATANA_FACTORY_S3_ENDPOINT")
                    .ok()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty()),
            });
        Self {
            root: std::env::var("KATANA_FACTORY_OBJECT_STORE_DIR")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .map(PathBuf::from),
            cdn_base_url: std::env::var("KATANA_FACTORY_CDN_BASE_URL")
                .ok()
                .map(|value| value.trim().trim_end_matches('/').to_string())
                .filter(|value| !value.is_empty()),
            s3,
            oci: OciStore::from_env("KATANA_FACTORY_OCI_CACHE_REPOSITORY"),
        }
    }

    pub fn configured(&self) -> bool {
        self.root.is_some() || self.s3.is_some() || self.oci.is_some()
    }

    pub fn backends(&self) -> Vec<&'static str> {
        let mut backends = Vec::new();
        if self.root.is_some() {
            backends.push("local");
        }
        if self.s3.is_some() {
            backends.push("s3");
        }
        if self.oci.is_some() {
            backends.push("oci");
        }
        backends
    }

    pub fn cdn_configured(&self) -> bool {
        self.cdn_base_url.is_some()
    }

    pub fn resolve(&self, artifact: &Path) -> Option<PathBuf> {
        Some(self.root.as_ref()?.join(artifact.file_name()?))
    }

    pub fn cdn_url(&self, artifact: &Path) -> Option<String> {
        Some(format!(
            "{}/{}",
            self.cdn_base_url.as_ref()?,
            artifact.file_name()?.to_str()?
        ))
    }

    pub async fn ensure_ready(&self) -> Result<(), BuildError> {
        let Some(root) = &self.root else {
            if let Some(s3) = &self.s3 {
                return s3.ensure_ready().await;
            }
            if let Some(oci) = &self.oci {
                return oci.ensure_ready().await;
            }
            return Ok(());
        };
        probe_directory(root).await?;
        if let Some(s3) = &self.s3 {
            s3.ensure_ready().await?;
        }
        if let Some(oci) = &self.oci {
            oci.ensure_ready().await?;
        }
        Ok(())
    }

    pub async fn restore(&self, artifact: &Path) -> Result<bool, BuildError> {
        if let Some(source) = self.resolve(artifact) {
            if source.exists() {
                copy_bundle(&source, artifact).await?;
                info!(
                    source = %source.display(),
                    artifact = %artifact.display(),
                    "restored verified artifact bundle from shared store"
                );
                return Ok(true);
            }
        }
        if let Some(s3) = &self.s3 {
            if s3.restore(artifact).await? {
                return Ok(true);
            }
        }
        match &self.oci {
            Some(oci) => restore_oci_bundle(oci, artifact).await,
            None => Ok(false),
        }
    }

    pub async fn publish(&self, artifact: &Path) -> Result<(), BuildError> {
        self.ensure_ready().await?;
        if let Some(root) = &self.root {
            let Some(filename) = artifact.file_name() else {
                return Err(BuildError::new("artifact path has no filename"));
            };
            let destination = root.join(filename);
            copy_bundle(artifact, &destination).await?;
            info!(
                artifact = %artifact.display(),
                destination = %destination.display(),
                "published verified artifact bundle to shared store"
            );
        }
        if let Some(s3) = &self.s3 {
            s3.publish(artifact).await?;
        }
        if let Some(oci) = &self.oci {
            publish_oci_bundle(oci, artifact).await?;
        }
        Ok(())
    }
}

async fn publish_oci_bundle(store: &OciStore, artifact: &Path) -> Result<(), BuildError> {
    let tag = OciStore::tag_for_filename(artifact)?;
    store.push(&tag, &bundle_files(artifact)).await
}

async fn restore_oci_bundle(store: &OciStore, artifact: &Path) -> Result<bool, BuildError> {
    let tag = OciStore::tag_for_filename(artifact)?;
    let directory = tempfile::tempdir()
        .map_err(|error| BuildError::new(format!("create OCI restore directory: {error}")))?;
    if !store.pull(&tag, directory.path()).await? {
        return Ok(false);
    }
    let filename = artifact
        .file_name()
        .ok_or_else(|| BuildError::new("artifact path has no filename"))?;
    copy_bundle(&directory.path().join(filename), artifact).await?;
    Ok(true)
}

fn bundle_files(artifact: &Path) -> Vec<PathBuf> {
    [
        "",
        ".attestation.json",
        ".attestation.ed25519",
        ".cosign.sig",
    ]
    .into_iter()
    .map(|suffix| PathBuf::from(format!("{}{}", artifact.display(), suffix)))
    .filter(|path| path.exists())
    .collect()
}

impl S3Store {
    async fn ensure_ready(&self) -> Result<(), BuildError> {
        let mut command = tokio::process::Command::new("aws");
        command.args(["s3api", "head-bucket", "--bucket", &self.bucket]);
        self.apply_endpoint(&mut command);
        run_aws(command, "probe S3 bucket").await.map(|_| ())
    }

    async fn restore(&self, artifact: &Path) -> Result<bool, BuildError> {
        let Some(filename) = artifact.file_name().and_then(|value| value.to_str()) else {
            return Err(BuildError::new("artifact path has no filename"));
        };
        let mut copied = Vec::new();
        for suffix in [
            "",
            ".attestation.json",
            ".attestation.ed25519",
            ".cosign.sig",
        ] {
            let destination = PathBuf::from(format!("{}{}", artifact.display(), suffix));
            let mut command = tokio::process::Command::new("aws");
            command
                .args(["s3", "cp"])
                .arg(self.uri(&format!("{filename}{suffix}")))
                .arg(&destination);
            self.apply_endpoint(&mut command);
            match run_aws(command, "restore artifact from S3").await {
                Ok(_) => copied.push(destination),
                Err(_) if suffix.is_empty() => return Ok(false),
                Err(_) if suffix == ".cosign.sig" => {}
                Err(error) => return Err(error),
            }
        }
        info!(artifact = %artifact.display(), "restored artifact bundle from S3-compatible cache");
        Ok(true)
    }

    async fn publish(&self, artifact: &Path) -> Result<(), BuildError> {
        let Some(filename) = artifact.file_name().and_then(|value| value.to_str()) else {
            return Err(BuildError::new("artifact path has no filename"));
        };
        for suffix in [
            "",
            ".attestation.json",
            ".attestation.ed25519",
            ".cosign.sig",
        ] {
            let source = PathBuf::from(format!("{}{}", artifact.display(), suffix));
            if suffix == ".cosign.sig" && !source.exists() {
                continue;
            }
            let mut command = tokio::process::Command::new("aws");
            command
                .args(["s3", "cp"])
                .arg(&source)
                .arg(self.uri(&format!("{filename}{suffix}")));
            self.apply_endpoint(&mut command);
            run_aws(command, "publish artifact to S3").await?;
        }
        info!(artifact = %artifact.display(), "published verified artifact bundle to S3-compatible cache");
        Ok(())
    }

    fn uri(&self, filename: &str) -> String {
        if self.prefix.is_empty() {
            format!("s3://{}/{filename}", self.bucket)
        } else {
            format!("s3://{}/{}/{filename}", self.bucket, self.prefix)
        }
    }

    fn apply_endpoint(&self, command: &mut tokio::process::Command) {
        if let Some(endpoint) = &self.endpoint {
            command.args(["--endpoint-url", endpoint]);
        }
    }
}

async fn run_aws(
    mut command: tokio::process::Command,
    operation: &str,
) -> Result<std::process::Output, BuildError> {
    let output = command
        .output()
        .await
        .map_err(|e| BuildError::new(format!("execute aws CLI to {operation}: {e}")))?;
    if !output.status.success() {
        return Err(BuildError::new(format!(
            "aws CLI failed to {operation}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output)
}

async fn copy_bundle(source: &Path, destination: &Path) -> Result<(), BuildError> {
    copy_atomic(source, destination).await?;
    for suffix in [".attestation.json", ".attestation.ed25519"] {
        copy_atomic(
            Path::new(&format!("{}{}", source.display(), suffix)),
            Path::new(&format!("{}{}", destination.display(), suffix)),
        )
        .await?;
    }
    let cosign_signature = PathBuf::from(format!("{}.cosign.sig", source.display()));
    if cosign_signature.exists() {
        copy_atomic(
            &cosign_signature,
            Path::new(&format!("{}.cosign.sig", destination.display())),
        )
        .await?;
    }
    Ok(())
}

async fn copy_atomic(source: &Path, destination: &Path) -> Result<(), BuildError> {
    if let Some(parent) = destination.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|e| BuildError::new(format!("create {}: {e}", parent.display())))?;
    }
    let temporary = destination.with_extension(format!(
        "{}.tmp-{}",
        destination
            .extension()
            .and_then(|value| value.to_str())
            .unwrap_or_default(),
        Uuid::new_v4()
    ));
    tokio::fs::copy(source, &temporary)
        .await
        .map_err(|e| BuildError::new(format!("copy {}: {e}", source.display())))?;
    tokio::fs::rename(&temporary, destination)
        .await
        .map_err(|e| BuildError::new(format!("publish {}: {e}", destination.display())))
}
