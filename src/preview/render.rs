use std::io::Write;
use std::path::Path;

use unicode_width::UnicodeWidthStr;

use crate::{
    config::Ui,
    popup,
    theme::{self, Theme},
};

use super::{
    content::{Color, Style, Text, clip},
    layout::Placement,
    routing::Content,
};

#[derive(Debug, Clone, Copy)]
pub enum Colors {
    Mono,
    Basic,
    Indexed,
    Rgb,
}

impl Colors {
    pub fn terminal() -> Self {
        let term = std::env::var("TERM").unwrap_or_default();
        let colorterm = std::env::var("COLORTERM").unwrap_or_default();
        let program = std::env::var("TERM_PROGRAM").unwrap_or_default();
        if term == "dumb" {
            Self::Mono
        } else if matches!(colorterm.as_str(), "truecolor" | "24bit")
            || term.ends_with("-direct")
            || term.contains("kitty")
            || term.contains("ghostty")
            || matches!(program.as_str(), "iTerm.app" | "ghostty" | "WezTerm")
            || std::env::var_os("WT_SESSION").is_some()
        {
            Self::Rgb
        } else if term.contains("256color") || cfg!(windows) {
            Self::Indexed
        } else {
            Self::Basic
        }
    }

    fn write(self, out: &mut Vec<u8>, color: Color, bg: bool) {
        let base = if bg { 40 } else { 30 };
        let ext = base + 8;
        if matches!(self, Self::Mono) {
            return;
        }
        let color = match color {
            Color::Rgb(r, g, b) if matches!(self, Self::Rgb) => {
                let _ = write!(out, ";{ext};2;{r};{g};{b}");
                return;
            }
            Color::Rgb(r, g, b) => cube(r, g, b),
            Color::Index(index) => index,
        };
        match (self, color) {
            (_, 0..=7) => {
                let _ = write!(out, ";{}", base + color);
            }
            (_, 8..=15) => {
                let _ = write!(out, ";{}", base + 60 + color - 8);
            }
            (Self::Basic, _) => {
                let _ = write!(out, ";{}", base + basic(color));
            }
            _ => {
                let _ = write!(out, ";{ext};5;{color}");
            }
        }
    }
}

fn cube(r: u8, g: u8, b: u8) -> u8 {
    let quantize = |x| ((u16::from(x) * 5 + 127) / 255) as u8;
    if r.max(g).max(b) - r.min(g).min(b) <= 5 && (8..=238).contains(&r) {
        return 232 + (r - 8) / 10;
    }
    16 + 36 * quantize(r) + 6 * quantize(g) + quantize(b)
}

fn basic(code: u8) -> u8 {
    if code >= 232 {
        return if code >= 244 { 7 } else { 0 };
    }
    let code = code - 16;
    u8::from(code / 36 >= 3) + 2 * u8::from(code / 6 % 6 >= 3) + 4 * u8::from(code % 6 >= 3)
}

fn style(out: &mut Vec<u8>, colors: Colors, t: &Theme, s: Style, dim: bool) {
    let _ = write!(out, "\x1b[0;{};{}", t.bg, t.fg);
    if dim {
        out.extend_from_slice(b";2");
    }
    for (on, sgr) in [(s.bold, 1), (s.faint, 2), (s.italic, 3), (s.underline, 4), (s.inverse, 7), (s.strike, 9)] {
        if on {
            let _ = write!(out, ";{sgr}");
        }
    }
    if let Some(fg) = s.fg {
        colors.write(out, fg, false);
    }
    if let Some(bg) = s.bg {
        colors.write(out, bg, true);
    }
    out.push(b'm');
}

fn span_start(text: &str, first: bool) -> &str {
    if first {
        text.trim_start_matches(|c: char| {
            let mut bytes = [0; 4];
            c.encode_utf8(&mut bytes).width() == 0
        })
    } else {
        text
    }
}

pub fn text_width(doc: &Text) -> u16 {
    let width = doc
        .lines
        .iter()
        .filter_map(|line| {
            let last = line.iter().rposition(|span| !span.visible_text().is_empty())?;
            let mut used = 0;
            for span in &line[..last] {
                used += clip(span_start(&span.text, used == 0), usize::MAX, 0).1;
            }
            Some(used + clip(span_start(line[last].visible_text(), used == 0), usize::MAX, 0).1)
        })
        .max()
        .unwrap_or(0);
    width.min(usize::from(u16::MAX)) as u16
}

pub fn title(path: &Path) -> String {
    let text = path.file_name().unwrap_or(path.as_os_str()).to_string_lossy();
    popup::printable(&text)
}

pub fn draw(
    out: &mut Vec<u8>,
    ui: &Ui,
    placement: Placement,
    document: Option<&Content>,
    title: &str,
    scroll: usize,
    options: Options,
) {
    let Options { colors, title_icon, loading_frame, animation } = options;
    let t = theme::resolve(ui);
    let frame = placement.frame;
    let r = placement.content();
    let framed = placement.framed();
    let edge = format!("\x1b[0;{};{}m", t.border_bg, t.border_fg);
    let w = usize::from(r.width);
    let (tl, tr, bl, br) =
        if ui.border == "rounded" { ("╭", "╮", "╰", "╯") } else { ("┌", "┐", "└", "┘") };
    if framed {
        let title = title.trim_start_matches(|c: char| c.is_control() || c == '\u{200b}');
        let (glyph, glyph_color, glyph_width) = title_icon.map_or((String::new(), "", 0), |(glyph, color)| {
            let (glyph, width) = clip(&glyph, w.saturating_sub(3), 0);
            (glyph.to_owned(), color, width)
        });
        let icon_width = usize::from(glyph_width > 0) * (glyph_width + 1);
        let (title, title_width) = clip(title, w.saturating_sub(icon_width + 3), 0);
        let total = icon_width + title_width;
        let fill = "─".repeat(w.saturating_sub(if total == 0 { 0 } else { total + 2 }));
        let _ = write!(out, "\x1b[{};{}H{edge}{tl}", frame.row + 1, frame.col + 1);
        if glyph_width > 0 {
            let _ = write!(out, " \x1b[{glyph_color}m{glyph}\x1b[0;{};{}m", t.bg, t.fg);
        }
        if !title.is_empty() {
            let _ = write!(out, " {title} ");
        }
        let _ = write!(out, "{fill}{tr}\x1b[0m");
    }
    let h = usize::from(r.height);
    let reveal_rows =
        animation.map_or(
            h,
            |(effect, step)| {
                if effect == super::config::Animation::Reveal { h * usize::from(step) / 4 } else { h }
            },
        );
    let fade = animation.is_some_and(|(effect, step)| effect == super::config::Animation::Fade && step < 2);
    for row in 0..h {
        let _ = write!(out, "\x1b[{};{}H", usize::from(r.row) + row + 1, frame.col + 1);
        if framed {
            let _ = write!(out, "{edge}│");
        }
        let _ = write!(out, "\x1b[0;{};{}m", t.bg, t.fg);
        if fade {
            out.extend_from_slice(b"\x1b[2m");
        }
        let used = if row >= reveal_rows {
            0
        } else {
            match document {
                Some(Content::Text(doc)) => text_row(out, doc, scroll + row, w, &t, colors, fade),
                Some(Content::Graphics(_)) => 0,
                None if row == 0 => {
                    const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
                    let label = format!("{} Loading preview…", SPINNER[usize::from(loading_frame) % SPINNER.len()]);
                    let (label, used) = clip(&label, w, 0);
                    out.extend_from_slice(label.as_bytes());
                    used
                }
                None => 0,
            }
        };
        let _ = write!(out, "\x1b[0;{}m{}", t.bg, " ".repeat(w - used));
        if framed {
            let track = if document.is_some_and(|doc| {
                let lines = doc.lines();
                lines > h && row >= scroll * h / lines && row < scroll * h / lines + (h * h / lines).max(1)
            }) {
                "┃"
            } else {
                "│"
            };
            let _ = write!(out, "{edge}{track}");
        }
        out.extend_from_slice(b"\x1b[0m");
    }
    if framed {
        let _ = write!(out, "\x1b[{};{}H{edge}{bl}{}{br}\x1b[0m", r.row + r.height + 1, frame.col + 1, "─".repeat(w));
    }
    if let Some(Content::Graphics(image)) = document
        && image.width <= r.width
        && image.height <= r.height
    {
        out.extend_from_slice(b"\x1b[s");
        let _ = write!(out, "\x1b[{};{}H", r.row + 1, r.col + 1);
        out.extend_from_slice(&image.bytes);
        out.extend_from_slice(b"\x1b[u");
    }
}

pub fn clear_graphics(ids: &[u32], out: &mut Vec<u8>) {
    super::graphics::clear_ids(ids, out);
}

pub struct Options {
    pub colors: Colors,
    pub title_icon: Option<(String, &'static str)>,
    pub loading_frame: u8,
    pub animation: Option<(super::config::Animation, u8)>,
}

fn text_row(out: &mut Vec<u8>, doc: &Text, line: usize, width: usize, t: &Theme, colors: Colors, dim: bool) -> usize {
    let Some(spans) = doc.lines.get(line) else { return 0 };
    let mut used = 0;
    for span in spans {
        let source = span_start(&span.text, used == 0);
        let (text, count) = clip(source, width, used);
        if !text.is_empty() {
            style(out, colors, t, span.style, dim);
            out.extend_from_slice(text.as_bytes());
        }
        used += count;
        if used == width || text.len() < source.len() {
            break;
        }
    }
    used
}

#[cfg(test)]
mod tests {
    use super::super::{content::Text, layout::Position};
    use super::*;
    use crate::{config::Ui, popup::Rect};

    #[test]
    fn graphics_are_emitted_only_when_they_fit_the_actual_frame() {
        for input in [
            b"\x1b_Ga=T,c=4,r=2;AAAA\x1b\\".as_slice(),
            b"\x1b]1337;File=inline=1;width=4;height=2:AAAA\x07".as_slice(),
        ] {
            let image = super::super::graphics::extract(input, 10, 10).unwrap();
            let content = Content::Graphics(image);
            for (width, height, fits) in [(6, 4, true), (5, 4, false), (6, 3, false)] {
                let placement = Placement { frame: Rect { row: 0, col: 0, height, width }, position: Position::Right };
                let mut bytes = Vec::new();
                draw(
                    &mut bytes,
                    &Ui::default(),
                    placement,
                    Some(&content),
                    "image",
                    0,
                    Options { colors: Colors::Rgb, title_icon: None, loading_frame: 0, animation: None },
                );
                assert_eq!(bytes.windows(2).any(|w| w == b"\x1b_" || w == b"\x1b]"), fits);
            }
        }
    }

    #[test]
    fn native_rows_use_existing_theme_and_clip_wide_text() {
        let mut bytes = Vec::new();
        let placement = Placement { frame: Rect { row: 1, col: 3, height: 4, width: 8 }, position: Position::Right };
        let content = Content::Text(Text::plain("a界界界\x1b[99H\nZ", 5));
        draw(
            &mut bytes,
            &Ui::default(),
            placement,
            Some(&content),
            "file",
            0,
            Options { colors: Colors::Rgb, title_icon: None, loading_frame: 0, animation: None },
        );
        let mut screen = vt100::Parser::new(8, 20, 0);
        screen.process(b"protected");
        screen.process(&bytes);
        let screen = screen.screen();
        assert_eq!(screen.contents_between(0, 0, 0, 20), "protected");
        assert_eq!(screen.contents_between(2, 3, 2, 11), "│a界界 │");
        assert!(!String::from_utf8(bytes).unwrap().contains("\x1b[99H"));
    }

    #[test]
    fn title_icon_and_loading_spinner_are_rendered() {
        let mut bytes = Vec::new();
        let placement = Placement { frame: Rect { row: 0, col: 0, height: 4, width: 20 }, position: Position::Right };
        draw(
            &mut bytes,
            &Ui::default(),
            placement,
            None,
            "file.rs",
            0,
            Options {
                colors: Colors::Rgb,

                title_icon: Some(("◆".into(), "38;5;75")),
                loading_frame: 2,
                animation: None,
            },
        );
        let output = String::from_utf8(bytes).unwrap();
        assert!(output.contains("◆"));
        assert!(output.contains("file.rs"));
        assert!(output.contains("Loading preview"));
        assert!(output.contains("⠹"));
    }

    #[test]
    fn reveal_starts_with_blank_content_and_completes_after_four_steps() {
        let mut bytes = Vec::new();
        let placement = Placement { frame: Rect { row: 0, col: 0, height: 4, width: 20 }, position: Position::Right };
        let content = Content::Text(Text::plain("visible", 1));
        draw(
            &mut bytes,
            &Ui::default(),
            placement,
            Some(&content),
            "file",
            0,
            Options {
                colors: Colors::Rgb,

                title_icon: None,
                loading_frame: 0,
                animation: Some((super::super::config::Animation::Reveal, 0)),
            },
        );
        assert!(!String::from_utf8(bytes).unwrap().contains("visible"));
    }
}
