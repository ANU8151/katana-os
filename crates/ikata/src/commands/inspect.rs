use clap::Subcommand;
use serde::Serialize;

use crate::client::IkataClient;
use crate::error::{IkataError, Result};
use crate::output::{self, OutputFormat, Printable};

#[derive(Subcommand)]
pub enum InspectCmd {
    /// Show the controller-resource dependency graph (à la `talosctl inspect dependencies`)
    Dependencies {
        /// Output as Graphviz DOT instead of a table
        #[arg(long)]
        dot: bool,
    },
}

#[derive(Debug, Serialize)]
struct DepEdge {
    controller: String,
    kind: String,
    resource_type: String,
}

#[derive(Debug, Serialize)]
struct DepGraph(Vec<DepEdge>);

impl Printable for DepGraph {
    fn print_table(&self) {
        let mut table = output::styled_table(&["CONTROLLER", "KIND", "RESOURCE TYPE"]);
        for e in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&e.controller),
                comfy_table::Cell::new(&e.kind),
                comfy_table::Cell::new(&e.resource_type),
            ]);
        }
        println!("{table}");
    }
}

pub async fn handle(cmd: InspectCmd, client: &mut IkataClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        InspectCmd::Dependencies { dot } => {
            let resp = client
                .resource
                .inspect_dependencies(ironkata_proto::resource::InspectDepsRequest {})
                .await
                .map_err(IkataError::from)?
                .into_inner();

            if dot {
                // Emit Graphviz DOT format.
                println!("digraph ironkata_controllers {{");
                println!("  rankdir=LR;");
                println!("  node [shape=box];");
                for edge in &resp.edges {
                    if edge.kind == "output" {
                        println!(
                            "  \"{}\" -> \"{}\" [label=\"{}\", color=blue];",
                            edge.controller, edge.resource_type, edge.kind
                        );
                    } else {
                        println!(
                            "  \"{}\" -> \"{}\" [label=\"{}\", color=gray, style=dashed];",
                            edge.resource_type, edge.controller, edge.kind
                        );
                    }
                }
                println!("}}");
            } else {
                let graph = DepGraph(
                    resp.edges
                        .into_iter()
                        .map(|e| DepEdge {
                            controller: e.controller,
                            kind: e.kind,
                            resource_type: e.resource_type,
                        })
                        .collect(),
                );
                output::print(&graph, fmt);
            }
        }
    }
    Ok(())
}
