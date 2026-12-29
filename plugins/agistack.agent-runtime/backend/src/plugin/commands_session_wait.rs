//! Owner-bound long-poll support for private `agent.session.events` callers.
//!
//! Private sessions are never mirrored to `wire.session_event`, so a private
//! owner (for example the Bot Agent bridge) may pass `wait_ms` to block until
//! the session appends an event or its approval waiters change. Authorization
//! is performed by the caller before any wait starts.

use std::time::Duration;

use agistack_harness::HarnessEvent;
use serde_json::Value;
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;

/// Upper bound for a single long-poll so a bus request never parks forever.
pub(super) const MAX_WAIT_MS: u64 = 15_000;

/// Requested wait budget, capped at [`MAX_WAIT_MS`]. Absent or zero means
/// "do not wait" and keeps the original immediate response.
pub(super) fn wait_budget(payload: &Value) -> Option<Duration> {
    payload
        .get("wait_ms")
        .and_then(Value::as_u64)
        .filter(|ms| *ms > 0)
        .map(|ms| Duration::from_millis(ms.min(MAX_WAIT_MS)))
}

/// Subscriptions taken before the first read so no wakeup is lost between
/// reading the log and parking.
pub(super) struct Activity {
    pub events: broadcast::Receiver<HarnessEvent>,
    pub waiters: watch::Receiver<u64>,
}

impl Activity {
    /// Park until `session_id` appends an event, approval waiters change, or
    /// `deadline` passes. Returns `true` when woken by possible activity.
    pub(super) async fn wait(&mut self, session_id: &str, deadline: Instant) -> bool {
        let Activity { events, waiters } = self;
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => false,
            changed = waiters.changed() => {
                if changed.is_ok() {
                    return true;
                }
                // The ledger was dropped; keep waiting on events only.
                tokio::time::timeout_at(deadline, next_event(events, session_id))
                    .await
                    .unwrap_or(false)
            }
            hit = next_event(events, session_id) => hit,
        }
    }
}

async fn next_event(events: &mut broadcast::Receiver<HarnessEvent>, session_id: &str) -> bool {
    loop {
        match events.recv().await {
            Ok(HarnessEvent::SessionEvent { session_id: s, .. }) if s == session_id => {
                return true
            }
            Ok(_) => continue,
            // Missed events may include ours; let the caller re-read.
            Err(broadcast::error::RecvError::Lagged(_)) => return true,
            Err(broadcast::error::RecvError::Closed) => {
                std::future::pending::<()>().await;
            }
        }
    }
}

/// True when a private response has nothing for the caller yet.
pub(super) fn is_idle<E, P>(events: &[E], pending: &[P]) -> bool {
    events.is_empty() && pending.is_empty()
}

#[cfg(test)]
#[path = "commands_session_wait_tests.rs"]
mod tests;
