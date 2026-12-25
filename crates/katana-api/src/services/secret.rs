use std::sync::Arc;

use tonic::{Request, Response, Status};
use zeroize::Zeroize;

use katana_proto::secret::secret_service_server::SecretService;
use katana_proto::secret::*;
use katana_secrets::{error::SecretsError, secret::SecretManager};

pub struct SecretServiceImpl {
    manager: Arc<SecretManager>,
    runtime: Arc<katana_runtime::RuntimeManager>,
}

impl SecretServiceImpl {
    pub fn new(manager: Arc<SecretManager>, runtime: Arc<katana_runtime::RuntimeManager>) -> Self {
        Self { manager, runtime }
    }
}

pub(super) fn secret_status(error: SecretsError) -> Status {
    let message = error.to_string();
    match error {
        SecretsError::SealingUnavailable => Status::failed_precondition(message),
        SecretsError::InvalidSecretName => Status::invalid_argument(message),
        SecretsError::TokenExpired { .. } | SecretsError::TokenInvalid(_) => {
            Status::unauthenticated(message)
        }
        SecretsError::AccessDenied { .. } => Status::permission_denied(message),
        SecretsError::SecretNotFound { .. } => Status::not_found(message),
        _ => Status::internal(message),
    }
}

#[tonic::async_trait]
impl SecretService for SecretServiceImpl {
    async fn create_secret(
        &self,
        request: Request<CreateSecretRequest>,
    ) -> std::result::Result<Response<CreateSecretResponse>, Status> {
        let mut req = request.into_inner();

        let result = self
            .manager
            .create_secret(
                &req.tenant,
                &req.name,
                &req.value,
                req.allowed_workloads,
                req.rotation_interval_secs,
            )
            .await;
        req.value.zeroize();
        result.map_err(secret_status)?;

        Ok(Response::new(CreateSecretResponse {
            success: true,
            secret_id: String::new(),
        }))
    }

    async fn get_secret(
        &self,
        request: Request<GetSecretRequest>,
    ) -> std::result::Result<Response<GetSecretResponse>, Status> {
        let req = request.into_inner();

        let secret_value = self
            .manager
            .get_secret(&req.token_id, &req.secret_name)
            .await
            .map_err(secret_status)?;

        // Copy value to response bytes. SecretValue will be dropped and zeroized.
        let response_bytes = secret_value.as_bytes().to_vec();
        // secret_value drops here → ZeroizeOnDrop clears the string.

        Ok(Response::new(GetSecretResponse {
            value: response_bytes,
            expires_at: 0, // caller should track token expiry
        }))
    }

    async fn delete_secret(
        &self,
        request: Request<DeleteSecretRequest>,
    ) -> std::result::Result<Response<DeleteSecretResponse>, Status> {
        let req = request.into_inner();

        self.manager
            .delete_secret(&req.tenant, &req.name)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(DeleteSecretResponse { success: true }))
    }

    async fn rotate_secret(
        &self,
        request: Request<RotateSecretRequest>,
    ) -> std::result::Result<Response<RotateSecretResponse>, Status> {
        let mut req = request.into_inner();

        let result = self
            .manager
            .rotate_secret(&req.tenant, &req.name, &req.new_value)
            .await;
        req.new_value.zeroize();
        result.map_err(secret_status)?;

        Ok(Response::new(RotateSecretResponse { success: true }))
    }

    async fn list_secrets(
        &self,
        request: Request<ListSecretsRequest>,
    ) -> std::result::Result<Response<ListSecretsResponse>, Status> {
        let req = request.into_inner();

        let bindings = self.runtime.secret_bindings(&req.tenant).await;
        let summaries = self.manager.list_secrets(&req.tenant).await;

        let protos = secret_summaries(summaries, bindings);
        Ok(Response::new(ListSecretsResponse { secrets: protos }))
    }
}

fn secret_summaries(
    summaries: Vec<katana_secrets::secret::SecretSummary>,
    mut bindings: std::collections::HashMap<String, Vec<String>>,
) -> Vec<SecretSummaryProto> {
    summaries
        .into_iter()
        .map(|s| SecretSummaryProto {
            bound_workloads: bindings.remove(&s.name).unwrap_or_default(),
            name: s.name,
            tenant: s.tenant,
            allowed_workloads: s.allowed_workloads,
            last_rotated: s.last_rotated.timestamp(),
            rotation_interval_secs: s.rotation_interval_secs,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_reports_references_independently_of_secret_acl() {
        let summary = katana_secrets::secret::SecretSummary {
            name: "pass".into(),
            tenant: "team".into(),
            allowed_workloads: vec!["db".into(), "unused".into()],
            last_rotated: chrono::Utc::now(),
            rotation_interval_secs: 0,
        };
        let bindings = std::collections::HashMap::from([("pass".into(), vec!["db".into()])]);
        let list = secret_summaries(vec![summary], bindings);
        assert_eq!(list[0].bound_workloads, ["db"]);
        assert_eq!(list[0].allowed_workloads, ["db", "unused"]);
    }

    #[test]
    fn unavailable_secret_sealing_returns_failed_precondition() {
        let status = secret_status(SecretsError::SealingUnavailable);
        assert_eq!(status.code(), tonic::Code::FailedPrecondition);
        assert!(status.message().contains("/dev/tpmrm0"));
    }
}
