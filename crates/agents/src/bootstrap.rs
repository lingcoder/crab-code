//! Session assembly shared by every front end (TUI, print mode, ACP).
//!
//! [`assemble`] resolves settings, merges plugin / `.mcp.json` / `--mcp-config`
//! contributions, picks the provider and model, builds the LLM backend and
//! system prompt, and produces the [`SessionConfig`] a runtime starts from.
//! [`SessionAssembly::runtime_config`] then turns it into the
//! [`RuntimeInitConfig`] that [`crate::AgentRuntime::init`] consumes, where MCP
//! servers are connected and the skill registry is built.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use crab_api::LlmBackend;
use crab_config::Config;
use crab_core::model::ModelId;
use crab_core::permission::PermissionPolicy;

use crate::SessionConfig;
use crate::runtime::{PermissionWiring, RuntimeInitConfig};

/// Context window assumed for every model. No setting overrides it yet.
pub const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;

/// Per-request output cap when neither `--max-tokens` nor `max_tokens` is set.
pub const DEFAULT_MAX_TOKENS: u32 = 4096;

/// Which front end the session is assembled for. Decides the options that
/// only apply to some front ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frontend {
    /// The interactive TUI.
    Interactive,
    /// Single-shot print mode (`-p`, positional prompt, or piped stdin).
    Print,
    /// Agent Client Protocol server over stdio (`--acp`).
    Acp,
}

/// Front-end inputs to [`assemble`]. Start from [`BootstrapOptions::new`] and
/// set the fields the front end has values for.
#[derive(Debug, Clone)]
pub struct BootstrapOptions {
    pub frontend: Frontend,
    pub working_dir: PathBuf,
    pub config_dir: Option<PathBuf>,
    pub config_file: Option<PathBuf>,
    /// `-c key=value` overrides.
    pub config_overrides: Vec<String>,
    /// Comma-separated setting layers to load (`--setting-sources`).
    pub setting_sources: Option<String>,
    pub provider: Option<String>,
    /// Model id or alias (`sonnet`, `opus`, `haiku`).
    pub model: Option<String>,
    pub max_tokens: Option<u32>,
    pub permission_mode: Option<String>,
    pub dangerously_skip_permissions: bool,
    pub auto_approve: bool,
    pub trust_project: bool,
    pub allowed_tools: Vec<String>,
    pub disallowed_tools: Vec<String>,
    pub tools: Option<String>,
    /// Replaces the default system prompt entirely.
    pub system_prompt: Option<String>,
    /// Appended to the (default or replaced) system prompt.
    pub append_system_prompt: Option<String>,
    pub plugin_dirs: Vec<PathBuf>,
    pub mcp_config: Vec<PathBuf>,
    /// Use only `mcp_config` servers, ignoring settings and plugins.
    pub strict_mcp_config: bool,
    pub bare: bool,
    pub disable_skills: bool,
    pub no_session_persistence: bool,
    /// Session id to resume; `Some("")` opens the resume picker.
    pub resume: Option<String>,
    /// Resume the latest session for this working directory.
    pub continue_latest: bool,
    pub session_id: Option<String>,
    pub fork_session: bool,
    pub session_name: Option<String>,
    pub effort: Option<String>,
    pub thinking: Option<String>,
    pub additional_dirs: Vec<PathBuf>,
    pub max_turns: Option<u32>,
    /// Session spend cap. Applied to print mode and ACP only.
    pub max_budget_usd: Option<f64>,
    pub fallback_model: Option<String>,
    pub worktree: Option<String>,
    pub from_pr: Option<String>,
    /// JSON Schema for structured output. Applied to print mode only.
    pub json_schema: Option<String>,
    pub betas: Vec<String>,
}

impl BootstrapOptions {
    #[must_use]
    pub fn new(frontend: Frontend, working_dir: PathBuf) -> Self {
        Self {
            frontend,
            working_dir,
            config_dir: None,
            config_file: None,
            config_overrides: Vec::new(),
            setting_sources: None,
            provider: None,
            model: None,
            max_tokens: None,
            permission_mode: None,
            dangerously_skip_permissions: false,
            auto_approve: false,
            trust_project: false,
            allowed_tools: Vec::new(),
            disallowed_tools: Vec::new(),
            tools: None,
            system_prompt: None,
            append_system_prompt: None,
            plugin_dirs: Vec::new(),
            mcp_config: Vec::new(),
            strict_mcp_config: false,
            bare: false,
            disable_skills: false,
            no_session_persistence: false,
            resume: None,
            continue_latest: false,
            session_id: None,
            fork_session: false,
            session_name: None,
            effort: None,
            thinking: None,
            additional_dirs: Vec::new(),
            max_turns: None,
            max_budget_usd: None,
            fallback_model: None,
            worktree: None,
            from_pr: None,
            json_schema: None,
            betas: Vec::new(),
        }
    }
}

/// Everything a front end needs to start a session runtime.
pub struct SessionAssembly {
    /// Effective settings: plugin, `.mcp.json` and `--mcp-config`
    /// contributions merged in; provider and model resolved.
    pub settings: Config,
    pub provider: String,
    pub backend: Arc<LlmBackend>,
    pub session_config: SessionConfig,
    /// Skill directories to scan, including plugin-provided ones.
    pub skill_dirs: Vec<PathBuf>,
    /// Settings-file validation warnings, for display.
    pub settings_warnings: Vec<String>,
    /// A bare `--resume` asked for the resume picker.
    pub open_resume_picker: bool,
}

impl SessionAssembly {
    /// Build the [`crate::AgentRuntime::init`] input for this session.
    #[must_use]
    pub fn runtime_config(&self, permission: PermissionWiring) -> RuntimeInitConfig {
        RuntimeInitConfig {
            session_config: self.session_config.clone(),
            backend: Arc::clone(&self.backend),
            mcp_servers: self.settings.mcp_servers.clone(),
            skill_dirs: self.skill_dirs.clone(),
            permission,
            hooks: self.settings.hooks.clone(),
            disable_hooks: self.session_config.bare_mode
                || self.settings.disable_all_hooks.unwrap_or(false),
            cache_enabled: true,
        }
    }
}

/// Resolve settings and assemble a session for `opts.frontend`.
///
/// # Errors
///
/// Fails when settings cannot be resolved, an `--mcp-config` file cannot be
/// loaded, or `effort` / `thinking` / `permission_mode` hold invalid values.
pub fn assemble(opts: &BootstrapOptions) -> crab_core::Result<SessionAssembly> {
    let working_dir = &opts.working_dir;
    let resolve_ctx = crab_config::ResolveContext::new()
        .with_process_env()
        .resolve_config_dir(opts.config_dir.as_deref())
        .with_project_dir(Some(working_dir.clone()))
        .with_cli_config_file(opts.config_file.clone())
        .with_cli_overrides(opts.config_overrides.clone())
        .with_sources_filter(
            opts.setting_sources
                .as_deref()
                .map(crab_config::config::ConfigLayer::parse_list),
        );
    let mut settings = crab_config::resolve(&resolve_ctx)?;
    let settings_warnings: Vec<String> = crab_config::validate_all_config_files(Some(working_dir))
        .iter()
        .map(ToString::to_string)
        .collect();
    for warning in &settings_warnings {
        tracing::warn!("settings validation: {warning}");
    }

    let plugin_skill_dirs = apply_plugins(&mut settings, working_dir, &opts.plugin_dirs);
    match crab_mcp::config::load_project_mcp_json(working_dir) {
        Ok(Some(project_servers)) => merge_mcp_servers(&mut settings, project_servers, false),
        Ok(None) => {}
        Err(e) => tracing::warn!("ignoring invalid .mcp.json: {e}"),
    }
    if !opts.mcp_config.is_empty() {
        let servers = crab_mcp::config::load_mcp_configs(&opts.mcp_config)
            .map_err(|e| crab_core::Error::Config(format!("{e:#}")))?;
        if opts.strict_mcp_config {
            settings.mcp_servers = Some(servers);
        } else {
            merge_mcp_servers(&mut settings, servers, true);
        }
    }

    let provider = opts
        .provider
        .clone()
        .or_else(|| settings.api_provider.clone())
        .unwrap_or_else(|| "anthropic".to_string());
    let model = opts
        .model
        .as_deref()
        .map(crab_config::model_alias::resolve_model_alias)
        .or_else(|| settings.model.clone())
        .unwrap_or_else(|| default_model(&provider).to_string());
    settings.api_provider = Some(provider.clone());
    settings.model = Some(model.clone());
    let backend = Arc::new(crab_api::create_backend(&settings));

    let skills_disabled = opts.bare || opts.disable_skills;
    let mut skill_dirs = if skills_disabled {
        Vec::new()
    } else {
        default_skill_dirs(working_dir)
    };
    skill_dirs.extend(plugin_skill_dirs);

    let system_prompt = resolve_system_prompt(
        opts.system_prompt.as_deref(),
        opts.append_system_prompt.as_deref(),
        working_dir,
        settings.system_prompt.as_deref(),
    );

    let permission_mode = crab_config::permission_mode::resolve_permission_mode(
        opts.permission_mode.as_deref(),
        opts.dangerously_skip_permissions,
        opts.auto_approve,
        opts.trust_project,
        settings.permission_mode.as_deref(),
    )
    .map_err(crab_core::Error::Config)?;
    let (allowed_tools, denied_tools) = crab_core::permission::tool_filter::resolve_tool_filters(
        &opts.allowed_tools,
        &opts.disallowed_tools,
        opts.tools.as_deref(),
    );

    let effort = opts.effort.as_deref().map(str::to_lowercase);
    if let Some(e) = &effort {
        e.parse::<crab_config::effort::EffortLevel>()
            .map_err(|msg| crab_core::Error::Config(format!("--effort: {msg}")))?;
    }
    let thinking_mode = opts.thinking.as_deref().map(str::to_lowercase);
    if let Some(t) = &thinking_mode {
        t.parse::<crab_config::effort::ThinkingMode>()
            .map_err(|msg| crab_core::Error::Config(format!("--thinking: {msg}")))?;
    }

    let global_dir = crab_config::config::global_config_dir();
    let sessions_dir = global_dir.join("sessions");
    let persisted_sessions_dir =
        (!opts.no_session_persistence && !opts.bare).then(|| sessions_dir.clone());
    if let Some(dir) = &persisted_sessions_dir
        && let Some(days) = settings.cleanup_period_days
        && days > 0
    {
        match crab_session::SessionHistory::new(dir.clone()).cleanup_older_than(days) {
            Ok(n) if n > 0 => tracing::info!("pruned {n} session file(s) older than {days} days"),
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "session cleanup failed"),
        }
    }

    let open_resume_picker = opts.resume.as_deref() == Some("");
    let resume_session_id = opts.resume.clone().filter(|id| !id.is_empty()).or_else(|| {
        crab_session::resume::find_resume_session(&sessions_dir, opts.continue_latest, working_dir)
    });

    let session_config = SessionConfig {
        session_id: opts
            .session_id
            .clone()
            .unwrap_or_else(crab_utils::id::new_ulid),
        system_prompt,
        model: ModelId::from(model.as_str()),
        max_tokens: opts
            .max_tokens
            .or(settings.max_tokens)
            .unwrap_or(DEFAULT_MAX_TOKENS),
        temperature: None,
        context_window: DEFAULT_CONTEXT_WINDOW,
        working_dir: working_dir.clone(),
        permission_policy: PermissionPolicy {
            mode: permission_mode,
            allowed_tools,
            denied_tools,
        },
        memory_dir: (!opts.bare).then(|| global_dir.join("memory")),
        sessions_dir: persisted_sessions_dir,
        resume_session_id,
        effort,
        thinking_mode,
        additional_dirs: opts.additional_dirs.clone(),
        session_name: opts.session_name.clone(),
        max_turns: opts.max_turns,
        max_budget_usd: opts
            .max_budget_usd
            .filter(|_| opts.frontend != Frontend::Interactive),
        fallback_model: opts.fallback_model.clone(),
        bare_mode: opts.bare,
        worktree_name: opts.worktree.clone(),
        fork_session: opts.fork_session,
        from_pr: opts.from_pr.clone(),
        custom_session_id: opts.session_id.clone(),
        json_schema: opts
            .json_schema
            .clone()
            .filter(|_| opts.frontend == Frontend::Print),
        plugin_dirs: opts.plugin_dirs.clone(),
        disable_skills: opts.disable_skills,
        beta_headers: opts.betas.clone(),
        coordinator_mode: coordinator_mode_from(|k| std::env::var(k).ok()),
        team_mode: team_mode_from(|k| std::env::var(k).ok()),
        default_shell: settings.default_shell_kind().as_str().to_string(),
    };

    Ok(SessionAssembly {
        settings,
        provider,
        backend,
        session_config,
        skill_dirs,
        settings_warnings,
        open_resume_picker,
    })
}

fn default_model(provider: &str) -> &'static str {
    if matches!(provider, "openai" | "deepseek" | "ollama") {
        "deepseek-chat"
    } else {
        "claude-sonnet-4-6"
    }
}

/// Load Claude Code-installed and Crab plugins, merge their MCP servers and
/// hooks under the settings-level values, and return their skill directories.
///
/// CC-installed plugins (`~/.claude/plugins`, gated by CC's `enabledPlugins`)
/// load first; same-name plugins from Crab directories override them.
fn apply_plugins(
    settings: &mut Config,
    working_dir: &Path,
    extra_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let claude_home = crab_utils::path::home_dir_or_cwd().join(".claude");
    let cc_enabled = crab_plugin::read_cc_enabled_plugins(&claude_home.join("settings.json"));
    let mut plugins =
        crab_plugin::discover_cc_installed(&claude_home.join("plugins"), cc_enabled.as_ref());
    let plugin_roots: Vec<PathBuf> = [
        crab_config::config::global_config_dir().join("plugins"),
        working_dir.join(".crab").join("plugins"),
    ]
    .into_iter()
    .chain(extra_dirs.iter().cloned())
    .collect();
    for plugin in crab_plugin::discover_plugins(&plugin_roots) {
        if let Some(existing) = plugins.iter_mut().find(|p| p.name == plugin.name) {
            *existing = plugin;
        } else {
            plugins.push(plugin);
        }
    }

    let mut skill_dirs = Vec::new();
    for plugin in plugins {
        tracing::debug!(plugin = plugin.name.as_str(), "loaded plugin");
        skill_dirs.extend(plugin.skill_dirs);
        if let Some(servers) = plugin.mcp_servers {
            merge_mcp_servers(settings, servers, false);
        }
        if let Some(hooks) = plugin.hooks {
            let mut base = settings.hooks.take().unwrap_or(json!({}));
            crab_config::hooks::merge_hooks_values(&mut base, hooks);
            settings.hooks = Some(base);
        }
    }
    skill_dirs
}

/// Merge `servers` into `settings.mcp_servers`. With `override_existing`,
/// `servers` wins on a name clash; otherwise the existing entry wins.
fn merge_mcp_servers(settings: &mut Config, servers: Value, override_existing: bool) {
    let existing = settings.mcp_servers.take().unwrap_or(json!({}));
    let (base, overlay) = if override_existing {
        (existing, servers)
    } else {
        (servers, existing)
    };
    match (base, overlay) {
        (Value::Object(mut base), Value::Object(overlay)) => {
            base.extend(overlay);
            settings.mcp_servers = Some(Value::Object(base));
        }
        (base, overlay) => {
            settings.mcp_servers = Some(if override_existing { base } else { overlay });
        }
    }
}

/// Skill directories to scan.
///
/// `.claude/` directories are read so existing Claude Code skill packages
/// work unmodified; `.crab/` entries come later in the list, so same-name
/// Crab skills override them.
fn default_skill_dirs(working_dir: &Path) -> Vec<PathBuf> {
    vec![
        crab_utils::path::home_dir_or_cwd()
            .join(".claude")
            .join("skills"),
        working_dir.join(".claude").join("skills"),
        crab_config::config::global_config_dir().join("skills"),
        working_dir.join(".crab").join("skills"),
    ]
}

/// `replace` substitutes the default prompt entirely; `append` is added after
/// whichever prompt is in effect.
fn resolve_system_prompt(
    replace: Option<&str>,
    append: Option<&str>,
    working_dir: &Path,
    settings_system_prompt: Option<&str>,
) -> String {
    let mut prompt = replace.map_or_else(
        || {
            crate::build_system_prompt(
                working_dir,
                &crab_tools::builtin::create_default_registry(),
                settings_system_prompt,
            )
        },
        str::to_string,
    );
    if let Some(extra) = append {
        prompt.push_str("\n\n");
        prompt.push_str(extra);
    }
    prompt
}

/// Coordinator Mode gate. Env only (`CRAB_COORDINATOR_MODE=1`); Agent Teams
/// infrastructure is unconditional.
fn coordinator_mode_from(lookup: impl Fn(&str) -> Option<String>) -> bool {
    lookup("CRAB_COORDINATOR_MODE").is_some_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE"))
}

/// Team collaboration mode from `CRAB_TEAM_MODE`. `peer-to-peer` lets
/// teammates address each other; anything else keeps `LeaderWorker`.
fn team_mode_from(lookup: impl Fn(&str) -> Option<String>) -> crab_team::TeamMode {
    match lookup("CRAB_TEAM_MODE").as_deref().map(str::trim) {
        Some("peer-to-peer" | "peer_to_peer" | "p2p" | "swarm") => crab_team::TeamMode::PeerToPeer,
        Some(other) if !other.is_empty() && other != "leader-worker" => {
            tracing::warn!(
                value = other,
                "unrecognised CRAB_TEAM_MODE; falling back to leader-worker"
            );
            crab_team::TeamMode::LeaderWorker
        }
        _ => crab_team::TeamMode::LeaderWorker,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crab_team::TeamMode;

    #[test]
    fn coordinator_gate_accepts_only_true_values() {
        assert!(!coordinator_mode_from(|_| None));
        for v in ["1", "true", "TRUE"] {
            assert!(coordinator_mode_from(
                |k| (k == "CRAB_COORDINATOR_MODE").then(|| v.into())
            ));
        }
        for v in ["yes", "0", "on", "false", ""] {
            assert!(
                !coordinator_mode_from(|k| (k == "CRAB_COORDINATOR_MODE").then(|| v.into())),
                "value {v:?} should not enable coordinator"
            );
        }
    }

    #[test]
    fn team_mode_defaults_to_leader_worker() {
        assert_eq!(team_mode_from(|_| None), TeamMode::LeaderWorker);
        for v in ["", "leader-worker", "nonsense"] {
            assert_eq!(
                team_mode_from(|k| (k == "CRAB_TEAM_MODE").then(|| v.into())),
                TeamMode::LeaderWorker
            );
        }
    }

    #[test]
    fn team_mode_recognises_the_swarm_spellings() {
        for v in ["peer-to-peer", "peer_to_peer", "p2p", "swarm", "  swarm  "] {
            assert_eq!(
                team_mode_from(|k| (k == "CRAB_TEAM_MODE").then(|| v.into())),
                TeamMode::PeerToPeer,
                "{v} should select peer-to-peer"
            );
        }
    }

    #[test]
    fn default_skill_dirs_end_with_project_crab_skills() {
        let dirs = default_skill_dirs(Path::new("/tmp/project"));
        assert!(dirs.last().is_some_and(|d| d.ends_with(".crab/skills")));
    }

    #[test]
    fn system_prompt_default_replace_and_append() {
        let wd = Path::new(".");
        assert!(resolve_system_prompt(None, None, wd, None).contains("Crab Code"));
        assert_eq!(
            resolve_system_prompt(Some("Custom prompt only."), None, wd, None),
            "Custom prompt only."
        );
        let appended = resolve_system_prompt(None, Some("EXTRA"), wd, None);
        assert!(appended.contains("Crab Code"));
        assert!(appended.ends_with("\n\nEXTRA"));
        assert_eq!(
            resolve_system_prompt(Some("Base."), Some("Extra."), wd, None),
            "Base.\n\nExtra."
        );
    }

    #[test]
    fn mcp_merge_respects_precedence() {
        let mut settings = Config {
            mcp_servers: Some(json!({"a": 1, "b": 1})),
            ..Config::default()
        };
        merge_mcp_servers(&mut settings, json!({"b": 2, "c": 2}), false);
        assert_eq!(settings.mcp_servers, Some(json!({"a": 1, "b": 1, "c": 2})));
        merge_mcp_servers(&mut settings, json!({"a": 3}), true);
        assert_eq!(settings.mcp_servers, Some(json!({"a": 3, "b": 1, "c": 2})));
    }

    fn isolated_options(frontend: Frontend) -> (tempfile::TempDir, BootstrapOptions) {
        let dir = tempfile::tempdir().unwrap();
        let mut opts = BootstrapOptions::new(frontend, dir.path().to_path_buf());
        opts.config_dir = Some(dir.path().join("config"));
        opts.no_session_persistence = true;
        opts.system_prompt = Some("Prompt.".into());
        (dir, opts)
    }

    #[test]
    fn budget_and_schema_only_reach_their_front_ends() {
        for (frontend, budget, schema) in [
            (Frontend::Interactive, false, false),
            (Frontend::Print, true, true),
            (Frontend::Acp, true, false),
        ] {
            let (_dir, mut opts) = isolated_options(frontend);
            opts.max_budget_usd = Some(5.0);
            opts.json_schema = Some(r#"{"type":"object"}"#.into());
            let assembly = assemble(&opts).unwrap();
            assert_eq!(
                assembly.session_config.max_budget_usd.is_some(),
                budget,
                "{frontend:?}"
            );
            assert_eq!(
                assembly.session_config.json_schema.is_some(),
                schema,
                "{frontend:?}"
            );
        }
    }

    #[test]
    fn model_and_limits_fall_back_through_settings_to_defaults() {
        let (_dir, opts) = isolated_options(Frontend::Acp);
        let assembly = assemble(&opts).unwrap();
        assert_eq!(
            assembly.session_config.model.as_str(),
            assembly.settings.model.as_deref().unwrap()
        );
        assert_eq!(
            assembly.session_config.context_window,
            DEFAULT_CONTEXT_WINDOW
        );

        let (_dir, mut opts) = isolated_options(Frontend::Acp);
        opts.config_overrides = vec!["max_tokens=2048".into(), "model=from-settings".into()];
        let assembly = assemble(&opts).unwrap();
        assert_eq!(assembly.session_config.max_tokens, 2048);
        assert_eq!(assembly.session_config.model.as_str(), "from-settings");

        opts.max_tokens = Some(1024);
        opts.model = Some("opus".into());
        let assembly = assemble(&opts).unwrap();
        assert_eq!(assembly.session_config.max_tokens, 1024);
        assert_eq!(
            assembly.session_config.model.as_str(),
            crab_config::model_alias::resolve_model_alias("opus")
        );
    }

    #[test]
    fn invalid_effort_is_rejected() {
        let (_dir, mut opts) = isolated_options(Frontend::Print);
        opts.effort = Some("extreme".into());
        assert!(assemble(&opts).is_err());
    }

    #[test]
    fn bare_drops_memory_sessions_skills_and_hooks() {
        let (_dir, mut opts) = isolated_options(Frontend::Print);
        opts.bare = true;
        opts.no_session_persistence = false;
        let assembly = assemble(&opts).unwrap();
        assert!(assembly.session_config.memory_dir.is_none());
        assert!(assembly.session_config.sessions_dir.is_none());
        let init = assembly.runtime_config(PermissionWiring::Unattended);
        assert!(init.disable_hooks);
        assert!(init.skill_dirs.iter().all(|d| !d.ends_with(".crab/skills")));
    }

    #[test]
    fn bare_resume_opens_the_picker() {
        let (_dir, mut opts) = isolated_options(Frontend::Interactive);
        opts.resume = Some(String::new());
        let assembly = assemble(&opts).unwrap();
        assert!(assembly.open_resume_picker);
        assert!(assembly.session_config.resume_session_id.is_none());

        opts.resume = Some("abc".into());
        let assembly = assemble(&opts).unwrap();
        assert!(!assembly.open_resume_picker);
        assert_eq!(
            assembly.session_config.resume_session_id.as_deref(),
            Some("abc")
        );
    }
}
