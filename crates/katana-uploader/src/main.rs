use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::Parser;
use katana_common::installer_artifact::{
    self, ExtensionArtifact, InstallerManifest, MEDIA_TYPE_EXTENSION_CATALOG, MEDIA_TYPE_INITRD,
    MEDIA_TYPE_INSTALLER_MANIFEST, MEDIA_TYPE_INSTALLER_SIGNATURE, MEDIA_TYPE_KERNEL,
    MEDIA_TYPE_ROOTFS, MEDIA_TYPE_SYSTEMD_BOOT_EFI, MEDIA_TYPE_UKI_STUB, MEDIA_TYPE_VERITY,
    MEDIA_TYPE_VERITY_PARAMS,
};
use oci_distribution::{
    client::{Client, Config, ImageLayer},
    secrets::RegistryAuth,
    Reference,
};
use sha2::{Digest, Sha256};
use tracing::info;

#[derive(Parser)]
#[command(
    name = "katana-uploader",
    about = "Push Katana OS boot artifacts as a single OCI image",
    long_about = None,
)]
struct Cli {
    /// OCI image reference to push to (e.g. ghcr.io/owner/katana:v1.0.0)
    #[arg(short = 'i', long)]
    image: Option<String>,

    /// Stage a signed installer payload directory for local factory builds
    #[arg(long)]
    output_dir: Option<PathBuf>,

    /// Path to the vmlinuz kernel binary
    #[arg(short = 'k', long)]
    kernel: PathBuf,

    /// Path to the initrd binary
    #[arg(short = 'n', long)]
    initrd: PathBuf,

    /// Path to the rootfs.squashfs image
    #[arg(short = 'r', long)]
    rootfs: PathBuf,

    /// Path to rootfs dm-verity hash tree
    #[arg(long)]
    verity: PathBuf,

    /// Path to rootfs verity.params
    #[arg(long)]
    verity_params: PathBuf,

    /// Path to the systemd-boot EFI executable
    #[arg(long)]
    systemd_boot: PathBuf,

    /// Path to the UKI stub
    #[arg(long)]
    uki_stub: PathBuf,

    /// Factory schematic identifier represented by this installer
    #[arg(long)]
    schematic_id: String,

    /// Katana OS version represented by this installer
    #[arg(long)]
    version: String,

    /// Installer target architecture
    #[arg(long, default_value = "amd64")]
    architecture: String,

    /// Installer target platform
    #[arg(long, default_value = "metal")]
    platform: String,

    /// JSON array of versioned extension artifact descriptors included in the schematic
    #[arg(long)]
    extension_catalog: Option<PathBuf>,

    /// Ed25519 private signing key as 32 bytes encoded in hex
    #[arg(long)]
    signing_key: Option<String>,

    /// Push anonymously (no credentials required)
    #[arg(long)]
    anonymous: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "katana_uploader=info".into()),
        )
        .init();

    let cli = Cli::parse();
    let signing_key = cli
        .signing_key
        .as_deref()
        .map(str::to_string)
        .or_else(|| std::env::var("KATANA_ARTIFACT_SIGNING_KEY_HEX").ok())
        .filter(|key| !key.trim().is_empty())
        .context("--signing-key or KATANA_ARTIFACT_SIGNING_KEY_HEX is required")?;

    let extensions: Vec<ExtensionArtifact> = match &cli.extension_catalog {
        Some(path) => serde_json::from_slice(
            &tokio::fs::read(path)
                .await
                .with_context(|| format!("read extension catalog {}", path.display()))?,
        )
        .context("parse extension catalog JSON")?,
        None => Vec::new(),
    };
    let manifest = InstallerManifest {
        schema_version: "katana.io/installer/v1alpha1".into(),
        schematic_id: cli.schematic_id.clone(),
        version: cli.version.clone(),
        architecture: cli.architecture.clone(),
        platform: cli.platform.clone(),
        kernel: installer_artifact::digest_file(&cli.kernel)?,
        initrd: installer_artifact::digest_file(&cli.initrd)?,
        rootfs: installer_artifact::digest_file(&cli.rootfs)?,
        verity: installer_artifact::digest_file(&cli.verity)?,
        verity_params: installer_artifact::parse_verity_params(&cli.verity_params)?,
        systemd_boot: installer_artifact::digest_file(&cli.systemd_boot)?,
        uki_stub: installer_artifact::digest_file(&cli.uki_stub)?,
        extensions,
    };
    let signature = installer_artifact::sign_manifest(&manifest, &signing_key)?;
    let public_key = installer_artifact::public_key_hex(&signing_key)?;
    info!(
        public_key = %public_key,
        schematic_id = %manifest.schematic_id,
        "signed installer manifest"
    );

    if let Some(output_dir) = &cli.output_dir {
        stage_signed_payload(output_dir, &cli, &manifest, &signature, &public_key).await?;
        println!("staged:    {}", output_dir.display());
        println!("public-key: {public_key}");
    }

    let Some(image) = cli.image.as_deref() else {
        if cli.output_dir.is_some() {
            return Ok(());
        }
        bail!("one of --image or --output-dir is required");
    };
    let reference: Reference = image
        .parse()
        .with_context(|| format!("parse OCI image reference '{image}'"))?;
    let auth = resolve_auth(cli.anonymous)?;

    let mut layers = vec![
        read_layer(&cli.kernel, MEDIA_TYPE_KERNEL, "kernel").await?,
        read_layer(&cli.initrd, MEDIA_TYPE_INITRD, "initrd").await?,
        read_layer(&cli.rootfs, MEDIA_TYPE_ROOTFS, "rootfs").await?,
        read_layer(&cli.verity, MEDIA_TYPE_VERITY, "verity").await?,
        read_layer(
            &cli.verity_params,
            MEDIA_TYPE_VERITY_PARAMS,
            "verity params",
        )
        .await?,
        read_layer(
            &cli.systemd_boot,
            MEDIA_TYPE_SYSTEMD_BOOT_EFI,
            "systemd-boot",
        )
        .await?,
        read_layer(&cli.uki_stub, MEDIA_TYPE_UKI_STUB, "UKI stub").await?,
        ImageLayer::new(
            installer_artifact::manifest_bytes(&manifest)?,
            MEDIA_TYPE_INSTALLER_MANIFEST.to_string(),
            None,
        ),
        ImageLayer::new(
            signature.into_bytes(),
            MEDIA_TYPE_INSTALLER_SIGNATURE.to_string(),
            None,
        ),
    ];
    if let Some(path) = &cli.extension_catalog {
        layers.push(read_layer(path, MEDIA_TYPE_EXTENSION_CATALOG, "extension catalog").await?);
    }
    // OCI spec requires a non-empty config blob; push() uploads it as a separate blob
    // and a zero-length vec triggers PushNoDataError in the chunked-upload path.
    let config_json = br#"{"architecture":"amd64","os":"linux"}"#.to_vec();
    let config = Config::oci_v1(config_json, None);

    info!(image, "pushing OCI image");

    let client = Client::default();
    let response = client
        .push(&reference, &layers, config, &auth, None)
        .await
        .with_context(|| format!("push OCI image '{image}'"))?;

    println!("config:   {}", response.config_url);
    println!("manifest: {}", response.manifest_url);

    Ok(())
}

async fn stage_signed_payload(
    output_dir: &PathBuf,
    cli: &Cli,
    manifest: &InstallerManifest,
    signature: &str,
    public_key: &str,
) -> Result<()> {
    if output_dir.exists() {
        tokio::fs::remove_dir_all(output_dir)
            .await
            .with_context(|| format!("remove staged payload {}", output_dir.display()))?;
    }
    tokio::fs::create_dir_all(output_dir)
        .await
        .with_context(|| format!("create staged payload {}", output_dir.display()))?;

    for (source, filename) in [
        (&cli.kernel, installer_artifact::KERNEL_FILE),
        (&cli.initrd, installer_artifact::INITRD_FILE),
        (&cli.rootfs, installer_artifact::ROOTFS_FILE),
        (&cli.verity, installer_artifact::VERITY_FILE),
        (&cli.verity_params, installer_artifact::VERITY_PARAMS_FILE),
        (&cli.systemd_boot, installer_artifact::SYSTEMD_BOOT_FILE),
        (&cli.uki_stub, installer_artifact::UKI_STUB_FILE),
    ] {
        tokio::fs::copy(source, output_dir.join(filename))
            .await
            .with_context(|| format!("stage {} from {}", filename, source.display()))?;
    }
    tokio::fs::write(
        output_dir.join(installer_artifact::MANIFEST_FILE),
        installer_artifact::manifest_bytes(manifest)?,
    )
    .await
    .context("stage installer manifest")?;
    tokio::fs::write(
        output_dir.join(installer_artifact::SIGNATURE_FILE),
        signature,
    )
    .await
    .context("stage installer signature")?;
    tokio::fs::write(output_dir.join("installer-public-key.hex"), public_key)
        .await
        .context("stage installer verification public key")?;

    Ok(())
}

async fn read_layer(path: &PathBuf, media_type: &str, label: &str) -> Result<ImageLayer> {
    let data = tokio::fs::read(path)
        .await
        .with_context(|| format!("read {label} from {}", path.display()))?;

    let digest = hex_sha256(&data);
    info!(
        label,
        bytes = data.len(),
        digest = %digest,
        "loaded layer"
    );

    Ok(ImageLayer::new(data, media_type.to_string(), None))
}

fn resolve_auth(anonymous: bool) -> Result<RegistryAuth> {
    if anonymous {
        return Ok(RegistryAuth::Anonymous);
    }

    let cr_user = std::env::var("CR_USER").unwrap_or_default();
    let cr_pat = std::env::var("CR_PAT").unwrap_or_default();
    if !cr_user.is_empty() || !cr_pat.is_empty() {
        if cr_user.is_empty() {
            bail!("CR_USER must not be empty when CR_PAT is set");
        }
        if cr_pat.is_empty() {
            bail!("CR_PAT must not be empty when CR_USER is set");
        }

        return Ok(RegistryAuth::Basic(cr_user, cr_pat));
    }

    let token = std::env::var("KATANA_REGISTRY_TOKEN").unwrap_or_default();
    if token.is_empty() {
        return Ok(RegistryAuth::Anonymous);
    }

    let user = std::env::var("KATANA_REGISTRY_USER").unwrap_or_else(|_| "oauth2".to_string());
    if user.is_empty() {
        bail!("KATANA_REGISTRY_USER must not be empty when KATANA_REGISTRY_TOKEN is set");
    }

    Ok(RegistryAuth::Basic(user, token))
}

fn hex_sha256(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}
