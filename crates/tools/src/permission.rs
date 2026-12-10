use std::path::Path;

use crate::builtin::bash::BASH_TOOL_NAME;
use crate::builtin::edit::EDIT_TOOL_NAME;
use crate::builtin::notebook::NOTEBOOK_EDIT_TOOL_NAME;
use crate::builtin::write::WRITE_TOOL_NAME;
use crate::path_validator::{PathPermission, PathValidator};
use crab_core::permission::auto_mode::{AutoModeClassifier, RiskLevel};
use crab_core::permission::{PermissionDecision, PermissionMode, PermissionPolicy};
use crab_core::tool::ToolSource;

/// Dangerous command patterns detected in bash input.
const DANGEROUS_PATTERNS: &[&str] = &[
    "rm -rf",
    "rm -fr",
    "sudo ",
    "| sh",
    "|sh",
    "| bash",
    "|bash",
    "chmod ",
    "chown ",
    "eval ",
    "mkfs",
    "> /dev/",
    "dd if=",
    ":(){ :|:& };:",
];

/// Full permission check implementing the decision matrix.
///
/// The deny-list always wins first; read-only and explicitly-allowed tools are
/// always allowed. Beyond that, the decision per mode is:
/// - `Default`: prompt for any non-read-only tool.
/// - `AcceptEdits`: auto-allow in-project file edits; prompt for the rest.
/// - `TrustProject`: auto-allow in-project operations; prompt outside / dangerous.
/// - `DontAsk`: like `Default`, but every prompt becomes a deny (non-interactive).
/// - `Dangerously`: allow everything except deny-listed tools.
/// - `Plan`: deny every mutation (read-only only).
/// - `Auto`: heuristic classifier — safe allow, risky prompt, dangerous deny.
pub fn check_permission(
    policy: &PermissionPolicy,
    tool_name: &str,
    source: &ToolSource,
    is_read_only: bool,
    input: &serde_json::Value,
    working_dir: &Path,
) -> PermissionDecision {
    let decision = decide(policy, tool_name, source, is_read_only, input, working_dir);

    // DontAsk never prompts: anything that would ask for confirmation is denied
    // instead. Applied as a final pass so no early-return path can leak a
    // prompt — only read-only and explicitly-allowed tools survive.
    if policy.mode == PermissionMode::DontAsk
        && let PermissionDecision::AskUser(_) = decision
    {
        return PermissionDecision::Deny(
            "dont-ask mode: this operation requires confirmation, which is disabled".into(),
        );
    }

    decision
}

/// Core decision logic shared by every mode. `check_permission` wraps this and
/// applies the `DontAsk` ask->deny transform on top.
fn decide(
    policy: &PermissionPolicy,
    tool_name: &str,
    source: &ToolSource,
    is_read_only: bool,
    input: &serde_json::Value,
    working_dir: &Path,
) -> PermissionDecision {
    // SECURITY BOUNDARY: deny is always evaluated before allow.
    //
    // The deny list is the user's last line of defense; an allow rule (from
    // any layer, any source) MUST NOT override it. Reordering these two
    // branches would silently turn a working blocklist into a no-op the
    // moment a sibling allow rule matches the same tool. See
    // `docs/config-design.md` §8.4 and `crates/config/tests/
    // permission_deny_wins_spec.rs` for the explicit invariant.
    //
    // 1. Denied list — always deny, any mode (supports glob + param matching)
    if policy.is_denied_by_filter(tool_name, input) {
        return PermissionDecision::Deny(format!("tool '{tool_name}' is denied by policy"));
    }

    // 1b. Per-segment deny for compound Bash: a deny rule like
    //     Bash(rm*) must catch a denied subcommand even when chained
    //     behind a safe one (`echo ok && rm -rf x`), which the whole-command
    //     match above misses.
    if tool_name == BASH_TOOL_NAME
        && let Some(command) = input.get("command").and_then(|v| v.as_str())
    {
        let segments = split_shell_segments(command);
        if segments.len() > 1 {
            for seg in &segments {
                let stripped = strip_env_prefix(seg);
                let seg_input = serde_json::json!({ "command": stripped });
                if policy.is_denied_by_filter(tool_name, &seg_input) {
                    return PermissionDecision::Deny(format!(
                        "tool '{tool_name}' is denied by policy (segment: {stripped})"
                    ));
                }
            }
        }
    }

    // 2. Allowed whitelist — if non-empty, only whitelisted tools may run
    if !policy.allowed_tools.is_empty() && !policy.is_allowed_by_whitelist(tool_name, input) {
        return PermissionDecision::Deny(format!(
            "tool '{tool_name}' is not in the allowed tools list"
        ));
    }

    // 3. Dangerously mode — allow everything (after denied/whitelist check)
    if policy.mode == PermissionMode::Dangerously {
        return PermissionDecision::Allow;
    }

    // 4. Read-only tools — allowed, but a read that targets an explicit
    //    file path is confined to the working directory: out-of-tree reads
    //    prompt, and unsafe paths (UNC, traversal, shell expansion) prompt with
    //    the reason. Reads without a file path (or in Dangerously mode, handled
    //    above) stay allowed.
    if is_read_only {
        return check_read_confinement(input, working_dir);
    }

    // 5. Auto mode — heuristic classifier decides Allow / AskUser / Deny.
    //    Runs after deny/whitelist/Dangerously/read-only so the classifier
    //    only sees ambiguous, non-read-only tool calls.
    if policy.mode == PermissionMode::Auto {
        return match AutoModeClassifier::classify(tool_name, is_read_only, input, working_dir) {
            RiskLevel::Safe => PermissionDecision::Allow,
            RiskLevel::Risky => {
                PermissionDecision::AskUser(format!("Auto-mode: '{tool_name}' classified as risky"))
            }
            RiskLevel::Dangerous => PermissionDecision::Deny(format!(
                "Auto-mode: '{tool_name}' classified as dangerous and blocked"
            )),
        };
    }

    // 6. Explicitly allowed tools skip normal Prompt, but NOT dangerous check
    let explicitly_allowed = policy.is_explicitly_allowed(tool_name);
    if explicitly_allowed && !is_dangerous_command(input) {
        return PermissionDecision::Allow;
    }

    // 7. Source-specific checks
    match source {
        // MCP external: untrusted source. Plan blocks mutations outright; every
        // other interactive mode prompts (and DontAsk's late transform turns
        // that prompt into a denial).
        ToolSource::McpExternal { .. } => match policy.mode {
            PermissionMode::Plan => {
                PermissionDecision::Deny("plan mode: mutations are not allowed".into())
            }
            _ => PermissionDecision::AskUser(format!("Allow MCP tool '{tool_name}' to execute?")),
        },

        // Agent spawn: TrustProject/AcceptEdits auto-allow, Default prompts,
        // Plan denies. DontAsk prompts here too, so its late transform denies.
        ToolSource::AgentSpawn => match policy.mode {
            PermissionMode::TrustProject | PermissionMode::AcceptEdits => PermissionDecision::Allow,
            PermissionMode::Default | PermissionMode::DontAsk => {
                PermissionDecision::AskUser(format!("Allow agent tool '{tool_name}' to execute?"))
            }
            PermissionMode::Plan => {
                PermissionDecision::Deny("plan mode: mutations are not allowed".into())
            }
            PermissionMode::Dangerously | PermissionMode::Auto => unreachable!(),
        },

        // Built-in tools: follow the full matrix
        ToolSource::BuiltIn => check_builtin_permission(policy, tool_name, input, working_dir),
    }
}

/// Permission check for built-in tools (non-read-only, not explicitly allowed or dangerous-exempt).
fn check_builtin_permission(
    policy: &PermissionPolicy,
    tool_name: &str,
    input: &serde_json::Value,
    working_dir: &Path,
) -> PermissionDecision {
    match policy.mode {
        PermissionMode::Default => {
            // Default: all non-read-only built-in tools require confirmation
            PermissionDecision::AskUser(format!("Allow '{tool_name}' to execute?"))
        }

        PermissionMode::AcceptEdits => {
            // AcceptEdits: auto-allow file edits within project, prompt for other mutations
            if is_file_edit_tool(tool_name) && is_path_in_project(tool_name, input, working_dir) {
                PermissionDecision::Allow
            } else {
                PermissionDecision::AskUser(format!("Allow '{tool_name}' to execute?"))
            }
        }

        PermissionMode::TrustProject => {
            // Dangerous commands always require confirmation
            if is_dangerous_command(input) {
                return PermissionDecision::AskUser(format!(
                    "Allow '{tool_name}' to execute? (dangerous command detected)"
                ));
            }

            // In-project writes are auto-allowed; outside project requires confirmation
            if is_path_in_project(tool_name, input, working_dir) {
                PermissionDecision::Allow
            } else {
                PermissionDecision::AskUser(format!(
                    "Allow '{tool_name}' to access path outside project?"
                ))
            }
        }

        PermissionMode::DontAsk => {
            // DontAsk never prompts: mirror Default here and let the caller's
            // late ask->deny transform turn the prompt into a denial.
            PermissionDecision::AskUser(format!("Allow '{tool_name}' to execute?"))
        }

        PermissionMode::Plan => {
            // Plan mode: deny all mutations
            PermissionDecision::Deny("plan mode: mutations are not allowed".into())
        }

        PermissionMode::Dangerously | PermissionMode::Auto => unreachable!(),
    }
}

/// Confine a read-only tool's explicit `file_path` to the working directory.
///
/// Reads without a `file_path` (directory-search tools, parameterless reads)
/// stay allowed. A path inside the working tree is allowed; one outside, or one
/// flagged as unsafe (UNC, traversal, NTFS ADS, shell expansion), prompts —
/// which `DontAsk` then turns into a denial. `~` and relative paths are
/// expanded against the working directory before the check.
fn check_read_confinement(input: &serde_json::Value, working_dir: &Path) -> PermissionDecision {
    let Some(path_str) = input.get("file_path").and_then(|v| v.as_str()) else {
        return PermissionDecision::Allow;
    };

    let validator = PathValidator::new(working_dir);
    let home = crab_utils::path::home_dir();
    let expanded = PathValidator::expand_permission_path(path_str, working_dir, home.as_deref());
    match validator.is_path_allowed(&expanded) {
        PathPermission::Allowed => PermissionDecision::Allow,
        PathPermission::OutsideWorkDir => PermissionDecision::AskUser(format!(
            "Allow reading '{path_str}' outside the working directory?"
        )),
        PathPermission::Denied(reason) => {
            PermissionDecision::AskUser(format!("Allow reading '{path_str}'? ({reason})"))
        }
    }
}

/// Returns `true` if `tool_name` is a file-editing tool (write, edit, `notebook_edit`).
fn is_file_edit_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        WRITE_TOOL_NAME | EDIT_TOOL_NAME | NOTEBOOK_EDIT_TOOL_NAME
    )
}

/// Maximum shell segments split before a command is treated as a single blob.
const MAX_SHELL_SEGMENTS: usize = 50;

/// Split a shell command into top-level segments on `&&`, `||`, `;`, and `|`,
/// ignoring operators inside single or double quotes. Capped at
/// [`MAX_SHELL_SEGMENTS`]; any remainder collapses into the final segment.
fn split_shell_segments(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut segments: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' && !in_double {
            in_single = !in_single;
            current.push(c);
            i += 1;
        } else if c == '"' && !in_single {
            in_double = !in_double;
            current.push(c);
            i += 1;
        } else if !in_single
            && !in_double
            && ((c == '&' && chars.get(i + 1) == Some(&'&'))
                || (c == '|' && chars.get(i + 1) == Some(&'|')))
        {
            segments.push(std::mem::take(&mut current));
            i += 2;
        } else if !in_single && !in_double && (c == ';' || c == '|') {
            segments.push(std::mem::take(&mut current));
            i += 1;
        } else {
            current.push(c);
            i += 1;
        }

        if segments.len() >= MAX_SHELL_SEGMENTS {
            current.extend(&chars[i..]);
            break;
        }
    }
    segments.push(current);
    segments
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Strip leading `VAR=value` environment-variable assignments from a segment so
/// a deny rule matches the underlying command (`FOO=bar rm -rf` -> `rm -rf`).
fn strip_env_prefix(segment: &str) -> &str {
    let mut rest = segment.trim_start();
    while let Some(eq) = rest.find('=') {
        let name = &rest[..eq];
        let is_assignment = !name.is_empty()
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !is_assignment {
            break;
        }
        let after_eq = &rest[eq + 1..];
        match after_eq.find(char::is_whitespace) {
            Some(ws) => rest = after_eq[ws..].trim_start(),
            None => return "",
        }
    }
    rest
}

/// Check if the tool input contains a dangerous command pattern.
pub fn is_dangerous_command(input: &serde_json::Value) -> bool {
    let text = input
        .get("command")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    if text.is_empty() {
        return false;
    }

    DANGEROUS_PATTERNS
        .iter()
        .any(|pattern| text.contains(pattern))
        || is_suspicious_quoting(text)
}

/// Detect shell quoting and substitution patterns that can hide dangerous commands.
///
/// Returns `true` if the command contains patterns like `$(...)`, unescaped backticks,
/// process substitution, ANSI-C quoting, IFS manipulation, or `/proc/*/environ` access.
fn is_suspicious_quoting(cmd: &str) -> bool {
    has_unescaped_backtick(cmd)
        || has_command_substitution(cmd)
        || has_process_substitution(cmd)
        || has_ansi_c_quoting(cmd)
        || has_ifs_injection(cmd)
        || has_proc_environ_access(cmd)
}

fn has_unescaped_backtick(cmd: &str) -> bool {
    let bytes = cmd.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'`' {
            let backslashes = bytes[..i].iter().rev().take_while(|&&c| c == b'\\').count();
            if backslashes % 2 == 0 {
                return true;
            }
        }
    }
    false
}

fn has_command_substitution(cmd: &str) -> bool {
    cmd.contains("$(")
}

fn has_process_substitution(cmd: &str) -> bool {
    cmd.contains("<(") || cmd.contains(">(") || cmd.contains("=(")
}

fn has_ansi_c_quoting(cmd: &str) -> bool {
    cmd.contains("$'") || cmd.contains("$\"")
}

fn has_ifs_injection(cmd: &str) -> bool {
    cmd.contains("$IFS") || cmd.contains("${IFS")
}

fn has_proc_environ_access(cmd: &str) -> bool {
    cmd.contains("/proc/") && cmd.contains("/environ")
}

/// Check if the file path in the tool input is within the project directory.
///
/// Uses `std::fs::canonicalize()` to resolve symlinks before comparison.
fn is_path_in_project(tool_name: &str, input: &serde_json::Value, project_dir: &Path) -> bool {
    // BashTool: cannot reliably determine paths from shell commands,
    // so conservatively assume in-project (dangerous commands caught separately)
    if tool_name == BASH_TOOL_NAME {
        return true;
    }

    // Other tools: extract file_path or path from input
    let path_str = input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(|v| v.as_str());

    let Some(path_str) = path_str else {
        // No path in input — assume in-project (e.g. tools that don't operate on files)
        return true;
    };

    let target = Path::new(path_str);

    // Canonicalization is the whole of the symlink safety here: a link sitting
    // inside the project can resolve anywhere, and only resolving it reveals
    // that. So an unresolvable path is not compared raw — falling back to the
    // literal string would let `<project>/link -> /etc/shadow` match the prefix
    // and auto-allow. `false` routes to a confirmation prompt instead.
    let Ok(canonical_project) = project_dir.canonicalize() else {
        return false;
    };
    let canonical_target = if target.exists() {
        let Ok(resolved) = target.canonicalize() else {
            return false;
        };
        resolved
    } else {
        // A path that does not exist yet (Write creating a new file): resolve
        // the parent, which does exist, and re-attach the file name.
        let Some(resolved_parent) = target.parent().and_then(|p| p.canonicalize().ok()) else {
            return false;
        };
        resolved_parent.join(target.file_name().unwrap_or_default())
    };

    canonical_target.starts_with(&canonical_project)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn policy(mode: PermissionMode) -> PermissionPolicy {
        PermissionPolicy {
            mode,
            allowed_tools: vec![],
            denied_tools: vec![],
        }
    }

    fn policy_with_denied(mode: PermissionMode, denied: Vec<String>) -> PermissionPolicy {
        PermissionPolicy {
            mode,
            allowed_tools: vec![],
            denied_tools: denied,
        }
    }

    fn policy_with_allowed(mode: PermissionMode, allowed: Vec<String>) -> PermissionPolicy {
        PermissionPolicy {
            mode,
            allowed_tools: allowed,
            denied_tools: vec![],
        }
    }

    fn cwd() -> &'static Path {
        Path::new("/tmp/project")
    }

    // ─── Denied list tests ───

    #[test]
    fn denied_tool_is_always_denied() {
        for mode in [
            PermissionMode::Default,
            PermissionMode::TrustProject,
            PermissionMode::Dangerously,
        ] {
            let p = policy_with_denied(mode, vec!["bash".into()]);
            let result =
                check_permission(&p, "bash", &ToolSource::BuiltIn, false, &json!({}), cwd());
            assert!(
                matches!(result, PermissionDecision::Deny(_)),
                "mode={mode}: denied tool should be Deny"
            );
        }
    }

    #[test]
    fn denied_glob_pattern_blocks_mcp_tools() {
        let p = policy_with_denied(PermissionMode::Dangerously, vec!["mcp__*".into()]);
        let result = check_permission(
            &p,
            "mcp__server__tool",
            &ToolSource::McpExternal {
                server_name: "server".into(),
            },
            false,
            &json!({}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::Deny(_)));
    }

    // ─── Read-only tests ───

    #[test]
    fn read_only_always_allowed() {
        for mode in [
            PermissionMode::Default,
            PermissionMode::TrustProject,
            PermissionMode::Dangerously,
        ] {
            let p = policy(mode);
            let result =
                check_permission(&p, "read", &ToolSource::BuiltIn, true, &json!({}), cwd());
            assert_eq!(result, PermissionDecision::Allow, "mode={mode}");
        }
    }

    // ─── Read-path confinement tests ───

    #[test]
    fn read_without_file_path_is_allowed() {
        // Directory-search / parameterless reads carry no file_path and stay
        // allowed.
        let p = policy(PermissionMode::Default);
        let result = check_permission(
            &p,
            "Grep",
            &ToolSource::BuiltIn,
            true,
            &json!({"pattern": "foo", "path": "src"}),
            cwd(),
        );
        assert_eq!(result, PermissionDecision::Allow);
    }

    #[test]
    fn read_inside_working_dir_is_allowed() {
        let dir = std::env::temp_dir().join("crab_read_conf_inside");
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("inside.txt");
        std::fs::write(&file, "data").unwrap();

        let p = policy(PermissionMode::Default);
        let result = check_permission(
            &p,
            "Read",
            &ToolSource::BuiltIn,
            true,
            &json!({"file_path": file.to_str().unwrap()}),
            &dir,
        );
        assert_eq!(result, PermissionDecision::Allow);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_outside_working_dir_prompts() {
        let dir = std::env::temp_dir().join("crab_read_conf_outside");
        let _ = std::fs::create_dir_all(&dir);
        let outside = if cfg!(windows) {
            "C:\\Windows\\System32\\drivers\\etc\\hosts"
        } else {
            "/etc/hosts"
        };
        let p = policy(PermissionMode::Default);
        let result = check_permission(
            &p,
            "Read",
            &ToolSource::BuiltIn,
            true,
            &json!({"file_path": outside}),
            &dir,
        );
        assert!(
            matches!(result, PermissionDecision::AskUser(_)),
            "out-of-tree read should prompt, got {result:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_through_symlink_escaping_working_dir_prompts() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let secret = root.path().join("secret.txt");
        std::fs::write(&secret, "s").unwrap();
        let link = work.join("innocent.txt");
        if !crate::test_support::try_symlink_file(&secret, &link) {
            return;
        }

        let p = policy(PermissionMode::Default);
        let result = check_permission(
            &p,
            "Read",
            &ToolSource::BuiltIn,
            true,
            &json!({"file_path": link.to_str().unwrap()}),
            &work,
        );
        assert!(
            matches!(&result, PermissionDecision::AskUser(msg) if msg.contains("symlink")),
            "symlink escape should prompt with the symlink reason, got {result:?}"
        );
    }

    #[test]
    fn dangerously_allows_out_of_tree_read() {
        // Dangerously short-circuits before confinement.
        let outside = if cfg!(windows) {
            "C:\\Windows\\System32\\drivers\\etc\\hosts"
        } else {
            "/etc/hosts"
        };
        let p = policy(PermissionMode::Dangerously);
        let result = check_permission(
            &p,
            "Read",
            &ToolSource::BuiltIn,
            true,
            &json!({"file_path": outside}),
            &std::env::temp_dir(),
        );
        assert_eq!(result, PermissionDecision::Allow);
    }

    #[test]
    fn dont_ask_denies_out_of_tree_read() {
        // The confinement prompt becomes a denial under DontAsk.
        let dir = std::env::temp_dir().join("crab_read_conf_dontask");
        let _ = std::fs::create_dir_all(&dir);
        let outside = if cfg!(windows) {
            "C:\\Windows\\System32\\drivers\\etc\\hosts"
        } else {
            "/etc/hosts"
        };
        let p = policy(PermissionMode::DontAsk);
        let result = check_permission(
            &p,
            "Read",
            &ToolSource::BuiltIn,
            true,
            &json!({"file_path": outside}),
            &dir,
        );
        assert!(matches!(result, PermissionDecision::Deny(_)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ─── Dangerously mode tests ───

    #[test]
    fn dangerously_allows_non_denied_tools() {
        let p = policy(PermissionMode::Dangerously);
        let result = check_permission(
            &p,
            "bash",
            &ToolSource::BuiltIn,
            false,
            &json!({"command": "rm -rf /"}),
            cwd(),
        );
        assert_eq!(result, PermissionDecision::Allow);
    }

    #[test]
    fn dangerously_allows_mcp_external() {
        let p = policy(PermissionMode::Dangerously);
        let result = check_permission(
            &p,
            "mcp__tool",
            &ToolSource::McpExternal {
                server_name: "s".into(),
            },
            false,
            &json!({}),
            cwd(),
        );
        assert_eq!(result, PermissionDecision::Allow);
    }

    // ─── Default mode tests ───

    #[test]
    fn default_mode_prompts_for_write_tools() {
        let p = policy(PermissionMode::Default);
        let result = check_permission(&p, "write", &ToolSource::BuiltIn, false, &json!({}), cwd());
        assert!(matches!(result, PermissionDecision::AskUser(_)));
    }

    #[test]
    fn default_mode_prompts_for_mcp_external() {
        let p = policy(PermissionMode::Default);
        let result = check_permission(
            &p,
            "mcp__server__tool",
            &ToolSource::McpExternal {
                server_name: "server".into(),
            },
            false,
            &json!({}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::AskUser(_)));
    }

    #[test]
    fn default_mode_prompts_for_agent_spawn() {
        let p = policy(PermissionMode::Default);
        let result = check_permission(
            &p,
            "agent",
            &ToolSource::AgentSpawn,
            false,
            &json!({}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::AskUser(_)));
    }

    // ─── Project-boundary / symlink tests ───

    /// A symlink inside the project that resolves outside it must not be
    /// auto-allowed — resolving the link is the entire point of the check.
    #[cfg(unix)]
    #[test]
    fn symlink_escaping_project_is_not_auto_allowed() {
        let project = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.txt");
        std::fs::write(&secret, "x").unwrap();

        let link = project.path().join("innocent.txt");
        std::os::unix::fs::symlink(&secret, &link).unwrap();

        assert!(!is_path_in_project(
            "Edit",
            &json!({ "file_path": link.to_str().unwrap() }),
            project.path(),
        ));
    }

    #[test]
    fn real_file_inside_project_is_in_project() {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("a.rs");
        std::fs::write(&file, "x").unwrap();

        assert!(is_path_in_project(
            "Edit",
            &json!({ "file_path": file.to_str().unwrap() }),
            project.path(),
        ));
    }

    #[test]
    fn not_yet_created_file_resolves_through_its_parent() {
        let project = tempfile::tempdir().unwrap();
        let new_file = project.path().join("new.rs");

        assert!(is_path_in_project(
            "Write",
            &json!({ "file_path": new_file.to_str().unwrap() }),
            project.path(),
        ));
    }

    #[test]
    fn unresolvable_project_dir_is_not_auto_allowed() {
        // Fail closed: without canonicalization there is no symlink safety, so
        // the answer must be "ask", not "allow".
        assert!(!is_path_in_project(
            "Edit",
            &json!({ "file_path": "/nonexistent/project/a.rs" }),
            Path::new("/nonexistent/project"),
        ));
    }

    // ─── TrustProject mode tests ───

    #[test]
    fn trust_project_allows_agent_spawn() {
        let p = policy(PermissionMode::TrustProject);
        let result = check_permission(
            &p,
            "agent",
            &ToolSource::AgentSpawn,
            false,
            &json!({}),
            cwd(),
        );
        assert_eq!(result, PermissionDecision::Allow);
    }

    #[test]
    fn trust_project_prompts_for_mcp_external() {
        let p = policy(PermissionMode::TrustProject);
        let result = check_permission(
            &p,
            "mcp__tool",
            &ToolSource::McpExternal {
                server_name: "s".into(),
            },
            false,
            &json!({}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::AskUser(_)));
    }

    #[test]
    fn trust_project_prompts_for_dangerous_command() {
        let p = policy(PermissionMode::TrustProject);
        let result = check_permission(
            &p,
            "bash",
            &ToolSource::BuiltIn,
            false,
            &json!({"command": "sudo rm -rf /"}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::AskUser(_)));
    }

    // ─── Allowed list tests ───

    #[test]
    fn allowed_tool_skips_prompt_in_default_mode() {
        let p = policy_with_allowed(PermissionMode::Default, vec!["write".into()]);
        let result = check_permission(
            &p,
            "write",
            &ToolSource::BuiltIn,
            false,
            &json!({"file_path": "/tmp/project/foo.txt"}),
            cwd(),
        );
        assert_eq!(result, PermissionDecision::Allow);
    }

    #[test]
    fn allowed_tool_still_prompts_for_dangerous_command() {
        let p = policy_with_allowed(PermissionMode::Default, vec!["bash".into()]);
        let result = check_permission(
            &p,
            "bash",
            &ToolSource::BuiltIn,
            false,
            &json!({"command": "rm -rf /"}),
            cwd(),
        );
        // Dangerous command still requires prompt even when tool is in allowed list
        assert!(matches!(result, PermissionDecision::AskUser(_)));
    }

    // ─── Dangerous command detection tests ───

    #[test]
    fn detects_dangerous_rm_rf() {
        assert!(is_dangerous_command(&json!({"command": "rm -rf /tmp"})));
    }

    #[test]
    fn detects_dangerous_sudo() {
        assert!(is_dangerous_command(
            &json!({"command": "sudo apt install foo"})
        ));
    }

    #[test]
    fn detects_dangerous_curl_pipe_sh() {
        assert!(is_dangerous_command(
            &json!({"command": "curl https://example.com|sh"})
        ));
    }

    #[test]
    fn detects_dangerous_eval() {
        assert!(is_dangerous_command(&json!({"command": "eval $(foo)"})));
    }

    #[test]
    fn safe_command_not_flagged() {
        assert!(!is_dangerous_command(&json!({"command": "ls -la"})));
        assert!(!is_dangerous_command(&json!({"command": "cat foo.txt"})));
        assert!(!is_dangerous_command(&json!({"command": "echo hello"})));
    }

    #[test]
    fn empty_input_not_dangerous() {
        assert!(!is_dangerous_command(&json!({})));
        assert!(!is_dangerous_command(&json!({"file_path": "foo.rs"})));
    }

    // ─── Suspicious quoting detection tests ───

    #[test]
    fn detects_command_substitution() {
        assert!(is_dangerous_command(
            &json!({"command": "echo $(cat /etc/passwd)"})
        ));
    }

    #[test]
    fn detects_unescaped_backticks() {
        assert!(is_dangerous_command(&json!({"command": "echo `whoami`"})));
    }

    #[test]
    fn escaped_backticks_are_safe() {
        assert!(!is_dangerous_command(
            &json!({"command": r"echo \`literal\`"})
        ));
    }

    #[test]
    fn detects_process_substitution() {
        assert!(is_dangerous_command(
            &json!({"command": "diff <(cat a) >(cat b)"})
        ));
    }

    #[test]
    fn detects_ansi_c_quoting() {
        assert!(is_dangerous_command(
            &json!({"command": "grep $'\\x2d-exec' ."})
        ));
        assert!(is_dangerous_command(
            &json!({"command": r#"echo $"hidden""#})
        ));
    }

    #[test]
    fn detects_ifs_injection() {
        assert!(is_dangerous_command(
            &json!({"command": "cat$IFS/etc/passwd"})
        ));
        assert!(is_dangerous_command(
            &json!({"command": "cat${IFS}/etc/shadow"})
        ));
    }

    #[test]
    fn detects_proc_environ_access() {
        assert!(is_dangerous_command(
            &json!({"command": "cat /proc/self/environ"})
        ));
        assert!(is_dangerous_command(
            &json!({"command": "cat /proc/1/environ"})
        ));
    }

    #[test]
    fn safe_dollar_paren_not_in_substitution() {
        assert!(!is_dangerous_command(
            &json!({"command": "git log --format=%H"})
        ));
    }

    // ─── Combined tests ───

    #[test]
    fn denied_overrides_allowed() {
        let p = PermissionPolicy {
            mode: PermissionMode::Default,
            allowed_tools: vec!["bash".into()],
            denied_tools: vec!["bash".into()],
        };
        let result = check_permission(&p, "bash", &ToolSource::BuiltIn, false, &json!({}), cwd());
        assert!(matches!(result, PermissionDecision::Deny(_)));
    }

    #[test]
    fn denied_overrides_read_only() {
        let p = policy_with_denied(PermissionMode::Default, vec!["read".into()]);
        let result = check_permission(&p, "read", &ToolSource::BuiltIn, true, &json!({}), cwd());
        assert!(matches!(result, PermissionDecision::Deny(_)));
    }

    // ─── Whitelist enforcement tests ───

    #[test]
    fn whitelist_blocks_unlisted_tool() {
        let p = policy_with_allowed(PermissionMode::Default, vec!["read".into(), "write".into()]);
        let result = check_permission(&p, "bash", &ToolSource::BuiltIn, false, &json!({}), cwd());
        assert!(
            matches!(result, PermissionDecision::Deny(_)),
            "tool not in whitelist should be denied"
        );
    }

    #[test]
    fn whitelist_allows_listed_tool() {
        let p = policy_with_allowed(PermissionMode::Default, vec!["write".into()]);
        let result = check_permission(
            &p,
            "write",
            &ToolSource::BuiltIn,
            false,
            &json!({"file_path": "/tmp/project/foo.txt"}),
            cwd(),
        );
        // write is in allowed_tools → is_explicitly_allowed returns true → Allow
        assert_eq!(result, PermissionDecision::Allow);
    }

    #[test]
    fn empty_whitelist_allows_all() {
        let p = policy_with_allowed(PermissionMode::Default, vec![]);
        let result = check_permission(&p, "bash", &ToolSource::BuiltIn, false, &json!({}), cwd());
        // empty whitelist means no filtering — falls through to normal check
        assert!(matches!(result, PermissionDecision::AskUser(_)));
    }

    // ─── Glob-based denied filter tests ───

    #[test]
    fn denied_glob_blocks_matching_tool() {
        let p = policy_with_denied(PermissionMode::TrustProject, vec!["mcp__*".into()]);
        let result = check_permission(
            &p,
            "mcp__server__dangerous",
            &ToolSource::McpExternal {
                server_name: "server".into(),
            },
            false,
            &json!({}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::Deny(_)));
    }

    // ─── Auto mode tests ───

    #[test]
    fn auto_mode_allows_read_only_via_early_return() {
        // Read-only short-circuits before the Auto branch — but the result
        // is the same: Allow.
        let p = policy(PermissionMode::Auto);
        let result = check_permission(&p, "read", &ToolSource::BuiltIn, true, &json!({}), cwd());
        assert_eq!(result, PermissionDecision::Allow);
    }

    #[test]
    fn auto_mode_prompts_for_risky_write() {
        let p = policy(PermissionMode::Auto);
        let result = check_permission(
            &p,
            "write",
            &ToolSource::BuiltIn,
            false,
            &json!({"file_path": "/tmp/foo.rs"}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::AskUser(_)));
    }

    #[test]
    fn auto_mode_denies_dangerous_command() {
        let p = policy(PermissionMode::Auto);
        let result = check_permission(
            &p,
            "bash",
            &ToolSource::BuiltIn,
            false,
            &json!({"command": "rm -rf /"}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::Deny(_)));
    }

    #[test]
    fn auto_mode_respects_deny_list() {
        let p = policy_with_denied(PermissionMode::Auto, vec!["bash".into()]);
        let result = check_permission(&p, "bash", &ToolSource::BuiltIn, false, &json!({}), cwd());
        assert!(matches!(result, PermissionDecision::Deny(_)));
    }

    #[test]
    fn denied_glob_allows_non_matching_tool() {
        let p = policy_with_denied(PermissionMode::TrustProject, vec!["mcp__*".into()]);
        let result = check_permission(
            &p,
            "bash",
            &ToolSource::BuiltIn,
            false,
            &json!({"command": "ls"}),
            cwd(),
        );
        // bash does not match mcp__*, should be allowed (TrustProject, in-project, safe command)
        assert_eq!(result, PermissionDecision::Allow);
    }

    // ─── DontAsk (non-interactive strict) tests ───

    #[test]
    fn dont_ask_allows_read_only() {
        let p = policy(PermissionMode::DontAsk);
        let result = check_permission(&p, "read", &ToolSource::BuiltIn, true, &json!({}), cwd());
        assert_eq!(result, PermissionDecision::Allow);
    }

    #[test]
    fn dont_ask_allows_explicitly_allowed_safe_tool() {
        let p = policy_with_allowed(PermissionMode::DontAsk, vec!["write".into()]);
        let result = check_permission(
            &p,
            "write",
            &ToolSource::BuiltIn,
            false,
            &json!({"file_path": "/tmp/project/foo.txt"}),
            cwd(),
        );
        assert_eq!(result, PermissionDecision::Allow);
    }

    #[test]
    fn dont_ask_denies_write() {
        let p = policy(PermissionMode::DontAsk);
        let result = check_permission(&p, "write", &ToolSource::BuiltIn, false, &json!({}), cwd());
        assert!(
            matches!(result, PermissionDecision::Deny(_)),
            "DontAsk must deny a write that would otherwise prompt, got {result:?}"
        );
    }

    #[test]
    fn dont_ask_denies_mcp_external() {
        let p = policy(PermissionMode::DontAsk);
        let result = check_permission(
            &p,
            "mcp__server__tool",
            &ToolSource::McpExternal {
                server_name: "server".into(),
            },
            false,
            &json!({}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::Deny(_)));
    }

    #[test]
    fn dont_ask_denies_agent_spawn() {
        let p = policy(PermissionMode::DontAsk);
        let result = check_permission(
            &p,
            "agent",
            &ToolSource::AgentSpawn,
            false,
            &json!({}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::Deny(_)));
    }

    // ─── Compound-command deny tests ───

    #[test]
    fn split_shell_segments_respects_quotes() {
        let segs = split_shell_segments("echo 'a && b' && rm -rf x");
        assert_eq!(segs, vec!["echo 'a && b'", "rm -rf x"]);
    }

    #[test]
    fn split_shell_segments_handles_pipe_and_semicolon() {
        let segs = split_shell_segments("cat x | grep y ; ls");
        assert_eq!(segs, vec!["cat x", "grep y", "ls"]);
    }

    #[test]
    fn strip_env_prefix_removes_assignments() {
        assert_eq!(strip_env_prefix("FOO=bar rm -rf x"), "rm -rf x");
        assert_eq!(strip_env_prefix("A=1 B=2 ls"), "ls");
        assert_eq!(strip_env_prefix("ls -la"), "ls -la");
    }

    #[test]
    fn compound_deny_catches_chained_subcommand() {
        let p = policy_with_denied(PermissionMode::Default, vec!["Bash(rm*)".into()]);
        let result = check_permission(
            &p,
            "Bash",
            &ToolSource::BuiltIn,
            false,
            &json!({"command": "echo ok && rm -rf x"}),
            cwd(),
        );
        assert!(
            matches!(result, PermissionDecision::Deny(_)),
            "chained denied subcommand should be denied, got {result:?}"
        );
    }

    #[test]
    fn compound_deny_catches_piped_and_env_prefixed_subcommand() {
        let p = policy_with_denied(PermissionMode::Default, vec!["Bash(rm*)".into()]);
        let result = check_permission(
            &p,
            "Bash",
            &ToolSource::BuiltIn,
            false,
            &json!({"command": "cat x | FOO=bar rm -rf x"}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::Deny(_)));
    }

    #[test]
    fn compound_split_does_not_over_deny_safe_chain() {
        let p = policy_with_denied(PermissionMode::Default, vec!["Bash(rm*)".into()]);
        // No segment matches rm*, so the deny rule must not fire (falls through
        // to the normal Default prompt).
        let result = check_permission(
            &p,
            "Bash",
            &ToolSource::BuiltIn,
            false,
            &json!({"command": "echo ok && ls -la"}),
            cwd(),
        );
        assert!(matches!(result, PermissionDecision::AskUser(_)));
    }

    // ─── Plan mode MCP tests ───

    #[test]
    fn plan_denies_mcp_external() {
        let p = policy(PermissionMode::Plan);
        let result = check_permission(
            &p,
            "mcp__server__tool",
            &ToolSource::McpExternal {
                server_name: "server".into(),
            },
            false,
            &json!({}),
            cwd(),
        );
        assert!(
            matches!(result, PermissionDecision::Deny(_)),
            "Plan mode must block mutating MCP tools, got {result:?}"
        );
    }
}
