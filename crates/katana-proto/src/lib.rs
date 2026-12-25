#![deny(unsafe_code)]

pub mod machine {
    tonic::include_proto!("katana.machine.v1");
}

pub mod network {
    tonic::include_proto!("katana.network.v1");
}

pub mod workload {
    tonic::include_proto!("katana.workload.v1");

    impl SecretMount {
        pub fn destination(&self) -> String {
            if self.mount_path.is_empty() {
                format!("/run/secrets/{}", self.name)
            } else {
                self.mount_path.clone()
            }
        }

        pub fn permissions(&self) -> u32 {
            self.mode.unwrap_or(0o444)
        }
    }

    pub fn validate_secret_mounts(secrets: &[SecretMount]) -> Result<(), String> {
        use std::path::Path;
        let mut destinations = Vec::new();
        for secret in secrets {
            let name = &secret.name;
            if name.is_empty()
                || name.len() > 255
                || matches!(name.as_str(), "." | "..")
                || name.contains(['/', '\\'])
                || name.chars().any(char::is_control)
            {
                return Err("secret name must be one safe path component".into());
            }
            let dest = secret.destination();
            let path = Path::new(&dest);
            if !dest.starts_with('/')
                || dest.chars().any(char::is_control)
                || dest[1..]
                    .split('/')
                    .any(|part| matches!(part, "" | "." | ".."))
                || ["/proc", "/sys", "/dev"]
                    .iter()
                    .any(|dir| path.starts_with(dir))
                || destinations.iter().any(|other: &String| {
                    path.starts_with(other) || Path::new(other).starts_with(path)
                })
            {
                return Err(format!(
                    "invalid or overlapping secret mount path for {name}"
                ));
            }
            if secret.permissions() > 0o777 || secret.uid == u32::MAX || secret.gid == u32::MAX {
                return Err(format!("invalid secret mode or ownership for {name}"));
            }
            destinations.push(dest);
        }
        Ok(())
    }
}

pub mod gateway {
    tonic::include_proto!("katana.gateway.v1");
}

pub mod tenant {
    tonic::include_proto!("katana.tenant.v1");
}

pub mod resource {
    tonic::include_proto!("katana.resource.v1");
}

pub mod storage {
    tonic::include_proto!("katana.storage.v1");
}

pub mod attestation {
    tonic::include_proto!("katana.attestation.v1");
}

pub mod secret {
    tonic::include_proto!("katana.secret.v1");
}

pub mod trustd {
    tonic::include_proto!("katana.trustd.v1");
}

pub mod events_sink {
    tonic::include_proto!("katana.events_sink.v1");
}

// Match the protobuf package hierarchy for the cross-package ApplyMode reference.
mod katana {
    pub mod machine {
        pub use crate::machine as v1;
    }

    pub mod maintenance {
        pub mod v1 {
            tonic::include_proto!("katana.maintenance.v1");
        }
    }
}

pub use katana::maintenance::v1 as maintenance;
