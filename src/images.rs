//! Images in the shell's output. Terminals move their cursor past an image they draw, but
//! lig's screen model skips the escape strings that carry images (kitty's graphics protocol,
//! sixel, iTerm2's inline files), so its cursor stays behind (issue #53). [`Placements`]
//! finds where an image is drawn, so lig can ask the terminal where its cursor went.

/// Enough of a string's start to tell what it does.
const HEAD_MAX: usize = 256;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    Esc,
    /// Inside an escape string; `esc`: its last byte was ESC (the start of ST, or of a
    /// sequence that cancels it).
    Str {
        kind: Kind,
        esc: bool,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `ESC _`: kitty's graphics commands.
    Apc,
    /// `ESC P`: sixel.
    Dcs,
    /// `ESC ]`: iTerm2's inline files.
    Osc,
    /// `ESC X` and `ESC ^`: nothing to look at.
    Other,
}

/// Scans output, in as many pieces as it comes in, for images that move the cursor.
#[derive(Default)]
pub struct Placements {
    state: State,
    head: Vec<u8>,
    /// A chunked kitty transfer is on, and draws its image when the last chunk comes.
    kitty_chunks: Option<bool>,
    /// An iTerm2 multipart file is on, and is drawn when it ends.
    iterm_inline: Option<bool>,
}

impl Placements {
    /// Where in `bytes` the first image ends (the index after it), if one does. Scanning
    /// stops there: the caller passes the rest again.
    pub fn placed(&mut self, bytes: &[u8]) -> Option<usize> {
        for (i, &b) in bytes.iter().enumerate() {
            if self.step(b) {
                return Some(i + 1);
            }
        }
        None
    }

    fn step(&mut self, b: u8) -> bool {
        match self.state {
            State::Ground => {
                if b == 0x1b {
                    self.state = State::Esc;
                }
            }
            State::Esc => self.escape(b),
            State::Str { kind, esc } => {
                if esc && b == b'\\' || kind == Kind::Osc && b == 0x07 {
                    self.state = State::Ground;
                    return self.finished(kind);
                }
                if esc {
                    // ESC and anything but `\` cancel the string and start a sequence.
                    self.escape(b);
                } else if b == 0x18 || b == 0x1a {
                    // CAN and SUB cancel it.
                    self.state = State::Ground;
                } else if b == 0x1b {
                    self.state = State::Str { kind, esc: true };
                } else if self.head.len() < HEAD_MAX {
                    self.head.push(b);
                }
            }
        }
        false
    }

    fn escape(&mut self, b: u8) {
        let kind = match b {
            b'_' => Kind::Apc,
            b'P' => Kind::Dcs,
            b']' => Kind::Osc,
            b'X' | b'^' => Kind::Other,
            0x1b => {
                self.state = State::Esc;
                return;
            }
            _ => {
                self.state = State::Ground;
                return;
            }
        };
        self.head.clear();
        self.state = State::Str { kind, esc: false };
    }

    /// A string ended: whether it drew an image.
    fn finished(&mut self, kind: Kind) -> bool {
        let head = std::mem::take(&mut self.head);
        match kind {
            Kind::Apc => head.strip_prefix(b"G").is_some_and(|keys| self.kitty(keys)),
            // Sixel: `ESC P` parameters `q`.
            Kind::Dcs => head.iter().find(|b| !matches!(b, b'0'..=b'9' | b';')) == Some(&b'q'),
            Kind::Osc => self.iterm(&head),
            Kind::Other => false,
        }
    }

    /// `keys`: a graphics command's `key=value,…` (and `;` and its data).
    fn kitty(&mut self, keys: &[u8]) -> bool {
        let keys = keys.split(|&b| b == b';').next().unwrap_or_default();
        let value = |key: u8| {
            keys.split(|&b| b == b',').find_map(|kv| match kv {
                [k, b'=', v @ ..] if *k == key => Some(v),
                _ => None,
            })
        };
        let more = value(b'm') == Some(b"1");
        // Later chunks carry only `m` (and `q`): the first chunk said what the transfer does.
        let draws = match self.kitty_chunks.take() {
            Some(draws) => draws,
            // Transmit only by default. `C=1` keeps the cursor still, and `U=1` draws through
            // placeholder characters, which move the cursor as text does.
            None => matches!(value(b'a'), Some(b"T" | b"p")) && value(b'C') != Some(b"1") && value(b'U') != Some(b"1"),
        };
        if more {
            self.kitty_chunks = Some(draws);
            return false;
        }
        draws
    }

    /// `OSC 1337 ; File=…` shows a file when `inline=1`; a multipart file starts with
    /// `MultipartFile=…` and is shown at `FileEnd`.
    fn iterm(&mut self, head: &[u8]) -> bool {
        let Some(rest) = head.strip_prefix(b"1337;") else { return false };
        let inline = |args: &[u8]| {
            let args = args.split(|&b| b == b':').next().unwrap_or_default();
            args.split(|&b| b == b';').any(|arg| arg == b"inline=1")
        };
        if let Some(args) = rest.strip_prefix(b"File=") {
            inline(args)
        } else if let Some(args) = rest.strip_prefix(b"MultipartFile=") {
            self.iterm_inline = Some(inline(args));
            false
        } else if rest == b"FileEnd" {
            self.iterm_inline.take().unwrap_or(false)
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ends(input: &[u8]) -> Vec<usize> {
        let mut p = Placements::default();
        let (mut at, mut out) = (0, vec![]);
        while let Some(end) = p.placed(&input[at..]) {
            at += end;
            out.push(at);
        }
        out
    }

    #[test]
    fn kitty_images_that_move_the_cursor() {
        let image = b"\x1b_Ga=T,f=100,i=31;iVBORw0KGgo=\x1b\\";
        assert_eq!(ends(&[b"a".as_slice(), image, b"\r\n"].concat()), [1 + image.len()]);
        assert_eq!(ends(b"\x1b_Ga=p,i=31\x1b\\$ "), [13]);
        // Transmitting, querying, deleting, a still cursor and placeholders move nothing.
        for quiet in [
            b"\x1b_Gf=100,i=31;AAAA\x1b\\".as_slice(),
            b"\x1b_Ga=t,f=100;AAAA\x1b\\",
            b"\x1b_Ga=q,i=1;AAAA\x1b\\",
            b"\x1b_Ga=d\x1b\\",
            b"\x1b_Ga=T,C=1;AAAA\x1b\\",
            b"\x1b_Ga=T,U=1;AAAA\x1b\\",
        ] {
            assert_eq!(ends(quiet), [] as [usize; 0], "{quiet:?}");
        }
    }

    #[test]
    fn a_chunked_kitty_image_is_drawn_by_its_last_chunk() {
        let first = b"\x1b_Ga=T,f=100,m=1;AAAA\x1b\\";
        let middle = b"\x1b_Gm=1;BBBB\x1b\\";
        let last = b"\x1b_Gm=0;CCCC\x1b\\";
        let all = [first.as_slice(), middle, last, b"\r\n"].concat();
        assert_eq!(ends(&all), [all.len() - 2]);
        let sent = [b"\x1b_Ga=t,m=1;AAAA\x1b\\".as_slice(), last].concat();
        assert_eq!(ends(&sent), [] as [usize; 0]);
    }

    #[test]
    fn output_can_split_anywhere() {
        let all = [b"ls\r\n".as_slice(), b"\x1b_Ga=T,m=1;AAAA\x1b\\\x1b_Gm=0;BB\x1b\\", b"$ "].concat();
        for split in 0..all.len() {
            let mut p = Placements::default();
            let found = match p.placed(&all[..split]) {
                Some(end) => Some(end),
                None => p.placed(&all[split..]).map(|end| split + end),
            };
            assert_eq!(found, Some(all.len() - 2), "split at {split}");
        }
    }

    #[test]
    fn sixel_and_iterm_images() {
        let sixel = b"\x1bPq#0;2;0;0;0#0~~@@\x1b\\";
        assert_eq!(ends(&[sixel.as_slice(), b"x"].concat()), [sixel.len()]);
        let sixel = b"\x1bP0;1;0q\"1;1;2;2#0~~\x1b\\";
        assert_eq!(ends(sixel), [sixel.len()]);
        // Other DCS strings, as tmux's passthrough or DECRQSS, aren't images.
        assert_eq!(ends(b"\x1bP$qm\x1b\\\x1bP+q544e\x1b\\"), [] as [usize; 0]);
        let inline = b"\x1b]1337;File=size=4;inline=1:AAAA\x07";
        assert_eq!(ends(inline), [inline.len()]);
        assert_eq!(ends(b"\x1b]1337;File=name=YQ==;inline=0:AAAA\x1b\\"), [] as [usize; 0]);
        let multipart = b"\x1b]1337;MultipartFile=inline=1;size=4\x07\x1b]1337;FilePart=AAAA\x07\x1b]1337;FileEnd\x07";
        assert_eq!(ends(multipart), [multipart.len()]);
        assert_eq!(ends(b"\x1b]0;title\x07\x1b]8;;http://x\x1b\\"), [] as [usize; 0]);
    }

    #[test]
    fn a_cancelled_string_draws_nothing() {
        assert_eq!(ends(b"\x1b_Ga=T;AAAA\x18\x1b\\"), [] as [usize; 0]);
        // ESC [ ends the string and starts a CSI: no image, and scanning goes on after it.
        let after = b"\x1b_Ga=T;AA\x1b[0m\x1b_Ga=p,i=1\x1b\\";
        assert_eq!(ends(after), [after.len()]);
    }
}
