//! Program resume (OSC 7577, <https://www.superlogical.com/rex/docs/build/program-resume>),
//! with `behavior.program_resume` on.
//!
//! The terminal launched lig (the shell integration `exec`s it), so it sees lig, not the editor
//! running inside, as the pane's program. lig acts as the nested terminal the protocol describes:
//! the shell gets a token of lig's own, lig checks the reports made with it, and reports them
//! on to the terminal as lig's own record, `lig shell … -- <argv>`. Resuming that starts lig,
//! whose shell runs `<argv>` at its first prompt, so quitting the program leaves lig's shell.

use std::collections::HashMap;

/// Reports whose time is further from the clock than this are ignored.
const TIME_WINDOW: u64 = 60;
/// The longest report every terminal takes, prefix and terminator included.
const MAX_REPORT: usize = 2048;
/// Keys this side knows: a `need` for any other rejects the report.
const KNOWN: &[&str] = &["pid", "time", "argv", "cwd", "clear", "need", "mac"];

/// What a report asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Set { argv: Vec<String>, cwd: Option<String> },
    Clear,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    pub pid: u32,
    pub time: u64,
    pub action: Action,
}

/// A report that isn't taken: `Ignore` has no effect; `Reject` drops the owner's record.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    Ignore,
    Reject(u32),
}

/// Checks a report's body (between `OSC 7577 ;` and the terminator) made with `token`.
pub fn parse(body: &str, token: &str, now: u64) -> Result<Report, Refused> {
    let (signed, mac) = body.rsplit_once(":mac=").ok_or(Refused::Ignore)?;
    if mac.len() != 64 || !mac.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(Refused::Ignore);
    }
    if hex(&sha256(format!("{signed}:{token}").as_bytes())) != mac {
        return Err(Refused::Ignore);
    }
    let mut keys: HashMap<&str, &str> = HashMap::new();
    let mut malformed = false;
    for pair in signed.split(':') {
        let Some((k, v)) = pair.split_once('=') else {
            malformed = true;
            continue;
        };
        let value_ok = v.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.,+/=-".contains(&b));
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_lowercase()) || !value_ok || k == "mac" {
            malformed = true;
        }
        if keys.insert(k, v).is_some() {
            malformed = true;
        }
    }
    let number = |key: &str| -> Option<u64> {
        let v = keys.get(key)?;
        (!v.starts_with('0') && v.bytes().all(|b| b.is_ascii_digit())).then(|| v.parse().ok())?
    };
    // Without a pid there's no record to reject.
    let pid = number("pid").and_then(|p| u32::try_from(p).ok()).ok_or(Refused::Ignore)?;
    let time = number("time").ok_or(Refused::Reject(pid))?;
    if time.abs_diff(now) > TIME_WINDOW {
        return Err(Refused::Ignore);
    }
    let reject = Refused::Reject(pid);
    if malformed {
        return Err(reject);
    }
    if let Some(need) = keys.get("need")
        && need.split(',').any(|k| !KNOWN.contains(&k))
    {
        return Err(reject);
    }
    let action = match (keys.get("argv"), keys.get("clear")) {
        (Some(argv), None) => {
            let argv: Vec<String> = argv.split(',').map(text).collect::<Option<_>>().ok_or(Refused::Reject(pid))?;
            let first = &argv[0];
            // A bare name (looked up on PATH) or an absolute path.
            if first.is_empty() || first.starts_with('-') || (first.contains('/') && !first.starts_with('/')) {
                return Err(reject);
            }
            let cwd = match keys.get("cwd") {
                Some(c) => Some(text(c).filter(|c| c.starts_with('/')).ok_or(Refused::Reject(pid))?),
                None => None,
            };
            Action::Set { argv, cwd }
        }
        (None, Some(&"1")) => Action::Clear,
        _ => return Err(reject),
    };
    Ok(Report { pid, time, action })
}

/// Strict base64 (padding optional) of UTF-8 text without control characters.
fn text(value: &str) -> Option<String> {
    let trimmed = value.trim_end_matches('=');
    if value.len() - trimmed.len() > 2 || trimmed.len() % 4 == 1 || trimmed.contains('=') {
        return None;
    }
    let bytes = crate::remote::base64_decode(trimmed);
    // base64_decode skips what isn't base64: a different length means it skipped something.
    if bytes.len() != trimmed.len() * 3 / 4 || crate::remote::base64(&bytes).trim_end_matches('=') != trimmed {
        return None;
    }
    let s = String::from_utf8(bytes).ok()?;
    (!s.chars().any(char::is_control)).then_some(s)
}

/// The record lig holds at the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// A program inside lig reported it.
    Pid(u32),
    /// lig started with `-- <argv>`: the program the shell runs for it, pid unknown yet.
    Resumed,
}

/// How a pid relates to lig's shell, for [`Relay::report`].
pub trait Tree {
    /// The pid is the shell or runs under it.
    fn inside(&self, pid: u32) -> bool;
    /// `pid` runs under `ancestor`.
    fn descends(&self, pid: u32, ancestor: u32) -> bool;
    /// The process's working directory.
    fn cwd(&self, pid: u32) -> Option<String>;
    /// The shell's jobs: its children in a process group of their own (not its subshells).
    fn shell_jobs(&self) -> Vec<u32>;
}

pub struct Relay {
    /// The terminal's token.
    outer: String,
    /// The one lig gives its shell.
    pub inner: String,
    /// lig's own pid: the owner of the records it reports.
    pid: u32,
    /// `lig shell --shell <shell> [--login] --`: the program's argv follows.
    prefix: Vec<String>,
    pub record: Option<Owner>,
    /// The latest time accepted from each pid.
    times: HashMap<u32, u64>,
}

impl Relay {
    // Windows has no relay: no `exec` puts lig in the terminal's place there.
    #[cfg_attr(windows, allow(dead_code))]
    pub fn new(outer: String, inner: String, pid: u32, prefix: Vec<String>, resumed: bool) -> Self {
        let record = resumed.then_some(Owner::Resumed);
        Relay { outer, inner, pid, prefix, record, times: HashMap::new() }
    }

    /// A report from inside lig: what to send the terminal, if anything.
    pub fn report(&mut self, body: &str, now: u64, tree: &impl Tree) -> Option<Vec<u8>> {
        // `?` is reserved, and says nothing.
        if body == "?" {
            return None;
        }
        let report = match parse(body, &self.inner, now) {
            Ok(r) if tree.inside(r.pid) => r,
            Ok(r) => return self.drop_owner(r.pid, now),
            Err(Refused::Ignore) => return None,
            Err(Refused::Reject(pid)) => return self.drop_owner(pid, now),
        };
        if self.times.get(&report.pid).is_some_and(|&t| report.time < t) {
            return None;
        }
        self.times.insert(report.pid, report.time);
        match report.action {
            Action::Clear => match self.record {
                // The resumed program's pid isn't known: a clear from inside is its.
                Some(Owner::Pid(p)) if p != report.pid => None,
                Some(_) => self.clear(now),
                None => None,
            },
            Action::Set { argv, cwd } => {
                // The ancestor's record comes first (a wrapper over the program it starts).
                if let Some(Owner::Pid(owner)) = self.record
                    && owner != report.pid
                    && tree.inside(owner)
                    && tree.descends(report.pid, owner)
                {
                    return None;
                }
                self.record = Some(Owner::Pid(report.pid));
                let cwd = cwd.or_else(|| tree.cwd(report.pid));
                let out = self.encode(Some((&argv, cwd.as_deref())), now);
                // Too long for every terminal to take: the old record is wrong now, so drop it.
                if out.len() > MAX_REPORT {
                    return self.clear(now);
                }
                Some(out)
            }
        }
    }

    /// At a prompt: drop the record whose program has ended.
    pub fn at_prompt(&mut self, now: u64, tree: &impl Tree) -> Option<Vec<u8>> {
        match self.record? {
            Owner::Pid(p) if tree.inside(p) => None,
            Owner::Pid(_) => self.clear(now),
            Owner::Resumed => match tree.shell_jobs()[..] {
                [] => self.clear(now),
                // Stopped (Ctrl+Z): the shell's only job is the program.
                [child] => {
                    self.record = Some(Owner::Pid(child));
                    None
                }
                _ => None,
            },
        }
    }

    fn drop_owner(&mut self, pid: u32, now: u64) -> Option<Vec<u8>> {
        if self.record == Some(Owner::Pid(pid)) { self.clear(now) } else { None }
    }

    fn clear(&mut self, now: u64) -> Option<Vec<u8>> {
        self.record = None;
        Some(self.encode(None, now))
    }

    /// lig's report to the terminal: `argv` and `cwd` to resume, or `None` to clear.
    fn encode(&self, set: Option<(&[String], Option<&str>)>, now: u64) -> Vec<u8> {
        let mut body = format!("pid={}:time={now}", self.pid);
        match set {
            Some((argv, cwd)) => {
                let all: Vec<String> =
                    self.prefix.iter().chain(argv).map(|a| crate::remote::base64(a.as_bytes())).collect();
                body += &format!(":argv={}", all.join(","));
                if let Some(cwd) = cwd {
                    body += &format!(":cwd={}", crate::remote::base64(cwd.as_bytes()));
                }
            }
            None => body += ":clear=1",
        }
        let mac = hex(&sha256(format!("{body}:{}", self.outer).as_bytes()));
        format!("\x1b]7577;{body}:mac={mac}\x1b\\").into_bytes()
    }
}

/// A token for the shell: 32 characters of `[A-Za-z0-9_-]` from the system's random source.
#[cfg(unix)]
pub fn token() -> Option<String> {
    use std::io::Read;
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-";
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom").ok()?.read_exact(&mut bytes).ok()?;
    Some(bytes.iter().map(|b| ABC[usize::from(b & 63)] as char).collect())
}

/// Seconds since the epoch.
pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 (FIPS 180-4).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98,
        0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786,
        0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8,
        0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
        0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819,
        0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a,
        0x5b9cca4f, 0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] =
        [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&(data.len() as u64 * 8).to_be_bytes());
    for block in msg.chunks(64) {
        let mut w = [0u32; 64];
        for (i, word) in block.chunks(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            (hh, g, f, e, d, c, b, a) = (g, f, e, d.wrapping_add(t1), c, b, a, t1.wrapping_add(t2));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, x) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_be_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_795_543_200;
    const TOKEN: &str = "dummy-token-replace-me";

    fn b64(s: &str) -> String {
        crate::remote::base64(s.as_bytes())
    }

    fn signed(body: &str, token: &str) -> String {
        format!("{body}:mac={}", hex(&sha256(format!("{body}:{token}").as_bytes())))
    }

    /// pid 100 is the shell; 101 runs under it, 102 under 101; 7 is elsewhere.
    struct Fake {
        children: Vec<u32>,
    }

    impl Tree for Fake {
        fn inside(&self, pid: u32) -> bool {
            matches!(pid, 100..=102)
        }
        fn descends(&self, pid: u32, ancestor: u32) -> bool {
            matches!((pid, ancestor), (101 | 102, 100) | (102, 101))
        }
        fn cwd(&self, _: u32) -> Option<String> {
            Some("/home/me".into())
        }
        fn shell_jobs(&self) -> Vec<u32> {
            self.children.clone()
        }
    }

    const FAKE: Fake = Fake { children: vec![] };

    fn relay(resumed: bool) -> Relay {
        let prefix = ["/usr/bin/lig", "shell", "--shell", "/bin/zsh", "--"].map(String::from).to_vec();
        Relay::new("outer-token".into(), TOKEN.into(), 50, prefix, resumed)
    }

    /// The fields of what lig sends, mac checked with the terminal's token.
    fn sent(out: &[u8]) -> Report {
        let s = std::str::from_utf8(out).unwrap();
        let body = s.strip_prefix("\x1b]7577;").unwrap().strip_suffix("\x1b\\").unwrap();
        parse(body, "outer-token", NOW).unwrap()
    }

    #[test]
    fn sha256_matches_known_digests() {
        assert_eq!(hex(&sha256(b"")), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let long = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(hex(&sha256(long)), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
        assert_eq!(hex(&sha256(&[b'a'; 1000])), "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3");
    }

    #[test]
    fn reads_the_specs_example() {
        let argv = "bnZpbQ==,LVM=,L2hvbWUvdXNlci8ubG9jYWwvc3RhdGUvbnZpbS9zZXNzaW9ucy84ZjJjMWQudmlt";
        let body = signed(&format!("pid=74877:time={NOW}:argv={argv}"), TOKEN);
        let r = parse(&body, TOKEN, NOW).unwrap();
        let path = "/home/user/.local/state/nvim/sessions/8f2c1d.vim";
        assert_eq!(
            r,
            Report {
                pid: 74877,
                time: NOW,
                action: Action::Set { argv: vec!["nvim".into(), "-S".into(), path.into()], cwd: None }
            }
        );
        let clear = signed(&format!("pid=74877:time={NOW}:clear=1"), TOKEN);
        assert_eq!(parse(&clear, TOKEN, NOW).unwrap().action, Action::Clear);
    }

    #[test]
    fn a_bad_mac_or_time_is_ignored_and_a_bad_record_rejected() {
        let ok = format!("pid=9:time={NOW}:argv={}", b64("vim"));
        assert_eq!(parse(&signed(&ok, "other"), TOKEN, NOW), Err(Refused::Ignore));
        assert_eq!(parse(&format!("{ok}:mac={}", "0".repeat(64)), TOKEN, NOW), Err(Refused::Ignore));
        assert_eq!(parse(&signed(&ok, TOKEN), TOKEN, NOW + 61), Err(Refused::Ignore));
        assert!(parse(&signed(&ok, TOKEN), TOKEN, NOW + 60).is_ok());
        let rejected = |body: &str| parse(&signed(body, TOKEN), TOKEN, NOW) == Err(Refused::Reject(9));
        assert!(rejected(&format!("pid=9:time={NOW}:argv={}", b64("bin/vim"))), "relative path");
        assert!(rejected(&format!("pid=9:time={NOW}:argv={}", b64("-vim"))), "option first");
        assert!(rejected(&format!("pid=9:time={NOW}:argv={},", b64(""))), "empty program");
        assert!(rejected(&format!("pid=9:time={NOW}:argv={}:clear=1", b64("vim"))), "both");
        assert!(rejected(&format!("pid=9:time={NOW}")), "neither");
        assert!(rejected(&format!("pid=9:time={NOW}:argv={}:cwd={}", b64("vim"), b64("rel"))), "relative cwd");
        assert!(rejected(&format!("pid=9:time={NOW}:argv={}:need=env", b64("vim"))), "unknown need");
        assert!(rejected(&format!("pid=9:time={NOW}:argv={}:argv={}", b64("vim"), b64("vi"))), "repeated");
        assert!(rejected(&format!("pid=9:time={NOW}:argv={}", b64("vim\ta"))), "control character");
        assert!(rejected(&format!("pid=9:time={NOW}:argv=dmlt!")), "not base64");
        assert!(rejected(&format!("pid=9:time={NOW}:argv=dmlt=a")), "padding inside");
        // Unknown keys are fine unless needed; so is base64 without its padding.
        assert!(parse(&signed(&format!("pid=9:time={NOW}:argv=bnZpbQ:x=y"), TOKEN), TOKEN, NOW).is_ok());
        assert!(parse(&signed(&format!("pid=9:time={NOW}:argv={}:need=cwd", b64("vim")), TOKEN), TOKEN, NOW).is_ok());
    }

    #[test]
    fn a_report_from_inside_becomes_ligs_own() {
        let mut r = relay(false);
        let body = signed(&format!("pid=101:time={NOW}:argv={},{}", b64("nvim"), b64("-S")), TOKEN);
        let out = r.report(&body, NOW, &FAKE).unwrap();
        let argv = ["/usr/bin/lig", "shell", "--shell", "/bin/zsh", "--", "nvim", "-S"].map(String::from).to_vec();
        assert_eq!(
            sent(&out),
            Report { pid: 50, time: NOW, action: Action::Set { argv, cwd: Some("/home/me".into()) } }
        );
        assert_eq!(r.record, Some(Owner::Pid(101)));
        // An older report from the same pid is ignored; a clear from another pid changes nothing.
        let old = signed(&format!("pid=101:time={}:clear=1", NOW - 1), TOKEN);
        assert_eq!(r.report(&old, NOW, &FAKE), None);
        assert_eq!(r.report(&signed(&format!("pid=100:time={NOW}:clear=1"), TOKEN), NOW, &FAKE), None);
        let clear = r.report(&signed(&format!("pid=101:time={NOW}:clear=1"), TOKEN), NOW, &FAKE).unwrap();
        assert_eq!(sent(&clear).action, Action::Clear);
        assert_eq!(r.record, None);
    }

    #[test]
    fn outside_pids_and_rejected_reports_drop_the_record() {
        let mut r = relay(false);
        let outside = signed(&format!("pid=7:time={NOW}:argv={}", b64("nvim")), TOKEN);
        assert_eq!(r.report(&outside, NOW, &FAKE), None);
        r.report(&signed(&format!("pid=101:time={NOW}:argv={}", b64("nvim")), TOKEN), NOW, &FAKE).unwrap();
        let bad = signed(&format!("pid=101:time={NOW}:argv={}", b64("rel/nvim")), TOKEN);
        assert_eq!(sent(&r.report(&bad, NOW, &FAKE).unwrap()).action, Action::Clear);
    }

    #[test]
    fn the_ancestors_record_wins() {
        let mut r = relay(false);
        r.report(&signed(&format!("pid=101:time={NOW}:argv={}", b64("wrap")), TOKEN), NOW, &FAKE).unwrap();
        assert_eq!(r.report(&signed(&format!("pid=102:time={NOW}:argv={}", b64("nvim")), TOKEN), NOW, &FAKE), None);
        assert_eq!(r.record, Some(Owner::Pid(101)));
    }

    #[test]
    fn too_long_a_record_clears_the_old_one() {
        let mut r = relay(false);
        r.report(&signed(&format!("pid=101:time={NOW}:argv={}", b64("nvim")), TOKEN), NOW, &FAKE).unwrap();
        let long = signed(&format!("pid=101:time={NOW}:argv={},{}", b64("nvim"), b64(&"x".repeat(1400))), TOKEN);
        assert_eq!(sent(&r.report(&long, NOW, &FAKE).unwrap()).action, Action::Clear);
    }

    #[test]
    fn a_prompt_clears_the_record_of_a_program_that_ended() {
        let mut r = relay(false);
        r.report(&signed(&format!("pid=101:time={NOW}:argv={}", b64("nvim")), TOKEN), NOW, &FAKE).unwrap();
        assert_eq!(r.at_prompt(NOW, &FAKE), None, "still running");
        r.record = Some(Owner::Pid(7));
        assert_eq!(sent(&r.at_prompt(NOW, &FAKE).unwrap()).action, Action::Clear);
        assert_eq!(r.at_prompt(NOW, &FAKE), None);
    }

    #[test]
    fn a_resumed_program_is_followed_by_the_shells_jobs() {
        let mut r = relay(true);
        assert_eq!(r.at_prompt(NOW, &Fake { children: vec![101] }), None);
        assert_eq!(r.record, Some(Owner::Pid(101)), "stopped: the only job is the program");
        let mut r = relay(true);
        assert_eq!(r.at_prompt(NOW, &Fake { children: vec![101, 102] }), None);
        assert_eq!(r.record, Some(Owner::Resumed));
        assert_eq!(sent(&r.at_prompt(NOW, &FAKE).unwrap()).action, Action::Clear);
        // A clear from inside is the resumed program's.
        let mut r = relay(true);
        let clear = r.report(&signed(&format!("pid=101:time={NOW}:clear=1"), TOKEN), NOW, &FAKE).unwrap();
        assert_eq!(sent(&clear).action, Action::Clear);
    }

    #[cfg(unix)]
    #[test]
    fn tokens_are_long_random_and_safe() {
        let (a, b) = (token().unwrap(), token().unwrap());
        assert_ne!(a, b);
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-'));
    }
}
