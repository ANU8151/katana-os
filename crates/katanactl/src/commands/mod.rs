pub mod attestation;
pub mod completion;
pub mod compose;
pub mod config;
pub mod ctx;
pub mod factory;
pub mod gateway;
pub mod get;
pub mod inspect;
pub mod logs;
pub mod machine;
pub mod network;
pub mod resources;
pub mod secret;
pub mod simple;
pub mod storage;
pub mod template;
pub mod tenant;
pub mod workload;

use clap::Subcommand;

#[derive(Subcommand)]
pub enum Command {
    /// Talos-style local configuration generation
    #[command(subcommand)]
    Gen(simple::GenCmd),

    /// Apply MachineConfig to a maintenance-mode node
    #[command(name = "apply-config")]
    ApplyConfig(simple::ApplyConfigArgs),

    /// Machine management (version, config, reboot, shutdown, logs, stats, events)
    #[command(subcommand)]
    Machine(machine::MachineCmd),

    /// Tenant lifecycle management
    #[command(subcommand)]
    Tenant(tenant::TenantCmd),

    /// Workload (microVM) management
    #[command(subcommand)]
    Workload(workload::WorkloadCmd),

    /// Network interface and WireGuard management
    #[command(subcommand)]
    Network(network::NetworkCmd),

    /// Storage volume, snapshot, and NAS management
    #[command(subcommand)]
    Storage(storage::StorageCmd),

    /// Gateway / eBPF firewall management
    #[command(subcommand)]
    Gateway(gateway::GatewayCmd),

    /// Resource usage and quota management
    #[command(subcommand)]
    Resources(resources::ResourcesCmd),

    /// Log streaming
    #[command(subcommand)]
    Logs(logs::LogsCmd),

    /// TPM2 attestation and policy management
    #[command(subcommand)]
    Attestation(attestation::AttestationCmd),

    /// Secret management (TPM2-sealed, attestation-gated)
    #[command(subcommand)]
    Secret(secret::SecretCmd),

    /// Generate MachineConfig YAML files (local, no node connection required)
    #[command(subcommand)]
    Config(config::ConfigCmd),

    /// Context management (local config, no gRPC)
    #[command(subcommand)]
    Ctx(ctx::CtxCmd),

    /// Image Factory discovery and artifact metadata
    #[command(subcommand)]
    Factory(factory::FactoryCmd),

    /// Generate shell completions
    #[command(subcommand)]
    Completion(completion::CompletionCmd),

    /// Generate declarative manifests
    #[command(subcommand)]
    Template(template::TemplateCmd),

    /// Reconcile declarative Katana stacks
    #[command(subcommand)]
    Compose(compose::ComposeCmd),

    /// Get resources by type (Workload, Tenant, Volume)
    Get(get::GetArgs),

    /// Watch resources of a kind for live changes (COSI-style streaming)
    Watch(get::WatchArgs),

    /// Replay retained resource history from the node event journal
    History(get::HistoryArgs),

    /// Inspect internal system structure (controller dependency graph, etc.)
    #[command(subcommand)]
    Inspect(inspect::InspectCmd),

    /// Open the interactive Katana terminal UI
    #[command(visible_alias = "dashboard")]
    Tui,
}
