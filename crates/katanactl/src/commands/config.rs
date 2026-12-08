use clap::Subcommand;
use katana_common::machine_config::{
    CaSpec, ExtensionsSpec, FactorySchematicSpec, FactorySpec, InstallConfig, MachineConfig,
    RuntimePolicySpec, SystemExtensionSpec, UpgradePolicySpec,
};

use crate::config::{base64_encode, KatanaConfig, NodeContext};
use crate::error::{KatanaError, Result};

pub(crate) struct FactoryArgs<'a> {
    pub installer_image: Option<&'a str>,
    pub installer_public_key: Option<&'a str>,
    pub schematic_id: Option<&'a str>,
    pub factory_version: &'a str,
    pub factory_url: Option<&'a str>,
    pub factory_variant: &'a str,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Generate machineconfig.yaml and katanaconfig with a full PKI (Ed25519 CA + admin cert).
    ///
    /// Produces two files ready for the Talos-style bootstrap flow:
    ///   1. machineconfig.yaml — node config with embedded operator CA cert + key
    ///   2. katanaconfig        — katanactl client config with pre-built admin client cert
    ///
    /// Apply to a node in maintenance mode:
    ///   katanactl machine apply-config --node <IP> --file <output-dir>/machineconfig.yaml
    ///
    /// Connect via mTLS after reboot:
    ///   katanactl --config <output-dir>/katanaconfig machine version
    Generate {
        /// Cluster name (e.g. "production", "test-cluster").
        /// Used as the context name in katanaconfig and machine.cluster.name.
        cluster_name: String,

        /// Node endpoint — IP address or full URL
        /// (e.g. "192.168.100.5" or "https://192.168.100.5:50051").
        endpoint: String,

        /// Target block device for bare-metal installation (e.g. /dev/sda, /dev/nvme0n1).
        /// Use `katanactl get disks --node <IP> --insecure` to discover available disks.
        /// Omit to produce a config-only apply (node reboots to pick up config, no wipe).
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

        /// Directory to write generated files into (default: current directory).
        #[arg(long, default_value = ".")]
        output_dir: String,
    },

    /// Normalize an older MachineConfig document to the current schema.
    Migrate {
        /// Input MachineConfig YAML path.
        #[arg(short, long)]
        file: String,

        /// Output path. Omit to write migrated YAML to stdout.
        #[arg(short, long)]
        output: Option<String>,

        /// Fail if validation emits warnings after migration.
        #[arg(long)]
        warnings_as_errors: bool,

        /// Validation mode: relaxed accepts normalized legacy input, strict requires current schema with no warnings.
        #[arg(long, default_value = "relaxed", value_parser = ["relaxed", "strict"])]
        validation_mode: String,

        /// Print the migration report as JSON to stderr.
        #[arg(long)]
        report: bool,
    },

    /// Print the current MachineConfig schema contract summary.
    Schema {
        /// Output path. Omit to write schema summary JSON to stdout.
        #[arg(short, long)]
        output: Option<String>,
    },
}

pub fn handle(cmd: ConfigCmd) -> Result<()> {
    match cmd {
        ConfigCmd::Generate {
            cluster_name,
            endpoint,
            install_disk,
            installer_image,
            installer_public_key,
            schematic_id,
            factory_version,
            factory_url,
            factory_variant,
            extensions,
            output_dir,
        } => handle_generate(
            &cluster_name,
            &endpoint,
            install_disk.as_deref(),
            FactoryArgs {
                installer_image: installer_image.as_deref(),
                installer_public_key: installer_public_key.as_deref(),
                schematic_id: schematic_id.as_deref(),
                factory_version: &factory_version,
                factory_url: factory_url.as_deref(),
                factory_variant: &factory_variant,
            },
            extensions,
            &output_dir,
        ),
        ConfigCmd::Migrate {
            file,
            output,
            warnings_as_errors,
            validation_mode,
            report,
        } => handle_migrate(
            &file,
            output.as_deref(),
            warnings_as_errors,
            &validation_mode,
            report,
        ),
        ConfigCmd::Schema { output } => handle_schema(output.as_deref()),
    }
}

fn handle_migrate(
    file: &str,
    output: Option<&str>,
    warnings_as_errors: bool,
    validation_mode: &str,
    report: bool,
) -> Result<()> {
    let path = std::path::PathBuf::from(file);
    let raw = std::fs::read_to_string(&path).map_err(|e| KatanaError::InvalidFile {
        path: path.clone(),
        reason: e.to_string(),
    })?;
    let normalized = katana_common::machine_config::parse_machine_config_with_report(&raw)
        .map_err(|e| KatanaError::Other(format!("parse/migrate MachineConfig: {e}")))?;
    let warnings = katana_common::machine_config::validate(&normalized.config)
        .map_err(|e| KatanaError::Other(format!("validate migrated MachineConfig: {e}")))?;
    let strict = validation_mode == "strict";
    if strict && normalized.migration.normalized {
        return Err(KatanaError::Other(format!(
            "MachineConfig required migration in strict mode: {}",
            normalized
                .migration
                .changes
                .iter()
                .map(|change| format!("{}: {}", change.path, change.message))
                .collect::<Vec<_>>()
                .join("; ")
        )));
    }
    if (warnings_as_errors || strict) && !warnings.is_empty() {
        return Err(KatanaError::Other(format!(
            "migrated MachineConfig has warnings: {}",
            warnings.join("; ")
        )));
    }

    let mut value = serde_yaml::to_value(&normalized.config)
        .map_err(|e| KatanaError::Other(format!("serialize migrated MachineConfig: {e}")))?;
    value = prune_nulls(value);
    let yaml = serde_yaml::to_string(&value)
        .map_err(|e| KatanaError::Other(format!("serialize migrated MachineConfig YAML: {e}")))?;

    if report {
        let report = serde_json::json!({
            "migration": normalized.migration,
            "warnings": warnings,
        });
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&report)
                .unwrap_or_else(|_| "{\"error\":\"render report\"}".into())
        );
    } else {
        for warning in &warnings {
            eprintln!("warning: {warning}");
        }
    }

    match output {
        Some(path) => {
            let path = std::path::PathBuf::from(path);
            std::fs::write(&path, yaml).map_err(|e| KatanaError::InvalidFile {
                path,
                reason: e.to_string(),
            })?;
        }
        None => print!("{yaml}"),
    }

    Ok(())
}

fn handle_generate(
    cluster_name: &str,
    endpoint: &str,
    install_disk: Option<&str>,
    FactoryArgs {
        installer_image,
        installer_public_key,
        schematic_id,
        factory_version,
        factory_url,
        factory_variant,
    }: FactoryArgs<'_>,
    extensions: Vec<String>,
    output_dir: &str,
) -> Result<()> {
    use rcgen::{
        CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose, SanType,
    };
    use time::OffsetDateTime;

    let out = std::path::PathBuf::from(output_dir);
    std::fs::create_dir_all(&out).map_err(|e| KatanaError::InvalidFile {
        path: out.clone(),
        reason: e.to_string(),
    })?;

    let runtime_uri = crate::config::runtime_endpoint(endpoint)?;
    let ep_host = runtime_uri
        .host()
        .unwrap_or_default()
        .trim_matches(['[', ']']);
    let endpoint = runtime_uri.to_string();
    let endpoint = endpoint.trim_end_matches('/');

    // ── PKI ───────────────────────────────────────────────────────────────────
    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ED25519)
        .map_err(|e| KatanaError::Other(format!("gen CA key: {e}")))?;

    let now = OffsetDateTime::now_utc();

    let mut ca_dn = DistinguishedName::new();
    ca_dn.push(DnType::OrganizationName, cluster_name);
    let mut ca_params = CertificateParams::default();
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

    let ca_crt_b64 = base64_encode(ca_cert_pem.as_bytes());
    let ca_key_b64 = base64_encode(ca_key_pem.as_bytes());
    let client_crt_b64 = base64_encode(client_cert_pem.as_bytes());
    let client_key_b64 = base64_encode(client_key_pem.as_bytes());

    // ── machineconfig.yaml ────────────────────────────────────────────────────
    // Build from the canonical MachineConfig struct so the output is always
    // schema-valid.  Prune null fields before serialising so the YAML is clean.
    let mut mc = MachineConfig {
        api_version: Some(katana_common::machine_config::CURRENT_API_VERSION.into()),
        kind: Some("MachineConfig".into()),
        ..Default::default()
    };

    mc.machine.security.ca = Some(CaSpec {
        crt: ca_crt_b64.clone(),
        key: ca_key_b64,
    });
    mc.machine.security.cert_sans = vec![ep_host.into()];

    mc.machine.cluster.name = Some(cluster_name.into());
    mc.machine.cluster.endpoint = Some(endpoint.into());
    mc.machine.factory = FactorySpec {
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
        .map_err(|e| KatanaError::Other(format!("serialize machineconfig: {e}")))?;
    let mc_val_clean = prune_nulls(mc_val);
    let mc_yaml = serde_yaml::to_string(&mc_val_clean)
        .map_err(|e| KatanaError::Other(format!("serialize machineconfig YAML: {e}")))?;

    let mc_path = out.join("machineconfig.yaml");
    std::fs::write(&mc_path, &mc_yaml).map_err(|e| KatanaError::InvalidFile {
        path: mc_path.clone(),
        reason: e.to_string(),
    })?;

    // ── katanaconfig ──────────────────────────────────────────────────────────
    let mut kc = KatanaConfig {
        active_context: cluster_name.into(),
        ..Default::default()
    };
    kc.contexts.insert(
        cluster_name.into(),
        NodeContext {
            endpoints: vec![endpoint.into()],
            nodes: vec![ep_host.into()],
            ca: ca_crt_b64,
            crt: client_crt_b64,
            key: client_key_b64,
        },
    );

    let kc_yaml = serde_yaml::to_string(&kc)
        .map_err(|e| KatanaError::Other(format!("serialize katanaconfig: {e}")))?;

    let kc_path = out.join("katanaconfig");
    std::fs::write(&kc_path, &kc_yaml).map_err(|e| KatanaError::InvalidFile {
        path: kc_path.clone(),
        reason: e.to_string(),
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&mc_path, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::set_permissions(&kc_path, std::fs::Permissions::from_mode(0o600));
    }

    println!("Generated PKI and config for cluster '{cluster_name}'");
    println!();
    println!(
        "  {}  — node config (contains CA key — keep secret!)",
        mc_path.display()
    );
    println!("  {}         — katanactl client config", kc_path.display());
    println!();
    if let Some(disk) = install_disk {
        println!("  install.disk: {disk}");
    } else {
        println!("  (no --install-disk — config-only apply, node reboots to pick up CA)");
    }
    println!();
    println!("Next steps:");
    println!(
        "  1. katanactl machine apply-config --node <IP> --file {}",
        mc_path.display()
    );
    println!(
        "  2. katanactl --config {} machine version",
        kc_path.display()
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

/// Recursively remove null values from a serde_yaml::Value so the serialised
/// YAML doesn't include `key: ~` for every unpopulated Option field.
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
        serde_yaml::Value::Sequence(s) => {
            serde_yaml::Value::Sequence(s.into_iter().map(prune_nulls).collect())
        }
        other => other,
    }
}

fn handle_schema(output: Option<&str>) -> Result<()> {
    let schema = serde_json::json!({
        "apiVersion": katana_common::machine_config::CURRENT_API_VERSION,
        "supportedApiVersions": katana_common::machine_config::SUPPORTED_API_VERSIONS,
        "kind": katana_common::machine_config::CURRENT_KIND,
        "validationModes": ["relaxed", "strict"],
        "canonicalPath": katana_common::machine_config::MACHINE_CONFIG_PATH,
        "migrationRegistry": katana_common::machine_config::machine_config_migration_registry()
            .iter()
            .map(|step| serde_json::json!({
                "id": step.id,
                "from": step.from,
                "to": step.to,
                "description": step.description,
            }))
            .collect::<Vec<_>>(),
        "topLevel": ["apiVersion", "kind", "metadata", "machine"],
        "machine": {
            "sections": [
                "cluster",
                "network",
                "install",
                "factory",
                "security",
                "storage",
                "runtime",
                "upgrade",
                "extensions",
                "time"
            ],
            "factory": {
                "requiredForParity": ["schematic.id", "version"],
                "lockFields": [
                    "installer_manifest_digest",
                    "boot_assets_digest",
                    "extension_catalog_digest",
                    "rootfs_sha256",
                    "verity_root_hash"
                ],
                "variants": ["production", "debug"]
            },
            "network": {
                "interfaces": [
                    "name",
                    "match",
                    "dhcp",
                    "addresses",
                    "routes",
                    "vlan",
                    "bond"
                ],
                "supportedToday": [
                    "hotplug DHCP",
                    "static IPv4",
                    "DNS/search",
                    "hostname",
                    "MTU",
                    "VLAN create",
                    "bond sysfs config"
                ],
                "declaredButNotFullyAppliedYet": [
                    "IPv6 route apply",
                    "VIP apply/revert",
                    "policy routing apply/revert",
                    "route metric apply"
                ]
            },
            "install": {
                "diskWithoutImage": "valid for maintenance bootstrap",
                "imageRequires": ["image_public_key", "signed installer manifest verification"]
            }
        }
    });
    let rendered = serde_json::to_string_pretty(&schema)
        .map_err(|e| KatanaError::Other(format!("render MachineConfig schema: {e}")))?;
    match output {
        Some(path) => {
            let path = std::path::PathBuf::from(path);
            std::fs::write(&path, rendered).map_err(|e| KatanaError::InvalidFile {
                path,
                reason: e.to_string(),
            })?;
        }
        None => println!("{rendered}"),
    }
    Ok(())
}
