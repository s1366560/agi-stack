//! The journal revision belongs to the whole owner. A CAS miss can simply
//! mean that a different run made progress. Only a new sequence for our own
//! run invalidates the claim. Never re-execute a step on a write collision.
use agistack_plugin_sdk::PluginError;

pub(crate) struct CheckpointRetry {
    expected_seq: i64,
    deadline: Option<i64>,
    misses: u16,
}

impl CheckpointRetry {
    pub(crate) fn new(expected_seq: i64) -> Self {
        Self {
            expected_seq,
            deadline: None,
            misses: 0,
        }
    }

    pub(crate) fn validate_claim(&self, current_seq: i64) -> Result<(), PluginError> {
        if current_seq != self.expected_seq {
            return Err(PluginError::new("conflict", "stale workflow claim"));
        }
        Ok(())
    }

    pub(crate) fn after_miss(&mut self, now: i64, lease: Option<i64>) -> Result<(), PluginError> {
        if lease.is_some_and(|expires| now >= expires) {
            return Err(PluginError::new("conflict", "expired workflow claim"));
        }
        // Bound the time spent behind other writers. A second limit protects
        // against a stalled or backward-moving clock.
        let deadline = *self
            .deadline
            .get_or_insert_with(|| now.saturating_add(12_000));
        self.misses += 1;
        if now >= deadline || self.misses >= 256 {
            return Err(PluginError::new("storage", "workflow journal contention"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrelated_writers_can_advance_the_global_revision_repeatedly() {
        let mut retry = CheckpointRetry::new(42);
        for now in 1..=48 {
            retry.after_miss(now * 10, Some(30_000)).unwrap();
            retry.validate_claim(42).unwrap();
        }
        assert_eq!(retry.validate_claim(43).unwrap_err().code, "conflict");
    }

    #[test]
    fn contention_is_bounded_even_if_the_clock_stops_and_never_renews_the_lease() {
        let mut retry = CheckpointRetry::new(42);
        retry.after_miss(1, Some(50)).unwrap();
        assert_eq!(retry.after_miss(50, Some(50)).unwrap_err().code, "conflict");
        assert_eq!(retry.after_miss(20_000, None).unwrap_err().code, "storage");
        let mut stuck = CheckpointRetry::new(42);
        assert!((0..512).any(|_| stuck.after_miss(1, None).is_err()));
    }
}
