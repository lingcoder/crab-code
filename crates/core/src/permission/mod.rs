//! Permission system — the gate between LLM-requested tool invocations
//! and their execution.
//!
//! ## Sub-modules
//!
//! - [`mode`]      — [`PermissionMode`] (the 6 agent-wide behaviour modes)
//! - [`policy`]    — [`PermissionPolicy`] (user-configured allow/deny lists)
//! - [`decision`]  — [`PermissionDecision`] (`Allow` / `Deny` / `AskUser`)
//! - [`filter`]    — `matches_tool_filter` + glob engine shared by policy matchers
//! - [`auto_mode`] — [`RiskLevel`] + [`AutoModeClassifier`]
//! - [`path_validator`] — filesystem-path allow/deny
//! - [`rule_parser`] — the textual rule grammar

pub mod auto_mode;
pub mod decision;
pub mod filter;
pub mod mode;
pub mod path_validator;
pub mod policy;
pub mod rule_parser;
pub mod stored;
pub mod tool_filter;

pub use auto_mode::{AutoModeClassifier, RiskLevel};
pub use decision::PermissionDecision;
pub use filter::{glob_match, matches_tool_filter};
pub use mode::PermissionMode;
pub use path_validator::{PathError, PathPermission, PathValidator};
pub use policy::PermissionPolicy;
pub use rule_parser::{
    BashPattern, ParseError, PermissionRule, RuleContent, matches_rule, parse_bash_pattern,
    parse_rule,
};
pub use stored::{
    AuditEntry, AuditSource, PermissionRuleSet, PermissionStore, RuleScope, RuleVerdict,
    StoredPermissionRule, load_permission_store, now_iso8601, save_permission_store,
};
