//! v1 mount operations are instructions over the original host-bound input.
//! The guest cannot supply filesystem paths, credentials or a principal.
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Inspect,
    Switch { order: Vec<usize> },
    Attach,
    Detach,
    Edit { order: Vec<usize> },
    Forget,
    Reload,
    Search { limit: usize },
    Read,
    List { show_hidden: bool },
    Mkdir,
    Worktrees { options: bool },
    Checkout,
    Remove,
    Terminals,
    Spawn { cols: u16, rows: u16 },
    Close,
    Snapshot,
    Changes,
    Revert,
    CloseSession,
}
