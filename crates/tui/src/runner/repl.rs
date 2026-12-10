//! TUI REPL — the read-eval-print loop that drives the interactive session.
//!
//! Handles user input, agent events, init completion, filesystem watch
//! events, SIGCONT (Unix), and external-editor handoffs.

use std::io;
use std::sync::Arc;

use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste};
use crossterm::execute;
use crossterm::terminal::{Clear, ClearType, disable_raw_mode, enable_raw_mode};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use tokio::sync::mpsc;

use crab_agents::LlmBackend;
use crab_agents::runtime::{AgentRuntime, RuntimeInitMeta};
use crab_commands::CommandRegistry;
use crab_core::event::Event;

use crate::app::{App, AppAction};
use crate::app_event::AppEvent;
use crate::custom_terminal::Terminal;
use crate::event_broker::EventBroker;
use crate::frame_requester::FrameRequester;
use crate::terminal_detection::InsertHistoryMode;

use super::alt_scope;
use super::slash::{
    ShellOutcome, SubmitOutcome, apply_shell_outcome, builtin_slash_commands, handle_submit,
};

/// The core render + event loop.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) async fn run_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    insert_mode: InsertHistoryMode,
    app: &mut App,
    tui_rx: &mut mpsc::UnboundedReceiver<crate::event::TuiEvent>,
    init_rx: tokio::sync::oneshot::Receiver<(AgentRuntime, RuntimeInitMeta)>,
    watch_rx: &mut mpsc::UnboundedReceiver<crate::watcher::WatchEvent>,
    backend: Arc<LlmBackend>,
    event_tx: mpsc::Sender<Event>,
    tagged_tx: mpsc::UnboundedSender<(u64, Event)>,
    perm_resp_tx: mpsc::UnboundedSender<(String, bool, Option<String>)>,
    session_id: &str,
    event_broker: Arc<EventBroker>,
    frame_requester: FrameRequester,
) -> anyhow::Result<()> {
    // `state` starts as None (Initializing) and is populated by InitComplete.
    let mut state: Option<AgentRuntime> = None;
    let slash_registry = CommandRegistry::new();
    app.set_slash_commands(builtin_slash_commands(&slash_registry));
    let mut init_rx = Some(init_rx);

    let mut conv_return: Option<tokio::sync::oneshot::Receiver<crab_agents::QueryTaskResult>> =
        None;
    let mut shell_return: Option<tokio::sync::oneshot::Receiver<ShellOutcome>> = None;
    // Conversation length captured right before each spawned query, so the
    // post-query team-marker scan only sees messages that query appended.
    let mut pre_query_len: usize = 0;
    let mut cancel = tokio_util::sync::CancellationToken::new();
    // Set by a Ctrl+C interrupt; consumed in the conv_return arm to rewind a
    // no-progress turn and restore the cancelled prompt into the input box.
    let mut pending_user_cancel_restore = false;
    // Monotonically incremented for every spawned query. The REPL discards
    // any `TuiEvent::Agent` whose tagged epoch does not match. This guards
    // the main loop against stale events from a query that was cancelled
    // (Ctrl+C) but is still draining its event channel before its task
    // notices the cancellation token.
    let mut query_epoch: u64 = 0;

    let mut frame_rx = frame_requester.subscribe();

    // Poll the runtime's cron fired-prompt queue on a fixed cadence. Cron jobs
    // fire on the scheduler's own tasks and enqueue prompts the runtime exposes
    // via `drain_due_cron_prompts`; this timer injects them as a user turn when
    // the session is idle. The cadence only bounds injection latency — the
    // queue itself never drops fires between ticks.
    let mut cron_tick = tokio::time::interval(std::time::Duration::from_secs(2));
    cron_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut sigcont_stream = SigcontStream::new()?;
    // Sticky high-water mark for the inline viewport height. Streaming
    // chunks add and remove rows in bursts; without smoothing the viewport
    // would bounce y up and down each frame. Reset on Idle so the next
    // turn can shrink back to its natural size.
    let mut sticky_height: u16 = 0;
    // Dirty flag: skip the full layout+render+diff pass when nothing visible
    // changed. Starts true so the first frame always paints.
    let mut needs_redraw = true;

    loop {
        if sync_alt_screen(terminal, app)? {
            needs_redraw = true;
        }
        let in_alt_screen = terminal.is_alt_screen_active();
        let width = terminal.size()?.width.max(1);

        // When the terminal width changes, re-render all finalized history
        // at the new width so scrollback content doesn't wrap incorrectly.
        // Deferred while in the alt-screen: the clear would hit the alt
        // buffer and leave the main-screen scrollback at the old width.
        if !in_alt_screen && app.needs_scrollback_rebuild(width) {
            execute!(terminal.backend_mut(), Clear(ClearType::All))?;
            terminal.clear()?;
            app.rebuild_scrollback(width);
        }

        if needs_redraw {
            if in_alt_screen {
                // History stays in `app.messages` / `pending_history` until
                // the overlay closes; inserting now would land in the alt
                // buffer and vanish on leave.
                alt_scope::fit_viewport(terminal)?;
            } else {
                app.drain_finalized_into_pending(width);
                app.flush_streaming_assistant_lines(width);
                if !app.pending_history.is_empty() {
                    let lines = app.pending_history.take();
                    crate::insert_history::insert_history_lines_with_mode(
                        terminal,
                        &lines,
                        insert_mode,
                    )?;
                }
                if matches!(app.state, crate::app::AppState::Idle) {
                    sticky_height = 0;
                }
                let _viewport = compute_inline_viewport(terminal, app, &mut sticky_height)?;
            }
            terminal.draw(|frame| {
                app.render(frame.area(), frame.buffer_mut());
            })?;
            needs_redraw = false;
        }

        let event = tokio::select! {
            ev = tui_rx.recv() => {
                match ev {
                    Some(e) => Some(e),
                    None => break,
                }
            }
            _ = frame_rx.recv() => {
                needs_redraw = true;
                continue;
            }
            // Wait for background init to complete
            result = async {
                match init_rx.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            } => {
                init_rx = None;
                if let Ok((runtime, meta)) = result {
                    app.tool_registry = Some(meta.tool_registry);
                    app.context_window_size = runtime.context_window();
                    app.session_sidebar.set_sessions(to_sidebar_entries(&meta.sidebar_entries));
                    for name in &meta.mcp_failures {
                        app.notifications.warn(format!("MCP server '{name}' failed to connect"));
                    }
                    app.state = crate::app::AppState::Idle;

                    push_welcome_if_needed(app);
                    push_startup_overlays(app);

                    // Resume: replay the loaded transcript. AgentRuntime::init
                    // has already loaded + sanitized every resume message into
                    // the conversation, so this mirrors the /switch path.
                    // `load_session_with_grants` restores grants *after* the
                    // reset inside message loading, which would otherwise wipe
                    // them. Bare `--resume` (no id) has no messages yet and
                    // routes through the picker instead.
                    if !runtime.conversation().messages().is_empty() {
                        app.load_session_with_grants(
                            runtime.conversation(),
                            &meta.resumed_grants,
                        );
                    } else if !meta.resumed_grants.is_empty() {
                        app.session_grants = meta.resumed_grants.iter().cloned().collect();
                    }

                    cancel = runtime.cancellation_token().clone();
                    let working_dir = app.working_dir.clone();
                    // Route future notification pushes through the Notification
                    // hook. `notification_hook_sink` returns `None` when no
                    // HookExecutor is configured, so this is a no-op in that case.
                    if let Some(sink) = runtime.notification_hook_sink() {
                        app.notifications.set_on_push(sink);
                    }
                    state = Some(runtime);
                    if let Some(ref rt) = state {
                        rt.fire_lifecycle_hook(
                            crab_agents::HookTrigger::SessionStart,
                            Some(session_id),
                            if working_dir.is_empty() {
                                None
                            } else {
                                Some(std::path::Path::new(&working_dir))
                            },
                        );
                    }
                } else {
                    app.notifications.warn("Background initialization failed".to_string());
                    app.state = crate::app::AppState::Idle;
                }
                needs_redraw = true;
                continue;
            }
            outcome = async {
                match shell_return.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            } => {
                shell_return = None;
                if let Ok(outcome) = outcome {
                    apply_shell_outcome(app, outcome);
                }
                app.state = crate::app::AppState::Idle;
                app.spinner.stop();
                needs_redraw = true;
                continue;
            }
            // Wait for agent task to return conversation
            result = async {
                match conv_return.as_mut() {
                    Some(rx) => rx.await,
                    None => std::future::pending().await,
                }
            } => {
                conv_return = None;
                if let Some(ref mut rt) = state {
                    match result {
                        Ok(agent_result) => {
                            rt.restore_conversation(agent_result.conversation);
                            // Quick user-cancel before the model replied: undo
                            // the submit — drop the user turn from the
                            // conversation and put its text back in the input.
                            if std::mem::take(&mut pending_user_cancel_restore)
                                && app.command_queue.is_empty()
                                && app.input.is_empty()
                                && rt.conversation().last().is_some_and(|m| {
                                    m.role == crab_core::message::Role::User
                                        || (m.role == crab_core::message::Role::Assistant
                                            && m.text().trim().is_empty()
                                            && !m.has_tool_use())
                                })
                            {
                                rt.conversation_mut().pop_last_turn();
                                app.restore_cancelled_prompt();
                            }
                            rt.merge_cost(&agent_result.cost);
                            app.total_cost_usd = rt.cost().total_cost_usd;
                            if let Err(e) = agent_result.result {
                                let _ = event_tx.send(Event::Error {
                                    message: e.to_string(),
                                }).await;
                            }
                            // Intercept team markers (named teammate spawns,
                            // SendMessage routing) the model emitted during
                            // this turn. Only messages appended by this query
                            // are scanned — re-scanning older turns would
                            // respawn teammates and re-deliver messages.
                            rt.process_team_markers(pre_query_len).await;
                            // Refresh the TUI-side snapshot so /team
                            // shows the latest teammate roster without
                            // needing to reach back into the runtime
                            // from the render thread.
                            app.team_snapshot = rt.team_snapshot();
                            let grants: Vec<String> =
                                app.session_grants.iter().cloned().collect();
                            rt.save_session_with_grants(session_id, &grants);
                        }
                        Err(_) => {
                            let _ = event_tx.send(Event::Error {
                                message: "agent task panicked".into(),
                            }).await;
                        }
                    }

                    if let Some(queued_text) = app.dequeue_command() {
                        match handle_submit(rt, app, &slash_registry, &queued_text, session_id).await {
                            SubmitOutcome::SpawnQuery(prompt) => {
                                cancel = tokio_util::sync::CancellationToken::new();
                                rt.tool_ctx_mut().cancellation_token = cancel.clone();

                                let user_msg = rt.expand_input(&prompt);
                                rt.conversation_mut().push(user_msg);

                                pre_query_len = rt.conversation().len();
                                query_epoch = query_epoch.wrapping_add(1);
                                let engine_tx =
                                    spawn_query_event_forwarder(query_epoch, &tagged_tx);
                                conv_return = Some(rt.spawn_query(
                                    &backend,
                                    engine_tx,
                                    cancel.clone(),
                                ));
                            }
                            SubmitOutcome::Handled => {
                                // Slash command fully handled locally — go
                                // back to Idle so the user can type again.
                                app.state = crate::app::AppState::Idle;
                                app.spinner.stop();
                            }
                            SubmitOutcome::Shell(rx) => {
                                shell_return = Some(rx);
                            }
                            SubmitOutcome::Quit => {
                                // /exit hit from the queued path — mirror
                                // the AppAction::Quit branch: cancel, fire
                                // SessionEnd, save, break out of run_loop.
                                cancel.cancel();
                                rt.fire_lifecycle_hook(
                                    crab_agents::HookTrigger::SessionEnd,
                                    Some(session_id),
                                    if app.working_dir.is_empty() {
                                        None
                                    } else {
                                        Some(std::path::Path::new(&app.working_dir))
                                    },
                                );
                                let grants: Vec<String> =
                                    app.session_grants.iter().cloned().collect();
                                rt.save_session_with_grants(session_id, &grants);
                                app.should_quit = true;
                            }
                        }
                        if app.should_quit {
                            break;
                        }
                    }
                }
                needs_redraw = true;
                continue;
            }
            // Filesystem watch events (settings/skills changed)
            watch_event = watch_rx.recv() => {
                if let Some(we) = watch_event {
                    let wd = if app.working_dir.is_empty() {
                        None
                    } else {
                        Some(std::path::PathBuf::from(&app.working_dir))
                    };
                    match we {
                        crate::watcher::WatchEvent::SettingsChanged => {
                            let warnings = reload_settings(app, state.as_mut());
                            app.apply_event(crate::app_event::AppEvent::SettingsReloaded { warnings });
                            // FileChanged hook fires after reload so hooks
                            // observe the already-applied state; the
                            // virtual path "config.toml" lets glob-based
                            // filters match without having to know the
                            // full merged path chain.
                            if let Some(ref rt) = state {
                                rt.fire_file_changed_hook(
                                    std::path::Path::new("config.toml"),
                                    Some(session_id),
                                    wd.as_deref(),
                                );
                                rt.fire_config_change_hook(Some(session_id), wd.as_deref());
                            }
                        }
                        crate::watcher::WatchEvent::SkillsChanged => {
                            if let Some(ref mut rt) = state {
                                let count = rt.reload_skills();
                                app.apply_event(crate::app_event::AppEvent::SkillsReloaded { count });
                                rt.fire_file_changed_hook(
                                    std::path::Path::new("skills/"),
                                    Some(session_id),
                                    wd.as_deref(),
                                );
                            }
                        }
                    }
                }
                needs_redraw = true;
                continue;
            }
            () = sigcont_stream.recv() => {
                let _ = enable_raw_mode();
                let _ = execute!(io::stdout(), EnableBracketedPaste);
                terminal.clear()?;
                needs_redraw = true;
                continue;
            }
            _ = cron_tick.tick() => {
                // Inject prompts fired by cron jobs as a user turn, but only
                // when idle: no query in flight, and the user is not mid-input.
                // The first prompt starts a turn; any others queue behind it.
                // A fired job thus never interrupts a live turn or typing.
                if conv_return.is_none()
                    && shell_return.is_none()
                    && app.input.is_empty()
                    && app.command_queue.is_empty()
                    && let Some(ref rt) = state
                    && rt.has_pending_cron_prompts()
                {
                    let mut prompts = rt.drain_due_cron_prompts().await;
                    if !prompts.is_empty()
                        && let Some(ref mut rt) = state
                    {
                        for extra in prompts.drain(1..) {
                            app.command_queue.push(extra);
                        }
                        let first = prompts.remove(0);
                        cancel = tokio_util::sync::CancellationToken::new();
                        rt.tool_ctx_mut().cancellation_token = cancel.clone();
                        let user_msg = rt.expand_input(&first);
                        rt.conversation_mut().push(user_msg);
                        pre_query_len = rt.conversation().len();
                        query_epoch = query_epoch.wrapping_add(1);
                        let engine_tx = spawn_query_event_forwarder(query_epoch, &tagged_tx);
                        conv_return = Some(rt.spawn_query(&backend, engine_tx, cancel.clone()));
                        app.state = crate::app::AppState::Processing;
                    }
                }
                needs_redraw = true;
                continue;
            }
        };

        let Some(event) = event else { break };
        // Drop agent events tagged with a stale epoch — they belong to a
        // query the user already cancelled. The sentinel
        // `ALWAYS_CURRENT_EPOCH` bypasses the filter for events that are
        // not tied to a single query.
        if let crate::event::TuiEvent::Agent { epoch, .. } = &event
            && *epoch != query_epoch
            && *epoch != crate::event::ALWAYS_CURRENT_EPOCH
        {
            continue;
        }
        // A bare Tick only changes the screen while an animation is live;
        // anything else (key, resize, paste, agent delta) always redraws.
        let is_tick = matches!(event, crate::event::TuiEvent::Tick);
        let action = app.handle_event(event);
        if !is_tick || app.has_active_animation() {
            needs_redraw = true;
        }

        match action {
            AppAction::Quit => {
                cancel.cancel();
                if let Some(rx) = conv_return.take()
                    && let Ok(agent_result) = rx.await
                    && let Some(ref mut rt) = state
                {
                    rt.restore_conversation(agent_result.conversation);
                }
                if let Some(ref rt) = state {
                    let working_dir = &app.working_dir;
                    rt.fire_lifecycle_hook(
                        crab_agents::HookTrigger::SessionEnd,
                        Some(session_id),
                        if working_dir.is_empty() {
                            None
                        } else {
                            Some(std::path::Path::new(working_dir))
                        },
                    );
                    let grants: Vec<String> = app.session_grants.iter().cloned().collect();
                    rt.save_session_with_grants(session_id, &grants);
                }
                break;
            }
            AppAction::Submit(text) => {
                let Some(ref mut rt) = state else {
                    continue;
                };

                match handle_submit(rt, app, &slash_registry, &text, session_id).await {
                    SubmitOutcome::SpawnQuery(prompt) => {
                        cancel = tokio_util::sync::CancellationToken::new();
                        rt.tool_ctx_mut().cancellation_token = cancel.clone();

                        let user_msg = rt.expand_input(&prompt);
                        rt.conversation_mut().push(user_msg);

                        pre_query_len = rt.conversation().len();
                        query_epoch = query_epoch.wrapping_add(1);
                        let engine_tx = spawn_query_event_forwarder(query_epoch, &tagged_tx);
                        conv_return = Some(rt.spawn_query(&backend, engine_tx, cancel.clone()));
                    }
                    SubmitOutcome::Handled => {
                        app.state = crate::app::AppState::Idle;
                        app.spinner.stop();
                    }
                    SubmitOutcome::Shell(rx) => {
                        shell_return = Some(rx);
                    }
                    SubmitOutcome::Quit => {
                        cancel.cancel();
                        rt.fire_lifecycle_hook(
                            crab_agents::HookTrigger::SessionEnd,
                            Some(session_id),
                            if app.working_dir.is_empty() {
                                None
                            } else {
                                Some(std::path::Path::new(&app.working_dir))
                            },
                        );
                        let grants: Vec<String> = app.session_grants.iter().cloned().collect();
                        rt.save_session_with_grants(session_id, &grants);
                        break;
                    }
                }
            }
            AppAction::PermissionResponse {
                request_id,
                allowed,
                feedback,
            } => {
                let _ = perm_resp_tx.send((request_id, allowed, feedback));
            }
            AppAction::InterruptPermissions { rejected_ids } => {
                for id in rejected_ids {
                    let _ = perm_resp_tx.send((id, false, None));
                }
                cancel.cancel();
                app.clear_streaming_assistant_flag();
            }
            AppAction::InterruptProcessing => {
                cancel.cancel();
                app.clear_streaming_assistant_flag();
                pending_user_cancel_restore = true;
            }
            AppAction::NewSession => {
                if let Some(ref mut rt) = state {
                    let grants: Vec<String> = app.session_grants.iter().cloned().collect();
                    rt.save_session_with_grants(session_id, &grants);
                    rt.new_session(session_id);
                }
                app.reset_for_new_session();
            }
            AppAction::SwitchSession(target_id) => {
                if let Some(ref mut rt) = state {
                    let outgoing: Vec<String> = app.session_grants.iter().cloned().collect();
                    if let Some(loaded_grants) =
                        rt.switch_session_with_grants(session_id, &outgoing, &target_id)
                    {
                        app.load_session_messages(rt.conversation());
                        app.session_grants = loaded_grants.into_iter().collect();
                    }
                }
            }
            AppAction::ExternalEditor(initial_text) => {
                // Hand the terminal back to the editor on the main screen;
                // an open overlay re-enters the alt-screen on the next loop
                // iteration. Bracketed paste is disabled so the editor's own
                // paste handling stays clean, and raw mode goes off so the
                // editor's input behaves normally.
                alt_scope::leave(terminal).ok();
                disable_raw_mode().ok();
                execute!(terminal.backend_mut(), DisableBracketedPaste).ok();

                let editor_result = run_external_editor(&event_broker, &initial_text, None).await;

                enable_raw_mode().ok();
                execute!(terminal.backend_mut(), EnableBracketedPaste).ok();
                terminal.clear().ok();

                match editor_result {
                    Ok(text) => {
                        app.apply_event(AppEvent::ExternalEditorClosed(text));
                    }
                    Err(e) => {
                        use std::fmt::Write as _;
                        let _ = write!(app.content_buffer, "\n[external editor error: {e}]\n");
                    }
                }
                frame_requester.request_frame();
            }
            AppAction::FireSetupHook { project_path } => {
                if let Some(ref rt) = state {
                    rt.fire_lifecycle_hook(
                        crab_agents::HookTrigger::Setup,
                        Some(session_id),
                        Some(std::path::Path::new(&project_path)),
                    );
                }
            }
            AppAction::SyncPermissionMode(mode) => {
                if let Some(ref mut rt) = state {
                    rt.tool_ctx_mut().permission_mode = mode;
                }
            }
            AppAction::SyncModel(model) => {
                if let Some(ref mut rt) = state {
                    rt.loop_config_mut().model = crab_core::model::ModelId::from(model.as_str());
                }
            }
            AppAction::None => {}
        }
    }

    // The implicit team's lifetime is the session's: kill any teammates the
    // model spawned before the loop returns.
    if let Some(ref mut rt) = state {
        rt.shutdown_teams().await;
    }

    Ok(())
}

/// Enter the alt-screen when the overlay stack becomes non-empty and leave it
/// when it empties. Returns `true` on a transition.
fn sync_alt_screen<B>(terminal: &mut Terminal<B>, app: &App) -> io::Result<bool>
where
    B: ratatui::backend::Backend<Error = io::Error> + std::io::Write,
{
    let overlay_open = !app.overlay_stack.is_empty();
    if overlay_open == terminal.is_alt_screen_active() {
        return Ok(false);
    }
    if overlay_open {
        alt_scope::enter(terminal)?;
    } else {
        alt_scope::leave(terminal)?;
    }
    Ok(true)
}

/// Resize the inline viewport in place. Keeps viewport.y stable from frame
/// to frame; only when the desired height would push the bottom past the
/// screen edge do we scroll the rows above the viewport upward (so they
/// land in native scrollback) and shift y up by the same amount.
///
/// Returns the new viewport rect. Caller writes pending history above it.
fn compute_inline_viewport<B>(
    terminal: &mut Terminal<B>,
    app: &App,
    sticky_height: &mut u16,
) -> io::Result<Rect>
where
    B: ratatui::backend::Backend<Error = io::Error> + std::io::Write,
{
    let size = terminal.size()?;
    let width = size.width.max(1);
    let height = size.height.max(1);
    let raw = compute_desired_height(app, width).clamp(1, height);
    *sticky_height = (*sticky_height).max(raw);
    let desired = (*sticky_height).min(height);

    let mut area = terminal.viewport_area;
    area.width = width;
    area.height = desired;
    if area.width == 0 || area.height == 0 || area.y >= height {
        area.y = height.saturating_sub(desired);
    }
    if area.bottom() > height {
        let overflow = area.bottom() - height;
        if area.top() > 0 {
            let scroll_by = overflow.min(area.top());
            terminal
                .backend_mut()
                .scroll_region_up(0..area.top(), scroll_by)?;
            area.y -= scroll_by;
        }
        if area.bottom() > height {
            area.y = height.saturating_sub(area.height);
        }
    }
    if area != terminal.viewport_area {
        terminal.clear()?;
        terminal.set_viewport_area(area);
    }
    Ok(area)
}

/// Sum of fixed chrome rows (status + 2 separators + bottom bar), the
/// dynamic input area, and the rendered height of every cell still in
/// `app.messages` (which after `drain_finalized_into_pending` should be
/// only the streaming/in-progress tail). Finalized cells live in the
/// terminal's native scrollback and do not consume viewport rows.
fn compute_desired_height(app: &App, width: u16) -> u16 {
    const CHROME_ROWS: u16 = 4; // status(1) + sep_top(1) + sep_bottom(1) + bar(1)
    let input_h: u16 = app.input.line_count().try_into().unwrap_or(u16::MAX).max(1);
    let active_h: u32 = app
        .messages
        .iter()
        .map(|msg| {
            let cell = crate::history::cell_from_chat_message(msg);
            u32::from(cell.desired_height(width))
        })
        .sum();
    // Always reserve at least one row for the content area so the layout
    // splitter has something to anchor against when no active cell exists.
    let active_h = u16::try_from(active_h).unwrap_or(u16::MAX).max(1);
    CHROME_ROWS.saturating_add(input_h).saturating_add(active_h)
}

/// Decide whether the welcome panel should display on this start.
///
/// Three independent triggers (mirroring upstream's logo logic):
///   1. The current binary version differs from `state.last_welcome_version`
///   2. The project has no `AGENTS.md` (new project → show creation hint)
///   3. `CRAB_FORCE_FULL_LOGO` env var is truthy
fn welcome_triggers(
    state: &crate::global_state::GlobalState,
    project_dir: &std::path::Path,
) -> (bool, bool) {
    let force = std::env::var("CRAB_FORCE_FULL_LOGO")
        .is_ok_and(|v| !matches!(v.as_str(), "" | "0" | "false" | "no" | "off"));
    let version_new = crate::global_state::should_show_welcome(state, env!("CARGO_PKG_VERSION"));
    let is_new_project =
        !project_dir.as_os_str().is_empty() && !project_dir.join("AGENTS.md").exists();
    let should_show = force || version_new || is_new_project;
    (should_show, is_new_project)
}

/// Push a `ChatMessage::Welcome` at the front of the transcript when
/// conditions warrant. Also updates `last_welcome_version` so subsequent
/// starts on the same version stay quiet.
///
/// Recent activity lives in the sidebar, so this helper takes no session
/// arguments — the welcome cell only shows the banner + release notes +
/// a one-line action hint.
fn push_welcome_if_needed(app: &mut App) {
    let mut state = crate::global_state::load();
    let project_dir = std::path::PathBuf::from(&app.working_dir);
    let (should_show, show_project_hint) = welcome_triggers(&state, &project_dir);
    if !should_show {
        return;
    }

    let bullets = crate::changelog::whats_new(1);
    let whats_new = bullets.into_iter().next().unwrap_or_default();

    let msg = crate::app::ChatMessage::Welcome {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        whats_new,
        show_project_hint,
        model: app.model_name.clone(),
        working_dir: app.working_dir.clone(),
    };
    app.messages.insert(0, msg);

    crate::global_state::record_welcome_seen(&mut state, env!("CARGO_PKG_VERSION"));
    if let Err(e) = crate::global_state::save(&state) {
        app.notifications
            .warn(format!("Failed to persist welcome state: {e}"));
    }
}

/// Push the trust overlay if the current project needs it.
///
/// Called once after background init completes.
fn push_startup_overlays(app: &mut App) {
    // Bare `--resume`: open the session picker now that the list is loaded.
    if std::mem::take(&mut app.open_resume_picker) {
        app.open_overlay_by_kind(crab_commands::OverlayKind::Resume);
    }
    if app.working_dir.is_empty() {
        return;
    }
    let global_state = crate::global_state::load();
    let project_dir = std::path::PathBuf::from(&app.working_dir);
    if !crate::global_state::needs_trust_prompt(&global_state, &project_dir) {
        return;
    }
    let ctx = crate::components::trust_dialog::TrustContext::from_project(&project_dir);
    if ctx.is_empty() {
        return;
    }
    let overlay =
        crate::components::trust_dialog::TrustDialogOverlay::new(app.working_dir.clone(), ctx);
    app.overlay_stack.push(Box::new(overlay));
}

/// Reload settings from disk, returning any validation warnings.
fn reload_settings(app: &mut App, rt: Option<&mut AgentRuntime>) -> Vec<String> {
    let project_dir = if app.working_dir.is_empty() {
        None
    } else {
        Some(std::path::PathBuf::from(&app.working_dir))
    };

    let ctx = crab_config::ResolveContext::new()
        .with_project_dir(project_dir.clone())
        .with_process_env();
    let validation_warnings = crab_config::validate_all_config_files(project_dir.as_deref());
    match crab_config::resolve(&ctx) {
        Ok(settings) => {
            let errors = validation_warnings;
            if let Some(rt) = rt {
                if let Some(ref model) = settings.model {
                    let model_id = crab_core::model::ModelId::from(model.as_str());
                    rt.loop_config_mut().model = model_id;
                    app.model_name.clone_from(model);
                }
                if let Some(max_tokens) = settings.max_tokens {
                    rt.loop_config_mut().max_tokens = max_tokens;
                }
                if let Some(ref mode_str) = settings.permission_mode
                    && let Ok(mode) = mode_str.parse()
                {
                    app.permission_mode = mode;
                    rt.tool_ctx_mut().permission_mode = mode;
                }
            }
            if let Some(prefers) = settings.prefers_reduced_motion {
                crate::motion::set(prefers);
            }
            errors
                .into_iter()
                .map(|e| format!("{}: {}", e.field, e.message))
                .collect()
        }
        Err(e) => {
            app.notifications
                .warn(format!("Failed to reload settings: {e}"));
            Vec::new()
        }
    }
}

/// Convert session metadata into sidebar entries for the TUI.
fn to_sidebar_entries(
    metas: &[crab_agents::SessionMetadata],
) -> Vec<crate::components::session_sidebar::SessionEntry> {
    metas
        .iter()
        .map(|m| crate::components::session_sidebar::SessionEntry {
            id: m.session_id.clone(),
            name: m.name.clone().unwrap_or_else(|| m.session_id.clone()),
            last_active: m
                .modified
                .and_then(|t| t.elapsed().ok())
                .map_or_else(|| "unknown".into(), |d| format!("{}s ago", d.as_secs())),
            message_count: m.message_count,
        })
        .collect()
}

/// RAII guard that resumes an `EventBroker` when dropped — used by the external
/// editor flow so the broker is never left paused on an early-return path.
struct ResumeGuard<'a>(&'a EventBroker);

impl Drop for ResumeGuard<'_> {
    fn drop(&mut self) {
        self.0.resume();
    }
}

/// Spawn `$EDITOR` against a tempfile seeded with `initial_text` and return the
/// resulting file contents.
///
/// `editor_override` lets tests force a specific command (e.g. `cmd /c exit`)
/// instead of resolving from the environment.
///
/// Always pauses the broker on entry and resumes on exit (even on error), so
/// crossterm input is never silently swallowed after a failure.
async fn run_external_editor(
    broker: &Arc<EventBroker>,
    initial_text: &str,
    editor_override: Option<&str>,
) -> anyhow::Result<String> {
    use std::io::Write as _;

    broker.pause();
    let _guard = ResumeGuard(broker.as_ref());

    let id = uuid::Uuid::new_v4().simple().to_string();
    let path = std::env::temp_dir().join(format!("crab_edit_{id}.txt"));

    // Seed the file with the current input text so $EDITOR opens with it.
    {
        let mut f = std::fs::File::create(&path)?;
        f.write_all(initial_text.as_bytes())?;
    }

    let editor: String = match editor_override {
        Some(s) => s.to_string(),
        None => std::env::var("EDITOR")
            .or_else(|_| std::env::var("VISUAL"))
            .unwrap_or_else(|_| {
                if cfg!(windows) {
                    "notepad".to_string()
                } else {
                    "vi".to_string()
                }
            }),
    };

    // Split editor into command + leading args (so `code -w` style works).
    let mut parts = editor.split_whitespace();
    let cmd = parts.next().unwrap_or("vi");
    let leading_args: Vec<&str> = parts.collect();

    let status = tokio::process::Command::new(cmd)
        .args(&leading_args)
        .arg(&path)
        .status()
        .await;

    let result = match status {
        Ok(_) => std::fs::read_to_string(&path).map_err(anyhow::Error::from),
        Err(e) => Err(anyhow::Error::from(e)),
    };

    // Best-effort cleanup; ignore failure (e.g. file already gone).
    let _ = std::fs::remove_file(&path);

    result
}

/// Spawn a per-query forwarder task that stamps every engine `Event` with
/// the query's `epoch` and pushes the tagged pair into the TUI's long-lived
/// tagged channel.
///
/// Returns the bounded `Sender<Event>` to hand to `AgentRuntime::spawn_query`
/// — the engine writes plain `Event`s and stays ignorant of epochs. When the
/// query task drops its sender (or the receiver) the forwarder exits.
fn spawn_query_event_forwarder(
    epoch: u64,
    tagged_tx: &mpsc::UnboundedSender<(u64, Event)>,
) -> mpsc::Sender<Event> {
    let (engine_tx, mut engine_rx) = mpsc::channel::<Event>(256);
    let tagged = tagged_tx.clone();
    tokio::spawn(async move {
        while let Some(event) = engine_rx.recv().await {
            if tagged.send((epoch, event)).is_err() {
                break;
            }
        }
    });
    engine_tx
}

/// Cross-platform SIGCONT wrapper.
///
/// On Unix, listens for SIGCONT (sent after `fg` resumes a stopped process).
/// On other platforms, `recv()` is always pending.
struct SigcontStream {
    #[cfg(unix)]
    inner: tokio::signal::unix::Signal,
}

impl SigcontStream {
    fn new() -> io::Result<Self> {
        #[cfg(unix)]
        {
            let sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(
                libc::SIGCONT,
            ))?;
            Ok(Self { inner: sig })
        }
        #[cfg(not(unix))]
        {
            Ok(Self {})
        }
    }

    #[allow(clippy::needless_pass_by_ref_mut)] // &mut required on Unix
    async fn recv(&mut self) {
        #[cfg(unix)]
        {
            self.inner.recv().await;
        }
        #[cfg(not(unix))]
        {
            std::future::pending::<()>().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_backend::VT100Backend;

    #[test]
    fn sync_alt_screen_follows_overlay_stack() {
        let mut terminal = Terminal::with_options(VT100Backend::new(80, 24)).unwrap();
        let inline = Rect::new(0, 18, 80, 6);
        terminal.set_viewport_area(inline);
        let mut app = App::new("test");

        assert!(!sync_alt_screen(&mut terminal, &app).unwrap());

        app.overlay_stack.push(Box::new(
            crate::components::shortcut_hint::HelpOverlay::new(),
        ));
        assert!(sync_alt_screen(&mut terminal, &app).unwrap());
        assert!(terminal.is_alt_screen_active());
        assert_eq!(terminal.viewport_area, Rect::new(0, 0, 80, 24));
        assert!(!sync_alt_screen(&mut terminal, &app).unwrap());

        app.overlay_stack.pop();
        assert!(sync_alt_screen(&mut terminal, &app).unwrap());
        assert!(!terminal.is_alt_screen_active());
        assert_eq!(terminal.viewport_area, inline);
    }

    #[test]
    fn help_overlay_renders_full_card_in_alt_screen() {
        let mut terminal = Terminal::with_options(VT100Backend::new(160, 45)).unwrap();
        terminal.set_viewport_area(Rect::new(0, 39, 160, 6));
        let mut app = App::new("test");
        app.overlay_stack.push(Box::new(
            crate::components::shortcut_hint::HelpOverlay::new(),
        ));

        sync_alt_screen(&mut terminal, &app).unwrap();
        terminal
            .draw(|frame| app.render(frame.area(), frame.buffer_mut()))
            .unwrap();

        let contents = terminal.backend().vt100().screen().contents();
        let rows = contents.lines().filter(|l| !l.trim().is_empty()).count();
        assert!(rows > 6, "help card clipped to {rows} rows:\n{contents}");
    }

    #[test]
    fn stacked_overlay_hides_the_one_beneath() {
        let mut terminal = Terminal::with_options(VT100Backend::new(160, 45)).unwrap();
        terminal.set_viewport_area(Rect::new(0, 39, 160, 6));
        let mut app = App::new("test");
        app.overlay_stack.push(Box::new(
            crate::components::shortcut_hint::HelpOverlay::new(),
        ));
        app.overlay_stack.push(Box::new(
            crate::components::command_palette::CommandPaletteOverlay::new(vec![
                crate::components::autocomplete::CommandInfo {
                    name: "config".into(),
                    description: "Open config".into(),
                },
            ]),
        ));

        sync_alt_screen(&mut terminal, &app).unwrap();
        terminal
            .draw(|frame| app.render(frame.area(), frame.buffer_mut()))
            .unwrap();

        let contents = terminal.backend().vt100().screen().contents();
        assert!(contents.contains("Command Palette"), "{contents}");
        assert!(
            !contents.contains("Help"),
            "help overlay bled through:\n{contents}"
        );
    }

    #[test]
    fn leaving_alt_screen_redraws_inline_chrome() {
        let mut terminal = Terminal::with_options(VT100Backend::new(80, 24)).unwrap();
        let mut app = App::new("test");
        let mut sticky_height = 0;
        compute_inline_viewport(&mut terminal, &app, &mut sticky_height).unwrap();
        terminal
            .draw(|frame| app.render(frame.area(), frame.buffer_mut()))
            .unwrap();
        let inline_before = terminal.backend().vt100().screen().contents();

        app.overlay_stack.push(Box::new(
            crate::components::shortcut_hint::HelpOverlay::new(),
        ));
        sync_alt_screen(&mut terminal, &app).unwrap();
        terminal
            .draw(|frame| app.render(frame.area(), frame.buffer_mut()))
            .unwrap();

        app.overlay_stack.pop();
        sync_alt_screen(&mut terminal, &app).unwrap();
        compute_inline_viewport(&mut terminal, &app, &mut sticky_height).unwrap();
        terminal
            .draw(|frame| app.render(frame.area(), frame.buffer_mut()))
            .unwrap();

        let screen = terminal.backend().vt100().screen();
        assert!(!screen.alternate_screen());
        let contents = screen.contents();
        assert!(!contents.contains("Help"), "{contents}");
        assert!(contents.contains('❯'), "input row missing:\n{contents}");
        assert!(
            contents.contains("? for shortcuts"),
            "bottom bar missing:\n{contents}"
        );
        assert_eq!(contents, inline_before);
    }

    #[tokio::test]
    async fn run_external_editor_roundtrip_with_noop_editor() {
        // Use a no-op "editor": on Windows `cmd /c exit`, on Unix `true`.
        // The editor exits immediately without modifying the file, so we
        // expect to get back exactly what we seeded.
        let broker = Arc::new(EventBroker::new());
        let initial = "hello from crab";

        #[cfg(windows)]
        let fake_editor = "cmd /c exit";
        #[cfg(not(windows))]
        let fake_editor = "true";

        let result = run_external_editor(&broker, initial, Some(fake_editor)).await;

        assert!(result.is_ok(), "editor flow returned error: {result:?}");
        assert_eq!(result.unwrap(), initial);
        // Broker must be resumed after the editor returns.
        assert!(!broker.is_paused(), "broker not resumed after editor");
    }

    #[tokio::test]
    async fn run_external_editor_resumes_broker_on_failure() {
        // A nonexistent editor must still resume the broker — otherwise the
        // TUI would be stuck silently dropping all keystrokes.
        let broker = Arc::new(EventBroker::new());
        let result = run_external_editor(
            &broker,
            "data",
            Some("definitely-not-an-editor-binary-xyzzy"),
        )
        .await;
        assert!(result.is_err(), "expected spawn failure");
        assert!(
            !broker.is_paused(),
            "broker must be resumed even when editor spawn fails"
        );
    }
}
