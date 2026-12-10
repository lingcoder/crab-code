//! Lifecycle hook system for Crab Code.
//!
//! Hooks are user-defined interceptors that fire at specific
//! lifecycle points (pre/post tool use, session start/end, prompt submit, etc.).
//! They can allow, deny, modify, or retry operations.

pub mod executor;

pub use crab_core::hook::HookTrigger;
pub use executor::{
    DEFAULT_HOOK_TIMEOUT_SECS, HookAction, HookContext, HookDef, HookExecutor, HookResult,
};
