use std::path::PathBuf;

use clap::Subcommand;
use serde::Serialize;

use crate::config::{IkataConfig, NodeContext};
use crate::error::Result;
use crate::output::{self, OutputFormat, Printable};

#[derive(Subcommand)]
pub enum CtxCmd {
    /// Add a new context
    Add {
        /// Context name
        name: String,

        /// gRPC endpoint (e.g. https://192.168.1.10:50051)
        endpoint: String,

        /// Path to client certificate
        #[arg(long)]
        cert: String,

        /// Path to client key
        #[arg(long)]
        key: String,

        /// Path to CA certificate
        #[arg(long)]
        ca: String,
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
    pub endpoint: String,
    pub active: bool,
}

#[derive(Debug, Serialize)]
pub struct ContextList(pub Vec<ContextListEntry>);

impl Printable for ContextList {
    fn print_table(&self) {
        let mut table = output::styled_table(&["", "NAME", "ENDPOINT"]);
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
            endpoint,
            cert,
            key,
            ca,
        } => {
            let mut config = IkataConfig::load().unwrap_or_default();

            config.contexts.insert(
                name.clone(),
                NodeContext {
                    endpoint,
                    client_cert: PathBuf::from(cert),
                    client_key: PathBuf::from(key),
                    ca_cert: PathBuf::from(ca),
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
            let mut config = IkataConfig::load()?;

            if !config.contexts.contains_key(&name) {
                return Err(crate::error::IkataError::ContextNotFound(name));
            }

            config.active_context = name.clone();
            config.save()?;
            println!("Switched to context '{name}'.");
        }

        CtxCmd::List => {
            let config = IkataConfig::load().unwrap_or_default();

            let entries: Vec<ContextListEntry> = config
                .contexts
                .iter()
                .map(|(name, ctx)| ContextListEntry {
                    name: name.clone(),
                    endpoint: ctx.endpoint.clone(),
                    active: name == &config.active_context,
                })
                .collect();

            if entries.is_empty() {
                println!("No contexts configured. Run 'ikata ctx add' to add one.");
                return Ok(());
            }

            output::print(&ContextList(entries), fmt);
        }

        CtxCmd::Remove { name } => {
            let mut config = IkataConfig::load()?;

            if config.contexts.remove(&name).is_none() {
                return Err(crate::error::IkataError::ContextNotFound(name));
            }

            if config.active_context == name {
                config.active_context = config
                    .contexts
                    .keys()
                    .next()
                    .cloned()
                    .unwrap_or_default();
            }

            config.save()?;
            println!("Context '{name}' removed.");
        }
    }

    Ok(())
}
