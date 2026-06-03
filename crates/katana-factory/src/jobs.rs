use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::{error, info};
use uuid::Uuid;

use crate::AppState;

#[derive(Clone)]
pub struct JobStore {
    jobs: Arc<RwLock<HashMap<String, BuildJob>>>,
    root: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BuildJob {
    pub id: String,
    pub schematic_id: String,
    pub version: String,
    pub format: String,
    pub status: JobStatus,
    pub artifact_url: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum JobStatus {
    Queued,
    Running,
    Completed,
    Failed,
}

impl JobStore {
    pub fn new() -> Self {
        Self {
            jobs: Arc::new(RwLock::new(HashMap::new())),
            root: std::env::var("KATANA_FACTORY_JOB_STORE_DIR")
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(PathBuf::from),
        }
    }

    pub fn configured(&self) -> bool {
        self.root.is_some()
    }

    pub fn start_worker(&self, state: AppState) {
        let jobs = self.clone();
        tokio::spawn(async move {
            loop {
                if let Err(error) = jobs.process_queued(&state).await {
                    error!(%error, "factory distributed job worker scan failed");
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    pub async fn submit(
        &self,
        state: AppState,
        schematic_id: String,
        version: String,
        format: String,
    ) -> BuildJob {
        let job = BuildJob {
            id: Uuid::new_v4().to_string(),
            schematic_id,
            version,
            format,
            status: JobStatus::Queued,
            artifact_url: None,
            error: None,
        };
        self.jobs.write().await.insert(job.id.clone(), job.clone());
        self.persist(&job).await;
        let jobs = self.clone();
        let job_id = job.id.clone();
        tokio::spawn(async move { jobs.process_job(&state, &job_id).await });
        job
    }

    pub async fn get(&self, id: &str) -> Option<BuildJob> {
        if let Some(root) = &self.root {
            if let Ok(bytes) = tokio::fs::read(root.join(format!("{id}.json"))).await {
                let job: BuildJob = serde_json::from_slice(&bytes).ok()?;
                self.jobs.write().await.insert(id.to_string(), job.clone());
                return Some(job);
            }
        }
        self.jobs.read().await.get(id).cloned()
    }

    async fn process_queued(&self, state: &AppState) -> anyhow::Result<()> {
        let Some(root) = &self.root else {
            return Ok(());
        };
        let mut entries = match tokio::fs::read_dir(root).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        while let Some(entry) = entries.next_entry().await? {
            let Some(id) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .map(str::to_string)
            else {
                continue;
            };
            if self
                .get(&id)
                .await
                .is_some_and(|job| matches!(job.status, JobStatus::Queued | JobStatus::Running))
            {
                self.process_job(state, &id).await;
            }
        }
        Ok(())
    }

    async fn process_job(&self, state: &AppState, id: &str) {
        let Some(_lease) = self.claim(id).await else {
            return;
        };
        self.set_running(id).await;
        let Some(job) = self.get(id).await else {
            return;
        };
        info!(job_id = id, schematic_id = %job.schematic_id, image_format = %job.format, "factory build job started");
        match crate::build_artifact_cached(state, &job.schematic_id, &job.version, &job.format)
            .await
        {
            Ok(_) => {
                let url = format!(
                    "/api/v1/image/{}/{}/{}",
                    job.schematic_id, job.version, job.format
                );
                self.set_completed(id, url).await;
                info!(job_id = id, "factory build job completed");
            }
            Err(error) => {
                error!(job_id = id, error = %error.message, "factory build job failed");
                self.set_failed(id, error.message).await;
            }
        }
    }

    async fn claim(&self, id: &str) -> Option<JobLease> {
        let Some(root) = &self.root else {
            return Some(JobLease { path: None });
        };
        let leases = root.join(".leases");
        tokio::fs::create_dir_all(&leases).await.ok()?;
        let path = leases.join(id);
        if tokio::fs::create_dir(&path).await.is_err() {
            let ttl = std::env::var("KATANA_FACTORY_JOB_LEASE_TTL_SECONDS")
                .ok()
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or(900);
            let stale = tokio::fs::metadata(&path)
                .await
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(ttl));
            if !stale || tokio::fs::remove_dir(&path).await.is_err() {
                return None;
            }
            tokio::fs::create_dir(&path).await.ok()?;
            info!(job_id = id, ttl, "reclaimed stale factory build lease");
        }
        Some(JobLease { path: Some(path) })
    }

    async fn set_running(&self, id: &str) {
        self.update(id, |job| job.status = JobStatus::Running).await;
    }

    async fn set_completed(&self, id: &str, artifact_url: String) {
        self.update(id, |job| {
            job.status = JobStatus::Completed;
            job.artifact_url = Some(artifact_url);
        })
        .await;
    }

    async fn set_failed(&self, id: &str, error: String) {
        self.update(id, |job| {
            job.status = JobStatus::Failed;
            job.error = Some(error);
        })
        .await;
    }

    async fn update(&self, id: &str, update: impl FnOnce(&mut BuildJob)) {
        let Some(mut job) = self.get(id).await else {
            return;
        };
        update(&mut job);
        self.jobs.write().await.insert(id.to_string(), job.clone());
        self.persist(&job).await;
    }

    async fn persist(&self, job: &BuildJob) {
        let Some(root) = &self.root else {
            return;
        };
        if let Err(error) = persist_job(root, job).await {
            error!(job_id = %job.id, %error, "failed to persist factory build job");
        }
    }
}

struct JobLease {
    path: Option<PathBuf>,
}

impl Drop for JobLease {
    fn drop(&mut self) {
        if let Some(path) = &self.path {
            let _ = std::fs::remove_dir(path);
        }
    }
}

async fn persist_job(root: &std::path::Path, job: &BuildJob) -> anyhow::Result<()> {
    tokio::fs::create_dir_all(root).await?;
    let destination = root.join(format!("{}.json", job.id));
    let temporary = root.join(format!(".{}.tmp-{}", job.id, Uuid::new_v4()));
    tokio::fs::write(&temporary, serde_json::to_vec_pretty(job)?).await?;
    tokio::fs::rename(temporary, destination).await?;
    Ok(())
}
