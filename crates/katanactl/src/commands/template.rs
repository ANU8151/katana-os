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
# Save the tenant mapping below as tenant.yaml and run these once before compose up:
# katanactl tenant create --file tenant.yaml
# katanactl secret create --tenant demo --name db-password --workloads db,app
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
    # nas_id: 00000000-0000-0000-0000-000000000000  # Optional mounted NAS attachment.
gatewayRules:
  - name: http-ingress
    tenant: demo
    direction: ingress
    action: allow
    src_cidr: 192.168.1.0/24  # Adjust to your client network.
    dst_cidr: 10.42.0.0/24   # Tenant subnet.
    proto: tcp
    port_range: "80"
    priority: 100
attestationPolicies:
  - workload: db
    pcrs: []  # No PCR check. To pin a measurement, replace this line with:
    # pcrs:
    #   - index: 7
    #     value: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"  # Use your measured SHA-256.
    allowed_secrets: [db-password]
  - workload: app
    pcrs: []
    allowed_secrets: [db-password]
workloads:
  - name: db
    image: docker.io/library/postgres:16-alpine
    command: ["/usr/local/bin/docker-entrypoint.sh", "postgres"]
    args: ["-c", "max_connections=50"]
    env:
      POSTGRES_DB: grafana
      POSTGRES_USER: grafana
      POSTGRES_PASSWORD_FILE: /run/secrets/db-password
      PGDATA: /var/lib/postgresql/data/pgdata
    secrets:
      - db-password  # Mounted at /run/secrets/<name>.
    tier: guaranteed
    resources:
      vcpus: 1
      memory_mb_min: 512
      memory_mb_max: 1024
      hugepages: false
      balloon: false
    storage_mounts:
      - volume: data
        mount_path: /var/lib/postgresql/data
        read_only: false
  - name: app
    tenant: demo  # Defaults to the Stack tenant.
    depends_on: [db]  # Includes db's IP in /etc/hosts. PostgreSQL may still be starting.
    image: docker.io/grafana/grafana:latest  # Pin a tested digest for production.
    user: "472:0"
    capabilities:
      add: [NET_BIND_SERVICE]  # Allow the non-root process to bind port 80.
      drop: [NET_RAW]
    env:
      GF_SERVER_HTTP_PORT: "80"
      GF_DATABASE_TYPE: postgres
      GF_DATABASE_HOST: "db:5432"
      GF_DATABASE_NAME: grafana
      GF_DATABASE_USER: grafana
      GF_DATABASE_PASSWORD__FILE: /run/secrets/pg-password
    secrets:
      - name: db-password
        mount_path: /run/secrets/pg-password
        mode: "0400"  # Quote octal permissions.
        uid: 472
        gid: 0
    ports: ["8080:80"]  # Node port to guest port.
    resources:
      vcpus: 1
      memory_mb_min: 512
      memory_mb_max: 1024
"#
}

#[cfg(test)]
mod tests {
    use super::{handle, TemplateCmd};
    use crate::commands::compose::{read_stack, SecretSpec};
    use std::collections::HashMap;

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
        let rule = &stack.gateway_rules[0];
        assert_eq!(rule.tenant.as_deref(), Some(stack.tenant.name.as_str()));
        assert_eq!(rule.src_cidr, "192.168.1.0/24");
        assert_eq!(rule.dst_cidr, stack.tenant.network_cidr);
        rule.to_proto(&stack.tenant.name).unwrap();

        let [db, app] = stack.workloads.as_slice() else {
            panic!("expected a database and an application");
        };
        assert_eq!(db.name, "db");
        assert_eq!(app.name, "app");
        assert_eq!(app.tenant.as_deref(), Some(stack.tenant.name.as_str()));
        assert_eq!(app.depends_on, [db.name.as_str()]);
        assert_eq!(app.env["GF_DATABASE_HOST"], "db:5432");
        assert_eq!(app.ports, ["8080:80"]);
        let caps = app.capabilities.as_ref().unwrap();
        assert_eq!(caps.add, ["NET_BIND_SERVICE"]);
        assert_eq!(caps.drop, ["NET_RAW"]);
        assert_eq!(app.user, "472:0");
        assert_eq!(db.args, ["-c", "max_connections=50"]);
        let resources = db.resources.as_ref().unwrap();
        assert!(!resources.hugepages);
        assert!(!resources.balloon);
        let mounts = &db.storage_mounts;
        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0].volume, stack.volumes[0].name);
        assert_eq!(mounts[0].mount_path, "/var/lib/postgresql/data");

        assert!(matches!(db.secrets.as_slice(), [SecretSpec::Name(_)]));
        assert!(matches!(app.secrets.as_slice(), [SecretSpec::File(_)]));
        assert_eq!(stack.attestation_policies.len(), 2);
        for workload in &stack.workloads {
            let request = workload
                .to_request(&stack.tenant.name, &HashMap::new())
                .unwrap();
            let secret = &request.secrets[0];
            let policy = stack
                .attestation_policies
                .iter()
                .find(|p| p.workload == workload.name)
                .unwrap();
            assert_eq!(policy.allowed_secrets, [secret.name.as_str()]);
            if workload.name == "db" {
                assert_eq!(secret.mount_path, db.env["POSTGRES_PASSWORD_FILE"]);
            } else {
                assert_eq!(secret.mount_path, app.env["GF_DATABASE_PASSWORD__FILE"]);
                assert_eq!((secret.mode, secret.uid, secret.gid), (Some(0o400), 472, 0));
            }
        }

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
