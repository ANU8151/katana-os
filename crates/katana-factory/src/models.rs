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
    #[serde(default)]
    pub boot_model: BootModel,
    pub customization: Customization,
    pub machine_config: Option<String>,
    /// OCI image reference to pull boot assets from (e.g. `ghcr.io/owner/katana:v1.0.0`).
    /// When set the factory pulls vmlinuz / initrd / rootfs.squashfs directly from the
    /// registry instead of relying on the base-version OCI source or local fallback assets.
    pub oci_src: Option<String>,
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
    pub system_extensions: Vec<String>,
    pub kernel_args: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CreateSchematicResponse {
    pub id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BuildImageResponse {
    pub id: String,
    pub format: String,
    pub artifact_path: String,
    pub schematic_path: String,
}
