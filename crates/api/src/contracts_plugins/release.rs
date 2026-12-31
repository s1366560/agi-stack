//! Release and batch preview DTOs exported via `ts-rs` to
//! `packages/plugin-contracts/src/generated/`.

use agistack_plugins::PluginUpdateReviewDto;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PluginReleaseDto {
    pub revision: String,
    pub artifact: String,
    pub previous_artifact: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub previous_version: Option<String>,
    pub unavailable_optional: Vec<String>,
}

impl From<agistack_plugins::fiber_bridge::PluginReleaseView> for PluginReleaseDto {
    fn from(v: agistack_plugins::fiber_bridge::PluginReleaseView) -> Self {
        Self {
            revision: v.revision.to_string(),
            artifact: v.artifact,
            previous_artifact: v.previous_artifact,
            previous_version: v.previous_version,
            unavailable_optional: v.unavailable_optional,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PluginUpdatePreviewErrorDto {
    pub plugin_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub target_version: Option<String>,
    pub error: String,
}

impl From<agistack_plugins::PluginUpdatePreviewError> for PluginUpdatePreviewErrorDto {
    fn from(e: agistack_plugins::PluginUpdatePreviewError) -> Self {
        Self {
            plugin_id: e.plugin_id,
            target_version: e.target_version,
            error: e.error,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(
    export,
    export_to = "../../../packages/plugin-contracts/src/generated/"
)]
pub struct PluginUpdatePreviewBatchDto {
    #[ts(type = "Array<import('./PluginUpdateReviewDto').PluginUpdateReviewDto>")]
    pub reviews: Vec<PluginUpdateReviewDto>,
    pub errors: Vec<PluginUpdatePreviewErrorDto>,
}

impl From<agistack_plugins::PluginUpdatePreviewBatch> for PluginUpdatePreviewBatchDto {
    fn from(b: agistack_plugins::PluginUpdatePreviewBatch) -> Self {
        Self {
            reviews: b.reviews,
            errors: b.errors.into_iter().map(Into::into).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use agistack_plugins::fiber_bridge::PluginReleaseView;

    use super::PluginReleaseDto;

    #[test]
    fn release_dto_serializes_previous_version_only_when_present() {
        let with_prev = PluginReleaseDto::from(PluginReleaseView {
            revision: 7,
            artifact: "a".repeat(64),
            previous_artifact: Some("b".repeat(64)),
            previous_version: Some("0.9.0".into()),
            unavailable_optional: Vec::new(),
        });
        let json_with = serde_json::to_value(&with_prev).expect("serialize with previous_version");
        assert_eq!(json_with["revision"], "7");
        assert_eq!(json_with["previous_version"], "0.9.0");

        let without_prev = PluginReleaseDto::from(PluginReleaseView {
            revision: 8,
            artifact: "c".repeat(64),
            previous_artifact: None,
            previous_version: None,
            unavailable_optional: Vec::new(),
        });
        let json_without =
            serde_json::to_value(&without_prev).expect("serialize without previous_version");
        assert!(json_without.get("previous_version").is_none());
    }
}
