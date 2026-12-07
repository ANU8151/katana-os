use clap::Subcommand;
use serde::Serialize;

use crate::config::{KatanaConfig, NodeContext};
use crate::error::Result;
use crate::output::{self, OutputFormat, Printable};

#[derive(Subcommand)]
pub enum CtxCmd {
    /// Add a new context
    Add {
        /// Context name
        name: String,

        /// gRPC endpoint(s).  Repeat for multiple endpoints (first is primary).
        /// e.g.  https://192.168.1.10:50051
        #[arg(value_name = "ENDPOINT")]
        endpoints: Vec<String>,

        /// Client cert: file path, inline PEM, or base64-encoded PEM
        #[arg(long, default_value = "")]
        crt: String,

        /// Client key: file path, inline PEM, or base64-encoded PEM
        #[arg(long, default_value = "")]
        key: String,

        /// CA cert: file path, inline PEM, or base64-encoded PEM
        #[arg(long, default_value = "")]
        ca: String,

        /// Default target node IP for this context (repeat for multiple IPs)
        #[arg(long = "node", value_name = "IP")]
        nodes: Vec<String>,
    },

    /// Switch active context
    Use {
        /// Context name
        name: String,
    },

    /// List all contexts
    List,

    /// Remove a context
    Remove {
        /// Context name
        name: String,
    },
}

#[derive(Debug, Serialize)]
pub struct ContextListEntry {
    pub name: String,
    pub endpoint: String, // primary endpoint for display
    pub active: bool,
}

#[derive(Debug, Serialize)]
pub struct ContextList(pub Vec<ContextListEntry>);

impl Printable for ContextList {
    fn print_table(&self) {
        let mut table = output::styled_table(&["", "NAME", "ENDPOINTS"]);
        for ctx in &self.0 {
            let marker = if ctx.active { "\u{2192}" } else { " " };
            table.add_row(vec![
                comfy_table::Cell::new(marker),
                comfy_table::Cell::new(&ctx.name),
                output::ip_cell(&ctx.endpoint),
            ]);
        }
        println!("{table}");
    }
}

/// Context commands are local — they don't need a gRPC client.
pub fn handle(cmd: CtxCmd, fmt: OutputFormat) -> Result<()> {
    match cmd {
        CtxCmd::Add {
            name,
            endpoints,
            crt,
            key,
            ca,
            nodes,
        } => {
            let mut config = KatanaConfig::load().unwrap_or_default();

            config.contexts.insert(
                name.clone(),
                NodeContext {
                    endpoints,
                    nodes,
                    ca,
                    crt,
                    key,
                },
            );

            // If first context, make it active.
            if config.active_context.is_empty() {
                config.active_context = name.clone();
            }

            config.save()?;
            println!("Context '{name}' added.");
        }

        CtxCmd::Use { name } => {
            let mut config = KatanaConfig::load()?;

            if !config.contexts.contains_key(&name) {
                return Err(crate::error::KatanaError::ContextNotFound(name));
            }

            config.active_context = name.clone();
            config.save()?;
            println!("Switched to context '{name}'.");
        }

        CtxCmd::List => {
            let config = KatanaConfig::load().unwrap_or_default();

            let entries: Vec<ContextListEntry> = config
                .contexts
                .iter()
                .map(|(name, ctx)| ContextListEntry {
                    name: name.clone(),
                    endpoint: ctx.primary_endpoint().to_string(),
                    active: name == &config.active_context,
                })
                .collect();

            if entries.is_empty() {
                println!("No contexts configured. Run 'katana ctx add' to add one.");
                return Ok(());
            }

            output::print(&ContextList(entries), fmt);
        }

        CtxCmd::Remove { name } => {
            let mut config = KatanaConfig::load()?;

            if config.contexts.remove(&name).is_none() {
                return Err(crate::error::KatanaError::ContextNotFound(name));
            }

            if config.active_context == name {
                config.active_context = config.contexts.keys().next().cloned().unwrap_or_default();
            }

            config.save()?;
            println!("Context '{name}' removed.");
        }
    }

    Ok(())
}
