//! Tracks prompt rows and screen clears while a preview can be shown.

use super::super::tracked_scrollback;

struct ScreenClear {
    alternate: bool,
    erased: Option<EraseScope>,
}

#[derive(PartialEq, Eq, Debug)]
enum EraseScope {
    BelowCursor,
    FullScreen,
}

impl vte::Perform for ScreenClear {
    fn csi_dispatch(&mut self, params: &vte::Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore {
            return;
        }
        match (intermediates, action) {
            ([], 'J') if !self.alternate && params.len() == 1 => match params.iter().next() {
                Some([0]) => self.erased = Some(EraseScope::BelowCursor),
                Some([2]) => self.erased = Some(EraseScope::FullScreen),
                _ => {}
            },
            ([b'?'], 'h' | 'l') if params.iter().any(|arg| matches!(arg, [47] | [1047] | [1049])) => {
                self.alternate = action == 'h'
            }
            _ => {}
        }
    }

    fn terminated(&self) -> bool {
        self.erased.is_some()
    }
}

pub(in crate::session) struct ScreenTracking {
    screen_clear: vte::Parser,
    screen_alternate: bool,
    /// First row of the active prompt, when the shell announced it.
    pub(in crate::session) prompt_top: Option<u16>,
}

impl ScreenTracking {
    pub(in crate::session) fn new() -> Self {
        Self { screen_clear: vte::Parser::new(), screen_alternate: false, prompt_top: None }
    }

    pub(in crate::session) fn resized(&mut self, alternate: bool) {
        self.screen_clear = vte::Parser::new();
        self.screen_alternate = alternate;
    }

    pub(in crate::session) fn replay(
        &mut self,
        parser: &mut vt100::Parser,
        unknown_rows: &mut u16,
        bytes: &[u8],
        mark: Option<usize>,
    ) {
        let at = mark.unwrap_or(bytes.len());
        self.process(parser, unknown_rows, &bytes[..at]);
        if mark.is_some() && !parser.screen().alternate_screen() {
            self.prompt_top = Some(parser.screen().cursor_position().0);
        }
        self.process(parser, unknown_rows, &bytes[at..]);
    }

    pub(in crate::session) fn process(&mut self, parser: &mut vt100::Parser, unknown_rows: &mut u16, mut bytes: &[u8]) {
        while *unknown_rows != 0 && !bytes.is_empty() {
            let mut clear =
                ScreenClear { alternate: self.screen_alternate || parser.screen().alternate_screen(), erased: None };
            let end = self.screen_clear.advance_until_terminated(&mut clear, bytes);
            self.screen_alternate = clear.alternate;
            // Read the cursor at the erase, before later output moves it.
            self.process_prompt(parser, &bytes[..end]);
            bytes = &bytes[end..];
            match clear.erased {
                Some(EraseScope::FullScreen) => *unknown_rows = 0,
                Some(EraseScope::BelowCursor) => {
                    let screen = parser.screen_mut();
                    let (row, col) = screen.cursor_position();
                    let first_full_row = row.saturating_add(u16::from(col != 0));
                    let boundary =
                        if first_full_row == 0 { 0 } else { tracked_scrollback(screen).saturating_add(first_full_row) };
                    *unknown_rows = (*unknown_rows).min(boundary);
                }
                None => {}
            }
        }
        self.process_prompt(parser, bytes);
    }

    fn process_prompt(&mut self, parser: &mut vt100::Parser, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.prompt_top.is_none() {
            parser.process(bytes);
            return;
        }
        // Anchor the vt100 view to detect new lines entering scrollback even when full.
        let screen = parser.screen_mut();
        screen.set_scrollback(1);
        let base = screen.scrollback();
        parser.process(bytes);
        let screen = parser.screen_mut();
        if base == 0 {
            screen.set_scrollback(usize::MAX);
        }
        let after = screen.scrollback();
        screen.set_scrollback(0);
        self.prompt_top = after.checked_sub(base).filter(|_| !screen.alternate_screen()).and_then(|scroll| {
            let row = self.prompt_top?;
            Some(row.saturating_sub(scroll.min(usize::from(u16::MAX)) as u16))
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_only_real_erases_of_the_normal_screen() {
        let mut tracker = ScreenClear { alternate: false, erased: None };
        let mut parser = vte::Parser::new();
        parser.advance(&mut tracker, b"\x1b[?1049h\x1b[2J\x1b[0J\x1b[?1049l\x1b[?2J");
        assert_eq!(tracker.erased, None);
        parser.advance(&mut tracker, b"\x1b[2");
        assert_eq!(tracker.erased, None);
        parser.advance(&mut tracker, b"J\x1b[37;1H");
        assert_eq!(tracker.erased, Some(EraseScope::FullScreen));
    }

    #[test]
    fn partial_clear_keeps_earlier_rows_unknown_with_full_scrollback() {
        let mut parser = vt100::Parser::new(24, 80, 4);
        let mut tracking = ScreenTracking::new();
        let mut unknown_rows = u16::MAX;
        tracking.process(&mut parser, &mut unknown_rows, b"\x1b[24;1H\n\n\n\n\n\x1b[14;2H\x1b[0");
        assert_eq!(unknown_rows, u16::MAX);
        tracking.process(&mut parser, &mut unknown_rows, b"J\x1b[24;1H");
        assert_eq!(unknown_rows, 4 + 14);
        tracking.process(&mut parser, &mut unknown_rows, b"\x1b[14;1H\x1b[J\x1b[24;1H");
        assert_eq!(unknown_rows, 4 + 13);
    }
}
