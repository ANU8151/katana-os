//! NodeIdentityController — generates and persists a unique node identity.
//!
//! On first boot, generates a UUID v4 and stores it on the STATE partition.
//! On subsequent boots, reads the existing identity. This ensures the node
//! retains its identity across reboots (like Talos `NodeIdentityController`).

use async_trait::async_trait;
use std::sync::Arc;
use tracing::info;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{NodeIdentitySpec, RES_NODE_IDENTITY};

const IDENTITY_PATH: &str = "/var/lib/katana/node-identity";

pub struct NodeIdentityController {
    store: Arc<ResourceStore>,
}

impl NodeIdentityController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn generate_uuid() -> String {
    // Simple UUID v4 from /dev/urandom.
    let mut buf = [0u8; 16];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut buf);
    }
    // Set version 4 and variant bits.
    buf[6] = (buf[6] & 0x0f) | 0x40;
    buf[8] = (buf[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        buf[0], buf[1], buf[2], buf[3],
        buf[4], buf[5],
        buf[6], buf[7],
        buf[8], buf[9],
        buf[10], buf[11], buf[12], buf[13], buf[14], buf[15],
    )
}

fn read_machine_id() -> String {
    std::fs::read_to_string("/etc/machine-id")
        .or_else(|_| std::fs::read_to_string("/var/lib/dbus/machine-id"))
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn load_or_create_identity() -> String {
    // Try to read existing identity.
    if let Ok(id) = std::fs::read_to_string(IDENTITY_PATH) {
        let id = id.trim().to_string();
        if !id.is_empty() {
            return id;
        }
    }
    // Generate new identity.
    let id = generate_uuid();
    let _ = std::fs::create_dir_all(
        std::path::Path::new(IDENTITY_PATH)
            .parent()
            .unwrap_or(std::path::Path::new("/")),
    );
    let _ = std::fs::write(IDENTITY_PATH, &id);
    id
}

#[async_trait]
impl Controller for NodeIdentityController {
    fn name(&self) -> &'static str {
        "cluster.node_identity"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_NODE_IDENTITY]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let node_id = load_or_create_identity();
        let machine_id = read_machine_id();

        info!(
            controller = "cluster.node_identity",
            node_id = %node_id,
            "node identity loaded"
        );

        let spec = NodeIdentitySpec {
            node_id,
            machine_id,
        };

        let _ = self
            .store
            .put_typed(
                ResourceKey::global(RES_NODE_IDENTITY, "current"),
                "ready",
                &spec,
            )
            .await;

        // Identity is stable — run once.
        Ok(ReconcileResult::Terminal)
    }
}
