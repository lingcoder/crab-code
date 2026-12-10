//! Event translation and state-mutation handlers for the App.
//!
//! Implements the Elm-style reducer half of the TUI: `translate_event`
//! converts incoming `TuiEvent`s to `AppEvent`s, and `apply_event` mutates
//! state in response. Key events still flow through the dedicated `handle_key`
//! path because their interpretation depends on overlay stack, search mode,
//! autocomplete, and current `AppState`.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyModifiers};

use super::App;
use super::state::{
    ActiveToolInfo, AppAction, AppState, ChatMessage, ExitKey, ThinkingState, ToolCallStatus,
};
use crate::components::autocomplete::AutoComplete;
use crate::components::context_collapse::CollapsibleSection;
use crate::components::permission::{PermissionCard, PermissionResponse};
use crate::components::tool_output::ToolOutputEntry;
use crate::event::TuiEvent;
use crate::history::cells::SystemKind;
use crate::keybindings::{Action, KeyContext, ResolveOutcome};
use crate::vim::VimAction;

/// Keep at most the last `n` lines of `s` so an arbitrarily long stream
/// of tool output can never grow the in-progress cell unboundedly.
fn trim_to_last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    if lines.len() <= n {
        return s.to_string();
    }
    lines[lines.len() - n..].join("\n")
}

impl App {
    /// Best-effort text extractor used by the `Message*` actions so Copy /
    /// Edit grab something meaningful regardless of the message variant.
    #[must_use]
    pub(super) fn message_text(msg: &ChatMessage) -> Option<String> {
        match msg {
            ChatMessage::User { text }
            | ChatMessage::Assistant { text, .. }
            | ChatMessage::System { text, .. }
            | ChatMessage::Thinking { text, .. } => Some(text.clone()),
            ChatMessage::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        }
    }

    /// Build the team-browser overlay from the latest roster snapshot the
    /// runner stashed on `App` after the last query.
    ///
    /// The overlay renders the runtime's rows directly — there is no view-model
    /// translation step, so a teammate's role, model, and lifetime cannot drift
    /// from what the runtime actually holds.
    pub(super) fn build_team_browser(&self) -> crate::components::team_browser::TeamBrowserOverlay {
        crate::components::team_browser::TeamBrowserOverlay::new(
            crate::components::team_browser::TeamSnapshot {
                members: self.team_snapshot.members.clone(),
                tasks: self.team_snapshot.tasks.clone(),
            },
        )
    }

    /// Scan recent messages for the most recent tool result whose output
    /// contains unified-diff markers (`--- ` / `+++ ` / `@@`). Returns the
    /// matching output text for `DiffViewerOverlay::from_unified_diff`.
    #[must_use]
    pub(super) fn latest_diff_text(&self) -> Option<String> {
        for msg in self.messages.iter().rev() {
            if let ChatMessage::ToolResult { output, .. } = msg
                && output.contains("\n--- ")
                && output.contains("\n+++ ")
                && output.contains("\n@@")
            {
                return Some(output.clone());
            }
        }
        None
    }

    /// Dequeue the next queued command and prepare the app to submit it.
    ///
    /// Returns `Some(text)` if a command was waiting, `None` if the queue is
    /// empty. When a command is dequeued, the user message is pushed to the
    /// message list and the state transitions back to `Processing`.
    pub fn dequeue_command(&mut self) -> Option<String> {
        let text = self.command_queue.pop()?;
        self.messages.push(ChatMessage::User { text: text.clone() });
        self.state = AppState::Processing;
        self.spinner.start_with_random_verb();
        Some(text)
    }

    /// Restore queued command type-ahead back into the input box, draining the
    /// queue. Queued commands are prepended (oldest first) ahead of whatever
    /// the user has already typed. Used by the idle Esc / Ctrl+C path. No-op
    /// when the queue is empty.
    pub fn restore_queued_input(&mut self) {
        let queued = self.command_queue.drain_all();
        if queued.is_empty() {
            return;
        }
        let mut parts = queued;
        let current = self.input.text();
        if !current.is_empty() {
            parts.push(current);
        }
        self.input.set_text(&parts.join("\n"));
    }

    /// Expand `[Pasted text #N +K lines]` reference tokens back to their stored
    /// originals before the prompt is sent to the model. The transcript and
    /// history keep the collapsed token; only the turn value carries the full
    /// content.
    fn expand_paste_refs(&self, text: &str) -> String {
        self.paste_registry.expand(text)
    }

    /// Undo a just-submitted prompt after a quick user-cancel: drop the
    /// trailing `User` cell (plus an empty assistant placeholder if the cancel
    /// landed mid-stream), put the prompt text back in the input box, and undo
    /// its history entry so Up-arrow does not show it twice.
    pub fn restore_cancelled_prompt(&mut self) {
        let Some(idx) = self
            .messages
            .iter()
            .rposition(|m| matches!(m, ChatMessage::User { .. }))
        else {
            return;
        };
        let ChatMessage::User { text } = self.messages.remove(idx) else {
            return;
        };
        let drop_empty_assistant = matches!(
            self.messages.get(idx),
            Some(ChatMessage::Assistant { text: at, .. }) if at.trim().is_empty()
        );
        if drop_empty_assistant {
            self.messages.remove(idx);
        }
        if self.input_history_list.last() == Some(&text) {
            self.input_history_list.pop();
        }
        self.input.set_text(&text);
    }

    /// Toggle `collapsed` on the last `ToolResult` in the message list.
    pub(super) fn toggle_last_tool_result_collapsed(&mut self) {
        for msg in self.messages.iter_mut().rev() {
            if let ChatMessage::ToolResult { collapsed, .. } = msg {
                *collapsed = !*collapsed;
                return;
            }
        }
    }

    /// Transition the thinking state.
    ///
    /// When `active` is `true`, enters `Thinking` with the current timestamp.
    /// When `false`, transitions from `Thinking` to `ThoughtFor` so the elapsed
    /// duration can be displayed briefly, or resets to `Idle` if not thinking.
    pub fn set_thinking(&mut self, active: bool) {
        if active {
            self.thinking = ThinkingState::Thinking {
                started_at: Instant::now(),
            };
        } else if let ThinkingState::Thinking { started_at } = self.thinking {
            self.thinking = ThinkingState::ThoughtFor {
                duration: started_at.elapsed(),
                finished_at: Instant::now(),
            };
        } else {
            self.thinking = ThinkingState::Idle;
        }
    }

    /// Close out an active thinking phase: transition `Thinking` → `ThoughtFor`
    /// and stamp the elapsed duration onto the most recent `Thinking` cell.
    /// No-op when not currently thinking.
    ///
    /// Called when the first non-thinking artifact of a turn arrives (assistant
    /// text OR a tool call) and at turn completion. Without the tool-call and
    /// completion calls, a turn that thinks and then only emits tool calls (no
    /// text) would leave `thinking` stuck in `Thinking` forever, keeping
    /// [`App::has_active_animation`] true and preventing the loop from idling.
    pub(super) fn finalize_active_thinking(&mut self) {
        if !matches!(self.thinking, ThinkingState::Thinking { .. }) {
            return;
        }
        self.set_thinking(false);
        if let ThinkingState::ThoughtFor { duration, .. } = self.thinking {
            for msg in self.messages.iter_mut().rev() {
                if let ChatMessage::Thinking { duration: d, .. } = msg {
                    *d = Some(duration);
                    break;
                }
            }
        }
    }

    /// Cycle to the next `PromptInputMode`.
    pub fn cycle_input_mode(&mut self) {
        use super::state::PromptInputMode;
        self.input_mode = match self.input_mode {
            PromptInputMode::Prompt => PromptInputMode::Bash,
            PromptInputMode::Bash => PromptInputMode::Prompt,
            // Non-cycleable modes stay put until explicitly cleared
            other => other,
        };
    }

    /// Handle a TUI event and return an action for the outer loop.
    pub fn handle_event(&mut self, event: TuiEvent) -> AppAction {
        // Key events stay on the dedicated `handle_key` path — their
        // interpretation depends on overlay stack, search mode, autocomplete,
        // and `AppState`, which is too much conditional state to model as a
        // pure translator today. Everything else goes through the
        // `translate_event` → `apply_event` pipeline (the Elm-style reducer).
        match event {
            TuiEvent::Key(key) => self.handle_key(key),
            other => {
                let app_events = self.translate_event(&other);
                let mut action = AppAction::None;
                for app_event in app_events {
                    // The translator currently produces at most one `AppEvent`
                    // per `TuiEvent`, but the shape is kept for future growth.
                    // Apply each in order; the last non-`None` action wins.
                    let next = self.apply_event(app_event);
                    if !matches!(next, AppAction::None) {
                        action = next;
                    }
                }
                action
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_key(&mut self, key: crossterm::event::KeyEvent) -> AppAction {
        // Overlay stack gets first priority. Only the topmost overlay sees the
        // key; when it declines (Passthrough, which OverlayStack maps to None)
        // we fall through to the resolver/input section below. active_contexts()
        // already feeds the overlay's contexts into the focus chain, so a
        // passed-through key resolves with topmost-overlay priority.
        if !self.overlay_stack.is_empty()
            && let Some(action) = self.overlay_stack.handle_key(key)
        {
            match action {
                crate::overlay::OverlayAction::Execute(app_event) => {
                    return self.apply_event(app_event);
                }
                crate::overlay::OverlayAction::Consumed
                | crate::overlay::OverlayAction::Dismiss => {
                    return AppAction::None;
                }
                // Mapped to None by OverlayStack::handle_key; the None branch
                // of the let-chain falls through instead of reaching this arm.
                crate::overlay::OverlayAction::Passthrough => {}
            }
        }

        // Search mode intercepts all keys except Esc and Enter
        if self.search.is_active() {
            return self.handle_search_key(key);
        }

        // Check keybinding actions first (global shortcuts + chord bindings).
        //
        // Build the focus chain innermost-first: overlay contexts, then the
        // state-dependent primary context, then `Chat` as the outer fallback
        // (Resolver implicitly appends Global underneath).
        let mut focus_chain = self.overlay_stack.active_contexts();
        let state_ctx = match self.state {
            AppState::Confirming => KeyContext::Permission,
            AppState::Processing | AppState::Initializing => KeyContext::Chat,
            AppState::Idle | AppState::WaitingForInput => KeyContext::Input,
        };
        if !focus_chain.contains(&state_ctx) {
            focus_chain.push(state_ctx);
        }
        if !focus_chain.contains(&KeyContext::Chat) {
            focus_chain.push(KeyContext::Chat);
        }

        let outcome = self.keybindings.feed(key, &focus_chain);
        let resolved_action: Option<Action> = match outcome {
            ResolveOutcome::Action(action) => Some(action),
            ResolveOutcome::PendingChord { .. } => {
                // A chord prefix is in flight; absorb the key and wait for
                // the continuation (or timeout) to come through.
                return AppAction::None;
            }
            ResolveOutcome::Timeout | ResolveOutcome::Unhandled(_) => None,
        };
        if let Some(action) = resolved_action {
            match action {
                Action::Quit => {
                    // When idle with queued type-ahead, Ctrl+C restores the
                    // queue into the input instead of arming exit. Ctrl+D is
                    // excluded so it always quits.
                    if matches!(key.code, KeyCode::Char('c'))
                        && matches!(self.state, AppState::Idle | AppState::WaitingForInput)
                        && !self.command_queue.is_empty()
                    {
                        self.restore_queued_input();
                        return AppAction::None;
                    }
                    let now = Instant::now();
                    let pressed_key = if matches!(key.code, KeyCode::Char('d')) {
                        ExitKey::CtrlD
                    } else {
                        ExitKey::CtrlC
                    };
                    if let Some(last) = self.last_interrupt
                        && now.duration_since(last) < Duration::from_millis(800)
                    {
                        self.should_quit = true;
                        return AppAction::Quit;
                    }
                    self.last_interrupt = Some(now);
                    self.last_interrupt_key = Some(pressed_key);
                    self.input.clear();
                    if self.state == AppState::Confirming {
                        let rejected_ids = self.approval_queue.reject_all();
                        self.spinner.stop();
                        self.state = AppState::Idle;
                        let _ = writeln!(self.content_buffer, "\n[interrupted]");
                        self.messages.push(ChatMessage::System {
                            text: "Interrupted \u{00b7} What should Crab do instead?".into(),
                            kind: SystemKind::Info,
                        });
                        return AppAction::InterruptPermissions { rejected_ids };
                    }
                    if self.state == AppState::Processing {
                        self.spinner.stop();
                        self.state = AppState::Idle;
                        let _ = writeln!(self.content_buffer, "\n[interrupted]");
                        self.messages.push(ChatMessage::System {
                            text: "Interrupted \u{00b7} What should Crab do instead?".into(),
                            kind: SystemKind::Info,
                        });
                        return AppAction::InterruptProcessing;
                    }
                    return AppAction::None;
                }
                // Esc restores queued type-ahead into the input when idle.
                Action::Cancel
                    if matches!(self.state, AppState::Idle | AppState::WaitingForInput)
                        && !self.command_queue.is_empty() =>
                {
                    self.restore_queued_input();
                    return AppAction::None;
                }
                Action::NewSession if self.state != AppState::Confirming => {
                    return AppAction::NewSession;
                }
                Action::ToggleSidebar => {
                    self.sidebar_visible = !self.sidebar_visible;
                    self.session_sidebar.visible = self.sidebar_visible;
                    return AppAction::None;
                }
                Action::ScrollUp if self.state != AppState::Confirming => {
                    self.content_scroll = self.content_scroll.saturating_add(10);
                    let width = self.last_render_width.max(1);
                    let total = crate::history::messages_total_lines(&self.messages, width);
                    self.scroll_anchor = Some(total.saturating_sub(self.content_scroll));
                    return AppAction::None;
                }
                Action::ScrollDown if self.state != AppState::Confirming => {
                    self.content_scroll = self.content_scroll.saturating_sub(10);
                    // Clear anchor when scrolled back to bottom
                    if self.content_scroll == 0 {
                        self.scroll_anchor = None;
                        self.unseen_message_count = 0;
                    }
                    return AppAction::None;
                }
                Action::ScrollHome if self.state != AppState::Confirming => {
                    let width = self.last_render_width.max(1);
                    self.content_scroll =
                        crate::history::messages_total_lines(&self.messages, width);
                    self.scroll_anchor = Some(0);
                    return AppAction::None;
                }
                Action::ScrollEnd if self.state != AppState::Confirming => {
                    self.content_scroll = 0;
                    self.scroll_anchor = None;
                    self.unseen_message_count = 0;
                    return AppAction::None;
                }
                Action::ToggleFold if self.state != AppState::Confirming => {
                    self.tool_outputs.toggle_selected();
                    self.toggle_last_tool_result_collapsed();
                    return AppAction::None;
                }
                Action::CopyCodeBlock if self.state != AppState::Confirming => {
                    self.code_blocks.update(&self.content_buffer);
                    if let Some(text) = self.code_blocks.copy_focused() {
                        match self.clipboard.copy(&text) {
                            Ok(()) => {
                                let _ = write!(
                                    self.content_buffer,
                                    "\n[copied {} bytes to clipboard]",
                                    text.len()
                                );
                            }
                            Err(e) => {
                                let _ = write!(self.content_buffer, "\n[copy failed: {e}]");
                            }
                        }
                    }
                    return AppAction::None;
                }
                Action::Search if self.state != AppState::Confirming => {
                    self.search.activate();
                    return AppAction::None;
                }
                Action::SearchNext if self.state != AppState::Confirming => {
                    self.search.next_match();
                    self.scroll_to_search_match();
                    return AppAction::None;
                }
                Action::SearchPrev if self.state != AppState::Confirming => {
                    self.search.prev_match();
                    self.scroll_to_search_match();
                    return AppAction::None;
                }
                Action::CycleMode if self.state != AppState::Confirming => {
                    // CC cycles: default → acceptEdits → plan → default
                    use crab_core::permission::PermissionMode;
                    self.permission_mode = match self.permission_mode {
                        PermissionMode::Default => PermissionMode::AcceptEdits,
                        PermissionMode::AcceptEdits => PermissionMode::Plan,
                        // All other modes cycle back to Default
                        _ => PermissionMode::Default,
                    };
                    return AppAction::SyncPermissionMode(self.permission_mode);
                }
                // Redraw: handled by outer loop on next frame.
                Action::Redraw => {
                    return AppAction::None;
                }
                Action::HistorySearch if self.state != AppState::Confirming => {
                    let overlay = crate::components::history_search::HistorySearchOverlay::new(
                        self.input_history_list.clone(),
                    );
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                Action::OpenGlobalSearch if self.state != AppState::Confirming => {
                    let overlay = crate::components::global_search::GlobalSearchOverlay::new(
                        self.messages.clone(),
                    );
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                Action::ToggleTranscript if self.state != AppState::Confirming => {
                    let overlay = crate::components::transcript_overlay::TranscriptOverlay::new(
                        &self.messages,
                    );
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                Action::Stash if self.state != AppState::Confirming => {
                    if let Some(stashed) = self.stash.take() {
                        // Restore stashed text
                        let current = self.input.text();
                        if !current.is_empty() {
                            self.stash = Some(current);
                        }
                        self.input.set_text(&stashed);
                    } else if !self.input.is_empty() {
                        // Stash current text
                        self.stash = Some(self.input.text());
                        self.input.set_text("");
                    }
                    return AppAction::None;
                }
                Action::Undo if self.state != AppState::Confirming => {
                    self.input.undo();
                    return AppAction::None;
                }
                Action::Redo if self.state != AppState::Confirming => {
                    self.input.redo();
                    return AppAction::None;
                }
                Action::OpenCommandPalette if self.state != AppState::Confirming => {
                    // The palette is a launcher: it replaces whatever overlay
                    // the chord was typed over instead of stacking on it.
                    self.overlay_stack.pop();
                    let overlay = crate::components::command_palette::CommandPaletteOverlay::new(
                        self.autocomplete.commands().to_vec(),
                    );
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                Action::KillAgents if self.state != AppState::Confirming => {
                    if self.state == AppState::Processing {
                        self.spinner.stop();
                        self.state = AppState::Idle;
                        self.messages.push(ChatMessage::System {
                            text: "[agents killed]".into(),
                            kind: SystemKind::Info,
                        });
                    }
                    return AppAction::None;
                }
                Action::OpenHelp if self.state != AppState::Confirming => {
                    let overlay = crate::components::shortcut_hint::HelpOverlay::new();
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                Action::OpenMemoryBrowser if self.state != AppState::Confirming => {
                    let Some(dir) = self.memory_dir.as_ref() else {
                        self.notifications
                            .warn("Memory directory not configured".to_string());
                        return AppAction::None;
                    };
                    let entries = crate::components::memory_browser::load_memories(dir);
                    let overlay =
                        crate::components::memory_browser::MemoryBrowserOverlay::new(entries);
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                Action::OpenMcpBrowser if self.state != AppState::Confirming => {
                    let Some(registry) = self.tool_registry.as_ref() else {
                        self.notifications
                            .warn("Tool registry not yet initialized".to_string());
                        return AppAction::None;
                    };
                    let servers = crate::components::mcp_browser::load_mcp_servers(registry);
                    let overlay = crate::components::mcp_browser::McpBrowserOverlay::new(servers);
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                Action::OpenDiffViewer if self.state != AppState::Confirming => {
                    let Some(diff_text) = self.latest_diff_text() else {
                        self.notifications
                            .warn("No diff in recent tool output".to_string());
                        return AppAction::None;
                    };
                    let overlay =
                        crate::components::diff_viewer::DiffViewerOverlay::from_unified_diff(
                            &diff_text,
                        );
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                Action::OpenTeamBrowser if self.state != AppState::Confirming => {
                    let overlay = self.build_team_browser();
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                Action::OpenMessageActions if self.state != AppState::Confirming => {
                    // Target the most recent user message; Copy / Edit /
                    // Delete / Rewind all operate on that index.
                    let Some(index) = self
                        .messages
                        .iter()
                        .rposition(|m| matches!(m, ChatMessage::User { .. }))
                    else {
                        self.notifications
                            .warn("No user message to act on".to_string());
                        return AppAction::None;
                    };
                    let overlay =
                        crate::components::message_actions::MessageActionsMenu::new(index);
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                Action::ModelPicker if self.state != AppState::Confirming => {
                    let models = vec![
                        "claude-opus-4-6".to_string(),
                        "claude-sonnet-4-6".to_string(),
                        "claude-haiku-4-5-20251001".to_string(),
                        "gpt-4o".to_string(),
                        "deepseek-chat".to_string(),
                    ];
                    let overlay = crate::components::model_picker::ModelPickerOverlay::new(
                        models,
                        self.model_name.clone(),
                    );
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                Action::ToggleTodos if self.state != AppState::Confirming => {
                    // Toggle todos: show as system message for now
                    self.messages.push(ChatMessage::System {
                        text: "[todos panel toggled]".into(),
                        kind: SystemKind::Info,
                    });
                    return AppAction::None;
                }
                Action::NextSession if self.state != AppState::Confirming => {
                    if let Some(next_id) = self.session_sidebar.next_session_id() {
                        return AppAction::SwitchSession(next_id);
                    }
                    return AppAction::None;
                }
                Action::PrevSession if self.state != AppState::Confirming => {
                    if let Some(prev_id) = self.session_sidebar.prev_session_id() {
                        return AppAction::SwitchSession(prev_id);
                    }
                    return AppAction::None;
                }
                Action::ExternalEditor if self.state != AppState::Confirming => {
                    // Hand the current input text off to the runner. The runner
                    // pauses the EventBroker, spawns `$EDITOR` against a tempfile
                    // seeded with this text, and on exit injects
                    // `AppEvent::ExternalEditorClosed(text)` back into the app.
                    return AppAction::ExternalEditor(self.input.text());
                }
                Action::ToggleVimMode if self.state != AppState::Confirming => {
                    self.vim.toggle();
                    let label = if self.vim.is_enabled() { "ON" } else { "OFF" };
                    self.messages.push(ChatMessage::System {
                        text: format!("[vim mode {label}]"),
                        kind: SystemKind::Info,
                    });
                    return AppAction::None;
                }
                Action::ImagePaste if self.state != AppState::Confirming => {
                    self.messages.push(ChatMessage::System {
                        text: "[image paste: clipboard image not available]".into(),
                        kind: SystemKind::Info,
                    });
                    return AppAction::None;
                }
                Action::EnterSelectionMode if self.state != AppState::Confirming => {
                    if self.messages.is_empty() {
                        self.notifications.warn("No messages to select".to_string());
                        return AppAction::None;
                    }
                    let overlay = crate::components::message_selector::MessageSelectorOverlay::new(
                        self.messages.clone(),
                    );
                    self.overlay_stack.push(Box::new(overlay));
                    return AppAction::None;
                }
                _ => {} // Fall through for non-matching states
            }
        }

        // An open overlay owns the keyboard: keys it passed through that did
        // not resolve to an action must not leak into the input box.
        if !self.overlay_stack.is_empty() {
            return AppAction::None;
        }

        // Ctrl+F activates in-conversation search
        if key.code == KeyCode::Char('f')
            && key.modifiers == KeyModifiers::CONTROL
            && self.state != AppState::Confirming
        {
            self.search.activate();
            return AppAction::None;
        }

        // 'y' key copies focused code block when idle and input is empty
        if self.state == AppState::Idle
            && key.code == KeyCode::Char('y')
            && key.modifiers.is_empty()
            && self.input.is_empty()
        {
            self.code_blocks.update(&self.content_buffer);
            if let Some(text) = self.code_blocks.copy_focused() {
                match self.clipboard.copy(&text) {
                    Ok(()) => {
                        let _ = write!(
                            self.content_buffer,
                            "\n[copied {} bytes to clipboard]",
                            text.len()
                        );
                    }
                    Err(e) => {
                        let _ = write!(self.content_buffer, "\n[copy failed: {e}]");
                    }
                }
            }
            return AppAction::None;
        }

        // Enter toggles fold when idle, input is empty, and there are tool outputs
        if self.state == AppState::Idle
            && key.code == KeyCode::Enter
            && key.modifiers.is_empty()
            && self.input.is_empty()
            && !self.tool_outputs.is_empty()
        {
            self.tool_outputs.toggle_selected();
            self.toggle_last_tool_result_collapsed();
            return AppAction::None;
        }

        match self.state {
            AppState::Confirming => self.handle_confirming_key(key),
            AppState::Initializing => AppAction::None,
            AppState::Processing => self.handle_processing_key(key),
            AppState::Idle | AppState::WaitingForInput => {
                // Switch to WaitingForInput on first keystroke
                if self.state == AppState::Idle {
                    self.state = AppState::WaitingForInput;
                }

                // Reset scroll to bottom on new input
                self.content_scroll = 0;
                self.scroll_anchor = None;
                self.unseen_message_count = 0;

                // ── Autocomplete popup is active ──
                if self.autocomplete.is_active() {
                    match key.code {
                        KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                            self.autocomplete.prev();
                            return AppAction::None;
                        }
                        KeyCode::Tab | KeyCode::Down => {
                            self.autocomplete.next();
                            return AppAction::None;
                        }
                        KeyCode::Up => {
                            self.autocomplete.prev();
                            return AppAction::None;
                        }
                        KeyCode::Enter => {
                            let text = self.input.text();
                            let (_, col) = self.input.cursor();
                            let is_slash = AutoComplete::detect_context(&text, col)
                                == crate::components::autocomplete::CompletionContext::SlashCommand;
                            if let Some((token, replacement)) = self.autocomplete.accept() {
                                let new_text = text.replacen(&token, &replacement, 1);
                                self.input.set_text(&new_text);
                            }
                            if !is_slash {
                                return AppAction::None;
                            }
                        }
                        KeyCode::Esc => {
                            self.autocomplete.dismiss();
                            return AppAction::None;
                        }
                        _ => {
                            // Any other key dismisses autocomplete and falls through
                            self.autocomplete.dismiss();
                        }
                    }
                }

                // ── Tab triggers autocomplete ──
                if key.code == KeyCode::Tab && !self.input.is_empty() {
                    let text = self.input.text();
                    let (_, col) = self.input.cursor();
                    let count = self.autocomplete.complete(&text, col);
                    if count > 0 {
                        return AppAction::None;
                    }
                    // No completions — fall through (don't insert tab)
                    return AppAction::None;
                }

                // Enter (without shift) submits
                if key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::SHIFT) {
                    if !self.input.is_empty() {
                        let text = self.input.submit();
                        return self.submit_line(text);
                    }
                    return AppAction::None;
                }

                if self.vim.is_enabled() {
                    match self.vim.handle_key(key, &mut self.input) {
                        VimAction::Consumed => {}
                        VimAction::Submit => {
                            if !self.input.is_empty() {
                                let text = self.input.submit();
                                return self.submit_line(text);
                            }
                        }
                        VimAction::Ignored => {
                            self.input.handle_key(key);
                            self.note_input_keystroke();
                        }
                    }
                } else {
                    self.input.handle_key(key);
                    self.note_input_keystroke();
                }

                // Auto-trigger slash command completion as the user types
                self.try_auto_complete();

                AppAction::None
            }
        }
    }

    fn try_auto_complete(&mut self) {
        use crate::components::autocomplete::CompletionContext;
        let text = self.input.text();
        let (_, col) = self.input.cursor();
        match AutoComplete::detect_context(&text, col) {
            CompletionContext::SlashCommand => {
                self.autocomplete.complete(&text, col);
            }
            CompletionContext::AtMention => {
                let names = self
                    .team_snapshot
                    .members
                    .iter()
                    .map(|m| m.name.clone())
                    .collect();
                self.autocomplete.set_members(names);
                self.autocomplete.complete(&text, col);
            }
            _ => self.autocomplete.dismiss(),
        }
    }

    /// Handle keystrokes in search mode.
    ///
    /// Search stays active across Enter so the user can cycle through every
    /// match without re-triggering Ctrl+F: Enter advances to the next match,
    /// Shift+Enter steps back, and only Esc leaves search mode. The current
    /// position and total are surfaced live by `render_search_bar`.
    fn handle_search_key(&mut self, key: crossterm::event::KeyEvent) -> AppAction {
        match key.code {
            KeyCode::Esc => {
                self.search.deactivate();
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.search.prev_match();
                self.scroll_to_search_match();
            }
            KeyCode::Enter => {
                self.search.next_match();
                self.scroll_to_search_match();
            }
            KeyCode::Backspace => {
                self.search.pop_char();
                self.search.search(&self.content_buffer);
            }
            KeyCode::Char(c)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                self.search.push_char(c);
                self.search.search(&self.content_buffer);
            }
            _ => {}
        }
        AppAction::None
    }

    /// Handle keystrokes while the agent is processing.
    ///
    /// The user can type ahead and press Enter to queue commands.
    /// Queued commands are auto-submitted after the current turn finishes.
    fn handle_processing_key(&mut self, key: crossterm::event::KeyEvent) -> AppAction {
        if key.code == KeyCode::Enter && !key.modifiers.contains(KeyModifiers::SHIFT) {
            if !self.input.is_empty() {
                let text = self.input.submit();
                return self.queue_line(text);
            }
            return AppAction::None;
        }
        self.input.handle_key(key);
        self.note_input_keystroke();
        AppAction::None
    }

    /// Close out a tool call the user declined at the permission prompt. The
    /// result text is model-facing, so no result cell is shown; the
    /// `ToolRejected` line pushed when the prompt was answered is the signal,
    /// and one is added here only if it is missing.
    fn finish_rejected_tool(
        &mut self,
        id: &str,
        tool_name: &str,
        tool_input: Option<&serde_json::Value>,
    ) {
        self.messages.retain(
            |m| !matches!(m, ChatMessage::ToolProgress { tool_use_id, .. } if tool_use_id == id),
        );
        let use_idx = self
            .messages
            .iter()
            .rposition(|m| matches!(m, ChatMessage::ToolUse { id: cell_id, .. } if cell_id == id));
        if let Some(ChatMessage::ToolUse { status, .. }) =
            use_idx.and_then(|i| self.messages.get_mut(i))
        {
            *status = ToolCallStatus::Error;
        }
        let since = use_idx.map_or(self.messages.len().saturating_sub(1), |i| i + 1);
        let already_shown = self.messages[since..]
            .iter()
            .any(|m| matches!(m, ChatMessage::ToolRejected { .. }));
        if already_shown {
            return;
        }
        let input = tool_input.unwrap_or(&serde_json::Value::Null);
        let tool_ref = self
            .tool_registry
            .as_ref()
            .and_then(|reg| reg.get(tool_name));
        let summary = tool_ref
            .and_then(|tool| tool.format_rejected_summary(input))
            .unwrap_or_else(|| format!("{tool_name} rejected"));
        let display = tool_ref.and_then(|tool| tool.format_rejected(input));
        self.messages.push(ChatMessage::ToolRejected {
            tool_name: tool_name.to_string(),
            summary,
            display,
        });
    }

    /// Submit a finished input line as a new turn. History and transcript
    /// keep the collapsed paste token; the turn receives the expanded text.
    fn submit_line(&mut self, text: String) -> AppAction {
        let expanded = self.expand_paste_refs(&text);
        self.input_history_list.push(text.clone());
        self.messages.push(ChatMessage::User { text });
        self.state = AppState::Processing;
        self.spinner.start_with_random_verb();
        AppAction::Submit(expanded)
    }

    /// Queue a line submitted while a turn is still running.
    fn queue_line(&mut self, text: String) -> AppAction {
        let expanded = self.expand_paste_refs(&text);
        self.input_history_list.push(text);
        self.command_queue.push(expanded);
        // Abort only when every in-flight tool is interruptible; the
        // runner then dequeues this message immediately instead of
        // after the turn finishes on its own.
        if !self.active_tools.is_empty() && self.active_tools.values().all(|t| t.interruptible) {
            return AppAction::InterruptProcessing;
        }
        self.notifications
            .info(format!("Queued ({} pending)", self.command_queue.len()));
        AppAction::None
    }

    /// Scroll content to show the current search match.
    fn scroll_to_search_match(&mut self) {
        if let Some(m) = self.search.current() {
            let total_lines = self.content_buffer.lines().count();
            let from_bottom = total_lines.saturating_sub(m.line + 1);
            self.content_scroll = from_bottom;
        }
    }

    fn handle_confirming_key(&mut self, key: crossterm::event::KeyEvent) -> AppAction {
        // Ctrl+E / Ctrl+D toggle the current pending approval's explanation / debug panels.
        if key.modifiers == KeyModifiers::CONTROL {
            match key.code {
                KeyCode::Char('e') => {
                    if let Some(current) = self.approval_queue.current_mut() {
                        current.toggle_explanation();
                    }
                    return AppAction::None;
                }
                KeyCode::Char('d') => {
                    if let Some(current) = self.approval_queue.current_mut() {
                        current.toggle_debug();
                    }
                    return AppAction::None;
                }
                _ => {}
            }
        }

        let current_info = self
            .approval_queue
            .current()
            .map(|pa| (pa.card.kind.grant_key(), pa.card.rejection_summary()));

        if let Some((request_id, response)) = self.approval_queue.handle_key(key.code) {
            let allowed = response.is_allow();
            let feedback = response.feedback().map(str::to_string);
            if response == PermissionResponse::AllowAlways
                && let Some((ref grant_name, _)) = current_info
            {
                self.session_grants.insert(grant_name.clone());
                self.persist_grant(grant_name);
            }
            let rejection_info = current_info.map(|(_, ri)| ri);
            if !allowed && let Some((tool_name, summary)) = rejection_info {
                let tool_input = self
                    .active_tools
                    .values()
                    .find(|info| info.name == tool_name)
                    .map(|info| &info.input);
                let display = self
                    .tool_registry
                    .as_ref()
                    .and_then(|reg| reg.get(&tool_name))
                    .and_then(|tool| {
                        tool.format_rejected(tool_input.unwrap_or(&serde_json::Value::Null))
                    });
                self.messages.push(ChatMessage::ToolRejected {
                    tool_name,
                    summary,
                    display,
                });
                if let Some(ref note) = feedback {
                    self.messages.push(ChatMessage::User {
                        text: format!("(feedback) {note}"),
                    });
                }
            }
            if self.approval_queue.is_empty() {
                self.state = AppState::Processing;
            }
            return AppAction::PermissionResponse {
                request_id,
                allowed,
                feedback,
            };
        }
        AppAction::None
    }

    /// Translate a `TuiEvent` into zero or more `AppEvent`s.
    ///
    /// Pure translation — no state mutation, no registry lookups. Registry-
    /// dependent work (tool result formatting, summary rendering) is done in
    /// `apply_event` instead, where `&mut self` gives access to both state
    /// and `tool_registry`.
    ///
    /// Key events (`TuiEvent::Key`) are NOT translated here — they go through
    /// `handle_key` directly because their interpretation depends on complex
    /// state (overlay stack, search mode, autocomplete, `AppState`). A later
    /// task will migrate key routing to `AppEvent` too.
    #[allow(clippy::unused_self)]
    pub fn translate_event(&self, event: &TuiEvent) -> Vec<crate::app_event::AppEvent> {
        use crate::app_event::AppEvent;
        use crab_core::event::Event;

        match event {
            TuiEvent::Tick => vec![AppEvent::Tick],
            TuiEvent::Resize { width, height } => vec![AppEvent::Resize(*width, *height)],
            TuiEvent::Paste(text) => vec![AppEvent::Paste(text.clone())],
            TuiEvent::Key(_) => Vec::new(),
            TuiEvent::Agent {
                event: agent_event, ..
            } => match agent_event {
                Event::ContentDelta { index, delta } => {
                    // Skip tool-argument content blocks (indices >= TOOL_ARG_INDEX_BASE)
                    // to avoid leaking raw tool-call JSON into the assistant message.
                    // See `crab_core::event::TOOL_ARG_INDEX_BASE` for background.
                    if *index >= crab_core::event::TOOL_ARG_INDEX_BASE {
                        Vec::new()
                    } else {
                        vec![AppEvent::ContentAppend(delta.clone())]
                    }
                }
                Event::MessageEnd { usage, .. } => {
                    vec![AppEvent::MessageComplete {
                        input_tokens: usage.input_tokens,
                        output_tokens: usage.output_tokens,
                    }]
                }
                Event::ToolUseStart { id, name, input } => {
                    vec![AppEvent::ToolStart {
                        id: id.clone(),
                        name: name.clone(),
                        input: input.clone(),
                    }]
                }
                Event::ToolProgress { id, progress } => {
                    vec![AppEvent::ToolProgress {
                        id: id.clone(),
                        progress: progress.clone(),
                    }]
                }
                Event::ToolOutputDelta { id, delta } => {
                    vec![AppEvent::ToolOutputDelta {
                        id: id.clone(),
                        delta: delta.clone(),
                    }]
                }
                Event::ToolResult { id, output } => {
                    vec![AppEvent::ToolFinished {
                        id: id.clone(),
                        output: output.clone(),
                    }]
                }
                Event::PermissionRequest {
                    request_id,
                    tool_name,
                    input_summary,
                    tool_input,
                } => {
                    vec![AppEvent::PermissionRequested {
                        request_id: request_id.clone(),
                        tool_name: tool_name.clone(),
                        summary: input_summary.clone(),
                        tool_input: tool_input.clone(),
                    }]
                }
                Event::CompactStart { strategy, .. } => {
                    vec![AppEvent::CompactStart {
                        strategy: strategy.clone(),
                    }]
                }
                Event::CompactEnd {
                    after_tokens,
                    removed_messages,
                } => {
                    vec![AppEvent::CompactEnd {
                        after_tokens: *after_tokens,
                        removed_messages: *removed_messages,
                    }]
                }
                Event::TokenWarning {
                    usage_pct,
                    used,
                    limit,
                } => {
                    vec![AppEvent::TokenWarning {
                        usage_pct: f64::from(*usage_pct),
                        used: *used,
                        limit: *limit,
                    }]
                }
                Event::SessionSaved { session_id } => {
                    vec![AppEvent::SessionSaved {
                        session_id: session_id.clone(),
                    }]
                }
                Event::SessionResumed {
                    session_id,
                    message_count,
                } => {
                    vec![AppEvent::SessionResumed {
                        session_id: session_id.clone(),
                        message_count: *message_count,
                    }]
                }
                Event::Notice { kind, message } => {
                    vec![AppEvent::Notice {
                        kind: *kind,
                        message: message.clone(),
                    }]
                }
                Event::Error { message } => {
                    vec![AppEvent::AgentError(message.clone())]
                }
                Event::StreamAborted { reason } => {
                    vec![AppEvent::StreamAborted {
                        reason: reason.clone(),
                    }]
                }
                Event::ThinkingDelta { delta, .. } => {
                    vec![AppEvent::ThinkingAppend(delta.clone())]
                }
                // Events with no TUI representation today — dropped silently.
                // Candidates for future AppEvent variants:
                //   TurnStart, MessageStart,
                //   ToolUseInput, PermissionResponse,
                //   MemoryLoaded, MemorySaved,
                //   AgentWorkerStarted, AgentWorkerCompleted
                _ => Vec::new(),
            },
        }
    }

    /// Apply a single `AppEvent` to mutate state and optionally produce an `AppAction`.
    ///
    /// This is the state-mutation half of the event bus pattern.
    ///
    /// `#[allow(clippy::match_same_arms)]`: the no-op catch-all legitimately
    /// groups many unrelated variants under a single `AppAction::None` return
    /// (pending key-event migration). Clippy's suggestion to merge them with
    /// `Redraw` would erase the semantic distinction between "genuine no-op"
    /// and "not yet wired up", which is load-bearing for the WHY comments.
    #[allow(clippy::match_same_arms)]
    pub fn apply_event(&mut self, event: crate::app_event::AppEvent) -> AppAction {
        use crate::app_event::AppEvent;
        match event {
            AppEvent::Tick => {
                self.spinner.tick();
                self.notifications.tick();
                // Expire an armed chord prefix once its deadline passes so a
                // half-entered chord (e.g. Ctrl+K) does not stay armed forever
                // and the bottom-bar hint clears. The Timeout outcome only
                // clears hint state, so the result is discarded.
                let _ = self.keybindings.tick();
                if let ThinkingState::ThoughtFor { finished_at, .. } = self.thinking
                    && finished_at.elapsed() >= ThinkingState::DISPLAY_DURATION
                {
                    self.thinking = ThinkingState::Idle;
                }
                if !self.is_input_suppressing() {
                    self.promote_suppressed_permissions();
                }
                AppAction::None
            }
            AppEvent::Resize(..) => AppAction::None,
            AppEvent::ContentAppend(delta) => {
                self.finalize_active_thinking();
                if let Some(ChatMessage::Assistant {
                    text, streaming, ..
                }) = self.messages.last_mut()
                {
                    text.push_str(&delta);
                    *streaming = true;
                } else {
                    self.messages.push(ChatMessage::Assistant {
                        text: delta.clone(),
                        committed_lines: 0,
                        streaming: true,
                    });
                }
                // Mirror the delta into `content_buffer` so the legacy
                // flat-string readers still see it. After #13 the render
                // path iterates `self.messages` directly, but Ctrl+F search,
                // Ctrl+Y code-block copy, and the scroll-anchor math at
                // app.rs:399/701/994 still read `content_buffer`. Until
                // ticket #27 rewrites those read sites to iterate
                // `self.messages`, this mirror keeps those features alive.
                // Tracked by `apply_event_content_append_mirrors_into_content_buffer`.
                self.content_buffer.push_str(&delta);
                if self.scroll_anchor.is_some() {
                    let new_lines = delta.chars().filter(|&c| c == '\n').count();
                    self.unseen_message_count =
                        self.unseen_message_count.saturating_add(new_lines.max(1));
                } else {
                    self.content_scroll = 0;
                }
                self.spinner.response_tokens += (delta.len() as u64).div_ceil(4);
                AppAction::None
            }
            AppEvent::ToolStart { id, name, input } => {
                // A tool call is the first non-thinking artifact of a tool-only
                // turn; close out thinking here so it doesn't stay active with
                // no assistant text to trigger the `ContentAppend` transition.
                self.finalize_active_thinking();
                let tool_ref = self
                    .tool_registry
                    .as_ref()
                    .and_then(|reg| reg.get(&name));
                let summary = tool_ref.and_then(|t| t.format_use_summary(&input));
                let color = tool_ref.map(|t| t.display_color());
                // Unknown tools default to interruptible.
                let interruptible = tool_ref.is_none_or(|t| t.is_interruptible());
                let is_read_only = tool_ref.is_some_and(|t| t.is_read_only());
                let collapsed_label = tool_ref.and_then(|t| t.collapsed_group_label());
                self.messages.push(ChatMessage::ToolUse {
                    id: id.clone(),
                    name: name.clone(),
                    summary,
                    color,
                    is_read_only,
                    status: ToolCallStatus::Running,
                    collapsed_label,
                });
                self.active_tools.insert(
                    id,
                    ActiveToolInfo {
                        name: name.clone(),
                        input,
                        progress: None,
                        interruptible,
                    },
                );
                self.spinner.set_message(format!("Running {name}…"));
                if self.processing_start.is_none() {
                    self.processing_start = Some(Instant::now());
                }
                AppAction::None
            }
            AppEvent::ToolProgress { id, progress } => {
                if let Some(info) = self.active_tools.get_mut(&id) {
                    info.progress = Some(progress);
                }
                AppAction::None
            }
            AppEvent::ToolOutputDelta { id, delta } => {
                let info = self.active_tools.get(&id);
                let tool_name = info.map_or_else(|| "tool".to_string(), |i| i.name.clone());
                let started_at = self.processing_start;
                let added_lines = delta.matches('\n').count().max(1);

                // Update this tool's live progress cell by id wherever it sits,
                // not just when it is the last message — otherwise interleaved
                // output from a concurrent tool orphans this one's cell and
                // spawns a duplicate.
                let existing = self.messages.iter_mut().rev().find(|m| {
                    matches!(m, ChatMessage::ToolProgress { tool_use_id, .. } if *tool_use_id == id)
                });
                if let Some(ChatMessage::ToolProgress {
                    tail_output,
                    total_lines,
                    elapsed_secs,
                    ..
                }) = existing
                {
                    tail_output.push_str(&delta);
                    *tail_output = trim_to_last_lines(tail_output, 20);
                    *total_lines = total_lines.saturating_add(added_lines);
                    *elapsed_secs = started_at.map_or(*elapsed_secs, |t| t.elapsed().as_secs_f64());
                    return AppAction::None;
                }

                self.messages.push(ChatMessage::ToolProgress {
                    tool_use_id: id,
                    tool_name,
                    tail_output: trim_to_last_lines(&delta, 20),
                    total_lines: added_lines,
                    elapsed_secs: started_at.map_or(0.0, |t| t.elapsed().as_secs_f64()),
                });
                AppAction::None
            }
            AppEvent::ToolFinished { id, output } => {
                let removed = self.active_tools.remove(&id);
                let tool_name = removed
                    .as_ref()
                    .map_or_default(|info| info.name.clone());
                let tool_input = removed.map(|info| info.input);
                self.spinner.clear_override();
                if crab_tools::executor::is_user_rejection(&output) {
                    self.finish_rejected_tool(&id, &tool_name, tool_input.as_ref());
                    return AppAction::None;
                }
                let tool_ref = self
                    .tool_registry
                    .as_ref()
                    .and_then(|reg| reg.get(&tool_name));
                let display = if output.is_error {
                    let input = tool_input.as_ref().unwrap_or(&serde_json::Value::Null);
                    tool_ref
                        .and_then(|tool| tool.format_error(&output, input))
                        .or_else(|| tool_ref.and_then(|tool| tool.format_result(&output)))
                } else {
                    tool_ref.and_then(|tool| tool.format_result(&output))
                };
                let text = output.text();
                let is_error = output.is_error;
                let collapsed = tool_ref.is_some_and(|t| t.is_result_collapsible(&output));
                let is_read_only = tool_ref.is_some_and(|t| t.is_read_only());
                let result_msg = ChatMessage::ToolResult {
                    tool_name: tool_name.clone(),
                    output: text.clone(),
                    is_error,
                    display,
                    collapsed,
                    is_read_only,
                };
                // If a `ToolProgress` cell for this tool is still showing, swap
                // it in place for the final result — located by id anywhere in
                // the list, so a concurrent tool's progress cell at the tail
                // can't hijack the replacement and leave this one orphaned.
                let progress_idx = self.messages.iter().rposition(|m| {
                    matches!(m, ChatMessage::ToolProgress { tool_use_id, .. } if *tool_use_id == id)
                });
                if let Some(pi) = progress_idx {
                    self.messages[pi] = result_msg;
                } else {
                    self.messages.push(result_msg);
                }
                // Color the matching ToolUse card's status dot, keyed by id so
                // a second call to the same tool in the turn isn't mis-targeted.
                let final_status = if is_error {
                    ToolCallStatus::Error
                } else {
                    ToolCallStatus::Success
                };
                for msg in self.messages.iter_mut().rev() {
                    if let ChatMessage::ToolUse {
                        id: cell_id,
                        status,
                        ..
                    } = msg
                        && *cell_id == id
                    {
                        *status = final_status;
                        break;
                    }
                }
                self.tool_outputs
                    .push(ToolOutputEntry::new(&tool_name, text.clone(), is_error));
                if is_error {
                    let mut section =
                        CollapsibleSection::new(format!("Tool error: {tool_name}"), text);
                    section.collapsed = true;
                    self.context_collapse.push_section(section);
                } else if text.lines().count() > 5 {
                    let mut section =
                        CollapsibleSection::new(format!("Tool output: {tool_name}"), text);
                    section.collapsed = true;
                    self.context_collapse.push_section(section);
                }
                AppAction::None
            }
            AppEvent::MessageComplete {
                input_tokens,
                output_tokens,
            } => {
                self.spinner.stop();
                self.active_tools.clear();
                self.state = AppState::Idle;
                self.clear_streaming_assistant_flag();
                // Turn is over: close out any thinking phase a tool-only turn
                // left active, so the loop can idle instead of ticking forever.
                self.finalize_active_thinking();
                self.total_input_tokens += input_tokens;
                self.total_output_tokens += output_tokens;
                if let Some(start) = self.processing_start.take()
                    && start.elapsed() > Duration::from_secs(10)
                {
                    crate::terminal_notify::notify("Crab Code", "Task completed");
                }
                AppAction::None
            }
            AppEvent::AgentError(message) => {
                self.spinner.stop();
                self.active_tools.clear();
                self.state = AppState::Idle;
                self.clear_streaming_assistant_flag();
                // Fatal end of turn: drop any active thinking phase so it can't
                // keep `has_active_animation` true while idle.
                self.thinking = ThinkingState::Idle;
                self.processing_start = None;
                let (text, kind) = crate::error_messages::classify_error(&message);
                self.messages.push(ChatMessage::System { text, kind });
                self.notifications.error(&message);
                crate::terminal_notify::notify("Crab Code", "Agent error");
                AppAction::None
            }
            AppEvent::Notice { message, .. } => {
                // Non-fatal progress (retry / model fallback / prompt-compaction
                // / output-truncation recovery). Unlike `AgentError`, this keeps
                // the spinner running and stays in `Processing`; it only appends
                // an inline dim status line, mirroring Claude Code's inline
                // api-error row. No fatal toast, no desktop notification, no
                // transition to Idle — so a subsequent `ContentAppend` from the
                // recovered stream flows on without the turn appearing frozen.
                self.messages.push(ChatMessage::System {
                    text: message,
                    kind: SystemKind::Info,
                });
                AppAction::None
            }
            AppEvent::StreamAborted { reason } => {
                if matches!(self.messages.last(), Some(ChatMessage::Assistant { .. })) {
                    self.messages.pop();
                }
                // An empty reason means a paired `Notice` already carried the
                // user-facing message; skip the redundant toast.
                if !reason.is_empty() {
                    self.notifications.warn(reason);
                }
                AppAction::None
            }
            AppEvent::PermissionRequested {
                request_id,
                tool_name,
                summary,
                tool_input,
            } => {
                // Build the card up front so the grant check uses the same
                // scoped key (`Bash:git`, `WebFetch:host`, …) that AllowAlways
                // stored — the incoming event's raw tool name is not enough.
                let card =
                    PermissionCard::from_event(&tool_name, &summary, request_id.clone(), &tool_input);
                if self.session_grants.contains(&card.kind.grant_key()) {
                    AppAction::PermissionResponse {
                        request_id,
                        allowed: true,
                        feedback: None,
                    }
                } else if self.is_input_suppressing() {
                    // Hold the card back while the user is typing so a stray
                    // key cannot answer a prompt they have not read; a Tick
                    // promotes it once the window elapses.
                    self.pending_suppressed.push(card);
                    AppAction::None
                } else {
                    self.state = AppState::Confirming;
                    self.approval_queue.push(card);
                    AppAction::None
                }
            }
            AppEvent::ScrollUp(n) => {
                self.content_scroll = self.content_scroll.saturating_add(n as usize);
                let width = self.last_render_width.max(1);
                let total = crate::history::messages_total_lines(&self.messages, width);
                self.scroll_anchor = Some(total.saturating_sub(self.content_scroll));
                AppAction::None
            }
            AppEvent::ScrollDown(n) => {
                self.content_scroll = self.content_scroll.saturating_sub(n as usize);
                if self.content_scroll == 0 {
                    self.scroll_anchor = None;
                    self.unseen_message_count = 0;
                }
                AppAction::None
            }
            AppEvent::ScrollToBottom => {
                self.content_scroll = 0;
                self.scroll_anchor = None;
                self.unseen_message_count = 0;
                AppAction::None
            }
            AppEvent::ToggleSidebar => {
                self.sidebar_visible = !self.sidebar_visible;
                self.session_sidebar.visible = self.sidebar_visible;
                AppAction::None
            }
            AppEvent::ToggleFold => {
                self.tool_outputs.toggle_selected();
                self.toggle_last_tool_result_collapsed();
                AppAction::None
            }
            AppEvent::CyclePermissionMode => {
                use crab_core::permission::PermissionMode;
                self.permission_mode = match self.permission_mode {
                    PermissionMode::Default => PermissionMode::AcceptEdits,
                    PermissionMode::AcceptEdits => PermissionMode::Plan,
                    _ => PermissionMode::Default,
                };
                AppAction::SyncPermissionMode(self.permission_mode)
            }
            AppEvent::OpenSearch => {
                self.search.activate();
                AppAction::None
            }
            AppEvent::CloseSearch => {
                self.search.deactivate();
                AppAction::None
            }
            AppEvent::NewSession => AppAction::NewSession,
            AppEvent::SwitchSession(id) => AppAction::SwitchSession(id),
            AppEvent::SwitchModel(model) => {
                self.messages.push(ChatMessage::System {
                    text: format!("[model switched to {model}]"),
                    kind: SystemKind::Info,
                });
                self.model_name.clone_from(&model);
                AppAction::SyncModel(model)
            }
            AppEvent::Quit => {
                self.should_quit = true;
                AppAction::Quit
            }
            AppEvent::CompactStart { .. } => {
                AppAction::None
            }
            AppEvent::CompactEnd {
                after_tokens,
                removed_messages,
            } => {
                self.messages.push(ChatMessage::CompactBoundary {
                    strategy: "summary".into(),
                    after_tokens,
                    removed_messages,
                });
                self.notifications.success("Context compacted");
                AppAction::None
            }
            AppEvent::TokenWarning {
                usage_pct,
                used,
                limit,
            } => {
                self.messages.push(ChatMessage::System {
                    text: format!("Token usage {:.0}% ({used}/{limit})", usage_pct * 100.0),
            kind: SystemKind::Info,
                });
                AppAction::None
            }
            AppEvent::SessionSaved { session_id } => {
                self.messages.push(ChatMessage::System {
                    text: format!("Session saved: {session_id}"),
            kind: SystemKind::Info,
                });
                AppAction::None
            }
            AppEvent::SessionResumed {
                session_id,
                message_count,
            } => {
                self.messages.push(ChatMessage::System {
                    text: format!("Resumed {session_id} ({message_count} messages)"),
            kind: SystemKind::Info,
                });
                AppAction::None
            }
            AppEvent::ThinkingChanged { active } => {
                self.set_thinking(active);
                if !active {
                    let dur = if let ThinkingState::ThoughtFor { duration, .. } = &self.thinking {
                        Some(*duration)
                    } else {
                        None
                    };
                    if let Some(dur) = dur {
                        for msg in self.messages.iter_mut().rev() {
                            if let ChatMessage::Thinking { duration: d, .. } = msg {
                                *d = Some(dur);
                                break;
                            }
                        }
                    }
                }
                AppAction::None
            }
            AppEvent::ThinkingAppend(delta) => {
                // Match Claude Code / codex: thinking deltas update the
                // transient spinner/status indicator only and never enter
                // the persistent transcript. Set CRAB_SHOW_THINKING=1 to
                // opt back into the inline ThinkingCell view.
                if !matches!(self.thinking, ThinkingState::Thinking { .. }) {
                    self.set_thinking(true);
                }
                if super::thinking_transcript_enabled() {
                    if let Some(ChatMessage::Thinking { text, .. }) = self.messages.last_mut() {
                        text.push_str(&delta);
                    } else {
                        self.messages.push(ChatMessage::Thinking {
                            text: delta,
                            collapsed: true,
                            duration: None,
                        });
                    }
                }
                AppAction::None
            }
            // Both variants replace the input box contents outright; they
            // differ only in provenance (history-search pick vs. external
            // editor result) which does not matter at the state-mutation layer.
            AppEvent::InputSubmit(text) => {
                self.overlay_stack.pop();
                self.input.push_history(text.clone());
                if self.state == AppState::Processing {
                    self.queue_line(text)
                } else {
                    self.submit_line(text)
                }
            }
            AppEvent::InsertInputText(text) | AppEvent::ExternalEditorClosed(text) => {
                self.input.set_text(&text);
                AppAction::None
            }
            // Bracketed paste: insert at cursor regardless of AppState so the
            // Processing-state command-queue type-ahead works too.
            AppEvent::Paste(text) => {
                // Collapse a large paste into a reference token so the input
                // box stays compact; expand it back at submit.
                if text.lines().count() >= super::PASTE_COLLAPSE_MIN_LINES {
                    let token = self.paste_registry.store(text);
                    self.input.insert_text(&token);
                } else {
                    self.input.insert_text(&text);
                }
                self.note_input_keystroke();
                AppAction::None
            }
            // Genuine no-op: the renderer always draws on the next frame, so
            // there is no state to mutate here. Kept as an explicit variant
            // so key bindings can still emit it as a signal.
            AppEvent::Redraw => AppAction::None,

            AppEvent::TrustAccepted { project_path } => {
                self.overlay_stack.pop();
                match persist_trust_accepted(&project_path) {
                    Ok(is_first_time) => {
                        if is_first_time {
                            // Signal runner to fire the Setup hook so
                            // project-level one-shot setup can run.
                            return AppAction::FireSetupHook { project_path };
                        }
                    }
                    Err(e) => self
                        .notifications
                        .warn(format!("Failed to save trust state: {e}")),
                }
                AppAction::None
            }
            AppEvent::TrustDenied => {
                self.overlay_stack.pop();
                self.notifications
                    .warn("Project settings skipped (bare mode)".to_string());
                AppAction::None
            }
            AppEvent::SettingsReloaded { warnings } => {
                if warnings.is_empty() {
                    self.notifications.success("Settings reloaded");
                } else {
                    for w in &warnings {
                        self.notifications.warn(w.clone());
                    }
                    self.notifications.info("Settings reloaded with warnings");
                }
                AppAction::None
            }
            AppEvent::SkillsReloaded { count } => {
                self.notifications
                    .info(format!("Skills reloaded ({count} discovered)"));
                AppAction::None
            }

            AppEvent::MessageCopy { index } => {
                if let Some(text) = self.messages.get(index).and_then(Self::message_text) {
                    match self.clipboard.copy(&text) {
                        Ok(()) => self.notifications.success("Copied to clipboard"),
                        Err(e) => self.notifications.warn(format!("Copy failed: {e}")),
                    }
                }
                self.overlay_stack.pop();
                AppAction::None
            }
            AppEvent::MessageEdit { index } => {
                if let Some(text) = self.messages.get(index).and_then(Self::message_text) {
                    self.input.set_text(&text);
                    self.messages.remove(index);
                }
                self.overlay_stack.pop();
                AppAction::None
            }
            AppEvent::MessageDelete { index } => {
                if index < self.messages.len() {
                    self.messages.remove(index);
                }
                self.overlay_stack.pop();
                AppAction::None
            }
            AppEvent::MessageRewind { index } => {
                self.messages.truncate(index);
                self.overlay_stack.pop();
                AppAction::None
            }

            // Pending key-event migration: these variants exist in the
            // vocabulary but are NOT yet emitted by any AppEvent producer.
            // The key-event path (`handle_key` / `handle_confirming_key`)
            // still interprets the matching keys directly and returns the
            // corresponding `AppAction` inline, so the bus never sees them.
            // A future task will move key translation into the bus, at
            // which point each of these arms needs a real handler.
            //
            // Input lifecycle (cancelled via InputBox key path)
            AppEvent::InputCancel
            // Permission response (handle_confirming_key emits AppAction::PermissionResponse directly)
            | AppEvent::PermissionAllow(_)
            | AppEvent::PermissionDeny(_)
            | AppEvent::PermissionAllowAlways(_)
            // Overlay open/close (handle_key pushes overlays directly onto overlay_stack)
            | AppEvent::OpenHistorySearch
            | AppEvent::OpenModelPicker
            | AppEvent::OpenTranscript
            | AppEvent::CloseOverlay
            | AppEvent::OpenDiffViewer { .. }
            // Content actions (handle_key mutates state directly)
            | AppEvent::CopyCodeBlock
            | AppEvent::ExternalEditorOpen
            | AppEvent::Stash
            | AppEvent::KillAgents
            | AppEvent::Undo
            | AppEvent::ToggleTodos
            | AppEvent::ImagePaste => AppAction::None,

        }
    }
}

/// Returns `Ok(true)` if this is the first time trust was recorded for
/// `project_path` (caller should fire the [`HookTrigger::Setup`] hook),
/// `Ok(false)` if the project was already trusted.
fn persist_trust_accepted(project_path: &str) -> anyhow::Result<bool> {
    let mut state = crate::global_state::load();
    let canonical = std::path::Path::new(project_path)
        .canonicalize()
        .unwrap_or_else(|_| std::path::PathBuf::from(project_path));
    let key = canonical.to_string_lossy().to_string();
    let was_trusted_before = state.project_trust.get(&key).is_some_and(|r| r.accepted);

    crate::global_state::record_trust(&mut state, std::path::Path::new(project_path));
    crate::global_state::save(&state).map_err(|e| anyhow::anyhow!("{e}"))?;
    Ok(!was_trusted_before)
}
