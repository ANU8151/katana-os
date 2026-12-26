use std::collections::HashMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Subcommand;
use katana_proto::workload::{
    ListWorkloadsRequest, WorkloadInfo, WorkloadLogsRequest, WorkloadStatsEvent,
};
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

    /// Show captured stdout and stderr from a workload
    Logs {
        /// Workload name or ID
        name: String,

        /// Tenant that owns the workload
        #[arg(long)]
        tenant: String,

        /// Number of recent lines to show (defaults to 100; zero skips history)
        #[arg(long)]
        tail: Option<u32>,

        /// Wait for new output
        #[arg(short, long)]
        follow: bool,

        /// Include RFC3339 timestamps
        #[arg(long)]
        timestamps: bool,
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
    pub ip: String,
    pub vcpus: u32,
    pub ram: String,
    pub tier: String,
    pub vsock_cid: String,
    pub age: String,
    pub id: String,
}

#[derive(Debug, Serialize)]
pub struct WorkloadList(pub Vec<WorkloadListEntry>);

impl WorkloadList {
    fn table(&self) -> comfy_table::Table {
        let mut table = output::styled_table(&[
            "NAME",
            "TENANT",
            "STATE",
            "IP",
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
                comfy_table::Cell::new(if w.ip.is_empty() { "-" } else { &w.ip }),
                comfy_table::Cell::new(w.vcpus),
                comfy_table::Cell::new(&w.ram),
                comfy_table::Cell::new(&w.tier),
                comfy_table::Cell::new(&w.vsock_cid),
                comfy_table::Cell::new(&w.age),
                comfy_table::Cell::new(&w.id),
            ]);
        }
        table
    }
}

impl Printable for WorkloadList {
    fn print_table(&self) {
        println!("{}", self.table());
    }
}

pub async fn handle(cmd: WorkloadCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        WorkloadCmd::Create { file, tenant } => {
            let yaml =
                std::fs::read_to_string(&file).map_err(|error| KatanaError::InvalidFile {
                    path: file.clone().into(),
                    reason: error.to_string(),
                })?;
            let spec: super::compose::WorkloadSpec =
                serde_yaml::from_str(&yaml).map_err(|error| KatanaError::InvalidFile {
                    path: file.into(),
                    reason: format!("YAML parse: {error}"),
                })?;
            let tenant = tenant
                .as_deref()
                .or(spec.tenant.as_deref())
                .unwrap_or_default();

            let resp = client
                .workload
                .create_workload(spec.to_request(tenant, &HashMap::new())?)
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

                    let age = format_workload_age(&w, now_since_epoch);
                    WorkloadListEntry {
                        name: w.name,
                        tenant: w.tenant,
                        state: state_str.to_string(),
                        ip: w.ip,
                        vcpus,
                        ram,
                        tier: tier_str.to_string(),
                        vsock_cid: format_workload_cid(w.vsock_cid),
                        age,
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

        WorkloadCmd::Logs {
            name,
            tenant,
            tail,
            follow,
            timestamps,
        } => {
            use std::io::{ErrorKind, Write};

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);
            let request = client.workload.get_workload_logs(WorkloadLogsRequest {
                tenant,
                workload_name: name,
                tail,
                follow,
                timestamps,
            });
            let mut stream = tokio::select! {
                response = request => response.map_err(KatanaError::from)?.into_inner(),
                signal = &mut ctrl_c => { signal?; return Ok(()); }
            };

            loop {
                let event = tokio::select! {
                    message = stream.message() => message.map_err(KatanaError::from)?,
                    signal = &mut ctrl_c => { signal?; break; }
                };
                let Some(event) = event else { break };
                let mut out = std::io::stdout().lock();
                let result = (|| {
                    if !event.timestamp.is_empty() {
                        write!(out, "{} ", event.timestamp)?;
                    }
                    if !event.stream.is_empty() {
                        write!(out, "{} ", event.stream)?;
                    }
                    writeln!(out, "{}", event.message)?;
                    out.flush()
                })();
                if let Err(error) = result {
                    if error.kind() == ErrorKind::BrokenPipe {
                        break;
                    }
                    return Err(error.into());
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

pub(crate) fn format_workload_cid(cid: Option<u32>) -> String {
    cid.map_or_else(|| "n/a".to_owned(), |cid| cid.to_string())
}

pub(crate) fn format_workload_age(workload: &WorkloadInfo, now_since_epoch: Duration) -> String {
    workload.age_seconds.map_or_else(
        || format_age_ns(workload.created_at_ns, now_since_epoch),
        format_age_seconds,
    )
}

fn format_age_ns(started_at_ns: u64, now_since_epoch: Duration) -> String {
    if started_at_ns == 0 {
        return "n/a".to_string();
    }
    let secs = now_since_epoch
        .saturating_sub(Duration::from_nanos(started_at_ns))
        .as_secs();
    format_age_seconds(secs)
}

fn format_age_seconds(secs: u64) -> String {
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

    #[test]
    fn workload_ip_is_visible_in_table_json_and_yaml() {
        let mut list = WorkloadList(vec![WorkloadListEntry {
            name: "pg-secret-test".into(),
            tenant: "default".into(),
            state: "Running".into(),
            ip: "10.100.0.2".into(),
            vcpus: 2,
            ram: "512 MiB".into(),
            tier: "Guaranteed".into(),
            vsock_cid: "12".into(),
            age: "2m".into(),
            id: "app".into(),
        }]);
        let table = list.table().to_string();
        assert!(
            table.contains(" IP ") && table.contains("10.100.0.2"),
            "{table}"
        );
        assert_eq!(serde_json::to_value(&list).unwrap()[0]["ip"], "10.100.0.2");
        let yaml = serde_yaml::to_string(&list).unwrap();
        let rows: serde_json::Value = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(rows[0]["ip"], "10.100.0.2");
        assert_eq!(rows[0]["vsock_cid"], "12");
        list.0[0].ip.clear();
        assert!(list.table().to_string().contains(" - "));
        assert_eq!(serde_json::to_value(&list).unwrap()[0]["ip"], "");
    }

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
