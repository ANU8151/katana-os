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

        /// Dry-run: validate config without applying (overrides --mode)
        #[arg(long, conflicts_with = "mode")]
        dry_run: bool,

        /// Apply mode: reboot | no-reboot | staged
        #[arg(long, default_value = "no-reboot", value_parser = ["reboot", "no-reboot", "staged"])]
        mode: String,
    },

    /// Reboot the node
    Reboot {
        #[arg(long)]
        force: bool,
    },

    /// Shut down the node
    Shutdown {
        #[arg(long)]
        force: bool,
    },

    /// Stream node logs
    Logs {
        #[arg(long)]
        service: Option<String>,

        #[arg(long, short)]
        follow: bool,

        #[arg(long, default_value = "100")]
        tail: i32,
    },

    /// Stream live machine stats
    Stats {
        #[arg(long, default_value = "2")]
        interval: u32,
    },

    /// Show current boot phase
    Phase,

    /// Enter / exit / show maintenance mode
    #[command(name = "maintenance")]
    Maintenance {
        #[arg(long, conflicts_with = "exit")]
        enter: bool,

        #[arg(long, conflicts_with = "enter")]
        exit: bool,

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

        /// Stage upgrade: write record to STATE and execute on next boot
        #[arg(long)]
        stage: bool,
    },

    /// Stream typed machine events (boot phases, service state, tasks)
    Events {
        /// Keep streaming after history replay (follow mode)
        #[arg(long, short)]
        follow: bool,
    },

    /// Rotate the API CA certificate (zero-downtime dual-trust-store protocol)
    RotateCa {
        /// Path to the new CA certificate PEM file
        #[arg(long)]
        ca_cert: String,

        /// Path to the new CA private key PEM file
        #[arg(long)]
        ca_key: String,
    },

    /// Issue a client certificate for mTLS access (requires --internal, no mTLS needed)
    IssueCert {
        /// Certificate subject identifier (e.g., "alice", "ops-laptop")
        #[arg(long)]
        client_id: String,

        /// Role: os:admin | os:operator | os:reader
        #[arg(long, default_value = "os:operator")]
        role: String,

        /// Validity in days
        #[arg(long, default_value = "365")]
        days: u32,

        /// Directory to write client.crt, client.key, ca.crt (default: ~/.ikata/<client-id>/)
        #[arg(long)]
        out_dir: Option<String>,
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
            output::print(
                &VersionInfo {
                    version: resp.version,
                    git_sha: resp.build_hash,
                    build_date: String::new(),
                    kernel: resp.kernel_version,
                    arch: resp.arch,
                },
                fmt,
            );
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

            // DRY_RUN=3 overrides --mode; otherwise map mode string → proto enum.
            let apply_mode: i32 = if dry_run {
                3
            } else {
                match mode.as_str() {
                    "reboot" => 0,
                    "no-reboot" => 1,
                    "staged" => 2,
                    _ => 1,
                }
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

            if resp.accepted {
                println!("{}", resp.message);
            } else {
                eprintln!("Config rejected: {}", resp.message);
            }
            for w in &resp.warnings {
                eprintln!("  warning: {w}");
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
                                    4 => "ERROR", 3 => "WARN", 2 => "INFO",
                                    1 => "DEBUG", _ => "TRACE",
                                };
                                println!(
                                    "{}  {}  {}  {}",
                                    event.timestamp_ns, event.service, level_str, event.message
                                );
                            }
                            Ok(None) => break,
                            Err(e) => { eprintln!("Stream error: {e}"); break; }
                        }
                    }
                    _ = &mut ctrl_c => break,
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

        MachineCmd::Upgrade {
            image,
            preserve,
            stage,
        } => {
            println!("{} upgrade from: {image}", if stage { "Staging" } else { "Initiating" });

            let mut stream = client
                .machine
                .upgrade(ironkata_proto::machine::UpgradeRequest {
                    image: image.clone(),
                    preserve,
                    staged: stage,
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
                                if event.progress_pct >= 100 { break; }
                            }
                            Ok(None) => break,
                            Err(e) => { eprintln!("Stream error: {e}"); break; }
                        }
                    }
                    _ = &mut ctrl_c => break,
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
                                let u = event.uptime_secs;
                                eprint!(
                                    "\rCPU {:.1}%  RAM {:.1}/{:.1} GiB  PROCS {}  UPTIME {}d {}h {}m   ",
                                    event.cpu_usage_pct, event.ram_used_gib, event.ram_total_gib,
                                    event.process_count, u/86400, (u%86400)/3600, (u%3600)/60,
                                );
                            }
                            Ok(None) => break,
                            Err(e) => { eprintln!("\nStream error: {e}"); break; }
                        }
                    }
                    _ = &mut ctrl_c => { eprintln!(); break; }
                }
            }
        }

        // ── Events ────────────────────────────────────────────────────────────

        MachineCmd::Events { follow } => {
            let mut stream = client
                .machine
                .events(ironkata_proto::machine::EventsRequest { follow })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            println!("{:<12}  {:<22}  DETAIL", "TIME(s)", "TYPE");
            println!("{}", "─".repeat(72));

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => print_machine_event(&event),
                            Ok(None) => break,
                            Err(e) => { eprintln!("Stream error: {e}"); break; }
                        }
                    }
                    _ = &mut ctrl_c => break,
                }
            }
        }

        // ── IssueCert ─────────────────────────────────────────────────────────

        MachineCmd::IssueCert { client_id, role, days, out_dir } => {
            let resp = client
                .machine
                .issue_certificate(ironkata_proto::machine::IssueCertificateRequest {
                    client_id: client_id.clone(),
                    role: role.clone(),
                    validity_days: days,
                })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let out = match out_dir {
                Some(ref d) => std::path::PathBuf::from(d),
                None => {
                    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                    std::path::PathBuf::from(home).join(".ikata").join(&client_id)
                }
            };
            std::fs::create_dir_all(&out).map_err(|e| IkataError::InvalidFile {
                path: out.clone(),
                reason: e.to_string(),
            })?;

            let cert_path = out.join("client.crt");
            let key_path  = out.join("client.key");
            let ca_path   = out.join("ca.crt");

            std::fs::write(&cert_path, &resp.client_cert_pem).map_err(|e| IkataError::InvalidFile {
                path: cert_path.clone(),
                reason: e.to_string(),
            })?;
            std::fs::write(&key_path, &resp.client_key_pem).map_err(|e| IkataError::InvalidFile {
                path: key_path.clone(),
                reason: e.to_string(),
            })?;
            std::fs::write(&ca_path, &resp.ca_cert_pem).map_err(|e| IkataError::InvalidFile {
                path: ca_path.clone(),
                reason: e.to_string(),
            })?;

            // Restrict private key permissions on Unix.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
            }

            println!("Certificate issued for '{}' (role: {}, valid: {}d)", resp.client_id, resp.role, days);
            println!("  cert: {}", cert_path.display());
            println!("  key:  {}", key_path.display());
            println!("  ca:   {}", ca_path.display());
            println!();
            println!("Add to ikata context:");
            println!("  ikata ctx add {} <node-url> \\", resp.client_id);
            println!("    --cert {} \\", cert_path.display());
            println!("    --key {} \\", key_path.display());
            println!("    --ca {}", ca_path.display());
        }

        // ── RotateCA ──────────────────────────────────────────────────────────

        MachineCmd::RotateCa { ca_cert, ca_key } => {
            let new_ca_pem =
                std::fs::read_to_string(&ca_cert).map_err(|e| IkataError::InvalidFile {
                    path: ca_cert.clone().into(),
                    reason: e.to_string(),
                })?;
            let new_ca_key_pem =
                std::fs::read_to_string(&ca_key).map_err(|e| IkataError::InvalidFile {
                    path: ca_key.clone().into(),
                    reason: e.to_string(),
                })?;

            println!("Starting CA rotation...");

            let mut stream = client
                .machine
                .rotate_ca(ironkata_proto::machine::RotateCaRequest {
                    new_ca_pem,
                    new_ca_key_pem,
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
                                if event.error {
                                    eprintln!("  ERROR [{}]: {}", event.phase, event.message);
                                } else {
                                    println!("  [{}] {}", event.phase, event.message);
                                }
                                if event.phase == "Done" || event.error { break; }
                            }
                            Ok(None) => break,
                            Err(e) => { eprintln!("Stream error: {e}"); break; }
                        }
                    }
                    _ = &mut ctrl_c => break,
                }
            }
        }
    }

    Ok(())
}

fn print_machine_event(event: &ironkata_proto::machine::MachineEvent) {
    use ironkata_proto::machine::machine_event::Event;

    match &event.event {
        Some(Event::PhaseEvent(e)) => {
            println!(
                "{:<12}  {:<22}  phase={} ({})",
                e.timestamp_ns / 1_000_000_000,
                "PhaseEvent",
                e.phase,
                e.transition,
            );
        }
        Some(Event::TaskEvent(e)) => {
            println!(
                "{:<12}  {:<22}  task={} state={} {}",
                e.timestamp_ns / 1_000_000_000,
                "TaskEvent",
                e.task,
                e.state,
                e.message,
            );
        }
        Some(Event::ServiceStateEvent(e)) => {
            println!(
                "{:<12}  {:<22}  service={} state={} {}",
                e.timestamp_ns / 1_000_000_000,
                "ServiceStateEvent",
                e.service,
                e.state,
                e.message,
            );
        }
        Some(Event::MachineStatusEvent(e)) => {
            println!(
                "{:<12}  {:<22}  {} {}",
                e.timestamp_ns / 1_000_000_000,
                "MachineStatusEvent",
                e.status,
                e.message,
            );
        }
        None => {}
    }
}
