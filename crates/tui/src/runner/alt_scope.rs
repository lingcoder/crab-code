//! Enter / leave the terminal alternate screen for full-screen overlays.
//!
//! Inline-viewport rendering keeps the TUI in the bottom few rows of the
//! terminal so native scrollback works. While an overlay is open the REPL
//! switches into the alt-screen with a full-size viewport, then restores the
//! saved inline viewport when the overlay stack empties.
//!
//! State lives on the `Terminal` (`alt_saved_viewport`), so the exit path can
//! leave the alt-screen without access to the REPL loop.

use std::io;
use std::io::Write;

use crossterm::execute;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::Backend;
use ratatui::layout::Rect;

use crate::custom_terminal::Terminal;

/// Switch to the alternate screen and expand the viewport to the full
/// terminal, saving the inline viewport for [`leave`]. No-op when already
/// active.
pub fn enter<B>(term: &mut Terminal<B>) -> io::Result<()>
where
    B: Backend<Error = io::Error> + Write,
{
    if term.is_alt_screen_active() {
        return Ok(());
    }
    execute!(term.backend_mut(), EnterAlternateScreen)?;
    term.alt_saved_viewport = Some(term.viewport_area);
    let size = term.size()?;
    term.set_viewport_area(Rect::new(0, 0, size.width, size.height));
    term.clear()?;
    Ok(())
}

/// Return to the main screen and restore the inline viewport saved by
/// [`enter`], clamped to the current terminal size in case it was resized
/// meanwhile. No-op when not active.
pub fn leave<B>(term: &mut Terminal<B>) -> io::Result<()>
where
    B: Backend<Error = io::Error> + Write,
{
    let Some(saved) = term.alt_saved_viewport.take() else {
        return Ok(());
    };
    execute!(term.backend_mut(), LeaveAlternateScreen)?;
    let size = term.size()?;
    let height = saved.height.min(size.height);
    let y = saved.y.min(size.height.saturating_sub(height));
    term.set_viewport_area(Rect::new(0, y, size.width, height));
    term.clear()?;
    Ok(())
}

/// Keep the alt-screen viewport covering the whole terminal after a resize.
pub fn fit_viewport<B>(term: &mut Terminal<B>) -> io::Result<()>
where
    B: Backend<Error = io::Error> + Write,
{
    let size = term.size()?;
    let full = Rect::new(0, 0, size.width, size.height);
    if term.viewport_area != full {
        term.set_viewport_area(full);
        term.clear()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_backend::VT100Backend;

    #[test]
    fn enter_expands_viewport_and_leave_restores_it() {
        let mut term = Terminal::with_options(VT100Backend::new(40, 12)).unwrap();
        let original = Rect::new(0, 8, 40, 4);
        term.set_viewport_area(original);

        enter(&mut term).unwrap();
        assert!(term.is_alt_screen_active());
        assert!(term.backend().vt100().screen().alternate_screen());
        assert_eq!(term.viewport_area, Rect::new(0, 0, 40, 12));

        leave(&mut term).unwrap();
        assert!(!term.is_alt_screen_active());
        assert!(!term.backend().vt100().screen().alternate_screen());
        assert_eq!(term.viewport_area, original);
    }

    #[test]
    fn enter_twice_keeps_first_saved_viewport() {
        let mut term = Terminal::with_options(VT100Backend::new(40, 12)).unwrap();
        let original = Rect::new(0, 9, 40, 3);
        term.set_viewport_area(original);

        enter(&mut term).unwrap();
        enter(&mut term).unwrap();
        leave(&mut term).unwrap();
        assert_eq!(term.viewport_area, original);
    }

    #[test]
    fn leave_without_enter_is_noop() {
        let mut term = Terminal::with_options(VT100Backend::new(40, 12)).unwrap();
        let original = Rect::new(0, 9, 40, 3);
        term.set_viewport_area(original);

        leave(&mut term).unwrap();
        assert!(!term.is_alt_screen_active());
        assert_eq!(term.viewport_area, original);
    }

    #[test]
    fn fit_viewport_restores_full_size() {
        let mut term = Terminal::with_options(VT100Backend::new(40, 12)).unwrap();
        term.set_viewport_area(Rect::new(0, 9, 40, 3));
        enter(&mut term).unwrap();
        term.set_viewport_area(Rect::new(0, 0, 30, 6));

        fit_viewport(&mut term).unwrap();
        assert_eq!(term.viewport_area, Rect::new(0, 0, 40, 12));
    }

    #[test]
    fn overlay_draw_does_not_touch_main_screen_history() {
        let mut term = Terminal::with_options(VT100Backend::new(20, 6)).unwrap();
        term.set_viewport_area(Rect::new(0, 4, 20, 2));
        execute!(
            term.backend_mut(),
            crossterm::cursor::MoveTo(0, 1),
            crossterm::style::Print("history")
        )
        .unwrap();

        enter(&mut term).unwrap();
        term.draw(|frame| {
            frame
                .buffer_mut()
                .set_string(0, 0, "overlay", ratatui::style::Style::default());
        })
        .unwrap();
        leave(&mut term).unwrap();

        let screen = term.backend().vt100().screen();
        assert_eq!(screen.contents_between(1, 0, 1, 7), "history");
        assert!(!screen.contents().contains("overlay"));
    }
}
