use std::collections::HashMap;
use std::sync::Arc;

use serde::Serialize;
use tokio::sync::RwLock;
use tracing::{error, info};
use uuid::Uuid;

use crate::AppState;

#[derive(Clone)]
pub struct JobStore {
    jobs: Arc<RwLock<HashMap<String, BuildJob>>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuildJob {
    pub id: String,
    pub schematic_id: String,
    pub version: String,
    pub format: String,
    pub status: JobStatus,
    pub artifact_url: Option<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize)]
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
        }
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
        let jobs = self.clone();
        let job_id = job.id.clone();
        tokio::spawn(async move {
            jobs.set_running(&job_id).await;
            let Some(job) = jobs.get(&job_id).await else {
                return;
            };
            info!(job_id, schematic_id = %job.schematic_id, image_format = %job.format, "factory build job started");
            match crate::build_artifact_cached(&state, &job.schematic_id, &job.format).await {
                Ok(_) => {
                    let url = format!(
                        "/api/v1/image/{}/{}/{}",
                        job.schematic_id, job.version, job.format
                    );
                    jobs.set_completed(&job_id, url).await;
                    info!(job_id, "factory build job completed");
                }
                Err(error) => {
                    error!(job_id, error = %error.message, "factory build job failed");
                    jobs.set_failed(&job_id, error.message).await;
                }
            }
        });
        job
    }

    pub async fn get(&self, id: &str) -> Option<BuildJob> {
        self.jobs.read().await.get(id).cloned()
    }

    async fn set_running(&self, id: &str) {
        if let Some(job) = self.jobs.write().await.get_mut(id) {
            job.status = JobStatus::Running;
        }
    }

    async fn set_completed(&self, id: &str, artifact_url: String) {
        if let Some(job) = self.jobs.write().await.get_mut(id) {
            job.status = JobStatus::Completed;
            job.artifact_url = Some(artifact_url);
        }
    }

    async fn set_failed(&self, id: &str, error: String) {
        if let Some(job) = self.jobs.write().await.get_mut(id) {
            job.status = JobStatus::Failed;
            job.error = Some(error);
        }
    }
}
