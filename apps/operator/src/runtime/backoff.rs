//! Per-object bounded exponential backoff with deterministic jitter for controller retries.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use crate::controllers::ControllerError;
use crate::metrics::ControllerKind;

const BASE_BACKOFF_SECS: u64 = 2;
const VALIDATION_BASE_BACKOFF_SECS: u64 = 30;
const MAX_BACKOFF_SECS: u64 = 300;
const MAX_BACKOFF_MS: u64 = MAX_BACKOFF_SECS * 1000;
const MAX_TRACKED_OBJECTS: usize = 10_000;

type ObjectKey = (ControllerKind, String, String);

/// Tracks consecutive reconcile failures per `(controller, namespace, name)` and computes
/// bounded exponential backoff (`2s -> 4s -> 8s -> ... -> 300s`) with deterministic jitter.
#[derive(Debug, Default)]
pub struct ObjectBackoffTracker {
    failures: Mutex<HashMap<ObjectKey, u32>>,
}

impl ObjectBackoffTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Reset failure counter to 0 after a successful reconciliation.
    pub fn record_success(&self, kind: ControllerKind, namespace: &str, name: &str) {
        let mut guard = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&(kind, namespace.to_string(), name.to_string()));
    }

    /// Return current consecutive failure count for an object.
    pub fn failure_count(&self, kind: ControllerKind, namespace: &str, name: &str) -> u32 {
        let guard = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(kind, namespace.to_string(), name.to_string()))
            .copied()
            .unwrap_or(0)
    }

    /// Increment failure count for `(kind, namespace, name)` and compute next bounded requeue delay.
    pub fn next_backoff(
        &self,
        kind: ControllerKind,
        namespace: &str,
        name: &str,
        err: &ControllerError,
    ) -> Duration {
        let attempt = {
            let mut guard = self.failures.lock().unwrap_or_else(|e| e.into_inner());
            let key = (kind, namespace.to_string(), name.to_string());
            if !guard.contains_key(&key) && guard.len() >= MAX_TRACKED_OBJECTS {
                guard.clear();
            }
            let entry = guard.entry(key).or_insert(0);
            *entry = entry.saturating_add(1);
            *entry
        };

        compute_backoff_duration(kind, namespace, name, attempt, err)
    }
}

fn compute_backoff_duration(
    kind: ControllerKind,
    namespace: &str,
    name: &str,
    attempt: u32,
    err: &ControllerError,
) -> Duration {
    let base_secs = match err {
        ControllerError::Validation(_) => VALIDATION_BASE_BACKOFF_SECS,
        ControllerError::Conflict(_) | ControllerError::Api(_) | ControllerError::S3Cleanup(_) => {
            BASE_BACKOFF_SECS
        }
    };
    let shift = attempt.saturating_sub(1).min(8);
    let exp_secs = base_secs
        .saturating_mul(1u64 << shift)
        .min(MAX_BACKOFF_SECS);
    let exp_ms = exp_secs.saturating_mul(1000);
    let max_jitter_ms = (exp_ms / 10).max(1);
    let jitter_ms =
        deterministic_hash(kind.as_str(), namespace, name, attempt) % (max_jitter_ms + 1);
    Duration::from_millis(exp_ms.saturating_add(jitter_ms).min(MAX_BACKOFF_MS))
}

fn deterministic_hash(controller: &str, namespace: &str, name: &str, attempt: u32) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in [controller.as_bytes(), namespace.as_bytes(), name.as_bytes()] {
        for &b in part {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash ^= u64::from(attempt);
    hash = hash.wrapping_mul(0x100000001b3);
    hash
}
