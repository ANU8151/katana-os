use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub mod provisioning;

pub const CURRENT_API_VERSION: &str = "katana.io/v1";
pub const CURRENT_KIND: &str = "MachineConfig";
pub const SUPPORTED_API_VERSIONS: &[&str] =
    &["katana.io/v1alpha1", "katana.io/v1beta1", "katana.io/v1"];

// ── Error ─────────────────────────────────────────────────────────────────────

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("parse error: {0}")]
    Parse(#[from] serde_yaml::Error),

    #[error("validation error: {0}")]
    Validation(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

// ── Top-level ──────────────────────────────────────────────────────────────────

/// Top-level Katana machine configuration.
///
/// Supports multi-document YAML (documents separated by `---`).
/// Later documents perform a deep merge over earlier ones, so partial
/// overrides are possible without repeating the whole config.
///
/// # Minimal example
/// ```yaml
/// apiVersion: katana.io/v1
/// kind: MachineConfig
/// machine:
///   hostname: node-01
///   network:
///     nameservers: [1.1.1.1, 8.8.8.8]
///   time:
///     servers: [pool.ntp.org]
/// ```
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct MachineConfig {
    pub api_version: Option<String>,
    pub kind: Option<String>,
    pub metadata: ConfigMetadata,
    pub machine: MachineSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ConfigMetadata {
    /// Optional document name for deduplication in multi-doc configs.
    pub name: Option<String>,
}

/// Canonical persistent machine configuration path.
pub const MACHINE_CONFIG_PATH: &str = "/etc/katana/config.yaml";

/// First-boot maintenance apply-config staging path.
pub const INSTALL_CONFIG_PATH: &str = "/run/katana/install-config";

/// Runtime staged config path applied on next boot.
pub const STAGED_CONFIG_PATH: &str = "/run/katana/staged-config.yaml";

/// A parsed and validated machine config document with provenance metadata.
#[derive(Debug, Clone)]
pub struct LoadedMachineConfig {
    pub path: PathBuf,
    pub raw_yaml: String,
    pub sha256: String,
    pub config: MachineConfig,
    pub migration: ConfigMigrationReport,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ConfigMigrationReport {
    pub from_api_version: Option<String>,
    pub to_api_version: String,
    pub normalized: bool,
    pub applied_steps: Vec<String>,
    pub changes: Vec<ConfigMigrationChange>,
    pub warnings: Vec<String>,
}

impl ConfigMigrationReport {
    fn new(from_api_version: Option<String>) -> Self {
        Self {
            from_api_version,
            to_api_version: CURRENT_API_VERSION.into(),
            normalized: false,
            applied_steps: Vec::new(),
            changes: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn step(&mut self, id: impl Into<String>) {
        let id = id.into();
        if !self.applied_steps.iter().any(|existing| existing == &id) {
            self.applied_steps.push(id);
        }
    }

    fn change(
        &mut self,
        path: impl Into<String>,
        action: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.normalized = true;
        self.changes.push(ConfigMigrationChange {
            path: path.into(),
            action: action.into(),
            message: message.into(),
        });
    }

    fn warn(&mut self, message: impl Into<String>) {
        self.warnings.push(message.into());
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigMigrationChange {
    pub path: String,
    pub action: String,
    pub message: String,
}

// ── Machine spec ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MachineSpec {
    /// Node hostname. Applied live on `NO_REBOOT` apply.
    pub hostname: Option<String>,
    pub network: NetworkSpec,
    pub time: TimeSpec,
    pub security: SecuritySpec,
    pub features: FeaturesSpec,
    pub install: Option<InstallConfig>,
    pub logging: LoggingSpec,
    pub api: ApiSpec,
    pub storage: StorageSpec,
    /// Cluster join configuration.
    pub cluster: ClusterSpec,
    /// Resource reservations for system processes.
    pub reservations: WorkloadReservationSpec,
    /// Host-level nftables firewall.
    pub firewall: HostFirewallSpec,
    /// Node labels (key-value pairs attached to this node in the resource store).
    pub labels: HashMap<String, String>,
    /// Hardware watchdog timeout in seconds. When set, katana-init opens
    /// `/dev/watchdog` and feeds it every `timeout/2` seconds. The system
    /// reboots automatically if the process hangs and stops feeding.
    pub watchdog_timeout_secs: Option<u32>,
    /// Declarative sysctl overrides applied at boot. Keys use dot notation
    /// (e.g. `net.ipv4.ip_forward`). Values are restored to kernel defaults
    /// when the key is removed from config.
    pub sysctls: HashMap<String, String>,
    /// Kernel modules to load at boot (module names, not file paths).
    pub kernel_modules: Vec<String>,
    /// Directory scanned for extension service YAML specs at boot.
    /// Defaults to `/etc/katana/extensions.d/`.
    pub extensions_dir: Option<String>,
    /// OOM score CEL expression used to rank cgroups when PSI threshold fires.
    /// Context vars: memory_used_bytes (u64), cgroup_name (string).
    /// Defaults to ranking by memory_used_bytes descending.
    pub oom_score_expression: Option<String>,
    /// Node discovery configuration.
    pub discovery: Option<DiscoveryConfig>,
    /// Remote events sink configuration.
    pub events_sink: Option<EventsSinkConfig>,
    /// Image Factory contract used to produce this node's boot and installer artifacts.
    pub factory: FactorySpec,
    /// Upgrade policy used to decide when an A/B boot is healthy enough to confirm.
    pub upgrade: UpgradePolicySpec,
    /// Versioned system extension desired state.
    pub extensions: ExtensionsSpec,
    /// Runtime policy for Kata/microVM scheduling and compatibility.
    pub runtime: RuntimePolicySpec,
}

// ── Network ────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct NetworkSpec {
    /// Network interfaces to statically configure.
    pub interfaces: Vec<InterfaceSpec>,
    /// DNS nameserver IP addresses (IPv4 or IPv6).
    pub nameservers: Vec<String>,
    /// DNS search domain suffixes.
    pub search_domains: Vec<String>,
    /// Policy routing rules (source-based routing).
    pub routing_rules: Vec<RoutingRuleSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InterfaceSpec {
    /// Interface name (e.g. "eth0", "ens3").
    pub name: String,
    /// Optional stable hardware match criteria. When present, katana-network
    /// resolves the real Linux link by these fields before falling back to
    /// `name`.
    #[serde(default, rename = "match")]
    pub match_: Option<LinkMatchSpec>,
    /// Static CIDR addresses (e.g. "192.168.1.10/24").
    #[serde(default)]
    pub addresses: Vec<String>,
    /// Static routes.
    #[serde(default)]
    pub routes: Vec<RouteSpec>,
    /// Enable DHCP (mutually exclusive with `addresses`).
    #[serde(default)]
    pub dhcp: bool,
    /// MTU override in bytes.
    pub mtu: Option<u32>,
    /// Bond configuration (makes this interface a bond master).
    pub bond: Option<BondSpec>,
    /// VLAN sub-interfaces on this parent.
    #[serde(default)]
    pub vlans: Vec<VlanSpec>,
    /// Virtual IP for HA (Layer 2 floating IP).
    pub vip: Option<VipSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct LinkMatchSpec {
    /// Kernel interface name glob/exact value, e.g. "en*" or "eth0".
    pub name: Option<String>,
    /// MAC address, case-insensitive, e.g. "52:54:00:12:34:56".
    pub mac: Option<String>,
    /// Driver module basename, e.g. "atl1c", "e1000", "igc".
    pub driver: Option<String>,
    /// Device sysfs bus path suffix or substring.
    pub bus_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteSpec {
    /// Destination network in CIDR notation (e.g. "0.0.0.0/0").
    pub network: String,
    /// Gateway IP address (e.g. "192.168.1.1").
    pub gateway: String,
    /// Route metric (lower = higher priority).
    pub metric: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct BondSpec {
    /// Bond mode (e.g. "802.3ad", "active-backup", "balance-rr").
    pub mode: Option<String>,
    /// Member interfaces to enslave.
    #[serde(default)]
    pub interfaces: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VlanSpec {
    /// VLAN ID (1-4094).
    pub id: u16,
    /// Optional addresses to assign to the VLAN sub-interface.
    #[serde(default)]
    pub addresses: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VipSpec {
    /// Virtual IP address (without prefix length).
    pub ip: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingRuleSpec {
    /// Source network (CIDR, e.g. "10.0.0.0/24").
    pub from: String,
    /// Routing table number.
    pub table: u32,
    /// Rule priority (lower = higher precedence).
    pub priority: Option<u32>,
}

// ── Time ───────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct TimeSpec {
    /// NTP server hostnames or IPs. An empty list disables the time service.
    pub servers: Vec<String>,
    /// Set to true to disable NTP entirely.
    pub disabled: bool,
}

// ── Security ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SecuritySpec {
    /// Extra SANs appended to the server TLS certificate.
    /// Useful when the node is behind a load balancer or has multiple DNS names.
    pub cert_sans: Vec<String>,
    /// Seal private keys with TPM2. Requires /dev/tpm0 or /dev/tpmrm0.
    pub tpm_enabled: bool,
    /// Operator-supplied CA.  When present the node uses this CA instead of
    /// generating its own on first boot — analogous to Talos `machine.ca`.
    /// Both fields are standard base64-encoded PEM strings.
    pub ca: Option<CaSpec>,
}

/// Operator-supplied CA key pair embedded in machine config.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaSpec {
    /// Base64-encoded CA certificate PEM.
    pub crt: String,
    /// Base64-encoded CA private key PEM.
    pub key: String,
}

// ── Features ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct FeaturesSpec {
    /// Dev mode: disable mTLS and attestation enforcement.
    /// Equivalent to `katana.dev=1` kernel argument.
    pub dev_mode: bool,
    /// Disable the ratatui TUI dashboard at boot.
    pub disable_tui: bool,
}

// ── Install ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct InstallConfig {
    /// Block device to install to (e.g. "/dev/sda", "/dev/nvme0n1").
    /// Required when the install block is present.
    pub disk: String,
    /// Signed installer OCI image used for both initial installation and upgrades.
    pub image: Option<String>,
    /// Ed25519 public key (hex) trusted to sign installer image manifests.
    pub image_public_key: Option<String>,
    /// Optional PEM public key used by `cosign verify` for standard OCI signatures.
    /// When configured, both cosign and the Katana manifest signature must verify.
    pub image_cosign_public_key: Option<String>,
    /// Expected factory schematic ID for the installer payload.
    ///
    /// When set, install/upgrade verification rejects signed payloads whose
    /// manifest schematic_id does not match this value.
    pub schematic_id: Option<String>,
    /// Extra kernel arguments appended to the GRUB cmdline.
    pub extra_kernel_args: Vec<String>,
}

// ── Factory contract ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct FactorySpec {
    /// Content-addressed schematic identity. This should match install.schematic_id
    /// when the node is installed from a factory-generated installer image.
    pub schematic: Option<FactorySchematicSpec>,
    /// Katana release/version selected for ISO/PXE/UKI/raw/installer artifacts.
    pub version: Option<String>,
    /// Base factory URL used by tooling to resolve boot-assets and artifact metadata.
    pub base_url: Option<String>,
    /// Explicit boot-assets manifest URL, if the operator wants to pin discovery.
    pub boot_assets_url: Option<String>,
    /// Installer image reference expected for install/upgrade parity.
    pub installer_image: Option<String>,
    /// Optional lock file pinning the exact artifact digest matrix resolved by the factory.
    pub lock: Option<FactoryLockSpec>,
    /// Image variant. Production images are no-shell/API-only; debug images may include tools.
    pub variant: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct FactorySchematicSpec {
    /// SHA-256 content-addressed schematic ID.
    pub id: Option<String>,
    /// Target architecture, for example `amd64`.
    pub architecture: Option<String>,
    /// Target platform, for example `metal`.
    pub platform: Option<String>,
    /// Boot model, for example `uki-v1`.
    pub boot_model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct FactoryLockSpec {
    /// Digest of the complete boot-assets manifest used to generate this node.
    pub boot_assets_digest: Option<String>,
    /// Digest of the signed installer manifest used for install/upgrade parity.
    pub installer_manifest_digest: Option<String>,
    /// Digest of the extension catalog used to resolve system extensions.
    pub extension_catalog_digest: Option<String>,
    /// Artifact digest matrix, keyed by artifact name (`iso`, `uki`, `kernel`, `initrd`, etc.).
    pub artifacts: HashMap<String, ArtifactDigestSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ArtifactDigestSpec {
    /// OCI reference, URL, or local artifact path.
    pub reference: Option<String>,
    /// SHA-256 digest, usually `sha256:<hex>`.
    pub digest: Option<String>,
    /// Artifact size in bytes.
    pub size: Option<u64>,
}

// ── Upgrade policy ──────────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct UpgradePolicySpec {
    /// Health policy for confirming a pending A/B boot.
    #[serde(alias = "healthPolicy")]
    pub health_policy: UpgradeHealthPolicySpec,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UpgradeHealthPolicySpec {
    /// Require katana-api and katana-trustd to be healthy before confirming boot.
    pub require_api: bool,
    /// Require containerd and Kata runtime to be healthy before confirming boot.
    pub require_runtime: bool,
    /// Require network connectivity before confirming boot. Defaults false for air-gapped nodes.
    pub require_network: bool,
    /// Require the workload controller to have reconciled all configured/running workloads.
    #[serde(default)]
    pub require_workloads: bool,
    /// Optional grace period before boot confirmation.
    pub min_uptime_secs: Option<u64>,
    /// Overall timeout for health confirmation before rollback logic keeps counting attempts.
    pub timeout_secs: Option<u64>,
}

impl Default for UpgradeHealthPolicySpec {
    fn default() -> Self {
        Self {
            require_api: true,
            require_runtime: true,
            require_network: false,
            require_workloads: false,
            min_uptime_secs: Some(10),
            timeout_secs: Some(300),
        }
    }
}

// ── System extensions ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ExtensionsSpec {
    /// Versioned catalog reference or URL used to resolve extension compatibility.
    pub catalog: Option<String>,
    /// Allow unsigned extensions. This should stay false for production images.
    pub allow_unsigned: bool,
    /// Desired system extensions.
    pub items: Vec<SystemExtensionSpec>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SystemExtensionSpec {
    pub name: String,
    pub image: Option<String>,
    pub digest: Option<String>,
    pub version: Option<String>,
}

// ── Runtime policy ───────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimePolicySpec {
    /// Default workload runtime class.
    pub default_runtime: String,
    /// Force nested-virtualization compatibility mode when parent KVM is constrained.
    pub nested_compatibility: Option<bool>,
    /// CPU cores reserved for the OS/control plane.
    pub reserved_cpu: Option<f64>,
    /// Memory reserved for the OS/control plane in MiB.
    pub reserved_memory_mib: Option<u64>,
    /// Scheduler overcommit multiplier.
    pub overcommit: Option<f64>,
    /// Permit privileged workload specs.
    pub allow_privileged_workloads: bool,
    /// Time allowed for workload containers to exit after SIGTERM.
    pub shutdown_grace_seconds: u32,
}

impl Default for RuntimePolicySpec {
    fn default() -> Self {
        Self {
            default_runtime: "kata".into(),
            nested_compatibility: None,
            reserved_cpu: None,
            reserved_memory_mib: None,
            overcommit: Some(1.5),
            allow_privileged_workloads: false,
            shutdown_grace_seconds: 30,
        }
    }
}

// ── Logging ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingSpec {
    /// Log level: `trace`, `debug`, `info`, `warn`, `error`.
    pub level: String,
    /// Log format: `text` (human-readable) or `json` (structured).
    pub format: String,
}

impl Default for LoggingSpec {
    fn default() -> Self {
        Self {
            level: "info".into(),
            format: "text".into(),
        }
    }
}

// ── API ───────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ApiSpec {
    /// TCP listen address for the external gRPC server (e.g. "[::]:50051").
    pub listen: String,
    /// Unix socket path for internal init ↔ api communication.
    pub internal_socket: String,
}

impl Default for ApiSpec {
    fn default() -> Self {
        Self {
            listen: "[::]:50051".into(),
            internal_socket: "/run/katana/internal.sock".into(),
        }
    }
}

// ── Storage ───────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct StorageSpec {
    /// Block device holding the STATE partition (e.g. "/dev/vda").
    pub state_device: Option<String>,
    /// Block device holding operational writable data (e.g. "/dev/vda4").
    pub ephemeral_device: Option<String>,
    /// Base directory for persistent runtime data.
    pub data_dir: String,
}

impl Default for StorageSpec {
    fn default() -> Self {
        Self {
            state_device: None,
            ephemeral_device: None,
            data_dir: "/var/lib/katana".into(),
        }
    }
}

// ── Cluster ───────────────────────────────────────────────────────────────────

/// Cluster-level configuration (join tokens, etcd peers, control-plane endpoint).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ClusterSpec {
    /// Cluster name (informational).
    pub name: Option<String>,
    /// Control-plane endpoint (e.g. "https://192.168.1.10:6443").
    pub endpoint: Option<String>,
    /// CA certificate PEM for the cluster (used when joining).
    pub ca_cert_pem: Option<String>,
    /// Bootstrap token for joining the cluster.
    pub join_token: Option<String>,
    /// Etcd peer URLs for an existing cluster.
    pub etcd_peers: Vec<String>,
}

// ── Workload reservations ─────────────────────────────────────────────────────

/// CPU/memory reserved for system processes (not allocatable to workloads).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct WorkloadReservationSpec {
    /// CPU cores reserved for system (e.g. 0.5).
    pub system_cpu: Option<f64>,
    /// Memory reserved for system in MiB (e.g. 512).
    pub system_memory_mb: Option<u64>,
}

// ── Firewall ──────────────────────────────────────────────────────────────────

/// Host-level nftables firewall configuration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct HostFirewallSpec {
    /// Enable the host nftables firewall (default: false — safe default).
    pub enabled: bool,
    /// Source CIDRs allowed to reach management ports (50051, 9090).
    /// If empty and enabled=true, all sources are allowed (open node).
    pub allowed_management_cidrs: Vec<String>,
}

// ── Discovery ─────────────────────────────────────────────────────────────────

/// Node discovery configuration (register with a rendezvous endpoint so
/// multi-node operations can discover peers automatically).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct DiscoveryConfig {
    /// gRPC endpoint of the discovery rendezvous service.
    pub rendezvous_endpoint: String,
    /// Shared cluster ID used to scope discovery to a specific cluster.
    pub cluster_id: String,
    /// Registration TTL in seconds (default 1800).
    pub ttl_secs: Option<u32>,
}

// ── Events sink ───────────────────────────────────────────────────────────────

/// Configuration for forwarding machine events to an external gRPC endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct EventsSinkConfig {
    /// gRPC endpoint to forward events to (e.g. "https://siem.example.com:9090").
    pub endpoint: String,
    /// Optional PEM-encoded CA certificate for verifying the sink's TLS cert.
    pub tls_ca_cert_pem: Option<String>,
}

// ── Parsing ────────────────────────────────────────────────────────────────────

/// Parse a (potentially multi-document) YAML string into a `MachineConfig`.
///
/// Documents separated by `---` are deep-merged: later documents override
/// scalar values and lists, but mappings are recursively merged so that
/// a partial overlay document doesn't wipe unmentioned sibling keys.
pub fn parse_machine_config(yaml: &str) -> Result<MachineConfig, ConfigError> {
    Ok(parse_machine_config_with_report(yaml)?.config)
}

pub fn parse_machine_config_with_report(
    yaml: &str,
) -> Result<NormalizedMachineConfig, ConfigError> {
    normalize_machine_config(yaml, false)
}

/// During first boot, an explicit install request must never fall through to
/// the config-only reboot path. Check the merged document before Option maps
/// an explicit null to the same value as an omitted field.
pub fn parse_maintenance_machine_config(yaml: &str) -> Result<MachineConfig, ConfigError> {
    Ok(normalize_machine_config(yaml, true)?.config)
}

fn normalize_machine_config(
    yaml: &str,
    maintenance: bool,
) -> Result<NormalizedMachineConfig, ConfigError> {
    // Split on document boundaries.  We accept both `\n---\n` and `---\n` at
    // the start of a line so that the first document needn't be preceded by `---`.
    let raw_parts: Vec<&str> = yaml.split("\n---").collect();

    let parts: Vec<&str> = raw_parts
        .iter()
        .map(|s| s.trim_start_matches('-').trim())
        .filter(|s| !s.is_empty())
        .collect();

    if parts.is_empty() {
        let config = MachineConfig {
            api_version: Some(CURRENT_API_VERSION.into()),
            kind: Some(CURRENT_KIND.into()),
            ..Default::default()
        };
        let mut migration = ConfigMigrationReport::new(None);
        migration.change(
            "$",
            "default",
            "empty MachineConfig normalized to current apiVersion/kind",
        );
        return Ok(NormalizedMachineConfig { config, migration });
    }

    let mut merged: serde_yaml::Value = serde_yaml::from_str(parts[0])?;

    for part in &parts[1..] {
        let overlay: serde_yaml::Value = serde_yaml::from_str(part)?;
        deep_merge(&mut merged, overlay);
    }

    if merged.get("version").is_some()
        || merged
            .get("machine")
            .and_then(|machine| machine.get("type"))
            .is_some()
    {
        return Err(ConfigError::Validation(
            "initial provisioning documents require ApplyConfiguration".into(),
        ));
    }
    if maintenance
        && (merged.get("install").is_some()
            || merged
                .get("machine")
                .and_then(|machine| machine.get("install"))
                .is_some_and(serde_yaml::Value::is_null))
    {
        return Err(ConfigError::Validation(
            "expected a machine.install mapping".into(),
        ));
    }
    let migration = migrate_machine_config_value(&mut merged);
    Ok(NormalizedMachineConfig {
        config: serde_yaml::from_value(merged)?,
        migration,
    })
}

#[derive(Debug, Clone)]
pub struct NormalizedMachineConfig {
    pub config: MachineConfig,
    pub migration: ConfigMigrationReport,
}

/// Load, parse, validate, and fingerprint a machine config document.
pub fn load_machine_config(path: impl AsRef<Path>) -> Result<LoadedMachineConfig, ConfigError> {
    let path = path.as_ref();
    let raw_yaml = std::fs::read_to_string(path)?;
    let normalized = parse_machine_config_with_report(&raw_yaml)?;
    let config = normalized.config;
    let warnings = validate(&config)?;
    Ok(LoadedMachineConfig {
        path: path.to_path_buf(),
        sha256: machine_config_sha256(&raw_yaml),
        raw_yaml,
        config,
        migration: normalized.migration,
        warnings,
    })
}

/// Load the canonical machine config from `/etc/katana/config.yaml`.
pub fn load_canonical_machine_config() -> Result<LoadedMachineConfig, ConfigError> {
    load_machine_config(MACHINE_CONFIG_PATH)
}

/// Load a machine config if present; otherwise return a validated default.
///
/// This is intended for live/maintenance boot paths where the node may not have
/// received operator configuration yet.
pub fn load_machine_config_or_default(
    path: impl AsRef<Path>,
) -> Result<LoadedMachineConfig, ConfigError> {
    let path = path.as_ref();
    match load_machine_config(path) {
        Ok(loaded) => Ok(loaded),
        Err(ConfigError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
            let raw_yaml = String::new();
            let normalized = parse_machine_config_with_report("")?;
            let config = normalized.config;
            let warnings = validate(&config)?;
            Ok(LoadedMachineConfig {
                path: path.to_path_buf(),
                sha256: machine_config_sha256(&raw_yaml),
                raw_yaml,
                config,
                migration: normalized.migration,
                warnings,
            })
        }
        Err(e) => Err(e),
    }
}

fn migrate_machine_config_value(value: &mut serde_yaml::Value) -> ConfigMigrationReport {
    let from = mapping_get_str(value, "apiVersion").map(str::to_string);
    let mut report = ConfigMigrationReport::new(from.clone());

    for step in machine_config_migration_registry() {
        (step.apply)(value, &mut report);
    }

    report
}

#[derive(Debug, Clone, Copy)]
pub struct MachineConfigMigrationStep {
    pub id: &'static str,
    pub from: &'static str,
    pub to: &'static str,
    pub description: &'static str,
    apply: fn(&mut serde_yaml::Value, &mut ConfigMigrationReport),
}

pub fn machine_config_migration_registry() -> &'static [MachineConfigMigrationStep] {
    &[
        MachineConfigMigrationStep {
            id: "v1alpha1.normalize-type-meta",
            from: "*",
            to: CURRENT_API_VERSION,
            description: "normalize MachineConfig apiVersion and kind",
            apply: migrate_type_meta,
        },
        MachineConfigMigrationStep {
            id: "v1alpha1.legacy-security",
            from: "*",
            to: CURRENT_API_VERSION,
            description: "rename legacy machine.pki to machine.security",
            apply: migrate_legacy_security,
        },
        MachineConfigMigrationStep {
            id: "v1alpha1.legacy-install",
            from: "*",
            to: CURRENT_API_VERSION,
            description: "rename legacy install public key fields",
            apply: migrate_legacy_install,
        },
        MachineConfigMigrationStep {
            id: "v1alpha1.legacy-factory",
            from: "*",
            to: CURRENT_API_VERSION,
            description: "move legacy factory fields into schematic contract",
            apply: migrate_legacy_factory,
        },
        MachineConfigMigrationStep {
            id: "v1alpha1.unsupported-version-warning",
            from: "*",
            to: CURRENT_API_VERSION,
            description: "warn when an unknown apiVersion was normalized best-effort",
            apply: migrate_unsupported_version_warning,
        },
    ]
}

fn migrate_type_meta(value: &mut serde_yaml::Value, report: &mut ConfigMigrationReport) {
    let from = report.from_api_version.clone();
    if !matches!(from.as_deref(), Some(CURRENT_API_VERSION)) {
        mapping_set_str(value, "apiVersion", CURRENT_API_VERSION);
        report.step("v1alpha1.normalize-type-meta");
        report.change(
            "apiVersion",
            "set",
            format!(
                "normalized apiVersion from {} to {CURRENT_API_VERSION}",
                from.as_deref().unwrap_or("<missing>")
            ),
        );
    }

    let kind = mapping_get_str(value, "kind").map(str::to_string);
    if !matches!(kind.as_deref(), Some(CURRENT_KIND)) {
        mapping_set_str(value, "kind", CURRENT_KIND);
        report.step("v1alpha1.normalize-type-meta");
        report.change(
            "kind",
            "set",
            format!(
                "normalized kind from {} to {CURRENT_KIND}",
                kind.as_deref().unwrap_or("<missing>")
            ),
        );
    }
}

fn migrate_legacy_security(value: &mut serde_yaml::Value, report: &mut ConfigMigrationReport) {
    if let Some(machine) = mapping_get_mut(value, "machine") {
        if mapping_move(machine, "pki", "security") {
            report.step("v1alpha1.legacy-security");
            report.change(
                "machine.pki",
                "rename",
                "renamed legacy machine.pki to machine.security",
            );
        }
    }
}

fn migrate_legacy_install(value: &mut serde_yaml::Value, report: &mut ConfigMigrationReport) {
    if let Some(machine) = mapping_get_mut(value, "machine") {
        if let Some(install) = mapping_get_mut(machine, "install") {
            if mapping_move(install, "public_key", "image_public_key") {
                report.step("v1alpha1.legacy-install");
                report.change(
                    "machine.install.public_key",
                    "rename",
                    "renamed legacy install public_key to image_public_key",
                );
            }
            if mapping_move(install, "publicKey", "image_public_key") {
                report.step("v1alpha1.legacy-install");
                report.change(
                    "machine.install.publicKey",
                    "rename",
                    "renamed legacy install publicKey to image_public_key",
                );
            }
        }
    }
}

fn migrate_legacy_factory(value: &mut serde_yaml::Value, report: &mut ConfigMigrationReport) {
    if let Some(machine) = mapping_get_mut(value, "machine") {
        if let Some(factory) = mapping_get_mut(machine, "factory") {
            let mut schematic_updates = Vec::new();
            for (legacy, current) in [
                ("schematic_id", "id"),
                ("schematicId", "id"),
                ("architecture", "architecture"),
                ("platform", "platform"),
                ("boot_model", "boot_model"),
                ("bootModel", "boot_model"),
            ] {
                if let Some(value) = mapping_remove(factory, legacy) {
                    schematic_updates.push((legacy.to_string(), current.to_string(), value));
                }
            }
            if !schematic_updates.is_empty() {
                let schematic = mapping_get_or_insert_mapping(factory, "schematic");
                for (legacy, current, value) in schematic_updates {
                    mapping_insert_value(schematic, &current, value);
                    report.step("v1alpha1.legacy-factory");
                    report.change(
                        format!("machine.factory.{legacy}"),
                        "move",
                        format!(
                            "moved legacy factory field to machine.factory.schematic.{current}"
                        ),
                    );
                }
            }
            if mapping_move(factory, "installerImage", "installer_image") {
                report.step("v1alpha1.legacy-factory");
                report.change(
                    "machine.factory.installerImage",
                    "rename",
                    "renamed legacy installerImage to installer_image",
                );
            }
            if mapping_move(factory, "bootAssetsUrl", "boot_assets_url") {
                report.step("v1alpha1.legacy-factory");
                report.change(
                    "machine.factory.bootAssetsUrl",
                    "rename",
                    "renamed legacy bootAssetsUrl to boot_assets_url",
                );
            }
        }
    }
}

fn migrate_unsupported_version_warning(
    _value: &mut serde_yaml::Value,
    report: &mut ConfigMigrationReport,
) {
    if report
        .from_api_version
        .as_deref()
        .is_some_and(|version| !SUPPORTED_API_VERSIONS.contains(&version))
    {
        report.step("v1alpha1.unsupported-version-warning");
        report.warn(format!(
            "parsed unsupported apiVersion {:?} through best-effort migration",
            report.from_api_version
        ));
    }
}

fn mapping_get_str<'a>(value: &'a serde_yaml::Value, key: &str) -> Option<&'a str> {
    match value {
        serde_yaml::Value::Mapping(map) => map
            .get(serde_yaml::Value::String(key.into()))
            .and_then(serde_yaml::Value::as_str),
        _ => None,
    }
}

fn mapping_get_mut<'a>(
    value: &'a mut serde_yaml::Value,
    key: &str,
) -> Option<&'a mut serde_yaml::Value> {
    match value {
        serde_yaml::Value::Mapping(map) => map.get_mut(serde_yaml::Value::String(key.into())),
        _ => None,
    }
}

fn mapping_set_str(value: &mut serde_yaml::Value, key: &str, new_value: &str) {
    let serde_yaml::Value::Mapping(map) = value else {
        return;
    };
    map.insert(
        serde_yaml::Value::String(key.into()),
        serde_yaml::Value::String(new_value.into()),
    );
}

fn mapping_remove(value: &mut serde_yaml::Value, key: &str) -> Option<serde_yaml::Value> {
    match value {
        serde_yaml::Value::Mapping(map) => map.remove(serde_yaml::Value::String(key.into())),
        _ => None,
    }
}

fn mapping_insert_value(value: &mut serde_yaml::Value, key: &str, new_value: serde_yaml::Value) {
    let serde_yaml::Value::Mapping(map) = value else {
        return;
    };
    map.insert(serde_yaml::Value::String(key.into()), new_value);
}

fn mapping_move(value: &mut serde_yaml::Value, old_key: &str, new_key: &str) -> bool {
    let Some(old_value) = mapping_remove(value, old_key) else {
        return false;
    };
    mapping_insert_value(value, new_key, old_value);
    true
}

fn mapping_get_or_insert_mapping<'a>(
    value: &'a mut serde_yaml::Value,
    key: &str,
) -> &'a mut serde_yaml::Value {
    let serde_yaml::Value::Mapping(map) = value else {
        *value = serde_yaml::Value::Mapping(Default::default());
        return mapping_get_or_insert_mapping(value, key);
    };
    map.entry(serde_yaml::Value::String(key.into()))
        .or_insert_with(|| serde_yaml::Value::Mapping(Default::default()))
}

/// Load the canonical machine config if present, otherwise return defaults.
pub fn load_canonical_machine_config_or_default() -> Result<LoadedMachineConfig, ConfigError> {
    load_machine_config_or_default(MACHINE_CONFIG_PATH)
}

pub fn machine_config_sha256(yaml: &str) -> String {
    hex::encode(Sha256::digest(yaml.as_bytes()))
}

/// Recursively merge `overlay` into `base`.
/// Mappings are merged key-by-key; all other types (scalars, sequences)
/// are replaced by the overlay value.
fn deep_merge(base: &mut serde_yaml::Value, overlay: serde_yaml::Value) {
    match overlay {
        serde_yaml::Value::Mapping(o) => {
            if let serde_yaml::Value::Mapping(b) = base {
                for (k, v) in o {
                    match b.get_mut(&k) {
                        Some(existing) if existing.is_mapping() && v.is_mapping() => {
                            deep_merge(existing, v);
                        }
                        Some(slot) => *slot = v,
                        None => {
                            b.insert(k, v);
                        }
                    }
                }
            } else {
                *base = serde_yaml::Value::Mapping(o);
            }
        }
        other => *base = other,
    }
}

// ── Validation ────────────────────────────────────────────────────────────────

/// Validate a parsed `MachineConfig`.
///
/// Returns a list of non-fatal warnings on success, or a `ConfigError` for
/// any fatal validation failure.
pub fn validate(config: &MachineConfig) -> Result<Vec<String>, ConfigError> {
    let mut warnings = Vec::new();

    if let Some(ref version) = config.api_version {
        if !SUPPORTED_API_VERSIONS.contains(&version.as_str()) {
            warnings.push(format!(
                "unknown apiVersion — supported: {:?}",
                SUPPORTED_API_VERSIONS
            ));
        }
    }

    let spec = &config.machine;

    if let Some(install) = &spec.install {
        if install.disk.trim().is_empty() || install.disk.chars().any(char::is_control) {
            return Err(ConfigError::Validation(
                "machine.install.disk must not be empty or contain control characters".into(),
            ));
        }
        let image = install.image.as_deref().map(str::trim).unwrap_or("");
        if !image.is_empty() {
            let key = install
                .image_public_key
                .as_deref()
                .map(str::trim)
                .unwrap_or("");
            if key.len() != 64 || !key.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(ConfigError::Validation(
                    "machine.install.image_public_key must be a 32-byte Ed25519 public key encoded as hex when machine.install.image is set"
                        .into(),
                ));
            }
        } else if install.image_public_key.is_some() {
            warnings.push(
                "machine.install.image_public_key is set without machine.install.image — key will be ignored until an installer image is selected"
                    .into(),
            );
        }
        if let Some(expected) = install.schematic_id.as_deref().map(str::trim) {
            if expected.len() != 64 || !expected.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(ConfigError::Validation(
                    "machine.install.schematic_id must be a 64-character SHA-256 hex schematic ID"
                        .into(),
                ));
            }
        }
        if let Some(factory_image) = spec.factory.installer_image.as_deref().map(str::trim) {
            if !factory_image.is_empty()
                && install
                    .image
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|image| image != factory_image)
            {
                warnings.push(
                    "machine.install.image differs from machine.factory.installer_image — installer parity is not guaranteed"
                        .into(),
                );
            }
        }
    }

    if let Some(schematic) = &spec.factory.schematic {
        if let Some(id) = schematic.id.as_deref().map(str::trim) {
            if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(ConfigError::Validation(
                    "machine.factory.schematic.id must be a 64-character SHA-256 hex schematic ID"
                        .into(),
                ));
            }
            if let Some(install) = &spec.install {
                if let Some(install_id) = install.schematic_id.as_deref().map(str::trim) {
                    if install_id != id {
                        warnings.push(
                            "machine.install.schematic_id differs from machine.factory.schematic.id — live/install artifacts may not share one schematic"
                                .into(),
                        );
                    }
                }
            }
        }
        for (field, value) in [
            ("architecture", schematic.architecture.as_deref()),
            ("platform", schematic.platform.as_deref()),
            ("boot_model", schematic.boot_model.as_deref()),
        ] {
            if value.is_some_and(|value| value.trim().is_empty()) {
                return Err(ConfigError::Validation(format!(
                    "machine.factory.schematic.{field} must not be empty"
                )));
            }
        }
    }
    for (field, value) in [
        ("version", spec.factory.version.as_deref()),
        ("base_url", spec.factory.base_url.as_deref()),
        ("boot_assets_url", spec.factory.boot_assets_url.as_deref()),
        ("installer_image", spec.factory.installer_image.as_deref()),
        ("variant", spec.factory.variant.as_deref()),
    ] {
        if value.is_some_and(|value| value.trim().is_empty()) {
            return Err(ConfigError::Validation(format!(
                "machine.factory.{field} must not be empty"
            )));
        }
    }
    if let Some(variant) = spec.factory.variant.as_deref() {
        if !matches!(variant, "production" | "debug") {
            return Err(ConfigError::Validation(
                "machine.factory.variant must be 'production' or 'debug'".into(),
            ));
        }
        if variant == "debug" {
            warnings.push(
                "machine.factory.variant=debug is not production no-shell media and must not be signed as production"
                    .into(),
            );
        }
    }
    if let Some(lock) = &spec.factory.lock {
        for (field, value) in [
            ("boot_assets_digest", lock.boot_assets_digest.as_deref()),
            (
                "installer_manifest_digest",
                lock.installer_manifest_digest.as_deref(),
            ),
            (
                "extension_catalog_digest",
                lock.extension_catalog_digest.as_deref(),
            ),
        ] {
            if let Some(value) = value {
                validate_sha256_digest(value).map_err(|error| {
                    ConfigError::Validation(format!("machine.factory.lock.{field}: {error}"))
                })?;
            }
        }
        for (name, artifact) in &lock.artifacts {
            if name.trim().is_empty() {
                return Err(ConfigError::Validation(
                    "machine.factory.lock.artifacts keys must not be empty".into(),
                ));
            }
            if artifact
                .reference
                .as_deref()
                .is_some_and(|value| value.trim().is_empty())
            {
                return Err(ConfigError::Validation(format!(
                    "machine.factory.lock.artifacts[{name}].reference must not be empty"
                )));
            }
            if let Some(digest) = artifact.digest.as_deref() {
                validate_sha256_digest(digest).map_err(|error| {
                    ConfigError::Validation(format!(
                        "machine.factory.lock.artifacts[{name}].digest: {error}"
                    ))
                })?;
            }
        }
    }

    // Hostname
    if let Some(hostname) = &spec.hostname {
        if hostname.is_empty() {
            return Err(ConfigError::Validation("hostname cannot be empty".into()));
        }
        if hostname.len() > 253 {
            return Err(ConfigError::Validation(
                "hostname too long (max 253 characters)".into(),
            ));
        }
        for label in hostname.split('.') {
            if label.is_empty() || label.len() > 63 {
                return Err(ConfigError::Validation(format!(
                    "invalid hostname label {label:?} (each label must be 1–63 chars)"
                )));
            }
            if !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                return Err(ConfigError::Validation(format!(
                    "invalid hostname label {label:?} (only [a-z0-9-] allowed)"
                )));
            }
        }
    }

    // Network interfaces
    for (index, iface) in spec.network.interfaces.iter().enumerate() {
        if iface.name.trim().is_empty() {
            let has_match = iface.match_.as_ref().is_some_and(|m| {
                m.name.as_deref().is_some_and(|v| !v.trim().is_empty())
                    || m.mac.as_deref().is_some_and(|v| !v.trim().is_empty())
                    || m.driver.as_deref().is_some_and(|v| !v.trim().is_empty())
                    || m.bus_path.as_deref().is_some_and(|v| !v.trim().is_empty())
            });
            if !has_match {
                return Err(ConfigError::Validation(
                    "network interface name cannot be empty unless match criteria are set".into(),
                ));
            }
        }

        if let Some(link_match) = &iface.match_ {
            validate_link_match(&iface.name, link_match)?;
        }

        if let Some(mtu) = iface.mtu {
            if !(576..=9216).contains(&mtu) {
                return Err(ConfigError::Validation(format!(
                    "interface {}: mtu {mtu} outside supported range 576..=9216",
                    iface.name
                )));
            }
        }

        if iface.dhcp && !iface.addresses.is_empty() {
            warnings.push(format!(
                "machine.network.interfaces[{index}]: both dhcp=true and static addresses set — dhcp takes precedence"
            ));
        }

        for addr in &iface.addresses {
            validate_cidr(addr).map_err(|e| {
                ConfigError::Validation(format!("interface {}: address {addr:?}: {e}", iface.name))
            })?;
        }

        for route in &iface.routes {
            validate_cidr(&route.network).map_err(|e| {
                ConfigError::Validation(format!(
                    "interface {}: route network {:?}: {e}",
                    iface.name, route.network
                ))
            })?;
            route.gateway.parse::<std::net::IpAddr>().map_err(|_| {
                ConfigError::Validation(format!(
                    "interface {}: route gateway {:?} is not a valid IP address",
                    iface.name, route.gateway
                ))
            })?;
        }

        for vlan in &iface.vlans {
            if vlan.id == 0 || vlan.id > 4094 {
                return Err(ConfigError::Validation(format!(
                    "interface {}: VLAN id {} outside valid range 1..=4094",
                    iface.name, vlan.id
                )));
            }
            for addr in &vlan.addresses {
                validate_cidr(addr).map_err(|e| {
                    ConfigError::Validation(format!(
                        "interface {} vlan {}: address {addr:?}: {e}",
                        iface.name, vlan.id
                    ))
                })?;
            }
        }

        if let Some(bond) = &iface.bond {
            if bond.interfaces.is_empty() {
                return Err(ConfigError::Validation(format!(
                    "interface {}: bond requires at least one member interface",
                    iface.name
                )));
            }
            for member in &bond.interfaces {
                if member.trim().is_empty() {
                    return Err(ConfigError::Validation(format!(
                        "interface {}: bond member name cannot be empty",
                        iface.name
                    )));
                }
            }
        }
    }

    // Nameservers
    for ns in &spec.network.nameservers {
        ns.parse::<std::net::IpAddr>().map_err(|_| {
            ConfigError::Validation(format!("nameserver {ns:?} is not a valid IP address"))
        })?;
    }

    crate::network_control::validate_search_domains(&spec.network.search_domains)
        .map_err(|message| ConfigError::Validation(message.into()))?;

    // Log level
    if !matches!(
        spec.logging.level.as_str(),
        "trace" | "debug" | "info" | "warn" | "error"
    ) {
        return Err(ConfigError::Validation(format!(
            "invalid log level {:?} — must be one of: trace, debug, info, warn, error",
            spec.logging.level
        )));
    }

    // Log format
    if !matches!(spec.logging.format.as_str(), "text" | "json") {
        return Err(ConfigError::Validation(format!(
            "invalid log format {:?} — must be 'text' or 'json'",
            spec.logging.format
        )));
    }

    // Cert SANs — must be non-empty strings
    for san in &spec.security.cert_sans {
        if san.trim().is_empty() {
            return Err(ConfigError::Validation(
                "cert_sans must not contain empty strings".into(),
            ));
        }
    }

    if spec.extensions.allow_unsigned {
        warnings.push(
            "machine.extensions.allow_unsigned=true disables signed extension provenance checks"
                .into(),
        );
    }
    for (index, extension) in spec.extensions.items.iter().enumerate() {
        if extension.name.trim().is_empty() {
            return Err(ConfigError::Validation(
                "machine.extensions.items[].name must not be empty".into(),
            ));
        }
        for (field, value) in [
            ("image", extension.image.as_deref()),
            ("digest", extension.digest.as_deref()),
            ("version", extension.version.as_deref()),
        ] {
            if value.is_some_and(|value| value.trim().is_empty()) {
                return Err(ConfigError::Validation(format!(
                    "machine.extensions.items[].{field} must not be empty"
                )));
            }
        }
        if extension.digest.is_none() {
            warnings.push(format!(
                "machine.extensions.items[{index}] has no digest pin"
            ));
        }
    }

    if spec.runtime.default_runtime != "kata" {
        return Err(ConfigError::Validation(
            "machine.runtime.default_runtime must be \"kata\" (Dragonball)".into(),
        ));
    }
    if spec.runtime.shutdown_grace_seconds == 0 {
        return Err(ConfigError::Validation(
            "machine.runtime.shutdown_grace_seconds must be > 0".into(),
        ));
    }
    if spec
        .sysctls
        .iter()
        .any(|(key, value)| key.replace('.', "/") == "kernel/ctrl-alt-del" && value.trim() != "0")
    {
        warnings.push("kernel.ctrl-alt-del is disabled by PID 1 and cannot be overridden".into());
    }
    if spec
        .runtime
        .reserved_cpu
        .is_some_and(|reserved| reserved.is_sign_negative())
    {
        return Err(ConfigError::Validation(
            "machine.runtime.reserved_cpu must be >= 0".into(),
        ));
    }
    if spec
        .runtime
        .overcommit
        .is_some_and(|overcommit| overcommit <= 0.0)
    {
        return Err(ConfigError::Validation(
            "machine.runtime.overcommit must be > 0".into(),
        ));
    }
    let health = &spec.upgrade.health_policy;
    if health
        .min_uptime_secs
        .zip(health.timeout_secs)
        .is_some_and(|(min_uptime, timeout)| min_uptime > timeout)
    {
        return Err(ConfigError::Validation(
            "machine.upgrade.health_policy.min_uptime_secs must be <= timeout_secs".into(),
        ));
    }
    if !health.require_api && !health.require_runtime && !health.require_network {
        warnings.push(
            "machine.upgrade.health_policy has no required gates; A/B boot confirmation may be too permissive"
                .into(),
        );
    }

    Ok(warnings)
}

fn validate_link_match(
    interface_name: &str,
    link_match: &LinkMatchSpec,
) -> Result<(), ConfigError> {
    if [
        link_match.name.as_deref(),
        link_match.mac.as_deref(),
        link_match.driver.as_deref(),
        link_match.bus_path.as_deref(),
    ]
    .iter()
    .flatten()
    .all(|value| value.trim().is_empty())
    {
        return Err(ConfigError::Validation(format!(
            "interface {interface_name}: match criteria cannot be empty"
        )));
    }

    if let Some(mac) = &link_match.mac {
        validate_mac_address(mac).map_err(|e| {
            ConfigError::Validation(format!(
                "interface {interface_name}: match.mac {mac:?}: {e}"
            ))
        })?;
    }

    Ok(())
}

fn validate_mac_address(mac: &str) -> Result<(), &'static str> {
    let parts: Vec<&str> = mac.split(':').collect();
    if parts.len() != 6 {
        return Err("must contain 6 colon-separated octets");
    }
    if !parts
        .iter()
        .all(|part| part.len() == 2 && part.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return Err("must use two hexadecimal characters per octet");
    }
    Ok(())
}

/// Returns the current schema version string.
pub fn schema_version() -> &'static str {
    CURRENT_API_VERSION
}

/// A single difference between two configs.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ConfigDiff {
    pub path: String,
    pub from: String,
    pub to: String,
}

/// Compute a human-readable diff between two configs.
/// Returns a list of (path, from_value, to_value) tuples for changed fields.
pub fn diff(current: &MachineConfig, proposed: &MachineConfig) -> Vec<ConfigDiff> {
    let current_val = serde_json::to_value(current).unwrap_or_default();
    let proposed_val = serde_json::to_value(proposed).unwrap_or_default();
    let mut diffs = Vec::new();
    diff_values("", &current_val, &proposed_val, &mut diffs);
    diffs
}

fn diff_values(
    path: &str,
    a: &serde_json::Value,
    b: &serde_json::Value,
    out: &mut Vec<ConfigDiff>,
) {
    match (a, b) {
        (serde_json::Value::Object(ma), serde_json::Value::Object(mb)) => {
            let mut all_keys: std::collections::BTreeSet<&String> = ma.keys().collect();
            all_keys.extend(mb.keys());
            for key in all_keys {
                let child_path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match (ma.get(key), mb.get(key)) {
                    (Some(av), Some(bv)) => diff_values(&child_path, av, bv, out),
                    (Some(av), None) => out.push(ConfigDiff {
                        path: child_path,
                        from: av.to_string(),
                        to: "(removed)".into(),
                    }),
                    (None, Some(bv)) => out.push(ConfigDiff {
                        path: child_path,
                        from: "(absent)".into(),
                        to: bv.to_string(),
                    }),
                    (None, None) => {}
                }
            }
        }
        (av, bv) if av != bv => {
            out.push(ConfigDiff {
                path: path.to_string(),
                from: av.to_string(),
                to: bv.to_string(),
            });
        }
        _ => {}
    }
}

/// Parse and validate a CIDR string (e.g. "192.168.1.0/24").
fn validate_cidr(s: &str) -> Result<(), String> {
    let Some((addr, prefix)) = s.split_once('/') else {
        return Err(format!(
            "missing prefix length — use CIDR notation (e.g. {s}/24)"
        ));
    };
    addr.parse::<std::net::IpAddr>()
        .map_err(|_| format!("invalid IP address {addr:?}"))?;
    let bits: u8 = prefix
        .parse()
        .map_err(|_| format!("invalid prefix length {prefix:?}"))?;
    let max = if addr.contains(':') { 128 } else { 32 };
    if bits > max {
        return Err(format!("prefix length {bits} exceeds maximum {max}"));
    }
    Ok(())
}

fn validate_sha256_digest(value: &str) -> Result<(), String> {
    let digest = value
        .strip_prefix("sha256:")
        .ok_or_else(|| "must use sha256:<64 hex> format".to_string())?;
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("must use sha256:<64 hex> format".into());
    }
    Ok(())
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provisioning_config_cannot_enter_the_legacy_install_path() {
        for version in ["version: v1alpha1\n", ""] {
            let err = parse_machine_config(&format!(
                "{version}machine:\n  type: worker\n  install:\n    disk: /dev/sda\n"
            ))
            .unwrap_err();
            assert!(err.to_string().contains("ApplyConfiguration"));
        }
    }

    #[test]
    fn parse_minimal_config() {
        let yaml = r#"
apiVersion: katana.io/v1alpha1
kind: MachineConfig
machine:
  hostname: test-node
  network:
    nameservers: ["1.1.1.1", "8.8.8.8"]
  time:
    servers: ["pool.ntp.org"]
"#;
        let cfg = parse_machine_config(yaml).unwrap();
        assert_eq!(cfg.api_version.as_deref(), Some("katana.io/v1"));
        assert_eq!(cfg.machine.hostname.as_deref(), Some("test-node"));
        assert_eq!(cfg.machine.network.nameservers, ["1.1.1.1", "8.8.8.8"]);
        assert_eq!(cfg.machine.time.servers, ["pool.ntp.org"]);
    }

    #[test]
    fn multi_doc_deep_merge() {
        let yaml = r#"
machine:
  hostname: base-node
  logging:
    level: info
---
machine:
  logging:
    level: debug
"#;
        let cfg = parse_machine_config(yaml).unwrap();
        // hostname from first doc preserved
        assert_eq!(cfg.machine.hostname.as_deref(), Some("base-node"));
        // logging.level overridden by second doc
        assert_eq!(cfg.machine.logging.level, "debug");
    }

    #[test]
    fn migration_normalizes_legacy_factory_and_install_fields() {
        let yaml = r#"
apiVersion: katana.io/v1alpha1
machine:
  install:
    disk: /dev/sda
    image: factory.example.com/installer/abc:v1.0.0
    public_key: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
  factory:
    schematic_id: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
    architecture: amd64
    platform: metal
    bootModel: uki-v1
    installerImage: factory.example.com/installer/abc:v1.0.0
"#;

        let normalized = parse_machine_config_with_report(yaml).unwrap();

        assert!(normalized.migration.normalized);
        assert!(normalized
            .migration
            .applied_steps
            .iter()
            .any(|step| step == "v1alpha1.normalize-type-meta"));
        assert!(normalized
            .migration
            .applied_steps
            .iter()
            .any(|step| step == "v1alpha1.legacy-install"));
        assert!(normalized
            .migration
            .applied_steps
            .iter()
            .any(|step| step == "v1alpha1.legacy-factory"));
        assert_eq!(
            normalized.config.api_version.as_deref(),
            Some(CURRENT_API_VERSION)
        );
        assert_eq!(normalized.config.kind.as_deref(), Some(CURRENT_KIND));
        assert_eq!(
            normalized
                .config
                .machine
                .install
                .as_ref()
                .and_then(|install| install.image_public_key.as_deref()),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            normalized
                .config
                .machine
                .factory
                .schematic
                .as_ref()
                .and_then(|schematic| schematic.id.as_deref()),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        assert_eq!(
            normalized.config.machine.factory.installer_image.as_deref(),
            Some("factory.example.com/installer/abc:v1.0.0")
        );
        assert!(validate(&normalized.config).is_ok());
    }

    #[test]
    fn migration_accepts_supported_legacy_api_versions_without_unknown_warning() {
        let yaml = r#"
apiVersion: katana.io/v1beta1
kind: MachineConfig
machine:
  hostname: beta-node
"#;

        let normalized = parse_machine_config_with_report(yaml).unwrap();

        assert_eq!(
            normalized.config.api_version.as_deref(),
            Some(CURRENT_API_VERSION)
        );
        assert!(normalized
            .migration
            .warnings
            .iter()
            .all(|warning| !warning.contains("unsupported apiVersion")));
    }

    #[test]
    fn canonical_v1_does_not_report_type_meta_migration() {
        let yaml = r#"
apiVersion: katana.io/v1
kind: MachineConfig
machine:
  hostname: stable-node
"#;

        let normalized = parse_machine_config_with_report(yaml).unwrap();

        assert_eq!(
            normalized.config.api_version.as_deref(),
            Some("katana.io/v1")
        );
        assert!(!normalized
            .migration
            .applied_steps
            .iter()
            .any(|step| step == "v1alpha1.normalize-type-meta"));
    }

    #[test]
    fn search_only_configuration_allows_dhcp_but_rejects_resolver_directives() {
        let mut cfg = MachineConfig::default();
        cfg.machine.network.search_domains = vec!["cluster.local.".into()];
        assert!(validate(&cfg).is_ok());
        for domain in ["example.org\nnameserver 192.0.2.2", "two words", "a..b"] {
            cfg.machine.network.search_domains = vec![domain.into()];
            assert!(validate(&cfg).is_err());
        }
    }

    #[test]
    fn validate_invalid_hostname() {
        let mut cfg = MachineConfig::default();
        cfg.machine.hostname = Some("not valid!".into());
        assert!(validate(&cfg).is_err());
    }

    #[test]
    fn default_runtime_requires_dragonball() {
        let mut cfg = MachineConfig::default();
        assert!(validate(&cfg).is_ok());
        cfg.machine.runtime.default_runtime = "runc".into();
        let error = validate(&cfg).unwrap_err();
        assert!(error
            .to_string()
            .contains("machine.runtime.default_runtime"));
    }

    #[test]
    fn shutdown_grace_defaults_to_thirty_seconds_and_accepts_configuration() {
        let old: RuntimePolicySpec = serde_yaml::from_str("default_runtime: kata").unwrap();
        assert_eq!(old.shutdown_grace_seconds, 30);
        let new: RuntimePolicySpec = serde_yaml::from_str("shutdown_grace_seconds: 90").unwrap();
        assert_eq!(new.shutdown_grace_seconds, 90);
        let mut config = MachineConfig::default();
        config.machine.runtime.shutdown_grace_seconds = 0;
        assert!(validate(&config)
            .unwrap_err()
            .to_string()
            .contains("shutdown_grace_seconds"));
    }

    #[test]
    fn validate_bad_cidr() {
        let mut cfg = MachineConfig::default();
        cfg.machine.network.interfaces.push(InterfaceSpec {
            name: "eth0".into(),
            match_: None,
            addresses: vec!["192.168.1.10".into()], // missing /prefix
            routes: vec![],
            dhcp: false,
            mtu: None,
            bond: None,
            vlans: vec![],
            vip: None,
        });
        assert!(validate(&cfg).is_err());
    }

    #[test]
    fn validates_static_interface_config() {
        let mut cfg = MachineConfig::default();
        cfg.machine.network.interfaces.push(InterfaceSpec {
            name: "eth0".into(),
            match_: None,
            addresses: vec!["192.168.1.10/24".into(), "fd00::10/64".into()],
            routes: vec![
                RouteSpec {
                    network: "0.0.0.0/0".into(),
                    gateway: "192.168.1.1".into(),
                    metric: Some(100),
                },
                RouteSpec {
                    network: "::/0".into(),
                    gateway: "fd00::1".into(),
                    metric: Some(100),
                },
            ],
            dhcp: false,
            mtu: Some(1500),
            bond: None,
            vlans: vec![VlanSpec {
                id: 100,
                addresses: vec!["10.100.0.10/24".into()],
            }],
            vip: Some(VipSpec {
                ip: "192.168.1.20".into(),
            }),
        });
        cfg.machine.network.nameservers = vec!["192.168.1.1".into(), "fd00::1".into()];
        cfg.machine.network.routing_rules.push(RoutingRuleSpec {
            from: "192.168.1.0/24".into(),
            table: 100,
            priority: Some(1000),
        });

        assert!(validate(&cfg).is_ok());
    }

    #[test]
    fn validate_invalid_log_level() {
        let mut cfg = MachineConfig::default();
        cfg.machine.logging.level = "verbose".into();
        assert!(validate(&cfg).is_err());
    }

    #[test]
    fn defaults_are_valid() {
        let cfg = MachineConfig::default();
        assert!(validate(&cfg).is_ok());
    }

    #[test]
    fn install_disk_only_is_valid_for_maintenance_bootstrap() {
        let mut cfg = MachineConfig::default();
        cfg.machine.install = Some(InstallConfig {
            disk: "/dev/sda".into(),
            ..Default::default()
        });

        assert!(validate(&cfg).unwrap().is_empty());
    }

    #[test]
    fn install_image_requires_manifest_public_key() {
        let mut cfg = MachineConfig::default();
        cfg.machine.install = Some(InstallConfig {
            disk: "/dev/sda".into(),
            image: Some("factory.example.com/installer/abc:v1.0.0".into()),
            ..Default::default()
        });

        assert!(validate(&cfg)
            .unwrap_err()
            .to_string()
            .contains("machine.install.image_public_key"));
    }

    #[test]
    fn parses_machineconfig_v1_factory_extensions_and_runtime_contract() {
        let schematic_id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let yaml = format!(
            r#"
apiVersion: katana.io/v1
kind: MachineConfig
machine:
  install:
    disk: /dev/sda
    image: factory.example.com/installer/{schematic_id}:v1.0.0
    image_public_key: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
    schematic_id: {schematic_id}
  factory:
    variant: production
    version: v1.0.0
    base_url: https://factory.example.com
    installer_image: factory.example.com/installer/{schematic_id}:v1.0.0
    schematic:
      id: {schematic_id}
      architecture: amd64
      platform: metal
      boot_model: uki-v1
    lock:
      boot_assets_digest: sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa
      installer_manifest_digest: sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb
      extension_catalog_digest: sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc
      artifacts:
        iso:
          reference: https://factory.example.com/iso/{schematic_id}
          digest: sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd
          size: 123
  extensions:
    catalog: https://factory.example.com/version/v1.0.0/extensions/official
    items:
      - name: katana/network-tools
        image: ghcr.io/example/network-tools:v1.0.0
        digest: sha256:abc
        version: v1.0.0
  runtime:
    default_runtime: kata
    nested_compatibility: true
    reserved_cpu: 0.5
    reserved_memory_mib: 512
    overcommit: 1.25
  upgrade:
    healthPolicy:
      require_api: true
      require_runtime: true
      require_network: false
      min_uptime_secs: 10
      timeout_secs: 300
"#
        );

        let cfg = parse_machine_config(&yaml).unwrap();
        let warnings = validate(&cfg).unwrap();

        assert!(warnings.is_empty());
        assert_eq!(
            cfg.machine
                .factory
                .schematic
                .as_ref()
                .and_then(|schematic| schematic.id.as_deref()),
            Some(schematic_id)
        );
        assert_eq!(cfg.machine.factory.version.as_deref(), Some("v1.0.0"));
        assert_eq!(cfg.machine.extensions.items.len(), 1);
        assert_eq!(cfg.machine.runtime.default_runtime, "kata");
        assert_eq!(cfg.machine.runtime.overcommit, Some(1.25));
        assert_eq!(cfg.machine.factory.variant.as_deref(), Some("production"));
        assert_eq!(
            cfg.machine
                .factory
                .lock
                .as_ref()
                .and_then(|lock| lock.artifacts.get("iso"))
                .and_then(|artifact| artifact.digest.as_deref()),
            Some("sha256:dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd")
        );
        assert_eq!(cfg.machine.upgrade.health_policy.timeout_secs, Some(300));
    }

    #[test]
    fn validates_factory_schematic_id_shape() {
        let mut cfg = MachineConfig::default();
        cfg.machine.factory.schematic = Some(FactorySchematicSpec {
            id: Some("not-sha256".into()),
            ..Default::default()
        });

        assert!(validate(&cfg)
            .unwrap_err()
            .to_string()
            .contains("machine.factory.schematic.id"));
    }

    #[test]
    fn warns_when_install_and_factory_schematics_diverge() {
        let id_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let id_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let mut cfg = MachineConfig::default();
        cfg.machine.install = Some(InstallConfig {
            disk: "/dev/sda".into(),
            image: Some("factory.example.com/installer/a:v1.0.0".into()),
            image_public_key: Some(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            ),
            schematic_id: Some(id_a.into()),
            ..Default::default()
        });
        cfg.machine.factory.schematic = Some(FactorySchematicSpec {
            id: Some(id_b.into()),
            ..Default::default()
        });

        let warnings = validate(&cfg).unwrap();
        assert!(warnings
            .iter()
            .any(|warning| warning.contains("install.schematic_id differs")));
    }

    #[test]
    fn validates_factory_lock_digest_shape() {
        let mut cfg = MachineConfig::default();
        cfg.machine.factory.lock = Some(FactoryLockSpec {
            boot_assets_digest: Some("not-a-digest".into()),
            ..Default::default()
        });

        assert!(validate(&cfg)
            .unwrap_err()
            .to_string()
            .contains("machine.factory.lock.boot_assets_digest"));
    }

    #[test]
    fn validates_upgrade_health_policy_timing() {
        let mut cfg = MachineConfig::default();
        cfg.machine.upgrade.health_policy.min_uptime_secs = Some(60);
        cfg.machine.upgrade.health_policy.timeout_secs = Some(10);

        assert!(validate(&cfg)
            .unwrap_err()
            .to_string()
            .contains("machine.upgrade.health_policy"));
    }

    #[test]
    fn load_missing_config_returns_validated_default() {
        let path = std::env::temp_dir().join(format!(
            "katana-missing-machineconfig-{}.yaml",
            uuid::Uuid::new_v4()
        ));

        let loaded = load_machine_config_or_default(&path).unwrap();
        assert_eq!(loaded.path, path);
        assert!(loaded.raw_yaml.is_empty());
        assert_eq!(loaded.sha256, machine_config_sha256(""));
        assert_eq!(loaded.config.machine.api.listen, "[::]:50051");
        assert!(loaded.warnings.is_empty());
    }

    #[test]
    fn load_config_records_source_and_digest() {
        let path = std::env::temp_dir().join(format!(
            "katana-machineconfig-{}.yaml",
            uuid::Uuid::new_v4()
        ));
        let yaml = "kind: MachineConfig\nmachine:\n  hostname: node-a\n";
        std::fs::write(&path, yaml).unwrap();

        let loaded = load_machine_config(&path).unwrap();
        assert_eq!(loaded.path, path);
        assert_eq!(loaded.raw_yaml, yaml);
        assert_eq!(loaded.sha256, machine_config_sha256(yaml));
        assert_eq!(loaded.config.machine.hostname.as_deref(), Some("node-a"));
        assert!(loaded.warnings.is_empty());

        let _ = std::fs::remove_file(&loaded.path);
    }
}
