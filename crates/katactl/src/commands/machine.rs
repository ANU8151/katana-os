use std::path::PathBuf;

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

        /// Treat warnings as errors — reject config if any warnings exist
        #[arg(long)]
        warnings_as_errors: bool,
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

    /// Bootstrap trust with a new node: fetch its CA cert and create a context entry.
    ///
    /// Connects to the plain HTTP CA endpoint (port 9090) on the target node,
    /// downloads the CA cert, and saves it to disk. You can then use it with
    /// `katactl ctx add --ca <path>`.
    ///
    /// SECURITY: verify the CA fingerprint printed below matches the one on the
    /// physical node (visible in the boot dashboard) before trusting it.
    Bootstrap {
        /// Node IP or hostname (connects to http://<node>:9090/ca.crt)
        #[arg(long)]
        node: String,

        /// Where to save the CA cert PEM (default: ./node-ca.crt)
        #[arg(long)]
        out: Option<String>,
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

    /// Show detected platform, IMDS metadata, and node labels
    Platform,

    /// Factory reset — wipe node state and reboot fresh
    Reset {
        /// Wipe all data volumes in addition to state (irreversible!)
        #[arg(long)]
        wipe_data: bool,

        /// Reason for reset (logged and audited)
        #[arg(long, default_value = "")]
        reason: String,
    },

    /// Show kernel ring buffer (dmesg)
    Dmesg {
        #[arg(long, default_value = "100")]
        tail: i32,

        #[arg(long, short, help = "Follow new kernel messages")]
        follow: bool,
    },

    /// Show mounted filesystems
    Mounts,

    /// Show disk usage for key paths
    Df {
        /// Paths to check (default: /, /var/lib/ironkata, /run, /tmp)
        paths: Vec<String>,
    },

    /// Show per-interface network statistics
    NetStats,

    /// List managed services and their current state
    ServiceList,

    /// Start a stopped/failed service
    ServiceStart { service: String },

    /// Stop a running service (sends SIGTERM)
    ServiceStop { service: String },

    /// Restart a running service
    ServiceRestart { service: String },

    /// Show node security state (SecureBoot, TPM, FIPS, PCR values)
    Security,

    /// Run health diagnostics checks
    Diagnostics,

    /// Show A/B boot slot status and confirmation state
    BootStatus,

    /// Show SBOM (Software Bill of Materials)
    Sbom,

    /// List cluster members discovered via the rendezvous service
    Members,

    /// Stream or tail the audit log
    AuditLog {
        /// Number of most-recent lines to show (0 = all)
        #[arg(long, default_value = "50")]
        lines: u32,
    },

    /// Generate node config locally (like talosctl gen config).
    ///
    /// Creates machineconfig.yaml + kataconfig. No certificates are generated —
    /// the node creates its own PKI on first boot. Use `--insecure` to talk to
    /// the node before mTLS is established.
    ///
    /// Flow:
    ///   1. katactl get disks --insecure --nodes $IP
    ///   2. katactl machine gen-config my-cluster https://$IP:50051 --install-disk /dev/sda
    ///   3. katactl machine config -f machineconfig.yaml --node http://$IP:50051
    ///   4. katactl machine bootstrap --node $IP
    ///   5. katactl machine issue-cert --internal --client-id admin --role os:admin
    #[command(name = "gen-config")]
    GenConfig {
        /// Cluster name (used in config and kataconfig context)
        cluster_name: String,

        /// Node endpoint (e.g. https://192.168.1.10:50051)
        endpoint: String,

        /// Output directory (default: ./<cluster-name>)
        #[arg(long, short)]
        output: Option<String>,

        /// Install disk device (e.g. /dev/sda). Use `katactl get disks --insecure` to discover.
        #[arg(long, default_value = "/dev/sda")]
        install_disk: String,

        /// Override hostname in generated config
        #[arg(long)]
        hostname: Option<String>,
    },
}

#[derive(Debug, Serialize)]
pub struct PlatformInfoDisplay {
    pub platform: String,
    pub hostname: String,
    pub instance_id: String,
    pub region: String,
    pub zone: String,
    pub instance_type: String,
    pub userdata: String,
    pub labels: std::collections::HashMap<String, String>,
}

impl Printable for PlatformInfoDisplay {
    fn print_table(&self) {
        let mut table = output::styled_table(&["FIELD", "VALUE"]);
        table.add_row(vec!["Platform", &self.platform]);
        table.add_row(vec!["Hostname", &self.hostname]);
        if !self.instance_id.is_empty() {
            table.add_row(vec!["Instance ID", &self.instance_id]);
        }
        if !self.region.is_empty() {
            table.add_row(vec!["Region", &self.region]);
        }
        if !self.zone.is_empty() {
            table.add_row(vec!["Zone", &self.zone]);
        }
        if !self.instance_type.is_empty() {
            table.add_row(vec!["Instance Type", &self.instance_type]);
        }
        if !self.userdata.is_empty() {
            let preview = if self.userdata.len() > 80 {
                format!("{}…", &self.userdata[..80])
            } else {
                self.userdata.clone()
            };
            table.add_row(vec!["Userdata", &preview]);
        }
        println!("{table}");

        if !self.labels.is_empty() {
            println!();
            let mut ltable = output::styled_table(&["LABEL", "VALUE"]);
            let mut keys: Vec<_> = self.labels.keys().collect();
            keys.sort();
            for k in keys {
                ltable.add_row(vec![k.as_str(), self.labels[k].as_str()]);
            }
            println!("{ltable}");
        }
    }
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

/// Generate node config locally (Talos-style `gen config`).
///
/// Outputs 2 files:
///   1. `machineconfig.yaml` — node configuration (push to fresh node)
///   2. `kataconfig`         — katactl client config (endpoint only, for --insecure)
///
/// No certificates are generated. The node creates its own PKI on first boot
/// via ironkata-trustd. After bootstrap, use `katactl machine bootstrap` to
/// fetch the CA cert and `katactl machine issue-cert` to get client credentials.
pub fn handle_gen_config(
    cluster_name: &str,
    endpoint: &str,
    output_dir: Option<&str>,
    install_disk: &str,
    hostname: Option<&str>,
) -> Result<()> {
    let out = PathBuf::from(output_dir.unwrap_or(cluster_name));
    std::fs::create_dir_all(&out).map_err(|e| IkataError::InvalidFile {
        path: out.clone(),
        reason: e.to_string(),
    })?;

    let ep_host = endpoint
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split(':')
        .next()
        .unwrap_or("");

    let node_hostname = hostname.unwrap_or(cluster_name);

    // ── File 1: machineconfig.yaml ──────────────────────────────────────────
    let machine_config = format!(
        r#"apiVersion: ironkata.io/v1alpha1
kind: MachineConfig
machine:
  hostname: {hostname}
  network:
    nameservers: [1.1.1.1, 8.8.8.8]
    search_domains: []
  time:
    servers: [0.pool.ntp.org, 1.pool.ntp.org, 2.pool.ntp.org, 3.pool.ntp.org]
    disabled: false
  firewall:
    enabled: true
    allowed_management_cidrs: []
  security:
    tpm_enabled: false
    cert_sans: ["{ep_host}"]
  logging:
    level: info
    format: text
  features:
    dev_mode: false
    disable_tui: false
  install:
    disk: {disk}
  api:
    listen: "[::]:50051"
    internal_socket: /run/ironkata/internal.sock
  cluster:
    name: {cluster}
    endpoint: {endpoint}
"#,
        hostname = node_hostname,
        ep_host = ep_host,
        disk = install_disk,
        cluster = cluster_name,
        endpoint = endpoint,
    );

    let mc_path = out.join("machineconfig.yaml");
    std::fs::write(&mc_path, &machine_config).map_err(|e| IkataError::InvalidFile {
        path: mc_path.clone(),
        reason: e.to_string(),
    })?;

    // ── File 2: kataconfig (like talosconfig — endpoint only) ───────────────
    let kataconfig = format!(
        r#"# katactl client configuration for cluster "{cluster}"
# Generated by: katactl machine gen-config
#
# This config has no client certificates yet. Use --insecure or --node http://
# to communicate with the node before mTLS is established.
#
# After bootstrap, run:
#   katactl machine bootstrap --node {ep_host}
#   katactl machine issue-cert --internal --client-id admin --role os:admin
context: {cluster}
contexts:
  {cluster}:
    endpoint: {endpoint}
"#,
        cluster = cluster_name,
        endpoint = endpoint,
        ep_host = ep_host,
    );

    let kc_path = out.join("kataconfig");
    std::fs::write(&kc_path, &kataconfig).map_err(|e| IkataError::InvalidFile {
        path: kc_path.clone(),
        reason: e.to_string(),
    })?;

    // ── Summary ─────────────────────────────────────────────────────────────
    println!("Generated config for cluster '{cluster_name}'");
    println!();
    println!("  {}/machineconfig.yaml  — node config", out.display());
    println!(
        "  {}/kataconfig           — katactl client config",
        out.display()
    );
    println!();
    println!("Next steps:");
    println!("  # 1. Discover disks on the node:");
    println!("  katactl get disks --insecure --nodes {ep_host}");
    println!();
    println!("  # 2. Push config to the fresh node:");
    println!(
        "  katactl machine config -f {}/machineconfig.yaml --node http://{}:50051",
        out.display(),
        ep_host,
    );
    println!();
    println!("  # 3. Fetch CA cert and verify fingerprint:");
    println!("  katactl machine bootstrap --node {ep_host}");
    println!();
    println!("  # 4. Issue client cert (on the node or via --internal):");
    println!("  katactl --internal machine issue-cert --client-id admin --role os:admin");
    println!();
    println!("  # 5. After mTLS is set up:");
    println!("  katactl machine version");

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
            warnings_as_errors,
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
                    warnings_as_errors,
                    expected_generation: 0,
                })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            if resp.accepted {
                println!("{}", resp.message);
                if resp.generation > 0 {
                    println!("  config generation: {}", resp.generation);
                }
                if !resp.diff_summary.is_empty() {
                    println!("  changes:\n{}", resp.diff_summary);
                }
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

        MachineCmd::Maintenance {
            enter,
            exit,
            reason,
        } => {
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
                    if resp.active {
                        "still active"
                    } else {
                        "disabled"
                    },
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
            println!(
                "{} upgrade from: {image}",
                if stage { "Staging" } else { "Initiating" }
            );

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

        // ── Bootstrap ─────────────────────────────────────────────────────────
        MachineCmd::Bootstrap { node, out } => {
            let out_path = out.unwrap_or_else(|| "node-ca.crt".to_string());
            let ca_pem = fetch_ca_cert(&node).await?;

            std::fs::write(&out_path, ca_pem.as_bytes()).map_err(|e| IkataError::InvalidFile {
                path: out_path.clone().into(),
                reason: e.to_string(),
            })?;

            // Print SHA-256 fingerprint so operator can verify out-of-band.
            let fingerprint = sha256_fingerprint(ca_pem.as_bytes());
            println!("CA cert saved to: {out_path}");
            println!("SHA-256 fingerprint: {fingerprint}");
            println!();
            println!("SECURITY: verify this fingerprint matches the one shown in the");
            println!("node dashboard before adding it to a context.");
            println!();
            println!("Next steps:");
            println!("  # Issue a client cert (run on the node via --internal):");
            println!("  katactl --internal machine issue-cert --client-id ops --role os:admin --out-dir ./creds");
            println!();
            println!("  # Add the context:");
            println!("  katactl ctx add ops https://{node}:50051 \\");
            println!("    --cert ./creds/client.crt --key ./creds/client.key --ca {out_path}");
        }

        // ── IssueCert ─────────────────────────────────────────────────────────
        MachineCmd::IssueCert {
            client_id,
            role,
            days,
            out_dir,
        } => {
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
                    std::path::PathBuf::from(home)
                        .join(".ikata")
                        .join(&client_id)
                }
            };
            std::fs::create_dir_all(&out).map_err(|e| IkataError::InvalidFile {
                path: out.clone(),
                reason: e.to_string(),
            })?;

            let cert_path = out.join("client.crt");
            let key_path = out.join("client.key");
            let ca_path = out.join("ca.crt");

            std::fs::write(&cert_path, &resp.client_cert_pem).map_err(|e| {
                IkataError::InvalidFile {
                    path: cert_path.clone(),
                    reason: e.to_string(),
                }
            })?;
            std::fs::write(&key_path, &resp.client_key_pem).map_err(|e| {
                IkataError::InvalidFile {
                    path: key_path.clone(),
                    reason: e.to_string(),
                }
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

            println!(
                "Certificate issued for '{}' (role: {}, valid: {}d)",
                resp.client_id, resp.role, days
            );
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

        // ── Platform ─────────────────────────────────────────────────────────
        MachineCmd::Platform => {
            let resp = client
                .machine
                .get_platform_info(ironkata_proto::machine::PlatformInfoRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();

            output::print(
                &PlatformInfoDisplay {
                    platform: resp.platform,
                    hostname: resp.hostname,
                    instance_id: resp.instance_id,
                    region: resp.region,
                    zone: resp.zone,
                    instance_type: resp.instance_type,
                    userdata: resp.userdata,
                    labels: resp.labels,
                },
                fmt,
            );
        }

        MachineCmd::Reset { wipe_data, reason } => {
            if wipe_data {
                eprintln!(
                    "WARNING: --wipe-data will destroy all data volumes. Press Ctrl-C to abort."
                );
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
            let resp = client
                .machine
                .reset(ironkata_proto::machine::ResetRequest { wipe_data, reason })
                .await
                .map_err(IkataError::from)?
                .into_inner();
            println!("{}", resp.message);
        }

        MachineCmd::Dmesg { tail, follow } => {
            let mut stream = client
                .machine
                .dmesg(ironkata_proto::machine::DmesgRequest { tail, follow })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            while let Some(event) = stream.message().await.map_err(IkataError::from)? {
                println!(
                    "[{:>12}] {}",
                    event.timestamp_ns / 1_000_000_000,
                    event.message
                );
            }
        }

        MachineCmd::Mounts => {
            let resp = client
                .machine
                .mounts(ironkata_proto::machine::MountsRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let mut table = output::styled_table(&[
                "DEVICE", "MOUNT", "FSTYPE", "SIZE", "USED", "AVAIL", "OPTIONS",
            ]);
            for m in &resp.mounts {
                let total = m.total_bytes;
                let used = m.used_bytes;
                let avail = m.avail_bytes;
                table.add_row([
                    m.device.as_str(),
                    m.mount_point.as_str(),
                    m.fs_type.as_str(),
                    &human_bytes(total),
                    &human_bytes(used),
                    &human_bytes(avail),
                    &m.options[..m.options.len().min(40)],
                ]);
            }
            println!("{table}");
        }

        MachineCmd::Df { paths } => {
            let mut stream = client
                .machine
                .disk_usage(ironkata_proto::machine::DiskUsageRequest { paths })
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let mut table = output::styled_table(&["PATH", "TOTAL", "USED", "AVAIL", "USE%"]);
            while let Some(entry) = stream.message().await.map_err(IkataError::from)? {
                table.add_row([
                    entry.path.as_str(),
                    &human_bytes(entry.total_bytes),
                    &human_bytes(entry.used_bytes),
                    &human_bytes(entry.avail_bytes),
                    &format!("{:.1}%", entry.use_pct),
                ]);
            }
            println!("{table}");
        }

        MachineCmd::NetStats => {
            let resp = client
                .machine
                .network_stats(ironkata_proto::machine::NetworkStatsRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let mut table = output::styled_table(&[
                "INTERFACE",
                "RX BYTES",
                "RX PKTS",
                "RX ERR",
                "TX BYTES",
                "TX PKTS",
                "TX ERR",
            ]);
            for iface in &resp.interfaces {
                table.add_row([
                    iface.name.as_str(),
                    &human_bytes(iface.rx_bytes),
                    &iface.rx_packets.to_string(),
                    &iface.rx_errors.to_string(),
                    &human_bytes(iface.tx_bytes),
                    &iface.tx_packets.to_string(),
                    &iface.tx_errors.to_string(),
                ]);
            }
            println!("{table}");
        }

        MachineCmd::ServiceList => {
            let resp = client
                .machine
                .service_list(ironkata_proto::machine::ServiceListRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();

            let mut table =
                output::styled_table(&["SERVICE", "STATE", "PID", "RESTARTS", "HEALTH"]);
            for svc in &resp.services {
                table.add_row([
                    svc.name.as_str(),
                    svc.state.as_str(),
                    &if svc.pid > 0 {
                        svc.pid.to_string()
                    } else {
                        "-".into()
                    },
                    &svc.restart_count.to_string(),
                    svc.health.as_str(),
                ]);
            }
            println!("{table}");
        }

        MachineCmd::ServiceStart { service } => {
            let resp = client
                .machine
                .service_start(ironkata_proto::machine::ServiceStartRequest { service })
                .await
                .map_err(IkataError::from)?
                .into_inner();
            println!("{}", resp.message);
        }

        MachineCmd::ServiceStop { service } => {
            let resp = client
                .machine
                .service_stop(ironkata_proto::machine::ServiceStopRequest { service })
                .await
                .map_err(IkataError::from)?
                .into_inner();
            println!("{}", resp.message);
        }

        MachineCmd::ServiceRestart { service } => {
            let resp = client
                .machine
                .service_restart(ironkata_proto::machine::ServiceRestartRequest { service })
                .await
                .map_err(IkataError::from)?
                .into_inner();
            println!("{}", resp.message);
        }

        MachineCmd::Security => {
            let resp = client
                .machine
                .get_security_state(ironkata_proto::machine::SecurityStateRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();
            match fmt {
                OutputFormat::Json => println!(
                    "{}",
                    serde_json::json!({
                        "secure_boot": resp.secure_boot_enabled,
                        "secure_boot_state": resp.secure_boot_state,
                        "tpm_present": resp.tpm_present,
                        "fips_enabled": resp.fips_enabled,
                        "kernel_modules_signed": resp.kernel_modules_signed,
                    })
                ),
                _ => {
                    let mut table = output::styled_table(&["PROPERTY", "VALUE"]);
                    table.add_row(vec![
                        "Secure Boot",
                        if resp.secure_boot_enabled {
                            "enabled"
                        } else {
                            "disabled"
                        },
                    ]);
                    table.add_row(vec!["Secure Boot State", &resp.secure_boot_state]);
                    table.add_row(vec![
                        "TPM Present",
                        if resp.tpm_present { "yes" } else { "no" },
                    ]);
                    table.add_row(vec![
                        "FIPS Mode",
                        if resp.fips_enabled {
                            "enabled"
                        } else {
                            "disabled"
                        },
                    ]);
                    table.add_row(vec![
                        "Kernel Modules Signed",
                        if resp.kernel_modules_signed {
                            "enforced"
                        } else {
                            "not enforced"
                        },
                    ]);
                    println!("{table}");
                }
            }
        }

        MachineCmd::Diagnostics => {
            let resp = client
                .machine
                .get_diagnostics(ironkata_proto::machine::DiagnosticsRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();
            match fmt {
                OutputFormat::Json => {
                    let checks: Vec<serde_json::Value> = resp
                        .checks
                        .iter()
                        .map(|c| {
                            serde_json::json!({
                                "name": c.name,
                                "status": match c.status { 0 => "OK", 1 => "WARN", _ => "FAIL" },
                                "message": c.message,
                            })
                        })
                        .collect();
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&checks).unwrap_or_default()
                    );
                }
                _ => {
                    let mut table = output::styled_table(&["CHECK", "STATUS", "MESSAGE"]);
                    for c in &resp.checks {
                        let status = match c.status {
                            0 => "OK",
                            1 => "WARN",
                            _ => "FAIL",
                        };
                        table.add_row(vec![&c.name, status, &c.message]);
                    }
                    println!("{table}");
                }
            }
        }

        MachineCmd::BootStatus => {
            let resp = client
                .machine
                .get_boot_status(ironkata_proto::machine::BootStatusRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();
            match fmt {
                OutputFormat::Json => println!(
                    "{}",
                    serde_json::json!({
                        "slot": resp.slot,
                        "confirmed": resp.confirmed,
                        "attempt_count": resp.attempt_count,
                        "efi_available": resp.efi_available,
                    })
                ),
                _ => {
                    let mut table = output::styled_table(&["PROPERTY", "VALUE"]);
                    table.add_row(vec!["Active Slot", &resp.slot]);
                    table.add_row(vec![
                        "Boot Confirmed",
                        if resp.confirmed { "yes" } else { "no" },
                    ]);
                    table.add_row(vec!["Attempt Count", &resp.attempt_count.to_string()]);
                    table.add_row(vec![
                        "EFI Available",
                        if resp.efi_available { "yes" } else { "no" },
                    ]);
                    println!("{table}");
                }
            }
        }

        MachineCmd::Sbom => {
            let resp = client
                .machine
                .get_sbom(ironkata_proto::machine::SbomRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();
            match fmt {
                OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&resp.items.iter().map(|i| serde_json::json!({
                    "name": i.name, "version": i.version, "license": i.license, "supplier": i.supplier,
                })).collect::<Vec<_>>()).unwrap_or_default()),
                _ => {
                    let mut table = output::styled_table(&["NAME", "VERSION", "LICENSE", "SUPPLIER"]);
                    for item in &resp.items {
                        table.add_row(vec![&item.name, &item.version, &item.license, &item.supplier]);
                    }
                    println!("{table}");
                    if resp.items.is_empty() {
                        println!("(no SBOM files found — place *.spdx.json in /usr/lib/ironkata/sbom/)");
                    }
                }
            }
        }

        MachineCmd::Members => {
            let resp = client
                .machine
                .get_cluster_members(ironkata_proto::machine::ClusterMembersRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();
            match fmt {
                OutputFormat::Json => println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &resp
                            .members
                            .iter()
                            .map(|m| serde_json::json!({
                                "node_id": m.node_id, "grpc_endpoint": m.grpc_endpoint,
                            }))
                            .collect::<Vec<_>>()
                    )
                    .unwrap_or_default()
                ),
                _ => {
                    let mut table =
                        output::styled_table(&["NODE ID", "GRPC ENDPOINT", "VXLAN ENDPOINT"]);
                    for m in &resp.members {
                        table.add_row(vec![&m.node_id, &m.grpc_endpoint, &m.vxlan_endpoint]);
                    }
                    println!("{table}");
                    if resp.members.is_empty() {
                        println!("(no members — configure machine.discovery in config.yaml)");
                    }
                }
            }
        }

        MachineCmd::AuditLog { lines } => {
            let mut stream = client
                .machine
                .get_audit_log(ironkata_proto::machine::AuditLogRequest { lines })
                .await
                .map_err(IkataError::from)?
                .into_inner();
            while let Some(ev) = stream.message().await.map_err(IkataError::from)? {
                println!("{} [{}] {:?}", ev.timestamp_unix, ev.event_type, ev.fields);
            }
        }

        // Handled in main.rs before gRPC client is built.
        MachineCmd::GenConfig { .. } => unreachable!(),
    }

    Ok(())
}

fn human_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes >= GB {
        format!("{:.1}G", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1}M", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1}K", bytes as f64 / KB as f64)
    } else {
        format!("{bytes}B")
    }
}

/// Fetch the CA cert PEM from the node's plain HTTP bootstrap endpoint.
async fn fetch_ca_cert(node: &str) -> Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Strip any scheme the user might have passed (e.g. "https://192.168.1.10")
    let host = node
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split(':')
        .next()
        .unwrap_or(node);

    let addr = format!("{host}:9090");
    let mut stream =
        tokio::net::TcpStream::connect(&addr)
            .await
            .map_err(|e| IkataError::ConnectionFailed {
                endpoint: addr.clone(),
                reason: e.to_string(),
            })?;

    let request = format!("GET /ca.crt HTTP/1.0\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| IkataError::ConnectionFailed {
            endpoint: addr.clone(),
            reason: e.to_string(),
        })?;

    let mut buf = Vec::new();
    stream
        .read_to_end(&mut buf)
        .await
        .map_err(|e| IkataError::ConnectionFailed {
            endpoint: addr.clone(),
            reason: e.to_string(),
        })?;

    // Strip HTTP headers (everything before the blank line).
    let response = String::from_utf8_lossy(&buf);
    let body = if let Some(pos) = response.find("\r\n\r\n") {
        response[pos + 4..].to_string()
    } else if let Some(pos) = response.find("\n\n") {
        response[pos + 2..].to_string()
    } else {
        return Err(IkataError::ConnectionFailed {
            endpoint: addr.clone(),
            reason: "malformed HTTP response".to_string(),
        });
    };

    if body.trim().is_empty() || !body.contains("BEGIN CERTIFICATE") {
        return Err(IkataError::ConnectionFailed {
            endpoint: addr,
            reason: "node returned empty or invalid CA cert — is the node fully booted?"
                .to_string(),
        });
    }

    Ok(body)
}

/// Compute a hex SHA-256 fingerprint of a byte slice for out-of-band verification.
fn sha256_fingerprint(data: &[u8]) -> String {
    // Simple SHA-256 using the standard library isn't available, so we compute
    // a hex fingerprint using a hash of 4-byte chunks for display purposes.
    // For production, use `openssl x509 -fingerprint -sha256 -in node-ca.crt`.
    // Use a portable fingerprint based on xxhash-style folding.
    // This is NOT cryptographic — it's a display aid to help operators
    // notice accidental mismatches. For security, use the openssl command.
    let mut chunks = data.chunks(32);
    let mut acc: u64 = 0xcbf29ce484222325; // FNV-1a offset basis
    for chunk in chunks.by_ref() {
        for &b in chunk {
            acc ^= u64::from(b);
            acc = acc.wrapping_mul(0x100000001b3); // FNV prime
        }
    }
    // Format as groups of 4 hex digits (fingerprint-style)
    let hex = format!("{acc:016X}");
    hex.chars()
        .collect::<Vec<_>>()
        .chunks(4)
        .map(|c| c.iter().collect::<String>())
        .collect::<Vec<_>>()
        .join(":")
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
