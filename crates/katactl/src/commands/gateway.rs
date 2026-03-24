use clap::Subcommand;
use serde::Serialize;

use crate::client::KatanaClient;
use crate::error::{KatanaError, Result};
use crate::output::{self, OutputFormat, Printable};

#[derive(Subcommand)]
pub enum GatewayCmd {
    /// Gateway rule management
    #[command(subcommand)]
    Rules(RulesCmd),

    /// eBPF map inspection
    #[command(subcommand)]
    Bpf(BpfCmd),

    /// Show gateway status
    Status,
}

#[derive(Subcommand)]
pub enum RulesCmd {
    /// List gateway rules
    List {
        /// Filter by tenant
        #[arg(long)]
        tenant: Option<String>,
    },

    /// Add a gateway rule from YAML
    Add {
        /// Path to rule YAML file
        #[arg(short, long)]
        file: String,
    },

    /// Remove a gateway rule
    Remove {
        /// Rule ID
        id: String,

        /// Tenant name
        #[arg(long)]
        tenant: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum BpfCmd {
    /// Inspect a BPF map
    Maps {
        /// BPF map name
        #[arg(long)]
        inspect: String,
    },
}

#[derive(Debug, Serialize)]
pub struct RuleListEntry {
    pub id: String,
    pub tenant: String,
    pub direction: String,
    pub action: String,
    pub src_cidr: String,
    pub dst_cidr: String,
    pub proto: String,
    pub ports: String,
}

#[derive(Debug, Serialize)]
pub struct RuleList(pub Vec<RuleListEntry>);

impl Printable for RuleList {
    fn print_table(&self) {
        let mut table = output::styled_table(&[
            "TENANT",
            "DIRECTION",
            "ACTION",
            "SRC CIDR",
            "DST CIDR",
            "PROTO",
            "PORTS",
            "ID",
        ]);
        for r in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&r.tenant),
                comfy_table::Cell::new(&r.direction),
                output::state_cell(&r.action),
                output::ip_cell(&r.src_cidr),
                output::ip_cell(&r.dst_cidr),
                comfy_table::Cell::new(&r.proto),
                comfy_table::Cell::new(&r.ports),
                comfy_table::Cell::new(&r.id),
            ]);
        }
        println!("{table}");
    }
}

#[derive(Debug, Serialize)]
pub struct GatewayStatusInfo {
    pub ebpf_loaded: bool,
    pub active_rules: u32,
    pub packets_processed: u64,
    pub packets_dropped: u64,
}

impl Printable for GatewayStatusInfo {
    fn print_table(&self) {
        let mut table = output::styled_table(&["FIELD", "VALUE"]);
        table.add_row(vec![
            comfy_table::Cell::new("eBPF Loaded"),
            output::state_cell(&self.ebpf_loaded.to_string()),
        ]);
        table.add_row(vec!["Active Rules", &self.active_rules.to_string()]);
        table.add_row(vec![
            "Packets Processed",
            &self.packets_processed.to_string(),
        ]);
        table.add_row(vec!["Packets Dropped", &self.packets_dropped.to_string()]);
        println!("{table}");
    }
}

pub async fn handle(cmd: GatewayCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        GatewayCmd::Rules(rules_cmd) => handle_rules(rules_cmd, client, fmt).await,
        GatewayCmd::Bpf(bpf_cmd) => handle_bpf(bpf_cmd, client, fmt).await,
        GatewayCmd::Status => handle_status(client, fmt).await,
    }
}

async fn handle_rules(cmd: RulesCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        RulesCmd::List { tenant } => {
            let resp = client
                .gateway
                .list_rules(katana_proto::gateway::ListRulesRequest {
                    tenant: tenant.unwrap_or_default(),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let entries: Vec<RuleListEntry> = resp
                .rules
                .iter()
                .map(|r| {
                    let dir_str = if r.direction == 1 {
                        "EGRESS"
                    } else {
                        "INGRESS"
                    };
                    let action_str = match r.action {
                        1 => "DROP",
                        2 => "DNAT",
                        _ => "ALLOW",
                    };
                    RuleListEntry {
                        id: r.rule_id.clone(),
                        tenant: r.tenant.clone(),
                        direction: dir_str.to_string(),
                        action: action_str.to_string(),
                        src_cidr: r.src_cidr.clone(),
                        dst_cidr: r.dst_cidr.clone(),
                        proto: r.proto.clone(),
                        ports: r.port_range.clone(),
                    }
                })
                .collect();

            output::print(&RuleList(entries), fmt);
        }

        RulesCmd::Add { file } => {
            let yaml = std::fs::read_to_string(&file).map_err(|e| KatanaError::InvalidFile {
                path: file.into(),
                reason: e.to_string(),
            })?;

            let doc: serde_yaml::Value =
                serde_yaml::from_str(&yaml).map_err(|e| KatanaError::InvalidFile {
                    path: "(stdin)".into(),
                    reason: format!("YAML parse: {e}"),
                })?;

            let direction = match doc["direction"]
                .as_str()
                .unwrap_or("ingress")
                .to_lowercase()
                .as_str()
            {
                "egress" => 1,
                _ => 0,
            };
            let action = match doc["action"]
                .as_str()
                .unwrap_or("allow")
                .to_lowercase()
                .as_str()
            {
                "drop" => 1,
                "dnat" => 2,
                _ => 0,
            };

            let resp = client
                .gateway
                .add_rule(katana_proto::gateway::AddRuleRequest {
                    rule: Some(katana_proto::gateway::GatewayRule {
                        rule_id: String::new(),
                        tenant: doc["tenant"].as_str().unwrap_or("").to_string(),
                        direction,
                        action,
                        src_cidr: doc["src_cidr"].as_str().unwrap_or("").to_string(),
                        dst_cidr: doc["dst_cidr"].as_str().unwrap_or("").to_string(),
                        proto: doc["proto"]
                            .as_str()
                            .map(|s| s.to_string())
                            .or_else(|| doc["proto"].as_u64().map(|n| n.to_string()))
                            .unwrap_or_default(),
                        port_range: doc["port_range"]
                            .as_str()
                            .map(|s| s.to_string())
                            .or_else(|| doc["port_range"].as_u64().map(|n| format!("{n}-{n}")))
                            .unwrap_or_default(),
                        priority: doc["priority"].as_u64().unwrap_or(100) as u32,
                    }),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            println!("Rule added (id: {})", resp.rule_id);
        }

        RulesCmd::Remove { id, tenant: _ } => {
            client
                .gateway
                .remove_rule(katana_proto::gateway::RemoveRuleRequest {
                    rule_id: id.clone(),
                })
                .await
                .map_err(KatanaError::from)?;

            println!("Rule '{id}' removed.");
        }
    }

    Ok(())
}

async fn handle_bpf(cmd: BpfCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        BpfCmd::Maps { inspect: map_name } => {
            let resp = client
                .gateway
                .inspect_bpf_map(katana_proto::gateway::InspectBpfMapRequest {
                    map_name: map_name.clone(),
                    max_entries: 1000,
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            if resp.entries.is_empty() {
                println!("BPF map '{map_name}' is empty.");
                return Ok(());
            }

            match fmt {
                OutputFormat::Table => {
                    let mut table = output::styled_table(&["KEY", "VALUE"]);
                    for entry in &resp.entries {
                        table.add_row(vec![bytes_to_hex(&entry.key), bytes_to_hex(&entry.value)]);
                    }
                    println!("{table}");
                }
                OutputFormat::Json => {
                    let map: std::collections::HashMap<String, String> = resp
                        .entries
                        .iter()
                        .map(|e| (bytes_to_hex(&e.key), bytes_to_hex(&e.value)))
                        .collect();
                    if let Ok(json) = serde_json::to_string_pretty(&map) {
                        println!("{json}");
                    }
                }
                OutputFormat::Yaml => {
                    let map: std::collections::HashMap<String, String> = resp
                        .entries
                        .iter()
                        .map(|e| (bytes_to_hex(&e.key), bytes_to_hex(&e.value)))
                        .collect();
                    if let Ok(yaml) = serde_yaml::to_string(&map) {
                        print!("{yaml}");
                    }
                }
            }
        }
    }

    Ok(())
}

async fn handle_status(client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    let resp = client
        .gateway
        .get_gateway_status(katana_proto::gateway::GatewayStatusRequest {})
        .await
        .map_err(KatanaError::from)?
        .into_inner();

    let info = GatewayStatusInfo {
        ebpf_loaded: resp.ebpf_loaded,
        active_rules: resp.active_rules,
        packets_processed: resp.packets_processed,
        packets_dropped: resp.drops,
    };

    output::print(&info, fmt);
    Ok(())
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
