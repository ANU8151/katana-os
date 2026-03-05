use std::collections::HashMap;
use std::sync::Arc;

use tonic::{Request, Response, Status};

use ironkata_proto::attestation::attestation_service_server::AttestationService;
use ironkata_proto::attestation::*;
use ironkata_secrets::attestation::{AttestationVerifier, TpmQuote};
use ironkata_secrets::config::SecretsConfig;
use ironkata_secrets::policy::PolicyStore;

pub struct AttestationServiceImpl {
    verifier: Arc<AttestationVerifier>,
    policy_store: Arc<PolicyStore>,
    config: SecretsConfig,
}

impl AttestationServiceImpl {
    pub fn new(
        verifier: Arc<AttestationVerifier>,
        policy_store: Arc<PolicyStore>,
        config: SecretsConfig,
    ) -> Self {
        Self {
            verifier,
            policy_store,
            config,
        }
    }
}

#[tonic::async_trait]
impl AttestationService for AttestationServiceImpl {
    async fn attest(
        &self,
        request: Request<AttestRequest>,
    ) -> std::result::Result<Response<AttestResponse>, Status> {
        let req = request.into_inner();

        // Parse PCR values from proto map.
        let mut pcr_values: HashMap<u32, [u8; 32]> = HashMap::new();
        for (idx, val) in &req.pcr_values {
            if val.len() != 32 {
                return Err(Status::invalid_argument(format!(
                    "PCR[{idx}] value must be 32 bytes, got {}",
                    val.len()
                )));
            }
            let mut arr = [0u8; 32];
            arr.copy_from_slice(val);
            pcr_values.insert(*idx, arr);
        }

        let quote = TpmQuote {
            workload_id: req.workload_id,
            tenant: req.tenant,
            vm_id: req.vm_id,
            pcr_values,
            quote_blob: req.quote_blob,
            signature: req.signature,
            ak_cert_pem: req.ak_cert_pem,
        };

        let token = self
            .verifier
            .verify_and_issue(quote, &self.config)
            .await
            .map_err(|e| Status::permission_denied(e.to_string()))?;

        Ok(Response::new(AttestResponse {
            token_id: token.id,
            expires_at: token.expires_at.timestamp(),
            tenant: token.tenant,
            workload: token.workload,
        }))
    }

    async fn revoke_token(
        &self,
        request: Request<RevokeTokenRequest>,
    ) -> std::result::Result<Response<RevokeTokenResponse>, Status> {
        let req = request.into_inner();

        self.verifier
            .revoke_token(&req.token_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(RevokeTokenResponse { success: true }))
    }

    async fn get_attestation_status(
        &self,
        request: Request<AttestationStatusRequest>,
    ) -> std::result::Result<Response<AttestationStatusResponse>, Status> {
        let req = request.into_inner();

        // Check if there's an active token for this workload.
        let mut last_attested: i64 = 0;
        let mut token_valid = false;
        let mut token_expires: i64 = 0;
        let mut pcr_fp = String::new();

        if let Some(token) = self
            .verifier
            .token_cache
            .find_by_workload(&req.tenant, &req.workload)
            .await
        {
            let now = chrono::Utc::now();
            last_attested = token.issued_at.timestamp();
            token_valid = token.expires_at > now;
            token_expires = token.expires_at.timestamp();
            pcr_fp = hex::encode(&token.pcr_fingerprint[..8]);
        }

        Ok(Response::new(AttestationStatusResponse {
            workload: req.workload,
            tenant: req.tenant,
            last_attested_at: last_attested,
            token_valid,
            token_expires_at: token_expires,
            pcr_fingerprint: pcr_fp,
        }))
    }

    async fn set_policy(
        &self,
        request: Request<SetPolicyRequest>,
    ) -> std::result::Result<Response<SetPolicyResponse>, Status> {
        let req = request.into_inner();

        let required_pcrs: Vec<ironkata_secrets::policy::PcrPolicy> = req
            .required_pcrs
            .into_iter()
            .map(|p| {
                let mut expected = [0u8; 32];
                let len = p.expected_value.len().min(32);
                expected[..len].copy_from_slice(&p.expected_value[..len]);

                ironkata_secrets::policy::PcrPolicy {
                    pcr_index: p.pcr_index,
                    expected_value: expected,
                    description: p.description,
                }
            })
            .collect();

        let now = chrono::Utc::now();
        let policy = ironkata_secrets::policy::WorkloadPolicy {
            tenant: req.tenant,
            workload: req.workload,
            required_pcrs,
            allowed_secrets: req.allowed_secrets,
            created_at: now,
            updated_at: now,
        };

        self.policy_store
            .set_policy(policy)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(SetPolicyResponse { success: true }))
    }

    async fn get_policy(
        &self,
        request: Request<GetPolicyRequest>,
    ) -> std::result::Result<Response<GetPolicyResponse>, Status> {
        let req = request.into_inner();

        let policy = self
            .policy_store
            .get_policy(&req.tenant, &req.workload)
            .await
            .map_err(|e| Status::not_found(e.to_string()))?;

        Ok(Response::new(policy_to_proto(&policy)))
    }

    async fn list_policies(
        &self,
        request: Request<ListPoliciesRequest>,
    ) -> std::result::Result<Response<ListPoliciesResponse>, Status> {
        let req = request.into_inner();

        let policies = self.policy_store.list_policies(&req.tenant).await;
        let protos: Vec<GetPolicyResponse> = policies.iter().map(policy_to_proto).collect();

        Ok(Response::new(ListPoliciesResponse { policies: protos }))
    }

    async fn delete_policy(
        &self,
        request: Request<DeletePolicyRequest>,
    ) -> std::result::Result<Response<DeletePolicyResponse>, Status> {
        let req = request.into_inner();

        self.policy_store
            .delete_policy(&req.tenant, &req.workload)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(DeletePolicyResponse { success: true }))
    }
}

fn policy_to_proto(policy: &ironkata_secrets::policy::WorkloadPolicy) -> GetPolicyResponse {
    GetPolicyResponse {
        tenant: policy.tenant.clone(),
        workload: policy.workload.clone(),
        required_pcrs: policy
            .required_pcrs
            .iter()
            .map(|p| PcrPolicyProto {
                pcr_index: p.pcr_index,
                expected_value: p.expected_value.to_vec(),
                description: p.description.clone(),
            })
            .collect(),
        allowed_secrets: policy.allowed_secrets.clone(),
        created_at: policy.created_at.timestamp(),
        updated_at: policy.updated_at.timestamp(),
    }
}
