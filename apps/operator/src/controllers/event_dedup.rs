//! Bounded time-window deduplication for Kubernetes Events to prevent steady-error event storms.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use k8s_openapi::api::core::v1::ObjectReference;
use tokio::time::Instant;

use super::k8s_port::K8sEventSpec;

/// Default deduplication cooldown window (`5 minutes`) for identical `(object, reason, message)` events.
pub const DEFAULT_EVENT_DEDUP_COOLDOWN: Duration = Duration::from_secs(300);
const MAX_CACHED_EVENTS: usize = 2048;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct EventKey {
    object_id: String,
    reason: String,
    message: String,
}

impl EventKey {
    fn from_parts(regarding: &ObjectReference, event: &K8sEventSpec) -> Self {
        let object_id = regarding
            .uid
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| {
                format!(
                    "{}/{}/{}",
                    regarding.kind.as_deref().unwrap_or(""),
                    regarding.namespace.as_deref().unwrap_or(""),
                    regarding.name.as_deref().unwrap_or("")
                )
            });
        Self {
            object_id,
            reason: event.reason.clone(),
            message: event.message.clone(),
        }
    }
}

/// Suppresses identical `(object, reason, message)` Kubernetes Events within `cooldown`.
#[derive(Debug)]
pub struct EventDeduplicator {
    cooldown: Duration,
    recent: Mutex<HashMap<EventKey, Instant>>,
}

impl Default for EventDeduplicator {
    fn default() -> Self {
        Self::new(DEFAULT_EVENT_DEDUP_COOLDOWN)
    }
}

impl EventDeduplicator {
    pub fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            recent: Mutex::new(HashMap::new()),
        }
    }

    /// Returns `true` if the event should be emitted now, updating the cache timestamp.
    pub fn should_emit(&self, regarding: &ObjectReference, event: &K8sEventSpec) -> bool {
        self.should_emit_at(regarding, event, Instant::now())
    }

    /// Deterministic clock variant for unit tests.
    pub fn should_emit_at(
        &self,
        regarding: &ObjectReference,
        event: &K8sEventSpec,
        now: Instant,
    ) -> bool {
        let key = EventKey::from_parts(regarding, event);
        let mut guard = self.recent.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&last_emitted) = guard.get(&key) {
            if now.saturating_duration_since(last_emitted) < self.cooldown {
                return false;
            }
        }
        if guard.len() >= MAX_CACHED_EVENTS {
            guard.retain(|_, &mut ts| now.saturating_duration_since(ts) < self.cooldown);
            if guard.len() >= MAX_CACHED_EVENTS {
                guard.clear();
            }
        }
        guard.insert(key, now);
        true
    }
}
