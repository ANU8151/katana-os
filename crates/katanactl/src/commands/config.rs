use clap::Subcommand;
use katana_common::machine_config::{CaSpec, InstallConfig, MachineConfig};

use crate::config::{base64_encode, KatanaConfig, NodeContext};
use crate::error::{KatanaError, Result};

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Generate machineconfig.yaml and katanaconfig with a full PKI (Ed25519 CA + admin cert).
    ///
    /// Produces two files ready for the Talos-style bootstrap flow:
    ///   1. machineconfig.yaml — node config with embedded operator CA cert + key
    ///   2. katanaconfig        — katanactl client config with pre-built admin client cert
    ///
    /// Apply to a node in maintenance mode:
    ///   katanactl machine apply-config --node <IP> -f <output-dir>/machineconfig.yaml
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

        /// Signed installer OCI image; required with --install-disk.
        #[arg(long, requires = "install_disk")]
        installer_image: Option<String>,

        /// Trusted Ed25519 installer public key as 32-byte hex; required with --install-disk.
        #[arg(long, requires = "install_disk")]
        installer_public_key: Option<String>,

        /// Directory to write generated files into (default: current directory).
        #[arg(long, default_value = ".")]
        output_dir: String,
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
            output_dir,
        } => handle_generate(
            &cluster_name,
            &endpoint,
            install_disk.as_deref(),
            installer_image.as_deref(),
            installer_public_key.as_deref(),
            &output_dir,
        ),
    }
}

fn handle_generate(
    cluster_name: &str,
    endpoint: &str,
    install_disk: Option<&str>,
    installer_image: Option<&str>,
    installer_public_key: Option<&str>,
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

    // Strip protocol/port to get the bare host for the nodes list.
    let ep_host = endpoint
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split(':')
        .next()
        .unwrap_or(endpoint);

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
        api_version: Some("katana.io/v1alpha1".into()),
        kind: Some("MachineConfig".into()),
        ..Default::default()
    };

    mc.machine.security.ca = Some(CaSpec {
        crt: ca_crt_b64.clone(),
        key: ca_key_b64,
    });

    mc.machine.cluster.name = Some(cluster_name.into());
    mc.machine.cluster.endpoint = Some(endpoint.into());

    if let Some(disk) = install_disk {
        let image = installer_image.ok_or_else(|| {
            KatanaError::Other("--installer-image is required with --install-disk".into())
        })?;
        let image_public_key = installer_public_key.ok_or_else(|| {
            KatanaError::Other("--installer-public-key is required with --install-disk".into())
        })?;
        mc.machine.install = Some(InstallConfig {
            disk: disk.into(),
            image: Some(image.into()),
            image_public_key: Some(image_public_key.into()),
            ..Default::default()
        });
    }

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
        "  1. katanactl machine apply-config --node <IP> -f {}",
        mc_path.display()
    );
    println!(
        "  2. katanactl --config {} machine version",
        kc_path.display()
    );

    Ok(())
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
