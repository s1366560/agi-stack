//! Hard limits for a model turn and its tool calls.

use serde::{Deserialize, Serialize};

/// A per-session spend ceiling. Each bound is optional; `None` means "unbounded on
/// that axis". Counting is pure arithmetic — AGENTS.md explicitly lists budget
/// counters (rounds, tool-calls, tokens) as *deterministic*, not agent judgments.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostBudget {
    #[serde(default)]
    pub max_rounds: Option<u64>,
    #[serde(default)]
    pub max_tool_calls: Option<u64>,
    #[serde(default)]
    pub max_tokens: Option<u64>,
    #[serde(default, alias = "max_cost_micros")]
    pub max_cost_micro_usd: Option<u64>,
    #[serde(default)]
    pub max_wall_ms: Option<u64>,
}

impl CostBudget {
    /// A budget bounded only by round count.
    pub fn rounds(max_rounds: u64) -> Self {
        Self {
            max_rounds: Some(max_rounds),
            ..Self::default()
        }
    }

    /// A budget bounded only by tool-call count.
    pub fn tool_calls(max_tool_calls: u64) -> Self {
        Self {
            max_tool_calls: Some(max_tool_calls),
            ..Self::default()
        }
    }

    /// A budget bounded only by token count.
    pub fn tokens(max_tokens: u64) -> Self {
        Self {
            max_tokens: Some(max_tokens),
            ..Self::default()
        }
    }

    /// A budget bounded by estimated cost in micro-USD.
    pub fn cost_micros(max_cost_micros: u64) -> Self {
        Self {
            max_cost_micro_usd: Some(max_cost_micros),
            ..Self::default()
        }
    }

    /// A budget bounded by wall-clock duration in milliseconds.
    pub fn wall_ms(max_wall_ms: u64) -> Self {
        Self {
            max_wall_ms: Some(max_wall_ms),
            ..Self::default()
        }
    }
}

/// Monotonic counters for the per-turn budget.
#[derive(Debug, Clone)]
pub struct CostTracker {
    budget: CostBudget,
    rounds: u64,
    tool_calls: u64,
    tokens: u64,
    cost_micro_usd: u64,
    elapsed_wall_ms: u64,
}

impl CostTracker {
    pub fn new(budget: CostBudget) -> Self {
        Self {
            budget,
            rounds: 0,
            tool_calls: 0,
            tokens: 0,
            cost_micro_usd: 0,
            elapsed_wall_ms: 0,
        }
    }

    /// Seed the round counter when resuming a checkpointed session so the budget
    /// spans the whole session, not just the current process.
    pub fn seed_rounds(&mut self, rounds: u64) {
        self.rounds = rounds;
    }

    /// Seed cumulative usage counters when resuming a checkpointed session.
    pub fn seed_usage(&mut self, rounds: u64, tool_calls: u64, tokens: u64, cost_micro_usd: u64) {
        self.rounds = rounds;
        self.tool_calls = tool_calls;
        self.tokens = tokens;
        self.cost_micro_usd = cost_micro_usd;
    }

    pub fn record_round(&mut self) {
        self.rounds = self.rounds.saturating_add(1);
    }

    pub fn record_tool_call(&mut self) {
        self.tool_calls = self.tool_calls.saturating_add(1);
    }

    pub fn add_tokens(&mut self, tokens: u64) {
        self.tokens = self.tokens.saturating_add(tokens);
    }

    pub fn add_cost_micro_usd(&mut self, micro_usd: u64) {
        self.cost_micro_usd = self.cost_micro_usd.saturating_add(micro_usd);
    }

    pub(crate) fn wall_deadline(&self, started: u64) -> u64 {
        self.budget
            .max_wall_ms
            .map_or(u64::MAX, |ms| started.saturating_add(ms))
    }

    pub fn observe_wall_elapsed_ms(&mut self, elapsed_ms: u64) {
        self.elapsed_wall_ms = self.elapsed_wall_ms.max(elapsed_ms);
    }

    pub fn rounds(&self) -> u64 {
        self.rounds
    }

    pub fn tokens(&self) -> u64 {
        self.tokens
    }

    /// Snapshot *before* a model request. One round may contain several calls
    /// and provider attempts, so it must not be labelled a request quota.
    pub(crate) fn near_limits(
        &self,
        step_limit: u32,
        elapsed_ms: u64,
    ) -> impl Iterator<Item = (&'static str, u64, u64)> {
        let rounds = self
            .budget
            .max_rounds
            .unwrap_or(u64::MAX)
            .min(step_limit.into());
        [
            ("model rounds", Some(rounds), self.rounds, 2),
            ("tool calls", self.budget.max_tool_calls, self.tool_calls, 1),
            ("total tokens", self.budget.max_tokens, self.tokens, 0),
            (
                "wall ms",
                self.budget.max_wall_ms,
                elapsed_ms.max(self.elapsed_wall_ms),
                0,
            ),
        ]
        .into_iter()
        .filter_map(|(unit, limit, used, reserve)| {
            let limit = limit?;
            let left = limit.saturating_sub(used);
            (left <= (limit / 4).max(reserve)).then_some((unit, left, limit))
        })
    }

    pub fn cost_micro_usd(&self) -> u64 {
        self.cost_micro_usd
    }

    /// Proposed calls are counted before dispatch. Crossing the cap is not
    /// permission to execute an arbitrarily large final parallel batch.
    pub(crate) fn batch_denied(&self) -> bool {
        self.budget
            .max_tool_calls
            .is_some_and(|m| self.tool_calls > m)
            || self.budget.max_tokens.is_some_and(|m| self.tokens >= m)
            || self.budget.max_rounds.is_some_and(|m| self.rounds >= m)
            || self
                .budget
                .max_cost_micro_usd
                .is_some_and(|m| self.cost_micro_usd >= m)
            || self
                .budget
                .max_wall_ms
                .is_some_and(|m| self.elapsed_wall_ms >= m)
    }

    /// Whether any bounded axis has reached its ceiling (`counter >= max`). Pure
    /// arithmetic over the set bounds.
    pub fn over_budget(&self) -> bool {
        self.budget.max_rounds.is_some_and(|m| self.rounds >= m)
            || self
                .budget
                .max_tool_calls
                .is_some_and(|m| self.tool_calls >= m)
            || self.budget.max_tokens.is_some_and(|m| self.tokens >= m)
            || self
                .budget
                .max_cost_micro_usd
                .is_some_and(|m| self.cost_micro_usd >= m)
            || self
                .budget
                .max_wall_ms
                .is_some_and(|m| self.elapsed_wall_ms >= m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn near_limits_separates_counters_and_never_changes_enforcement() {
        let mut c = CostTracker::new(CostBudget {
            max_rounds: Some(30),
            max_tool_calls: Some(4),
            max_tokens: Some(u64::MAX),
            max_wall_ms: Some(80),
            ..Default::default()
        });
        assert_eq!(c.near_limits(8, 59).count(), 0);
        c.seed_usage(6, 3, u64::MAX - 2, 0);
        c.observe_wall_elapsed_ms(72);
        assert_eq!(
            c.near_limits(8, 60).collect::<Vec<_>>(),
            [
                ("model rounds", 2, 8),
                ("tool calls", 1, 4),
                ("total tokens", 2, u64::MAX),
                ("wall ms", 8, 80),
            ]
        );
        assert_eq!(c.near_limits(30, 99).last(), Some(("wall ms", 0, 80)));
        assert!(!c.over_budget());
        c.record_tool_call();
        assert!(c.over_budget());
    }

    #[test]
    fn cost_tracker_is_pure_arithmetic() {
        let mut c = CostTracker::new(CostBudget::rounds(3));
        assert!(!c.over_budget());
        c.record_round();
        c.record_round();
        assert!(!c.over_budget()); // 2 < 3
        c.record_round();
        assert!(c.over_budget()); // 3 >= 3
    }

    #[test]
    fn cost_tracker_seed_and_multiaxis() {
        let mut c = CostTracker::new(CostBudget {
            max_rounds: Some(10),
            max_tool_calls: Some(2),
            max_tokens: None,
            ..Default::default()
        });
        c.seed_rounds(5);
        assert_eq!(c.rounds(), 5);
        assert!(!c.over_budget());
        c.record_tool_call();
        c.record_tool_call();
        assert!(c.over_budget()); // tool_calls 2 >= 2

        let mut wall = CostTracker::new(CostBudget {
            max_wall_ms: Some(5_000),
            max_cost_micro_usd: Some(100_000),
            ..Default::default()
        });
        wall.seed_usage(1, 0, 500, 50_000);
        wall.observe_wall_elapsed_ms(4_999);
        assert!(!wall.over_budget());
        wall.observe_wall_elapsed_ms(5_000);
        assert!(wall.over_budget());
    }
}
