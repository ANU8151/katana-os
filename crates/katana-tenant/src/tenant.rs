use std::sync::Arc;

use chrono::Utc;
use ipnet::Ipv4Net;
use tokio::sync::{Mutex, MutexGuard, RwLock};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::ca::TenantCa;
use crate::config::TenantEngineConfig;
use crate::error::{TenantError, TenantResult};
use crate::isolation::BpfTenantEntry;
use crate::store::{TenantHealth, TenantRecord, TenantStore};
use crate::vxlan;

/// Orchestrates tenant lifecycle: create, delete, list, reconcile.
pub struct TenantManager {
    config: TenantEngineConfig,
    store: Arc<RwLock<TenantStore>>,
    workload_lifecycle: Mutex<()>,
}

impl TenantManager {
    /// Initialize the tenant manager: load persisted state and reconcile.
    pub async fn new(config: TenantEngineConfig) -> TenantResult<Self> {
        let store = TenantStore::load(&config.state_dir)?;
        let manager = Self {
            config,
            store: Arc::new(RwLock::new(store)),
            workload_lifecycle: Mutex::new(()),
        };

        // Reconcile on startup: ensure namespaces and VXLAN interfaces exist
        // for all persisted tenants.
        manager.reconcile().await;

        Ok(manager)
    }

    /// Create a new tenant with network namespace, VXLAN overlay, and PKI.
    pub async fn create(
        &self,
        name: String,
        network_cidr: Option<String>,
        max_vcpus: u32,
        max_memory_mb: u64,
        max_storage_gib: u64,
    ) -> TenantResult<String> {
        let mut store = self.store.write().await;

        // Check limits.
        if store.count() >= self.config.max_tenants {
            return Err(TenantError::ResourceLimit {
                message: format!("max tenants ({}) reached", self.config.max_tenants),
            });
        }

        // Check for duplicate name.
        if store.name_exists(&name) {
            return Err(TenantError::AlreadyExists { name: name.clone() });
        }

        let tenant_id = Uuid::new_v4();
        let id_str = tenant_id.to_string();

        // Allocate subnet.
        let subnet = if let Some(cidr) = network_cidr {
            cidr.parse::<Ipv4Net>()
                .map_err(|e| TenantError::Network {
                    message: format!("invalid CIDR {cidr}: {e}"),
                })?
                .trunc()
        } else {
            let used = store.allocated_subnets();
            vxlan::allocate_subnet(&self.config, &used)?
        };
        crate::bridge::validate_subnet(subnet, &store.allocated_subnets())?;

        // Allocate VNI.
        let used_vnis = store.allocated_vnis();
        let vni = vxlan::allocate_vni(&self.config, &used_vnis)?;

        let netns_name = format!("ik-{}", &id_str[..8]);

        // Step 1: Create network namespace.
        info!(tenant_id = %id_str, %name, "creating tenant");

        crate::netns::create_netns(&netns_name).map_err(|e| {
            error!(tenant_id = %id_str, error = %e, "failed to create netns");
            e
        })?;

        // Step 2: Setup VXLAN overlay.
        let tunnel = match vxlan::setup_vxlan(vni, subnet, &netns_name) {
            Ok(tunnel) => tunnel,
            Err(e) => {
                warn!(tenant_id = %id_str, error = %e, "VXLAN setup failed, cleaning up netns");
                let _ = crate::netns::delete_netns(&netns_name);
                return Err(e);
            }
        };

        // Step 3: Generate tenant CA.
        let ca = match TenantCa::generate(&id_str, &self.config.pki_dir) {
            Ok(ca) => ca,
            Err(e) => {
                warn!(tenant_id = %id_str, error = %e, "CA generation failed, cleaning up");
                let _ = vxlan::teardown_vxlan(vni, &netns_name);
                let _ = crate::netns::delete_netns(&netns_name);
                return Err(e);
            }
        };

        if let Err(error) = crate::bridge::ensure(vni, subnet) {
            let _ = crate::bridge::delete(vni);
            let _ = TenantCa::delete(&id_str, &self.config.pki_dir);
            let _ = vxlan::teardown_vxlan(vni, &netns_name);
            let _ = crate::netns::delete_netns(&netns_name);
            return Err(error);
        }

        // Step 4: Insert BPF isolation entry (best-effort).
        let bpf_entry = BpfTenantEntry {
            vni,
            tenant_id: id_str.clone(),
            subnet,
            flags: 0b11,
        };
        if let Err(e) = crate::isolation::insert_bpf_entry(&bpf_entry) {
            warn!(tenant_id = %id_str, error = %e, "BPF entry insertion failed (non-fatal)");
        }
        if let Err(e) = crate::isolation::insert_bpf_ifindex_entries(vni, tunnel.ifindex) {
            warn!(tenant_id = %id_str, ifindex = tunnel.ifindex, error = %e, "BPF ifindex insertion failed (non-fatal)");
        }

        // Step 5: Persist tenant record.
        let record = TenantRecord {
            id: tenant_id,
            name: name.clone(),
            subnet,
            vni,
            netns_name: netns_name.clone(),
            ca_fingerprint: ca.fingerprint().to_string(),
            created_at: Utc::now(),
            health: TenantHealth::Healthy,
            max_vcpus,
            max_memory_mb,
            max_storage_gib,
        };

        if let Err(error) = store.insert(record) {
            let _ = crate::bridge::delete(vni);
            let _ = TenantCa::delete(&id_str, &self.config.pki_dir);
            let _ = vxlan::teardown_vxlan(vni, &netns_name);
            let _ = crate::netns::delete_netns(&netns_name);
            let _ = crate::isolation::remove_bpf_entry(vni);
            let _ = crate::isolation::remove_bpf_ifindex_entries(vni, Some(tunnel.ifindex));
            return Err(error);
        }

        info!(tenant_id = %id_str, %name, %subnet, vni, "tenant created");
        Ok(id_str)
    }

    /// Serialize workload creation against tenant teardown.
    pub async fn lock_workload_lifecycle(&self) -> MutexGuard<'_, ()> {
        self.workload_lifecycle.lock().await
    }

    /// Resolve a tenant ID string that may be either a UUID or a name.
    async fn resolve_id(&self, id_or_name: &str) -> TenantResult<Uuid> {
        if let Ok(id) = Uuid::parse_str(id_or_name) {
            return Ok(id);
        }
        let store = self.store.read().await;
        store.get_by_name(id_or_name).map(|r| r.id)
    }

    /// Delete a tenant: teardown resources in reverse order, best-effort cleanup.
    pub async fn delete(&self, tenant_id: &str, force: bool) -> TenantResult<()> {
        let id = self.resolve_id(tenant_id).await?;

        let mut store = self.store.write().await;
        crate::bridge::delete(store.get(id)?.vni)?;
        let record = store.remove(id)?;

        info!(
            tenant_id,
            name = %record.name,
            force,
            "deleting tenant"
        );

        // Step 1: Remove BPF entry (best-effort).
        if let Err(e) = crate::isolation::remove_bpf_entry(record.vni) {
            warn!(tenant_id, error = %e, "BPF entry removal failed");
        }
        if let Err(e) = crate::isolation::remove_bpf_ifindex_entries(record.vni, None) {
            warn!(tenant_id, error = %e, "BPF ifindex entry removal failed");
        }

        // Step 2: Delete PKI (best-effort).
        if let Err(e) = TenantCa::delete(tenant_id, &self.config.pki_dir) {
            warn!(tenant_id, error = %e, "PKI cleanup failed");
        }

        // Step 3: Teardown VXLAN (best-effort).
        if let Err(e) = vxlan::teardown_vxlan(record.vni, &record.netns_name) {
            warn!(tenant_id, error = %e, "VXLAN teardown failed");
        }

        // Step 4: Delete network namespace (best-effort).
        if let Err(e) = crate::netns::delete_netns(&record.netns_name) {
            warn!(tenant_id, error = %e, "netns deletion failed");
        }

        info!(tenant_id, name = %record.name, "tenant deleted");
        Ok(())
    }

    /// List all tenant records.
    pub async fn list(&self) -> Vec<TenantRecord> {
        let store = self.store.read().await;
        store.list().into_iter().cloned().collect()
    }

    /// Get a single tenant's status.
    pub async fn get_status(&self, tenant_id: &str) -> TenantResult<TenantRecord> {
        let id = self.resolve_id(tenant_id).await?;
        let store = self.store.read().await;
        store.get(id).cloned()
    }

    /// Rotate the tenant's mTLS CA.
    pub async fn rotate_key(&self, tenant_id: &str) -> TenantResult<String> {
        let id = self.resolve_id(tenant_id).await?;

        let new_ca = TenantCa::rotate(tenant_id, &self.config.pki_dir)?;
        let fingerprint = new_ca.fingerprint().to_string();

        // Update the stored fingerprint.
        let mut store = self.store.write().await;
        let record = store.get_mut(id)?;
        record.ca_fingerprint = fingerprint.clone();
        store.persist(id)?;

        info!(tenant_id, %fingerprint, "tenant key rotated");
        Ok(fingerprint)
    }

    /// Issue a workload certificate for a tenant.
    pub async fn issue_workload_cert(
        &self,
        tenant_id: &str,
        workload_id: &str,
    ) -> TenantResult<(String, String)> {
        let id = Uuid::parse_str(tenant_id).map_err(|_| TenantError::NotFound {
            id: tenant_id.to_string(),
        })?;

        // Verify tenant exists.
        let store = self.store.read().await;
        let _record = store.get(id)?;
        drop(store);

        let ca = TenantCa::load(tenant_id, &self.config.pki_dir)?;
        ca.issue_workload_cert(workload_id)
    }

    /// Reconcile persisted tenant state with actual system state.
    ///
    /// Re-creates missing network namespaces and VXLAN interfaces for all tenants.
    /// Safe to call repeatedly — idempotent if the namespace already exists.
    /// Called on startup and periodically by the TenantController.
    pub async fn reconcile(&self) {
        let store = self.store.read().await;
        let tenants = store.list();

        if tenants.is_empty() {
            info!("no tenants to reconcile");
            return;
        }

        info!(count = tenants.len(), "reconciling tenant state");

        for record in tenants {
            let id_str = record.id.to_string();

            if let Err(error) = crate::bridge::ensure(record.vni, record.subnet) {
                warn!(tenant_id = %id_str, %error, "tenant bridge reconciliation failed");
            }

            // Re-create namespace if missing.
            if !crate::netns::netns_exists(&record.netns_name) {
                match crate::netns::create_netns(&record.netns_name) {
                    Ok(()) => {
                        info!(tenant_id = %id_str, netns = %record.netns_name, "netns re-created");
                    }
                    Err(e) => {
                        error!(tenant_id = %id_str, error = %e, "netns reconciliation failed");
                        continue;
                    }
                }

                // Re-create VXLAN.
                match vxlan::setup_vxlan(record.vni, record.subnet, &record.netns_name) {
                    Ok(tunnel) => {
                        if let Err(e) =
                            crate::isolation::insert_bpf_ifindex_entries(record.vni, tunnel.ifindex)
                        {
                            warn!(tenant_id = %id_str, ifindex = tunnel.ifindex, error = %e, "BPF ifindex reconciliation skipped");
                        }
                    }
                    Err(e) => {
                        error!(tenant_id = %id_str, error = %e, "VXLAN reconciliation failed");
                    }
                }
            }

            // Re-insert BPF entry (best-effort).
            let bpf_entry = BpfTenantEntry {
                vni: record.vni,
                tenant_id: id_str.clone(),
                subnet: record.subnet,
                flags: 0b11,
            };
            if let Err(e) = crate::isolation::insert_bpf_entry(&bpf_entry) {
                warn!(tenant_id = %id_str, error = %e, "BPF reconciliation skipped");
            }
        }

        info!("tenant reconciliation complete");
    }
}
