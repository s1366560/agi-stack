//! Public MCP sidecar status. Process arguments, executable paths and workspace paths stay private.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub(super) enum ProgramSelection {
    Selected,
    NoProject,
    MissingProgram,
    CommandRequired,
    LanguageRequired,
    WorkspaceUnavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub(super) struct SidecarProgramDto {
    language: String,
    executable: String,
    state: ProgramSelection,
}

impl SidecarProgramDto {
    pub(super) fn parse(value: &serde_json::Value) -> Option<Self> {
        let result: Self = serde_json::from_value(value.clone()).ok()?;
        let valid = [&result.language, &result.executable]
            .into_iter()
            .all(|s| s.len() <= 128 && !s.contains(['/', '\\']) && !s.contains(char::is_control));
        valid.then_some(result)
    }
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub(super) struct SidecarServerDto {
    pub name: String,
    pub command: Option<String>,
    pub connected: bool,
    pub error: Option<&'static str>,
    pub retryable: bool,
    pub tool_count: u32,
    #[cfg_attr(test, ts(type = "number | null"))]
    pub workspace_revision: Option<u64>,
    pub program_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(test, ts(optional))]
    pub program_status: Option<SidecarProgramDto>,
}

#[derive(Debug, Serialize)]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub(super) struct SidecarStatusDto {
    pub mounted: bool,
    pub connected: bool,
    pub mode: &'static str,
    pub sidecar_bin: String,
    pub mcp_server: String,
    pub servers: Vec<SidecarServerDto>,
}

#[test]
fn status_omits_paths_and_unexpected_metadata() {
    use serde_json::json;
    let mut status = json!({"language":"typescript","executable":"typescript-language-server","state":"missing_program","arguments":["hidden"]});
    let dto = SidecarProgramDto::parse(&status).unwrap();
    assert!(serde_json::to_value(dto)
        .unwrap()
        .get("arguments")
        .is_none());
    status["executable"] = json!("/private/server");
    assert!(SidecarProgramDto::parse(&status).is_none());
}
