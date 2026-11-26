use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Subcommand;
use katana_proto::workload::{ListWorkloadsRequest, WorkloadInfo, WorkloadStatsEvent};
use serde::Serialize;
use uuid::Uuid;

use crate::client::KatanaClient;
use crate::error::{KatanaError, Result};
use crate::output::{self, OutputFormat, Printable};

#[derive(Subcommand)]
pub enum WorkloadCmd {
    /// Create a workload from YAML spec
    Create {
        /// Path to workload YAML file
        #[arg(short, long)]
        file: String,

        /// Tenant name
        #[arg(long)]
        tenant: Option<String>,
    },

    /// List workloads
    List {
        /// Filter by tenant
        #[arg(long)]
        tenant: Option<String>,
    },

    /// Delete a workload
    Delete {
        /// Workload name/ID
        name: String,

        /// Limit workload name lookup to this tenant
        #[arg(long)]
        tenant: Option<String>,

        /// Skip confirmation
        #[arg(long)]
        force: bool,
    },

    /// Stream workload resource stats
    Stats {
        /// Workload name/ID
        name: String,

        /// Limit workload name lookup to this tenant
        #[arg(long)]
        tenant: Option<String>,

        /// Update interval in seconds
        #[arg(long, default_value = "2")]
        interval: u32,
    },

    /// Execute a command inside a workload
    Exec {
        /// Workload name/ID
        name: String,

        /// Limit workload name lookup to this tenant
        #[arg(long)]
        tenant: Option<String>,

        /// Command and arguments
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
}

#[derive(Debug, Serialize)]
pub struct WorkloadListEntry {
    pub name: String,
    pub tenant: String,
    pub state: String,
    pub vcpus: u32,
    pub ram: String,
    pub tier: String,
    pub vsock_cid: String,
    pub age: String,
    pub id: String,
}

#[derive(Debug, Serialize)]
pub struct WorkloadList(pub Vec<WorkloadListEntry>);

impl Printable for WorkloadList {
    fn print_table(&self) {
        let mut table = output::styled_table(&[
            "NAME",
            "TENANT",
            "STATE",
            "vCPUs",
            "RAM",
            "TIER",
            "VSOCK CID",
            "AGE",
            "ID",
        ]);
        for w in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&w.name),
                comfy_table::Cell::new(&w.tenant),
                output::state_cell(&w.state),
                comfy_table::Cell::new(w.vcpus),
                comfy_table::Cell::new(&w.ram),
                comfy_table::Cell::new(&w.tier),
                comfy_table::Cell::new(&w.vsock_cid),
                comfy_table::Cell::new(&w.age),
                comfy_table::Cell::new(&w.id),
            ]);
        }
        println!("{table}");
    }
}

pub async fn handle(cmd: WorkloadCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        WorkloadCmd::Create { file, tenant } => {
            let yaml = std::fs::read_to_string(&file).map_err(|e| KatanaError::InvalidFile {
                path: file.into(),
                reason: e.to_string(),
            })?;

            let doc: serde_yaml::Value =
                serde_yaml::from_str(&yaml).map_err(|e| KatanaError::InvalidFile {
                    path: "(stdin)".into(),
                    reason: format!("YAML parse: {e}"),
                })?;

            let name = doc["name"].as_str().unwrap_or("").to_string();
            let tenant_name = tenant
                .or_else(|| doc["tenant"].as_str().map(String::from))
                .unwrap_or_default();
            let image = doc["image"].as_str().unwrap_or("").to_string();
            let command: Vec<String> = doc["command"]
                .as_sequence()
                .map(|s| {
                    s.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();

            let env: HashMap<String, String> = doc["env"]
                .as_mapping()
                .map(|m| {
                    m.iter()
                        .filter_map(|(k, v)| {
                            Some((k.as_str()?.to_string(), v.as_str()?.to_string()))
                        })
                        .collect()
                })
                .unwrap_or_default();

            let tier = match doc["tier"]
                .as_str()
                .unwrap_or("guaranteed")
                .to_lowercase()
                .as_str()
            {
                "burstable" => 1,
                "besteffort" | "best_effort" => 2,
                _ => 0,
            };

            let resources = doc
                .get("resources")
                .map(|r| katana_proto::workload::KataResources {
                    vcpus: r["vcpus"].as_u64().unwrap_or(1) as u32,
                    memory_mb_min: r["memory_mb_min"].as_u64().unwrap_or(256),
                    memory_mb_max: r["memory_mb_max"].as_u64().unwrap_or(256),
                    hugepages: r["hugepages"].as_bool().unwrap_or(false),
                    balloon: r["balloon"].as_bool().unwrap_or(false),
                });

            let storage_mounts = doc["storage_mounts"]
                .as_sequence()
                .map(|mounts| {
                    mounts
                        .iter()
                        .filter_map(|mount| {
                            let volume_id = mount["volume_id"].as_str()?.to_string();
                            Some(katana_proto::workload::StorageMount {
                                volume_id,
                                mount_path: mount["mount_path"].as_str().unwrap_or("").to_string(),
                                read_only: mount["read_only"].as_bool().unwrap_or(false),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();

            let ports: Vec<String> = if doc["ports"].is_null() {
                Vec::new()
            } else {
                serde_yaml::from_value(doc["ports"].clone())
                    .map_err(|error| KatanaError::Other(format!("ports: {error}")))?
            };
            katana_common::workload_ports::parse_published_ports(&ports)
                .map_err(KatanaError::Other)?;

            let resp = client
                .workload
                .create_workload(katana_proto::workload::CreateWorkloadRequest {
                    name: name.clone(),
                    tenant: tenant_name,
                    image,
                    command,
                    env,
                    tier,
                    resources,
                    storage_mounts,
                    ports,
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            println!("{}", resp.workload_id);
        }

        WorkloadCmd::List { tenant } => {
            let workloads = list_workloads(client, tenant.as_deref()).await?;

            let now_since_epoch = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let entries: Vec<WorkloadListEntry> = workloads
                .into_iter()
                .map(|w| {
                    let state_str = workload_state_label(w.state);
                    let tier_str = match w.resources.as_ref().map(|_| 0).unwrap_or(0) {
                        1 => "Burstable",
                        2 => "BestEffort",
                        _ => "Guaranteed",
                    };
                    let (vcpus, ram) = w
                        .resources
                        .as_ref()
                        .map(|r| (r.vcpus, format!("{} MiB", r.memory_mb_max)))
                        .unwrap_or((0, "n/a".to_string()));

                    WorkloadListEntry {
                        name: w.name,
                        tenant: w.tenant,
                        state: state_str.to_string(),
                        vcpus,
                        ram,
                        tier: tier_str.to_string(),
                        vsock_cid: "n/a".to_string(),
                        age: format_age_ns(w.created_at_ns, now_since_epoch),
                        id: w.workload_id,
                    }
                })
                .collect();

            output::print(&WorkloadList(entries), fmt);
        }

        WorkloadCmd::Delete {
            name,
            tenant,
            force,
        } => {
            let workload_id = resolve_workload_id(client, &name, tenant.as_deref()).await?;
            if !force {
                let target = if workload_id == name {
                    name.clone()
                } else {
                    format!("{name} ({workload_id})")
                };
                if !output::confirm(&format!("Delete workload '{target}'?")) {
                    println!("Aborted.");
                    return Ok(());
                }
            }

            client
                .workload
                .delete_workload(katana_proto::workload::DeleteWorkloadRequest {
                    workload_id,
                    force,
                })
                .await
                .map_err(KatanaError::from)?;

            println!("Workload '{name}' deleted.");
        }

        WorkloadCmd::Stats {
            name,
            tenant,
            interval,
        } => {
            let workload_id = resolve_workload_id(client, &name, tenant.as_deref()).await?;
            let mut stream = client
                .workload
                .get_workload_stats(katana_proto::workload::WorkloadStatsRequest {
                    workload_id,
                    interval_ms: interval.saturating_mul(1000),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        let Some(event) = msg.map_err(KatanaError::from)? else { break; };
                        let line = format_stats(&event, fmt)?;
                        use std::io::Write;
                        let mut out = std::io::stdout().lock();
                        out.write_all(line.as_bytes())?;
                        out.flush()?;
                    }
                    _ = &mut ctrl_c => break,
                }
            }
        }

        WorkloadCmd::Exec {
            name,
            tenant,
            command,
        } => {
            let workload_id = resolve_workload_id(client, &name, tenant.as_deref()).await?;
            let mut stream = client
                .workload
                .exec_in_workload(katana_proto::workload::ExecRequest {
                    workload_id,
                    command,
                    tty: true,
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let mut exit_code = 0i32;

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => {
                                use std::io::Write;
                                if !event.stdout.is_empty() {
                                    let _ = std::io::stdout().write_all(&event.stdout);
                                    let _ = std::io::stdout().flush();
                                }
                                if !event.stderr.is_empty() {
                                    let _ = std::io::stderr().write_all(&event.stderr);
                                    let _ = std::io::stderr().flush();
                                }
                                if event.exited {
                                    exit_code = event.exit_code;
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(e) => {
                                eprintln!("Stream error: {e}");
                                exit_code = 1;
                                break;
                            }
                        }
                    }
                    _ = &mut ctrl_c => {
                        break;
                    }
                }
            }

            if exit_code != 0 {
                std::process::exit(exit_code);
            }
        }
    }

    Ok(())
}

#[derive(Serialize)]
struct StatsSample<'a> {
    workload_id: &'a str,
    cpu_usage_pct: f32,
    memory_used_mb: u64,
    memory_limit_mb: u64,
    disk_read_bytes: u64,
    disk_write_bytes: u64,
    net_rx_bytes: u64,
    net_tx_bytes: u64,
    timestamp_ns: u64,
}

fn format_stats(event: &WorkloadStatsEvent, format: OutputFormat) -> Result<String> {
    let sample = StatsSample {
        workload_id: &event.workload_id,
        cpu_usage_pct: event.cpu_usage_pct,
        memory_used_mb: event.memory_used_mb,
        memory_limit_mb: event.memory_limit_mb,
        disk_read_bytes: event.disk_read_bytes,
        disk_write_bytes: event.disk_write_bytes,
        net_rx_bytes: event.net_rx_bytes,
        net_tx_bytes: event.net_tx_bytes,
        timestamp_ns: event.timestamp_ns,
    };
    match format {
        OutputFormat::Table => Ok(format!(
            "CPU {:.1}%  RAM {}/{} MiB  DISK R:{} W:{} bytes  NET RX:{} TX:{} bytes\n",
            sample.cpu_usage_pct,
            sample.memory_used_mb,
            sample.memory_limit_mb,
            sample.disk_read_bytes,
            sample.disk_write_bytes,
            sample.net_rx_bytes,
            sample.net_tx_bytes
        )),
        OutputFormat::Json => serde_json::to_string(&sample)
            .map(|json| format!("{json}\n"))
            .map_err(|error| KatanaError::Other(error.to_string())),
        OutputFormat::Yaml => serde_yaml::to_string(&sample)
            .map(|yaml| format!("---\n{yaml}"))
            .map_err(|error| KatanaError::Other(error.to_string())),
    }
}

#[cfg(test)]
mod stats_tests {
    use super::*;

    #[test]
    fn formats_live_sample_as_table_json_and_yaml() {
        let event = WorkloadStatsEvent {
            workload_id: "app".into(),
            cpu_usage_pct: 12.5,
            memory_used_mb: 42,
            memory_limit_mb: 256,
            disk_read_bytes: 123,
            disk_write_bytes: 456,
            net_rx_bytes: 789,
            net_tx_bytes: 10,
            timestamp_ns: 200,
        };
        let table = format_stats(&event, OutputFormat::Table).unwrap();
        assert!(table.contains("CPU 12.5%  RAM 42/256 MiB"));
        assert!(table.contains("NET RX:789 TX:10"));
        let json: serde_json::Value =
            serde_json::from_str(&format_stats(&event, OutputFormat::Json).unwrap()).unwrap();
        let yaml: serde_json::Value =
            serde_yaml::from_str(&format_stats(&event, OutputFormat::Yaml).unwrap()).unwrap();
        assert_eq!(json, yaml);
        assert_eq!(json["disk_write_bytes"], 456);
        assert_eq!(json["timestamp_ns"], 200);
    }
}

async fn list_workloads(
    client: &mut KatanaClient,
    tenant: Option<&str>,
) -> Result<Vec<WorkloadInfo>> {
    let response = client
        .workload
        .list_workloads(ListWorkloadsRequest {
            tenant: tenant.unwrap_or_default().to_string(),
        })
        .await
        .map_err(KatanaError::from)?;
    Ok(response.into_inner().workloads)
}

async fn resolve_workload_id(
    client: &mut KatanaClient,
    target: &str,
    tenant: Option<&str>,
) -> Result<String> {
    if Uuid::try_parse(target).is_ok() {
        return Ok(target.to_string());
    }

    let tenant = tenant.filter(|tenant| !tenant.is_empty());
    let workloads = list_workloads(client, tenant).await?;
    if workloads
        .iter()
        .any(|workload| workload.workload_id == target)
    {
        return Ok(target.to_string());
    }

    let mut matches = workloads
        .into_iter()
        .filter(|workload| workload.name == target);
    let scope = tenant.map_or_else(String::new, |tenant| format!(" in tenant '{tenant}'"));
    match (matches.next(), matches.next()) {
        (None, _) => Err(KatanaError::Other(format!(
            "workload '{target}' not found{scope}"
        ))),
        (Some(workload), None) => Ok(workload.workload_id),
        (Some(_), Some(_)) => {
            let hint = if tenant.is_some() {
                "use a workload ID"
            } else {
                "specify --tenant or use a workload ID"
            };
            Err(KatanaError::Other(format!(
                "workload name '{target}' is ambiguous{scope}; {hint}"
            )))
        }
    }
}

pub(crate) fn workload_state_label(state: i32) -> &'static str {
    use katana_proto::workload::WorkloadState;
    match WorkloadState::try_from(state) {
        Ok(WorkloadState::Creating) => "Creating",
        Ok(WorkloadState::Running) => "Running",
        Ok(WorkloadState::Stopped) => "Stopped",
        Ok(WorkloadState::Failed) => "Failed",
        Ok(WorkloadState::Pending) => "Pending",
        Ok(WorkloadState::Pulling) => "Pulling",
        Ok(WorkloadState::Stopping) => "Stopping",
        _ => "Unknown",
    }
}

fn format_age_ns(started_at_ns: u64, now_since_epoch: Duration) -> String {
    if started_at_ns == 0 {
        return "n/a".to_string();
    }
    let secs = now_since_epoch
        .saturating_sub(Duration::from_nanos(started_at_ns))
        .as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW_SINCE_EPOCH: Duration = Duration::from_secs(20_782 * 86_400);

    #[test]
    fn age_formats_elapsed_time_since_workload_start() {
        for (elapsed, expected) in [
            (Duration::from_millis(900), "0s"),
            (Duration::from_secs(17), "17s"),
            (Duration::from_secs(60), "1m"),
            (Duration::from_secs(3_600), "1h"),
            (Duration::from_secs(86_400), "1d"),
        ] {
            let started_at_ns = (NOW_SINCE_EPOCH - elapsed).as_nanos() as u64;
            assert_eq!(format_age_ns(started_at_ns, NOW_SINCE_EPOCH), expected);
        }
    }

    #[test]
    fn age_handles_missing_and_future_start_timestamps() {
        assert_eq!(format_age_ns(0, NOW_SINCE_EPOCH), "n/a");
        let future_ns = (NOW_SINCE_EPOCH + Duration::from_secs(5)).as_nanos() as u64;
        assert_eq!(format_age_ns(future_ns, NOW_SINCE_EPOCH), "0s");
    }
}
