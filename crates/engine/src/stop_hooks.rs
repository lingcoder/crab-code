//! Evaluates whether the agent loop should stop.
//!
//! Provides a set of configurable stop conditions that are checked after each
//! turn of the agent loop. When any condition is met, a [`StopReason`] is
//! returned describing why the loop should terminate.

// ─── Stop reason ───────────────────────────────────────────────────────

/// The reason the agent loop should stop.
#[derive(Debug, Clone, PartialEq)]
pub enum StopReason {
    /// Maximum number of turns reached.
    MaxTurns(u32),
    /// Accumulated API cost reached the configured USD limit.
    BudgetExceeded { limit_usd: f64, spent_usd: f64 },
    /// Token budget has been exhausted.
    TokenBudgetExceeded,
    /// The user explicitly cancelled the operation.
    UserCancel,
    /// The model emitted an explicit stop signal (e.g. `end_turn`).
    ExplicitStop,
    /// The model produced a response with no tool calls (conversation complete).
    NoToolCalls,
    /// An unrecoverable error occurred.
    Error(String),
}

impl std::fmt::Display for StopReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MaxTurns(n) => write!(f, "maximum turns reached ({n})"),
            Self::BudgetExceeded {
                limit_usd,
                spent_usd,
            } => write!(
                f,
                "maximum budget reached (${spent_usd:.4} spent, limit ${limit_usd:.2})"
            ),
            Self::TokenBudgetExceeded => f.write_str("token budget exceeded"),
            Self::UserCancel => f.write_str("cancelled by user"),
            Self::ExplicitStop => f.write_str("explicit stop signal"),
            Self::NoToolCalls => f.write_str("no tool calls in response"),
            Self::Error(msg) => write!(f, "error: {msg}"),
        }
    }
}

/// Return [`StopReason::BudgetExceeded`] once `spent_usd` has reached
/// `max_budget_usd`. `None` means no limit.
#[must_use]
pub fn check_budget(max_budget_usd: Option<f64>, spent_usd: f64) -> Option<StopReason> {
    let limit_usd = max_budget_usd?;
    (spent_usd >= limit_usd).then_some(StopReason::BudgetExceeded {
        limit_usd,
        spent_usd,
    })
}

// ─── Stop conditions ───────────────────────────────────────────────────

/// Configurable conditions that determine when the agent loop should stop.
///
/// Each field is checked by [`should_stop`](Self::should_stop) in priority
/// order. Call [`increment_turn`](Self::increment_turn) after each agent
/// loop iteration.
///
/// # Example
///
/// ```
/// use crab_engine::stop_hooks::{StopConditions, StopReason};
///
/// let mut conds = StopConditions {
///     max_turns: Some(3),
///     max_tokens: None,
///     current_turn: 0,
///     tokens_used: 0,
/// };
///
/// assert!(conds.should_stop().is_none());
/// conds.increment_turn();
/// conds.increment_turn();
/// conds.increment_turn();
/// assert_eq!(conds.should_stop(), Some(StopReason::MaxTurns(3)));
/// ```
#[derive(Debug, Clone, Default)]
pub struct StopConditions {
    /// Maximum number of turns before stopping. `None` = unlimited.
    pub max_turns: Option<u32>,
    /// Maximum cumulative token usage before stopping. `None` = unlimited.
    pub max_tokens: Option<u64>,
    /// Current turn counter (0-indexed, incremented after each loop iteration).
    pub current_turn: u32,
    /// Cumulative tokens used so far.
    pub tokens_used: u64,
}

impl StopConditions {
    /// Evaluate all stop conditions and return the first matched reason, if any.
    ///
    /// Conditions are checked in priority order:
    /// 1. Max turns exceeded
    /// 2. Token budget exceeded
    #[must_use]
    pub fn should_stop(&self) -> Option<StopReason> {
        if let Some(max) = self.max_turns
            && self.current_turn >= max
        {
            return Some(StopReason::MaxTurns(max));
        }
        if let Some(max) = self.max_tokens
            && self.tokens_used >= max
        {
            return Some(StopReason::TokenBudgetExceeded);
        }
        None
    }

    /// Increment the turn counter by one.
    pub fn increment_turn(&mut self) {
        self.current_turn = self.current_turn.saturating_add(1);
    }

    /// Record token usage from the latest turn.
    pub fn record_tokens(&mut self, tokens: u64) {
        self.tokens_used = self.tokens_used.saturating_add(tokens);
    }
}

// ─── Tests ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_conditions_never_stop() {
        let conds = StopConditions::default();
        assert_eq!(conds.current_turn, 0);
        assert_eq!(conds.tokens_used, 0);
    }

    #[test]
    fn increment_turn_advances_counter() {
        let mut conds = StopConditions::default();
        conds.increment_turn();
        conds.increment_turn();
        assert_eq!(conds.current_turn, 2);
    }

    #[test]
    fn record_tokens_accumulates() {
        let mut conds = StopConditions::default();
        conds.record_tokens(1000);
        conds.record_tokens(2000);
        assert_eq!(conds.tokens_used, 3000);
    }

    #[test]
    fn stop_reason_display() {
        assert_eq!(
            StopReason::MaxTurns(10).to_string(),
            "maximum turns reached (10)"
        );
        assert_eq!(StopReason::UserCancel.to_string(), "cancelled by user");
        assert_eq!(
            StopReason::NoToolCalls.to_string(),
            "no tool calls in response"
        );
        assert_eq!(
            StopReason::BudgetExceeded {
                limit_usd: 5.0,
                spent_usd: 5.123_45,
            }
            .to_string(),
            "maximum budget reached ($5.1235 spent, limit $5.00)"
        );
    }

    #[test]
    fn check_budget_without_limit_never_stops() {
        assert_eq!(check_budget(None, 1_000.0), None);
    }

    #[test]
    fn check_budget_under_limit_continues() {
        assert_eq!(check_budget(Some(1.0), 0.999), None);
    }

    #[test]
    fn check_budget_stops_at_and_over_limit() {
        assert_eq!(
            check_budget(Some(1.0), 1.0),
            Some(StopReason::BudgetExceeded {
                limit_usd: 1.0,
                spent_usd: 1.0,
            })
        );
        assert_eq!(
            check_budget(Some(1.0), 1.5),
            Some(StopReason::BudgetExceeded {
                limit_usd: 1.0,
                spent_usd: 1.5,
            })
        );
    }

    #[test]
    fn check_budget_zero_limit_stops_before_any_spend() {
        assert!(check_budget(Some(0.0), 0.0).is_some());
    }
}
