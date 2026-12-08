use clap::{Args, Subcommand};

use crate::error::Result;

#[derive(Subcommand)]
pub enum GenCmd {
    /// Generate MachineConfig v1 and kataconfig
    Config {
        /// Cluster name
        cluster_name: String,
        /// Persistent node API endpoint, for example https://192.168.1.10:50051
        endpoint: String,
        /// Output directory (defaults to cluster name)
        #[arg(long = "output", short = 'o')]
        output_dir: Option<String>,
        /// Destructive installation target
        #[arg(long)]
        install_disk: Option<String>,
        /// Katana Factory URL
        #[arg(long)]
        factory: Option<String>,
        /// Content-addressed factory schematic ID
        #[arg(long, requires = "factory")]
        schematic_id: Option<String>,
        /// Concrete factory version
        #[arg(long, default_value = "v0.1.0")]
        version: String,
        /// Factory image variant
        #[arg(long, default_value = "production", value_parser = ["production", "debug"])]
        variant: String,
        /// Desired system extension
        #[arg(long = "extension")]
        extensions: Vec<String>,
        /// Override node hostname
        #[arg(long)]
        hostname: Option<String>,
    },
}

#[derive(Args)]
pub struct ApplyConfigArgs {
    /// MachineConfig YAML
    #[arg(short, long)]
    pub file: String,

    /// Bootstrap token for a v1alpha1 provisioning document.
    #[arg(long)]
    pub token: Option<String>,

    /// Validate provisioning on the node without queuing installation.
    #[arg(long, requires = "token")]
    pub dry_run: bool,
}

pub async fn handle_gen(command: GenCmd) -> Result<()> {
    match command {
        GenCmd::Config {
            cluster_name,
            endpoint,
            output_dir,
            install_disk,
            factory,
            schematic_id,
            version,
            variant,
            extensions,
            hostname,
        } => {
            let (installer_image, installer_public_key) = match (
                factory.as_deref(),
                schematic_id.as_deref(),
                install_disk.as_deref(),
            ) {
                (Some(factory), Some(schematic_id), Some(_)) => {
                    let contract = crate::commands::factory::resolve_install_contract(
                        factory,
                        schematic_id,
                        &version,
                    )
                    .await?;
                    (Some(contract.0), Some(contract.1))
                }
                _ => (None, None),
            };

            crate::commands::machine::handle_gen_config(
                &cluster_name,
                &endpoint,
                output_dir.as_deref(),
                install_disk.as_deref(),
                super::config::FactoryArgs {
                    installer_image: installer_image.as_deref(),
                    installer_public_key: installer_public_key.as_deref(),
                    schematic_id: schematic_id.as_deref(),
                    factory_version: &version,
                    factory_url: factory.as_deref(),
                    factory_variant: &variant,
                },
                extensions,
                hostname.as_deref(),
            )
        }
    }
}
