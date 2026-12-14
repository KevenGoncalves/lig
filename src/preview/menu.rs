//! The horizontal menu alongside a full-width text preview.

use std::fmt::Write as _;

use unicode_width::UnicodeWidthStr;

use crate::config::Ui;
use crate::engine::Suggestion;
use crate::popup::{self, Rect};
use crate::theme::{self, Theme};

pub(crate) fn height(ui: &Ui, width: u16) -> u16 {
    if width >= 3 && ui.border != "none" { 3 } else { 1 }
}

pub(crate) fn draw(out: &mut Vec<u8>, ui: &Ui, rect: Rect, items: &[Suggestion], selected: usize) {
    popup::draw_lines(out, rect, &render(ui, rect.width, items, selected));
}

fn render(ui: &Ui, width: u16, items: &[Suggestion], selected: usize) -> Vec<String> {
    let theme = theme::resolve(ui);
    let mut style = popup::style(ui);
    style.border = style.border.filter(|_| width >= 3);
    let edge = format!("\x1b[0;{};{}m", theme.border_bg, theme.border_fg);
    let width = usize::from(width);
    let line = horizontal_line(ui, width, style, items, selected, &theme, &edge);
    if let Some([tl, tr, bl, br, fill, _]) = style.border {
        let fill = fill.repeat(width - 2);
        vec![format!("{edge}{tl}{fill}{tr}\x1b[0m"), line, format!("{edge}{bl}{fill}{br}\x1b[0m")]
    } else {
        vec![line]
    }
}

fn horizontal_line(
    ui: &Ui,
    width: usize,
    style: popup::Style,
    items: &[Suggestion],
    selected: usize,
    theme: &Theme,
    edge: &str,
) -> String {
    let border = style.border;
    let inner = width - 2 * usize::from(border.is_some());
    let (left, right) = if inner > usize::from(style.pad_l + style.pad_r) {
        (usize::from(style.pad_l), usize::from(style.pad_r))
    } else {
        (0, 0)
    };
    let nerd = crate::icons::use_nerd(&ui.icons);
    let mut line = String::new();
    let mut used = 0;
    if let Some(border) = border {
        let _ = write!(line, "{edge}{}", border[5]);
    }
    if inner > 0 && !items.is_empty() {
        let selected = selected.min(items.len() - 1);
        let sizes = |item: &Suggestion| {
            let available = inner - left - right;
            let glyph = crate::icons::glyph(item.kind, item.icon, &item.label, nerd).0;
            let icon = glyph.width() + usize::from(style.icon_gap);
            let icon = if ui.icons != "none" && icon < available { icon } else { 0 };
            let name = item.label.width().clamp(1, available - icon);
            (icon, name, left + icon + name + right)
        };
        let mut start = selected;
        let mut required = sizes(&items[selected]).2;
        while let Some(previous) = start.checked_sub(1) {
            let count = sizes(&items[previous]).2;
            if required + count > inner {
                break;
            }
            required += count;
            start = previous;
        }
        for (index, item) in items.iter().enumerate().skip(start) {
            let (icon, name, count) = sizes(item);
            if used + count > inner {
                break;
            }
            let selected = index == selected;
            let (bg, fg) = if selected { (&theme.sel_bg, &theme.sel_fg) } else { (&theme.bg, &theme.fg) };
            let _ = write!(line, "\x1b[0;{bg};{fg}m{}", " ".repeat(left));
            popup::render_candidate(&mut line, item, theme, selected, nerd, [icon, 0, name]);
            line.extend(std::iter::repeat_n(' ', right));
            used += count;
        }
    }
    let _ = write!(line, "\x1b[0;{}m{}", theme.bg, " ".repeat(inner - used));
    if let Some(border) = border {
        let _ = write!(line, "{edge}{}", border[5]);
    }
    line.push_str("\x1b[0m");
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Kind;

    #[test]
    fn horizontal_menu_uses_vertical_icons_highlights_and_colors() {
        let items = [Suggestion {
            git_status: None,
            kind: Kind::File,
            label: "sample.txt".into(),
            query: "sam".into(),
            description: String::new(),
            icon: None,
            insert: String::new(),
            delete: 0,
            back: 0,
        }];
        let ui = Ui { icons: "unicode".into(), density: "compact".into(), ..Ui::default() };
        let rows = render(&ui, 40, &items, 0);
        let row = &rows[1];
        let vertical = popup::layout(&ui, &items, (12, 40), (0, 0), 0).unwrap();
        let vertical = popup::render(&ui, &vertical, &items, 0, 0);

        let theme = theme::resolve(&ui);
        let (glyph, color) = crate::icons::glyph(Kind::File, None, "sample.txt", false);
        for span in [format!("\x1b[{color}m{glyph}"), format!("\x1b[1;{}msam", theme.sel_fg)] {
            assert!(row.contains(&span));
            assert!(vertical.iter().any(|line| line.contains(&span)));
        }
        let mut parser = vt100::Parser::new(1, 40, 0);
        parser.process(row.as_bytes());
        let screen = parser.screen();
        assert_eq!(screen.cell(0, 0).unwrap().contents(), "│");
        assert_eq!(screen.cell(0, 39).unwrap().contents(), "│");

        for (border, corners) in [("rounded", ["╭", "╮", "╰", "╯"]), ("square", ["┌", "┐", "└", "┘"])] {
            let [tl, tr, bl, br] = corners;
            let ui = Ui { border: border.into(), density: "relaxed".into(), ..ui.clone() };
            let rows = render(&ui, 40, &items, 0);
            assert_eq!(height(&ui, 40), 3);
            assert_eq!(rows.len(), 3);
            let fill = "─".repeat(38);
            assert!(rows[0].contains(&format!("{tl}{fill}{tr}")));
            assert!(rows[2].contains(&format!("{bl}{fill}{br}")));
        }

        let ui = Ui { icons: "none".into(), border: "none".into(), ..ui };
        let rows = render(&ui, 40, &items, 0);
        assert_eq!(height(&ui, 40), 1);
        assert_eq!(rows.len(), 1);
        assert!(!rows[0].contains(glyph) && !rows[0].contains('│'));
    }
}
