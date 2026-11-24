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

/// katanactl — CLI for the Katana OS control plane.
#[derive(Parser)]
#[command(name = "katanactl", version, about = "Katana CLI")]
struct Cli {
    /// Output format for listing commands
    #[arg(long, short, default_value = "table", global = true)]
    format: OutputFormat,

    /// Override active context
    #[arg(long, global = true)]
    context: Option<String>,

    /// Path to katanactl config file
    #[arg(long, global = true)]
    config: Option<PathBuf>,

    /// Override node endpoint for this invocation
    #[arg(long, global = true)]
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
        Command::ApplyConfig(ref args) => {
            let nodes: Vec<&str> = cli
                .nodes
                .as_ref()
                .map(|nodes| nodes.iter().map(String::as_str).collect())
                .or_else(|| cli.node.as_deref().map(|node| vec![node]))
                .ok_or("apply-config requires global --nodes <IP> or --node <IP>")?;
            for node in nodes {
                commands::machine::handle_apply_config(
                    node,
                    &args.file,
                    cli.ca.as_deref(),
                    cli.insecure,
                )
                .await?;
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
                installer_image.as_deref(),
                installer_public_key.as_deref(),
                schematic_id.as_deref(),
                factory_version,
                factory_url.as_deref(),
                factory_variant,
                extensions.clone(),
                hostname.as_deref(),
            )?;
            return Ok(());
        }
        Command::Machine(commands::machine::MachineCmd::Bootstrap { ref node, ref out }) => {
            commands::machine::handle_bootstrap(node, out.as_deref()).await?;
            return Ok(());
        }
        Command::Machine(commands::machine::MachineCmd::ApplyConfig {
            ref node,
            ref file,
            ref token,
            dry_run,
        }) => {
            if let Some(token) = token {
                commands::machine::handle_apply_configuration(
                    node,
                    file,
                    token,
                    dry_run,
                    cli.ca.as_deref(),
                    cli.insecure,
                )
                .await?;
            } else {
                commands::machine::handle_apply_config(node, file, cli.ca.as_deref(), cli.insecure)
                    .await?;
            }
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

    // Multi-node fan-out for machine version
    if let Some(ref node_list) = cli.nodes {
        if node_list.len() > 1 {
            if let Command::Machine(commands::machine::MachineCmd::Version) = &cli.command {
                let mnc = multi_node::MultiNodeClient::connect_all(node_list).await?;
                commands::machine::handle_multi_node_version(mnc, fmt).await?;
                return Ok(());
            }
        }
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
            eprintln!("error: --internal is not supported on this platform");
            std::process::exit(1);
        }
    } else if let Some(ref nodes) = cli.nodes {
        let endpoint = nodes
            .first()
            .map(String::as_str)
            .unwrap_or("http://[::1]:50051");
        client::KatanaClient::from_endpoint(
            endpoint,
            &client::TlsOverride::from_flags(
                cli.insecure,
                cli.ca.as_deref(),
                cli.cert.as_deref(),
                cli.key.as_deref(),
            )?,
        )
        .await
        .map(|client| (client, endpoint.to_string()))?
    } else if let Some(ref endpoint) = cli.node {
        client::KatanaClient::from_endpoint(
            endpoint,
            &client::TlsOverride::from_flags(
                cli.insecure,
                cli.ca.as_deref(),
                cli.cert.as_deref(),
                cli.key.as_deref(),
            )?,
        )
        .await
        .map(|client| (client, endpoint.clone()))?
    } else {
        // Load config and resolve context.
        let config = KatanaConfig::load()?;
        let ctx = if let Some(ref name) = cli.context {
            config.get_context(name)?
        } else {
            config.active_context()?
        };
        client::KatanaClient::new(ctx)
            .await
            .map(|client| (client, ctx.primary_endpoint().to_string()))?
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
    fn parses_talos_style_apply_config() {
        let cli = Cli::try_parse_from([
            "katanactl",
            "apply-config",
            "--insecure",
            "--nodes",
            "192.0.2.10",
            "--file",
            "machineconfig.yaml",
        ])
        .unwrap();

        assert!(cli.insecure);
        assert_eq!(
            cli.nodes.as_deref(),
            Some(["192.0.2.10".to_string()].as_slice())
        );
        assert!(matches!(cli.command, Command::ApplyConfig(_)));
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
        assert!(matches!(
            cli.command,
            Command::Machine(commands::machine::MachineCmd::ApplyConfig {
                node,
                file,
                token: Some(token),
                dry_run: true,
            }) if node == "192.0.2.10" && file == "provisioning.yaml" && token == "bootstrap-token"
        ));
    }
}
