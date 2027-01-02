use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PluginRetirementDto {
    pub plugin_id: String,
    pub version: String,
    pub generation: Option<String>,
    pub state: String,
    pub data_scope: String,
    #[ts(type = "number | null")]
    pub tenants: Option<u64>,
    #[ts(type = "number | null")]
    pub keys: Option<u64>,
}

#[derive(Debug, Deserialize, TS)]
#[serde(deny_unknown_fields)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PluginDataDeletionRequest {
    pub confirm_plugin_id: String,
    pub generation: String,
    #[ts(type = "number")]
    pub expected_tenants: u64,
    #[ts(type = "number")]
    pub expected_keys: u64,
}
