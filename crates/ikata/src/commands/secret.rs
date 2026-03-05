use clap::Subcommand;
use serde::Serialize;

use crate::client::IkataClient;
use crate::error::Result;
use crate::output::{styled_table, OutputFormat, Printable};

use ironkata_proto::secret::*;

#[derive(Subcommand)]
pub enum SecretCmd {
    /// Create a new secret (prompts for value via hidden input)
    Create {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        name: String,
        /// Allowed workloads (comma-separated)
        #[arg(long, value_delimiter = ',')]
        workloads: Vec<String>,
        /// Rotation interval (e.g., 24h, 7d, 30d, never)
        #[arg(long, default_value = "never")]
        rotation: String,
    },

    /// List secrets for a tenant (never shows values)
    List {
        #[arg(long)]
        tenant: String,
    },

    /// Delete a secret
    Delete {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        name: String,
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },

    /// Rotate a secret (prompts for new value via hidden input)
    Rotate {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        name: String,
    },

    /// Retrieve a secret value (requires attestation token)
    Show {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        name: String,
        /// Attestation token ID
        #[arg(long)]
        token: String,
    },
}

// ── Output types ────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct SecretList {
    secrets: Vec<SecretListEntry>,
}

#[derive(Serialize)]
struct SecretListEntry {
    name: String,
    workloads: String,
    last_rotated: String,
    rotation_interval: String,
}

impl Printable for SecretList {
    fn print_table(&self) {
        let mut table = styled_table(&["NAME", "WORKLOADS", "LAST ROTATED", "ROTATION"]);
        for s in &self.secrets {
            table.add_row(vec![
                &s.name,
                &s.workloads,
                &s.last_rotated,
                &s.rotation_interval,
            ]);
        }
        println!("{table}");
    }
}

// ── Handlers ────────────────────────────────────────────────────────────────

pub async fn handle(cmd: SecretCmd, client: &mut IkataClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        SecretCmd::Create {
            tenant,
            name,
            workloads,
            rotation,
        } => {
            // Prompt for secret value via hidden input — NEVER accept as CLI arg.
            eprint!("Enter secret value for '{name}': ");
            let value = rpassword::read_password()
                .map_err(|e| crate::error::IkataError::from(e))?;

            let rotation_secs = parse_rotation(&rotation);

            client
                .secret
                .create_secret(CreateSecretRequest {
                    tenant: tenant.clone(),
                    name: name.clone(),
                    value: value.into_bytes(),
                    allowed_workloads: workloads,
                    rotation_interval_secs: rotation_secs,
                })
                .await?;

            println!("Secret '{name}' created for tenant '{tenant}'.");
            Ok(())
        }
        SecretCmd::List { tenant } => {
            let resp = client
                .secret
                .list_secrets(ListSecretsRequest {
                    tenant: tenant.clone(),
                })
                .await?
                .into_inner();

            let entries: Vec<SecretListEntry> = resp
                .secrets
                .iter()
                .map(|s| SecretListEntry {
                    name: s.name.clone(),
                    workloads: s.allowed_workloads.join(", "),
                    last_rotated: format_timestamp(s.last_rotated),
                    rotation_interval: format_duration(s.rotation_interval_secs),
                })
                .collect();

            crate::output::print(&SecretList { secrets: entries }, fmt);
            Ok(())
        }
        SecretCmd::Delete {
            tenant,
            name,
            force,
        } => {
            if !force {
                if !crate::output::confirm(&format!(
                    "Delete secret '{name}' from tenant '{tenant}'?"
                )) {
                    println!("Cancelled.");
                    return Ok(());
                }
            }

            client
                .secret
                .delete_secret(DeleteSecretRequest {
                    tenant: tenant.clone(),
                    name: name.clone(),
                })
                .await?;

            println!("Secret '{name}' deleted.");
            Ok(())
        }
        SecretCmd::Rotate { tenant, name } => {
            eprint!("Enter new value for '{name}': ");
            let new_value = rpassword::read_password()
                .map_err(|e| crate::error::IkataError::from(e))?;

            client
                .secret
                .rotate_secret(RotateSecretRequest {
                    tenant: tenant.clone(),
                    name: name.clone(),
                    new_value: new_value.into_bytes(),
                })
                .await?;

            println!("Secret '{name}' rotated.");
            Ok(())
        }
        SecretCmd::Show { tenant: _, name, token } => {
            let resp = client
                .secret
                .get_secret(GetSecretRequest {
                    token_id: token,
                    secret_name: name.clone(),
                })
                .await?
                .into_inner();

            // Print value once, then clear line from terminal scrollback.
            let value = String::from_utf8_lossy(&resp.value);
            print!("{value}");
            // Clear line after display (prevent scrollback capture).
            eprint!("\x1b[2K");
            println!();
            Ok(())
        }
    }
}

fn parse_rotation(s: &str) -> u64 {
    match s.to_lowercase().as_str() {
        "never" | "0" => 0,
        s if s.ends_with('h') => {
            s[..s.len() - 1].parse::<u64>().unwrap_or(0) * 3600
        }
        s if s.ends_with('d') => {
            s[..s.len() - 1].parse::<u64>().unwrap_or(0) * 86400
        }
        _ => s.parse().unwrap_or(0),
    }
}

fn format_timestamp(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0)
        .map(|dt| dt.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "never".to_string())
}

fn format_duration(secs: u64) -> String {
    if secs == 0 {
        return "never".to_string();
    }
    let hours = secs / 3600;
    if hours < 24 {
        format!("{hours}h")
    } else {
        format!("{}d", hours / 24)
    }
}
