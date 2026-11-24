use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::json;

use katana_common::machine_config::{
    load_machine_config, CaSpec, ExtensionsSpec, FactoryLockSpec, FactorySchematicSpec,
    FactorySpec, InstallConfig, MachineConfig, RuntimePolicySpec, SystemExtensionSpec,
    UpgradePolicySpec,
};

use crate::client::KatanaClient;
use crate::error::{KatanaError, Result};
use crate::multi_node::MultiNodeClient;
use crate::output::{self, OutputFormat, Printable};

const GRPC_RETRY_DELAYS: &[std::time::Duration] = &[
    std::time::Duration::from_millis(250),
    std::time::Duration::from_millis(500),
    std::time::Duration::from_secs(1),
    std::time::Duration::from_secs(2),
    std::time::Duration::from_secs(4),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
    std::time::Duration::from_secs(5),
];

#[derive(Debug, Serialize)]
struct TpmQuoteBundle {
    schema_version: &'static str,
    bank: String,
    pcrs: Vec<u32>,
    nonce_hex: String,
    quote_blob_hex: String,
    signature_hex: String,
    pcr_digest_hex: String,
    pcr_sha256_values: std::collections::BTreeMap<u32, String>,
    ak_public_pem: String,
    ak_cert_pem: String,
    verifier_hint: String,
}

impl TpmQuoteBundle {
    fn from_response(resp: katana_proto::machine::TpmQuoteResponse) -> Self {
        Self {
            schema_version: "katana.io/tpm-quote-bundle/v1alpha1",
            bank: resp.bank,
            pcrs: resp.pcrs,
            nonce_hex: resp.nonce_hex,
            quote_blob_hex: hex_encode(&resp.quote_blob),
            signature_hex: hex_encode(&resp.signature),
            pcr_digest_hex: hex_encode(&resp.pcr_digest),
            pcr_sha256_values: resp.pcr_sha256_values.into_iter().collect(),
            ak_public_pem: resp.ak_public_pem,
            ak_cert_pem: resp.ak_cert_pem,
            verifier_hint: resp.verifier_hint,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TpmQuotePolicy {
    #[serde(default = "default_tpm_policy_schema")]
    schema_version: String,
    #[serde(default = "default_tpm_policy_bank")]
    bank: String,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    verifier_hint: Option<String>,
    #[serde(default)]
    factory_schematic: Option<FactorySchematicSpec>,
    #[serde(default)]
    factory_lock: Option<FactoryLockSpec>,
    #[serde(default)]
    expected_factory_digests: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    expected_measurements: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    eventlog_sha256: Option<String>,
    #[serde(default)]
    ak_public_sha256: Option<String>,
    #[serde(default)]
    pcr_derivation: Option<TpmPcrDerivation>,
    #[serde(default)]
    eventlog_replay: Option<TpmEventlogReplay>,
    #[serde(default)]
    pcr_sha256_values: std::collections::BTreeMap<u32, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TpmPcrDerivation {
    schema_version: String,
    source: String,
    replay_required: bool,
    factory_bound: bool,
    eventlog_bound: bool,
    notes: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TpmEventlogReplay {
    schema_version: String,
    mode: String,
    sha256: String,
    size_bytes: u64,
    #[serde(default)]
    pcr_sha256_values: std::collections::BTreeMap<u32, String>,
    #[serde(default)]
    warning: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct TpmAkRegistry {
    schema_version: String,
    #[serde(default, alias = "ak_public_sha256")]
    public_sha256: String,
    #[serde(default, alias = "ak_name_sha256")]
    name_sha256: String,
}

impl TpmQuotePolicy {
    fn from_bundle(
        bundle: &TpmQuoteBundle,
        source: Option<String>,
        config: Option<&MachineConfig>,
        eventlog_sha256: Option<String>,
    ) -> Self {
        let factory_lock = config.and_then(|config| config.machine.factory.lock.clone());
        let expected_factory_digests = factory_lock
            .as_ref()
            .map(factory_lock_digest_matrix)
            .unwrap_or_default();
        let expected_measurements = factory_lock
            .as_ref()
            .map(factory_lock_measurement_matrix)
            .unwrap_or_default();
        let eventlog_bound = eventlog_sha256.is_some();
        let factory_bound = !expected_measurements.is_empty();

        Self {
            schema_version: default_tpm_policy_schema(),
            bank: bundle.bank.clone(),
            source,
            verifier_hint: Some(bundle.verifier_hint.clone()),
            factory_schematic: config.and_then(|config| config.machine.factory.schematic.clone()),
            factory_lock,
            expected_factory_digests,
            expected_measurements,
            eventlog_sha256,
            ak_public_sha256: digest_optional_pem(&bundle.ak_public_pem),
            pcr_derivation: Some(TpmPcrDerivation {
                schema_version: "katana.io/tpm-pcr-derivation/v1alpha1".into(),
                source: "quote-baseline-with-factory-lock-context".into(),
                replay_required: true,
                factory_bound,
                eventlog_bound,
                notes: vec![
                    "PCR values are captured from this quote baseline".into(),
                    "Production verification should replay TPM eventlog entries against factory lock digests".into(),
                ],
            }),
            eventlog_replay: None,
            pcr_sha256_values: bundle.pcr_sha256_values.clone(),
        }
    }

    fn with_eventlog_replay(mut self, eventlog_path: Option<&str>) -> Result<Self> {
        let Some(path) = eventlog_path else {
            return Ok(self);
        };
        let metadata = std::fs::metadata(path)?;
        let replay_result = replay_tpm_eventlog_sha256(path);
        let (mode, pcr_sha256_values, warning) = match replay_result {
            Ok(values) if !values.is_empty() => ("tcg-sha256-replay".into(), values, None),
            Ok(_) => (
                "digest-only-no-sha256-events".into(),
                Default::default(),
                Some("TPM eventlog parsed but contained no SHA256 PCR events".into()),
            ),
            Err(error) => (
                "digest-only-parser-unsupported".into(),
                Default::default(),
                Some(error.to_string()),
            ),
        };
        self.eventlog_replay = Some(TpmEventlogReplay {
            schema_version: "katana.io/tpm-eventlog-replay/v1alpha1".into(),
            mode,
            sha256: file_sha256_hex(path)?,
            size_bytes: metadata.len(),
            pcr_sha256_values,
            warning,
        });
        Ok(self)
    }
}

fn factory_lock_digest_matrix(
    lock: &FactoryLockSpec,
) -> std::collections::BTreeMap<String, String> {
    let mut digests = std::collections::BTreeMap::new();
    if let Some(digest) = lock.boot_assets_digest.as_ref() {
        digests.insert("boot_assets_manifest".into(), digest.clone());
    }
    if let Some(digest) = lock.installer_manifest_digest.as_ref() {
        digests.insert("installer_manifest".into(), digest.clone());
    }
    if let Some(digest) = lock.extension_catalog_digest.as_ref() {
        digests.insert("extension_catalog".into(), digest.clone());
    }
    for (name, artifact) in &lock.artifacts {
        if let Some(digest) = artifact.digest.as_ref() {
            digests.insert(format!("artifact:{name}"), digest.clone());
        }
    }
    digests
}

fn factory_lock_measurement_matrix(
    lock: &FactoryLockSpec,
) -> std::collections::BTreeMap<String, String> {
    factory_lock_digest_matrix(lock)
        .into_iter()
        .map(|(name, digest)| (format!("factory-lock:{name}"), digest))
        .collect()
}

fn default_tpm_policy_schema() -> String {
    "katana.io/tpm-quote-policy/v1alpha1".into()
}

fn default_tpm_policy_bank() -> String {
    "sha256".into()
}

fn is_transient_grpc_status(status: &tonic::Status) -> bool {
    if !matches!(
        status.code(),
        tonic::Code::Unknown | tonic::Code::Unavailable | tonic::Code::DeadlineExceeded
    ) {
        return false;
    }

    let message = status.message().to_ascii_lowercase();
    message.contains("transport error")
        || message.contains("connection refused")
        || message.contains("connection reset")
        || message.contains("connection closed")
        || message.contains("error trying to connect")
        || message.contains("tcp connect error")
        || message.contains("timed out")
}

#[derive(Subcommand)]
pub enum MachineCmd {
    /// Show node version information
    Version,

    /// Apply machine configuration
    #[command(name = "config")]
    ConfigApply {
        /// Path to config YAML file
        #[arg(short, long)]
        file: String,

        /// Dry-run: validate config without applying (overrides --mode)
        #[arg(long, conflicts_with = "mode")]
        dry_run: bool,

        /// Apply mode: reboot | no-reboot | staged
        #[arg(long, default_value = "no-reboot", value_parser = ["reboot", "no-reboot", "staged"])]
        mode: String,

        /// Treat warnings as errors — reject config if any warnings exist
        #[arg(long)]
        warnings_as_errors: bool,
    },

    /// Reboot the node
    Reboot {
        #[arg(long)]
        force: bool,
    },

    /// Shut down the node
    Shutdown {
        #[arg(long)]
        force: bool,
    },

    /// Stream node logs
    Logs {
        #[arg(long)]
        service: Option<String>,

        #[arg(long, short)]
        follow: bool,

        #[arg(long, default_value = "100")]
        tail: i32,
    },

    /// Stream live machine stats
    Stats {
        #[arg(long, default_value = "2")]
        interval: u32,
    },

    /// Show current boot phase
    Phase,

    /// Enter / exit / show maintenance mode
    #[command(name = "maintenance")]
    Maintenance {
        #[arg(long, conflicts_with = "exit")]
        enter: bool,

        #[arg(long, conflicts_with = "enter")]
        exit: bool,

        #[arg(long, default_value = "requested via CLI")]
        reason: String,
    },

    /// Upgrade to a new OS image
    Upgrade {
        /// Path or URL to the new OS image
        image: String,

        /// Preserve existing state across upgrade
        #[arg(long)]
        preserve: bool,

        /// Stage upgrade: write record to STATE and execute on next boot
        #[arg(long)]
        stage: bool,
    },

    /// Stream typed machine events (boot phases, service state, tasks)
    Events {
        /// Keep streaming after history replay (follow mode)
        #[arg(long, short)]
        follow: bool,
    },

    /// Rotate the API CA certificate (zero-downtime dual-trust-store protocol)
    RotateCa {
        /// Path to the new CA certificate PEM file
        #[arg(long)]
        ca_cert: String,

        /// Path to the new CA private key PEM file
        #[arg(long)]
        ca_key: String,
    },

    /// Bootstrap trust with a new node: fetch and verify its temporary CA.
    ///
    /// Connects to the CA discovery endpoint, downloads the temporary CA cert,
    /// and saves it to disk. Verify its fingerprint on the physical node before
    /// using it for maintenance TLS.
    ///
    /// SECURITY: verify the CA fingerprint printed below matches the one on the
    /// physical node (visible in the boot dashboard) before trusting it.
    Bootstrap {
        /// Node IP or hostname (connects to the CA discovery endpoint on port 50000)
        #[arg(long)]
        node: String,

        /// Where to save the CA cert PEM (default: ./node-ca.crt)
        #[arg(long)]
        out: Option<String>,
    },

    /// Queue v1alpha1 provisioning through the maintenance TLS endpoint.
    #[command(name = "apply-config")]
    ApplyConfig {
        /// Node IP or hostname (connects to TLS maintenance endpoint on port 50001)
        #[arg(long)]
        node: String,

        /// Path to machineconfig YAML file
        #[arg(long)]
        file: String,

        /// Bootstrap token printed on the node console.
        #[arg(long)]
        token: Option<String>,

        /// Validate on the node without queuing installation.
        #[arg(long, requires = "token")]
        dry_run: bool,
    },

    /// Issue a client certificate through internal access or pinned maintenance TLS
    IssueCert {
        /// Certificate subject identifier (e.g., "alice", "ops-laptop")
        #[arg(long)]
        client_id: String,

        /// Role: os:admin | os:operator | os:reader
        #[arg(long, default_value = "os:operator")]
        role: String,

        /// Validity in days
        #[arg(long, default_value = "365")]
        days: u32,

        /// Bootstrap token printed on the node serial console during maintenance boot.
        #[arg(long)]
        bootstrap_token: Option<String>,

        /// Directory to write client.crt, client.key, ca.crt (default: ~/.katana/<client-id>/)
        #[arg(long)]
        out_dir: Option<String>,
    },

    /// Show detected platform, IMDS metadata, and node labels
    Platform,

    /// Factory reset — wipe node state and reboot fresh
    Reset {
        /// Wipe all data volumes in addition to state (irreversible!)
        #[arg(long)]
        wipe_data: bool,

        /// Reason for reset (logged and audited)
        #[arg(long, default_value = "")]
        reason: String,
    },

    /// Show kernel ring buffer (dmesg)
    Dmesg {
        #[arg(long, default_value = "100")]
        tail: i32,

        #[arg(long, short, help = "Follow new kernel messages")]
        follow: bool,
    },

    /// Show mounted filesystems
    Mounts,

    /// Show disk usage for key paths
    Df {
        /// Paths to check (default: /, /var/lib/katana, /run, /tmp)
        paths: Vec<String>,
    },

    /// Show per-interface network statistics
    NetStats,

    /// List managed services and their current state
    ServiceList,

    /// Start a stopped/failed service for this boot only
    ServiceStart { service: String },

    /// Stop a running service for this boot only (sends SIGTERM)
    ServiceStop { service: String },

    /// Restart a running service for this boot only
    ServiceRestart { service: String },

    /// Show node security state (SecureBoot, TPM, FIPS, PCR values)
    Security,

    /// Request a machine-level TPM2 quote for remote measured-boot verification
    Quote {
        /// Hex nonce/challenge. Generate fresh random bytes for every verification.
        #[arg(long)]
        nonce_hex: String,

        /// PCR indices from SHA-256 bank, comma-separated. Defaults to 0,2,4,7,9,10.
        #[arg(long, value_delimiter = ',')]
        pcrs: Vec<u32>,

        /// Output JSON bundle path. Defaults to ./katana-tpm-quote.json.
        #[arg(long, short)]
        output: Option<String>,

        /// Optional local AK public key path for immediate tpm2_checkquote verification.
        #[arg(long)]
        ak_public: Option<String>,

        /// Optional AK enrollment registry JSON produced by provision-tpm-ak.sh.
        #[arg(long)]
        ak_registry: Option<String>,

        /// Optional measured-boot policy JSON with expected PCR SHA-256 values.
        #[arg(long)]
        policy: Option<String>,

        /// Write a measured-boot PCR policy baseline derived from this quote.
        #[arg(long)]
        policy_output: Option<String>,

        /// MachineConfig used to enrich --policy-output with factory lock metadata.
        #[arg(long)]
        policy_machine_config: Option<String>,

        /// Optional TPM eventlog path to bind into generated policy metadata.
        #[arg(long)]
        eventlog: Option<String>,
    },

    /// Run health diagnostics checks
    Diagnostics,

    /// Show A/B boot slot status and confirmation state
    BootStatus,

    /// Show SBOM (Software Bill of Materials)
    Sbom,

    /// List cluster members discovered via the rendezvous service
    Members,

    /// Stream or tail the audit log
    AuditLog {
        /// Number of most-recent lines to show (0 = all)
        #[arg(long, default_value = "50")]
        lines: u32,
    },

    /// Collect an API-only JSON support bundle
    #[command(name = "support-bundle")]
    SupportBundle {
        /// Output file path (default: ./katana-support-bundle.json)
        #[arg(long, short)]
        output: Option<String>,
    },

    /// Produce a recovery report, or apply one API-only recovery mutation
    Recover {
        /// Output file path (default: ./katana-recovery-report.json)
        #[arg(long, short)]
        output: Option<String>,

        /// Force the next boot slot in META ("a" or "b")
        #[arg(long, value_parser = ["a", "b"])]
        force_slot: Option<String>,

        /// Clear a staged upgrade request from STATE
        #[arg(long)]
        clear_staged_upgrade: bool,

        /// Request a STATE reset marker for the next reboot
        #[arg(long)]
        reset_state: bool,

        /// Reboot after applying the recovery mutation
        #[arg(long)]
        reboot: bool,

        /// Human-readable recovery reason written to node logs/markers
        #[arg(long, default_value = "requested via katanactl recover")]
        reason: String,
    },

    /// Generate node config locally (like talosctl gen config).
    ///
    /// Creates canonical MachineConfig v1 YAML + kataconfig with offline
    /// operator PKI. The node uses temporary maintenance TLS for apply-config,
    /// then boots with the operator-provided persistent mTLS identity.
    ///
    /// Prefer the shorter top-level `katanactl gen config` command. This form
    /// remains for compatibility and advanced explicit installer pinning.
    #[command(name = "gen-config")]
    GenConfig {
        /// Cluster name (used in config and kataconfig context)
        cluster_name: String,

        /// Node endpoint (e.g. https://192.168.1.10:50051)
        endpoint: String,

        /// Output directory for generated files (default: ./<cluster-name>)
        #[arg(long = "out", short)]
        out_dir: Option<String>,

        /// Install disk device (e.g. /dev/sda). Use `katanactl get disks --insecure` to discover.
        /// If omitted, no install is triggered — node just reboots to pick up the operator CA.
        #[arg(long)]
        install_disk: Option<String>,

        /// Signed installer OCI image for immediate OCI-backed install.
        #[arg(long, requires = "install_disk")]
        installer_image: Option<String>,

        /// Trusted Ed25519 installer public key as 32-byte hex; required when --installer-image is set.
        #[arg(long, requires = "installer_image")]
        installer_public_key: Option<String>,

        /// Factory schematic ID shared by live boot, installer, and upgrades.
        #[arg(long)]
        schematic_id: Option<String>,

        /// Factory version used to resolve ISO/PXE/UKI/raw/installer artifacts.
        #[arg(long, default_value = "v0.1.0")]
        factory_version: String,

        /// Factory base URL for artifact discovery.
        #[arg(long)]
        factory_url: Option<String>,

        /// Factory image variant: production | debug.
        #[arg(long, default_value = "production", value_parser = ["production", "debug"])]
        factory_variant: String,

        /// Desired system extension name, optionally name=image@digest.
        #[arg(long = "extension")]
        extensions: Vec<String>,

        /// Override hostname in generated config
        #[arg(long)]
        hostname: Option<String>,
    },
}

#[derive(Debug, Serialize)]
pub struct PlatformInfoDisplay {
    pub platform: String,
    pub hostname: String,
    pub kvm_available: bool,
    pub instance_id: String,
    pub region: String,
    pub zone: String,
    pub instance_type: String,
    pub userdata: String,
    pub labels: std::collections::HashMap<String, String>,
}

impl Printable for PlatformInfoDisplay {
    fn print_table(&self) {
        let mut table = output::styled_table(&["FIELD", "VALUE"]);
        table.add_row(vec!["Platform", &self.platform]);
        table.add_row(vec!["Hostname", &self.hostname]);
        table.add_row(vec![
            "KVM Acceleration",
            if self.kvm_available {
                "available"
            } else {
                "unavailable"
            },
        ]);
        if !self.instance_id.is_empty() {
            table.add_row(vec!["Instance ID", &self.instance_id]);
        }
        if !self.region.is_empty() {
            table.add_row(vec!["Region", &self.region]);
        }
        if !self.zone.is_empty() {
            table.add_row(vec!["Zone", &self.zone]);
        }
        if !self.instance_type.is_empty() {
            table.add_row(vec!["Instance Type", &self.instance_type]);
        }
        if !self.userdata.is_empty() {
            let preview = if self.userdata.len() > 80 {
                format!("{}…", &self.userdata[..80])
            } else {
                self.userdata.clone()
            };
            table.add_row(vec!["Userdata", &preview]);
        }
        println!("{table}");

        if !self.labels.is_empty() {
            println!();
            let mut ltable = output::styled_table(&["LABEL", "VALUE"]);
            let mut keys: Vec<_> = self.labels.keys().collect();
            keys.sort();
            for k in keys {
                ltable.add_row(vec![k.as_str(), self.labels[k].as_str()]);
            }
            println!("{ltable}");
        }
    }
}

#[derive(Debug, Serialize)]
pub struct MultiNodeVersionEntry {
    pub node: String,
    pub version: String,
    pub git_sha: String,
    pub kernel: String,
    pub arch: String,
}

#[derive(Debug, Serialize)]
pub struct MultiNodeVersionList(pub Vec<MultiNodeVersionEntry>);

impl Printable for MultiNodeVersionList {
    fn print_table(&self) {
        let mut table = output::styled_table(&["NODE", "VERSION", "GIT SHA", "KERNEL", "ARCH"]);
        for e in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&e.node),
                comfy_table::Cell::new(&e.version),
                comfy_table::Cell::new(&e.git_sha),
                comfy_table::Cell::new(&e.kernel),
                comfy_table::Cell::new(&e.arch),
            ]);
        }
        println!("{table}");
    }
}

pub async fn handle_multi_node_version(mut mnc: MultiNodeClient, fmt: OutputFormat) -> Result<()> {
    let mut entries = Vec::new();
    for (node, client) in mnc.nodes.iter().zip(mnc.clients.iter_mut()) {
        match client
            .machine
            .get_version(katana_proto::machine::VersionRequest {})
            .await
        {
            Ok(resp) => {
                let r = resp.into_inner();
                entries.push(MultiNodeVersionEntry {
                    node: node.clone(),
                    version: r.version,
                    git_sha: r.build_hash,
                    kernel: r.kernel_version,
                    arch: r.arch,
                });
            }
            Err(e) => {
                entries.push(MultiNodeVersionEntry {
                    node: node.clone(),
                    version: "ERROR".into(),
                    git_sha: e.to_string(),
                    kernel: String::new(),
                    arch: String::new(),
                });
            }
        }
    }
    output::print(&MultiNodeVersionList(entries), fmt);
    Ok(())
}

/// Generate node config locally — Talos-style `talosctl gen config`.
///
/// Generates a full PKI offline (CA + operator client cert) and writes:
///   1. `machineconfig.yaml` — node config with embedded CA cert + key
///   2. `kataconfig`         — katanactl client config with pre-built client cert
///
/// The node installs the provided CA on first boot instead of generating its own.
/// The operator already has client credentials when the node comes up — no
/// separate `bootstrap` / `issue-cert` steps required.
pub fn handle_gen_config(
    cluster_name: &str,
    endpoint: &str,
    output_dir: Option<&str>,
    install_disk: Option<&str>,
    installer_image: Option<&str>,
    installer_public_key: Option<&str>,
    schematic_id: Option<&str>,
    factory_version: &str,
    factory_url: Option<&str>,
    factory_variant: &str,
    extensions: Vec<String>,
    hostname: Option<&str>,
) -> Result<()> {
    use rcgen::{
        CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose, SanType,
    };
    use time::OffsetDateTime;

    let out = PathBuf::from(output_dir.unwrap_or(cluster_name));
    std::fs::create_dir_all(&out).map_err(|e| KatanaError::InvalidFile {
        path: out.clone(),
        reason: e.to_string(),
    })?;

    let ep_host = endpoint
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split(':')
        .next()
        .unwrap_or("");

    let node_hostname = hostname.unwrap_or(cluster_name);

    // ── Generate CA ─────────────────────────────────────────────────────────
    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ED25519)
        .map_err(|e| KatanaError::Other(format!("gen CA key: {e}")))?;

    let now = OffsetDateTime::now_utc();
    let mut ca_params = CertificateParams::default();
    let mut ca_dn = DistinguishedName::new();
    ca_dn.push(DnType::OrganizationName, cluster_name);
    ca_params.distinguished_name = ca_dn;
    ca_params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca_params.not_before = now;
    ca_params.not_after = now + time::Duration::days(3650);
    ca_params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|e| KatanaError::Other(format!("self-sign CA: {e}")))?;

    let ca_cert_pem = ca_cert.pem();
    let ca_key_pem = ca_key.serialize_pem();

    // ── Generate operator client cert ────────────────────────────────────────
    let client_key = KeyPair::generate_for(&rcgen::PKCS_ED25519)
        .map_err(|e| KatanaError::Other(format!("gen client key: {e}")))?;

    let mut client_dn = DistinguishedName::new();
    client_dn.push(DnType::OrganizationName, "os:admin");

    let mut client_params = CertificateParams::default();
    client_params.distinguished_name = client_dn;
    client_params.is_ca = IsCa::NoCa;
    client_params.not_before = now;
    client_params.not_after = now + time::Duration::days(365);
    client_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    client_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
    let operator_san = rcgen::Ia5String::try_from("katana-operator")
        .map_err(|e| KatanaError::Other(format!("operator SAN: {e}")))?;
    client_params
        .subject_alt_names
        .push(SanType::DnsName(operator_san));
    let client_cert = client_params
        .signed_by(&client_key, &ca_cert, &ca_key)
        .map_err(|e| KatanaError::Other(format!("sign client cert: {e}")))?;

    let client_cert_pem = client_cert.pem();
    let client_key_pem = client_key.serialize_pem();

    // ── Base64-encode for embedding ──────────────────────────────────────────
    let ca_crt_b64 = crate::config::base64_encode(ca_cert_pem.as_bytes());
    let ca_key_b64 = crate::config::base64_encode(ca_key_pem.as_bytes());
    let client_crt_b64 = crate::config::base64_encode(client_cert_pem.as_bytes());
    let client_key_b64 = crate::config::base64_encode(client_key_pem.as_bytes());

    // ── File 1: machineconfig.yaml (with embedded CA) ────────────────────────
    let mut san_list: Vec<String> = vec!["127.0.0.1".to_string(), "localhost".to_string()];
    if !ep_host.is_empty() && ep_host != "127.0.0.1" && ep_host != "localhost" {
        san_list.push(ep_host.to_string());
    }

    let mut mc = MachineConfig {
        api_version: Some(katana_common::machine_config::CURRENT_API_VERSION.into()),
        kind: Some("MachineConfig".into()),
        ..Default::default()
    };
    mc.machine.hostname = Some(node_hostname.into());
    mc.machine.network.nameservers = vec!["1.1.1.1".into(), "8.8.8.8".into()];
    mc.machine.time.servers = vec![
        "0.pool.ntp.org".into(),
        "1.pool.ntp.org".into(),
        "2.pool.ntp.org".into(),
        "3.pool.ntp.org".into(),
    ];
    mc.machine.firewall.enabled = true;
    mc.machine.security.cert_sans = san_list;
    mc.machine.security.ca = Some(CaSpec {
        crt: ca_crt_b64.clone(),
        key: ca_key_b64,
    });
    mc.machine.cluster.name = Some(cluster_name.into());
    mc.machine.cluster.endpoint = Some(endpoint.into());
    mc.machine.factory = if factory_url.is_some() || schematic_id.is_some() {
        FactorySpec {
            schematic: Some(FactorySchematicSpec {
                id: schematic_id.map(str::to_string),
                architecture: Some("amd64".into()),
                platform: Some("metal".into()),
                boot_model: Some("uki-v1".into()),
            }),
            version: Some(factory_version.trim().to_string()),
            base_url: factory_url.map(str::to_string),
            boot_assets_url: schematic_id
                .zip(factory_url)
                .map(|(schematic_id, factory_url)| {
                    format!(
                        "{}/api/v1/boot-assets/{}/{}",
                        factory_url.trim_end_matches('/'),
                        schematic_id,
                        factory_version
                    )
                }),
            installer_image: installer_image.map(str::to_string),
            variant: Some(factory_variant.trim().to_string()),
            ..Default::default()
        }
    } else {
        FactorySpec::default()
    };
    mc.machine.extensions = ExtensionsSpec {
        catalog: factory_url.map(|factory_url| {
            format!(
                "{}/version/{}/extensions/official",
                factory_url.trim_end_matches('/'),
                factory_version
            )
        }),
        items: extensions
            .into_iter()
            .map(parse_extension_spec)
            .collect::<Result<Vec<_>>>()?,
        ..Default::default()
    };
    mc.machine.runtime = RuntimePolicySpec::default();
    mc.machine.upgrade = UpgradePolicySpec::default();

    if let Some(disk) = install_disk {
        if installer_image.is_some() && installer_public_key.is_none() {
            return Err(KatanaError::Other(
                "--installer-public-key is required with --installer-image".into(),
            ));
        }
        mc.machine.install = Some(InstallConfig {
            disk: disk.into(),
            image: installer_image.map(str::to_string),
            image_public_key: installer_public_key.map(str::to_string),
            schematic_id: schematic_id.map(str::to_string),
            ..Default::default()
        });
    }

    katana_common::machine_config::validate(&mc)
        .map_err(|error| KatanaError::Other(format!("generated MachineConfig invalid: {error}")))?;
    let mc_val = serde_yaml::to_value(&mc)
        .map_err(|error| KatanaError::Other(format!("serialize machineconfig: {error}")))?;
    let machine_config = serde_yaml::to_string(&prune_nulls(mc_val))
        .map_err(|error| KatanaError::Other(format!("serialize machineconfig YAML: {error}")))?;

    let mc_path = out.join("machineconfig.yaml");
    std::fs::write(&mc_path, &machine_config).map_err(|e| KatanaError::InvalidFile {
        path: mc_path.clone(),
        reason: e.to_string(),
    })?;

    // ── File 2: kataconfig with pre-built certs ──────────────────────────────
    let kataconfig = format!(
        "# katanactl client configuration for cluster \"{cluster}\"\n\
         # Generated by: katanactl machine gen-config\n\
         # Client certs are pre-generated — apply config, then connect with mTLS directly.\n\
         context: {cluster}\n\
         contexts:\n\
         \x20\x20{cluster}:\n\
         \x20\x20\x20\x20endpoints:\n\
         \x20\x20\x20\x20\x20\x20- {endpoint}\n\
         \x20\x20\x20\x20nodes:\n\
         \x20\x20\x20\x20\x20\x20- {ep_host}\n\
         \x20\x20\x20\x20ca: \"{ca_crt}\"\n\
         \x20\x20\x20\x20crt: \"{client_crt}\"\n\
         \x20\x20\x20\x20key: \"{client_key}\"\n",
        cluster = cluster_name,
        endpoint = endpoint,
        ep_host = ep_host,
        ca_crt = ca_crt_b64,
        client_crt = client_crt_b64,
        client_key = client_key_b64,
    );

    let kc_path = out.join("kataconfig");
    std::fs::write(&kc_path, &kataconfig).map_err(|e| KatanaError::InvalidFile {
        path: kc_path.clone(),
        reason: e.to_string(),
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&mc_path, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::set_permissions(&kc_path, std::fs::Permissions::from_mode(0o600));
    }

    println!("Generated config for cluster '{cluster_name}' (PKI: Ed25519 CA + client cert)");
    println!();
    println!(
        "  {}/machineconfig.yaml  — node config (contains CA key — keep secret!)",
        out.display()
    );
    println!(
        "  {}/kataconfig           — katanactl client config",
        out.display()
    );
    println!();
    println!("Apply to the maintenance-mode node:");
    println!(
        "  katanactl apply-config --insecure --nodes {ep_host} --file {}/machineconfig.yaml",
        out.display()
    );
    println!();
    println!("Connect after the automatic reboot:");
    println!(
        "  katanactl --config {}/kataconfig machine version",
        out.display()
    );

    Ok(())
}

fn parse_extension_spec(raw: String) -> Result<SystemExtensionSpec> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(KatanaError::Other(
            "--extension must not contain empty values".into(),
        ));
    }
    let (name, image, digest) = if let Some((name, artifact)) = raw.split_once('=') {
        let (image, digest) = artifact
            .split_once('@')
            .map(|(image, digest)| (Some(image.to_string()), Some(digest.to_string())))
            .unwrap_or_else(|| (Some(artifact.to_string()), None));
        (name.to_string(), image, digest)
    } else {
        (raw.to_string(), None, None)
    };
    Ok(SystemExtensionSpec {
        name,
        image,
        digest,
        version: None,
    })
}

fn prune_nulls(v: serde_yaml::Value) -> serde_yaml::Value {
    match v {
        serde_yaml::Value::Mapping(m) => {
            let pruned: serde_yaml::Mapping = m
                .into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, prune_nulls(v)))
                .collect();
            serde_yaml::Value::Mapping(pruned)
        }
        serde_yaml::Value::Sequence(seq) => {
            serde_yaml::Value::Sequence(seq.into_iter().map(prune_nulls).collect())
        }
        other => other,
    }
}

/// Bootstrap trust with a new node: fetch its temporary CA and print its
/// fingerprint. The temporary CA is intentionally not persisted in kataconfig;
/// operator-provided PKI replaces it when configuration is applied.
pub async fn handle_bootstrap(node: &str, out: Option<&str>) -> Result<()> {
    let out_path = out.unwrap_or("node-ca.crt");
    let ca_pem = fetch_ca_cert(node).await?;

    std::fs::write(out_path, ca_pem.as_bytes()).map_err(|e| KatanaError::InvalidFile {
        path: out_path.into(),
        reason: e.to_string(),
    })?;

    let fingerprint = sha256_fingerprint(ca_pem.as_bytes());
    println!("CA cert saved to: {out_path}");
    println!("SHA-256 fingerprint: {fingerprint}");
    println!();
    println!("SECURITY: verify this fingerprint matches the one shown in the");
    println!("node dashboard before trusting it.");

    println!();
    println!("Next steps:");
    println!("  # After fingerprint verification, use this CA only for maintenance TLS:");
    println!(
        "  katanactl --ca {out_path} machine apply-config --node <node> --file machineconfig.yaml"
    );
    Ok(())
}

/// Push machineconfig.yaml to a fresh node via the maintenance gRPC endpoint.
pub async fn handle_apply_config(
    node: &str,
    file: &str,
    ca_path: Option<&str>,
    insecure: bool,
) -> Result<()> {
    let yaml = std::fs::read_to_string(file).map_err(|e| KatanaError::InvalidFile {
        path: file.into(),
        reason: e.to_string(),
    })?;
    let temporary_ca = maintenance_first_use_ca(node, ca_path, insecure).await?;
    let ca_path = ca_path.or_else(|| temporary_ca.as_ref()?.path().to_str());
    apply_config_tls(node, &yaml, ca_path).await?;
    println!("Config applied to {node} — node is rebooting.");
    println!();
    println!("Wait ~30s, then connect directly with mTLS:");
    println!("  katanactl --config kataconfig machine version");
    Ok(())
}

async fn maintenance_first_use_ca(
    node: &str,
    ca_path: Option<&str>,
    insecure: bool,
) -> Result<Option<tempfile::NamedTempFile>> {
    if ca_path.is_some() {
        Ok(None)
    } else if insecure {
        let ca_pem = fetch_ca_cert(node).await?;
        let fingerprint = sha256_fingerprint(ca_pem.as_bytes());
        eprintln!("WARNING: trusting maintenance CA on first use (--insecure)");
        eprintln!("Maintenance CA SHA-256: {fingerprint}");
        let temporary_ca = tempfile::NamedTempFile::new()
            .map_err(|error| KatanaError::Other(format!("create temporary CA file: {error}")))?;
        std::fs::write(temporary_ca.path(), ca_pem).map_err(|error| {
            KatanaError::Other(format!("write temporary maintenance CA: {error}"))
        })?;
        Ok(Some(temporary_ca))
    } else {
        Err(KatanaError::Other(
            "apply-config requires --ca <node-ca.crt> or explicit --insecure TOFU".into(),
        ))
    }
}

pub async fn handle_apply_configuration(
    node: &str,
    file: &str,
    token: &str,
    dry_run: bool,
    ca_path: Option<&str>,
    insecure: bool,
) -> Result<()> {
    use katana_common::machine_config::provisioning::MachineConfig;
    use katana_proto::machine::ApplyMode;
    use katana_proto::maintenance::{
        maintenance_service_client::MaintenanceServiceClient, ApplyConfigurationRequest,
    };

    let invalid_file = |reason| KatanaError::InvalidFile {
        path: file.into(),
        reason,
    };
    let yaml = std::fs::read_to_string(file).map_err(|e| invalid_file(e.to_string()))?;
    let config: MachineConfig =
        serde_yaml::from_str(&yaml).map_err(|e| invalid_file(e.to_string()))?;
    config
        .validate_schema()
        .map_err(|e| invalid_file(e.to_string()))?;

    let mode = if dry_run {
        ApplyMode::DryRun
    } else {
        ApplyMode::Auto
    };
    let mut request = tonic::Request::new(ApplyConfigurationRequest {
        data: yaml.into_bytes(),
        mode: mode as i32,
    });
    let mut token = tonic::metadata::MetadataValue::try_from(token)
        .map_err(|e| KatanaError::Other(format!("invalid bootstrap token metadata: {e}")))?;
    token.set_sensitive(true);
    request
        .metadata_mut()
        .insert("x-katana-bootstrap-token", token);

    let temporary_ca = maintenance_first_use_ca(node, ca_path, insecure).await?;
    let ca_path = ca_path.or_else(|| temporary_ca.as_ref()?.path().to_str());
    let channel = maintenance_tls_channel(node, ca_path).await?;
    let response = MaintenanceServiceClient::new(channel)
        .apply_configuration(request)
        .await
        .map_err(|status| KatanaError::ConnectionFailed {
            endpoint: node.into(),
            reason: status.message().into(),
        })?
        .into_inner();
    println!("{}", response.status);
    for diagnostic in response.diagnostics {
        println!("{diagnostic}");
    }
    Ok(())
}

/// Issue a client certificate via the pinned temporary TLS maintenance endpoint.
///
/// No client certificate is required, but the operator must have verified the
/// temporary CA fingerprint via `katanactl machine bootstrap`.
pub async fn handle_issue_cert_maintenance(
    node: &str,
    client_id: &str,
    role: &str,
    validity_days: u32,
    bootstrap_token: Option<&str>,
    out_dir: Option<&str>,
    ca_path: Option<&str>,
) -> crate::error::Result<()> {
    use katana_proto::maintenance::maintenance_service_client::MaintenanceServiceClient;
    use katana_proto::maintenance::IssueCertificateRequest;

    let channel = maintenance_tls_channel(node, ca_path).await?;
    let mut client = MaintenanceServiceClient::new(channel);
    let token = bootstrap_token
        .map(ToOwned::to_owned)
        .or_else(|| std::env::var("KATANA_BOOTSTRAP_TOKEN").ok())
        .ok_or_else(|| {
            KatanaError::Other(
                "bootstrap token required: pass --bootstrap-token or set KATANA_BOOTSTRAP_TOKEN"
                    .to_string(),
            )
        })?;
    let mut req = tonic::Request::new(IssueCertificateRequest {
        client_id: client_id.to_string(),
        role: role.to_string(),
        validity_days,
    });
    let token_value = tonic::metadata::MetadataValue::try_from(token.as_str())
        .map_err(|e| KatanaError::Other(format!("invalid bootstrap token metadata: {e}")))?;
    req.metadata_mut()
        .insert("x-katana-bootstrap-token", token_value);
    let resp = client
        .issue_certificate(req)
        .await
        .map_err(|s| KatanaError::ConnectionFailed {
            endpoint: node.to_string(),
            reason: s.message().to_string(),
        })?
        .into_inner();

    let out = match out_dir {
        Some(d) => std::path::PathBuf::from(d),
        None => {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
            std::path::PathBuf::from(home)
                .join(".katana")
                .join(client_id)
        }
    };
    std::fs::create_dir_all(&out).map_err(|e| KatanaError::InvalidFile {
        path: out.clone(),
        reason: e.to_string(),
    })?;

    let cert_path = out.join("client.crt");
    let key_path = out.join("client.key");
    let ca_path = out.join("ca.crt");

    std::fs::write(&cert_path, &resp.client_cert_pem).map_err(|e| KatanaError::InvalidFile {
        path: cert_path.clone(),
        reason: e.to_string(),
    })?;
    std::fs::write(&key_path, &resp.client_key_pem).map_err(|e| KatanaError::InvalidFile {
        path: key_path.clone(),
        reason: e.to_string(),
    })?;
    std::fs::write(&ca_path, &resp.ca_cert_pem).map_err(|e| KatanaError::InvalidFile {
        path: ca_path.clone(),
        reason: e.to_string(),
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
    }

    println!("Temporary maintenance certificate issued for '{client_id}' (role: {role}, valid: {validity_days}d)");
    println!("  cert: {}", cert_path.display());
    println!("  key:  {}", key_path.display());
    println!("  ca:   {}", ca_path.display());
    println!();
    println!("This identity is for the maintenance phase only; persistent mTLS comes from applied operator configuration.");
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct VersionInfo {
    pub version: String,
    pub git_sha: String,
    pub build_date: String,
    pub kernel: String,
    pub arch: String,
}

impl Printable for VersionInfo {
    fn print_table(&self) {
        let mut table = output::styled_table(&["FIELD", "VALUE"]);
        table.add_row(vec!["Version", &self.version]);
        table.add_row(vec!["Git SHA", &self.git_sha]);
        table.add_row(vec!["Build Date", &self.build_date]);
        table.add_row(vec!["Kernel", &self.kernel]);
        table.add_row(vec!["Arch", &self.arch]);
        println!("{table}");
    }
}

async fn retry_get_version(
    client: &mut KatanaClient,
) -> Result<katana_proto::machine::VersionResponse> {
    let mut last_status = None;
    for delay in GRPC_RETRY_DELAYS {
        match client
            .machine
            .get_version(katana_proto::machine::VersionRequest {})
            .await
        {
            Ok(resp) => return Ok(resp.into_inner()),
            Err(status) if is_transient_grpc_status(&status) => {
                last_status = Some(status);
                tokio::time::sleep(*delay).await;
            }
            Err(status) => return Err(KatanaError::from(status)),
        }
    }

    client
        .machine
        .get_version(katana_proto::machine::VersionRequest {})
        .await
        .map(|resp| resp.into_inner())
        .map_err(|status| KatanaError::from(last_status.unwrap_or(status)))
}

async fn retry_machine_apply_config(
    client: &mut KatanaClient,
    request: katana_proto::machine::ApplyConfigRequest,
) -> Result<katana_proto::machine::ApplyConfigResponse> {
    let mut last_status = None;
    for delay in GRPC_RETRY_DELAYS {
        match client.machine.apply_config(request.clone()).await {
            Ok(resp) => return Ok(resp.into_inner()),
            Err(status) if is_transient_grpc_status(&status) => {
                last_status = Some(status);
                tokio::time::sleep(*delay).await;
            }
            Err(status) => return Err(KatanaError::from(status)),
        }
    }

    client
        .machine
        .apply_config(request)
        .await
        .map(|resp| resp.into_inner())
        .map_err(|status| KatanaError::from(last_status.unwrap_or(status)))
}

pub async fn handle(cmd: MachineCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        MachineCmd::Version => {
            let resp = retry_get_version(client).await?;
            output::print(
                &VersionInfo {
                    version: resp.version,
                    git_sha: resp.build_hash,
                    build_date: String::new(),
                    kernel: resp.kernel_version,
                    arch: resp.arch,
                },
                fmt,
            );
        }

        MachineCmd::ConfigApply {
            file,
            dry_run,
            mode,
            warnings_as_errors,
        } => {
            let yaml = std::fs::read_to_string(&file).map_err(|e| KatanaError::InvalidFile {
                path: file.into(),
                reason: e.to_string(),
            })?;

            // DRY_RUN=3 overrides --mode; otherwise map mode string → proto enum.
            let apply_mode: i32 = if dry_run {
                3
            } else {
                match mode.as_str() {
                    "reboot" => 0,
                    "no-reboot" => 1,
                    "staged" => 2,
                    _ => 1,
                }
            };

            let resp = retry_machine_apply_config(
                client,
                katana_proto::machine::ApplyConfigRequest {
                    config_yaml: yaml,
                    mode: apply_mode,
                    warnings_as_errors,
                    expected_generation: 0,
                },
            )
            .await?;

            if resp.accepted {
                println!("{}", resp.message);
                if resp.generation > 0 {
                    println!("  config generation: {}", resp.generation);
                }
                if !resp.diff_summary.is_empty() {
                    println!("  changes:\n{}", resp.diff_summary);
                }
            } else {
                eprintln!("Config rejected: {}", resp.message);
            }
            for w in &resp.warnings {
                eprintln!("  warning: {w}");
            }
        }

        MachineCmd::Reboot { force } => {
            if !force && !output::confirm("Reboot this node?") {
                println!("Aborted.");
                return Ok(());
            }
            client
                .machine
                .reboot(katana_proto::machine::RebootRequest {
                    reason: "user requested via katana CLI".to_string(),
                })
                .await
                .map_err(KatanaError::from)?;
            println!("Reboot initiated.");
        }

        MachineCmd::Shutdown { force } => {
            if !force && !output::confirm("Shut down this node?") {
                println!("Aborted.");
                return Ok(());
            }
            client
                .machine
                .shutdown(katana_proto::machine::ShutdownRequest {
                    reason: "user requested via katana CLI".to_string(),
                })
                .await
                .map_err(KatanaError::from)?;
            println!("Shutdown initiated.");
        }

        MachineCmd::Logs {
            service,
            follow,
            tail,
        } => {
            let mut stream = client
                .machine
                .logs(katana_proto::machine::LogsRequest {
                    service: service.unwrap_or_default(),
                    follow,
                    tail,
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => {
                                let level_str = match event.level {
                                    4 => "ERROR", 3 => "WARN", 2 => "INFO",
                                    1 => "DEBUG", _ => "TRACE",
                                };
                                println!(
                                    "{}  {}  {}  {}",
                                    event.timestamp_ns, event.service, level_str, event.message
                                );
                            }
                            Ok(None) => break,
                            Err(e) => { eprintln!("Stream error: {e}"); break; }
                        }
                    }
                    _ = &mut ctrl_c => break,
                }
            }
        }

        MachineCmd::Phase => {
            let resp = client
                .machine
                .get_boot_phase(katana_proto::machine::BootPhaseRequest {})
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            println!("Boot phase: {}", resp.phase);
        }

        MachineCmd::Maintenance {
            enter,
            exit,
            reason,
        } => {
            if enter {
                let resp = client
                    .machine
                    .enter_maintenance(katana_proto::machine::MaintenanceRequest {
                        reason: reason.clone(),
                    })
                    .await
                    .map_err(KatanaError::from)?
                    .into_inner();
                println!(
                    "Maintenance mode {}: {}",
                    if resp.active { "enabled" } else { "failed" },
                    resp.message
                );
            } else if exit {
                let resp = client
                    .machine
                    .exit_maintenance(katana_proto::machine::MaintenanceRequest {
                        reason: String::new(),
                    })
                    .await
                    .map_err(KatanaError::from)?
                    .into_inner();
                println!(
                    "Maintenance mode {}: {}",
                    if resp.active {
                        "still active"
                    } else {
                        "disabled"
                    },
                    resp.message
                );
            } else {
                let resp = client
                    .machine
                    .get_maintenance_status(katana_proto::machine::MaintenanceStatusRequest {})
                    .await
                    .map_err(KatanaError::from)?
                    .into_inner();
                if resp.active {
                    println!("Maintenance mode: ACTIVE — {}", resp.reason);
                } else {
                    println!("Maintenance mode: inactive");
                }
            }
        }

        MachineCmd::Upgrade {
            image,
            preserve,
            stage,
        } => {
            println!(
                "{} upgrade from: {image}",
                if stage { "Staging" } else { "Initiating" }
            );

            let mut stream = client
                .machine
                .upgrade(katana_proto::machine::UpgradeRequest {
                    image: image.clone(),
                    preserve,
                    staged: stage,
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => {
                                println!("[{}%] {} — {}", event.progress_pct, event.phase, event.message);
                                if event.progress_pct >= 100 { break; }
                            }
                            Ok(None) => break,
                            Err(e) => { eprintln!("Stream error: {e}"); break; }
                        }
                    }
                    _ = &mut ctrl_c => break,
                }
            }
        }

        MachineCmd::Stats { interval } => {
            let mut stream = client
                .machine
                .stats(katana_proto::machine::StatsRequest {
                    interval_ms: interval * 1000,
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => {
                                let u = event.uptime_secs;
                                eprint!(
                                    "\rCPU {:.1}%  RAM {:.1}/{:.1} GiB  PROCS {}  UPTIME {}d {}h {}m   ",
                                    event.cpu_usage_pct, event.ram_used_gib, event.ram_total_gib,
                                    event.process_count, u/86400, (u%86400)/3600, (u%3600)/60,
                                );
                            }
                            Ok(None) => break,
                            Err(e) => { eprintln!("\nStream error: {e}"); break; }
                        }
                    }
                    _ = &mut ctrl_c => { eprintln!(); break; }
                }
            }
        }

        // ── Events ────────────────────────────────────────────────────────────
        MachineCmd::Events { follow } => {
            let mut stream = client
                .machine
                .events(katana_proto::machine::EventsRequest { follow })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            println!("{:<12}  {:<22}  DETAIL", "TIME(s)", "TYPE");
            println!("{}", "─".repeat(72));

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => print_machine_event(&event),
                            Ok(None) => break,
                            Err(e) => { eprintln!("Stream error: {e}"); break; }
                        }
                    }
                    _ = &mut ctrl_c => break,
                }
            }
        }

        // ── Bootstrap / ApplyConfig — handled in main.rs before client build ──
        MachineCmd::Bootstrap { .. } | MachineCmd::ApplyConfig { .. } => unreachable!(),

        // ── IssueCert ─────────────────────────────────────────────────────────
        MachineCmd::IssueCert {
            client_id,
            role,
            days,
            bootstrap_token: _,
            out_dir,
        } => {
            let resp = client
                .machine
                .issue_certificate(katana_proto::machine::IssueCertificateRequest {
                    client_id: client_id.clone(),
                    role: role.clone(),
                    validity_days: days,
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let out = match out_dir {
                Some(ref d) => std::path::PathBuf::from(d),
                None => {
                    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
                    std::path::PathBuf::from(home)
                        .join(".katana")
                        .join(&client_id)
                }
            };
            std::fs::create_dir_all(&out).map_err(|e| KatanaError::InvalidFile {
                path: out.clone(),
                reason: e.to_string(),
            })?;

            let cert_path = out.join("client.crt");
            let key_path = out.join("client.key");
            let ca_path = out.join("ca.crt");

            std::fs::write(&cert_path, &resp.client_cert_pem).map_err(|e| {
                KatanaError::InvalidFile {
                    path: cert_path.clone(),
                    reason: e.to_string(),
                }
            })?;
            std::fs::write(&key_path, &resp.client_key_pem).map_err(|e| {
                KatanaError::InvalidFile {
                    path: key_path.clone(),
                    reason: e.to_string(),
                }
            })?;
            std::fs::write(&ca_path, &resp.ca_cert_pem).map_err(|e| KatanaError::InvalidFile {
                path: ca_path.clone(),
                reason: e.to_string(),
            })?;

            // Restrict private key permissions on Unix.
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
            }

            // Encode as base64 for inline kataconfig embedding.
            let ca_b64 = crate::config::base64_encode(resp.ca_cert_pem.as_bytes());
            let crt_b64 = crate::config::base64_encode(resp.client_cert_pem.as_bytes());
            let key_b64 = crate::config::base64_encode(resp.client_key_pem.as_bytes());

            // Update kataconfig: write base64 certs into the active context.
            let kataconfig_path = crate::config::KatanaConfig::config_path();
            let mut kataconfig_updated = false;
            if let Ok(mut cfg) = crate::config::KatanaConfig::load_from(&kataconfig_path) {
                let ctx_name = cfg.active_context.clone();
                if let Some(ctx) = cfg.contexts.get_mut(&ctx_name) {
                    ctx.ca = ca_b64.clone();
                    ctx.crt = crt_b64.clone();
                    ctx.key = key_b64.clone();
                    if let Err(e) = cfg.save_to(&kataconfig_path) {
                        eprintln!("WARN: could not update kataconfig: {e}");
                    } else {
                        kataconfig_updated = true;
                    }
                }
            }

            println!(
                "Certificate issued for '{}' (role: {}, valid: {}d)",
                resp.client_id, resp.role, days
            );
            println!("  cert: {}", cert_path.display());
            println!("  key:  {}", key_path.display());
            println!("  ca:   {}", ca_path.display());
            if kataconfig_updated {
                println!();
                println!("kataconfig updated with inline base64 certs (active context).");
                println!("Run 'katanactl machine version' to verify mTLS connection.");
            } else {
                println!();
                println!("Add to kataconfig manually:");
                println!(
                    "  katanactl ctx add {} https://<node>:50051 \\",
                    resp.client_id
                );
                println!("    --crt {} \\", cert_path.display());
                println!("    --key {} \\", key_path.display());
                println!("    --ca  {}", ca_path.display());
            }
        }

        // ── RotateCA ──────────────────────────────────────────────────────────
        MachineCmd::RotateCa { ca_cert, ca_key } => {
            let new_ca_pem =
                std::fs::read_to_string(&ca_cert).map_err(|e| KatanaError::InvalidFile {
                    path: ca_cert.clone().into(),
                    reason: e.to_string(),
                })?;
            let new_ca_key_pem =
                std::fs::read_to_string(&ca_key).map_err(|e| KatanaError::InvalidFile {
                    path: ca_key.clone().into(),
                    reason: e.to_string(),
                })?;

            println!("Starting CA rotation...");

            let mut stream = client
                .machine
                .rotate_ca(katana_proto::machine::RotateCaRequest {
                    new_ca_pem,
                    new_ca_key_pem,
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);

            loop {
                tokio::select! {
                    msg = stream.message() => {
                        match msg {
                            Ok(Some(event)) => {
                                if event.error {
                                    eprintln!("  ERROR [{}]: {}", event.phase, event.message);
                                } else {
                                    println!("  [{}] {}", event.phase, event.message);
                                }
                                if event.phase == "Done" || event.error { break; }
                            }
                            Ok(None) => break,
                            Err(e) => { eprintln!("Stream error: {e}"); break; }
                        }
                    }
                    _ = &mut ctrl_c => break,
                }
            }
        }

        // ── Platform ─────────────────────────────────────────────────────────
        MachineCmd::Platform => {
            let resp = client
                .machine
                .get_platform_info(katana_proto::machine::PlatformInfoRequest {})
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            output::print(
                &PlatformInfoDisplay {
                    platform: resp.platform,
                    hostname: resp.hostname,
                    kvm_available: resp.kvm_available,
                    instance_id: resp.instance_id,
                    region: resp.region,
                    zone: resp.zone,
                    instance_type: resp.instance_type,
                    userdata: resp.userdata,
                    labels: resp.labels,
                },
                fmt,
            );
        }

        MachineCmd::Reset { wipe_data, reason } => {
            if wipe_data {
                eprintln!(
                    "WARNING: --wipe-data will destroy all data volumes. Press Ctrl-C to abort."
                );
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
            let resp = client
                .machine
                .reset(katana_proto::machine::ResetRequest { wipe_data, reason })
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            println!("{}", resp.message);
        }

        MachineCmd::Dmesg { tail, follow } => {
            let mut stream = client
                .machine
                .dmesg(katana_proto::machine::DmesgRequest { tail, follow })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            while let Some(event) = stream.message().await.map_err(KatanaError::from)? {
                println!(
                    "[{:>12}] {}",
                    event.timestamp_ns / 1_000_000_000,
                    event.message
                );
            }
        }

        MachineCmd::Mounts => {
            let resp = client
                .machine
                .mounts(katana_proto::machine::MountsRequest {})
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let mut table = output::styled_table(&[
                "DEVICE", "MOUNT", "FSTYPE", "SIZE", "USED", "AVAIL", "OPTIONS",
            ]);
            for m in &resp.mounts {
                let total = m.total_bytes;
                let used = m.used_bytes;
                let avail = m.avail_bytes;
                table.add_row([
                    m.device.as_str(),
                    m.mount_point.as_str(),
                    m.fs_type.as_str(),
                    &human_bytes(total),
                    &human_bytes(used),
                    &human_bytes(avail),
                    &m.options[..m.options.len().min(40)],
                ]);
            }
            println!("{table}");
        }

        MachineCmd::Df { paths } => {
            let mut stream = client
                .machine
                .disk_usage(katana_proto::machine::DiskUsageRequest { paths })
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let mut table = output::styled_table(&["PATH", "TOTAL", "USED", "AVAIL", "USE%"]);
            while let Some(entry) = stream.message().await.map_err(KatanaError::from)? {
                table.add_row([
                    entry.path.as_str(),
                    &human_bytes(entry.total_bytes),
                    &human_bytes(entry.used_bytes),
                    &human_bytes(entry.avail_bytes),
                    &format!("{:.1}%", entry.use_pct),
                ]);
            }
            println!("{table}");
        }

        MachineCmd::NetStats => {
            let resp = client
                .machine
                .network_stats(katana_proto::machine::NetworkStatsRequest {})
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let mut table = output::styled_table(&[
                "INTERFACE",
                "RX BYTES",
                "RX PKTS",
                "RX ERR",
                "TX BYTES",
                "TX PKTS",
                "TX ERR",
            ]);
            for iface in &resp.interfaces {
                table.add_row([
                    iface.name.as_str(),
                    &human_bytes(iface.rx_bytes),
                    &iface.rx_packets.to_string(),
                    &iface.rx_errors.to_string(),
                    &human_bytes(iface.tx_bytes),
                    &iface.tx_packets.to_string(),
                    &iface.tx_errors.to_string(),
                ]);
            }
            println!("{table}");
        }

        MachineCmd::ServiceList => {
            let resp = client
                .machine
                .service_list(katana_proto::machine::ServiceListRequest {})
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let mut table =
                output::styled_table(&["SERVICE", "STATE", "PID", "RESTARTS", "HEALTH"]);
            for svc in &resp.services {
                table.add_row([
                    svc.name.as_str(),
                    svc.state.as_str(),
                    &if svc.pid > 0 {
                        svc.pid.to_string()
                    } else {
                        "-".into()
                    },
                    &svc.restart_count.to_string(),
                    svc.health.as_str(),
                ]);
            }
            println!("{table}");
        }

        MachineCmd::ServiceStart { service } => {
            let resp = client
                .machine
                .service_start(katana_proto::machine::ServiceStartRequest { service })
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            println!("{}", resp.message);
            print_runtime_only_note(resp.runtime_only, &resp.persistence_note);
        }

        MachineCmd::ServiceStop { service } => {
            let resp = client
                .machine
                .service_stop(katana_proto::machine::ServiceStopRequest { service })
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            println!("{}", resp.message);
            print_runtime_only_note(resp.runtime_only, &resp.persistence_note);
        }

        MachineCmd::ServiceRestart { service } => {
            let resp = client
                .machine
                .service_restart(katana_proto::machine::ServiceRestartRequest { service })
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            println!("{}", resp.message);
            print_runtime_only_note(resp.runtime_only, &resp.persistence_note);
        }

        MachineCmd::Security => {
            let resp = client
                .machine
                .get_security_state(katana_proto::machine::SecurityStateRequest {})
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            match fmt {
                OutputFormat::Json => println!(
                    "{}",
                    serde_json::json!({
                        "secure_boot": resp.secure_boot_enabled,
                        "secure_boot_state": resp.secure_boot_state,
                        "tpm_present": resp.tpm_present,
                        "fips_enabled": resp.fips_enabled,
                        "kernel_modules_signed": resp.kernel_modules_signed,
                        "pcr_sha256_values": resp.pcr_sha256_values,
                    })
                ),
                _ => {
                    let mut pcrs = resp.pcr_sha256_values.into_iter().collect::<Vec<_>>();
                    pcrs.sort_unstable_by_key(|(index, _)| *index);
                    let mut table = output::styled_table(&["PROPERTY", "VALUE"]);
                    table.add_row(vec![
                        "Secure Boot",
                        if resp.secure_boot_enabled {
                            "enabled"
                        } else {
                            "disabled"
                        },
                    ]);
                    table.add_row(vec!["Secure Boot State", &resp.secure_boot_state]);
                    table.add_row(vec![
                        "TPM Present",
                        if resp.tpm_present { "yes" } else { "no" },
                    ]);
                    table.add_row(vec![
                        "FIPS Mode",
                        if resp.fips_enabled {
                            "enabled"
                        } else {
                            "disabled"
                        },
                    ]);
                    table.add_row(vec![
                        "Kernel Modules Signed",
                        if resp.kernel_modules_signed {
                            "enforced"
                        } else {
                            "not enforced"
                        },
                    ]);
                    for (index, value) in pcrs {
                        table.add_row(vec![format!("PCR {index} SHA256"), value]);
                    }
                    println!("{table}");
                }
            }
        }

        MachineCmd::Quote {
            nonce_hex,
            pcrs,
            output,
            ak_public,
            ak_registry,
            policy,
            policy_output,
            policy_machine_config,
            eventlog,
        } => {
            let resp = client
                .machine
                .issue_tpm_quote(katana_proto::machine::TpmQuoteRequest {
                    nonce_hex: nonce_hex.clone(),
                    pcrs,
                })
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            let bundle = TpmQuoteBundle::from_response(resp);
            let output = output.unwrap_or_else(|| "katana-tpm-quote.json".into());
            let json = serde_json::to_string_pretty(&bundle)
                .map_err(|error| KatanaError::Other(error.to_string()))?;
            std::fs::write(&output, json)?;
            let verified = if let Some(ak_public) = ak_public {
                verify_tpm_quote_bundle(&bundle, &ak_public)?
            } else {
                false
            };
            let ak_registry_verified = if let Some(ak_registry) = ak_registry {
                verify_tpm_ak_registry(&bundle, &ak_registry)?;
                true
            } else {
                false
            };
            let policy_verified = if let Some(policy) = policy {
                verify_tpm_quote_policy(&bundle, &policy, eventlog.as_deref())?;
                true
            } else {
                false
            };
            let policy_output = if let Some(policy_output) = policy_output {
                let loaded_policy_config = if let Some(path) = policy_machine_config.as_deref() {
                    Some(
                        load_machine_config(path)
                            .map_err(|error| {
                                KatanaError::Other(format!(
                                    "load policy MachineConfig {path}: {error}"
                                ))
                            })?
                            .config,
                    )
                } else {
                    None
                };
                let baseline = TpmQuotePolicy::from_bundle(
                    &bundle,
                    Some(format!("quote:{output}")),
                    loaded_policy_config.as_ref(),
                    eventlog
                        .as_deref()
                        .map(file_sha256_hex)
                        .transpose()
                        .map_err(|error| {
                            KatanaError::Other(format!("hash TPM eventlog: {error}"))
                        })?,
                )
                .with_eventlog_replay(eventlog.as_deref())
                .map_err(|error| {
                    KatanaError::Other(format!("prepare TPM eventlog replay context: {error}"))
                })?;
                let json = serde_json::to_string_pretty(&baseline)
                    .map_err(|error| KatanaError::Other(error.to_string()))?;
                std::fs::write(&policy_output, json)?;
                Some(policy_output)
            } else {
                None
            };
            match fmt {
                OutputFormat::Json => println!(
                    "{}",
                    serde_json::json!({
                        "output": output,
                        "bank": bundle.bank,
                        "pcrs": bundle.pcrs,
                        "nonce_hex": bundle.nonce_hex,
                        "verified": verified,
                        "ak_registry_verified": ak_registry_verified,
                        "policy_verified": policy_verified,
                        "policy_output": policy_output,
                        "verifier_hint": bundle.verifier_hint,
                    })
                ),
                _ => {
                    let pcrs = bundle
                        .pcrs
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(",");
                    let verified_label = if verified { "yes" } else { "not requested" };
                    let mut table = output::styled_table(&["FIELD", "VALUE"]);
                    table.add_row(vec!["Bundle", &output]);
                    table.add_row(vec!["Bank", &bundle.bank]);
                    table.add_row(vec!["PCRs", &pcrs]);
                    table.add_row(vec!["Nonce", &bundle.nonce_hex]);
                    table.add_row(vec!["Verified locally", verified_label]);
                    table.add_row(vec![
                        "AK registry",
                        if ak_registry_verified {
                            "yes"
                        } else {
                            "not requested"
                        },
                    ]);
                    table.add_row(vec![
                        "Policy verified",
                        if policy_verified {
                            "yes"
                        } else {
                            "not requested"
                        },
                    ]);
                    table.add_row(vec![
                        "Policy baseline",
                        policy_output.as_deref().unwrap_or("not requested"),
                    ]);
                    table.add_row(vec!["Verifier", &bundle.verifier_hint]);
                    println!("{table}");
                }
            }
        }

        MachineCmd::Diagnostics => {
            let resp = client
                .machine
                .get_diagnostics(katana_proto::machine::DiagnosticsRequest {})
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            match fmt {
                OutputFormat::Json => {
                    let checks: Vec<serde_json::Value> = resp
                        .checks
                        .iter()
                        .map(|c| {
                            serde_json::json!({
                                "name": c.name,
                                "status": match c.status { 0 => "OK", 1 => "WARN", _ => "FAIL" },
                                "message": c.message,
                            })
                        })
                        .collect();
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&checks).unwrap_or_default()
                    );
                }
                _ => {
                    let mut table = output::styled_table(&["CHECK", "STATUS", "MESSAGE"]);
                    for c in &resp.checks {
                        let status = match c.status {
                            0 => "OK",
                            1 => "WARN",
                            _ => "FAIL",
                        };
                        table.add_row(vec![&c.name, status, &c.message]);
                    }
                    println!("{table}");
                }
            }
        }

        MachineCmd::BootStatus => {
            let resp = client
                .machine
                .get_boot_status(katana_proto::machine::BootStatusRequest {})
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            match fmt {
                OutputFormat::Json => println!(
                    "{}",
                    serde_json::json!({
                        "slot": resp.slot,
                        "confirmed": resp.confirmed,
                        "attempt_count": resp.attempt_count,
                        "efi_available": resp.efi_available,
                        "next_slot": resp.next_slot,
                        "last_boot_slot": resp.last_boot_slot,
                        "meta_available": resp.meta_available,
                        "schematic_id": resp.schematic_id,
                        "rootfs_sha256": resp.rootfs_sha256,
                        "verity_root_hash": resp.verity_root_hash,
                    })
                ),
                _ => {
                    let mut table = output::styled_table(&["PROPERTY", "VALUE"]);
                    table.add_row(vec!["Active Slot", &resp.slot]);
                    if !resp.next_slot.is_empty() {
                        table.add_row(vec!["Next Slot", &resp.next_slot]);
                    }
                    if !resp.last_boot_slot.is_empty() {
                        table.add_row(vec!["Last Boot Slot", &resp.last_boot_slot]);
                    }
                    table.add_row(vec![
                        "Boot Confirmed",
                        if resp.confirmed { "yes" } else { "no" },
                    ]);
                    table.add_row(vec!["Attempt Count", &resp.attempt_count.to_string()]);
                    table.add_row(vec![
                        "EFI Available",
                        if resp.efi_available { "yes" } else { "no" },
                    ]);
                    table.add_row(vec![
                        "META Available",
                        if resp.meta_available { "yes" } else { "no" },
                    ]);
                    if !resp.schematic_id.is_empty() {
                        table.add_row(vec!["Schematic ID", &resp.schematic_id]);
                    }
                    if !resp.rootfs_sha256.is_empty() {
                        table.add_row(vec!["Rootfs SHA-256", &resp.rootfs_sha256]);
                    }
                    if !resp.verity_root_hash.is_empty() {
                        table.add_row(vec!["Verity Root Hash", &resp.verity_root_hash]);
                    }
                    println!("{table}");
                }
            }
        }

        MachineCmd::Sbom => {
            let resp = client
                .machine
                .get_sbom(katana_proto::machine::SbomRequest {})
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            match fmt {
                OutputFormat::Json => println!("{}", serde_json::to_string_pretty(&resp.items.iter().map(|i| serde_json::json!({
                    "name": i.name, "version": i.version, "license": i.license, "supplier": i.supplier,
                })).collect::<Vec<_>>()).unwrap_or_default()),
                _ => {
                    let mut table = output::styled_table(&["NAME", "VERSION", "LICENSE", "SUPPLIER"]);
                    for item in &resp.items {
                        table.add_row(vec![&item.name, &item.version, &item.license, &item.supplier]);
                    }
                    println!("{table}");
                    if resp.items.is_empty() {
                        println!("(no SBOM files found — place *.spdx.json in /usr/lib/katana/sbom/)");
                    }
                }
            }
        }

        MachineCmd::Members => {
            let resp = client
                .machine
                .get_cluster_members(katana_proto::machine::ClusterMembersRequest {})
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            match fmt {
                OutputFormat::Json => println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &resp
                            .members
                            .iter()
                            .map(|m| serde_json::json!({
                                "node_id": m.node_id, "grpc_endpoint": m.grpc_endpoint,
                            }))
                            .collect::<Vec<_>>()
                    )
                    .unwrap_or_default()
                ),
                _ => {
                    let mut table =
                        output::styled_table(&["NODE ID", "GRPC ENDPOINT", "VXLAN ENDPOINT"]);
                    for m in &resp.members {
                        table.add_row(vec![&m.node_id, &m.grpc_endpoint, &m.vxlan_endpoint]);
                    }
                    println!("{table}");
                    if resp.members.is_empty() {
                        println!("(no members — configure machine.discovery in config.yaml)");
                    }
                }
            }
        }

        MachineCmd::AuditLog { lines } => {
            let mut stream = client
                .machine
                .get_audit_log(katana_proto::machine::AuditLogRequest { lines })
                .await
                .map_err(KatanaError::from)?
                .into_inner();
            while let Some(ev) = stream.message().await.map_err(KatanaError::from)? {
                println!("{} [{}] {:?}", ev.timestamp_unix, ev.event_type, ev.fields);
            }
        }

        MachineCmd::SupportBundle { output } => {
            let mut bundle = collect_support_bundle(client).await?;
            redact_support_bundle(&mut bundle);
            let path = output.unwrap_or_else(|| "katana-support-bundle.json".to_string());
            let bytes =
                serde_json::to_vec_pretty(&bundle).map_err(|e| KatanaError::InvalidFile {
                    path: PathBuf::from(&path),
                    reason: format!("serialize support bundle: {e}"),
                })?;
            std::fs::write(&path, bytes).map_err(|e| KatanaError::InvalidFile {
                path: PathBuf::from(&path),
                reason: format!("write support bundle: {e}"),
            })?;
            println!("Support bundle written: {path}");
        }

        MachineCmd::Recover {
            output,
            force_slot,
            clear_staged_upgrade,
            reset_state,
            reboot,
            reason,
        } => {
            let mutation_count = usize::from(force_slot.is_some())
                + usize::from(clear_staged_upgrade)
                + usize::from(reset_state);
            if mutation_count > 1 {
                return Err(KatanaError::Other(
                    "select exactly one recovery mutation".into(),
                ));
            }
            if mutation_count == 1 {
                let (action, slot) = if let Some(slot) = force_slot {
                    (
                        katana_proto::machine::RecoveryAction::RecoveryForceSlot as i32,
                        slot.clone(),
                    )
                } else if clear_staged_upgrade {
                    (
                        katana_proto::machine::RecoveryAction::RecoveryClearStagedUpgrade as i32,
                        String::new(),
                    )
                } else {
                    (
                        katana_proto::machine::RecoveryAction::RecoveryRequestStateReset as i32,
                        String::new(),
                    )
                };
                let response = client
                    .machine
                    .recover(katana_proto::machine::RecoveryRequest {
                        action,
                        slot,
                        reboot,
                        reason: reason.clone(),
                    })
                    .await
                    .map_err(KatanaError::from)?
                    .into_inner();
                println!("{}", response.message);
                if !response.boot_meta_json.is_empty() {
                    println!("{}", response.boot_meta_json);
                }
                return Ok(());
            }

            let mut report = collect_recovery_report(client).await?;
            redact_support_bundle(&mut report);
            let path = output.unwrap_or_else(|| "katana-recovery-report.json".to_string());
            let bytes =
                serde_json::to_vec_pretty(&report).map_err(|e| KatanaError::InvalidFile {
                    path: PathBuf::from(&path),
                    reason: format!("serialize recovery report: {e}"),
                })?;
            std::fs::write(&path, bytes).map_err(|e| KatanaError::InvalidFile {
                path: PathBuf::from(&path),
                reason: format!("write recovery report: {e}"),
            })?;
            println!("Recovery report written: {path}");
            println!("Recovery mutations are API-only: use --force-slot, --clear-staged-upgrade, or --reset-state after reviewing the report.");
        }

        // Handled in main.rs before gRPC client is built.
        MachineCmd::GenConfig { .. } => unreachable!(),
    }

    Ok(())
}

fn human_bytes(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;
    if bytes >= GB {
        format!("{:.1}G", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1}M", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1}K", bytes as f64 / KB as f64)
    } else {
        format!("{bytes}B")
    }
}

async fn collect_support_bundle(client: &mut KatanaClient) -> Result<serde_json::Value> {
    let generated_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();

    let version = match client
        .machine
        .get_version(katana_proto::machine::VersionRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!({
                "version": resp.version,
                "build_hash": resp.build_hash,
                "kernel_version": resp.kernel_version,
                "arch": resp.arch,
            })
        }
        Err(status) => rpc_error_json(status),
    };

    let config = match client
        .machine
        .get_config(katana_proto::machine::GetConfigRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!({
                "hostname": resp.hostname,
                "config_yaml": resp.config_yaml,
            })
        }
        Err(status) => rpc_error_json(status),
    };

    let phase = match client
        .machine
        .get_boot_phase(katana_proto::machine::BootPhaseRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!({ "phase": resp.phase })
        }
        Err(status) => rpc_error_json(status),
    };

    let platform = match client
        .machine
        .get_platform_info(katana_proto::machine::PlatformInfoRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!({
                "platform": resp.platform,
                "hostname": resp.hostname,
                "instance_id": resp.instance_id,
                "region": resp.region,
                "zone": resp.zone,
                "instance_type": resp.instance_type,
                "labels": resp.labels,
                "kvm_available": resp.kvm_available,
            })
        }
        Err(status) => rpc_error_json(status),
    };

    let mounts = match client
        .machine
        .mounts(katana_proto::machine::MountsRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!(resp
                .mounts
                .into_iter()
                .map(|mount| json!({
                    "device": mount.device,
                    "mount_point": mount.mount_point,
                    "fs_type": mount.fs_type,
                    "options": mount.options,
                    "total_bytes": mount.total_bytes,
                    "used_bytes": mount.used_bytes,
                    "avail_bytes": mount.avail_bytes,
                }))
                .collect::<Vec<_>>())
        }
        Err(status) => rpc_error_json(status),
    };

    let network = match client
        .machine
        .network_stats(katana_proto::machine::NetworkStatsRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!(resp
                .interfaces
                .into_iter()
                .map(|iface| json!({
                    "name": iface.name,
                    "rx_bytes": iface.rx_bytes,
                    "rx_packets": iface.rx_packets,
                    "rx_errors": iface.rx_errors,
                    "rx_dropped": iface.rx_dropped,
                    "tx_bytes": iface.tx_bytes,
                    "tx_packets": iface.tx_packets,
                    "tx_errors": iface.tx_errors,
                    "tx_dropped": iface.tx_dropped,
                }))
                .collect::<Vec<_>>())
        }
        Err(status) => rpc_error_json(status),
    };

    let services = match client
        .machine
        .service_list(katana_proto::machine::ServiceListRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!(resp
                .services
                .into_iter()
                .map(|service| json!({
                    "name": service.name,
                    "state": service.state,
                    "pid": service.pid,
                    "restart_count": service.restart_count,
                    "health": service.health,
                }))
                .collect::<Vec<_>>())
        }
        Err(status) => rpc_error_json(status),
    };

    let security = match client
        .machine
        .get_security_state(katana_proto::machine::SecurityStateRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!({
                "secure_boot_enabled": resp.secure_boot_enabled,
                "tpm_present": resp.tpm_present,
                "fips_enabled": resp.fips_enabled,
                "kernel_modules_signed": resp.kernel_modules_signed,
                "secure_boot_state": resp.secure_boot_state,
                "pcr_sha256_values": resp.pcr_sha256_values,
            })
        }
        Err(status) => rpc_error_json(status),
    };

    let diagnostics = match client
        .machine
        .get_diagnostics(katana_proto::machine::DiagnosticsRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!(resp
                .checks
                .into_iter()
                .map(|check| json!({
                    "name": check.name,
                    "status": check.status,
                    "message": check.message,
                    "last_changed_unix": check.last_changed_unix,
                }))
                .collect::<Vec<_>>())
        }
        Err(status) => rpc_error_json(status),
    };

    let boot_status = match client
        .machine
        .get_boot_status(katana_proto::machine::BootStatusRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!({
                "slot": resp.slot,
                "confirmed": resp.confirmed,
                "attempt_count": resp.attempt_count,
                "efi_available": resp.efi_available,
                "next_slot": resp.next_slot,
                "last_boot_slot": resp.last_boot_slot,
                "meta_available": resp.meta_available,
                "schematic_id": resp.schematic_id,
                "rootfs_sha256": resp.rootfs_sha256,
                "verity_root_hash": resp.verity_root_hash,
            })
        }
        Err(status) => rpc_error_json(status),
    };

    let disks = match client
        .machine
        .get_disks(katana_proto::machine::GetDisksRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!(resp
                .disks
                .into_iter()
                .map(|disk| json!({
                    "device": disk.device,
                    "model": disk.model,
                    "size_bytes": disk.size_bytes,
                    "transport": disk.transport,
                    "read_only": disk.read_only,
                    "in_use": disk.in_use,
                    "partition_table": disk.partition_table,
                }))
                .collect::<Vec<_>>())
        }
        Err(status) => rpc_error_json(status),
    };

    let resources = collect_resource_graph(client).await;
    let dependencies = match client
        .resource
        .inspect_dependencies(katana_proto::resource::InspectDepsRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!(resp
                .edges
                .into_iter()
                .map(|edge| json!({
                    "controller": edge.controller,
                    "kind": edge.kind,
                    "resource_type": edge.resource_type,
                }))
                .collect::<Vec<_>>())
        }
        Err(status) => rpc_error_json(status),
    };

    Ok(json!({
        "kind": "KatanaSupportBundle",
        "api_version": "katana.io/v1alpha1",
        "generated_at_unix": generated_at_unix,
        "version": version,
        "config": config,
        "phase": phase,
        "platform": platform,
        "mounts": mounts,
        "network": network,
        "services": services,
        "security": security,
        "diagnostics": diagnostics,
        "boot_status": boot_status,
        "disks": disks,
        "resources": resources,
        "dependencies": dependencies,
    }))
}

async fn collect_recovery_report(client: &mut KatanaClient) -> Result<serde_json::Value> {
    let generated_at_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();

    let boot_status = match client
        .machine
        .get_boot_status(katana_proto::machine::BootStatusRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!({
                "slot": resp.slot,
                "confirmed": resp.confirmed,
                "attempt_count": resp.attempt_count,
                "efi_available": resp.efi_available,
                "next_slot": resp.next_slot,
                "last_boot_slot": resp.last_boot_slot,
                "meta_available": resp.meta_available,
                "schematic_id": resp.schematic_id,
                "rootfs_sha256": resp.rootfs_sha256,
                "verity_root_hash": resp.verity_root_hash,
            })
        }
        Err(status) => rpc_error_json(status),
    };

    let maintenance = match client
        .machine
        .get_maintenance_status(katana_proto::machine::MaintenanceStatusRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!({
                "active": resp.active,
                "reason": resp.reason,
            })
        }
        Err(status) => rpc_error_json(status),
    };

    let diagnostics = match client
        .machine
        .get_diagnostics(katana_proto::machine::DiagnosticsRequest {})
        .await
    {
        Ok(resp) => {
            let resp = resp.into_inner();
            json!(resp
                .checks
                .into_iter()
                .map(|check| json!({
                    "name": check.name,
                    "status": check.status,
                    "message": check.message,
                    "last_changed_unix": check.last_changed_unix,
                }))
                .collect::<Vec<_>>())
        }
        Err(status) => rpc_error_json(status),
    };

    let resources = collect_named_resources(
        client,
        &[
            "BootMetadata",
            "FactoryArtifact",
            "UpgradeHealthPolicy",
            "MachineConfig",
            "NetworkLease",
            "RuntimeStatus",
            "StateDisk",
        ],
    )
    .await;

    Ok(json!({
        "kind": "KatanaRecoveryReport",
        "api_version": "katana.io/v1alpha1",
        "generated_at_unix": generated_at_unix,
        "maintenance": maintenance,
        "boot_status": boot_status,
        "diagnostics": diagnostics,
        "resources": resources,
        "recommended_api_only_actions": [
            "If the pending slot is unhealthy, leave META attempts intact and reboot to let rollback policy continue.",
            "If STATE is corrupt, enter maintenance mode and apply a known-good MachineConfig.",
            "If artifact parity is suspect, regenerate from the factory schematic and restage upgrade through the API."
        ],
    }))
}

async fn collect_resource_graph(client: &mut KatanaClient) -> serde_json::Value {
    collect_named_resources(
        client,
        &[
            "MachineConfig",
            "BootMetadata",
            "Service",
            "NetworkLink",
            "NetworkAddress",
            "NetworkLease",
            "StateDisk",
            "PkiIdentity",
            "RuntimeStatus",
            "RuntimeClass",
            "FactoryArtifact",
            "UpgradeHealthPolicy",
            "ExtensionStatus",
        ],
    )
    .await
}

async fn collect_named_resources(client: &mut KatanaClient, kinds: &[&str]) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for kind in kinds {
        let value = match client
            .resource
            .get_resource(katana_proto::resource::GetResourceRequest {
                r#type: (*kind).to_string(),
                id: String::new(),
            })
            .await
        {
            Ok(resp) => {
                let resp = resp.into_inner();
                json!(resp
                    .resources
                    .into_iter()
                    .map(resource_to_support_json)
                    .collect::<Vec<_>>())
            }
            Err(status) => rpc_error_json(status),
        };
        out.insert((*kind).to_string(), value);
    }
    serde_json::Value::Object(out)
}

fn resource_to_support_json(resource: katana_proto::resource::Resource) -> serde_json::Value {
    let parsed = parse_json_value(&resource.spec_json);
    let mut out = serde_json::Map::from_iter([
        ("type".to_string(), json!(resource.r#type)),
        ("id".to_string(), json!(resource.id)),
        ("name".to_string(), json!(resource.name)),
        ("phase".to_string(), json!(resource.phase)),
        ("namespace".to_string(), json!(resource.namespace)),
        ("generation".to_string(), json!(resource.generation)),
    ]);

    if let Some(machine) = parsed.as_object() {
        if machine.contains_key("spec")
            || machine.contains_key("status")
            || machine.contains_key("dependencies")
        {
            out.insert(
                "spec".to_string(),
                machine
                    .get("spec")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            out.insert(
                "status".to_string(),
                machine
                    .get("status")
                    .cloned()
                    .unwrap_or(serde_json::Value::Null),
            );
            out.insert(
                "dependencies".to_string(),
                machine
                    .get("dependencies")
                    .cloned()
                    .unwrap_or_else(|| json!([])),
            );
            if let Some(observed_at) = machine.get("observed_at") {
                out.insert("observed_at".to_string(), observed_at.clone());
            }
            return serde_json::Value::Object(out);
        }
    }

    out.insert("spec".to_string(), parsed);
    serde_json::Value::Object(out)
}

fn parse_json_value(raw: &str) -> serde_json::Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return serde_json::Value::Null;
    }
    serde_json::from_str(trimmed).unwrap_or_else(|_| serde_json::Value::String(trimmed.to_string()))
}

fn redact_support_bundle(value: &mut serde_json::Value) {
    redact_json_value(value, None);
}

fn redact_json_value(value: &mut serde_json::Value, key: Option<&str>) {
    if let Some(key) = key {
        if is_sensitive_key(key) {
            *value = serde_json::Value::String("<redacted>".into());
            return;
        }
        if key == "config_yaml" {
            if let Some(yaml) = value.as_str() {
                *value = serde_json::Value::String(redact_config_yaml(yaml));
            }
            return;
        }
    }

    match value {
        serde_json::Value::Object(map) => {
            for (key, value) in map.iter_mut() {
                redact_json_value(value, Some(key));
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_value(item, None);
            }
        }
        serde_json::Value::String(text) if looks_like_pem_private_key(text) => {
            *value = serde_json::Value::String("<redacted>".into());
        }
        _ => {}
    }
}

fn redact_config_yaml(yaml: &str) -> String {
    let parsed: std::result::Result<serde_yaml::Value, _> = serde_yaml::from_str(yaml);
    let Ok(mut value) = parsed else {
        return "<redacted: invalid or unavailable machine config YAML>".into();
    };
    redact_yaml_value(&mut value, None);
    serde_yaml::to_string(&value).unwrap_or_else(|_| "<redacted: machine config YAML>".into())
}

fn redact_yaml_value(value: &mut serde_yaml::Value, key: Option<&str>) {
    if let Some(key) = key {
        if is_sensitive_key(key) {
            *value = serde_yaml::Value::String("<redacted>".into());
            return;
        }
    }

    match value {
        serde_yaml::Value::Mapping(map) => {
            for (key, value) in map.iter_mut() {
                let key = key.as_str();
                redact_yaml_value(value, key);
            }
        }
        serde_yaml::Value::Sequence(items) => {
            for item in items {
                redact_yaml_value(item, None);
            }
        }
        serde_yaml::Value::String(text) if looks_like_pem_private_key(text) => {
            *value = serde_yaml::Value::String("<redacted>".into());
        }
        _ => {}
    }
}

fn is_sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    key == "key"
        || key.ends_with("_key")
        || key.ends_with("-key")
        || key.contains("private_key")
        || key.contains("bootstrap_token")
        || key.contains("join_token")
        || key.contains("password")
        || key.contains("secret")
        || key.contains("credential")
        || key.contains("client_key")
        || key.contains("ca_key")
}

fn looks_like_pem_private_key(value: &str) -> bool {
    value.contains("-----BEGIN") && value.contains("PRIVATE KEY-----")
}

fn verify_tpm_quote_bundle(bundle: &TpmQuoteBundle, ak_public: &str) -> Result<bool> {
    let workdir = std::env::temp_dir().join(format!(
        "katanactl-tpm-verify-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default()
    ));
    std::fs::create_dir_all(&workdir)?;
    let nonce_path = workdir.join("nonce.bin");
    let quote_path = workdir.join("quote.bin");
    let sig_path = workdir.join("quote.sig");
    let pcr_path = workdir.join("pcr.bin");
    std::fs::write(&nonce_path, decode_hex_bytes(&bundle.nonce_hex)?)?;
    std::fs::write(&quote_path, decode_hex_bytes(&bundle.quote_blob_hex)?)?;
    std::fs::write(&sig_path, decode_hex_bytes(&bundle.signature_hex)?)?;
    std::fs::write(&pcr_path, decode_hex_bytes(&bundle.pcr_digest_hex)?)?;

    let output = std::process::Command::new("tpm2_checkquote")
        .args([
            "-u",
            ak_public,
            "-m",
            quote_path.to_str().unwrap_or_default(),
            "-s",
            sig_path.to_str().unwrap_or_default(),
            "-f",
            pcr_path.to_str().unwrap_or_default(),
            "-q",
            nonce_path.to_str().unwrap_or_default(),
        ])
        .output()?;
    let _ = std::fs::remove_dir_all(&workdir);
    if output.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    Err(KatanaError::Other(format!(
        "tpm2_checkquote failed: {}",
        stderr.trim()
    )))
}

fn verify_tpm_quote_policy(
    bundle: &TpmQuoteBundle,
    policy_path: &str,
    eventlog_path: Option<&str>,
) -> Result<()> {
    let data = std::fs::read_to_string(policy_path)?;
    let policy: TpmQuotePolicy =
        serde_json::from_str(&data).map_err(|error| KatanaError::Other(error.to_string()))?;
    if policy.schema_version != "katana.io/tpm-quote-policy/v1alpha1" {
        return Err(KatanaError::Other(format!(
            "unsupported TPM quote policy schema: {}",
            policy.schema_version
        )));
    }
    if !policy.bank.eq_ignore_ascii_case(&bundle.bank) {
        return Err(KatanaError::Other(format!(
            "TPM quote bank mismatch: policy={} quote={}",
            policy.bank, bundle.bank
        )));
    }
    if policy.pcr_sha256_values.is_empty() {
        return Err(KatanaError::Other(
            "TPM quote policy must include at least one expected PCR value".into(),
        ));
    }
    verify_tpm_policy_factory_binding(&policy)?;
    verify_tpm_policy_eventlog_binding(&policy, eventlog_path)?;
    verify_tpm_policy_eventlog_replay(&policy, eventlog_path)?;
    verify_tpm_policy_ak_binding(bundle, &policy)?;
    verify_tpm_policy_pcr_derivation(&policy)?;
    for (pcr, expected) in &policy.pcr_sha256_values {
        let Some(actual) = bundle.pcr_sha256_values.get(pcr) else {
            return Err(KatanaError::Other(format!(
                "TPM quote missing PCR {pcr} required by policy"
            )));
        };
        if !expected.eq_ignore_ascii_case(actual) {
            return Err(KatanaError::Other(format!(
                "TPM PCR {pcr} mismatch: expected {} got {}",
                expected, actual
            )));
        }
    }
    Ok(())
}

fn verify_tpm_policy_pcr_derivation(policy: &TpmQuotePolicy) -> Result<()> {
    let Some(derivation) = policy.pcr_derivation.as_ref() else {
        return Err(KatanaError::Other(
            "TPM quote policy must include pcr_derivation metadata".into(),
        ));
    };
    if derivation.schema_version != "katana.io/tpm-pcr-derivation/v1alpha1" {
        return Err(KatanaError::Other(format!(
            "unsupported TPM PCR derivation schema: {}",
            derivation.schema_version
        )));
    }
    if policy.factory_lock.is_some() && !derivation.factory_bound {
        return Err(KatanaError::Other(
            "TPM PCR derivation must be marked factory_bound when factory_lock is present".into(),
        ));
    }
    if policy.eventlog_sha256.is_some() && !derivation.eventlog_bound {
        return Err(KatanaError::Other(
            "TPM PCR derivation must be marked eventlog_bound when eventlog_sha256 is present"
                .into(),
        ));
    }
    Ok(())
}

fn verify_tpm_policy_eventlog_replay(
    policy: &TpmQuotePolicy,
    eventlog_path: Option<&str>,
) -> Result<()> {
    let Some(replay) = policy.eventlog_replay.as_ref() else {
        return Ok(());
    };
    if replay.schema_version != "katana.io/tpm-eventlog-replay/v1alpha1" {
        return Err(KatanaError::Other(format!(
            "unsupported TPM eventlog replay schema: {}",
            replay.schema_version
        )));
    }
    let Some(path) = eventlog_path else {
        return Err(KatanaError::Other(
            "TPM quote policy includes eventlog_replay; pass --eventlog".into(),
        ));
    };
    let actual_hash = file_sha256_hex(path)?;
    let actual_size = std::fs::metadata(path)?.len();
    if !actual_hash.eq_ignore_ascii_case(&replay.sha256) {
        return Err(KatanaError::Other(format!(
            "TPM eventlog replay digest mismatch: expected {} got {}",
            replay.sha256, actual_hash
        )));
    }
    if actual_size != replay.size_bytes {
        return Err(KatanaError::Other(format!(
            "TPM eventlog replay size mismatch: expected {} got {}",
            replay.size_bytes, actual_size
        )));
    }
    if !replay.pcr_sha256_values.is_empty() {
        let replayed = replay_tpm_eventlog_sha256(path)?;
        for (pcr, expected) in &replay.pcr_sha256_values {
            let Some(actual) = replayed.get(pcr) else {
                return Err(KatanaError::Other(format!(
                    "TPM eventlog replay missing PCR {pcr}"
                )));
            };
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(KatanaError::Other(format!(
                    "TPM eventlog replay PCR {pcr} changed: expected {expected} got {actual}"
                )));
            }
            let Some(quoted) = policy.pcr_sha256_values.get(pcr) else {
                return Err(KatanaError::Other(format!(
                    "TPM quote policy missing replayed PCR {pcr}"
                )));
            };
            if !quoted.eq_ignore_ascii_case(actual) {
                return Err(KatanaError::Other(format!(
                    "TPM replayed PCR {pcr} does not match quote baseline: replayed {actual} quote {quoted}"
                )));
            }
        }
    }
    Ok(())
}

fn replay_tpm_eventlog_sha256(path: &str) -> Result<std::collections::BTreeMap<u32, String>> {
    let data = std::fs::read(path)?;
    replay_tcg_eventlog_sha256(&data)
}

fn replay_tcg_eventlog_sha256(data: &[u8]) -> Result<std::collections::BTreeMap<u32, String>> {
    let mut offset = 0usize;
    let Some(first_pcr) = read_u32_le(data, &mut offset) else {
        return Ok(Default::default());
    };
    let Some(_first_event_type) = read_u32_le(data, &mut offset) else {
        return Ok(Default::default());
    };
    if data.len().saturating_sub(offset) < 20 {
        return Ok(Default::default());
    }
    offset += 20;
    let Some(first_event_size) = read_u32_le(data, &mut offset) else {
        return Ok(Default::default());
    };
    let event_size = first_event_size as usize;
    if data.len().saturating_sub(offset) < event_size {
        return Err(KatanaError::Other(
            "TPM eventlog first event size exceeds file length".into(),
        ));
    }
    let first_event = &data[offset..offset + event_size];
    offset += event_size;

    let sha256_digest_size = tcg_spec_sha256_digest_size(first_event).unwrap_or(32);
    let mut pcrs: std::collections::BTreeMap<u32, [u8; 32]> = Default::default();
    if first_pcr < 24 {
        pcrs.entry(first_pcr).or_insert([0u8; 32]);
    }

    while offset < data.len() {
        let Some(pcr_index) = read_u32_le(data, &mut offset) else {
            break;
        };
        let Some(_event_type) = read_u32_le(data, &mut offset) else {
            break;
        };
        let Some(digest_count) = read_u32_le(data, &mut offset) else {
            break;
        };
        let mut sha256_digest: Option<Vec<u8>> = None;
        for _ in 0..digest_count {
            let Some(algorithm_id) = read_u16_le(data, &mut offset) else {
                return Err(KatanaError::Other(
                    "TPM eventlog digest entry truncated before algorithm id".into(),
                ));
            };
            let digest_len = match algorithm_id {
                0x0004 => 20,                 // TPM_ALG_SHA1
                0x000B => sha256_digest_size, // TPM_ALG_SHA256
                0x000C => 48,                 // TPM_ALG_SHA384
                0x000D => 64,                 // TPM_ALG_SHA512
                0x0012 => 32,                 // TPM_ALG_SM3_256
                other => {
                    return Err(KatanaError::Other(format!(
                        "unsupported TPM eventlog digest algorithm 0x{other:04x}"
                    )));
                }
            };
            if data.len().saturating_sub(offset) < digest_len {
                return Err(KatanaError::Other(
                    "TPM eventlog digest entry exceeds file length".into(),
                ));
            }
            let digest = &data[offset..offset + digest_len];
            offset += digest_len;
            if algorithm_id == 0x000B {
                sha256_digest = Some(digest.to_vec());
            }
        }
        let Some(event_size) = read_u32_le(data, &mut offset) else {
            return Err(KatanaError::Other(
                "TPM eventlog event size missing after digests".into(),
            ));
        };
        let event_size = event_size as usize;
        if data.len().saturating_sub(offset) < event_size {
            return Err(KatanaError::Other(
                "TPM eventlog event payload exceeds file length".into(),
            ));
        }
        offset += event_size;

        if let Some(digest) = sha256_digest {
            if digest.len() != 32 {
                return Err(KatanaError::Other(format!(
                    "TPM SHA256 digest length must be 32 bytes, got {}",
                    digest.len()
                )));
            }
            let current = pcrs.entry(pcr_index).or_insert([0u8; 32]);
            let mut material = Vec::with_capacity(64);
            material.extend_from_slice(current);
            material.extend_from_slice(&digest);
            let next = sha256_bytes(&material);
            *current = next;
        }
    }

    Ok(pcrs
        .into_iter()
        .map(|(pcr, value)| (pcr, hex_encode(&value)))
        .collect())
}

fn tcg_spec_sha256_digest_size(event: &[u8]) -> Option<usize> {
    if !event.starts_with(b"Spec ID Event03\0") {
        return None;
    }
    let mut offset = 16usize;
    offset = offset.checked_add(4)?; // platform class
    offset = offset.checked_add(3)?; // spec version minor/major/errata
    offset = offset.checked_add(1)?; // uintn size
    if event.len().saturating_sub(offset) < 4 {
        return None;
    }
    let count = u32::from_le_bytes(event[offset..offset + 4].try_into().ok()?) as usize;
    offset += 4;
    for _ in 0..count {
        if event.len().saturating_sub(offset) < 4 {
            return None;
        }
        let algorithm_id = u16::from_le_bytes(event[offset..offset + 2].try_into().ok()?);
        let digest_size =
            u16::from_le_bytes(event[offset + 2..offset + 4].try_into().ok()?) as usize;
        offset += 4;
        if algorithm_id == 0x000B {
            return Some(digest_size);
        }
    }
    None
}

fn read_u16_le(data: &[u8], offset: &mut usize) -> Option<u16> {
    let end = offset.checked_add(2)?;
    let bytes = data.get(*offset..end)?;
    *offset = end;
    Some(u16::from_le_bytes(bytes.try_into().ok()?))
}

fn read_u32_le(data: &[u8], offset: &mut usize) -> Option<u32> {
    let end = offset.checked_add(4)?;
    let bytes = data.get(*offset..end)?;
    *offset = end;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

fn verify_tpm_policy_ak_binding(bundle: &TpmQuoteBundle, policy: &TpmQuotePolicy) -> Result<()> {
    let Some(expected) = policy.ak_public_sha256.as_deref() else {
        return Ok(());
    };
    let Some(actual) = digest_optional_pem(&bundle.ak_public_pem) else {
        return Err(KatanaError::Other(
            "TPM quote policy is bound to an AK public key, but quote bundle has no AK public key"
                .into(),
        ));
    };
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(KatanaError::Other(format!(
            "TPM AK public key digest mismatch: expected {expected} got {actual}"
        )));
    }
    Ok(())
}

fn verify_tpm_ak_registry(bundle: &TpmQuoteBundle, registry_path: &str) -> Result<()> {
    let registry: TpmAkRegistry =
        serde_json::from_slice(&std::fs::read(registry_path)?).map_err(|error| {
            KatanaError::Other(format!("parse AK registry {registry_path}: {error}"))
        })?;
    if registry.schema_version != "katana.io/tpm-ak-registry/v1alpha1" {
        return Err(KatanaError::Other(format!(
            "unsupported AK registry schema: {}",
            registry.schema_version
        )));
    }
    if registry.public_sha256.trim().is_empty() {
        return Err(KatanaError::Other(
            "AK registry must include public_sha256".into(),
        ));
    }
    let Some(actual) = digest_optional_pem(&bundle.ak_public_pem) else {
        return Err(KatanaError::Other(
            "quote bundle has no AK public key to match AK registry".into(),
        ));
    };
    if !actual.eq_ignore_ascii_case(&registry.public_sha256) {
        return Err(KatanaError::Other(format!(
            "AK registry public digest mismatch: expected {} got {}",
            registry.public_sha256, actual
        )));
    }
    if registry.name_sha256.trim().is_empty() {
        return Err(KatanaError::Other(
            "AK registry must include name_sha256".into(),
        ));
    }
    Ok(())
}

fn verify_tpm_policy_eventlog_binding(
    policy: &TpmQuotePolicy,
    eventlog_path: Option<&str>,
) -> Result<()> {
    let Some(expected) = policy.eventlog_sha256.as_deref() else {
        return Ok(());
    };
    let Some(path) = eventlog_path else {
        return Err(KatanaError::Other(
            "TPM quote policy is bound to an eventlog digest; pass --eventlog".into(),
        ));
    };
    let actual = file_sha256_hex(path)?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(KatanaError::Other(format!(
            "TPM eventlog digest mismatch: expected {expected} got {actual}"
        )));
    }
    Ok(())
}

fn digest_optional_pem(pem: &str) -> Option<String> {
    if pem.trim().is_empty() {
        return None;
    }
    Some(bytes_sha256_hex(pem.as_bytes()))
}

fn bytes_sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("sha256:{:x}", hasher.finalize())
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn file_sha256_hex(path: &str) -> Result<String> {
    let bytes = std::fs::read(path)?;
    Ok(bytes_sha256_hex(&bytes))
}

fn verify_tpm_policy_factory_binding(policy: &TpmQuotePolicy) -> Result<()> {
    let Some(lock) = policy.factory_lock.as_ref() else {
        return Ok(());
    };
    let expected = factory_lock_digest_matrix(lock);
    if expected.is_empty() {
        return Err(KatanaError::Other(
            "TPM quote policy factory_lock is present but contains no artifact digests".into(),
        ));
    }
    if policy.expected_factory_digests.is_empty() {
        return Err(KatanaError::Other(
            "TPM quote policy must include expected_factory_digests when factory_lock is present"
                .into(),
        ));
    }
    if policy.expected_measurements.is_empty() {
        return Err(KatanaError::Other(
            "TPM quote policy must include expected_measurements derived from factory_lock".into(),
        ));
    }
    for (name, digest) in expected {
        let Some(actual) = policy.expected_factory_digests.get(&name) else {
            return Err(KatanaError::Other(format!(
                "TPM quote policy missing expected factory digest for {name}"
            )));
        };
        if !actual.eq_ignore_ascii_case(&digest) {
            return Err(KatanaError::Other(format!(
                "TPM quote policy factory digest mismatch for {name}: expected {digest} got {actual}"
            )));
        }
        let measurement_name = format!("factory-lock:{name}");
        let Some(measured) = policy.expected_measurements.get(&measurement_name) else {
            return Err(KatanaError::Other(format!(
                "TPM quote policy missing expected measurement for {measurement_name}"
            )));
        };
        if !measured.eq_ignore_ascii_case(&digest) {
            return Err(KatanaError::Other(format!(
                "TPM quote policy measurement mismatch for {measurement_name}: expected {digest} got {measured}"
            )));
        }
    }
    Ok(())
}

fn decode_hex_bytes(input: &str) -> Result<Vec<u8>> {
    let mut value = input.trim();
    if let Some(stripped) = value.strip_prefix("0x") {
        value = stripped;
    }
    if value.len() % 2 != 0 {
        return Err(KatanaError::Other(
            "hex string must have an even length".into(),
        ));
    }
    let mut out = Vec::with_capacity(value.len() / 2);
    for idx in (0..value.len()).step_by(2) {
        out.push(
            u8::from_str_radix(&value[idx..idx + 2], 16)
                .map_err(|error| KatanaError::Other(error.to_string()))?,
        );
    }
    Ok(out)
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn rpc_error_json(status: tonic::Status) -> serde_json::Value {
    json!({
        "error": status.message(),
        "code": format!("{:?}", status.code()),
    })
}

fn print_runtime_only_note(runtime_only: bool, note: &str) {
    if runtime_only && !note.trim().is_empty() {
        println!("note: {note}");
    }
}

/// Build the non-mutating CA discovery channel. All configuration changes use
/// `maintenance_tls_channel` after the returned CA is verified out of band.
async fn maintenance_discovery_channel(node: &str) -> Result<tonic::transport::Channel> {
    let endpoint = if node.starts_with("http://") || node.starts_with("https://") {
        maintenance_url(node, "http", 50000)?
    } else if let Some((host, port)) = node.split_once(':') {
        format!("http://{host}:{port}")
    } else {
        format!("http://{node}:50000")
    };
    let endpoint_builder = tonic::transport::Channel::from_shared(endpoint.clone())
        .map_err(|e| KatanaError::ConnectionFailed {
            endpoint: endpoint.clone(),
            reason: e.to_string(),
        })?
        .connect_timeout(std::time::Duration::from_secs(10));

    crate::client::retry_connect(
        &endpoint,
        "cannot reach maintenance CA discovery endpoint (port 50000)",
        || {
            let endpoint_builder = endpoint_builder.clone();
            async move { endpoint_builder.connect().await }
        },
    )
    .await
}

/// Build a TLS channel to the mutating maintenance API after the temporary CA
/// was fetched and verified against the node's displayed fingerprint.
async fn maintenance_tls_channel(
    node: &str,
    ca_path: Option<&str>,
) -> Result<tonic::transport::Channel> {
    let ca_path = ca_path.ok_or_else(|| {
        KatanaError::Other(
            "maintenance TLS requires --ca <node-ca.crt>; run `machine bootstrap`, verify the fingerprint on the node, then retry"
                .to_string(),
        )
    })?;
    let ca_pem = std::fs::read(ca_path).map_err(|e| KatanaError::InvalidFile {
        path: ca_path.into(),
        reason: e.to_string(),
    })?;
    let endpoint = if node.starts_with("https://") {
        maintenance_url(node, "https", 50001)?
    } else if node.starts_with("http://") {
        return Err(KatanaError::Other(
            "mutating maintenance operations require an https:// endpoint".to_string(),
        ));
    } else if let Some((host, port)) = node.split_once(':') {
        format!("https://{host}:{port}")
    } else {
        format!("https://{node}:50001")
    };
    // The temporary cert is generated before DHCP is allowed to settle, so
    // verify its stable pinned identity instead of requiring the eventual node
    // IP to have been known during PKI bootstrap.
    crate::client::connect_pinned_tls_channel(
        &endpoint,
        &ca_pem,
        katana_common::MAINTENANCE_TLS_SERVER_NAME,
    )
    .await
}

fn maintenance_url(node: &str, scheme: &str, port: u16) -> Result<String> {
    let parsed = reqwest::Url::parse(node)
        .map_err(|error| KatanaError::Other(format!("invalid node endpoint {node}: {error}")))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| KatanaError::Other(format!("node endpoint has no host: {node}")))?;
    let host = host.trim_matches(['[', ']']);
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    Ok(format!("{scheme}://{host}:{port}"))
}

/// Send machineconfig YAML to the node's TLS maintenance API (port 50001).
///
/// Only accepted while the node is in maintenance mode — returns
/// `FAILED_PRECONDITION` otherwise.
async fn apply_config_tls(node: &str, yaml: &str, ca_path: Option<&str>) -> Result<()> {
    use katana_proto::maintenance::maintenance_service_client::MaintenanceServiceClient;
    use katana_proto::maintenance::ApplyConfigRequest;

    let request = ApplyConfigRequest {
        data: yaml.as_bytes().to_vec(),
    };
    let mut last_status = None;
    for delay in GRPC_RETRY_DELAYS {
        let channel = maintenance_tls_channel(node, ca_path).await?;
        let mut client = MaintenanceServiceClient::new(channel);
        match client.apply_config(request.clone()).await {
            Ok(_) => return Ok(()),
            Err(status) if is_transient_grpc_status(&status) => {
                last_status = Some(status);
                tokio::time::sleep(*delay).await;
            }
            Err(status) => {
                return Err(KatanaError::ConnectionFailed {
                    endpoint: node.to_string(),
                    reason: status.message().to_string(),
                });
            }
        }
    }

    let channel = maintenance_tls_channel(node, ca_path).await?;
    let mut client = MaintenanceServiceClient::new(channel);
    client.apply_config(request).await.map_err(|status| {
        let status = last_status.unwrap_or(status);
        KatanaError::ConnectionFailed {
            endpoint: node.to_string(),
            reason: status.message().to_string(),
        }
    })?;
    Ok(())
}

/// Fetch the temporary CA PEM from the read-only discovery endpoint (port 50000).
async fn fetch_ca_cert(node: &str) -> Result<String> {
    use katana_proto::maintenance::maintenance_service_client::MaintenanceServiceClient;
    use katana_proto::maintenance::GetCaCertRequest;

    let channel = maintenance_discovery_channel(node).await?;
    let mut client = MaintenanceServiceClient::new(channel);
    let resp = client.get_ca_cert(GetCaCertRequest {}).await.map_err(|s| {
        KatanaError::ConnectionFailed {
            endpoint: node.to_string(),
            reason: s.message().to_string(),
        }
    })?;
    let pem =
        String::from_utf8(resp.into_inner().ca).map_err(|_| KatanaError::ConnectionFailed {
            endpoint: node.to_string(),
            reason: "CA cert returned by node is not valid UTF-8".to_string(),
        })?;
    if pem.trim().is_empty() || !pem.contains("BEGIN CERTIFICATE") {
        return Err(KatanaError::ConnectionFailed {
            endpoint: node.to_string(),
            reason: "node returned empty or invalid CA cert — is it fully booted?".to_string(),
        });
    }
    Ok(pem)
}

/// Compute the SHA-256 fingerprint of a PEM certificate.
///
/// The output matches `openssl x509 -fingerprint -sha256 -noout -in cert.pem`
/// exactly: colon-separated uppercase hex pairs over the DER encoding of the cert.
fn sha256_fingerprint(pem_bytes: &[u8]) -> String {
    // Strip PEM headers and base64-decode to DER.
    let pem_str = String::from_utf8_lossy(pem_bytes);
    let b64: String = pem_str
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<Vec<_>>()
        .join("");

    let der = match base64_decode(&b64) {
        Some(d) => d,
        None => return "<fingerprint-unavailable>".to_string(),
    };

    sha256_colon_hex(&der)
}

fn base64_decode(s: &str) -> Option<Vec<u8>> {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut map = [0xffu8; 256];
    for (i, &c) in TABLE.iter().enumerate() {
        map[c as usize] = i as u8;
    }
    let bytes: Vec<u8> = s
        .bytes()
        .filter(|&b| b != b'=' && b != b'\n' && b != b'\r')
        .collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i + 3 < bytes.len() {
        let a = map[bytes[i] as usize];
        let b = map[bytes[i + 1] as usize];
        let c = map[bytes[i + 2] as usize];
        let d = map[bytes[i + 3] as usize];
        if a == 0xff || b == 0xff {
            return None;
        }
        out.push((a << 2) | (b >> 4));
        if c != 0xff {
            out.push((b << 4) | (c >> 2));
        }
        if d != 0xff {
            out.push((c << 6) | d);
        }
        i += 4;
    }
    Some(out)
}

fn sha256_colon_hex(data: &[u8]) -> String {
    sha256_raw(data)
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

/// SHA-256 (FIPS 180-4).
fn sha256_raw(msg: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (msg.len() as u64).wrapping_mul(8);
    let mut padded = msg.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());
    for block in padded.chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] =
            [h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]];
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn print_machine_event(event: &katana_proto::machine::MachineEvent) {
    use katana_proto::machine::machine_event::Event;

    match &event.event {
        Some(Event::PhaseEvent(e)) => {
            println!(
                "{:<12}  {:<22}  phase={} ({})",
                e.timestamp_ns / 1_000_000_000,
                "PhaseEvent",
                e.phase,
                e.transition,
            );
        }
        Some(Event::TaskEvent(e)) => {
            println!(
                "{:<12}  {:<22}  task={} state={} {}",
                e.timestamp_ns / 1_000_000_000,
                "TaskEvent",
                e.task,
                e.state,
                e.message,
            );
        }
        Some(Event::ServiceStateEvent(e)) => {
            println!(
                "{:<12}  {:<22}  service={} state={} {}",
                e.timestamp_ns / 1_000_000_000,
                "ServiceStateEvent",
                e.service,
                e.state,
                e.message,
            );
        }
        Some(Event::MachineStatusEvent(e)) => {
            println!(
                "{:<12}  {:<22}  {} {}",
                e.timestamp_ns / 1_000_000_000,
                "MachineStatusEvent",
                e.status,
                e.message,
            );
        }
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maintenance_urls_ignore_persistent_api_port() {
        assert_eq!(
            maintenance_url("https://192.0.2.10:50051", "https", 50001).unwrap(),
            "https://192.0.2.10:50001"
        );
        assert_eq!(
            maintenance_url("https://[2001:db8::10]:50051", "http", 50000).unwrap(),
            "http://[2001:db8::10]:50000"
        );
    }

    #[test]
    fn disk_only_config_leaves_installer_resolution_to_offline_media() {
        let output = tempfile::tempdir().unwrap();
        handle_gen_config(
            "offline",
            "https://192.0.2.10:50051",
            output.path().to_str(),
            Some("/dev/sda"),
            None,
            None,
            None,
            "v0.1.0",
            None,
            "production",
            Vec::new(),
            None,
        )
        .unwrap();
        let yaml = std::fs::read_to_string(output.path().join("machineconfig.yaml")).unwrap();
        let config = katana_common::machine_config::parse_machine_config(&yaml).unwrap();
        let install = config.machine.install.unwrap();
        assert_eq!(install.disk, "/dev/sda");
        assert!(install.image.is_none());
        assert!(install.image_public_key.is_none());
        assert!(config.machine.factory.version.is_none());
    }

    #[test]
    fn support_bundle_redacts_nested_tokens_and_keys() {
        let mut bundle = json!({
            "bootstrap_token": "abc",
            "config": {
                "config_yaml": "machine:\n  security:\n    ca:\n      crt: public\n      key: private\n  cluster:\n    join_token: secret\n"
            },
            "resources": {
                "MachineConfig": [{
                    "spec": {
                        "machine": {
                            "security": { "ca": { "crt": "public", "key": "private" } }
                        }
                    }
                }]
            }
        });

        redact_support_bundle(&mut bundle);
        let rendered = serde_json::to_string(&bundle).unwrap();
        assert!(!rendered.contains("private"));
        assert!(!rendered.contains("secret"));
        assert!(!rendered.contains("abc"));
        assert!(rendered.contains("public"));
        assert!(rendered.contains("<redacted>"));
    }

    #[test]
    fn tpm_quote_policy_rejects_pcr_mismatch() {
        let mut pcrs = std::collections::BTreeMap::new();
        pcrs.insert(7, "aa".repeat(32));
        let bundle = TpmQuoteBundle {
            schema_version: "katana.io/tpm-quote-bundle/v1alpha1",
            bank: "sha256".into(),
            pcrs: vec![7],
            nonce_hex: "00".into(),
            quote_blob_hex: String::new(),
            signature_hex: String::new(),
            pcr_digest_hex: String::new(),
            pcr_sha256_values: pcrs,
            ak_public_pem: String::new(),
            ak_cert_pem: String::new(),
            verifier_hint: String::new(),
        };
        let policy =
            std::env::temp_dir().join(format!("katanactl-policy-test-{}.json", std::process::id()));
        std::fs::write(
            &policy,
            serde_json::json!({
                "schema_version": "katana.io/tpm-quote-policy/v1alpha1",
                "bank": "sha256",
                "pcr_sha256_values": { "7": "bb".repeat(32) }
            })
            .to_string(),
        )
        .unwrap();

        let result = verify_tpm_quote_policy(&bundle, policy.to_str().unwrap(), None);
        let _ = std::fs::remove_file(policy);
        assert!(result.is_err());
    }

    #[test]
    fn tpm_quote_policy_baseline_round_trips_from_bundle() {
        let mut pcrs = std::collections::BTreeMap::new();
        pcrs.insert(7, "aa".repeat(32));
        let bundle = TpmQuoteBundle {
            schema_version: "katana.io/tpm-quote-bundle/v1alpha1",
            bank: "sha256".into(),
            pcrs: vec![7],
            nonce_hex: "00".into(),
            quote_blob_hex: String::new(),
            signature_hex: String::new(),
            pcr_digest_hex: String::new(),
            pcr_sha256_values: pcrs,
            ak_public_pem: String::new(),
            ak_cert_pem: String::new(),
            verifier_hint: "factory-lock".into(),
        };
        let policy = TpmQuotePolicy::from_bundle(&bundle, Some("quote:test".into()), None, None);
        let path = std::env::temp_dir().join(format!(
            "katanactl-policy-baseline-test-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, serde_json::to_string(&policy).unwrap()).unwrap();

        let result = verify_tpm_quote_policy(&bundle, path.to_str().unwrap(), None);
        let _ = std::fs::remove_file(path);
        assert!(result.is_ok());
    }

    #[test]
    fn tpm_quote_policy_baseline_carries_factory_lock_context() {
        let mut pcrs = std::collections::BTreeMap::new();
        pcrs.insert(7, "aa".repeat(32));
        let bundle = TpmQuoteBundle {
            schema_version: "katana.io/tpm-quote-bundle/v1alpha1",
            bank: "sha256".into(),
            pcrs: vec![7],
            nonce_hex: "00".into(),
            quote_blob_hex: String::new(),
            signature_hex: String::new(),
            pcr_digest_hex: String::new(),
            pcr_sha256_values: pcrs,
            ak_public_pem: String::new(),
            ak_cert_pem: String::new(),
            verifier_hint: "factory-lock".into(),
        };
        let mut config = MachineConfig::default();
        config.machine.factory.schematic = Some(FactorySchematicSpec {
            id: Some("a".repeat(64)),
            ..Default::default()
        });
        config.machine.factory.lock = Some(FactoryLockSpec {
            boot_assets_digest: Some(format!("sha256:{}", "b".repeat(64))),
            ..Default::default()
        });

        let policy =
            TpmQuotePolicy::from_bundle(&bundle, Some("quote:test".into()), Some(&config), None);

        assert_eq!(
            policy.factory_schematic.and_then(|schematic| schematic.id),
            Some("a".repeat(64))
        );
        assert_eq!(
            policy.factory_lock.and_then(|lock| lock.boot_assets_digest),
            Some(format!("sha256:{}", "b".repeat(64)))
        );
        assert_eq!(
            policy
                .expected_factory_digests
                .get("boot_assets_manifest")
                .cloned(),
            Some(format!("sha256:{}", "b".repeat(64)))
        );
        assert_eq!(
            policy
                .expected_measurements
                .get("factory-lock:boot_assets_manifest")
                .cloned(),
            Some(format!("sha256:{}", "b".repeat(64)))
        );
    }

    #[test]
    fn tpm_quote_policy_rejects_unbound_factory_lock() {
        let mut pcrs = std::collections::BTreeMap::new();
        pcrs.insert(7, "aa".repeat(32));
        let policy = TpmQuotePolicy {
            schema_version: default_tpm_policy_schema(),
            bank: default_tpm_policy_bank(),
            source: None,
            verifier_hint: None,
            factory_schematic: None,
            factory_lock: Some(FactoryLockSpec {
                boot_assets_digest: Some(format!("sha256:{}", "b".repeat(64))),
                ..Default::default()
            }),
            expected_factory_digests: Default::default(),
            expected_measurements: Default::default(),
            eventlog_sha256: None,
            ak_public_sha256: None,
            pcr_derivation: None,
            eventlog_replay: None,
            pcr_sha256_values: pcrs,
        };

        let result = verify_tpm_policy_factory_binding(&policy);

        assert!(result.is_err());
    }

    #[test]
    fn tpm_quote_policy_requires_factory_measurements() {
        let mut pcrs = std::collections::BTreeMap::new();
        pcrs.insert(7, "aa".repeat(32));
        let digest = format!("sha256:{}", "b".repeat(64));
        let mut expected_factory_digests = std::collections::BTreeMap::new();
        expected_factory_digests.insert("boot_assets_manifest".into(), digest.clone());
        let policy = TpmQuotePolicy {
            schema_version: default_tpm_policy_schema(),
            bank: default_tpm_policy_bank(),
            source: None,
            verifier_hint: None,
            factory_schematic: None,
            factory_lock: Some(FactoryLockSpec {
                boot_assets_digest: Some(digest),
                ..Default::default()
            }),
            expected_factory_digests,
            expected_measurements: Default::default(),
            eventlog_sha256: None,
            ak_public_sha256: None,
            pcr_derivation: None,
            eventlog_replay: None,
            pcr_sha256_values: pcrs,
        };

        let result = verify_tpm_policy_factory_binding(&policy);

        assert!(result.is_err());
    }

    #[test]
    fn tpm_quote_policy_checks_eventlog_digest_when_bound() {
        let mut pcrs = std::collections::BTreeMap::new();
        pcrs.insert(7, "aa".repeat(32));
        let bundle = TpmQuoteBundle {
            schema_version: "katana.io/tpm-quote-bundle/v1alpha1",
            bank: "sha256".into(),
            pcrs: vec![7],
            nonce_hex: "00".into(),
            quote_blob_hex: String::new(),
            signature_hex: String::new(),
            pcr_digest_hex: String::new(),
            pcr_sha256_values: pcrs.clone(),
            ak_public_pem: String::new(),
            ak_cert_pem: String::new(),
            verifier_hint: "eventlog".into(),
        };
        let eventlog = std::env::temp_dir().join(format!(
            "katanactl-eventlog-test-{}.bin",
            std::process::id()
        ));
        std::fs::write(&eventlog, b"eventlog").unwrap();
        let policy = TpmQuotePolicy {
            schema_version: default_tpm_policy_schema(),
            bank: default_tpm_policy_bank(),
            source: None,
            verifier_hint: None,
            factory_schematic: None,
            factory_lock: None,
            expected_factory_digests: Default::default(),
            expected_measurements: Default::default(),
            eventlog_sha256: Some(file_sha256_hex(eventlog.to_str().unwrap()).unwrap()),
            ak_public_sha256: None,
            pcr_derivation: Some(test_pcr_derivation(false, true)),
            eventlog_replay: Some(test_eventlog_replay(eventlog.to_str().unwrap())),
            pcr_sha256_values: pcrs,
        };
        let path = std::env::temp_dir().join(format!(
            "katanactl-eventlog-policy-test-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, serde_json::to_string(&policy).unwrap()).unwrap();

        let ok = verify_tpm_quote_policy(
            &bundle,
            path.to_str().unwrap(),
            Some(eventlog.to_str().unwrap()),
        );
        let missing_eventlog = verify_tpm_quote_policy(&bundle, path.to_str().unwrap(), None);
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(eventlog);
        assert!(ok.is_ok());
        assert!(missing_eventlog.is_err());
    }

    #[test]
    fn tpm_eventlog_replay_extends_sha256_pcr() {
        let mut log = Vec::new();
        log.extend_from_slice(&0u32.to_le_bytes());
        log.extend_from_slice(&3u32.to_le_bytes());
        log.extend_from_slice(&[0u8; 20]);

        let mut spec = Vec::new();
        spec.extend_from_slice(b"Spec ID Event03\0");
        spec.extend_from_slice(&0u32.to_le_bytes());
        spec.extend_from_slice(&[0, 2, 0]);
        spec.push(2);
        spec.extend_from_slice(&1u32.to_le_bytes());
        spec.extend_from_slice(&0x000Bu16.to_le_bytes());
        spec.extend_from_slice(&32u16.to_le_bytes());
        spec.push(0);
        log.extend_from_slice(&(spec.len() as u32).to_le_bytes());
        log.extend_from_slice(&spec);

        log.extend_from_slice(&0u32.to_le_bytes());
        log.extend_from_slice(&0x8000_0000u32.to_le_bytes());
        log.extend_from_slice(&1u32.to_le_bytes());
        log.extend_from_slice(&0x000Bu16.to_le_bytes());
        log.extend_from_slice(&[1u8; 32]);
        log.extend_from_slice(&0u32.to_le_bytes());

        let replayed = replay_tcg_eventlog_sha256(&log).unwrap();
        let mut material = Vec::new();
        material.extend_from_slice(&[0u8; 32]);
        material.extend_from_slice(&[1u8; 32]);
        assert_eq!(
            replayed.get(&0).unwrap(),
            &hex_encode(&sha256_bytes(&material))
        );
    }

    #[test]
    fn tpm_quote_policy_rejects_ak_public_mismatch() {
        let mut pcrs = std::collections::BTreeMap::new();
        pcrs.insert(7, "aa".repeat(32));
        let bundle = TpmQuoteBundle {
            schema_version: "katana.io/tpm-quote-bundle/v1alpha1",
            bank: "sha256".into(),
            pcrs: vec![7],
            nonce_hex: "00".into(),
            quote_blob_hex: String::new(),
            signature_hex: String::new(),
            pcr_digest_hex: String::new(),
            pcr_sha256_values: pcrs.clone(),
            ak_public_pem: "ak-one".into(),
            ak_cert_pem: String::new(),
            verifier_hint: "ak".into(),
        };
        let policy = TpmQuotePolicy {
            schema_version: default_tpm_policy_schema(),
            bank: default_tpm_policy_bank(),
            source: None,
            verifier_hint: None,
            factory_schematic: None,
            factory_lock: None,
            expected_factory_digests: Default::default(),
            expected_measurements: Default::default(),
            eventlog_sha256: None,
            ak_public_sha256: Some(bytes_sha256_hex(b"ak-two")),
            pcr_derivation: Some(test_pcr_derivation(false, false)),
            eventlog_replay: None,
            pcr_sha256_values: pcrs,
        };
        let path = std::env::temp_dir().join(format!(
            "katanactl-ak-policy-test-{}.json",
            std::process::id()
        ));
        std::fs::write(&path, serde_json::to_string(&policy).unwrap()).unwrap();

        let result = verify_tpm_quote_policy(&bundle, path.to_str().unwrap(), None);

        let _ = std::fs::remove_file(path);
        assert!(result.is_err());
    }

    fn test_pcr_derivation(factory_bound: bool, eventlog_bound: bool) -> TpmPcrDerivation {
        TpmPcrDerivation {
            schema_version: "katana.io/tpm-pcr-derivation/v1alpha1".into(),
            source: "test".into(),
            replay_required: true,
            factory_bound,
            eventlog_bound,
            notes: Vec::new(),
        }
    }

    fn test_eventlog_replay(path: &str) -> TpmEventlogReplay {
        TpmEventlogReplay {
            schema_version: "katana.io/tpm-eventlog-replay/v1alpha1".into(),
            mode: "test".into(),
            sha256: file_sha256_hex(path).unwrap(),
            size_bytes: std::fs::metadata(path).unwrap().len(),
            pcr_sha256_values: Default::default(),
            warning: None,
        }
    }
}
