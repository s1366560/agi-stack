//! Shared, portable plugin data contracts. Host resources and async handlers stay in Runtime.

pub mod management;
pub mod manifest;
mod scope;
mod timer;
mod transport;

pub use manifest::*;
pub use scope::ScopePath;
pub use timer::{
    AbiTimerArmRequest, AbiTimerCallbackAction, AbiTimerCancelBySessionRequest,
    AbiTimerCancelRequest, AbiTimerEntry, MAX_TIMERS_PER_OWNER, MAX_TIMER_PAYLOAD_BYTES,
    TIMER_CAPABILITY,
};
pub use transport::{
    AbiEvalPinnedPolicyRequest, AbiHostRuntimeInfo, AbiJournalAppendBatch, AbiJournalAppendResult,
    AbiJournalEntry, AbiJournalLoad, AbiJournalPageQuery, CallContext, EventEnvelope, PluginError,
    PluginHttpRequest, PluginHttpResponse, ProjectionFoldInput, ToolInput,
};

/// Explicit dispatch contracts. Legacy publishers without a mode retain serial delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(test, derive(ts_rs::TS))]
#[cfg_attr(
    test,
    ts(
        export,
        export_to = "../../../packages/plugin-contracts/src/generated/"
    )
)]
pub enum DispatchMode {
    Emit,
    Parallel,
    Serial,
    Bail,
    Waterfall,
}
