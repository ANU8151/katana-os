use clap::Subcommand;

use crate::error::{KatanaError, Result};

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Generate a MachineConfig YAML file (no PKI — use for simple installs).
    ///
    /// Produces a minimal machineconfig.yaml ready to push with:
    ///   katactl machine apply-config --node <IP> -f machineconfig.yaml
    ///
    /// For production clusters with operator-supplied CA, use instead:
    ///   katactl machine gen-config <cluster> <endpoint> --install-disk <dev>
    Generate {
        /// Target block device for bare-metal installation (e.g. /dev/sda).
        /// Use `katactl get disks --node <IP> --insecure` to discover available disks.
        /// Omit to generate a config-only apply (no install triggered).
        #[arg(long)]
        install_disk: Option<String>,

        /// Output file path for the generated YAML.
        #[arg(long = "file", short = 'f')]
        file: String,
    },
}

pub fn handle(cmd: ConfigCmd) -> Result<()> {
    match cmd {
        ConfigCmd::Generate {
            install_disk,
            file,
        } => handle_generate(install_disk.as_deref(), &file),
    }
}

fn handle_generate(install_disk: Option<&str>, output: &str) -> Result<()> {
    let install_block = match install_disk {
        Some(disk) if !disk.is_empty() => format!("  install:\n    disk: {disk}\n"),
        _ => String::new(),
    };

    let yaml = format!(
        "apiVersion: katana.io/v1alpha1\n\
         kind: MachineConfig\n\
         machine:\n\
         {install_block}"
    );

    let path = std::path::Path::new(output);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| KatanaError::InvalidFile {
                path: parent.into(),
                reason: e.to_string(),
            })?;
        }
    }

    std::fs::write(path, &yaml).map_err(|e| KatanaError::InvalidFile {
        path: path.into(),
        reason: e.to_string(),
    })?;

    println!("Generated: {output}");
    if let Some(disk) = install_disk {
        println!("  install.disk: {disk}");
    } else {
        println!("  (no install.disk — config-only apply, node will reboot to pick up config)");
    }
    println!();
    println!("Push to node:");
    println!("  katactl machine apply-config --node <IP> -f {output}");

    Ok(())
}
