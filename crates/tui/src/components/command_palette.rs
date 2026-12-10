//! Command palette overlay (Ctrl+K Ctrl+P) — fuzzy-pick a slash command and
//! run it as if the user had typed `/name` and pressed Enter.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Widget};

use crate::app_event::AppEvent;
use crate::components::autocomplete::CommandInfo;
use crate::components::fuzzy::FuzzyMatcher;
use crate::keybindings::KeyContext;
use crate::overlay::{Overlay, OverlayAction};
use crate::traits::Renderable;

pub struct CommandPaletteOverlay {
    commands: Vec<CommandInfo>,
    query: String,
    /// Indices into `commands`, best match first.
    filtered: Vec<usize>,
    /// Selected index within `filtered`.
    selected: usize,
    fuzzy: FuzzyMatcher,
}

impl CommandPaletteOverlay {
    #[must_use]
    pub fn new(commands: Vec<CommandInfo>) -> Self {
        let filtered = (0..commands.len()).collect();
        Self {
            commands,
            query: String::new(),
            filtered,
            selected: 0,
            fuzzy: FuzzyMatcher::new(),
        }
    }

    #[must_use]
    pub fn selected_command(&self) -> Option<&CommandInfo> {
        self.filtered
            .get(self.selected)
            .and_then(|&i| self.commands.get(i))
    }

    fn select_next(&mut self) {
        if !self.filtered.is_empty() {
            self.selected = (self.selected + 1) % self.filtered.len();
        }
    }

    fn select_prev(&mut self) {
        if !self.filtered.is_empty() {
            self.selected = self
                .selected
                .checked_sub(1)
                .unwrap_or(self.filtered.len() - 1);
        }
    }

    /// Rank commands by the better of their name and description scores.
    fn update_filter(&mut self) {
        self.selected = 0;
        if self.query.is_empty() {
            self.filtered = (0..self.commands.len()).collect();
            return;
        }
        let mut scored: Vec<(usize, u32)> = Vec::new();
        for (i, cmd) in self.commands.iter().enumerate() {
            let best = [cmd.name.as_str(), cmd.description.as_str()]
                .into_iter()
                .filter_map(|hay| {
                    self.fuzzy
                        .match_and_rank(&[hay], &self.query, |s| s)
                        .first()
                        .map(|(_, score)| *score)
                })
                .max();
            if let Some(score) = best {
                scored.push((i, score));
            }
        }
        scored.sort_by_key(|&(_, score)| std::cmp::Reverse(score));
        self.filtered = scored.into_iter().map(|(i, _)| i).collect();
    }
}

impl Renderable for CommandPaletteOverlay {
    #[allow(clippy::cast_possible_truncation)]
    fn render(&self, area: Rect, buf: &mut Buffer) {
        if area.height < 6 || area.width < 24 {
            return;
        }
        let width = area.width.saturating_sub(4).clamp(20, 100);
        let wanted = self.commands.len().max(1).saturating_add(4);
        let height = (wanted.min(usize::from(u16::MAX)) as u16).min(area.height.saturating_sub(2));
        let popup = Rect {
            x: area.x + (area.width - width) / 2,
            y: area.y + 1,
            width,
            height,
        };
        Widget::render(Clear, popup, buf);
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray))
            .title(Span::styled(
                " Command Palette ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
        let inner = block.inner(popup);
        Widget::render(block, popup, buf);
        if inner.height < 3 {
            return;
        }

        let query_line = Line::from(vec![
            Span::styled(
                "> ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(self.query.as_str(), Style::default().fg(Color::White)),
        ]);
        buf.set_line(inner.x, inner.y, &query_line, inner.width);

        let list_top = inner.y + 1;
        let list_rows = usize::from(inner.height.saturating_sub(2));
        if self.filtered.is_empty() {
            buf.set_line(
                inner.x,
                list_top,
                &Line::from(Span::styled(
                    "  No matching commands",
                    Style::default().fg(Color::DarkGray),
                )),
                inner.width,
            );
        }
        let name_width = self
            .commands
            .iter()
            .map(|c| c.name.chars().count() + 1)
            .max()
            .unwrap_or(0)
            .min(usize::from(inner.width) / 2);
        let offset = self.selected.saturating_sub(list_rows.saturating_sub(1));
        for (row, &idx) in self
            .filtered
            .iter()
            .enumerate()
            .skip(offset)
            .take(list_rows)
            .map(|(i, idx)| (i - offset, idx))
        {
            let cmd = &self.commands[idx];
            let is_selected = row + offset == self.selected;
            let (marker, name_style) = if is_selected {
                (
                    "▸ ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                ("  ", Style::default().fg(Color::Gray))
            };
            let line = Line::from(vec![
                Span::styled(marker, name_style),
                Span::styled(
                    format!("{:<name_width$}  ", format!("/{}", cmd.name)),
                    name_style,
                ),
                Span::styled(
                    cmd.description.as_str(),
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            buf.set_line(inner.x, list_top + row as u16, &line, inner.width);
        }

        buf.set_line(
            inner.x,
            inner.y + inner.height - 1,
            &Line::from(Span::styled(
                "  Type to filter · ↑↓/Tab to move · Enter to run · Esc to close",
                Style::default().fg(Color::DarkGray),
            )),
            inner.width,
        );
    }

    fn desired_height(&self, _width: u16) -> u16 {
        0
    }
}

impl Overlay for CommandPaletteOverlay {
    fn handle_key(&mut self, key: KeyEvent) -> OverlayAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => OverlayAction::Dismiss,
            KeyCode::Enter => match self.selected_command() {
                Some(cmd) => {
                    OverlayAction::Execute(AppEvent::InputSubmit(format!("/{}", cmd.name)))
                }
                None => OverlayAction::Consumed,
            },
            KeyCode::BackTab | KeyCode::Up => {
                self.select_prev();
                OverlayAction::Consumed
            }
            KeyCode::Tab if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.select_prev();
                OverlayAction::Consumed
            }
            KeyCode::Char('p' | 'k') if ctrl => {
                self.select_prev();
                OverlayAction::Consumed
            }
            KeyCode::Tab | KeyCode::Down => {
                self.select_next();
                OverlayAction::Consumed
            }
            KeyCode::Char('n' | 'j') if ctrl => {
                self.select_next();
                OverlayAction::Consumed
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.update_filter();
                OverlayAction::Consumed
            }
            KeyCode::Char(c)
                if key.modifiers.is_empty() || key.modifiers == KeyModifiers::SHIFT =>
            {
                self.query.push(c);
                self.update_filter();
                OverlayAction::Consumed
            }
            _ => OverlayAction::Passthrough,
        }
    }

    fn contexts(&self) -> Vec<KeyContext> {
        vec![KeyContext::CommandPalette]
    }

    fn name(&self) -> &'static str {
        "command_palette"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands() -> Vec<CommandInfo> {
        ["help", "compact", "config", "cost"]
            .into_iter()
            .map(|name| CommandInfo {
                name: name.into(),
                description: format!("Run {name}"),
            })
            .collect()
    }

    fn press(p: &mut CommandPaletteOverlay, code: KeyCode, mods: KeyModifiers) -> OverlayAction {
        p.handle_key(KeyEvent::new(code, mods))
    }

    fn type_str(p: &mut CommandPaletteOverlay, s: &str) {
        for c in s.chars() {
            press(p, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    fn submitted(action: OverlayAction) -> String {
        match action {
            OverlayAction::Execute(AppEvent::InputSubmit(text)) => text,
            other => panic!("expected InputSubmit, got {other:?}"),
        }
    }

    #[test]
    fn enter_submits_selected_slash_command() {
        let mut p = CommandPaletteOverlay::new(commands());
        let action = press(&mut p, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(submitted(action), "/help");
    }

    #[test]
    fn typing_filters_by_fuzzy_match() {
        let mut p = CommandPaletteOverlay::new(commands());
        type_str(&mut p, "cmpct");
        assert_eq!(p.filtered.len(), 1);
        assert_eq!(p.selected_command().unwrap().name, "compact");
        press(&mut p, KeyCode::Backspace, KeyModifiers::NONE);
        type_str(&mut p, "t");
        assert_eq!(p.selected_command().unwrap().name, "compact");
    }

    #[test]
    fn tab_and_shift_tab_move_selection_with_wrap() {
        let mut p = CommandPaletteOverlay::new(commands());
        press(&mut p, KeyCode::Tab, KeyModifiers::NONE);
        assert_eq!(p.selected_command().unwrap().name, "compact");
        press(&mut p, KeyCode::BackTab, KeyModifiers::SHIFT);
        press(&mut p, KeyCode::BackTab, KeyModifiers::SHIFT);
        assert_eq!(p.selected_command().unwrap().name, "cost");
        press(&mut p, KeyCode::Tab, KeyModifiers::SHIFT);
        assert_eq!(p.selected_command().unwrap().name, "config");
        let action = press(&mut p, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(submitted(action), "/config");
    }

    #[test]
    fn esc_dismisses_and_no_match_enter_is_consumed() {
        let mut p = CommandPaletteOverlay::new(commands());
        type_str(&mut p, "zzzz");
        assert!(p.selected_command().is_none());
        assert!(matches!(
            press(&mut p, KeyCode::Enter, KeyModifiers::NONE),
            OverlayAction::Consumed
        ));
        assert!(matches!(
            press(&mut p, KeyCode::Esc, KeyModifiers::NONE),
            OverlayAction::Dismiss
        ));
    }

    #[test]
    fn unhandled_ctrl_keys_pass_through() {
        let mut p = CommandPaletteOverlay::new(commands());
        assert!(matches!(
            press(&mut p, KeyCode::Char('c'), KeyModifiers::CONTROL),
            OverlayAction::Passthrough
        ));
        assert!(p.query.is_empty());
    }

    fn rendered(p: &CommandPaletteOverlay, area: Rect) -> String {
        let mut buf = Buffer::empty(area);
        p.render(area, &mut buf);
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf.cell((x, y)).unwrap().symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn renders_full_screen_list_and_keeps_selection_visible() {
        let many: Vec<CommandInfo> = (0..40)
            .map(|i| CommandInfo {
                name: format!("cmd{i:02}"),
                description: String::new(),
            })
            .collect();
        let mut p = CommandPaletteOverlay::new(many);
        let area = Rect::new(0, 0, 120, 20);
        let screen = rendered(&p, area);
        assert!(screen.contains("Command Palette"));
        assert!(screen.contains("/cmd00"));
        for _ in 0..30 {
            press(&mut p, KeyCode::Down, KeyModifiers::NONE);
        }
        let screen = rendered(&p, area);
        assert!(screen.contains("▸ /cmd30"));
        assert!(!screen.contains("/cmd00"));
    }

    #[test]
    fn tiny_area_and_empty_list_do_not_panic() {
        let p = CommandPaletteOverlay::new(Vec::new());
        rendered(&p, Rect::new(0, 0, 10, 3));
        assert!(rendered(&p, Rect::new(0, 0, 80, 24)).contains("No matching commands"));
    }
}
