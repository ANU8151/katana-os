use clap::Subcommand;
use serde::Serialize;

use crate::client::IkataClient;
use crate::error::{IkataError, Result};
use crate::output::{self, OutputFormat, Printable};

#[derive(Subcommand)]
pub enum ResourcesCmd {
    /// Show node resource usage
    Node,

    /// Show tenant resource quota and usage
    Tenant {
        /// Tenant name
        name: String,
    },

    /// Show workload resource usage
    Workload {
        /// Workload name/ID
        name: String,

        /// Tenant name
        #[arg(long)]
        tenant: String,
    },

    /// Set tenant resource quota
    #[command(subcommand)]
    Quota(QuotaCmd),
}

#[derive(Subcommand)]
pub enum QuotaCmd {
    /// Set quota for a tenant
    Set {
        /// Tenant name
        tenant: String,

        /// Max vCPUs
        #[arg(long)]
        cpu: u32,

        /// Max memory in GiB
        #[arg(long)]
        memory: u64,

        /// Max storage in GiB
        #[arg(long, default_value = "100")]
        storage: u64,
    },
}

#[derive(Debug, Serialize)]
pub struct NodeResourceInfo {
    pub total_cpu: u32,
    pub used_cpu: f32,
    pub total_ram_gib: f64,
    pub used_ram_gib: f64,
    pub system_reserved_cpu: f32,
    pub system_reserved_ram_gib: f64,
    pub tenant_count: u32,
}

impl Printable for NodeResourceInfo {
    fn print_table(&self) {
        let cpu_pct = if self.total_cpu > 0 {
            (self.used_cpu / self.total_cpu as f32) * 100.0
        } else {
            0.0
        };
        let ram_pct = if self.total_ram_gib > 0.0 {
            (self.used_ram_gib / self.total_ram_gib) * 100.0
        } else {
            0.0
        };

        println!(
            "CPU:     {}",
            ascii_bar(
                cpu_pct as f64,
                self.used_cpu as f64,
                self.total_cpu as f64,
                "vCPU"
            )
        );
        println!(
            "RAM:     {}",
            ascii_bar(ram_pct, self.used_ram_gib, self.total_ram_gib, "GiB")
        );
        println!("Tenants: {}", self.tenant_count);
        println!(
            "Reserved: {:.1} vCPU, {:.1} GiB RAM (system)",
            self.system_reserved_cpu, self.system_reserved_ram_gib
        );
    }
}

#[derive(Debug, Serialize)]
pub struct TenantQuotaInfo {
    pub tenant_id: String,
    pub max_vcpus: u32,
    pub max_memory_mb: u64,
    pub max_storage_gib: u64,
    pub used_vcpus: f32,
    pub used_memory_mb: u64,
    pub used_storage_gib: u64,
}

impl Printable for TenantQuotaInfo {
    fn print_table(&self) {
        let cpu_pct = if self.max_vcpus > 0 {
            (self.used_vcpus / self.max_vcpus as f32) * 100.0
        } else {
            0.0
        };
        let ram_pct = if self.max_memory_mb > 0 {
            (self.used_memory_mb as f64 / self.max_memory_mb as f64) * 100.0
        } else {
            0.0
        };

        println!("Tenant: {}", self.tenant_id);
        println!(
            "CPU:     {}",
            ascii_bar(
                cpu_pct as f64,
                self.used_vcpus as f64,
                self.max_vcpus as f64,
                "vCPU"
            )
        );
        println!(
            "RAM:     {}",
            ascii_bar(
                ram_pct,
                self.used_memory_mb as f64 / 1024.0,
                self.max_memory_mb as f64 / 1024.0,
                "GiB"
            )
        );
        println!(
            "Storage: {}/{} GiB",
            self.used_storage_gib, self.max_storage_gib
        );
    }
}

#[derive(Debug, Serialize)]
pub struct WorkloadUsageInfo {
    pub workload_id: String,
    pub cpu_usage: f32,
    pub memory_used_mb: u64,
    pub memory_limit_mb: u64,
    pub storage_used_gib: u64,
}

impl Printable for WorkloadUsageInfo {
    fn print_table(&self) {
        let ram_pct = if self.memory_limit_mb > 0 {
            (self.memory_used_mb as f64 / self.memory_limit_mb as f64) * 100.0
        } else {
            0.0
        };

        println!("Workload: {}", self.workload_id);
        println!("CPU:      {:.1}%", self.cpu_usage);
        println!(
            "RAM:      {}",
            ascii_bar(
                ram_pct,
                self.memory_used_mb as f64,
                self.memory_limit_mb as f64,
                "MiB"
            )
        );
        println!("Storage:  {} GiB", self.storage_used_gib);
    }
}

pub async fn handle(cmd: ResourcesCmd, client: &mut IkataClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        ResourcesCmd::Node => {
            let resp = client
                .resource
                .get_node_resources(ironkata_proto::resource::NodeResourcesRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let info = NodeResourceInfo {
                total_cpu: resp.total_cpu,
                used_cpu: resp.used_cpu,
                total_ram_gib: resp.total_ram_gib,
                used_ram_gib: resp.used_ram_gib,
                system_reserved_cpu: resp.system_reserved_cpu,
                system_reserved_ram_gib: resp.system_reserved_ram_gib,
                tenant_count: resp.tenant_count,
            };

            output::print(&info, fmt);
        }

        ResourcesCmd::Tenant { name } => {
            let resp = client
                .resource
                .get_tenant_quota(ironkata_proto::resource::TenantQuotaRequest { tenant_id: name })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let info = TenantQuotaInfo {
                tenant_id: resp.tenant_id,
                max_vcpus: resp.max_vcpus,
                max_memory_mb: resp.max_memory_mb,
                max_storage_gib: resp.max_storage_gib,
                used_vcpus: resp.used_vcpus,
                used_memory_mb: resp.used_memory_mb,
                used_storage_gib: resp.used_storage_gib,
            };

            output::print(&info, fmt);
        }

        ResourcesCmd::Workload { name, tenant: _ } => {
            let resp = client
                .resource
                .get_workload_usage(ironkata_proto::resource::WorkloadUsageRequest {
                    workload_id: name,
                })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let info = WorkloadUsageInfo {
                workload_id: resp.workload_id,
                cpu_usage: resp.cpu_usage,
                memory_used_mb: resp.memory_used_mb,
                memory_limit_mb: resp.memory_limit_mb,
                storage_used_gib: resp.storage_used_gib,
            };

            output::print(&info, fmt);
        }

        ResourcesCmd::Quota(QuotaCmd::Set {
            tenant,
            cpu,
            memory,
            storage,
        }) => {
            client
                .resource
                .set_tenant_quota(ironkata_proto::resource::SetTenantQuotaRequest {
                    tenant_id: tenant.clone(),
                    max_vcpus: cpu,
                    max_memory_mb: memory * 1024, // GiB -> MiB
                    max_storage_gib: storage,
                })
                .await
                .map_err(IkataError::from)?;

            println!(
                "Quota set for tenant '{}': {} vCPU, {} GiB RAM, {} GiB storage",
                tenant, cpu, memory, storage
            );
        }
    }

    Ok(())
}

/// Render an ASCII progress bar.
fn ascii_bar(pct: f64, used: f64, total: f64, unit: &str) -> String {
    let width = 20;
    let filled = ((pct / 100.0) * width as f64).round() as usize;
    let filled = filled.min(width);
    let empty = width - filled;

    format!(
        "[{}{}] {:.0}% ({:.1}/{:.1} {})",
        "\u{2588}".repeat(filled),
        "\u{2591}".repeat(empty),
        pct,
        used,
        total,
        unit
    )
}
