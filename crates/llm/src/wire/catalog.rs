//! Public registry facts for a generation-bound catalog policy. Never include
//! endpoint headers, credential values, hidden bindings or transport objects.
use serde::{Deserialize, Serialize};
use std::{cmp::Reverse, collections::BTreeMap};

#[derive(Serialize, Deserialize)]
pub struct Page {
    pub query: BTreeMap<String, String>,
    pub rows: Vec<Row>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Row {
    Binding {
        provider: String,
        model: String,
        active: bool,
        chat: bool,
        tool_call: bool,
    },
    Provider {
        id: String,
        name: String,
        env: Vec<String>,
        models: Vec<(String, String)>,
        configured: bool,
        supported: bool,
        active: bool,
    },
    Model {
        id: String,
        name: String,
        family: Option<String>,
        description: Option<String>,
        status: Option<String>,
        tool_call: bool,
        reasoning: bool,
        vision: bool,
        chat: bool,
        last_updated: Option<String>,
        release_date: Option<String>,
        context: u64,
    },
    Canonical {
        id: String,
        name: String,
        family: Option<String>,
        description: Option<String>,
        tool_call: bool,
        reasoning: bool,
        vision: bool,
        providers: Vec<(String, String)>,
    },
}

/// The guest supplies lexicographic keys so the driver can merge bounded
/// pages without keeping an entire provider registry inside the Wasm VM.
#[derive(Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Key {
    Number(u64),
    Text(String),
    Descending(Reverse<String>),
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub rows: Vec<(usize, Vec<Key>)>,
    pub limit: Option<usize>,
}
