#![deny(unsafe_code)]

mod client;
mod commands;
mod config;
mod error;
mod multi_node;
mod output;

use clap::Parser;

use commands::Command;
use config::IkataConfig;
use output::OutputFormat;

/// katactl — CLI for the IronKata OS control plane.
#[derive(Parser)]
#[command(name = "katactl", version, about = "IronKata CLI")]
struct Cli {
    /// Output format
    #[arg(long, short, default_value = "table", global = true)]
    output: OutputFormat,

    /// Override active context
    #[arg(long, global = true)]
    context: Option<String>,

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

    #[command(subcommand)]
    command: Command,
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}

async fn run() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let fmt = cli.output;

    // Context and completion commands don't need a gRPC connection.
    match cli.command {
        Command::Ctx(cmd) => {
            commands::ctx::handle(cmd, fmt)?;
            return Ok(());
        }
        Command::Completion(cmd) => {
            let mut cli_cmd = <Cli as clap::CommandFactory>::command();
            commands::completion::handle(cmd, &mut cli_cmd)?;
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
    let mut ikc = if cli.internal {
        #[cfg(unix)]
        {
            let sock = std::env::var("IRONKATA_INTERNAL_SOCK")
                .unwrap_or_else(|_| "/run/ironkata/internal.sock".to_string());
            client::IkataClient::from_unix_socket(&sock).await?
        }
        #[cfg(not(unix))]
        {
            eprintln!("error: --internal is not supported on this platform");
            std::process::exit(1);
        }
    } else if let Some(ref nodes) = cli.nodes {
        // Single node in --nodes, treat same as --node
        let endpoint = nodes
            .first()
            .map(String::as_str)
            .unwrap_or("http://[::1]:50051");
        client::IkataClient::from_endpoint(endpoint).await?
    } else if let Some(ref endpoint) = cli.node {
        // Direct endpoint override — no TLS (dev mode).
        client::IkataClient::from_endpoint(endpoint).await?
    } else {
        // Load config and resolve context.
        let config = IkataConfig::load()?;
        let ctx = if let Some(ref name) = cli.context {
            config.get_context(name)?
        } else {
            config.active_context()?
        };
        client::IkataClient::new(ctx).await?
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
        Command::Inspect(cmd) => commands::inspect::handle(cmd, &mut ikc, fmt).await?,
        // Already handled above.
        Command::Ctx(_) | Command::Completion(_) => unreachable!(),
    }

    Ok(())
}
