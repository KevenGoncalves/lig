//! What lig shows by itself, when no external tool can.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::Path;

use super::content::{Style, Text, TextBuilder};

const FAINT: Style = Style {
    fg: None,
    bg: None,
    bold: false,
    faint: true,
    italic: false,
    underline: false,
    inverse: false,
    strike: false,
};

/// Entries read from a folder; the rest are not counted.
const MAX_ENTRIES: usize = 10_000;

pub fn message(text: &str) -> Text {
    let mut doc = TextBuilder::new(1);
    doc.push(text, FAINT);
    doc.finish()
}

pub fn error(error: &io::Error) -> Text {
    message(&format!("Cannot open: {}", error.kind()))
}

/// A note instead of the contents, if they aren't text.
pub fn binary(path: &Path, len: u64) -> Option<Text> {
    let mut start = Vec::new();
    File::open(path).ok()?.take(8192).read_to_end(&mut start).ok()?;
    let utf16 = start.starts_with(&[0xff, 0xfe]) || start.starts_with(&[0xfe, 0xff]);
    (start.contains(&0) && !utf16).then(|| message(&format!("Binary file, {}", size(len))))
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    for unit in ["bytes", "KB", "MB", "GB"] {
        if value < 1000.0 {
            return if unit == "bytes" { format!("{bytes} bytes") } else { format!("{value:.1} {unit}") };
        }
        value /= 1000.0;
    }
    format!("{value:.1} TB")
}

/// The file's first lines, numbered.
pub fn file(path: &Path, max_lines: usize, max_bytes: usize) -> io::Result<Text> {
    let mut bytes = Vec::new();
    File::open(path)?.take(max_bytes as u64).read_to_end(&mut bytes)?;
    if bytes.is_empty() {
        return Ok(message("Empty file"));
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().take(max_lines).collect();
    let width = lines.len().to_string().len().max(2);
    let mut doc = TextBuilder::new(max_lines);
    for (i, line) in lines.iter().enumerate() {
        doc.push(&format!("{:>width$} ", i + 1), FAINT);
        doc.push(line, Style::default());
        doc.newline();
    }
    Ok(doc.finish())
}

/// The folder's entries, folders first.
pub fn folder(path: &Path, max_lines: usize) -> io::Result<Text> {
    let mut entries: Vec<(bool, String)> = fs::read_dir(path)?
        .flatten()
        .take(MAX_ENTRIES)
        .map(|entry| {
            let kind = entry.file_type();
            let folder = kind.is_ok_and(|kind| kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()));
            (!folder, entry.file_name().to_string_lossy().into_owned())
        })
        .collect();
    if entries.is_empty() {
        return Ok(message("Empty folder"));
    }
    entries.sort_by_cached_key(|(file, name)| (*file, name.to_lowercase()));
    let shown = if entries.len() > max_lines { max_lines - 1 } else { entries.len() };
    let mut doc = TextBuilder::new(max_lines);
    for (file, name) in &entries[..shown] {
        let style = Style { bold: !file, ..Style::default() };
        doc.push(name, style);
        if !file {
            doc.push(std::path::MAIN_SEPARATOR_STR, style);
        }
        doc.newline();
    }
    if shown < entries.len() {
        doc.push(&format!("… {} more", entries.len() - shown), FAINT);
    }
    Ok(doc.finish())
}
