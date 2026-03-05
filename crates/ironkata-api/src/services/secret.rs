use std::sync::Arc;

use tonic::{Request, Response, Status};
use zeroize::Zeroize;

use ironkata_proto::secret::secret_service_server::SecretService;
use ironkata_proto::secret::*;
use ironkata_secrets::secret::SecretManager;

pub struct SecretServiceImpl {
    manager: Arc<SecretManager>,
}

impl SecretServiceImpl {
    pub fn new(manager: Arc<SecretManager>) -> Self {
        Self { manager }
    }
}

#[tonic::async_trait]
impl SecretService for SecretServiceImpl {
    async fn create_secret(
        &self,
        request: Request<CreateSecretRequest>,
    ) -> std::result::Result<Response<CreateSecretResponse>, Status> {
        let mut req = request.into_inner();

        self.manager
            .create_secret(
                &req.tenant,
                &req.name,
                &req.value,
                req.allowed_workloads,
                req.rotation_interval_secs,
            )
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        // Zeroize value bytes from proto message.
        req.value.zeroize();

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
            .map_err(|e| match &e {
                ironkata_secrets::error::SecretsError::TokenExpired { .. } => {
                    Status::unauthenticated(e.to_string())
                }
                ironkata_secrets::error::SecretsError::TokenInvalid(_) => {
                    Status::unauthenticated(e.to_string())
                }
                ironkata_secrets::error::SecretsError::AccessDenied { .. } => {
                    Status::permission_denied(e.to_string())
                }
                ironkata_secrets::error::SecretsError::SecretNotFound { .. } => {
                    Status::not_found(e.to_string())
                }
                _ => Status::internal(e.to_string()),
            })?;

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

        self.manager
            .rotate_secret(&req.tenant, &req.name, &req.new_value)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        // Zeroize value from proto.
        req.new_value.zeroize();

        Ok(Response::new(RotateSecretResponse { success: true }))
    }

    async fn list_secrets(
        &self,
        request: Request<ListSecretsRequest>,
    ) -> std::result::Result<Response<ListSecretsResponse>, Status> {
        let req = request.into_inner();

        let summaries = self.manager.list_secrets(&req.tenant).await;

        let protos: Vec<SecretSummaryProto> = summaries
            .into_iter()
            .map(|s| SecretSummaryProto {
                name: s.name,
                tenant: s.tenant,
                allowed_workloads: s.allowed_workloads,
                last_rotated: s.last_rotated.timestamp(),
                rotation_interval_secs: s.rotation_interval_secs,
            })
            .collect();

        Ok(Response::new(ListSecretsResponse { secrets: protos }))
    }
}
