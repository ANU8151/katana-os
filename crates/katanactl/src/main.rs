#![deny(unsafe_code)]

mod client;
mod commands;
mod config;
mod error;
mod multi_node;
mod output;
mod tui;

use clap::Parser;
use std::path::PathBuf;

use commands::Command;
use config::KatanaConfig;
use output::OutputFormat;

const NODE_OVERRIDE_HELP: &str = "Override node endpoint for this invocation";

/// katanactl — CLI for the Katana OS control plane.
#[derive(Parser)]
#[command(
    name = "katanactl",
    version = concat!(env!("CARGO_PKG_VERSION"), " (", env!("KATANA_GIT_SHA"), " ", env!("KATANA_BUILD_DATE"), ")"),
    about = "Katana CLI",
    mut_subcommands(Cli::with_node_override)
)]
struct Cli {
    /// Output format for listing commands
    #[arg(long, default_value = "table", global = true)]
    format: OutputFormat,

    /// Override active context
    #[arg(long, global = true)]
    context: Option<String>,

    /// Path to katanactl config file
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    #[arg(long, help = NODE_OVERRIDE_HELP)]
    node: Option<String>,

    /// Use the internal Unix socket (no TLS, local only) [Unix only]
    #[arg(long, global = true)]
    #[cfg_attr(not(unix), arg(hide = true))]
    internal: bool,

    /// Comma-separated list of node endpoints for multi-node fan-out
    #[arg(long, global = true, value_delimiter = ',')]
    nodes: Option<Vec<String>>,

    /// Explicitly trust a maintenance CA on first use for apply-config.
    /// For other HTTPS commands, disables server-certificate verification.
    #[arg(long, global = true)]
    insecure: bool,

    /// Path to PEM CA cert for server verification (https:// endpoints).
    #[arg(long, global = true)]
    ca: Option<String>,

    /// Path to PEM client cert for mTLS (paired with --key).
    #[arg(long, global = true)]
    cert: Option<String>,

    /// Path to PEM client key for mTLS (paired with --cert).
    #[arg(long, global = true)]
    key: Option<String>,

    #[command(subcommand)]
    command: Command,
}

impl Cli {
    fn with_node_override(command: clap::Command) -> clap::Command {
        // `ctx add` owns its repeatable `--node` for saved context defaults.
        if command.get_name() == "ctx" {
            return command;
        }
        command.arg(
            clap::Arg::new("node")
                .long("node")
                .value_name("NODE")
                .help(NODE_OVERRIDE_HELP)
                .global(true),
        )
    }

    fn apply_targets(&self) -> error::Result<&[String]> {
        self.nodes
            .as_deref()
            .or_else(|| self.node.as_ref().map(std::slice::from_ref))
            .filter(|nodes| !nodes.is_empty())
            .ok_or_else(|| {
                error::KatanaError::Other(
                    "apply-config requires --node <ADDR> or --nodes <ADDR>".into(),
                )
            })
    }

    fn runtime_connection(&self) -> error::Result<(Vec<String>, client::TlsOverride)> {
        let nodes = self
            .nodes
            .as_deref()
            .filter(|nodes| !nodes.is_empty())
            .or_else(|| self.node.as_ref().map(std::slice::from_ref));
        let tls = client::TlsOverride::from_flags(
            self.insecure,
            self.ca.as_deref(),
            self.cert.as_deref(),
            self.key.as_deref(),
        )?;
        if let Some(nodes) = nodes {
            if self.config.is_none() && self.context.is_none() {
                return Ok((nodes.to_vec(), tls));
            }
        }

        let config = match &self.config {
            Some(path) => KatanaConfig::load_from(path)?,
            None => KatanaConfig::load()?,
        };
        let ctx = match &self.context {
            Some(name) => config.get_context(name)?,
            None => config.active_context()?,
        };
        let primary_endpoint = [ctx.primary_endpoint().to_string()];
        let endpoints = nodes
            .unwrap_or(&primary_endpoint)
            .iter()
            .map(|endpoint| config::runtime_endpoint(endpoint).map(|uri| uri.to_string()))
            .collect::<error::Result<Vec<_>>>()?;
        Ok((endpoints, tls.with_context(ctx)?))
    }
}

#[tokio::main]
async fn main() {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    if let Err(e) = run().await {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}

async fn run() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    if cli.internal && !cfg!(unix) {
        return Err(
            "--internal requires a Unix domain socket and is unavailable on Windows".into(),
        );
    }
    if let Some(ref path) = cli.config {
        std::env::set_var("IKATA_CONFIG", path);
    }
    let fmt = cli.format;

    // Context, completion, gen-config, bootstrap, and apply-config don't need a gRPC connection.
    match cli.command {
        Command::Gen(command) => {
            commands::simple::handle_gen(command).await?;
            return Ok(());
        }
        Command::ApplyConfig(ref args)
        | Command::Machine(commands::machine::MachineCmd::ApplyConfig(ref args)) => {
            for node in cli.apply_targets()? {
                if let Some(token) = &args.token {
                    commands::machine::handle_apply_configuration(
                        node,
                        &args.file,
                        token,
                        args.dry_run,
                        cli.ca.as_deref(),
                        cli.insecure,
                    )
                    .await?;
                } else {
                    commands::machine::handle_apply_config(
                        node,
                        &args.file,
                        cli.ca.as_deref(),
                        cli.insecure,
                    )
                    .await?;
                }
            }
            return Ok(());
        }
        Command::Ctx(cmd) => {
            commands::ctx::handle(cmd, fmt)?;
            return Ok(());
        }
        Command::Completion(cmd) => {
            let mut cli_cmd = <Cli as clap::CommandFactory>::command();
            commands::completion::handle(cmd, &mut cli_cmd)?;
            return Ok(());
        }
        Command::Config(cmd) => {
            commands::config::handle(cmd)?;
            return Ok(());
        }
        Command::Template(cmd) => {
            commands::template::handle(cmd)?;
            return Ok(());
        }
        Command::Factory(cmd) => {
            commands::factory::handle(cmd, fmt).await?;
            return Ok(());
        }
        Command::Machine(commands::machine::MachineCmd::GenConfig {
            ref cluster_name,
            ref endpoint,
            ref out_dir,
            ref install_disk,
            ref installer_image,
            ref installer_public_key,
            ref schematic_id,
            ref factory_version,
            ref factory_url,
            ref factory_variant,
            ref extensions,
            ref hostname,
        }) => {
            commands::machine::handle_gen_config(
                cluster_name,
                endpoint,
                out_dir.as_deref(),
                install_disk.as_deref(),
                commands::config::FactoryArgs {
                    installer_image: installer_image.as_deref(),
                    installer_public_key: installer_public_key.as_deref(),
                    schematic_id: schematic_id.as_deref(),
                    factory_version,
                    factory_url: factory_url.as_deref(),
                    factory_variant,
                },
                extensions.clone(),
                hostname.as_deref(),
            )?;
            return Ok(());
        }
        Command::Machine(commands::machine::MachineCmd::Bootstrap { ref node, ref out }) => {
            commands::machine::handle_bootstrap(node, out.as_deref()).await?;
            return Ok(());
        }
        Command::Machine(commands::machine::MachineCmd::ConfigApply {
            ref file,
            dry_run: false,
            ref mode,
            warnings_as_errors: false,
        }) if cli.insecure && cli.node.is_some() && mode == "no-reboot" => {
            commands::machine::handle_apply_config(
                cli.node.as_deref().unwrap(),
                file,
                cli.ca.as_deref(),
                cli.insecure,
            )
            .await?;
            return Ok(());
        }
        // IssueCert without --internal uses the temporary TLS maintenance identity.
        // Flow: bootstrap and fingerprint check -> pinned temporary TLS -> mTLS.
        Command::Machine(commands::machine::MachineCmd::IssueCert {
            ref client_id,
            ref role,
            days,
            ref bootstrap_token,
            ref out_dir,
        }) if !cli.internal => {
            let node = cli.node.as_deref().unwrap_or("localhost");
            commands::machine::handle_issue_cert_maintenance(
                node,
                client_id,
                role,
                days,
                bootstrap_token.as_deref(),
                out_dir.as_deref(),
                cli.ca.as_deref(),
            )
            .await?;
            return Ok(());
        }
        _ => {}
    }

    // For all other commands, build a gRPC client.
    let (mut ikc, endpoint_label) = if cli.internal {
        #[cfg(unix)]
        {
            let sock = std::env::var("KATANA_INTERNAL_SOCK")
                .unwrap_or_else(|_| "/run/katana/internal.sock".to_string());
            (
                client::KatanaClient::from_unix_socket(&sock).await?,
                format!("unix://{sock}"),
            )
        }
        #[cfg(not(unix))]
        {
            unreachable!("unsupported internal connection was rejected before command dispatch");
        }
    } else {
        let (endpoints, tls) = cli.runtime_connection()?;
        if endpoints.len() > 1
            && matches!(
                &cli.command,
                Command::Machine(commands::machine::MachineCmd::Version)
            )
        {
            let mnc = multi_node::MultiNodeClient::connect_all(&endpoints, &tls).await?;
            commands::machine::handle_multi_node_version(mnc, fmt).await?;
            return Ok(());
        }
        let endpoint = &endpoints[0];
        (
            client::KatanaClient::from_endpoint(endpoint, &tls).await?,
            endpoint.clone(),
        )
    };

    match cli.command {
        Command::Machine(cmd) => commands::machine::handle(cmd, &mut ikc, fmt).await?,
        Command::Tenant(cmd) => commands::tenant::handle(cmd, &mut ikc, fmt).await?,
        Command::Workload(cmd) => commands::workload::handle(cmd, &mut ikc, fmt).await?,
        Command::Network(cmd) => commands::network::handle(cmd, &mut ikc, fmt).await?,
        Command::Storage(cmd) => commands::storage::handle(cmd, &mut ikc, fmt).await?,
        Command::Gateway(cmd) => commands::gateway::handle(cmd, &mut ikc, fmt).await?,
        Command::Resources(cmd) => commands::resources::handle(cmd, &mut ikc, fmt).await?,
        Command::Logs(cmd) => commands::logs::handle(cmd, &mut ikc, fmt).await?,
        Command::Attestation(cmd) => commands::attestation::handle(cmd, &mut ikc, fmt).await?,
        Command::Secret(cmd) => commands::secret::handle(cmd, &mut ikc, fmt).await?,
        Command::Get(args) => commands::get::handle(args, &mut ikc, fmt).await?,
        Command::Watch(args) => commands::get::handle_watch(args, &mut ikc).await?,
        Command::History(args) => commands::get::handle_history(args, &mut ikc, fmt).await?,
        Command::Inspect(cmd) => commands::inspect::handle(cmd, &mut ikc, fmt).await?,
        Command::Compose(cmd) => commands::compose::handle(cmd, &mut ikc).await?,
        Command::Tui => tui::run(&mut ikc, endpoint_label).await?,
        // Already handled above.
        Command::Gen(_)
        | Command::ApplyConfig(_)
        | Command::Ctx(_)
        | Command::Factory(_)
        | Command::Completion(_)
        | Command::Config(_)
        | Command::Template(_) => unreachable!(),
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_artifact_format_is_independent_of_output_format() {
        use commands::factory::FactoryCmd;

        for action in ["artifact", "submit-job", "download"] {
            let cli = Cli::try_parse_from([
                "katanactl",
                "factory",
                action,
                "schematic",
                "v1.0.0",
                "iso",
                "--format",
                "json",
            ])
            .unwrap();
            assert_eq!(cli.format, OutputFormat::Json);
            match cli.command {
                Command::Factory(
                    FactoryCmd::Artifact {
                        artifact_format, ..
                    }
                    | FactoryCmd::SubmitJob {
                        artifact_format, ..
                    }
                    | FactoryCmd::Download {
                        artifact_format, ..
                    },
                ) => assert_eq!(artifact_format, "iso"),
                _ => panic!("expected a factory artifact command"),
            }
        }
    }

    #[test]
    fn ctx_add_keeps_context_nodes_separate_from_node_override() {
        let cli = Cli::try_parse_from([
            "katanactl",
            "--node",
            "192.0.2.10",
            "ctx",
            "add",
            "prod",
            "https://192.0.2.20:50051",
            "--node",
            "192.0.2.20",
            "--node",
            "192.0.2.21",
        ])
        .unwrap();

        assert_eq!(cli.node.as_deref(), Some("192.0.2.10"));
        assert!(matches!(
            cli.command,
            Command::Ctx(commands::ctx::CtxCmd::Add { nodes, .. })
                if nodes == ["192.0.2.20", "192.0.2.21"]
        ));
    }

    #[test]
    fn parses_talos_style_gen_config() {
        let cli = Cli::try_parse_from([
            "katanactl",
            "gen",
            "config",
            "prod",
            "https://192.0.2.10:50051",
            "--install-disk",
            "/dev/sda",
            "--factory",
            "https://factory.example.com",
            "--schematic-id",
            "abc123",
        ])
        .unwrap();

        assert!(matches!(cli.command, Command::Gen(_)));
    }

    #[test]
    fn both_apply_paths_accept_node_and_file_aliases() {
        for command in [&["apply-config"][..], &["machine", "apply-config"][..]] {
            for (node_flag, file_flag) in [("--node", "--file"), ("--nodes", "-f")] {
                let mut argv = vec!["katanactl"];
                argv.extend_from_slice(command);
                argv.extend([
                    "--insecure",
                    node_flag,
                    "172.20.10.2",
                    file_flag,
                    r".\machineconfig.yaml",
                    "--format",
                    "json",
                ]);
                let cli = Cli::try_parse_from(argv).unwrap();
                assert!(cli.insecure);
                assert_eq!(cli.apply_targets().unwrap(), ["172.20.10.2"]);
                assert_eq!(cli.format, OutputFormat::Json);
                let args = match cli.command {
                    Command::ApplyConfig(args)
                    | Command::Machine(commands::machine::MachineCmd::ApplyConfig(args)) => args,
                    _ => panic!("expected apply-config"),
                };
                assert_eq!(args.file, r".\machineconfig.yaml");
            }
        }
    }

    #[test]
    fn parses_provisioning_apply_config() {
        let cli = Cli::try_parse_from([
            "katanactl",
            "machine",
            "apply-config",
            "--node",
            "192.0.2.10",
            "--token",
            "bootstrap-token",
            "--file",
            "provisioning.yaml",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(cli.apply_targets().unwrap(), ["192.0.2.10"]);
        assert!(matches!(
            cli.command,
            Command::Machine(commands::machine::MachineCmd::ApplyConfig(
                commands::simple::ApplyConfigArgs { file, token: Some(token), dry_run: true }
            )) if file == "provisioning.yaml" && token == "bootstrap-token"
        ));
    }

    #[test]
    fn machine_events_accepts_short_follow_with_output_format() {
        let cli = Cli::try_parse_from(["katanactl", "machine", "events", "-f", "--format", "json"])
            .unwrap();

        assert_eq!(cli.format, OutputFormat::Json);
        assert!(matches!(
            cli.command,
            Command::Machine(commands::machine::MachineCmd::Events { follow: true })
        ));
    }

    #[test]
    fn parses_runtime_commands_with_windows_config_path() {
        for command in [
            &["machine", "version"][..],
            &["get", "machinestatus"],
            &["machine", "logs", "--tail", "10", "--follow"],
            &["logs", "node", "--follow"],
            &["logs", "tenant", "demo", "--follow"],
            &["machine", "services"],
            &["machine", "reboot", "--force"],
        ] {
            let mut argv = vec!["katanactl", "--config", r".\kataconfig"];
            argv.extend_from_slice(command);
            let cli = Cli::try_parse_from(argv).unwrap();
            assert_eq!(cli.config, Some(PathBuf::from(r".\kataconfig")));
            assert!(!cli.internal);
        }
    }
}
