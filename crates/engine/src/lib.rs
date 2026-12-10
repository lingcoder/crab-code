//! Raw query loop for Crab Code — extracted from `crab-agents` in v2.3.
//!
//! This crate holds the low-level "messages + backend + tool executor →
//! streaming events" loop. It is intentionally thin: no system-prompt
//! assembly, no REPL state, no team orchestration — those live in `crab-agents` which
//! wraps the engine.
//!
//! Headless hosts and any SDK consumer should depend on `crab-engine` directly
//! rather than pulling in the full `crab-agents` surface.

use std::sync::Arc;

use crab_api::rate_limit::RetryPolicy;
use crab_config::effort::EffortLevel;
use crab_core::model::ModelId;
use crab_core::query::QuerySource;
use crab_hooks::HookExecutor;
use crab_session::{CompactionClient, CompactionConfig, SessionPersister};

#[path = "loop.rs"]
pub mod query_loop;
pub mod stop_hooks;
pub mod streaming;
pub mod tool_orchestration;

pub use query_loop::query_loop;
pub use stop_hooks::{StopConditions, StopReason};
pub use streaming::StreamingToolExecutor;
pub use tool_orchestration::{
    ToolCallRef, execute_tool_calls, partition_tool_calls, tool_results_message,
};

/// Query configuration.
///
/// Owns everything the loop needs to run one or more turns of LLM + tool
/// execution. Does not include conversation state or an event channel;
/// those are passed as separate parameters to [`query_loop`].
#[derive(Clone)]
pub struct QueryConfig {
    /// Model identifier to invoke for each API request.
    pub model: ModelId,
    /// Per-request output cap.
    pub max_tokens: u32,
    /// Sampling temperature (`None` = provider default).
    pub temperature: Option<f32>,
    /// Tool JSON schemas advertised to the model each request.
    pub tool_schemas: Vec<serde_json::Value>,
    /// Enable Anthropic prompt caching (ignored by other providers).
    pub cache_enabled: bool,
    /// Extended-thinking token budget — overridden by `effort` when set.
    pub budget_tokens: Option<u32>,
    /// Reasoning effort level (overrides `budget_tokens` via `to_budget_tokens`).
    pub effort: Option<EffortLevel>,
    /// Retry policy for transient API errors.
    pub retry_policy: Option<RetryPolicy>,
    /// Fallback model when the primary is overloaded (HTTP 529) or rate-limited (429).
    pub fallback_model: Option<ModelId>,
    /// Stop before the next API request once the run's `CostAccumulator`
    /// total reaches this many USD. `None` = unlimited.
    pub max_budget_usd: Option<f64>,
    /// Model override for plan mode (stronger model for architectural reasoning).
    /// When set and plan mode is active, this model is used instead of the primary.
    pub plan_model: Option<ModelId>,
    /// Hook executor for `PreToolUse` / `PostToolUse` / `UserPromptSubmit`.
    pub hook_executor: Option<Arc<HookExecutor>>,
    /// Session ID passed to hooks via `CRAB_SESSION_ID` env var.
    pub session_id: Option<String>,
    /// Query origin — gates post-response behavior (memory extraction etc.).
    pub source: QuerySource,
    /// Client for LLM-driven compaction (summarization, microcompaction).
    /// When `None`, compaction falls back to non-LLM strategies (snip/truncate).
    pub compaction_client: Option<Arc<dyn CompactionClient>>,
    /// Compaction configuration (mode, trigger thresholds, preservation rules).
    pub compaction_config: CompactionConfig,
    /// Per-turn message persister for crash-resilient JSONL transcripts.
    /// When set, each message is appended to disk as it enters the conversation.
    pub session_persister: Option<Arc<dyn SessionPersister>>,
}
