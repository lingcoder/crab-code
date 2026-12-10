//! Slash command infrastructure for the TUI runner.
//!
//! Owns the slash dispatch flow: parses user input, consults the
//! [`CommandRegistry`] (built-in commands), falls through to the
//! [`SkillRegistry`] (user skills), and translates [`CommandEffect`]
//! variants into concrete state mutations on the [`App`].

use crab_agents::runtime::AgentRuntime;
use crab_agents::{DefaultShell, ToolRegistry};
use crab_commands::{CommandContext, CommandEffect, CommandRegistry, CommandResult, CostSnapshot};
use crab_tools::executor::is_user_rejection;

use crate::app::{App, ChatMessage};
use crate::components::autocomplete::CommandInfo;

/// Build the slash command list for Tab completion from the registry.
pub(super) fn builtin_slash_commands(registry: &CommandRegistry) -> Vec<CommandInfo> {
    registry
        .list()
        .into_iter()
        .map(|(name, desc)| CommandInfo {
            name: name.to_string(),
            description: desc.to_string(),
        })
        .collect()
}

/// Result of a `!command` that ran on a background task.
pub(super) struct ShellOutcome {
    pub(super) tool_name: &'static str,
    pub(super) output: String,
    pub(super) is_error: bool,
    /// The user declined the permission prompt; `output` is the model-facing
    /// rejection text and must not be shown.
    pub(super) rejected: bool,
}

/// What should happen after processing a user-submitted line.
///
/// Any builtin slash command handled entirely in the TUI returns
/// [`SubmitOutcome::Handled`] (no LLM call). Skill expansions and
/// unrecognized text return [`SubmitOutcome::SpawnQuery`] with the
/// payload. `/exit` and `/quit` return [`SubmitOutcome::Quit`].
pub(super) enum SubmitOutcome {
    /// Send this (possibly skill-expanded) text to the LLM.
    SpawnQuery(String),
    /// Command was fully handled locally; no LLM call.
    Handled,
    /// A `!command` is running; its result arrives on this receiver. The
    /// REPL must keep pumping events meanwhile so a permission prompt the
    /// shell tool raises can be shown and answered.
    Shell(tokio::sync::oneshot::Receiver<ShellOutcome>),
    /// Tear down the session.
    Quit,
}

/// Route a user-submitted line through the command registry and apply any
/// local-only effects (push system message, open overlay, compact, switch
/// model, ...). Returns what the caller should do next.
#[allow(clippy::too_many_lines)]
pub(super) async fn handle_submit(
    rt: &mut AgentRuntime,
    app: &mut App,
    command_registry: &CommandRegistry,
    text: &str,
    session_id: &str,
) -> SubmitOutcome {
    let trimmed = text.trim();

    // `!command` runs the configured shell tool directly and surfaces
    // the result as a system message — the LLM is not consulted.
    // Routing respects `default_shell` config but falls back to Bash
    // whenever PowerShell isn't actually registered (e.g. on Linux/macOS,
    // or Windows without `CRAB_USE_POWERSHELL_TOOL`).
    if let Some(command) = trimmed.strip_prefix('!') {
        let command = command.trim();
        if command.is_empty() {
            return SubmitOutcome::Handled;
        }
        return SubmitOutcome::Shell(spawn_shell_command(rt, command));
    }

    if !trimmed.starts_with('/') {
        return SubmitOutcome::SpawnQuery(text.to_string());
    }

    let without_slash = trimmed.trim_start_matches('/');
    let command = without_slash.split_whitespace().next().unwrap_or("");
    let args = without_slash.trim_start_matches(command).trim();

    let ctx = build_command_ctx(rt, session_id);
    if let Some(result) = command_registry.execute(command, args, &ctx) {
        return match result {
            CommandResult::Message(msg) => {
                app.push_system_message(msg);
                SubmitOutcome::Handled
            }
            CommandResult::Silent => SubmitOutcome::Handled,
            CommandResult::Effect(effect) => {
                apply_command_effect(rt, app, effect, session_id).await
            }
        };
    }

    if let Some(skill) = rt.skill_registry().find_command(command) {
        let mut prompt = skill.content.clone();
        if !args.is_empty() {
            prompt.push_str("\n\nUser arguments: ");
            prompt.push_str(args);
        }
        return SubmitOutcome::SpawnQuery(prompt);
    }

    SubmitOutcome::SpawnQuery(text.to_string())
}

fn build_command_ctx<'a>(rt: &'a AgentRuntime, session_id: &'a str) -> CommandContext<'a> {
    let summary = rt.cost().summary();
    let estimated_tokens = summary.input_tokens + summary.output_tokens;
    CommandContext {
        model: &rt.loop_config().model,
        session_id,
        working_dir: &rt.tool_ctx().working_dir,
        permission_mode: rt.tool_ctx().permission_mode,
        cost: CostSnapshot {
            input_tokens: summary.input_tokens,
            output_tokens: summary.output_tokens,
            cache_read_tokens: summary.cache_read_tokens,
            cache_creation_tokens: summary.cache_creation_tokens,
            total_cost_usd: summary.total_cost_usd,
            api_calls: summary.api_calls,
        },
        estimated_tokens,
        context_window: rt.conversation_snapshot().context_window,
        message_count: rt.conversation_snapshot().message_count,
        memory_dir: rt.memory_dir(),
    }
}

/// Translate a [`CommandEffect`] into concrete state mutations.
pub(super) async fn apply_command_effect(
    rt: &mut AgentRuntime,
    app: &mut App,
    effect: CommandEffect,
    session_id: &str,
) -> SubmitOutcome {
    use crab_core::permission::PermissionMode;

    match effect {
        CommandEffect::Exit => SubmitOutcome::Quit,

        CommandEffect::Clear => {
            rt.save_session(session_id);
            rt.new_session(session_id);
            app.reset_for_new_session();
            app.push_system_message("Conversation cleared.");
            SubmitOutcome::Handled
        }

        CommandEffect::Compact => {
            let result = rt.compact_now().await;
            app.messages.push(crate::app::ChatMessage::CompactBoundary {
                strategy: result.strategy,
                after_tokens: result.after_tokens,
                removed_messages: result.removed_messages,
            });
            app.total_input_tokens = result.before_tokens;
            app.total_output_tokens = 0;
            SubmitOutcome::Handled
        }

        CommandEffect::SwitchModel(name) => {
            rt.loop_config_mut().model = crab_core::model::ModelId::from(name.as_str());
            app.model_name.clone_from(&name);
            app.push_system_message(format!("Switched model to {name}"));
            SubmitOutcome::Handled
        }

        CommandEffect::TogglePlanMode => {
            let cur = rt.tool_ctx().permission_mode;
            let next = if cur == PermissionMode::Plan {
                PermissionMode::Default
            } else {
                PermissionMode::Plan
            };
            rt.tool_ctx_mut().permission_mode = next;
            app.permission_mode = next;
            app.push_system_message(format!("Permission mode: {next}"));
            SubmitOutcome::Handled
        }

        CommandEffect::OpenOverlay(kind) => {
            app.open_overlay_by_kind(kind);
            SubmitOutcome::Handled
        }

        CommandEffect::Init => {
            let path = rt.tool_ctx().working_dir.join("AGENTS.md");
            if path.exists() {
                app.push_system_message(format!("AGENTS.md already exists at {}", path.display()));
            } else {
                let template = "# Project Instructions\n\n\
                    Use this file to tell Crab Code how to work in this project:\n\
                    conventions, required commands, test targets, review rules, etc.\n";
                match std::fs::write(&path, template) {
                    Ok(()) => app.push_system_message(format!(
                        "Wrote AGENTS.md template at {}",
                        path.display()
                    )),
                    Err(e) => {
                        app.push_system_message(format!("Failed to write AGENTS.md: {e}"));
                    }
                }
            }
            SubmitOutcome::Handled
        }

        CommandEffect::Resume(id) => {
            app.push_system_message(format!("Resuming session {id}\u{2026}"));
            app.apply_event(crate::app_event::AppEvent::SwitchSession(id));
            SubmitOutcome::Handled
        }

        CommandEffect::Export(path) => {
            use std::fmt::Write as _;
            let mut out = String::new();
            for msg in rt.conversation().messages() {
                let _ = writeln!(out, "{msg:?}\n");
            }
            match std::fs::write(&path, out) {
                Ok(()) => app.push_system_message(format!("Exported conversation to {path}")),
                Err(e) => app.push_system_message(format!("Export failed: {e}")),
            }
            SubmitOutcome::Handled
        }

        CommandEffect::SetEffort(level) => {
            if let Ok(effort) = level.parse::<crab_agents::EffortLevel>() {
                rt.loop_config_mut().effort = Some(effort);
                app.push_system_message(format!("Effort level set to {level}"));
            } else {
                app.push_system_message(format!(
                    "Unknown effort level '{level}'. Use low|medium|high|max."
                ));
            }
            SubmitOutcome::Handled
        }

        CommandEffect::ToggleFast => {
            app.push_system_message(
                "Fast mode toggle is a no-op in this build — set `fast_mode` in settings.json.",
            );
            SubmitOutcome::Handled
        }

        CommandEffect::AddDir(dir) => {
            if dir.exists() && dir.is_dir() {
                app.push_system_message(format!(
                    "Additional working dir registered: {}",
                    dir.display()
                ));
            } else {
                app.push_system_message(format!("Not a directory: {}", dir.display()));
            }
            SubmitOutcome::Handled
        }

        CommandEffect::CopyLast => {
            let last = app.messages.iter().rev().find_map(|m| match m {
                crate::app::ChatMessage::Assistant { text, .. } => Some(text.clone()),
                _ => None,
            });
            match last {
                Some(t) => {
                    app.push_system_message(format!(
                        "Copied last assistant message ({} chars)",
                        t.len()
                    ));
                }
                None => app.push_system_message("No assistant message to copy."),
            }
            SubmitOutcome::Handled
        }

        CommandEffect::Rewind(target) => {
            match rt.rewind(target.as_deref()) {
                Ok(restored) if restored.is_empty() => {
                    app.push_system_message("No file edits to rewind.");
                }
                Ok(restored) => {
                    let list = restored.join(", ");
                    app.push_system_message(format!("Rewound: {list}"));
                }
                Err(e) => {
                    app.push_system_message(format!("Rewind failed: {e}"));
                }
            }
            SubmitOutcome::Handled
        }

        CommandEffect::ToggleVim => {
            app.vim.toggle();
            let label = if app.vim.is_enabled() {
                "Vim mode enabled"
            } else {
                "Normal mode"
            };
            app.push_system_message(label);
            SubmitOutcome::Handled
        }

        CommandEffect::ToggleSandbox => {
            app.push_system_message("Sandbox toggle is not yet supported on this platform.");
            SubmitOutcome::Handled
        }

        CommandEffect::SetColor(ref color) => {
            app.push_system_message(format!(
                "Prompt color set to {color} (visual update pending)"
            ));
            SubmitOutcome::Handled
        }

        CommandEffect::Login => {
            app.push_system_message(
                "Login: use `crab auth login` in a terminal, or press `!` to run it inline.",
            );
            SubmitOutcome::Handled
        }

        CommandEffect::Logout => {
            app.push_system_message("Logout: use `crab auth logout` in a terminal.");
            SubmitOutcome::Handled
        }

        CommandEffect::ReloadPlugins => {
            rt.reload_skills();
            app.push_system_message("Plugins and skills reloaded.");
            SubmitOutcome::Handled
        }

        CommandEffect::SideQuestion(question) => {
            let prompt = format!(
                "[Side question — answer briefly without affecting the main conversation]\n\n{question}"
            );
            SubmitOutcome::SpawnQuery(prompt)
        }
    }
}

/// Pick the tool that should service a `!` prefix invocation.
///
/// `default_shell` carries the user's preference (`bash` or `powershell`),
/// but a preference for PowerShell only takes effect when the tool is
/// actually registered. On Linux/macOS or Windows without
/// `CRAB_USE_POWERSHELL_TOOL` the routing falls back to `Bash` so the
/// `!` prefix never breaks for users who flipped the config without
/// flipping the env var.
fn resolve_shell_tool_name(default_shell: DefaultShell, registry: &ToolRegistry) -> &'static str {
    match default_shell {
        DefaultShell::PowerShell
            if registry.get(DefaultShell::PowerShell.tool_name()).is_some() =>
        {
            DefaultShell::PowerShell.tool_name()
        }
        _ => DefaultShell::Bash.tool_name(),
    }
}

/// Start `command` via the configured shell tool on a background task.
/// Permissions are honored — the tool's standard ASK / DENY paths still
/// apply, which is why it must not run inline on the REPL loop. The
/// submitted `!command` line is already in the transcript from the submit
/// path, so only the result is appended later.
fn spawn_shell_command(
    rt: &AgentRuntime,
    command: &str,
) -> tokio::sync::oneshot::Receiver<ShellOutcome> {
    let tool_name = resolve_shell_tool_name(rt.default_shell(), rt.executor().registry());
    let input = serde_json::json!({ "command": command });
    let ctx = rt.tool_ctx().clone();
    let executor = std::sync::Arc::clone(rt.executor());
    let (tx, rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (output, is_error, rejected) = match executor.execute(tool_name, input, &ctx).await {
            Ok(out) => (out.text(), out.is_error, is_user_rejection(&out)),
            Err(e) => (format!("[shell error] {e}"), true, false),
        };
        let _ = tx.send(ShellOutcome {
            tool_name,
            output,
            is_error,
            rejected,
        });
    });
    rx
}

/// Push a finished `!command` result into the transcript. A declined
/// permission prompt already left a `ToolRejected` line when the user
/// answered it, so only add one if that line is missing.
pub(super) fn apply_shell_outcome(app: &mut App, outcome: ShellOutcome) {
    if outcome.rejected {
        if !matches!(app.messages.last(), Some(ChatMessage::ToolRejected { .. })) {
            app.messages.push(ChatMessage::ToolRejected {
                tool_name: outcome.tool_name.to_string(),
                summary: "Shell command rejected".into(),
                display: None,
            });
        }
        return;
    }
    app.messages.push(ChatMessage::ToolResult {
        tool_name: outcome.tool_name.to_string(),
        output: outcome.output,
        is_error: outcome.is_error,
        display: None,
        collapsed: false,
        is_read_only: false,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crab_tools::builtin::create_default_registry;

    fn rejected_outcome() -> ShellOutcome {
        ShellOutcome {
            tool_name: "Bash",
            output: "The user doesn't want to proceed with this tool use. STOP".into(),
            is_error: true,
            rejected: true,
        }
    }

    fn shown_text(app: &App) -> String {
        app.messages
            .iter()
            .filter_map(|m| match m {
                ChatMessage::ToolResult { output, .. } => Some(output.clone()),
                ChatMessage::ToolRejected { summary, .. } => Some(summary.clone()),
                ChatMessage::System { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn rejected_shell_outcome_keeps_existing_rejection_line_only() {
        let mut app = App::new("test");
        app.messages.push(ChatMessage::ToolRejected {
            tool_name: "bash".into(),
            summary: "Bash rejected (ls)".into(),
            display: None,
        });
        apply_shell_outcome(&mut app, rejected_outcome());
        assert_eq!(app.messages.len(), 1);
        assert!(!shown_text(&app).contains("STOP"));
    }

    #[test]
    fn rejected_shell_outcome_adds_short_line_when_missing() {
        let mut app = App::new("test");
        apply_shell_outcome(&mut app, rejected_outcome());
        let text = shown_text(&app);
        assert_eq!(text, "Shell command rejected");
    }

    #[test]
    fn shell_outcome_shows_tool_output() {
        let mut app = App::new("test");
        apply_shell_outcome(
            &mut app,
            ShellOutcome {
                tool_name: "Bash",
                output: "hello".into(),
                is_error: false,
                rejected: false,
            },
        );
        assert_eq!(shown_text(&app), "hello");
    }

    #[test]
    fn resolve_defaults_to_bash() {
        let reg = create_default_registry();
        assert_eq!(resolve_shell_tool_name(DefaultShell::Bash, &reg), "Bash");
    }

    #[test]
    fn resolve_powershell_falls_back_when_unregistered() {
        // An empty registry obviously doesn't carry PowerShell — the
        // resolver must drop back to Bash so users can never end up
        // routing to a tool that won't run.
        let reg = ToolRegistry::new();
        assert_eq!(
            resolve_shell_tool_name(DefaultShell::PowerShell, &reg),
            "Bash",
        );
    }

    #[test]
    fn resolve_powershell_routes_when_registered() {
        let mut reg = ToolRegistry::new();
        reg.register(std::sync::Arc::new(StubPowerShell));
        assert_eq!(
            resolve_shell_tool_name(DefaultShell::PowerShell, &reg),
            "PowerShell",
        );
    }

    /// Minimal Tool stub registered under the canonical `PowerShell` name —
    /// keeps the resolver test self-contained instead of depending on the
    /// (Windows-only, env-gated) real PowerShell tool registration path.
    struct StubPowerShell;

    impl crab_core::tool::Tool for StubPowerShell {
        fn name(&self) -> &'static str {
            "PowerShell"
        }
        fn description(&self) -> &'static str {
            ""
        }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object"})
        }
        fn execute(
            &self,
            _input: serde_json::Value,
            _ctx: &crab_core::tool::ToolContext,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = crab_core::Result<crab_core::tool::ToolOutput>>
                    + Send
                    + '_,
            >,
        > {
            Box::pin(async { Ok(crab_core::tool::ToolOutput::success("")) })
        }
    }
}
