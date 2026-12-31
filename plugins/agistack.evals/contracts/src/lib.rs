//! Wire contracts for the evaluation center.
pub mod operations;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum EvalKindDto {
    Workspace,
    Terminal,
    Swe,
    Bfcl,
    Tau,
    Declarative,
    Harbor,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum EvalSuiteStatusDto {
    Published,
    Validating,
    Draft,
    Rejected,
    Revoked,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum EvalRunStatusDto {
    Queued,
    Preparing,
    Running,
    Verifying,
    Cancelling,
    Cancelled,
    Completed,
    InfrastructureError,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(rename_all = "snake_case")]
pub enum EvalTrialStatusDto {
    Queued,
    Running,
    Verifying,
    Pass,
    Fail,
    Infra,
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalAgentDto {
    pub id: String,
    pub name: String,
    pub version: String,
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalModelDto {
    pub id: String,
    pub provider: String,
    pub configured: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalSuiteDto {
    pub id: String,
    pub name: String,
    pub version: String,
    pub kind: EvalKindDto,
    pub count: usize,
    pub status: EvalSuiteStatusDto,
    pub reason: Option<String>,
    pub profiles: Vec<String>,
    pub agents: Vec<String>,
    pub owned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalCatalogDto {
    pub agents: Vec<EvalAgentDto>,
    pub models: Vec<EvalModelDto>,
    pub providers: Vec<String>,
    pub suites: Vec<EvalSuiteDto>,
    pub max_concurrency: usize,
    pub max_calls: usize,
    pub role: String,
    pub can_publish: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(deny_unknown_fields)]
pub struct EvalCreateRunDto {
    pub agent_ids: Vec<String>,
    pub model: String,
    pub suite_id: String,
    pub profile: String,
    pub rounds: usize,
    pub concurrency: usize,
    pub timeout_s: usize,
    pub max_calls: usize,
    pub shared: bool,
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(deny_unknown_fields)]
pub struct EvalRetryDto {
    pub request_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalEstimateDto {
    pub trials: usize,
    pub max_calls: usize,
    pub cost_usd: Option<f64>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalRunDto {
    pub id: String,
    pub suite_id: String,
    pub suite_name: String,
    pub suite_version: String,
    pub protocol_version: String,
    pub price_id: String,
    #[cfg_attr(test, ts(type = "Record<string, string>"))]
    pub versions: BTreeMap<String, String>,
    pub profile: String,
    pub agent_ids: Vec<String>,
    pub model: String,
    pub status: EvalRunStatusDto,
    pub created_at: String,
    pub owned: bool,
    pub shared: bool,
    pub rounds: usize,
    pub concurrency: usize,
    pub timeout_s: usize,
    pub max_calls: usize,
    pub total: usize,
    pub finished: usize,
    pub passed: usize,
    pub failed: usize,
    pub infra: usize,
    pub calls: usize,
    pub input_tokens: Option<usize>,
    pub output_tokens: Option<usize>,
    pub cost_usd: Option<f64>,
    pub pass_at_1: Option<f64>,
    pub pass_at_k: Option<f64>,
    pub pass_all: Option<f64>,
    pub trials: Vec<EvalTrialDto>,
    pub by_agent: Vec<EvalAgentResultDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalAgentResultDto {
    pub agent_id: String,
    pub passed: usize,
    pub failed: usize,
    pub infra: usize,
    pub pass_at_1: Option<f64>,
    pub pass_at_k: Option<f64>,
    pub pass_all: Option<f64>,
    pub cost_usd: Option<f64>,
    pub calls: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalRunsDto {
    pub runs: Vec<EvalRunDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalTrialDto {
    pub id: String,
    pub case_id: String,
    pub agent_id: String,
    pub attempt: usize,
    pub status: EvalTrialStatusDto,
    pub reason: Option<String>,
    pub input_tokens: Option<usize>,
    pub output_tokens: Option<usize>,
    pub calls: usize,
    pub cost_usd: Option<f64>,
    pub elapsed_s: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalTrialDetailDto {
    pub trial: EvalTrialDto,
    #[cfg_attr(test, ts(type = "Record<string, boolean>"))]
    pub checks: BTreeMap<String, bool>,
    #[cfg_attr(test, ts(type = "Record<string, string>"))]
    pub evidence: BTreeMap<String, String>,
    pub trajectory: String,
    pub usage: Vec<EvalUsageDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalUsageDto {
    pub role: String,
    pub calls: usize,
    pub cost_usd: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalExportDto {
    pub csv: String,
    pub jsonl: String,
    pub atif: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(deny_unknown_fields)]
pub struct EvalComparisonRequestDto {
    pub baseline_id: String,
    pub candidate_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub baseline_agent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub candidate_agent_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalPairDto {
    pub case_id: String,
    pub attempt: usize,
    pub baseline_trial_id: Option<String>,
    pub candidate_trial_id: Option<String>,
    pub baseline_agent_id: Option<String>,
    pub candidate_agent_id: Option<String>,
    pub baseline_status: Option<EvalTrialStatusDto>,
    pub candidate_status: Option<EvalTrialStatusDto>,
    pub baseline_reason: Option<String>,
    pub candidate_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalComparisonDto {
    pub delta: Option<f64>,
    pub baseline_pass_at_1: Option<f64>,
    pub candidate_pass_at_1: Option<f64>,
    pub paired: usize,
    pub excluded: usize,
    pub baseline_only: usize,
    pub candidate_only: usize,
    pub both_passed: usize,
    pub both_failed: usize,
    pub pairs: Vec<EvalPairDto>,
    pub regressions: Vec<String>,
    pub improvements: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(deny_unknown_fields)]
pub struct EvalCaseDto {
    pub id: String,
    pub prompt: String,
    #[cfg_attr(test, ts(type = "Record<string, string>"))]
    pub files: BTreeMap<String, String>,
    #[cfg_attr(test, ts(type = "Record<string, string>"))]
    pub expected_files: BTreeMap<String, String>,
    pub expected_text: Option<String>,
    #[cfg_attr(test, ts(type = "Record<string, unknown> | null"))]
    pub expected_json: Option<BTreeMap<String, Value>>,
    pub required_reads: Vec<String>,
    pub forbid_writes: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(deny_unknown_fields)]
pub struct EvalCreateSuiteDto {
    pub name: String,
    pub cases: Vec<EvalCaseDto>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(deny_unknown_fields)]
pub struct EvalImportSuiteDto {
    pub name: String,
    pub archive: String,
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
#[serde(deny_unknown_fields)]
pub struct EvalCredentialDto {
    pub provider: String,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub api_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(test, ts(export, export_to = "../src/generated/"))]
pub struct EvalProvidersDto {
    pub providers: Vec<String>,
}

#[cfg(test)]
mod comparison_tests {
    use super::EvalComparisonRequestDto;
    use serde_json::{from_value, json, to_value};

    #[test]
    fn preserve_legacy_and_agent_scoped_requests() {
        for body in [
            json!({"baseline_id": "a", "candidate_id": "b"}),
            json!({"baseline_id": "a", "candidate_id": "a", "baseline_agent_id": "agistack", "candidate_agent_id": "pi"}),
        ] {
            let dto: EvalComparisonRequestDto = from_value(body.clone()).unwrap();
            assert_eq!(to_value(dto).unwrap(), body);
        }
    }
}
