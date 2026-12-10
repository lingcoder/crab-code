//! TUI REPL launcher: configuration, lifecycle, and entry point.
//!
//! Wires App, agent runtime, and terminal lifecycle together.
//!
//! Features:
//! - Full agent query loop with tool execution
//! - Permission dialog integration via `PermissionDialog` component
//! - Tool execution progress (spinner) and result display in content area
//! - Session persistence (auto-save on exit, `--resume` support)
//! - Skill `/command` input detection and resolution via `SkillRegistry`

use std::path::PathBuf;
use std::sync::Arc;

use crossterm::event::DisableBracketedPaste;
use crossterm::execute;
use crossterm::terminal::disable_raw_mode;

use crab_agents::{LlmBackend, SessionConfig};

use super::{alt_scope, init, repl};

/// Information returned when the TUI exits.
pub struct ExitInfo {
    pub session_id: String,
    pub had_conversation: bool,
}

/// Configuration for launching the TUI REPL.
pub struct TuiConfig {
    pub session_config: SessionConfig,
    pub backend: Arc<LlmBackend>,
    /// Skill directories to scan for `/command` support.
    pub skill_dirs: Vec<PathBuf>,
    /// MCP server configuration from settings (for dynamic tool registration).
    pub mcp_servers: Option<serde_json::Value>,
    /// Raw `hooks` JSON from settings, wired into the runtime's hook executor.
    pub hooks: Option<serde_json::Value>,
    /// When `true`, all hooks are skipped (`disable_all_hooks` / `--bare`).
    pub disable_hooks: bool,
    /// Enable Anthropic prompt caching (off only for providers that can't use it).
    pub cache_enabled: bool,
    /// Validation warnings from settings loading (shown as toasts after init).
    pub settings_warnings: Vec<String>,
    /// Text to seed the input box with at startup (from `--prefill`), without
    /// submitting it. `None` leaves the input empty.
    pub prefill: Option<String>,
    /// Open the resume picker once the session list is ready (bare `--resume`).
    pub open_resume_picker: bool,
    /// Disable spinner animations and shimmer effects (from
    /// `prefers_reduced_motion` in config.toml).
    pub prefers_reduced_motion: bool,
}

/// Run the interactive TUI REPL. This is the main entry point for interactive mode.
///
/// Uses a UI-first strategy: the TUI is displayed immediately in an
/// `Initializing` state while MCP, memory, session, and skill loading
/// happen in a background task. Once ready, the event loop receives
/// `InitResult` via a oneshot channel and transitions to `Idle`.
pub async fn run(config: TuiConfig) -> anyhow::Result<ExitInfo> {
    let mut prepared = init::prepare(config)?;
    let session_start = std::time::Instant::now();

    let result = repl::run_loop(
        &mut prepared.terminal,
        prepared.insert_mode,
        &mut prepared.app,
        &mut prepared.tui_rx,
        prepared.init_rx,
        &mut prepared.watch_rx,
        prepared.backend,
        prepared.event_tx,
        prepared.tagged_tx,
        prepared.perm_resp_tx,
        &prepared.session_id,
        Arc::clone(&prepared.event_broker),
        prepared.frame_requester.clone(),
    )
    .await;

    let exit_info = ExitInfo {
        session_id: prepared.app.session_id.clone(),
        had_conversation: !prepared.app.messages.is_empty(),
    };

    // Restore terminal. Leave the alt-screen if an overlay was still open,
    // then wipe the inline viewport so the input box and bottom bar don't
    // linger above the shell prompt; finalized history is already in native
    // scrollback and stays.
    let _ = alt_scope::leave(&mut prepared.terminal);
    let _ = prepared.terminal.clear();
    disable_raw_mode()?;
    execute!(prepared.terminal.backend_mut(), DisableBracketedPaste)?;
    prepared.terminal.show_cursor()?;

    if exit_info.had_conversation {
        use crate::components::status_bar::StatusBar;
        let dur = StatusBar::format_duration(session_start.elapsed());
        let in_t = prepared.app.total_input_tokens;
        let out_t = prepared.app.total_output_tokens;
        eprintln!("Session: {in_t} in · {out_t} out · {dur}");
    }

    result.map(|()| exit_info)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_config_construction() {
        let config = TuiConfig {
            session_config: SessionConfig {
                session_id: "test".into(),
                system_prompt: "You are helpful.".into(),
                model: crab_core::model::ModelId::from("test-model"),
                max_tokens: 4096,
                temperature: None,
                context_window: 200_000,
                working_dir: PathBuf::from("/tmp"),
                permission_policy: crab_core::permission::PermissionPolicy::default(),
                memory_dir: None,
                sessions_dir: None,
                resume_session_id: None,
                effort: None,
                thinking_mode: None,
                additional_dirs: Vec::new(),
                session_name: None,
                max_turns: None,
                max_budget_usd: None,
                fallback_model: None,
                bare_mode: false,
                worktree_name: None,
                fork_session: false,
                from_pr: None,
                custom_session_id: None,
                json_schema: None,
                plugin_dirs: Vec::new(),
                disable_skills: false,
                beta_headers: Vec::new(),
                ide_connect: false,
                coordinator_mode: false,
                team_mode: crab_agents::TeamMode::LeaderWorker,
                default_shell: "bash".into(),
            },
            backend: Arc::new(LlmBackend::OpenAi(crab_agents::openai::OpenAiClient::new(
                "http://localhost:0/v1",
                None,
            ))),
            skill_dirs: vec![],
            mcp_servers: None,
            hooks: None,
            disable_hooks: false,
            cache_enabled: true,
            settings_warnings: vec![],
            prefill: None,
            open_resume_picker: false,
            prefers_reduced_motion: false,
        };
        assert_eq!(config.session_config.session_id, "test");
        assert!(config.skill_dirs.is_empty());
    }
}
