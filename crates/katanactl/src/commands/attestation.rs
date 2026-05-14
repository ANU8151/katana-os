use clap::Subcommand;
use serde::Serialize;

use crate::client::KatanaClient;
use crate::error::Result;
use crate::output::{state_cell, styled_table, OutputFormat, Printable};

use katana_proto::attestation::*;

#[derive(Subcommand)]
pub enum AttestationCmd {
    /// Attestation policy management
    #[command(subcommand)]
    Policy(PolicyCmd),

    /// Get attestation status for a workload
    Status {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        workload: String,
    },

    /// Revoke an attestation token
    Revoke {
        #[arg(long)]
        token: String,
    },
}

#[derive(Subcommand)]
pub enum PolicyCmd {
    /// Set attestation policy for a workload
    Set {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        workload: String,
        /// PCR values as pcr_index=hex_value pairs
        #[arg(long = "pcr", value_parser = parse_pcr)]
        pcrs: Vec<(u32, String)>,
        /// Allowed secret names
        #[arg(long = "secrets", value_delimiter = ',')]
        secrets: Vec<String>,
    },

    /// Get attestation policy
    Get {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        workload: String,
    },

    /// List attestation policies for a tenant
    List {
        #[arg(long)]
        tenant: String,
    },

    /// Delete attestation policy
    Delete {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        workload: String,
    },
}

fn parse_pcr(s: &str) -> std::result::Result<(u32, String), String> {
    let parts: Vec<&str> = s.splitn(2, '=').collect();
    if parts.len() != 2 {
        return Err("expected format: pcr_index=hex_value".to_string());
    }
    let idx: u32 = parts[0]
        .parse()
        .map_err(|e| format!("invalid PCR index: {e}"))?;
    Ok((idx, parts[1].to_string()))
}

// ── Output types ────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct AttestationStatus {
    workload: String,
    tenant: String,
    last_attested: String,
    token_valid: bool,
    token_expires: String,
    pcr_fingerprint: String,
}

impl Printable for AttestationStatus {
    fn print_table(&self) {
        let mut table = styled_table(&["FIELD", "VALUE"]);
        table.add_row(vec!["Workload", &self.workload]);
        table.add_row(vec!["Tenant", &self.tenant]);
        table.add_row(vec!["Last Attested", &self.last_attested]);
        let valid_str = if self.token_valid { "valid" } else { "expired" };
        table.add_row(vec![
            comfy_table::Cell::new("Token Status"),
            state_cell(valid_str),
        ]);
        table.add_row(vec!["Token Expires", &self.token_expires]);
        table.add_row(vec!["PCR Fingerprint", &self.pcr_fingerprint]);
        println!("{table}");
    }
}

#[derive(Serialize)]
struct PolicyInfo {
    tenant: String,
    workload: String,
    pcrs: Vec<String>,
    secrets: Vec<String>,
    updated_at: String,
}

impl Printable for PolicyInfo {
    fn print_table(&self) {
        let mut table = styled_table(&["FIELD", "VALUE"]);
        table.add_row(vec!["Tenant", &self.tenant]);
        table.add_row(vec!["Workload", &self.workload]);
        table.add_row(vec!["Required PCRs", &self.pcrs.join(", ")]);
        table.add_row(vec!["Allowed Secrets", &self.secrets.join(", ")]);
        table.add_row(vec!["Updated At", &self.updated_at]);
        println!("{table}");
    }
}

#[derive(Serialize)]
struct PolicyList {
    policies: Vec<PolicyListEntry>,
}

#[derive(Serialize)]
struct PolicyListEntry {
    workload: String,
    pcrs: String,
    secrets: String,
    updated_at: String,
}

impl Printable for PolicyList {
    fn print_table(&self) {
        let mut table = styled_table(&["WORKLOAD", "PCRs", "SECRETS", "UPDATED"]);
        for p in &self.policies {
            table.add_row(vec![&p.workload, &p.pcrs, &p.secrets, &p.updated_at]);
        }
        println!("{table}");
    }
}

// ── Handlers ────────────────────────────────────────────────────────────────

pub async fn handle(
    cmd: AttestationCmd,
    client: &mut KatanaClient,
    fmt: OutputFormat,
) -> Result<()> {
    match cmd {
        AttestationCmd::Policy(policy_cmd) => handle_policy(policy_cmd, client, fmt).await,
        AttestationCmd::Status { tenant, workload } => {
            let resp = client
                .attestation
                .get_attestation_status(AttestationStatusRequest {
                    tenant: tenant.clone(),
                    workload: workload.clone(),
                })
                .await?
                .into_inner();

            let last_attested = if resp.last_attested_at == 0 {
                "never".to_string()
            } else {
                format_timestamp(resp.last_attested_at)
            };

            let token_expires = if resp.token_expires_at == 0 {
                "n/a".to_string()
            } else {
                format_timestamp(resp.token_expires_at)
            };

            let status = AttestationStatus {
                workload: resp.workload,
                tenant: resp.tenant,
                last_attested,
                token_valid: resp.token_valid,
                token_expires,
                pcr_fingerprint: if resp.pcr_fingerprint.is_empty() {
                    "n/a".to_string()
                } else {
                    resp.pcr_fingerprint
                },
            };

            crate::output::print(&status, fmt);
            Ok(())
        }
        AttestationCmd::Revoke { token } => {
            client
                .attestation
                .revoke_token(RevokeTokenRequest {
                    token_id: token.clone(),
                })
                .await?;

            println!("Token '{token}' revoked.");
            Ok(())
        }
    }
}

async fn handle_policy(cmd: PolicyCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        PolicyCmd::Set {
            tenant,
            workload,
            pcrs,
            secrets,
        } => {
            let required_pcrs: Vec<PcrPolicyProto> = pcrs
                .into_iter()
                .map(|(idx, hex_val)| {
                    let bytes = hex::decode(&hex_val).unwrap_or_default();
                    PcrPolicyProto {
                        pcr_index: idx,
                        expected_value: bytes,
                        description: format!("PCR[{idx}]"),
                    }
                })
                .collect();

            client
                .attestation
                .set_policy(SetPolicyRequest {
                    tenant: tenant.clone(),
                    workload: workload.clone(),
                    required_pcrs,
                    allowed_secrets: secrets,
                })
                .await?;

            println!("Policy set for {tenant}/{workload}.");
            Ok(())
        }
        PolicyCmd::Get { tenant, workload } => {
            let resp = client
                .attestation
                .get_policy(GetPolicyRequest {
                    tenant: tenant.clone(),
                    workload: workload.clone(),
                })
                .await?
                .into_inner();

            let info = PolicyInfo {
                tenant: resp.tenant,
                workload: resp.workload,
                pcrs: resp
                    .required_pcrs
                    .iter()
                    .map(|p| format!("PCR[{}]={}", p.pcr_index, hex::encode(&p.expected_value)))
                    .collect(),
                secrets: resp.allowed_secrets,
                updated_at: format_timestamp(resp.updated_at),
            };

            crate::output::print(&info, fmt);
            Ok(())
        }
        PolicyCmd::List { tenant } => {
            let resp = client
                .attestation
                .list_policies(ListPoliciesRequest {
                    tenant: tenant.clone(),
                })
                .await?
                .into_inner();

            let entries: Vec<PolicyListEntry> = resp
                .policies
                .iter()
                .map(|p| PolicyListEntry {
                    workload: p.workload.clone(),
                    pcrs: p
                        .required_pcrs
                        .iter()
                        .map(|pcr| format!("{}", pcr.pcr_index))
                        .collect::<Vec<_>>()
                        .join(","),
                    secrets: p.allowed_secrets.join(","),
                    updated_at: format_timestamp(p.updated_at),
                })
                .collect();

            crate::output::print(&PolicyList { policies: entries }, fmt);
            Ok(())
        }
        PolicyCmd::Delete { tenant, workload } => {
            client
                .attestation
                .delete_policy(DeletePolicyRequest {
                    tenant: tenant.clone(),
                    workload: workload.clone(),
                })
                .await?;

            println!("Policy deleted for {tenant}/{workload}.");
            Ok(())
        }
    }
}

fn format_timestamp(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "unknown".to_string())
}
