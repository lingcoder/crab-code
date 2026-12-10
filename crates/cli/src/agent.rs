use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::Value;
use tokio::sync::mpsc;

use crab_agents::{AgentRuntime, BootstrapOptions, Frontend, PermissionWiring, SessionAssembly};
use crab_tools::executor::{PermissionHandler, PermissionResult};

use crate::args::{Cli, OutputFormat};
#[cfg(feature = "tui")]
use crate::commands;
#[cfg(feature = "tui")]
use crate::output::print_exit_info;
use crate::output::{print_banner, print_events};

/// How to launch when no positional prompt and no `-p` were given.
///
/// The interactive TUI may only run when both stdout and stdin are real
/// terminals. A piped stdout/stdin forces the headless path, matching how
/// other agentic CLIs behave when their output is captured or their input
/// is fed from a pipe.
#[derive(Debug, PartialEq, Eq)]
enum LaunchMode {
    /// Both stdout and stdin are terminals -- start the interactive TUI.
    Interactive,
    /// stdin is piped -- read it as the headless prompt.
    HeadlessFromStdin,
    /// stdout is not a terminal but stdin is -- there is no prompt source.
    NoPromptSource,
}

fn launch_mode(stdout_is_tty: bool, stdin_is_tty: bool) -> LaunchMode {
    if stdout_is_tty && stdin_is_tty {
        LaunchMode::Interactive
    } else if !stdin_is_tty {
        LaunchMode::HeadlessFromStdin
    } else {
        LaunchMode::NoPromptSource
    }
}

pub async fn run(cli: &Cli, resume_session_id: Option<String>) -> anyhow::Result<()> {
    let debug_filter = crab_utils::debug::resolve_debug_filter(cli.debug.as_deref());
    crab_utils::debug::init_debug(&crab_utils::debug::DebugConfig {
        enabled: debug_filter.is_some() || cli.verbose,
        filter: debug_filter,
        file: cli.debug_file.clone(),
    });

    let Some(prompt) = headless_prompt(cli)? else {
        #[cfg(feature = "tui")]
        return run_interactive(cli, resume_session_id).await;
        #[cfg(not(feature = "tui"))]
        anyhow::bail!(
            "Interactive mode needs a build with the `tui` feature. \
             Pass a prompt or pipe input, e.g. `crab -p \"...\"` or `echo ... | crab`."
        );
    };
    let options = bootstrap_options(cli, Frontend::Print, resume_session_id)?;
    let assembly = crab_agents::assemble(&options)?;
    run_print(&assembly, &prompt, cli.effective_output_format()).await
}

/// The headless prompt, or `None` when the interactive TUI should start.
///
/// A positional prompt or `-p` always runs headless; otherwise TTY status
/// decides (see [`launch_mode`]).
fn headless_prompt(cli: &Cli) -> anyhow::Result<Option<String>> {
    if let Some(prompt) = &cli.prompt {
        return Ok(Some(prompt.clone()));
    }
    let read_stdin = || -> anyhow::Result<Option<String>> {
        use std::io::Read;
        let mut buf = String::new();
        std::io::stdin().read_to_string(&mut buf)?;
        Ok(Some(buf))
    };
    if cli.print {
        return read_stdin();
    }
    match launch_mode(
        std::io::stdout().is_terminal(),
        std::io::stdin().is_terminal(),
    ) {
        LaunchMode::Interactive => Ok(None),
        LaunchMode::HeadlessFromStdin => read_stdin(),
        LaunchMode::NoPromptSource => anyhow::bail!(
            "No prompt provided and stdout is not a terminal. \
             Pass a prompt or pipe input, e.g. `crab -p \"...\"` or `echo ... | crab`."
        ),
    }
}

/// Map parsed CLI flags onto the shared session bootstrap options.
pub fn bootstrap_options(
    cli: &Cli,
    frontend: Frontend,
    resume: Option<String>,
) -> anyhow::Result<BootstrapOptions> {
    let working_dir = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    Ok(BootstrapOptions {
        config_dir: cli.config_dir.clone(),
        config_file: cli.config.clone(),
        config_overrides: cli.config_override.clone(),
        setting_sources: cli.setting_sources.clone(),
        provider: cli.provider.clone(),
        model: cli.model.clone(),
        max_tokens: cli.max_tokens,
        permission_mode: cli.permission_mode.clone(),
        dangerously_skip_permissions: cli.dangerously_skip_permissions,
        auto_approve: cli.auto,
        trust_project: cli.trust_project,
        allowed_tools: cli.allowed_tools.clone(),
        disallowed_tools: cli.disallowed_tools.clone(),
        tools: cli.tools.clone(),
        system_prompt: text_or_file(
            cli.system_prompt_override.as_deref(),
            cli.system_prompt_file.as_deref(),
            "--system-prompt-file",
        )?,
        append_system_prompt: text_or_file(
            cli.append_system_prompt.as_deref(),
            cli.append_system_prompt_file.as_deref(),
            "--append-system-prompt-file",
        )?,
        plugin_dirs: cli.plugin_dir.clone(),
        mcp_config: cli.mcp_config.clone(),
        strict_mcp_config: cli.strict_mcp_config,
        bare: cli.bare,
        disable_skills: cli.disable_slash_commands,
        no_session_persistence: cli.no_session_persistence,
        resume,
        continue_latest: cli.continue_session,
        session_id: cli.session_id.clone(),
        fork_session: cli.fork_session,
        session_name: cli.name.clone(),
        effort: cli.effort.clone(),
        thinking: cli.thinking.clone(),
        additional_dirs: cli.add_dir.clone(),
        max_turns: cli.max_turns,
        max_budget_usd: cli.max_budget_usd,
        fallback_model: cli.fallback_model.clone(),
        worktree: cli.worktree.clone(),
        from_pr: cli.from_pr.clone(),
        json_schema: cli.json_schema.clone(),
        betas: cli.betas.clone(),
        ..BootstrapOptions::new(frontend, working_dir)
    })
}

/// Inline text wins over the file flag; the file is read when only it is set.
fn text_or_file(
    text: Option<&str>,
    file: Option<&Path>,
    flag: &str,
) -> anyhow::Result<Option<String>> {
    if let Some(text) = text {
        return Ok(Some(text.to_string()));
    }
    file.map(|path| {
        std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("failed to read {flag} '{}': {e}", path.display()))
    })
    .transpose()
}

#[cfg(feature = "tui")]
async fn run_interactive(cli: &Cli, resume_session_id: Option<String>) -> anyhow::Result<()> {
    let options = bootstrap_options(cli, Frontend::Interactive, resume_session_id)?;
    let assembly = crab_agents::assemble(&options)?;
    let mut settings_warnings = assembly.settings_warnings.clone();
    if let Some(latest) = commands::update::startup_version_check() {
        settings_warnings.push(format!(
            "Update available: v{latest} -- run `crab update` to install"
        ));
    }
    let exit_info = crab_tui::run(crab_tui::TuiConfig {
        assembly,
        settings_warnings,
        prefill: cli.prefill.clone(),
    })
    .await?;
    print_exit_info(&exit_info);
    Ok(())
}

/// Run a single prompt on a fresh session runtime, print the result, and exit.
async fn run_print(
    assembly: &SessionAssembly,
    prompt: &str,
    output_format: OutputFormat,
) -> anyhow::Result<()> {
    print_banner(
        env!("CARGO_PKG_VERSION"),
        &assembly.provider,
        assembly.session_config.model.as_str(),
        &assembly.session_config.permission_policy.mode,
    );
    let permission = PermissionWiring::Handler(Arc::new(CliPermissionHandler {
        interactive: std::io::stdin().is_terminal(),
    }));
    let (mut runtime, meta) = AgentRuntime::init(assembly.runtime_config(permission)).await;
    for name in &meta.mcp_failures {
        eprintln!("Warning: MCP server '{name}' failed to connect");
    }
    let prompt = match runtime.expand_skill_command(prompt) {
        Some((skill, expanded)) => {
            eprintln!("[skill] Activated: {} -- {}", skill.name, skill.description);
            expanded
        }
        None => prompt.to_string(),
    };

    let (event_tx, event_rx) = mpsc::channel(256);
    let printer = tokio::spawn(print_events(event_rx, output_format, meta.tool_registry));
    let cancel = runtime.cancellation_token().clone();
    let result = runtime.run_turn(&prompt, event_tx, cancel).await;
    runtime.shutdown_teams().await;
    // Teammate runners hold event senders; dropping the runtime closes the
    // channel so the printer drains and finishes.
    drop(runtime);
    let _ = printer.await;

    result.map_err(Into::into)
}

/// Interactive permission prompt handler for the CLI.
///
/// `interactive` is `true` only when stdin is a real terminal. In
/// non-interactive (headless / piped) runs there is nobody to answer the
/// prompt, so the handler denies with actionable feedback instead of
/// silently reading EOF and pretending the user said "no".
struct CliPermissionHandler {
    interactive: bool,
}

/// Format a CLI permission prompt line, picking the best representation
/// for well-known tools so the user sees the actual command/path instead
/// of a generic summary.
fn format_cli_permission(tool_name: &str, prompt: &str, tool_input: &Value) -> String {
    let lower = tool_name.to_lowercase();
    match lower.as_str() {
        "bash" => {
            let command = tool_input
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or(prompt);
            let description = tool_input
                .get("description")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty());
            match description {
                Some(desc) => format!("[permission] Bash: {command}\n  ({desc})"),
                None => format!("[permission] Bash: {command}"),
            }
        }
        "edit" => {
            let path = tool_input
                .get("file_path")
                .and_then(|v| v.as_str())
                .unwrap_or(prompt);
            format!("[permission] Edit: {path}")
        }
        "write" => {
            let path = tool_input
                .get("file_path")
                .and_then(|v| v.as_str())
                .unwrap_or(prompt);
            format!("[permission] Write: {path}")
        }
        _ => format!("[permission] {prompt} ({tool_name})"),
    }
}

impl PermissionHandler for CliPermissionHandler {
    fn ask_permission(
        &self,
        tool_name: &str,
        prompt: &str,
        tool_input: &Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = PermissionResult> + Send + '_>> {
        if !self.interactive {
            // Headless: no terminal to prompt on. Deny with guidance the
            // model can act on, rather than reading EOF and looking like a
            // manual rejection (which sends the model into confused retries).
            let line = format_cli_permission(tool_name, prompt, tool_input);
            return Box::pin(async move {
                eprintln!("{line} — denied (non-interactive)");
                PermissionResult {
                    allowed: false,
                    feedback: Some(
                        "Permission required but no terminal is available in non-interactive \
                         mode. Re-run with `--permission-mode acceptEdits` (auto-approve file \
                         edits), `--auto` (heuristic auto-approve), or \
                         `--dangerously-skip-permissions`."
                            .to_string(),
                    ),
                }
            });
        }
        let line = format_cli_permission(tool_name, prompt, tool_input);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                use std::io::{BufRead, Write};
                eprint!("{line} [y/N] ");
                let _ = std::io::stderr().flush();
                let mut line = String::new();
                let n = std::io::stdin().lock().read_line(&mut line).unwrap_or(0);
                if n == 0 {
                    // EOF (stdin closed): treat as deny, not a blank "no".
                    return PermissionResult::deny();
                }
                let answer = line.trim().to_lowercase();
                let allowed = answer == "y" || answer == "yes";
                PermissionResult {
                    allowed,
                    feedback: None,
                }
            })
            .await
            .unwrap_or_else(|_| PermissionResult::deny())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn launch_mode_interactive_only_when_both_tty() {
        assert_eq!(launch_mode(true, true), LaunchMode::Interactive);
    }

    #[test]
    fn launch_mode_piped_stdout_has_no_prompt_source() {
        // `crab | cat`: stdout captured, keyboard still attached to stdin.
        assert_eq!(launch_mode(false, true), LaunchMode::NoPromptSource);
    }

    #[test]
    fn launch_mode_piped_stdin_reads_stdin() {
        // `echo hi | crab`: stdin is the prompt source.
        assert_eq!(launch_mode(true, false), LaunchMode::HeadlessFromStdin);
        // Both piped (e.g. in a script) also reads stdin.
        assert_eq!(launch_mode(false, false), LaunchMode::HeadlessFromStdin);
    }

    #[test]
    fn text_or_file_prefers_inline_text() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("prompt.txt");
        std::fs::write(&file, "File-based prompt.").unwrap();

        assert_eq!(
            text_or_file(Some("inline"), Some(&file), "--flag").unwrap(),
            Some("inline".to_string())
        );
        assert_eq!(
            text_or_file(None, Some(&file), "--flag").unwrap(),
            Some("File-based prompt.".to_string())
        );
        assert_eq!(text_or_file(None, None, "--flag").unwrap(), None);
    }

    #[test]
    fn text_or_file_reports_missing_file() {
        let err = text_or_file(None, Some(Path::new("/nonexistent/prompt.txt")), "--flag")
            .unwrap_err()
            .to_string();
        assert!(err.contains("--flag"), "{err}");
    }

    #[test]
    fn bootstrap_options_carry_session_flags() {
        let cli = Cli::try_parse_from([
            "crab",
            "--model",
            "opus",
            "--max-tokens",
            "1024",
            "--max-budget-usd",
            "2.5",
            "--system-prompt",
            "Base.",
            "--disable-slash-commands",
            "hello",
        ])
        .unwrap();
        let opts = bootstrap_options(&cli, Frontend::Print, Some("abc".into())).unwrap();
        assert_eq!(opts.frontend, Frontend::Print);
        assert_eq!(opts.model.as_deref(), Some("opus"));
        assert_eq!(opts.max_tokens, Some(1024));
        assert_eq!(opts.max_budget_usd, Some(2.5));
        assert_eq!(opts.system_prompt.as_deref(), Some("Base."));
        assert!(opts.disable_skills);
        assert_eq!(opts.resume.as_deref(), Some("abc"));
        assert!(opts.provider.is_none());
    }
}
