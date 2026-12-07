use clap::Subcommand;
use serde::Serialize;

use crate::client::KatanaClient;
use crate::error::{KatanaError, Result};
use crate::output::{self, OutputFormat, Printable};

#[derive(Subcommand)]
pub enum StorageCmd {
    /// Volume management
    #[command(subcommand)]
    Volume(VolumeCmd),

    /// Snapshot management
    #[command(subcommand)]
    Snapshot(SnapshotCmd),

    /// NAS management
    #[command(subcommand)]
    Nas(NasCmd),

    /// Secret management (NAS credentials)
    #[command(subcommand)]
    Secret(SecretCmd),
}

#[derive(Subcommand)]
pub enum VolumeCmd {
    /// Create a volume
    Create {
        /// Volume name
        #[arg(long)]
        name: String,

        /// Tenant name
        #[arg(long)]
        tenant: String,

        /// Volume type
        #[arg(long, value_parser = ["block", "file"])]
        r#type: String,

        /// Size in GiB
        #[arg(long)]
        size: u64,

        /// Enable encryption
        #[arg(long)]
        encrypted: bool,

        /// Bind LUKS key to STATE partition UUID (destroying STATE wipes all such volumes)
        #[arg(long)]
        lock_to_state: bool,

        /// NAS attachment ID to place the sparse image on; omitted uses local storage
        #[arg(long)]
        nas: Option<String>,
    },

    /// List volumes
    List {
        /// Filter by tenant
        #[arg(long)]
        tenant: Option<String>,
    },

    /// Delete a volume
    Delete {
        /// Volume ID
        vol: String,

        /// Tenant name
        #[arg(long)]
        tenant: String,

        /// Skip confirmation
        #[arg(long)]
        force: bool,
    },

    /// Attach a volume to a workload
    Attach {
        /// Volume ID
        vol: String,

        /// Workload name/ID
        #[arg(long)]
        workload: String,

        /// Tenant name
        #[arg(long)]
        tenant: String,

        /// Mount path inside workload
        #[arg(long, default_value = "/data")]
        mount_path: String,

        /// Read-only mount
        #[arg(long)]
        read_only: bool,
    },
}

#[derive(Subcommand)]
pub enum SnapshotCmd {
    /// Create a snapshot
    Create {
        /// Volume ID
        vol: String,

        /// Tenant name
        #[arg(long)]
        tenant: String,

        /// Snapshot name
        #[arg(long)]
        name: Option<String>,
    },

    /// List snapshots
    List {
        /// Filter by tenant
        #[arg(long)]
        tenant: Option<String>,
    },

    /// Restore a snapshot
    Restore {
        /// Snapshot ID
        snapshot: String,

        /// Tenant name
        #[arg(long)]
        tenant: String,

        /// New volume name
        #[arg(long)]
        name: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum NasCmd {
    /// Attach a NAS share
    Attach {
        /// Tenant name
        #[arg(long)]
        tenant: String,

        /// NAS config YAML file
        #[arg(short, long)]
        file: String,
    },

    /// Detach a NAS share
    Detach {
        /// NAS name or ID
        name: String,

        /// Tenant name
        #[arg(long)]
        tenant: String,
    },

    /// List NAS shares
    List {
        /// Filter by tenant
        #[arg(long)]
        tenant: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum SecretCmd {
    /// Store NAS credentials
    Add {
        /// Tenant name
        #[arg(long)]
        tenant: String,

        /// Secret name
        #[arg(long)]
        secret: String,

        /// Username
        #[arg(long)]
        username: String,

        /// Password (reads from stdin if not provided)
        #[arg(long)]
        password: Option<String>,
    },

    /// List stored secrets
    List {
        /// Tenant name
        #[arg(long)]
        tenant: String,
    },

    /// Delete a stored secret
    Delete {
        /// Secret name
        secret: String,

        /// Tenant name
        #[arg(long)]
        tenant: String,
    },
}

// ── Output types ─────────────────────────────────────────────────────────────

#[derive(Debug, Serialize)]
pub struct VolumeListEntry {
    pub name: String,
    pub tenant: String,
    pub vol_type: String,
    pub size: String,
    pub used: String,
    pub encrypted: String,
    pub backend: String,
    pub backing: String,
    pub device: String,
    pub attached_to: String,
}

#[derive(Debug, Serialize)]
pub struct VolumeList(pub Vec<VolumeListEntry>);

impl Printable for VolumeList {
    fn print_table(&self) {
        let mut table = output::styled_table(&[
            "NAME",
            "TENANT",
            "TYPE",
            "SIZE",
            "USED",
            "ENCRYPTED",
            "BACKEND",
            "SPARSE IMAGE",
            "DEVICE",
            "ATTACHED TO",
        ]);
        for v in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&v.name),
                comfy_table::Cell::new(&v.tenant),
                comfy_table::Cell::new(&v.vol_type),
                comfy_table::Cell::new(&v.size),
                comfy_table::Cell::new(&v.used),
                output::state_cell(&v.encrypted),
                comfy_table::Cell::new(&v.backend),
                comfy_table::Cell::new(&v.backing),
                comfy_table::Cell::new(&v.device),
                comfy_table::Cell::new(&v.attached_to),
            ]);
        }
        println!("{table}");
    }
}

#[derive(Debug, Serialize)]
pub struct SnapshotListEntry {
    pub snapshot_id: String,
    pub volume_id: String,
    pub name: String,
    pub created_at: String,
}

#[derive(Debug, Serialize)]
pub struct SnapshotList(pub Vec<SnapshotListEntry>);

impl Printable for SnapshotList {
    fn print_table(&self) {
        let mut table = output::styled_table(&["SNAPSHOT ID", "VOLUME ID", "NAME", "CREATED AT"]);
        for s in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&s.snapshot_id),
                comfy_table::Cell::new(&s.volume_id),
                comfy_table::Cell::new(&s.name),
                comfy_table::Cell::new(&s.created_at),
            ]);
        }
        println!("{table}");
    }
}

#[derive(Debug, Serialize)]
pub struct NasListEntry {
    pub name: String,
    pub tenant: String,
    pub nas_type: String,
    pub server: String,
    pub share: String,
    pub state: String,
    pub mount_point: String,
}

#[derive(Debug, Serialize)]
pub struct NasList(pub Vec<NasListEntry>);

impl Printable for NasList {
    fn print_table(&self) {
        let mut table = output::styled_table(&[
            "NAME", "TENANT", "TYPE", "SERVER", "SHARE", "STATE", "MOUNT",
        ]);
        for n in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&n.name),
                comfy_table::Cell::new(&n.tenant),
                comfy_table::Cell::new(&n.nas_type),
                comfy_table::Cell::new(&n.server),
                comfy_table::Cell::new(&n.share),
                output::state_cell(&n.state),
                comfy_table::Cell::new(&n.mount_point),
            ]);
        }
        println!("{table}");
    }
}

#[derive(Debug, Serialize)]
pub struct SecretListEntry {
    pub name: String,
    pub tenant: String,
}

#[derive(Debug, Serialize)]
pub struct SecretList(pub Vec<SecretListEntry>);

impl Printable for SecretList {
    fn print_table(&self) {
        let mut table = output::styled_table(&["NAME", "TENANT"]);
        for s in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&s.name),
                comfy_table::Cell::new(&s.tenant),
            ]);
        }
        println!("{table}");
    }
}

// ── Handlers ─────────────────────────────────────────────────────────────────

pub async fn handle(cmd: StorageCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        StorageCmd::Volume(vol_cmd) => handle_volume(vol_cmd, client, fmt).await,
        StorageCmd::Snapshot(snap_cmd) => handle_snapshot(snap_cmd, client, fmt).await,
        StorageCmd::Nas(nas_cmd) => handle_nas(nas_cmd, client, fmt).await,
        StorageCmd::Secret(sec_cmd) => handle_secret(sec_cmd, client, fmt).await,
    }
}

async fn handle_volume(cmd: VolumeCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        VolumeCmd::Create {
            name,
            tenant,
            r#type,
            size,
            encrypted,
            lock_to_state,
            nas,
        } => {
            let vol_type = if r#type == "file" { 1 } else { 0 };

            let resp = client
                .storage
                .create_volume(katana_proto::storage::CreateVolumeRequest {
                    tenant_id: tenant,
                    name: name.clone(),
                    size_gib: size,
                    r#type: vol_type,
                    encrypted,
                    lock_to_state,
                    nas_id: nas.unwrap_or_default(),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            println!("Volume '{}' created (id: {})", name, resp.volume_id);
        }

        VolumeCmd::List { tenant } => {
            let resp = client
                .storage
                .list_volumes(katana_proto::storage::ListVolumesRequest {
                    tenant_id: tenant.unwrap_or_default(),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let entries: Vec<VolumeListEntry> = resp
                .volumes
                .iter()
                .map(|v| {
                    let type_str = if v.r#type == 1 { "file" } else { "block" };
                    VolumeListEntry {
                        name: v.name.clone(),
                        tenant: v.tenant_id.clone(),
                        vol_type: type_str.to_string(),
                        size: format!("{} GiB", v.size_gib),
                        used: format!("{} GiB", v.used_gib),
                        encrypted: if v.encrypted { "true" } else { "false" }.to_string(),
                        backend: if v.backend == "nas" {
                            format!("NAS {}", empty_dash(&v.nas_id))
                        } else {
                            "Local".to_string()
                        },
                        backing: empty_dash(&v.backing_path),
                        device: empty_dash(&v.device_path),
                        attached_to: if v.attached_to.is_empty() {
                            "-".to_string()
                        } else {
                            v.attached_to.join(", ")
                        },
                    }
                })
                .collect();

            output::print(&VolumeList(entries), fmt);
        }

        VolumeCmd::Delete {
            vol,
            tenant: _,
            force,
        } => {
            if !force && !output::confirm(&format!("Delete volume '{vol}'?")) {
                println!("Aborted.");
                return Ok(());
            }

            client
                .storage
                .delete_volume(katana_proto::storage::DeleteVolumeRequest {
                    volume_id: vol.clone(),
                    force,
                })
                .await
                .map_err(KatanaError::from)?;

            println!("Volume '{vol}' deleted.");
        }

        VolumeCmd::Attach {
            vol,
            workload,
            tenant: _,
            mount_path,
            read_only,
        } => {
            client
                .storage
                .attach_volume(katana_proto::storage::AttachVolumeRequest {
                    volume_id: vol.clone(),
                    workload_id: workload.clone(),
                    mount_path,
                    read_only,
                })
                .await
                .map_err(KatanaError::from)?;

            println!("Volume '{vol}' attached to workload '{workload}'.");
        }
    }

    Ok(())
}

async fn handle_snapshot(
    cmd: SnapshotCmd,
    client: &mut KatanaClient,
    fmt: OutputFormat,
) -> Result<()> {
    match cmd {
        SnapshotCmd::Create {
            vol,
            tenant: _,
            name,
        } => {
            let resp = client
                .storage
                .create_snapshot(katana_proto::storage::CreateSnapshotRequest {
                    volume_id: vol.clone(),
                    name: name.unwrap_or_default(),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            println!("Snapshot created (id: {})", resp.snapshot_id);
        }

        SnapshotCmd::List { tenant } => {
            let resp = client
                .storage
                .list_snapshots(katana_proto::storage::ListSnapshotsRequest {
                    tenant_id: tenant.unwrap_or_default(),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let entries: Vec<SnapshotListEntry> = resp
                .snapshots
                .into_iter()
                .map(|s| SnapshotListEntry {
                    snapshot_id: s.snapshot_id,
                    volume_id: s.volume_id,
                    name: s.name,
                    created_at: s.created_at,
                })
                .collect();
            output::print(&SnapshotList(entries), fmt);
        }

        SnapshotCmd::Restore {
            snapshot,
            tenant: _,
            name,
        } => {
            let resp = client
                .storage
                .restore_snapshot(katana_proto::storage::RestoreSnapshotRequest {
                    snapshot_id: snapshot,
                    new_volume_name: name.unwrap_or_default(),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            println!("Snapshot restored to volume: {}", resp.volume_id);
        }
    }

    Ok(())
}

async fn handle_nas(cmd: NasCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        NasCmd::Attach { tenant, file } => {
            let yaml = std::fs::read_to_string(&file).map_err(|e| KatanaError::InvalidFile {
                path: file.into(),
                reason: e.to_string(),
            })?;

            let doc: serde_yaml::Value =
                serde_yaml::from_str(&yaml).map_err(|e| KatanaError::InvalidFile {
                    path: "(stdin)".into(),
                    reason: format!("YAML parse: {e}"),
                })?;

            let nas_type = match doc["type"]
                .as_str()
                .unwrap_or("nfs")
                .to_lowercase()
                .as_str()
            {
                "smb" => 1,
                "iscsi" => 2,
                _ => 0,
            };

            // Build options map from YAML.
            let mut options = std::collections::HashMap::new();
            if let Some(opts) = doc["options"].as_mapping() {
                for (k, v) in opts {
                    if let (Some(key), Some(val)) = (k.as_str(), v.as_str()) {
                        options.insert(key.to_string(), val.to_string());
                    }
                }
            }

            let resp = client
                .storage
                .attach_nas(katana_proto::storage::AttachNasRequest {
                    tenant_id: tenant,
                    r#type: nas_type,
                    server: doc["server"].as_str().unwrap_or("").to_string(),
                    share: doc["share"].as_str().unwrap_or("").to_string(),
                    mount_path: doc["mount_path"].as_str().unwrap_or("").to_string(),
                    options,
                    name: doc["name"].as_str().unwrap_or("").to_string(),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            println!(
                "NAS attached (id: {}, path: {})",
                resp.nas_id, resp.result_path
            );
        }

        NasCmd::Detach { name, tenant } => {
            client
                .storage
                .detach_nas(katana_proto::storage::DetachNasRequest {
                    nas_id: String::new(),
                    tenant_id: tenant,
                    name: name.clone(),
                })
                .await
                .map_err(KatanaError::from)?;

            println!("NAS '{name}' detached.");
        }

        NasCmd::List { tenant } => {
            let resp = client
                .storage
                .list_nas(katana_proto::storage::ListNasRequest {
                    tenant_id: tenant.clone().unwrap_or_default(),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let entries: Vec<NasListEntry> = resp
                .mounts
                .iter()
                .map(|n| {
                    let type_str = match n.r#type {
                        1 => "SMB",
                        2 => "iSCSI",
                        _ => "NFS",
                    };
                    NasListEntry {
                        name: n.name.clone(),
                        tenant: n.tenant_id.clone(),
                        nas_type: type_str.to_string(),
                        server: n.server.clone(),
                        share: n.share.clone(),
                        state: n.state.clone(),
                        mount_point: if n.mount_point.is_empty() {
                            "-".to_string()
                        } else {
                            n.mount_point.clone()
                        },
                    }
                })
                .collect();

            output::print(&NasList(entries), fmt);
        }
    }

    Ok(())
}

async fn handle_secret(cmd: SecretCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        SecretCmd::Add {
            tenant,
            secret,
            username,
            password,
        } => {
            // If password not provided, read from stdin.
            let password = match password {
                Some(p) => p,
                None => {
                    eprint!("Password: ");
                    let mut line = String::new();
                    std::io::stdin()
                        .read_line(&mut line)
                        .map_err(KatanaError::from)?;
                    line.trim().to_string()
                }
            };

            client
                .storage
                .store_secret(katana_proto::storage::StoreSecretRequest {
                    tenant_id: tenant.clone(),
                    secret_name: secret.clone(),
                    username,
                    password,
                })
                .await
                .map_err(KatanaError::from)?;

            println!("Secret '{secret}' stored for tenant '{tenant}'.");
        }

        SecretCmd::List { tenant } => {
            let resp = client
                .storage
                .list_secrets(katana_proto::storage::ListSecretsRequest {
                    tenant_id: tenant.clone(),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let entries: Vec<SecretListEntry> = resp
                .secrets
                .iter()
                .map(|s| SecretListEntry {
                    name: s.name.clone(),
                    tenant: s.tenant_id.clone(),
                })
                .collect();

            output::print(&SecretList(entries), fmt);
        }

        SecretCmd::Delete { secret, tenant } => {
            if !output::confirm(&format!("Delete secret '{secret}' for tenant '{tenant}'?")) {
                println!("Aborted.");
                return Ok(());
            }

            client
                .storage
                .delete_secret(katana_proto::storage::DeleteSecretRequest {
                    tenant_id: tenant.clone(),
                    secret_name: secret.clone(),
                })
                .await
                .map_err(KatanaError::from)?;

            println!("Secret '{secret}' deleted.");
        }
    }

    Ok(())
}

fn empty_dash(value: &str) -> String {
    if value.is_empty() {
        "-".to_string()
    } else {
        value.to_string()
    }
}
