use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::Value;

use crate::client::KatanaClient;
use crate::error::{KatanaError, Result};
use crate::output::{self, OutputFormat, Printable};

use katana_proto::machine::BootPhaseRequest;
use katana_proto::resource::{GetResourceRequest, ResourceHistoryRequest, WatchResourcesRequest};

#[derive(Args, Debug)]
pub struct GetArgs {
    /// Resource type (Workload, Tenant, Volume, Service, MachineResource, MachineStatus)
    pub resource_type: String,
    /// Optional resource ID or name
    pub id: Option<String>,
}

#[derive(Args, Debug)]
pub struct WatchArgs {
    /// Resource kind to watch (e.g. Workload, Tenant, BootPhase)
    pub kind: String,
    /// Namespace filter (empty = all namespaces)
    #[arg(long, default_value = "")]
    pub namespace: String,
    /// Replay machine-resource events newer than this durable sequence
    #[arg(long, default_value_t = 0)]
    pub resume_after_sequence: u64,
    /// Replay from a stable resume token, e.g. machine-resource-events:42
    #[arg(long, default_value = "")]
    pub resume_token: String,
}

#[derive(Args, Debug)]
pub struct HistoryArgs {
    /// Resource kind to replay (e.g. Service, NetworkAddress, MachineResource)
    pub kind: String,
    /// Optional resource name/id
    pub name: Option<String>,
    /// Replay events newer than this sequence
    #[arg(long, default_value_t = 0)]
    pub since_sequence: u64,
    /// Replay from a stable resume token, e.g. machine-resource-events:42
    #[arg(long, default_value = "")]
    pub resume_token: String,
    /// Maximum events to return
    #[arg(long, default_value_t = 256)]
    pub limit: u32,
}

#[derive(Subcommand, Debug)]
pub enum GetCmd {
    /// Get resources by type
    Get(GetArgs),
    /// Watch resources of a kind for live changes
    Watch(WatchArgs),
    /// Replay retained resource history
    History(HistoryArgs),
}

#[derive(Debug, Serialize)]
pub struct ResourceEntry {
    pub r#type: String,
    pub id: String,
    pub name: String,
    pub phase: String,
    pub namespace: String,
    pub generation: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub spec: Option<Value>,
}

#[derive(Debug, Serialize)]
pub struct ResourceList(pub Vec<ResourceEntry>);

impl Printable for ResourceList {
    fn print_table(&self) {
        let mut table = output::styled_table(&["TYPE", "ID", "NAME", "PHASE", "NS", "GEN"]);
        for r in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&r.r#type),
                comfy_table::Cell::new(&r.id),
                comfy_table::Cell::new(&r.name),
                output::state_cell(&r.phase),
                comfy_table::Cell::new(&r.namespace),
                comfy_table::Cell::new(r.generation),
            ]);
        }
        println!("{table}");
    }
}

pub async fn handle(args: GetArgs, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    // Special-case: `katanactl get disks` uses MachineService.GetDisks
    // (works with --insecure for pre-bootstrap disk discovery).
    if args.resource_type.eq_ignore_ascii_case("disks")
        || args.resource_type.eq_ignore_ascii_case("disk")
    {
        return handle_get_disks(client, fmt).await;
    }
    if args.resource_type.eq_ignore_ascii_case("machinestatus") {
        return handle_machine_status(client, args.id.as_deref(), fmt).await;
    }

    let req = GetResourceRequest {
        r#type: args.resource_type,
        id: args.id.unwrap_or_default(),
    };

    let resp = client
        .resource
        .get_resource(req)
        .await
        .map_err(KatanaError::from)?
        .into_inner();

    let entries: Vec<ResourceEntry> = resp
        .resources
        .into_iter()
        .map(|r| ResourceEntry {
            r#type: r.r#type,
            id: r.id,
            name: r.name,
            phase: r.phase,
            namespace: r.namespace,
            generation: r.generation,
            spec: parse_resource_spec(&r.spec_json),
        })
        .collect();

    output::print(&ResourceList(entries), fmt);

    Ok(())
}

async fn handle_machine_status(
    client: &mut KatanaClient,
    id: Option<&str>,
    fmt: OutputFormat,
) -> Result<()> {
    let mut entries = Vec::new();
    if matches!(id, None | Some("current")) {
        let status = client
            .machine
            .get_boot_phase(BootPhaseRequest {})
            .await?
            .into_inner();
        entries.push(ResourceEntry {
            r#type: "MachineStatus".into(),
            id: "current".into(),
            name: "current".into(),
            phase: status.phase,
            namespace: String::new(),
            generation: 0,
            spec: None,
        });
    }
    output::print(&ResourceList(entries), fmt);
    Ok(())
}

fn parse_resource_spec(spec_json: &str) -> Option<Value> {
    let trimmed = spec_json.trim();
    if trimmed.is_empty() {
        return None;
    }
    serde_json::from_str(trimmed)
        .ok()
        .or_else(|| Some(Value::String(trimmed.to_string())))
}

fn human_size(bytes: u64) -> String {
    const GB: u64 = 1_000_000_000;
    const TB: u64 = 1_000_000_000_000;
    if bytes >= TB {
        format!("{:.1} TB", bytes as f64 / TB as f64)
    } else {
        format!("{:.1} GB", bytes as f64 / GB as f64)
    }
}

async fn handle_get_disks(client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    let resp = client
        .machine
        .get_disks(katana_proto::machine::GetDisksRequest {})
        .await
        .map_err(KatanaError::from)?
        .into_inner();

    #[derive(Debug, Serialize)]
    struct DiskRow {
        device: String,
        model: String,
        size: String,
        transport: String,
        read_only: bool,
        in_use: bool,
    }

    let rows: Vec<DiskRow> = resp
        .disks
        .iter()
        .map(|d| DiskRow {
            device: d.device.clone(),
            model: d.model.clone(),
            size: human_size(d.size_bytes),
            transport: d.transport.clone(),
            read_only: d.read_only,
            in_use: d.in_use,
        })
        .collect();

    match fmt {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&rows).unwrap_or_default()
            );
        }
        _ => {
            let mut table =
                output::styled_table(&["DEVICE", "MODEL", "SIZE", "TRANSPORT", "RO", "IN USE"]);
            for d in &rows {
                table.add_row([
                    d.device.as_str(),
                    d.model.as_str(),
                    d.size.as_str(),
                    d.transport.as_str(),
                    if d.read_only { "yes" } else { "no" },
                    if d.in_use { "yes" } else { "no" },
                ]);
            }
            println!("{table}");
            if rows.is_empty() {
                println!("(no block devices found)");
            }
        }
    }

    Ok(())
}

pub async fn handle_watch(args: WatchArgs, client: &mut KatanaClient) -> Result<()> {
    use katana_proto::resource::ResourceEventType;

    let req = WatchResourcesRequest {
        kind: args.kind.clone(),
        namespace: args.namespace.clone(),
        resume_after_sequence: args.resume_after_sequence,
        resume_token: args.resume_token.clone(),
    };

    let mut stream = client
        .resource
        .watch_resources(req)
        .await
        .map_err(KatanaError::from)?
        .into_inner();

    println!("Watching kind={} (Ctrl-C to stop)...", args.kind);

    loop {
        match stream.message().await {
            Ok(Some(event)) => {
                let event_label = match event.event_type {
                    t if t == ResourceEventType::ResourceCreated as i32 => "CREATED",
                    t if t == ResourceEventType::ResourceUpdated as i32 => "UPDATED",
                    t if t == ResourceEventType::ResourceDeleted as i32 => "DELETED",
                    _ => "UNKNOWN",
                };
                if let Some(r) = event.resource {
                    let sequence = if event.sequence == 0 {
                        String::new()
                    } else {
                        format!(" seq={}", event.sequence)
                    };
                    let resume_token = if event.resume_token.is_empty() {
                        String::new()
                    } else {
                        format!(" token={}", event.resume_token)
                    };
                    println!(
                        "{:<8} {}/{} phase={} gen={}{}{}",
                        event_label,
                        if r.namespace.is_empty() {
                            "cluster".to_string()
                        } else {
                            r.namespace.clone()
                        },
                        r.name,
                        r.phase,
                        r.generation,
                        sequence,
                        resume_token
                    );
                    if event.old_resource.is_some() {
                        if let Some(old) = event.old_resource {
                            println!("         (was phase={} gen={})", old.phase, old.generation);
                        }
                    }
                }
            }
            Ok(None) => {
                println!("Stream closed by server.");
                break;
            }
            Err(e) => {
                return Err(KatanaError::from(e));
            }
        }
    }

    Ok(())
}

pub async fn handle_history(
    args: HistoryArgs,
    client: &mut KatanaClient,
    fmt: OutputFormat,
) -> Result<()> {
    let resp = client
        .resource
        .get_resource_history(ResourceHistoryRequest {
            kind: args.kind,
            name: args.name.unwrap_or_default(),
            since_sequence: args.since_sequence,
            limit: args.limit,
            resume_token: args.resume_token,
        })
        .await
        .map_err(KatanaError::from)?
        .into_inner();

    #[derive(Debug, Serialize)]
    struct HistoryEvent {
        sequence: u64,
        event_type: String,
        resource_type: String,
        name: String,
        phase: String,
        generation: u64,
        #[serde(skip_serializing_if = "String::is_empty")]
        resume_token: String,
    }

    let events = resp
        .events
        .into_iter()
        .filter_map(|event| {
            let resource = event.resource?;
            Some(HistoryEvent {
                sequence: event.sequence,
                event_type: match event.event_type {
                    t if t == katana_proto::resource::ResourceEventType::ResourceCreated as i32 => {
                        "created".into()
                    }
                    t if t == katana_proto::resource::ResourceEventType::ResourceUpdated as i32 => {
                        "updated".into()
                    }
                    t if t == katana_proto::resource::ResourceEventType::ResourceDeleted as i32 => {
                        "deleted".into()
                    }
                    _ => "unknown".into(),
                },
                resource_type: resource.r#type,
                name: resource.name,
                phase: resource.phase,
                generation: resource.generation,
                resume_token: event.resume_token,
            })
        })
        .collect::<Vec<_>>();

    match fmt {
        OutputFormat::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "next_resume_sequence": resp.next_resume_sequence,
                    "next_resume_token": resp.next_resume_token,
                    "events": events,
                }))
                .unwrap_or_default()
            );
        }
        _ => {
            let mut table =
                output::styled_table(&["SEQ", "EVENT", "TYPE", "NAME", "PHASE", "GEN", "TOKEN"]);
            for event in events {
                table.add_row(vec![
                    comfy_table::Cell::new(event.sequence),
                    comfy_table::Cell::new(event.event_type),
                    comfy_table::Cell::new(event.resource_type),
                    comfy_table::Cell::new(event.name),
                    output::state_cell(&event.phase),
                    comfy_table::Cell::new(event.generation),
                    comfy_table::Cell::new(event.resume_token),
                ]);
            }
            println!("{table}");
            println!("next resume sequence: {}", resp.next_resume_sequence);
            println!("next resume token: {}", resp.next_resume_token);
        }
    }

    Ok(())
}
