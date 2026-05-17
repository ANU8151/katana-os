use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Schematic {
    pub base_version: String,
    pub customization: Customization,
    pub machine_config: Option<String>,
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
