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
gatewayRules:
  - name: http-ingress
    direction: ingress
    action: allow
    proto: "6"
    port_range: "8080-8080"
    priority: 100
# Attestation policies gate workload creation. Empty pcrs = permissive (no TPM check).
# Omitting this block causes compose up to auto-inject a permissive policy per workload.
attestationPolicies:
  - workload: app
    pcrs: []
    allowed_secrets: []
workloads:
  - name: app
    image: docker.io/library/busybox:latest
    command: ["httpd", "-f", "-p", "8080", "-h", "/tmp"]
    ports:
      - "8080:8080"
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

#[cfg(test)]
mod tests {
    use super::{handle, TemplateCmd};
    use crate::commands::compose::read_stack;

    #[test]
    fn template_stack_output_round_trips_through_compose_parser() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("stack.yaml");
        handle(TemplateCmd::Stack {
            output: Some(path.clone()),
        })
        .unwrap();
        let stack = read_stack(path.to_str().unwrap()).unwrap();
        assert_eq!(stack.volumes.len(), 1);
        assert_eq!(stack.gateway_rules.len(), 1);
        assert_eq!(stack.attestation_policies.len(), 1);
        assert_eq!(stack.workloads.len(), 1);
        assert_eq!(stack.workloads[0].ports, ["8080:8080"]);
        let mounts = &stack.workloads[0].storage_mounts;
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].volume, stack.volumes[0].name);
        assert_eq!(mounts[0].mount_path, "/dev/vdb");
        let round_trip_path = dir.path().join("round-trip.yaml");
        std::fs::write(&round_trip_path, serde_yaml::to_string(&stack).unwrap()).unwrap();
        let round_trip = read_stack(round_trip_path.to_str().unwrap()).unwrap();
        assert_eq!(round_trip.api_version, stack.api_version);
        assert_eq!(round_trip.kind, stack.kind);
        assert_eq!(round_trip.tenant, stack.tenant);
        assert_eq!(round_trip.workloads, stack.workloads);
        assert_eq!(round_trip.gateway_rules, stack.gateway_rules);
        assert_eq!(round_trip.attestation_policies, stack.attestation_policies);
        assert_eq!(round_trip.volumes, stack.volumes);
    }
}
