//! Keeps escape strings whole across writes to the terminal, on Windows (issue #77). There lig
//! writes to a console host (ConPTY). One that gets a string split over two writes can draw
//! between the halves, which ends the string early: the terminal then prints the rest, an
//! image's base64 data, as text. Strings are kitty's images (APC, `ESC _`), sixel (DCS,
//! `ESC P`), OSC (`ESC ]`, iTerm2's images, the clipboard), and the rarely seen `ESC X` and
//! `ESC ^`; they end with ST (`ESC \`), or OSC with BEL.
//!
//! Only the shell's output goes through [`SeqJoin`]: lig's own drawing goes straight out, before
//! a string that is still coming.

use std::time::Instant;

/// The longest unfinished string held back; a longer one goes out as it comes.
const MAX_HELD: usize = 8 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum State {
    #[default]
    Ground,
    /// After an ESC at `at`.
    Esc { at: usize },
    /// Inside a string that starts at `start`; `esc`: its last byte was ESC.
    Str { start: usize, osc: bool, esc: bool },
}

#[derive(Default)]
pub struct SeqJoin {
    state: State,
    /// The output from where an unfinished string (or a lone ESC) starts.
    held: Vec<u8>,
    /// When the bytes now held were first held back.
    since: Option<Instant>,
    /// The string now coming goes out as it comes: it outgrew [`MAX_HELD`], or waited too long.
    passing: bool,
}

impl SeqJoin {
    /// What to write now: what was held, then `data`, less an unfinished string at the end,
    /// which waits for the call that finishes it.
    pub fn feed(&mut self, data: &[u8]) -> Vec<u8> {
        let mut out = std::mem::take(&mut self.held);
        let scanned = out.len();
        out.extend_from_slice(data);
        for (i, &b) in out.iter().enumerate().skip(scanned) {
            self.step(b, i);
        }
        let from = match self.state {
            State::Ground => None,
            State::Esc { at } => Some(at),
            State::Str { start, .. } => Some(start),
        };
        match from.filter(|&at| !self.passing && out.len() - at <= MAX_HELD) {
            Some(at) => {
                self.held = out.split_off(at);
                self.shift(at);
                self.since.get_or_insert_with(Instant::now);
            }
            None => {
                // Too long to hold: the rest of it goes out as it comes.
                self.passing |= from.is_some();
                self.since = None;
                self.shift(out.len());
            }
        }
        out
    }

    /// Since when bytes have been held back, if any are.
    pub fn held_since(&self) -> Option<Instant> {
        self.since
    }

    /// What is held, to write now: the string didn't finish in time (the program may have
    /// died halfway), or the shell has ended. The rest of that string goes out as it comes.
    pub fn take(&mut self) -> Vec<u8> {
        self.since = None;
        self.passing = self.state != State::Ground;
        let held = std::mem::take(&mut self.held);
        self.shift(held.len());
        held
    }

    /// Positions in the state count from where the held bytes start: `by` bytes went out.
    fn shift(&mut self, by: usize) {
        match &mut self.state {
            State::Ground => {}
            State::Esc { at } => *at = at.saturating_sub(by),
            State::Str { start, .. } => *start = start.saturating_sub(by),
        }
    }

    fn step(&mut self, b: u8, i: usize) {
        let next = match self.state {
            State::Ground | State::Esc { .. } if b == 0x1b => State::Esc { at: i },
            State::Ground => State::Ground,
            State::Esc { at } => match b {
                b'_' | b'P' | b']' | b'X' | b'^' => State::Str { start: at, osc: b == b']', esc: false },
                _ => State::Ground,
            },
            State::Str { esc: true, .. } if b == b'\\' => State::Ground,
            // ESC and anything else ends the string (cancels it) and starts a new sequence.
            State::Str { esc: true, .. } => {
                self.state = State::Esc { at: i.saturating_sub(1) };
                return self.step(b, i);
            }
            State::Str { start, osc, .. } => match b {
                0x1b => State::Str { start, osc, esc: true },
                0x07 if osc => State::Ground,
                // CAN and SUB cancel a string.
                0x18 | 0x1a => State::Ground,
                _ => State::Str { start, osc, esc: false },
            },
        };
        // The string that went out as it came is over: the next one is held again.
        if matches!(next, State::Ground | State::Esc { .. }) {
            self.passing = false;
        }
        self.state = next;
    }
}

/// Where to cut `bytes` for a write of at most `max` bytes without splitting an escape string:
/// after the last string's end (ST or BEL) or line in reach, else at `max`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn cut(bytes: &[u8], max: usize) -> usize {
    if bytes.len() <= max {
        return bytes.len();
    }
    let reach = &bytes[..max];
    let end = reach.windows(2).rposition(|w| w == b"\x1b\\").map(|i| i + 2);
    let end = end.max(reach.iter().rposition(|&b| b == 0x07 || b == b'\n').map(|i| i + 1));
    end.filter(|&e| e > 0).unwrap_or(max)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feeds each piece, then what a flush would add: everything written, in writes.
    fn writes(pieces: &[&[u8]]) -> Vec<Vec<u8>> {
        let mut j = SeqJoin::default();
        pieces.iter().map(|p| j.feed(p)).collect()
    }

    #[test]
    fn whole_strings_and_text_go_through() {
        let all: &[u8] = b"hi \x1b_Ga=T;QUJD\x1b\\ there\x1b[2J\x1b]0;title\x07\x1bPq#0~\x1b\\";
        assert_eq!(writes(&[all]), [all]);
    }

    #[test]
    fn a_split_string_goes_out_whole() {
        assert_eq!(
            writes(&[b"text\x1b_Gm=1;QUJD", b"REVG", b"R0g=\x1b\\after"]),
            [&b"text"[..], b"", b"\x1b_Gm=1;QUJDREVGR0g=\x1b\\after"]
        );
        // Sixel and OSC (ended by BEL or ST) too.
        assert_eq!(writes(&[b"\x1bPq#0", b"~~\x1b\\"]), [&b""[..], b"\x1bPq#0~~\x1b\\"]);
        assert_eq!(writes(&[b"\x1b]1337;File=:QQ", b"==\x07x"]), [&b""[..], b"\x1b]1337;File=:QQ==\x07x"]);
    }

    #[test]
    fn a_terminator_split_between_reads_waits() {
        assert_eq!(writes(&[b"\x1b_Gm=0;QUJD\x1b", b"\\"]), [&b""[..], b"\x1b_Gm=0;QUJD\x1b\\"]);
    }

    #[test]
    fn a_trailing_escape_waits_for_what_follows() {
        assert_eq!(
            writes(&[b"abc\x1b", b"_Gm=0;QQ==\x1b\\", b"x\x1b", b"[H"]),
            [&b"abc"[..], b"\x1b_Gm=0;QQ==\x1b\\", b"x", b"\x1b[H"]
        );
    }

    #[test]
    fn only_the_unfinished_string_is_held() {
        assert_eq!(
            writes(&[b"\x1b_Gm=1;QQ==\x1b\\\x1b_Gm=0;Qk", b"I=\x1b\\"]),
            [&b"\x1b_Gm=1;QQ==\x1b\\"[..], b"\x1b_Gm=0;QkI=\x1b\\"]
        );
    }

    #[test]
    fn a_cancelled_string_is_not_held() {
        // ESC and another byte, or CAN, ends a string without ST.
        assert_eq!(writes(&[b"\x1b_Gabc\x1b[1mbold"]), [&b"\x1b_Gabc\x1b[1mbold"[..]]);
        assert_eq!(writes(&[b"\x1bPq#0\x18after"]), [&b"\x1bPq#0\x18after"[..]]);
    }

    #[test]
    fn a_string_that_does_not_end_goes_out_once_taken() {
        let mut j = SeqJoin::default();
        assert_eq!(j.feed(b"$ yazi\x1b_Gm=1;QUJD"), b"$ yazi");
        assert!(j.held_since().is_some());
        // The program died halfway: what's held goes out, and so does what comes after.
        assert_eq!(j.take(), b"\x1b_Gm=1;QUJD");
        assert!(j.held_since().is_none());
        assert_eq!(j.feed(b"\r\n$ "), b"\r\n$ ");
        // Once that string is over, the next one is held again.
        assert_eq!(j.feed(b"\x1b\\ \x1b_Gm=1;QQ"), b"\x1b\\ ");
        assert_eq!(j.feed(b"==\x1b\\"), b"\x1b_Gm=1;QQ==\x1b\\");
    }

    #[test]
    fn an_endless_string_is_not_held_forever() {
        let mut j = SeqJoin::default();
        let mut big = b"\x1b_Gm=1;".to_vec();
        big.resize(MAX_HELD + 1, b'A');
        assert_eq!(j.feed(&big).len(), big.len());
        assert_eq!(j.feed(b"BBBB"), b"BBBB");
        assert_eq!(j.feed(b"\x1b\\\x1b_Gm=0;"), b"\x1b\\");
    }

    #[test]
    fn writes_are_cut_after_a_string_or_line() {
        let data = b"\x1b_Gm=1;AAAA\x1b\\\x1b_Gm=1;BBBB\x1b\\";
        assert_eq!(cut(data, data.len()), data.len());
        assert_eq!(cut(data, 20), 13);
        assert_eq!(cut(b"line\nmore text", 8), 5);
        assert_eq!(cut(b"no break here", 4), 4);
    }
}
