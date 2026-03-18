use clap::Args;
use serde::Serialize;

use crate::client::IkataClient;
use crate::error::{IkataError, Result};
use crate::output::{self, OutputFormat, Printable};

use ironkata_proto::resource::GetResourceRequest;

#[derive(Args, Debug)]
pub struct GetArgs {
    /// Resource type (Workload, Tenant, Volume)
    pub resource_type: String,
    /// Optional resource ID or name
    pub id: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ResourceEntry {
    pub r#type: String,
    pub id: String,
    pub name: String,
    pub phase: String,
}

#[derive(Debug, Serialize)]
pub struct ResourceList(pub Vec<ResourceEntry>);

impl Printable for ResourceList {
    fn print_table(&self) {
        let mut table = output::styled_table(&["TYPE", "ID", "NAME", "PHASE"]);
        for r in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&r.r#type),
                comfy_table::Cell::new(&r.id),
                comfy_table::Cell::new(&r.name),
                output::state_cell(&r.phase),
            ]);
        }
        println!("{table}");
    }
}

pub async fn handle(args: GetArgs, client: &mut IkataClient, fmt: OutputFormat) -> Result<()> {
    let req = GetResourceRequest {
        r#type: args.resource_type,
        id: args.id.unwrap_or_default(),
    };

    let resp = client
        .resource
        .get_resource(req)
        .await
        .map_err(IkataError::from)?
        .into_inner();

    let entries: Vec<ResourceEntry> = resp
        .resources
        .into_iter()
        .map(|r| ResourceEntry {
            r#type: r.r#type,
            id: r.id,
            name: r.name,
            phase: r.phase,
        })
        .collect();

    output::print(&ResourceList(entries), fmt);

    Ok(())
}
