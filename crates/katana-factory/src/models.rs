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
}

#[derive(Debug, Clone, Serialize)]
pub struct SchematicResponse {
    pub id: String,
    pub installer_image: String,
    pub schematic: Schematic,
}

#[derive(Debug, Clone, Serialize)]
pub struct FactoryCatalog {
    pub api_version: &'static str,
    pub boot_models: Vec<&'static str>,
    pub formats: Vec<&'static str>,
    pub architectures: Vec<&'static str>,
    pub platforms: Vec<&'static str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ArtifactMetadata {
    pub schematic_id: String,
    pub version: String,
    pub architecture: String,
    pub platform: String,
    pub format: String,
    pub download_url: String,
    pub installer_image: String,
    pub cached: bool,
    pub verified: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuildImageResponse {
    pub id: String,
    pub format: String,
    pub artifact_path: String,
    pub schematic_path: String,
}
