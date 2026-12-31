//! Device transport operations. The host binds all resource handles to the
//! original route or event. No plugin-supplied principal or endpoint is used.
use crate::{DispatchTaskRequest, ExecutionTarget};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const TOPIC: &str = "host.device_transport";
pub const CAPABILITY: &str = "host_port:device_transport:v1";

#[derive(Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Operation {
    Metrics,
    Bind,
    Unbind,
    Presence,
    Peers,
    Forget {
        device_id: String,
    },
    Enqueue {
        request: DispatchTaskRequest,
    },
    Receipts,
    Receipt {
        task_id: String,
    },
    Cancel {
        task_id: String,
    },
    Resolve {
        task_id: String,
        call_id: String,
        decision: String,
    },
    Target {
        session_id: String,
    },
    Assign {
        session_id: String,
        target: ExecutionTarget,
    },
    Model {
        target: ExecutionTarget,
    },
    Send {
        target: ExecutionTarget,
    },
    Poll {
        target: ExecutionTarget,
    },
    Control {
        target: ExecutionTarget,
    },
    Forward,
}

pub type Reply = Result<Value, (u16, String)>;
