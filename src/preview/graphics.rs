//! Validated terminal image output from an external preview provider.
//!
//! The provider is user-configured, so only the two supported image protocols cross the
//! terminal boundary. Cursor movement and unrelated escape sequences are discarded.

use std::sync::atomic::{AtomicU32, Ordering};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Kitty,
    Iterm,
}

#[derive(Debug)]
pub struct Graphics {
    pub bytes: Vec<u8>,
    pub kitty_ids: Vec<u32>,
    pub width: u16,
    pub height: u16,
}

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

fn next_id() -> u32 {
    let process = std::process::id() & 0x7fff;
    let serial = NEXT_ID.fetch_add(1, Ordering::Relaxed) & 0xffff;
    let id = (process << 16) | serial;
    id.max(1)
}

/// Extract image sequences, assign private IDs to Kitty placements, and make both protocols
/// leave the cursor in place. `None` means no complete, usable image was present.
pub fn extract(input: &[u8], max_width: u16, max_height: u16) -> Option<Graphics> {
    let mut output = Vec::new();
    let mut protocol = None;
    let mut kitty_ids = Vec::new();
    let mut kitty_transfer = None;
    let mut kitty_last_id = None;
    let mut kitty_size = None;
    let mut image_size = None;
    let mut at = 0;
    while at + 2 < input.len() {
        if input[at] != 0x1b {
            at += 1;
            continue;
        }
        let start = at;
        let (kind, body_start) = match input.get(at + 1).copied() {
            Some(b'_') if input.get(at + 2) == Some(&b'G') => (Protocol::Kitty, at + 3),
            Some(b']') => (Protocol::Iterm, at + 2),
            _ => {
                at += 1;
                continue;
            }
        };
        let Some(end) = string_end(input, body_start, kind) else {
            at += 1;
            continue;
        };
        let body = &input[body_start..end.0];
        match kind {
            Protocol::Kitty => {
                if let Some((encoded, id, transfer, size)) =
                    kitty_sequence(body, kitty_transfer, kitty_last_id, kitty_size, max_width, max_height)
                {
                    protocol = add_protocol(protocol, kind)?;
                    output.extend_from_slice(&encoded);
                    if let Some(id) = id
                        && !kitty_ids.contains(&id)
                    {
                        kitty_ids.push(id);
                    }
                    kitty_transfer = transfer;
                    kitty_last_id = id.or(kitty_last_id);
                    kitty_size = size.or(kitty_size);
                    if let Some((width, height)) = size {
                        let (old_width, old_height) = image_size.unwrap_or((0, 0));
                        image_size = Some((old_width.max(width), old_height.max(height)));
                    }
                }
            }
            Protocol::Iterm => {
                if let Some((encoded, width, height)) = iterm_sequence(body, max_width, max_height) {
                    protocol = add_protocol(protocol, kind)?;
                    output.extend_from_slice(&encoded);
                    let (old_width, old_height) = image_size.unwrap_or((0, 0));
                    image_size = Some((old_width.max(width), old_height.max(height)));
                }
            }
        }
        at = end.1.max(start + 1);
    }
    let protocol = protocol?;
    if kitty_transfer.is_some() {
        return None;
    }
    if protocol == Protocol::Kitty && kitty_ids.is_empty() {
        return None;
    }
    let (width, height) = image_size?;
    Some(Graphics { bytes: output, kitty_ids, width, height })
}

fn add_protocol(current: Option<Protocol>, next: Protocol) -> Option<Option<Protocol>> {
    match current {
        None => Some(Some(next)),
        Some(current) if current == next => Some(Some(current)),
        Some(_) => None,
    }
}

/// The returned pair contains the string body end and the byte after BEL/ST.
fn string_end(input: &[u8], start: usize, kind: Protocol) -> Option<(usize, usize)> {
    let mut at = start;
    while at < input.len() {
        match input[at] {
            0x07 if kind == Protocol::Iterm => return Some((at, at + 1)),
            0x1b if input.get(at + 1) == Some(&b'\\') => return Some((at, at + 2)),
            _ => at += 1,
        }
    }
    None
}

fn fields(header: &[u8]) -> impl Iterator<Item = &[u8]> {
    header.split(|b| *b == b',')
}

fn split_once(input: &[u8], delimiter: u8) -> Option<(&[u8], &[u8])> {
    let at = input.iter().position(|byte| *byte == delimiter)?;
    Some((&input[..at], &input[at + 1..]))
}

fn field_value<'a>(header: &'a [u8], key: u8) -> Option<&'a [u8]> {
    fields(header).find_map(|field| field.strip_prefix(&[key, b'=']))
}

fn has_id(header: &[u8]) -> Option<u32> {
    std::str::from_utf8(field_value(header, b'i')?).ok()?.parse().ok()
}

fn kitty_sequence(
    body: &[u8],
    transfer: Option<u32>,
    last_id: Option<u32>,
    last_size: Option<(u16, u16)>,
    max_width: u16,
    max_height: u16,
) -> Option<(Vec<u8>, Option<u32>, Option<u32>, Option<(u16, u16)>)> {
    let (header, payload) = split_once(body, b';').unwrap_or((body, &[]));
    let action = field_value(header, b'a');
    let more = field_value(header, b'm') == Some(b"1");
    if fields(header).any(|field| {
        ![b"a=", b"i=", b"f=", b"s=", b"v=", b"c=", b"r=", b"m=", b"q=", b"C=", b"o="]
            .iter()
            .any(|allowed| field.starts_with(*allowed))
    }) {
        return None;
    }
    let size = match (field_value(header, b'c'), field_value(header, b'r')) {
        (Some(cols), Some(rows)) => Some((number(cols)?, number(rows)?)),
        (None, None) => last_size,
        _ => return None,
    };
    let (cols, rows) = size?;
    if cols == 0 || rows == 0 || cols > max_width || rows > max_height {
        return None;
    }
    for (key, max) in [(b's', max_width.saturating_mul(64)), (b'v', max_height.saturating_mul(64))] {
        if let Some(value) = field_value(header, key)
            && (number(value).is_none_or(|value| value == 0 || value > max))
        {
            return None;
        }
    }
    if fields(header).any(|field| [b"x=".as_slice(), b"y=", b"X=", b"Y="].iter().any(|key| field.starts_with(key))) {
        return None;
    }
    let (id, must_insert_id) = match action {
        Some(b"T") if has_id(header).is_none() => (next_id(), true),
        Some(b"T") => return None,
        Some(b"p") if has_id(header).is_none() => (transfer.or(last_id)?, true),
        Some(b"p") if has_id(header) == transfer.or(last_id) => (has_id(header)?, false),
        Some(b"p") => return None,
        None if field_value(header, b'm').is_some() => (transfer?, true),
        _ => return None,
    };
    if !payload.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-')) {
        return None;
    }
    let mut rewritten = Vec::with_capacity(body.len() + 24);
    let mut first = true;
    let mut has_c = false;
    for field in fields(header) {
        if field.is_empty() {
            continue;
        }
        if !first {
            rewritten.push(b',');
        }
        first = false;
        if field.starts_with(b"C=") {
            rewritten.extend_from_slice(b"C=1");
            has_c = true;
        } else {
            rewritten.extend_from_slice(field);
        }
    }
    if must_insert_id {
        rewritten.extend_from_slice(format!(",i={id}").as_bytes());
    }
    if !has_c {
        rewritten.extend_from_slice(b",C=1");
    }
    rewritten.push(b';');
    rewritten.extend_from_slice(payload);
    let mut result = b"\x1b_G".to_vec();
    result.extend_from_slice(&rewritten);
    result.extend_from_slice(b"\x1b\\");
    let next_transfer = if more { Some(id) } else { None };
    Some((result, Some(id), next_transfer, Some((cols, rows))))
}

fn number(value: &[u8]) -> Option<u16> {
    std::str::from_utf8(value).ok()?.parse().ok()
}

fn iterm_sequence(body: &[u8], max_width: u16, max_height: u16) -> Option<(Vec<u8>, u16, u16)> {
    let file = body.strip_prefix(b"1337;File=")?;
    let (header, payload) = split_once(file, b':')?;
    let header_fields = header.split(|b| *b == b';').collect::<Vec<_>>();
    let inline = header_fields.iter().any(|field| *field == b"inline=1");
    let width = header_fields.iter().find_map(|field| field.strip_prefix(b"width=")).and_then(number)?;
    let height = header_fields.iter().find_map(|field| field.strip_prefix(b"height=")).and_then(number)?;
    let declared_size = header_fields
        .iter()
        .find_map(|field| field.strip_prefix(b"size="))
        .map(|value| std::str::from_utf8(value).ok()?.parse::<usize>().ok())
        .flatten();
    let preserve_aspect =
        header_fields.iter().find_map(|field| field.strip_prefix(b"preserveAspectRatio=")).unwrap_or(b"1");
    if !inline
        || width == 0
        || height == 0
        || width > max_width
        || height > max_height
        || declared_size.is_some_and(|size| Some(size) != decoded_base64_len(payload))
        || !matches!(preserve_aspect, b"0" | b"1")
        || !payload.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return None;
    }
    let mut result = b"\x1b]1337;File=".to_vec();
    result.extend_from_slice(
        format!(
            "width={width};height={height};preserveAspectRatio={};inline=1;doNotMoveCursor=1",
            String::from_utf8_lossy(preserve_aspect)
        )
        .as_bytes(),
    );
    result.push(b':');
    result.extend_from_slice(payload);
    result.extend_from_slice(b"\x1b\\");
    Some((result, width, height))
}

fn decoded_base64_len(payload: &[u8]) -> Option<usize> {
    let padding = payload.iter().rev().take_while(|byte| **byte == b'=').count();
    payload.len().checked_div(4)?.checked_mul(3)?.checked_sub(padding)
}

pub fn clear_ids(ids: &[u32], out: &mut Vec<u8>) {
    for id in ids {
        out.extend_from_slice(format!("\x1b_Ga=d,d=I,i={id}\x1b\\").as_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kitty_images_are_id_tagged_cursor_stationary_and_clearable() {
        let input = b"\x1b_Ga=T,f=32,s=40,v=40,c=4,r=2,m=1,q=2;AAAA\x1b\\\x1b_Gm=0;BBBB\x1b\\";
        let image = extract(input, 10, 10).unwrap();
        assert_eq!((image.width, image.height), (4, 2));
        assert!(image.bytes.starts_with(b"\x1b_G"));
        assert_eq!(image.kitty_ids.len(), 1);
        let id = image.kitty_ids[0];
        let payload = String::from_utf8(image.bytes.clone()).unwrap();
        assert!(payload.contains(&format!("a=T,f=32,s=40,v=40,c=4,r=2,m=1,q=2,i={id}")));
        assert!(payload.contains(&format!("m=0,i={id}")));
        let mut clear = vec![];
        clear_ids(&image.kitty_ids, &mut clear);
        assert_eq!(String::from_utf8(clear).unwrap(), format!("\x1b_Ga=d,d=I,i={id}\x1b\\"));
    }

    #[test]
    fn kitty_placement_does_not_move_cursor_and_unrelated_escapes_are_dropped() {
        let image = extract(b"before\x1b[99;99H\x1b_Ga=T,c=4,r=2;AAAA\x1b\\\x1b_Ga=p;\x1b\\after", 10, 10).unwrap();
        let bytes = String::from_utf8(image.bytes).unwrap();
        assert!(bytes.contains("a=p,i="));
        assert!(bytes.contains(",C=1"));
        assert!(!bytes.contains("99;99H"));
    }

    #[test]
    fn iterm_images_are_cursor_stationary_and_other_osc_is_dropped() {
        let image =
            extract(b"\x1b]0;title\x07\x1b]1337;File=inline=1;width=4;height=2;preserveAspectRatio=0:AAAA\x07", 10, 10)
                .unwrap();
        assert!(image.bytes.starts_with(b"\x1b]1337;File="));
        assert_eq!((image.width, image.height), (4, 2));
        assert!(image.kitty_ids.is_empty());
        assert!(
            String::from_utf8(image.bytes)
                .unwrap()
                .contains("preserveAspectRatio=0;inline=1;doNotMoveCursor=1:AAAA\x1b\\")
        );
    }

    #[test]
    fn mixed_protocols_are_rejected() {
        assert!(
            extract(b"\x1b_Ga=T,c=2,r=2;AAAA\x1b\\\x1b]1337;File=width=2;height=2;inline=1:AAAA\x07", 10, 10).is_none()
        );
    }

    #[test]
    fn out_of_viewport_and_incomplete_transfers_are_rejected() {
        assert!(extract(b"\x1b_Ga=T,c=11,r=2;AAAA\x1b\\", 10, 10).is_none());
        assert!(extract(b"\x1b_Ga=T,c=4,r=2,m=1;AAAA\x1b\\", 10, 10).is_none());
        assert!(extract(b"\x1b]1337;File=width=4;height=11;inline=1:AAAA\x07", 10, 10).is_none());
    }
}
