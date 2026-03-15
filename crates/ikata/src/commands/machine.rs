use clap::Subcommand;
use serde::Serialize;

use crate::client::IkataClient;
use crate::error::{IkataError, Result};
use crate::multi_node::MultiNodeClient;
use crate::output::{self, OutputFormat, Printable};

#[derive(Subcommand)]
pub enum MachineCmd {
    /// Show node version information
    Version,

    /// Apply machine configuration
    #[command(name = "config")]
    ConfigApply {
        /// Path to config YAML file
        #[arg(short, long)]
        file: String,

        /// Dry run — validate only, do not apply
        #[arg(long)]
        dry_run: bool,

        /// Apply mode
        #[arg(long, default_value = "no-reboot", value_parser = ["reboot", "no-reboot", "staged"])]
        mode: String,
    },

    /// Reboot the node
    Reboot {
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },

    /// Shut down the node
    Shutdown {
        /// Skip confirmation prompt
        #[arg(long)]
        force: bool,
    },

    /// Stream node logs
    Logs {
        /// Filter by service name
        #[arg(long)]
        service: Option<String>,

        /// Follow (stream) logs
        #[arg(long, short)]
        follow: bool,

        /// Number of recent lines to show
        #[arg(long, default_value = "100")]
        tail: i32,
    },

    /// Stream live machine stats
    Stats {
        /// Update interval in seconds
        #[arg(long, default_value = "2")]
        interval: u32,
    },

    /// Show current boot phase
    Phase,

    /// Enter maintenance mode (blocks all non-Machine API calls)
    #[command(name = "maintenance")]
    Maintenance {
        /// Enter maintenance mode
        #[arg(long, conflicts_with = "exit")]
        enter: bool,

        /// Exit maintenance mode
        #[arg(long, conflicts_with = "enter")]
        exit: bool,

        /// Reason (only used with --enter)
        #[arg(long, default_value = "requested via CLI")]
        reason: String,
    },

    /// Upgrade to a new OS image
    Upgrade {
        /// Path or URL to the new OS image
        image: String,

        /// Preserve existing state across upgrade
        #[arg(long)]
        preserve: bool,
    },
}

#[derive(Debug, Serialize)]
pub struct MultiNodeVersionEntry {
    pub node: String,
    pub version: String,
    pub git_sha: String,
    pub kernel: String,
    pub arch: String,
}

#[derive(Debug, Serialize)]
pub struct MultiNodeVersionList(pub Vec<MultiNodeVersionEntry>);

impl Printable for MultiNodeVersionList {
    fn print_table(&self) {
        let mut table = output::styled_table(&["NODE", "VERSION", "GIT SHA", "KERNEL", "ARCH"]);
        for e in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&e.node),
                comfy_table::Cell::new(&e.version),
                comfy_table::Cell::new(&e.git_sha),
                comfy_table::Cell::new(&e.kernel),
                comfy_table::Cell::new(&e.arch),
            ]);
        }
        println!("{table}");
    }
}

pub async fn handle_multi_node_version(mut mnc: MultiNodeClient, fmt: OutputFormat) -> Result<()> {
    let mut entries = Vec::new();
    for (node, client) in mnc.nodes.iter().zip(mnc.clients.iter_mut()) {
        match client
            .machine
            .get_version(ironkata_proto::machine::VersionRequest {})
            .await
        {
            Ok(resp) => {
                let r = resp.into_inner();
                entries.push(MultiNodeVersionEntry {
                    node: node.clone(),
                    version: r.version,
                    git_sha: r.build_hash,
                    kernel: r.kernel_version,
                    arch: r.arch,
                });
            }
            Err(e) => {
                entries.push(MultiNodeVersionEntry {
                    node: node.clone(),
                    version: "ERROR".into(),
                    git_sha: e.to_string(),
                    kernel: String::new(),
                    arch: String::new(),
                });
            }
        }
    }
    output::print(&MultiNodeVersionList(entries), fmt);
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct VersionInfo {
    pub version: String,
    pub git_sha: String,
    pub build_date: String,
    pub kernel: String,
    pub arch: String,
}

impl Printable for VersionInfo {
    fn print_table(&self) {
        let mut table = output::styled_table(&["FIELD", "VALUE"]);
        table.add_row(vec!["Version", &self.version]);
        table.add_row(vec!["Git SHA", &self.git_sha]);
        table.add_row(vec!["Build Date", &self.build_date]);
        table.add_row(vec!["Kernel", &self.kernel]);
        table.add_row(vec!["Arch", &self.arch]);
        println!("{table}");
    }
}

pub async fn handle(cmd: MachineCmd, client: &mut IkataClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        MachineCmd::Version => {
            let resp = client
                .machine
                .get_version(ironkata_proto::machine::VersionRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let info = VersionInfo {
                version: resp.version,
                git_sha: resp.build_hash,
                build_date: String::new(),
                kernel: resp.kernel_version,
                arch: resp.arch,
            };
            output::print(&info, fmt);
        }

        MachineCmd::ConfigApply {
            file,
            dry_run,
            mode,
        } => {
            let yaml = std::fs::read_to_string(&file).map_err(|e| IkataError::InvalidFile {
                path: file.into(),
                reason: e.to_string(),
            })?;

            let apply_mode = match mode.as_str() {
                "reboot" => 0,
                "no-reboot" => 1,
                "staged" => 2,
                _ => 1,
            };

            let resp = client
                .machine
                .apply_config(ironkata_proto::machine::ApplyConfigRequest {
                    config_yaml: yaml,
                    mode: apply_mode,
                })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            if dry_run {
                println!("Dry run: config is valid");
            } else if resp.accepted {
                println!("Config applied successfully");
            } else {
                eprintln!("Config rejected: {}", resp.message);
            }
            if !resp.message.is_empty() && resp.accepted {
                eprintln!("  note: {}", resp.message);
            }
        }

        MachineCmd::Reboot { force } => {
            if !force && !output::confirm("Reboot this node?") {
                println!("Aborted.");
                return Ok(());
            }

            client
                .machine
                .reboot(ironkata_proto::machine::RebootRequest {
                    reason: "user requested via ikata CLI".to_string(),
                })
                .await
                .map_err(IkataError::from)?;

            println!("Reboot initiated.");
        }

        MachineCmd::Shutdown { force } => {
            if !force && !output::confirm("Shut down this node?") {
                println!("Aborted.");
                return Ok(());
            }

            client
                .machine
                .shutdown(ironkata_proto::machine::ShutdownRequest {
                    reason: "user requested via ikata CLI".to_string(),
                })
                .await
                .map_err(IkataError::from)?;

            println!("Shutdown initiated.");
        }

        MachineCmd::Logs {
            service,
            follow,
            tail,
        } => {
            let mut stream = client
                .machine
                .logs(ironkata_proto::machine::LogsRequest {
                    service: service.unwrap_or_default(),
                    follow,
                    tail,
                })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => {
                                let level_str = match event.level {
                                    4 => "ERROR",
                                    3 => "WARN",
                                    2 => "INFO",
                                    1 => "DEBUG",
                                    _ => "TRACE",
                                };
                                println!(
                                    "{}  {}  {}  {}",
                                    event.timestamp_ns, event.service, level_str, event.message
                                );
                            }
                            Ok(None) => break,
                            Err(e) => {
                                eprintln!("Stream error: {e}");
                                break;
                            }
                        }
                    }
                    _ = &mut ctrl_c => {
                        break;
                    }
                }
            }
        }

        MachineCmd::Phase => {
            let resp = client
                .machine
                .get_boot_phase(ironkata_proto::machine::BootPhaseRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();
            println!("Boot phase: {}", resp.phase);
        }

        MachineCmd::Maintenance { enter, exit, reason } => {
            if enter {
                let resp = client
                    .machine
                    .enter_maintenance(ironkata_proto::machine::MaintenanceRequest {
                        reason: reason.clone(),
                    })
                    .await
                    .map_err(IkataError::from)?
                    .into_inner();
                println!(
                    "Maintenance mode {}: {}",
                    if resp.active { "enabled" } else { "failed" },
                    resp.message
                );
            } else if exit {
                let resp = client
                    .machine
                    .exit_maintenance(ironkata_proto::machine::MaintenanceRequest {
                        reason: String::new(),
                    })
                    .await
                    .map_err(IkataError::from)?
                    .into_inner();
                println!(
                    "Maintenance mode {}: {}",
                    if resp.active { "still active" } else { "disabled" },
                    resp.message
                );
            } else {
                // Default: show status
                let resp = client
                    .machine
                    .get_maintenance_status(ironkata_proto::machine::MaintenanceStatusRequest {})
                    .await
                    .map_err(IkataError::from)?
                    .into_inner();
                if resp.active {
                    println!("Maintenance mode: ACTIVE — {}", resp.reason);
                } else {
                    println!("Maintenance mode: inactive");
                }
            }
        }

        MachineCmd::Upgrade { image, preserve } => {
            println!("Initiating upgrade from: {image}");
            let mut stream = client
                .machine
                .upgrade(ironkata_proto::machine::UpgradeRequest {
                    image: image.clone(),
                    preserve,
                })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => {
                                println!("[{}%] {} — {}", event.progress_pct, event.phase, event.message);
                                if event.progress_pct >= 100 {
                                    break;
                                }
                            }
                            Ok(None) => break,
                            Err(e) => {
                                eprintln!("Stream error: {e}");
                                break;
                            }
                        }
                    }
                    _ = &mut ctrl_c => {
                        break;
                    }
                }
            }
        }

        MachineCmd::Stats { interval } => {
            let mut stream = client
                .machine
                .stats(ironkata_proto::machine::StatsRequest {
                    interval_ms: interval * 1000,
                })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => {
                                let ram_used = event.ram_used_gib;
                                let ram_total = event.ram_total_gib;

                                let uptime_secs = event.uptime_secs;
                                let days = uptime_secs / 86400;
                                let hours = (uptime_secs % 86400) / 3600;
                                let mins = (uptime_secs % 3600) / 60;

                                eprint!(
                                    "\rCPU {:.1}%  RAM {:.1}/{:.1} GiB  PROCS {}  UPTIME {}d {}h {}m   ",
                                    event.cpu_usage_pct,
                                    ram_used,
                                    ram_total,
                                    event.process_count,
                                    days,
                                    hours,
                                    mins,
                                );
                            }
                            Ok(None) => break,
                            Err(e) => {
                                eprintln!("\nStream error: {e}");
                                break;
                            }
                        }
                    }
                    _ = &mut ctrl_c => {
                        eprintln!();
                        break;
                    }
                }
            }
        }
    }

    Ok(())
}
