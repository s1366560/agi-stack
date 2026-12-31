//! Public wire DTOs and tunnel protocol frames for `agistack.cloud-edge`.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

#[cfg(feature = "in-host")]
mod relay;
#[cfg(feature = "in-host")]
pub use relay::{DeviceTunnelRelayPort, RelayedTunnelFrame};

/// Where a session's turns execute: locally on the current host, on the bound Cloud host,
/// or delegated to a specific online device owned by the current user.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(tag = "mode", rename_all = "snake_case")]
#[ts(export, export_to = "../src/generated/")]
pub enum ExecutionTarget {
    #[default]
    Local,
    Cloud,
    Device {
        device_id: String,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../src/generated/")]
pub enum DeviceKind {
    #[default]
    Desktop,
    Web,
    Headless,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../src/generated/")]
pub enum DeviceStatus {
    Online,
    Busy,
    #[default]
    Offline,
}

/// A device's current execution binding. No credentials, network settings or
/// provider-specific fields belong in tunnel presence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(deny_unknown_fields)]
#[ts(export, export_to = "../src/generated/")]
pub struct ExecutionModelDto {
    pub provider: String,
    pub model: String,
    pub llm_intelligence: bool,
    pub context_limit: Option<usize>,
}

impl ExecutionModelDto {
    pub fn valid(&self) -> bool {
        (1..=64).contains(&self.provider.len())
            && self
                .provider
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            && (1..=256).contains(&self.model.len())
            && self.model.trim() == self.model
            && !self.model.contains("://")
            && !self.model.chars().any(char::is_control)
            && self
                .context_limit
                .is_none_or(|n| (1..=9_007_199_254_740_991_u64).contains(&(n as u64)))
    }
}

// Malformed optional metadata must not interrupt an otherwise valid tunnel.
// Empty and legacy frames clear the previous value instead of retaining it.
fn read_model<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<ExecutionModelDto>, D::Error> {
    let value = Value::deserialize(d)?;
    Ok(serde_json::from_value(value)
        .ok()
        .filter(ExecutionModelDto::valid))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct UserDeviceDto {
    pub device_id: String,
    pub tenant_id: String,
    pub user_id: String,
    pub device_name: String,
    pub kind: DeviceKind,
    pub platform: String,
    pub arch: String,
    pub app_version: String,
    pub capabilities: Vec<String>,
    pub workspaces: Vec<String>,
    pub status: DeviceStatus,
    pub connected_at_ms: u64,
    pub last_seen_at_ms: u64,
    pub active_tasks: usize,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_model"
    )]
    #[ts(optional)]
    pub execution_model: Option<ExecutionModelDto>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../src/generated/")]
pub enum DispatchedTaskStatus {
    #[default]
    Queued,
    Dispatched,
    Running,
    WaitingApproval,
    WaitingIntervention,
    Completed,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct DispatchedTaskDto {
    pub task_id: String,
    pub idempotency_key: String,
    pub tenant_id: String,
    pub user_id: String,
    pub target_device_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_session_id: Option<String>,
    pub prompt: String,
    pub status: DispatchedTaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct DispatchTaskRequest {
    pub device_id: String,
    pub prompt: String,
    #[serde(default)]
    pub source_session_id: Option<String>,
    #[serde(default)]
    pub preset_id: Option<String>,
    #[serde(default)]
    pub workspace_hint: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct DevicePresenceRequest {
    pub device_id: String,
    pub device_name: String,
    #[serde(default)]
    pub kind: DeviceKind,
    #[serde(default)]
    pub platform: String,
    #[serde(default)]
    pub arch: String,
    #[serde(default)]
    pub app_version: String,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub workspaces: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct ConnectCloudRequest {
    pub cloud_url: String,
    #[serde(default)]
    pub token: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub password: Option<String>,
    #[serde(default)]
    pub tenant_id: Option<String>,
    #[serde(default)]
    pub device_name: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct CloudOrganizationDto {
    pub id: String,
    pub name: String,
}

/// The sandboxed UI only receives structured results, never a remote error
/// body. Preserve the original response shape for successful connections.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
#[serde(untagged)]
pub enum CloudConnectResponse {
    Bound(Box<CloudConnectionStatusDto>),
    Choose {
        organizations: Vec<CloudOrganizationDto>,
    },
    Failed {
        login_issue: CloudLoginIssue,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
#[serde(rename_all = "snake_case")]
pub enum CloudLoginIssue {
    Rejected,
    Network,
    Service,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export, export_to = "../src/generated/")]
pub struct CloudConnectionStatusDto {
    pub runtime_profile: String,
    pub connected: bool,
    pub tunnel_state: String,
    pub cloud_url: String,
    pub device_id: String,
    pub device_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant_id: Option<String>,
    pub allow_remote_dispatch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// Full-duplex JSON frames exchanged over `/api/v1/p/agistack.cloud-edge/ws/device-tunnel`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DeviceTunnelFrame {
    DeviceHello {
        device_id: String,
        device_name: String,
        kind: DeviceKind,
        platform: String,
        arch: String,
        app_version: String,
        capabilities: Vec<String>,
        workspaces: Vec<String>,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "read_model"
        )]
        execution_model: Option<ExecutionModelDto>,
    },
    HelloAck {
        device_id: String,
        server_time_ms: u64,
    },
    Heartbeat {
        device_id: String,
        active_tasks: usize,
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "read_model"
        )]
        execution_model: Option<ExecutionModelDto>,
        ts_ms: u64,
    },
    HeartbeatAck {
        ts_ms: u64,
    },
    TaskDispatch {
        task_id: String,
        idempotency_key: String,
        prompt: String,
        #[serde(default)]
        preset_id: Option<String>,
        #[serde(default)]
        workspace_hint: Option<String>,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// Read a saved device receipt without scheduling another turn.
    /// Negotiated through the task_receipts_v1 DeviceHello capability.
    TaskReceiptQuery {
        task_id: String,
    },
    TaskAck {
        task_id: String,
        remote_session_id: String,
    },
    TaskPaused {
        task_id: String,
        remote_session_id: String,
        code: String,
    },
    TaskSteer {
        task_id: String,
        message: String,
    },
    TaskCancel {
        task_id: String,
    },
    TaskApprovalResolve {
        task_id: String,
        call_id: String,
        decision: String,
    },
    TaskWireFrame {
        task_id: String,
        topic: String,
        payload: Value,
    },
    /// Hybrid Cloud->Device remote tool execution request (F3.2c).
    ToolInvokeRequest {
        request_id: String,
        tool_name: String,
        #[serde(default)]
        arguments: Value,
    },
    /// Hybrid Device->Cloud remote tool execution response (F3.2c).
    ToolInvokeResult {
        request_id: String,
        ok: bool,
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    TaskCompleted {
        task_id: String,
        final_text: String,
    },
    TaskFailed {
        task_id: String,
        error: String,
    },
}
pub mod transport;
