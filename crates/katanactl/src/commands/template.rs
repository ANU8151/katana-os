use std::path::PathBuf;

use clap::Subcommand;

use crate::error::Result;

#[derive(Subcommand)]
pub enum TemplateCmd {
    /// Generate a boilerplate katana-compose.yaml stack file
    Stack {
        /// Write the template to a file instead of stdout
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
}

pub fn handle(cmd: TemplateCmd) -> Result<()> {
    match cmd {
        TemplateCmd::Stack { output } => {
            let body = stack_template();
            if let Some(path) = output {
                std::fs::write(path, body)?;
            } else {
                print!("{body}");
            }
        }
    }
    Ok(())
}

fn stack_template() -> &'static str {
    r#"apiVersion: katana.io/v1
kind: Stack
tenant:
  name: demo
  network_cidr: 10.42.0.0/24
  max_vcpus: 4
  max_memory_mb: 4096
  max_storage_gib: 64
volumes:
  - name: data
    type: block
    size_gib: 8
    encrypted: true
    lock_to_state: false
    # nas_id: 00000000-0000-0000-0000-000000000000
gateway_rules:
  - name: http-ingress
    direction: ingress
    action: allow
    proto: "6"
    port_range: "8080-8080"
    priority: 100
# Attestation policies gate workload creation. Empty pcrs = permissive (no TPM check).
# Omitting this block causes compose up to auto-inject a permissive policy per workload.
attestation_policies:
  - workload: app
    pcrs: []
    allowed_secrets: []
workloads:
  - name: app
    image: docker.io/library/busybox:latest
    command: ["sh", "-c", "sleep 3600"]
    tier: guaranteed
    resources:
      vcpus: 1
      memory_mb_min: 256
      memory_mb_max: 512
    storage_mounts:
      - volume: data
        mount_path: /dev/vdb
        read_only: false
"#
}
