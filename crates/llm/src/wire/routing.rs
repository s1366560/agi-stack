//! Routing uses public catalog metadata and indexes into the originating
//! batch. No endpoint, credential, transport handle or user text is exposed.
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub struct Provider {
    pub id: String,
    pub models: Vec<Model>,
}

#[derive(Serialize, Deserialize)]
pub struct Model {
    pub id: String,
    pub chat: bool,
    pub tool: bool,
    pub status: Option<String>,
    pub last_updated: Option<String>,
    pub release_date: Option<String>,
    pub context: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Candidate {
    pub provider: String,
    pub model: String,
    pub vision: bool,
    pub tool: bool,
    pub context: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouterPlan {
    pub targets: Vec<usize>,
    pub router: usize,
    pub fallback: usize,
    pub max_tokens: u32,
    pub prompt: RoutingPrompt,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoutingPrompt {
    pub system: String,
    pub tool_description: String,
    pub targets_label: String,
    pub message_label: String,
    pub snippet_chars: usize,
}
