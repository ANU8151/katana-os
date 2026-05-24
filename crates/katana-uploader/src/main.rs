use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use clap::Parser;
use oci_distribution::{
    client::{Client, Config, ImageLayer},
    secrets::RegistryAuth,
    Reference,
};
use sha2::{Digest, Sha256};
use tracing::info;

/// Media type for a raw vmlinuz kernel binary (must match katana-factory).
const MEDIA_TYPE_KERNEL: &str = "application/vnd.katana.kernel.v1+bin";

/// Media type for a raw initrd binary.
const MEDIA_TYPE_INITRD: &str = "application/vnd.katana.initrd.v1+bin";

/// Media type for a raw squashfs root filesystem image.
const MEDIA_TYPE_ROOTFS: &str = "application/vnd.katana.rootfs.v1+squashfs";

#[derive(Parser)]
#[command(
    name = "katana-uploader",
    about = "Push Katana OS boot artifacts as a single OCI image",
    long_about = None,
)]
struct Cli {
    /// OCI image reference to push to (e.g. ghcr.io/owner/katana:v1.0.0)
    #[arg(short = 'i', long)]
    image: String,

    /// Path to the vmlinuz kernel binary
    #[arg(short = 'k', long)]
    kernel: PathBuf,

    /// Path to the initrd binary
    #[arg(short = 'n', long)]
    initrd: PathBuf,

    /// Path to the rootfs.squashfs image
    #[arg(short = 'r', long)]
    rootfs: PathBuf,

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

    let reference: Reference = cli
        .image
        .parse()
        .with_context(|| format!("parse OCI image reference '{}'", cli.image))?;

    let auth = resolve_auth(cli.anonymous)?;

    let kernel_layer = read_layer(&cli.kernel, MEDIA_TYPE_KERNEL, "kernel").await?;
    let initrd_layer = read_layer(&cli.initrd, MEDIA_TYPE_INITRD, "initrd").await?;
    let rootfs_layer = read_layer(&cli.rootfs, MEDIA_TYPE_ROOTFS, "rootfs").await?;

    let layers = [kernel_layer, initrd_layer, rootfs_layer];
    // OCI spec requires a non-empty config blob; push() uploads it as a separate blob
    // and a zero-length vec triggers PushNoDataError in the chunked-upload path.
    let config_json = br#"{"architecture":"amd64","os":"linux"}"#.to_vec();
    let config = Config::oci_v1(config_json, None);

    info!(image = %cli.image, "pushing OCI image");

    let client = Client::default();
    let response = client
        .push(&reference, &layers, config, &auth, None)
        .await
        .with_context(|| format!("push OCI image '{}'", cli.image))?;

    println!("config:   {}", response.config_url);
    println!("manifest: {}", response.manifest_url);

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
