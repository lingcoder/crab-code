pub mod builtin;
pub mod coordinator;
pub mod definition;
pub mod llm_compaction_client;
pub mod mcp_skills;
pub mod prompt;
pub mod runtime;
pub mod session;
pub mod summarizer;
pub mod teams;

pub use builtin::builtin_agents;
pub use coordinator::{PermissionDecisionEvent, PermissionSyncManager};
pub use definition::{AgentColor, AgentDefinition, AgentSource, ToolSet};
pub use llm_compaction_client::LlmCompactionClient;
pub use prompt::{build_system_prompt, build_system_prompt_with_memories};
pub use runtime::{
    AgentRuntime, CompactNowResult, NotificationHookSink, QueryTaskResult, RuntimeInitConfig,
    RuntimeInitMeta, TeamMemberSnapshot, TeamSnapshot, build_hook_executor,
};
pub use session::{AgentSession, SessionConfig};
pub use summarizer::{
    ConversationSummary, SummarizerConfig, SummaryItem, SummaryItemKind, summarize_conversation,
};
pub use teams::{AgentWorker, TeamRunner, WorkerConfig, WorkerResult};
