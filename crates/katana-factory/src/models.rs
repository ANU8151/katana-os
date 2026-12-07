use serde::{Deserialize, Serialize};

#[derive(Debug)]
pub struct BuildError {
    pub message: String,
}

impl BuildError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Schematic {
    /// Legacy default version for old clients. It is intentionally excluded
    /// from the schematic ID so one customization can be reused across releases.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_version: String,
    #[serde(default = "default_architecture")]
    pub architecture: String,
    #[serde(default = "default_platform")]
    pub platform: String,
    #[serde(default)]
    pub boot_model: BootModel,
    pub customization: Customization,
    pub machine_config: Option<String>,
    /// OCI image reference to pull boot assets from (e.g. `ghcr.io/owner/katana:v1.0.0`).
    /// When set the factory pulls vmlinuz / initrd / rootfs.squashfs directly from the
    /// registry instead of relying on the base-version OCI source or local fallback assets.
    pub oci_src: Option<String>,
}

fn default_architecture() -> String {
    "amd64".into()
}

fn default_platform() -> String {
    "metal".into()
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum BootModel {
    UkiV1,
}

impl Default for BootModel {
    fn default() -> Self {
        Self::UkiV1
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Customization {
    #[serde(default)]
    pub system_extensions: Vec<String>,
    #[serde(default)]
    pub kernel_args: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CreateSchematicResponse {
    pub id: String,
    pub installer_image: String,
    pub contract: SchematicContract,
}

#[derive(Debug, Clone, Serialize)]
pub struct SchematicResponse {
    pub id: String,
    pub installer_image: String,
    pub schematic: Schematic,
    pub contract: SchematicContract,
}

#[derive(Debug, Clone, Serialize)]
pub struct SchematicContract {
    pub schema_version: &'static str,
    pub id: String,
    pub default_version: String,
    pub architecture: String,
    pub platform: String,
    pub boot_model: BootModel,
    pub installer_image: String,
    pub pxe_script: String,
    pub artifacts: Vec<ArtifactEndpoint>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BootAssetsManifest {
    pub schema_version: &'static str,
    pub schematic_id: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    pub architecture: String,
    pub platform: String,
    pub boot_model: BootModel,
    pub installer_image: String,
    pub cmdline: String,
    pub pxe_script: String,
    pub artifacts: Vec<ArtifactEndpoint>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArtifactEndpoint {
    pub format: &'static str,
    pub path: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FactoryCatalog {
    pub api_version: &'static str,
    pub boot_models: Vec<&'static str>,
    pub formats: Vec<&'static str>,
    pub architectures: Vec<&'static str>,
    pub platforms: Vec<&'static str>,
    pub channels: Vec<FactoryChannel>,
    pub supply_chain: FactorySupplyChain,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct FactoryChannel {
    pub name: String,
    pub version: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct FactorySupplyChain {
    pub artifact_cache_backends: Vec<&'static str>,
    pub cdn_configured: bool,
    pub ed25519_attestations: bool,
    pub cosign_blob_signing: bool,
    pub cosign_oci_verification: bool,
    pub immutable_promotion_api: bool,
    pub immutable_channel_state: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct OfficialExtension {
    pub name: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub digest: String,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct OfficialOverlay {
    pub name: String,
    pub image: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub digest: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArtifactMetadata {
    pub schematic_id: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    pub architecture: String,
    pub platform: String,
    pub format: String,
    pub download_url: String,
    pub boot_assets_url: String,
    pub contract_url: String,
    pub installer_image: String,
    pub artifacts: Vec<ArtifactEndpoint>,
    pub cached: bool,
    pub verified: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PromoteReleaseRequest {
    pub channel: String,
    pub version: String,
    pub schematic_id: String,
    #[serde(default)]
    pub formats: Vec<String>,
    #[serde(default)]
    pub commit: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PromotionArtifact {
    pub format: String,
    pub digest: String,
    pub download_url: String,
    pub cached: bool,
    pub verified: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PromotionSourceIntegrity {
    pub catalog_sha256: String,
    pub readyz_sha256: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct PromoteReleaseResponse {
    pub schema_version: &'static str,
    pub transaction_id: String,
    pub promotion_state: &'static str,
    pub committed: bool,
    pub channel: String,
    pub version: String,
    pub schematic_id: String,
    pub artifact_matrix_digest: String,
    pub manifest_digest: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_state_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audit_path: Option<String>,
    pub source_integrity: PromotionSourceIntegrity,
    pub artifacts: Vec<PromotionArtifact>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct BuildImageResponse {
    pub id: String,
    pub format: String,
    pub artifact_path: String,
    pub schematic_path: String,
}
