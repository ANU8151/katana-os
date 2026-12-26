use std::collections::{BTreeSet, HashMap};

use clap::Subcommand;
use katana_common::workload_ports::parse_published_ports;
use katana_common::workload_resources::{validate_kata_memory_min, MIN_KATA_MEMORY_MIB};
use serde::{Deserialize, Serialize};

use crate::client::KatanaClient;
use crate::error::{KatanaError, Result};

#[derive(Subcommand)]
pub enum ComposeCmd {
    /// Reconcile a katana-compose.yaml stack
    Up {
        /// Stack YAML file
        #[arg(short, long)]
        file: String,
    },

    /// Remove resources declared in a stack YAML file
    Down {
        /// Stack YAML file
        #[arg(short, long)]
        file: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Stack {
    #[serde(default = "default_api_version")]
    pub api_version: String,
    #[serde(default = "default_kind")]
    pub kind: String,
    pub tenant: TenantSpec,
    #[serde(default)]
    pub volumes: Vec<VolumeSpec>,
    #[serde(default, alias = "gateway_rules")]
    pub gateway_rules: Vec<GatewayRuleSpec>,
    #[serde(default, alias = "attestation_policies")]
    pub attestation_policies: Vec<AttestationPolicySpec>,
    #[serde(default)]
    pub workloads: Vec<WorkloadSpec>,
}

/// Per-workload attestation policy. Empty `pcrs` = permissive (no TPM measurement enforced).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AttestationPolicySpec {
    pub workload: String,
    #[serde(default)]
    pub pcrs: Vec<PcrSpec>,
    #[serde(default, alias = "allowed_secrets", alias = "allowedSecrets")]
    pub allowed_secrets: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PcrSpec {
    pub index: u32,
    /// Expected PCR value as a lowercase hex string.
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TenantSpec {
    pub name: String,
    #[serde(default)]
    pub network_cidr: String,
    #[serde(default)]
    pub max_vcpus: u32,
    #[serde(default)]
    pub max_memory_mb: u64,
    #[serde(default)]
    pub max_storage_gib: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct VolumeSpec {
    pub name: String,
    #[serde(default = "default_volume_type")]
    pub r#type: String,
    pub size_gib: u64,
    #[serde(default = "default_true")]
    pub encrypted: bool,
    #[serde(default)]
    pub lock_to_state: bool,
    #[serde(default)]
    pub nas_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GatewayRuleSpec {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub tenant: Option<String>,
    #[serde(default = "default_direction")]
    pub direction: String,
    #[serde(default = "default_action")]
    pub action: String,
    #[serde(default)]
    pub src_cidr: String,
    #[serde(default)]
    pub dst_cidr: String,
    #[serde(default, alias = "protocol")]
    pub proto: String,
    #[serde(default, alias = "ports", deserialize_with = "deserialize_port_range")]
    pub port_range: String,
    #[serde(default = "default_priority")]
    pub priority: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkloadSpec {
    pub name: String,
    #[serde(default)]
    pub tenant: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    pub image: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub capabilities: Option<CapabilitiesSpec>,
    #[serde(default = "default_tier")]
    pub tier: String,
    #[serde(default)]
    pub resources: Option<KataResourcesSpec>,
    #[serde(default)]
    pub storage_mounts: Vec<StorageMountSpec>,
    #[serde(default)]
    pub secrets: Vec<SecretSpec>,
    #[serde(default)]
    pub ports: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SecretFile {
    pub name: String,
    #[serde(default)]
    pub mount_path: Option<String>,
    #[serde(default)]
    pub mode: Option<FileMode>,
    #[serde(default)]
    pub uid: u32,
    #[serde(default)]
    pub gid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FileMode {
    Bits(u32),
    Octal(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SecretSpec {
    Name(String),
    File(SecretFile),
}

impl SecretSpec {
    fn name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::File(file) => &file.name,
        }
    }

    fn mount(&self) -> std::result::Result<katana_proto::workload::SecretMount, String> {
        let mut mount = katana_proto::workload::SecretMount {
            name: self.name().to_owned(),
            ..Default::default()
        };
        if let Self::File(file) = self {
            mount.mount_path = file.mount_path.clone().unwrap_or_default();
            mount.uid = file.uid;
            mount.gid = file.gid;
            mount.mode = match &file.mode {
                None => None,
                Some(FileMode::Bits(bits)) => Some(*bits),
                Some(FileMode::Octal(value)) => Some(
                    u32::from_str_radix(value.strip_prefix("0o").unwrap_or(value), 8)
                        .map_err(|_| format!("invalid octal mode for {}", file.name))?,
                ),
            };
        }
        mount.mount_path = mount.destination();
        mount.mode = Some(mount.permissions());
        Ok(mount)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CapabilitiesSpec {
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub drop: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct KataResourcesSpec {
    #[serde(default = "default_vcpus")]
    pub vcpus: u32,
    #[serde(default = "default_memory")]
    pub memory_mb_min: u64,
    #[serde(default = "default_memory")]
    pub memory_mb_max: u64,
    #[serde(default)]
    pub hugepages: bool,
    #[serde(default)]
    pub balloon: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StorageMountSpec {
    #[serde(alias = "volume_id", alias = "name")]
    pub volume: String,
    #[serde(default)]
    pub mount_path: String,
    #[serde(default)]
    pub read_only: bool,
}

pub async fn handle(cmd: ComposeCmd, client: &mut KatanaClient) -> Result<()> {
    match cmd {
        ComposeCmd::Up { file } => {
            let (stack, order) = read_stack_for_apply(&file)?;
            reconcile_up(client, &stack, &order).await
        }
        ComposeCmd::Down { file } => {
            let stack = read_stack(&file)?;
            reconcile_down(client, &stack).await
        }
    }
}

fn read_stack_for_apply(file: &str) -> Result<(Stack, Vec<usize>)> {
    let stack = read_stack(file)?;
    for workload in &stack.workloads {
        workload
            .secret_mounts()
            .map_err(|reason| KatanaError::InvalidFile {
                path: file.into(),
                reason: format!("workload {}: {reason}", workload.name),
            })?;
        if workload
            .tenant
            .as_ref()
            .is_none_or(|tenant| tenant == &stack.tenant.name)
        {
            for policy in stack
                .attestation_policies
                .iter()
                .filter(|p| p.workload == workload.name)
            {
                for secret in &workload.secrets {
                    if !policy
                        .allowed_secrets
                        .iter()
                        .any(|name| name == secret.name())
                    {
                        return Err(KatanaError::InvalidFile {
                            path: file.into(),
                            reason: format!(
                                "policy for {} denies secret {}",
                                workload.name,
                                secret.name()
                            ),
                        });
                    }
                }
            }
        }
        if let Some(resources) = &workload.resources {
            validate_kata_memory_min(resources.memory_mb_min).map_err(|reason| {
                KatanaError::InvalidFile {
                    path: file.into(),
                    reason: format!("workload {}: {reason}", workload.name),
                }
            })?;
        }
    }
    let order = workload_order(&stack).map_err(|reason| KatanaError::InvalidFile {
        path: file.into(),
        reason,
    })?;
    Ok((stack, order))
}

fn workload_order(stack: &Stack) -> std::result::Result<Vec<usize>, String> {
    let workloads = &stack.workloads;
    let tenant = |i: usize| workloads[i].tenant.as_deref().unwrap_or(&stack.tenant.name);
    let indices: HashMap<_, _> = workloads
        .iter()
        .enumerate()
        .map(|(i, spec)| ((tenant(i), spec.name.as_str()), i))
        .collect();
    let mut dependents = vec![Vec::new(); workloads.len()];
    let mut remaining = Vec::with_capacity(workloads.len());
    let mut ready = BTreeSet::new();
    for (i, spec) in workloads.iter().enumerate() {
        for name in &spec.depends_on {
            let Some(&peer) = indices.get(&(tenant(i), name.as_str())) else {
                return Err(format!(
                    "workload {}/{}: depends_on references unknown workload '{name}' in this tenant and stack",
                    tenant(i), spec.name
                ));
            };
            if peer == i {
                return Err(format!(
                    "workload {}/{} cannot depend on itself",
                    tenant(i),
                    spec.name
                ));
            }
            dependents[peer].push(i);
        }
        remaining.push(spec.depends_on.len());
        if spec.depends_on.is_empty() {
            ready.insert(i);
        }
    }

    // Always pick the earliest YAML entry among all currently eligible workloads.
    let mut order = Vec::with_capacity(workloads.len());
    while let Some(i) = ready.pop_first() {
        order.push(i);
        for &dependent in &dependents[i] {
            remaining[dependent] -= 1;
            if remaining[dependent] == 0 {
                ready.insert(dependent);
            }
        }
    }
    if order.len() != workloads.len() {
        let blocked: Vec<_> = (0..workloads.len())
            .filter(|&i| remaining[i] > 0)
            .map(|i| format!("{}/{}", tenant(i), workloads[i].name))
            .collect();
        return Err(format!(
            "depends_on cycle blocks workloads: {}",
            blocked.join(", ")
        ));
    }
    Ok(order)
}

pub(super) fn read_stack(file: &str) -> Result<Stack> {
    let yaml = std::fs::read_to_string(file).map_err(|e| KatanaError::InvalidFile {
        path: file.into(),
        reason: e.to_string(),
    })?;
    let stack: Stack = serde_yaml::from_str(&yaml).map_err(|e| KatanaError::InvalidFile {
        path: file.into(),
        reason: format!("YAML parse: {e}"),
    })?;
    let mut bindings = std::collections::HashSet::new();
    let mut workload_names = std::collections::HashSet::new();
    for workload in &stack.workloads {
        let tenant = workload.tenant.as_deref().unwrap_or(&stack.tenant.name);
        if !workload_names.insert((tenant, workload.name.as_str())) {
            return Err(KatanaError::InvalidFile {
                path: file.into(),
                reason: format!("duplicate workload {tenant}/{}", workload.name),
            });
        }
        let ports =
            parse_published_ports(&workload.ports).map_err(|reason| KatanaError::InvalidFile {
                path: file.into(),
                reason: format!("workload {}: {reason}", workload.name),
            })?;
        for port in ports {
            if !bindings.insert(port.binding()) {
                return Err(KatanaError::InvalidFile {
                    path: file.into(),
                    reason: format!("duplicate host binding {}/{}", port.host, port.protocol),
                });
            }
        }
    }
    Ok(stack)
}

async fn reconcile_up(client: &mut KatanaClient, stack: &Stack, order: &[usize]) -> Result<()> {
    ensure_tenant(client, &stack.tenant).await?;
    let volume_ids = ensure_volumes(client, stack).await?;
    ensure_gateway_rules(client, stack).await?;
    ensure_attestation_policies(client, stack).await?;
    ensure_workloads(client, stack, order, &volume_ids).await?;
    Ok(())
}

async fn reconcile_down(client: &mut KatanaClient, stack: &Stack) -> Result<()> {
    delete_workloads(client, stack).await?;
    delete_gateway_rules(client, stack).await?;
    delete_volumes(client, stack).await?;
    delete_tenant(client, &stack.tenant.name).await?;
    Ok(())
}

async fn ensure_tenant(client: &mut KatanaClient, spec: &TenantSpec) -> Result<()> {
    match client
        .tenant
        .get_tenant_status(katana_proto::tenant::GetTenantStatusRequest {
            tenant_id: spec.name.clone(),
        })
        .await
    {
        Ok(resp) => {
            let status = resp.into_inner().status.unwrap_or_default();
            if tenant_matches(&status, spec) {
                println!("[=] Tenant {} unchanged", spec.name);
            } else if status.network_cidr != spec.network_cidr && !spec.network_cidr.is_empty() {
                return Err(KatanaError::Other(format!(
                    "tenant '{}' exists with network_cidr '{}'; network changes require compose down/up",
                    spec.name, status.network_cidr
                )));
            } else {
                client
                    .resource
                    .set_tenant_quota(katana_proto::resource::SetTenantQuotaRequest {
                        tenant_id: spec.name.clone(),
                        max_vcpus: spec.max_vcpus,
                        max_memory_mb: spec.max_memory_mb,
                        max_storage_gib: spec.max_storage_gib,
                    })
                    .await
                    .map_err(KatanaError::from)?;
                println!("[~] Tenant {} updated", spec.name);
            }
        }
        Err(status) if status.code() == tonic::Code::NotFound => {
            client
                .tenant
                .create_tenant(katana_proto::tenant::CreateTenantRequest {
                    name: spec.name.clone(),
                    network_cidr: spec.network_cidr.clone(),
                    max_vcpus: spec.max_vcpus,
                    max_memory_mb: spec.max_memory_mb,
                    max_storage_gib: spec.max_storage_gib,
                })
                .await
                .map_err(KatanaError::from)?;
            println!("[+] Tenant {} created", spec.name);
        }
        Err(status) => return Err(KatanaError::from(status)),
    }
    Ok(())
}

async fn ensure_volumes(
    client: &mut KatanaClient,
    stack: &Stack,
) -> Result<HashMap<String, String>> {
    let resp = client
        .storage
        .list_volumes(katana_proto::storage::ListVolumesRequest {
            tenant_id: stack.tenant.name.clone(),
        })
        .await
        .map_err(KatanaError::from)?
        .into_inner();

    let mut volume_ids = HashMap::new();
    for spec in &stack.volumes {
        let existing = resp.volumes.iter().find(|v| v.name == spec.name);
        match existing {
            Some(volume) if volume_matches(volume, spec) => {
                volume_ids.insert(spec.name.clone(), volume.volume_id.clone());
                println!("[=] Volume {} unchanged", spec.name);
            }
            Some(volume) => {
                client
                    .storage
                    .delete_volume(katana_proto::storage::DeleteVolumeRequest {
                        volume_id: volume.volume_id.clone(),
                        force: true,
                    })
                    .await
                    .map_err(KatanaError::from)?;
                let id = create_volume(client, &stack.tenant.name, spec).await?;
                volume_ids.insert(spec.name.clone(), id);
                println!("[~] Volume {} updated", spec.name);
            }
            None => {
                let id = create_volume(client, &stack.tenant.name, spec).await?;
                volume_ids.insert(spec.name.clone(), id);
                println!("[+] Volume {} created", spec.name);
            }
        }
    }
    Ok(volume_ids)
}

async fn create_volume(
    client: &mut KatanaClient,
    tenant: &str,
    spec: &VolumeSpec,
) -> Result<String> {
    let resp = client
        .storage
        .create_volume(katana_proto::storage::CreateVolumeRequest {
            tenant_id: tenant.to_string(),
            name: spec.name.clone(),
            size_gib: spec.size_gib,
            r#type: volume_type(&spec.r#type),
            encrypted: spec.encrypted,
            lock_to_state: spec.lock_to_state,
            nas_id: spec.nas_id.clone().unwrap_or_default(),
        })
        .await
        .map_err(KatanaError::from)?
        .into_inner();
    Ok(resp.volume_id)
}

async fn ensure_gateway_rules(client: &mut KatanaClient, stack: &Stack) -> Result<()> {
    let rules = client
        .gateway
        .list_rules(katana_proto::gateway::ListRulesRequest {
            tenant: stack.tenant.name.clone(),
        })
        .await
        .map_err(KatanaError::from)?
        .into_inner()
        .rules;

    for spec in &stack.gateway_rules {
        if rules
            .iter()
            .any(|rule| gateway_rule_matches(rule, spec, &stack.tenant.name))
        {
            println!("[=] Gateway rule {} unchanged", rule_label(spec));
        } else {
            add_gateway_rule(client, spec, &stack.tenant.name).await?;
            println!("[+] Gateway rule {} created", rule_label(spec));
        }
    }
    Ok(())
}

async fn add_gateway_rule(
    client: &mut KatanaClient,
    spec: &GatewayRuleSpec,
    default_tenant: &str,
) -> Result<String> {
    let resp = client
        .gateway
        .add_rule(katana_proto::gateway::AddRuleRequest {
            rule: Some(spec.to_proto(default_tenant)?),
        })
        .await
        .map_err(KatanaError::from)?
        .into_inner();
    Ok(resp.rule_id)
}

async fn ensure_attestation_policies(client: &mut KatanaClient, stack: &Stack) -> Result<()> {
    let existing = client
        .attestation
        .list_policies(katana_proto::attestation::ListPoliciesRequest {
            tenant: stack.tenant.name.clone(),
        })
        .await
        .map_err(KatanaError::from)?
        .into_inner()
        .policies;

    let has_policy: std::collections::HashSet<&str> =
        existing.iter().map(|p| p.workload.as_str()).collect();

    // Apply explicitly declared policies from the manifest.
    let mut manifest_workloads: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for policy_spec in &stack.attestation_policies {
        manifest_workloads.insert(policy_spec.workload.as_str());
        if has_policy.contains(policy_spec.workload.as_str()) {
            println!(
                "[=] Attestation policy {}/{} unchanged",
                stack.tenant.name, policy_spec.workload
            );
        } else {
            apply_attestation_policy(client, &stack.tenant.name, policy_spec).await?;
            println!(
                "[+] Attestation policy {}/{} registered",
                stack.tenant.name, policy_spec.workload
            );
        }
    }

    // Generate a policy for declared bindings for workloads that have no policy at all
    // (neither declared in the manifest nor already present on the server).
    for workload_spec in &stack.workloads {
        if workload_spec
            .tenant
            .as_ref()
            .is_some_and(|tenant| tenant != &stack.tenant.name)
        {
            continue;
        }
        if !has_policy.contains(workload_spec.name.as_str())
            && !manifest_workloads.contains(workload_spec.name.as_str())
        {
            let generated = AttestationPolicySpec {
                workload: workload_spec.name.clone(),
                pcrs: vec![],
                allowed_secrets: workload_spec
                    .secrets
                    .iter()
                    .map(|s| s.name().to_owned())
                    .collect(),
            };
            apply_attestation_policy(client, &stack.tenant.name, &generated).await?;
            println!(
                "[+] Attestation policy {}/{} auto-injected",
                stack.tenant.name, workload_spec.name
            );
        }
    }

    Ok(())
}

async fn apply_attestation_policy(
    client: &mut KatanaClient,
    tenant: &str,
    spec: &AttestationPolicySpec,
) -> Result<()> {
    let required_pcrs = spec
        .pcrs
        .iter()
        .map(|p| katana_proto::attestation::PcrPolicyProto {
            pcr_index: p.index,
            expected_value: hex::decode(&p.value).unwrap_or_default(),
            description: format!("PCR[{}]", p.index),
        })
        .collect();

    client
        .attestation
        .set_policy(katana_proto::attestation::SetPolicyRequest {
            tenant: tenant.to_string(),
            workload: spec.workload.clone(),
            required_pcrs,
            allowed_secrets: spec.allowed_secrets.clone(),
        })
        .await
        .map_err(KatanaError::from)?;
    Ok(())
}

async fn ensure_workloads(
    client: &mut KatanaClient,
    stack: &Stack,
    order: &[usize],
    volume_ids: &HashMap<String, String>,
) -> Result<()> {
    let existing = client
        .workload
        .list_workloads(katana_proto::workload::ListWorkloadsRequest {
            tenant: String::new(),
        })
        .await
        .map_err(KatanaError::from)?
        .into_inner()
        .workloads;

    let mut changes = Vec::new();
    let mut replacements = std::collections::HashSet::new();
    for &index in order {
        let spec = &stack.workloads[index];
        let tenant = spec.tenant.as_deref().unwrap_or(&stack.tenant.name);
        let desired = spec.to_request(tenant, volume_ids)?;
        let old_id = existing
            .iter()
            .find(|w| w.name == spec.name && w.tenant == tenant)
            .map(|w| w.workload_id.as_str());
        if let Some(workload_id) = old_id {
            let comparison = client
                .workload
                .compare_workload(katana_proto::workload::CompareWorkloadRequest {
                    workload_id: workload_id.into(),
                    desired: Some(desired.clone()),
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            if comparison.matches {
                println!("[=] Workload {} unchanged", spec.name);
                continue;
            }
            replacements.insert(workload_id);
        }
        changes.push((desired, old_id));
    }

    let mut occupied = HashMap::new();
    for workload in &existing {
        if replacements.contains(workload.workload_id.as_str()) {
            continue;
        }
        for port in parse_published_ports(&workload.ports).map_err(KatanaError::Other)? {
            occupied.insert(port.binding(), workload);
        }
    }
    for (desired, _) in &changes {
        for port in parse_published_ports(&desired.ports).map_err(KatanaError::Other)? {
            if let Some(owner) = occupied.get(&port.binding()) {
                return Err(KatanaError::Other(format!(
                    "host binding {}/{} is already used by workload {}/{}",
                    port.host, port.protocol, owner.tenant, owner.name
                )));
            }
        }
    }

    // Release the old bindings before creating any replacements. This also
    // allows workloads in the same stack to exchange published ports.
    for (_, old_id) in &changes {
        if let Some(workload_id) = old_id {
            client
                .workload
                .delete_workload(katana_proto::workload::DeleteWorkloadRequest {
                    workload_id: (*workload_id).into(),
                    force: true,
                })
                .await
                .map_err(KatanaError::from)?;
        }
    }
    // Create returns after IP allocation, so each later dependent can see its peers.
    for (desired, old_id) in changes {
        let name = desired.name.clone();
        let (symbol, action) = if old_id.is_some() {
            ("~", "updated")
        } else {
            ("+", "created")
        };
        client
            .workload
            .create_workload(desired)
            .await
            .map_err(KatanaError::from)?;
        println!("[{symbol}] Workload {name} {action}");
    }
    Ok(())
}

async fn delete_workloads(client: &mut KatanaClient, stack: &Stack) -> Result<()> {
    let workloads = client
        .workload
        .list_workloads(katana_proto::workload::ListWorkloadsRequest {
            tenant: stack.tenant.name.clone(),
        })
        .await
        .map_err(KatanaError::from)?
        .into_inner()
        .workloads;

    for spec in stack.workloads.iter().rev() {
        if let Some(workload) = workloads.iter().find(|w| w.name == spec.name) {
            client
                .workload
                .delete_workload(katana_proto::workload::DeleteWorkloadRequest {
                    workload_id: workload.workload_id.clone(),
                    force: true,
                })
                .await
                .map_err(KatanaError::from)?;
            println!("[-] Workload {} deleted", spec.name);
        } else {
            println!("[=] Workload {} absent", spec.name);
        }
    }
    Ok(())
}

async fn delete_gateway_rules(client: &mut KatanaClient, stack: &Stack) -> Result<()> {
    let rules = client
        .gateway
        .list_rules(katana_proto::gateway::ListRulesRequest {
            tenant: stack.tenant.name.clone(),
        })
        .await
        .map_err(KatanaError::from)?
        .into_inner()
        .rules;

    for spec in stack.gateway_rules.iter().rev() {
        if let Some(rule) = rules
            .iter()
            .find(|rule| gateway_rule_matches(rule, spec, &stack.tenant.name))
        {
            client
                .gateway
                .remove_rule(katana_proto::gateway::RemoveRuleRequest {
                    rule_id: rule.rule_id.clone(),
                })
                .await
                .map_err(KatanaError::from)?;
            println!("[-] Gateway rule {} deleted", rule_label(spec));
        } else {
            println!("[=] Gateway rule {} absent", rule_label(spec));
        }
    }
    Ok(())
}

async fn delete_volumes(client: &mut KatanaClient, stack: &Stack) -> Result<()> {
    let volumes = client
        .storage
        .list_volumes(katana_proto::storage::ListVolumesRequest {
            tenant_id: stack.tenant.name.clone(),
        })
        .await
        .map_err(KatanaError::from)?
        .into_inner()
        .volumes;

    for spec in stack.volumes.iter().rev() {
        if let Some(volume) = volumes.iter().find(|v| v.name == spec.name) {
            client
                .storage
                .delete_volume(katana_proto::storage::DeleteVolumeRequest {
                    volume_id: volume.volume_id.clone(),
                    force: true,
                })
                .await
                .map_err(KatanaError::from)?;
            println!("[-] Volume {} deleted", spec.name);
        } else {
            println!("[=] Volume {} absent", spec.name);
        }
    }
    Ok(())
}

async fn delete_tenant(client: &mut KatanaClient, name: &str) -> Result<()> {
    match client
        .tenant
        .delete_tenant(katana_proto::tenant::DeleteTenantRequest {
            tenant_id: name.to_string(),
            force: true,
        })
        .await
    {
        Ok(_) => println!("[-] Tenant {name} deleted"),
        Err(status) if status.code() == tonic::Code::NotFound => {
            println!("[=] Tenant {name} absent")
        }
        Err(status) => return Err(KatanaError::from(status)),
    }
    Ok(())
}

fn tenant_matches(status: &katana_proto::tenant::TenantStatus, spec: &TenantSpec) -> bool {
    (spec.network_cidr.is_empty() || status.network_cidr == spec.network_cidr)
        && status.max_vcpus == spec.max_vcpus
        && status.max_memory_mb == spec.max_memory_mb
        && status.max_storage_gib == spec.max_storage_gib
}

fn volume_matches(volume: &katana_proto::storage::VolumeInfo, spec: &VolumeSpec) -> bool {
    volume.r#type == volume_type(&spec.r#type)
        && volume.size_gib == spec.size_gib
        && volume.encrypted
        && volume.nas_id == spec.nas_id.clone().unwrap_or_default()
}

fn gateway_rule_matches(
    rule: &katana_proto::gateway::GatewayRule,
    spec: &GatewayRuleSpec,
    default_tenant: &str,
) -> bool {
    rule.tenant
        == spec
            .tenant
            .clone()
            .unwrap_or_else(|| default_tenant.to_string())
        && rule.direction == direction(&spec.direction)
        && rule.action == action(&spec.action)
        && rule.src_cidr == spec.src_cidr
        && rule.dst_cidr == spec.dst_cidr
        && rule_protocol(&rule.proto) == rule_protocol(&spec.proto)
        && rule_ports(&rule.port_range) == rule_ports(&spec.port_range)
        && rule.priority == spec.priority
}

fn rule_protocol(value: &str) -> String {
    match value.to_ascii_lowercase().as_str() {
        "tcp" => "6".into(),
        "udp" => "17".into(),
        "icmp" => "1".into(),
        "any" => String::new(),
        _ => value.to_string(),
    }
}

fn rule_ports(value: &str) -> (&str, &str) {
    value.split_once('-').unwrap_or((value, value))
}

fn rule_label(spec: &GatewayRuleSpec) -> String {
    spec.name.clone().unwrap_or_else(|| {
        format!(
            "{}:{}:{}",
            spec.direction,
            spec.proto,
            if spec.port_range.is_empty() {
                "any"
            } else {
                &spec.port_range
            }
        )
    })
}

fn volume_type(value: &str) -> i32 {
    if value.eq_ignore_ascii_case("file") {
        1
    } else {
        0
    }
}

fn direction(value: &str) -> i32 {
    if value.eq_ignore_ascii_case("egress") {
        1
    } else {
        0
    }
}

fn action(value: &str) -> i32 {
    match value.to_ascii_lowercase().as_str() {
        "drop" => 1,
        "dnat" => 2,
        _ => 0,
    }
}

impl GatewayRuleSpec {
    pub(super) fn to_proto(
        &self,
        default_tenant: &str,
    ) -> Result<katana_proto::gateway::GatewayRule> {
        for (field, value, supported) in [
            ("direction", &self.direction, &["ingress", "egress"][..]),
            ("action", &self.action, &["allow", "drop", "dnat"][..]),
        ] {
            if !supported
                .iter()
                .any(|choice| value.eq_ignore_ascii_case(choice))
            {
                return Err(KatanaError::Other(format!(
                    "invalid gateway {field} {value:?}"
                )));
            }
        }
        Ok(katana_proto::gateway::GatewayRule {
            rule_id: String::new(),
            tenant: self.tenant.as_deref().unwrap_or(default_tenant).to_string(),
            direction: direction(&self.direction),
            action: action(&self.action),
            src_cidr: self.src_cidr.clone(),
            dst_cidr: self.dst_cidr.clone(),
            proto: self.proto.clone(),
            port_range: self.port_range.clone(),
            priority: self.priority,
        })
    }
}

fn deserialize_port_range<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    use serde::de::Error;

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Ports {
        Range(String),
        Number(u16),
        List(Vec<u16>),
    }

    match Ports::deserialize(deserializer)? {
        Ports::Range(range) => Ok(range),
        Ports::Number(port) => Ok(format!("{port}-{port}")),
        Ports::List(mut ports) => {
            ports.sort_unstable();
            ports.dedup();
            let Some((&start, &end)) = ports.first().zip(ports.last()) else {
                return Err(D::Error::custom("expected at least one port"));
            };
            if start == 0 || ports.len() != usize::from(end - start) + 1 {
                return Err(D::Error::custom(
                    "a gateway rule requires one contiguous nonzero port range",
                ));
            }
            Ok(format!("{start}-{end}"))
        }
    }
}

impl WorkloadSpec {
    fn secret_mounts(
        &self,
    ) -> std::result::Result<Vec<katana_proto::workload::SecretMount>, String> {
        let mounts = self
            .secrets
            .iter()
            .map(SecretSpec::mount)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        katana_proto::workload::validate_secret_mounts(&mounts)?;
        Ok(mounts)
    }

    pub(super) fn to_request(
        &self,
        tenant: &str,
        volume_ids: &HashMap<String, String>,
    ) -> Result<katana_proto::workload::CreateWorkloadRequest> {
        use katana_proto::workload::{
            CreateWorkloadRequest, KataResources, StorageMount, WorkloadCapabilities,
        };

        katana_common::workload_ports::parse_published_ports(&self.ports)
            .map_err(KatanaError::Other)?;
        Ok(CreateWorkloadRequest {
            name: self.name.clone(),
            tenant: tenant.to_string(),
            image: self.image.clone(),
            command: self.command.clone(),
            args: self.args.clone(),
            env: self.env.clone(),
            user: self.user.clone(),
            capabilities: self.capabilities.as_ref().map(|caps| WorkloadCapabilities {
                add: caps.add.clone(),
                drop: caps.drop.clone(),
            }),
            tier: tier(&self.tier),
            resources: self.resources.as_ref().map(|r| KataResources {
                vcpus: r.vcpus,
                memory_mb_min: r.memory_mb_min,
                memory_mb_max: r.memory_mb_max,
                hugepages: r.hugepages,
                balloon: r.balloon,
            }),
            storage_mounts: self
                .storage_mounts
                .iter()
                .map(|mount| StorageMount {
                    volume_id: volume_ids
                        .get(&mount.volume)
                        .unwrap_or(&mount.volume)
                        .clone(),
                    mount_path: mount.mount_path.clone(),
                    read_only: mount.read_only,
                })
                .collect(),
            secrets: self.secret_mounts().map_err(KatanaError::Other)?,
            ports: self.ports.clone(),
        })
    }
}

fn tier(value: &str) -> i32 {
    match value.to_ascii_lowercase().as_str() {
        "burstable" => 1,
        "best_effort" | "besteffort" => 2,
        _ => 0,
    }
}

fn default_api_version() -> String {
    "katana.io/v1".to_string()
}

fn default_kind() -> String {
    "Stack".to_string()
}

fn default_volume_type() -> String {
    "block".to_string()
}

fn default_direction() -> String {
    "ingress".to_string()
}

fn default_action() -> String {
    "allow".to_string()
}

fn default_tier() -> String {
    "guaranteed".to_string()
}

fn default_true() -> bool {
    true
}

fn default_priority() -> u32 {
    100
}

fn default_vcpus() -> u32 {
    1
}

fn default_memory() -> u64 {
    u64::from(MIN_KATA_MEMORY_MIB)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn apply_workloads(workloads: &str) -> Result<(Stack, Vec<usize>)> {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("stack.yaml");
        std::fs::write(
            &path,
            format!("tenant: {{ name: demo }}\nworkloads:\n{workloads}"),
        )
        .unwrap();
        read_stack_for_apply(path.to_str().unwrap())
    }

    #[test]
    fn depends_on_orders_peers_first_and_breaks_ties_in_yaml_order() {
        let (stack, order) = apply_workloads(
            "- { name: web, image: nginx, depends_on: [api, db] }
- { name: api, image: app, depends_on: [db] }
- { name: metrics, image: monitor }
- { name: db, tenant: demo, image: postgres }
- { name: worker, image: app, depends_on: [db] }
- { name: logs, image: logger }",
        )
        .unwrap();
        let names: Vec<_> = order
            .iter()
            .map(|&i| stack.workloads[i].name.as_str())
            .collect();
        assert_eq!(names, ["metrics", "db", "api", "web", "worker", "logs"]);
    }

    #[test]
    fn depends_on_rejects_invalid_references_and_cycles_before_apply() {
        for (workloads, expected) in [
            (
                "- { name: web, image: app, depends_on: [missing] }",
                "unknown workload 'missing'",
            ),
            (
                "- { name: web, image: app, depends_on: [db] }
- { name: db, tenant: other, image: postgres }",
                "unknown workload 'db'",
            ),
            (
                "- { name: web, image: app, depends_on: [web] }",
                "cannot depend on itself",
            ),
            (
                "- { name: web, image: app, depends_on: [db] }
- { name: db, image: postgres, depends_on: [web] }",
                "depends_on cycle",
            ),
        ] {
            let error = apply_workloads(workloads).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn secret_files_parse_defaults_overrides_and_policy_before_apply() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("stack.yaml");
        let file = path.to_str().unwrap();
        let stack = r#"tenant: { name: demo }
workloads:
- name: pg-secret-test
  image: docker.io/library/postgres:16-alpine
  env:
    POSTGRES_PASSWORD_FILE: /run/secrets/pg-test-pass
  secrets:
    - pg-test-pass
    - { name: cert, mount_path: /etc/app/cert, mode: "0400", uid: 999, gid: 42 }
"#;
        std::fs::write(file, stack).unwrap();
        let (parsed, _) = read_stack_for_apply(file).unwrap();
        let request = parsed.workloads[0]
            .to_request("demo", &HashMap::new())
            .unwrap();
        let mounts = request.secrets;
        assert_eq!(mounts[0].mount_path, "/run/secrets/pg-test-pass");
        assert_eq!(mounts[0].mode, Some(0o444));
        assert_eq!(mounts[1].mount_path, "/etc/app/cert");
        assert_eq!(
            (mounts[1].mode, mounts[1].uid, mounts[1].gid),
            (Some(0o400), 999, 42)
        );
        assert_eq!(request.env.len(), 1);
        let policy =
            "attestationPolicies:\n- workload: pg-secret-test\n  allowed_secrets: [cert]\n";
        std::fs::write(file, format!("{stack}{policy}")).unwrap();
        assert!(read_stack_for_apply(file).is_err());
        std::fs::write(
            file,
            format!(
                "{stack}{}",
                policy.replace("[cert]", "[pg-test-pass, cert]")
            ),
        )
        .unwrap();
        assert!(read_stack_for_apply(file).is_ok());
        for invalid in [
            "../outside",
            "{ name: bad, mode: 0o7777 }",
            "{ name: bad, mount_path: /../escape }",
            "{ name: bad, unknown: 1 }",
        ] {
            std::fs::write(
                file,
                stack.replace("- pg-test-pass", &format!("- {invalid}")),
            )
            .unwrap();
            assert!(read_stack_for_apply(file).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn compose_up_validates_memory_floor_without_blocking_teardown() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("stack.yaml");
        let file = path.to_str().unwrap();
        let stack = "tenant: { name: demo }\nworkloads:\n- name: web\n  image: nginx\n";

        std::fs::write(
            &path,
            format!("{stack}  resources: {{ memory_mb_min: 255 }}\n"),
        )
        .unwrap();
        let error = read_stack_for_apply(file).unwrap_err();
        assert!(matches!(error, KatanaError::InvalidFile { reason, .. }
            if reason.contains("workload web") && reason.contains("Kata micro-VMs require at least 256 MiB RAM")));
        assert!(read_stack(file).is_ok());

        for (resources, expected) in [
            ("{}", 256),
            ("{ memory_mb_min: 256 }", 256),
            ("{ memory_mb_min: 0 }", 0),
        ] {
            std::fs::write(&path, format!("{stack}  resources: {resources}\n")).unwrap();
            let (parsed, _) = read_stack_for_apply(file).unwrap();
            let memory = parsed.workloads[0].resources.as_ref().unwrap();
            assert_eq!(memory.memory_mb_min, expected);
        }
        std::fs::write(&path, stack).unwrap();
        let (parsed, _) = read_stack_for_apply(file).unwrap();
        assert!(parsed.workloads[0].resources.is_none());
    }

    #[test]
    fn stack_workloads_parse_user_and_capabilities_and_reject_unknown_fields() {
        let yaml = "tenant: { name: demo }\nworkloads:\n- name: vpn\n  image: alpine\n  user: 1000:1000\n  capabilities: { add: [NET_ADMIN], drop: [KILL] }\n";
        let stack: Stack = serde_yaml::from_str(yaml).unwrap();
        let spec = &stack.workloads[0];
        let request = spec.to_request("demo", &HashMap::new()).unwrap();
        assert_eq!(request.user, "1000:1000");
        let caps = request.capabilities.unwrap();
        assert_eq!(caps.add, ["NET_ADMIN"]);
        assert_eq!(caps.drop, ["KILL"]);
        assert!(serde_yaml::from_str::<Stack>(&format!("typo: true\n{yaml}")).is_err());
        assert!(serde_yaml::from_str::<Stack>(&format!("{yaml}  typo: true\n")).is_err());
        assert!(
            serde_yaml::from_str::<WorkloadSpec>("name: test\nimage: alpine\ncapabilites: {}")
                .is_err()
        );
        for user in ["1000", "postgres"] {
            let spec: WorkloadSpec =
                serde_yaml::from_str(&format!("name: test\nimage: alpine\nuser: {user}")).unwrap();
            assert_eq!(spec.user, user);
        }
    }

    #[test]
    fn desired_workload_comparison_includes_args_environment_and_resolved_mounts() {
        let spec: WorkloadSpec = serde_yaml::from_str(
            r#"name: app
image: alpine
command: [/bin/app]
args: [--check]
env: { MODE: demo }
storage_mounts:
  - { volume: data, mount_path: /data, read_only: true }
ports: ["8080:80"]
"#,
        )
        .unwrap();
        let volume_ids = HashMap::from([("data".into(), "volume-id".into())]);
        let original = spec.to_request("test", &volume_ids).unwrap();
        assert_eq!(original.command, ["/bin/app"]);
        assert_eq!(original.args, ["--check"]);
        assert_eq!(original.env["MODE"], "demo");
        assert_eq!(original.storage_mounts[0].volume_id, "volume-id");
        assert!(original.storage_mounts[0].read_only);
        assert_eq!(original.ports, ["8080:80"]);
        let mut edited = spec;
        edited.args[0] = "--serve".into();
        assert_ne!(edited.to_request("test", &volume_ids).unwrap(), original);
    }

    #[test]
    fn gateway_protocol_and_ports_aliases_generate_a_transport_filter() {
        let aliased: GatewayRuleSpec = serde_yaml::from_str("protocol: tcp\nports: [80]").unwrap();
        let canonical: GatewayRuleSpec =
            serde_yaml::from_str("proto: tcp\nport_range: 80-80").unwrap();
        let single: GatewayRuleSpec = serde_yaml::from_str("proto: tcp\nport_range: 80").unwrap();
        assert_eq!(aliased, canonical);
        assert_eq!(aliased, single);
        let rule = aliased.to_proto("demo").unwrap();
        assert_eq!(rule.proto, "tcp");
        assert_eq!(rule.port_range, "80-80");
        assert!(serde_yaml::from_str::<GatewayRuleSpec>("protcol: tcp\nports: [80]").is_err());
        assert!(serde_yaml::from_str::<GatewayRuleSpec>("ports: [80, 443]").is_err());
    }
}
