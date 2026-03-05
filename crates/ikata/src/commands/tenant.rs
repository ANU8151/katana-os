use clap::Subcommand;
use serde::Serialize;

use crate::client::IkataClient;
use crate::error::{IkataError, Result};
use crate::output::{self, OutputFormat, Printable};

#[derive(Subcommand)]
pub enum TenantCmd {
    /// Create a tenant from YAML spec
    Create {
        /// Path to tenant YAML file
        #[arg(short, long)]
        file: String,
    },

    /// List all tenants
    List,

    /// Delete a tenant
    Delete {
        /// Tenant name
        name: String,

        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },

    /// Show detailed tenant status
    Status {
        /// Tenant name
        name: String,
    },

    /// Rotate tenant encryption key
    RotateKey {
        /// Tenant name
        name: String,

        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Serialize)]
pub struct TenantListEntry {
    pub name: String,
    pub vm_count: u32,
    pub network: String,
    pub cpu_pct: String,
    pub ram: String,
    pub storage: String,
    pub health: String,
}

#[derive(Debug, Serialize)]
pub struct TenantList(pub Vec<TenantListEntry>);

impl Printable for TenantList {
    fn print_table(&self) {
        let mut table = output::styled_table(&["NAME", "VMs", "NETWORK", "CPU%", "RAM", "STORAGE", "HEALTH"]);
        for t in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&t.name),
                comfy_table::Cell::new(t.vm_count),
                output::ip_cell(&t.network),
                comfy_table::Cell::new(&t.cpu_pct),
                comfy_table::Cell::new(&t.ram),
                comfy_table::Cell::new(&t.storage),
                output::state_cell(&t.health),
            ]);
        }
        println!("{table}");
    }
}

#[derive(Debug, Serialize)]
pub struct TenantStatusInfo {
    pub tenant_id: String,
    pub name: String,
    pub network_cidr: String,
    pub vm_count: u32,
    pub cpu_used: f32,
    pub ram_used_gib: f64,
    pub storage_used_gib: f64,
    pub health: String,
}

impl Printable for TenantStatusInfo {
    fn print_table(&self) {
        let mut table = output::styled_table(&["FIELD", "VALUE"]);
        table.add_row(vec!["Tenant ID", &self.tenant_id]);
        table.add_row(vec!["Name", &self.name]);
        table.add_row(vec!["Network CIDR", &self.network_cidr]);
        table.add_row(vec!["VM Count", &self.vm_count.to_string()]);
        table.add_row(vec!["CPU Used", &format!("{:.1}%", self.cpu_used)]);
        table.add_row(vec!["RAM Used", &format!("{:.1} GiB", self.ram_used_gib)]);
        table.add_row(vec!["Storage Used", &format!("{:.1} GiB", self.storage_used_gib)]);
        table.add_row(vec!["Health", &self.health]);
        println!("{table}");
    }
}

pub async fn handle(cmd: TenantCmd, client: &mut IkataClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        TenantCmd::Create { file } => {
            let yaml = std::fs::read_to_string(&file).map_err(|e| IkataError::InvalidFile {
                path: file.into(),
                reason: e.to_string(),
            })?;

            // Parse tenant YAML to extract fields.
            let doc: serde_yaml::Value = serde_yaml::from_str(&yaml).map_err(|e| {
                IkataError::InvalidFile {
                    path: "(stdin)".into(),
                    reason: format!("YAML parse: {e}"),
                }
            })?;

            let name = doc["name"].as_str().unwrap_or("").to_string();
            let network_cidr = doc["network_cidr"].as_str().unwrap_or("").to_string();
            let max_vcpus = doc["max_vcpus"].as_u64().unwrap_or(4) as u32;
            let max_memory_mb = doc["max_memory_mb"].as_u64().unwrap_or(8192);
            let max_storage_gib = doc["max_storage_gib"].as_u64().unwrap_or(100);

            let resp = client
                .tenant
                .create_tenant(ironkata_proto::tenant::CreateTenantRequest {
                    name: name.clone(),
                    network_cidr,
                    max_vcpus,
                    max_memory_mb,
                    max_storage_gib,
                })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            println!("Tenant '{}' created (id: {})", name, resp.tenant_id);
        }

        TenantCmd::List => {
            let resp = client
                .tenant
                .list_tenants(ironkata_proto::tenant::ListTenantsRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let entries: Vec<TenantListEntry> = resp
                .tenants
                .iter()
                .map(|t| {
                    let health_str = match t.health {
                        0 => "Healthy",
                        1 => "Degraded",
                        2 => "Failed",
                        _ => "Unknown",
                    };
                    TenantListEntry {
                        name: t.name.clone(),
                        vm_count: t.vm_count,
                        network: t.network_cidr.clone(),
                        cpu_pct: format!("{:.1}%", t.cpu_used),
                        ram: format!("{:.1} GiB", t.ram_used_gib),
                        storage: format!("{:.1} GiB", t.storage_used_gib),
                        health: health_str.to_string(),
                    }
                })
                .collect();

            output::print(&TenantList(entries), fmt);
        }

        TenantCmd::Delete { name, force } => {
            if !force && !output::confirm(&format!("Delete tenant '{name}'?")) {
                println!("Aborted.");
                return Ok(());
            }

            client
                .tenant
                .delete_tenant(ironkata_proto::tenant::DeleteTenantRequest {
                    tenant_id: name.clone(),
                    force,
                })
                .await
                .map_err(IkataError::from)?;

            println!("Tenant '{name}' deleted.");
        }

        TenantCmd::Status { name } => {
            let resp = client
                .tenant
                .get_tenant_status(ironkata_proto::tenant::GetTenantStatusRequest {
                    tenant_id: name,
                })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            if let Some(status) = resp.status {
                let health_str = match status.health {
                    0 => "Healthy",
                    1 => "Degraded",
                    2 => "Failed",
                    _ => "Unknown",
                };
                let info = TenantStatusInfo {
                    tenant_id: status.tenant_id,
                    name: status.name,
                    network_cidr: status.network_cidr,
                    vm_count: status.vm_count,
                    cpu_used: status.cpu_used,
                    ram_used_gib: status.ram_used_gib,
                    storage_used_gib: status.storage_used_gib,
                    health: health_str.to_string(),
                };
                output::print(&info, fmt);
            } else {
                println!("No status available.");
            }
        }

        TenantCmd::RotateKey { name, force } => {
            if !force
                && !output::confirm(
                    "This will re-encrypt all tenant volumes. Continue?",
                )
            {
                println!("Aborted.");
                return Ok(());
            }

            client
                .tenant
                .rotate_tenant_key(ironkata_proto::tenant::RotateTenantKeyRequest {
                    tenant_id: name.clone(),
                })
                .await
                .map_err(IkataError::from)?;

            println!("Tenant key rotated for '{name}'.");
        }
    }

    Ok(())
}
