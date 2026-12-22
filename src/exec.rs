//! Running generator commands with a timeout.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::remote::Remote;

#[derive(Debug, Default, Clone)]
pub struct Output {
    pub stdout: String,
    pub stderr: String,
    pub status: i32,
}

pub enum Cmd<'a> {
    /// Run through `bash -c` (on Windows, Git's bash, if installed).
    Shell(&'a str),
    Argv(&'a [String]),
}

/// When to end a command before its timeout.
#[derive(Default, Clone, Copy)]
pub struct Limits<'a> {
    /// Output past this many lines or bytes is left out: the command is ended, as `| head`
    /// would end it, and that counts as success.
    pub lines: Option<usize>,
    pub bytes: Option<usize>,
    /// Checked while it runs: true once its output is no longer wanted. The status is 130 then.
    pub cancelled: Option<&'a dyn Fn() -> bool>,
}

/// Runs locally, or on the host of a `lig ssh` session.
pub fn run(cmd: Cmd<'_>, cwd: &Path, env: &[(String, String)], timeout: Duration, remote: Option<&Remote>) -> Output {
    run_limited(cmd, cwd, env, timeout, remote, Limits::default())
}

/// Like [`run`], for the first `lines` lines of output only: then the command is ended, as
/// `| head` would end it, and that counts as success. For a command that lists everything
/// when only the top is wanted (`zoxide query --list`, slow with hundreds of folders).
pub fn run_head(
    cmd: Cmd<'_>,
    cwd: &Path,
    env: &[(String, String)],
    timeout: Duration,
    remote: Option<&Remote>,
    lines: usize,
) -> Output {
    run_limited(cmd, cwd, env, timeout, remote, Limits { lines: Some(lines), ..Limits::default() })
}

pub fn run_limited(
    cmd: Cmd<'_>,
    cwd: &Path,
    env: &[(String, String)],
    timeout: Duration,
    remote: Option<&Remote>,
    limits: Limits<'_>,
) -> Output {
    if let Some(r) = remote {
        let argv = r.argv(cmd, cwd, env);
        return run_limited(Cmd::Argv(&argv), Path::new(""), &[], timeout, None, limits);
    }
    let mut c = match cmd {
        Cmd::Shell(s) => {
            let Some(sh) = posix_shell() else {
                return Output {
                    stderr: "no POSIX shell for this generator".into(),
                    status: 127,
                    ..Default::default()
                };
            };
            let mut c = Command::new(sh);
            c.arg("-c").arg(s);
            c
        }
        Cmd::Argv(argv) => {
            let Some((prog, args)) = argv.split_first() else {
                return Output { status: 127, ..Default::default() };
            };
            let mut c = Command::new(prog);
            c.args(args);
            c
        }
    };
    if cwd.is_dir() {
        c.current_dir(cwd);
    }
    c.envs(env.iter().map(|(k, v)| (k, v)))
        .env("LIG_GENERATOR", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    detach(&mut c);
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return Output { stderr: e.to_string(), status: 127, ..Default::default() },
    };
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    // Set once a limit is reached: the command is ended then.
    let enough = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let reached = enough.clone();
    let cancelled = || limits.cancelled.is_some_and(|cancelled| cancelled());
    let limits = (limits.lines, limits.bytes);
    let t_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        if limits.0.is_none() && limits.1.is_none() {
            let _ = so.read_to_end(&mut b);
            return b;
        }
        let (lines, bytes) = (limits.0.unwrap_or(usize::MAX), limits.1.unwrap_or(usize::MAX));
        let mut chunk = [0u8; 8192];
        while let Ok(n) = so.read(&mut chunk) {
            if n == 0 {
                break;
            }
            b.extend_from_slice(&chunk[..n]);
            let last = b.iter().enumerate().filter(|&(_, &c)| c == b'\n').nth(lines.saturating_sub(1));
            let end = last.map_or(b.len(), |(end, _)| end + 1).min(bytes);
            if last.is_some() || b.len() >= bytes {
                b.truncate(end);
                reached.store(true, std::sync::atomic::Ordering::Relaxed);
                break;
            }
        }
        b
    });
    let t_err = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = se.read_to_end(&mut b);
        b
    });
    let deadline = Instant::now() + timeout;
    let cut = || enough.load(std::sync::atomic::Ordering::Relaxed);
    let unfinished = loop {
        if exited(&mut child) {
            break None;
        }
        if cut() {
            kill(&mut child);
            break None;
        }
        if cancelled() {
            kill(&mut child);
            break Some(130);
        }
        if Instant::now() >= deadline {
            kill(&mut child);
            break Some(124);
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    // A background process it started (`cmd &`) can hold the pipes open after it exits.
    let done = |until: Instant| {
        while !(t_out.is_finished() && t_err.is_finished()) && Instant::now() < until && !cancelled() {
            std::thread::sleep(Duration::from_millis(2));
        }
        t_out.is_finished() && t_err.is_finished()
    };
    if !done(deadline) {
        kill(&mut child);
        done(Instant::now() + Duration::from_millis(100));
    }
    let status = match (unfinished, child.wait()) {
        (Some(status), _) => status,
        _ if cut() => 0,
        (None, Ok(st)) => st.code().unwrap_or(1),
        (None, Err(_)) => 1,
    };
    let collect = |t: std::thread::JoinHandle<Vec<u8>>| {
        let bytes = if t.is_finished() { t.join().unwrap_or_default() } else { Vec::new() };
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let (stdout, stderr) = (collect(t_out), collect(t_err));
    Output { stdout, stderr, status }
}

fn posix_shell() -> Option<PathBuf> {
    if cfg!(windows) {
        // Not System32's bash.exe: that one runs in WSL, away from the user's files.
        let git = std::env::var_os("ProgramFiles").map(|p| PathBuf::from(p).join(r"Git\bin\bash.exe"));
        return git.filter(|p| p.exists());
    }
    Some(PathBuf::from(if Path::new("/bin/bash").exists() { "/bin/bash" } else { "/bin/sh" }))
}

/// Its own process group, killed as a whole on timeout; on Windows, no console window.
#[cfg(unix)]
fn detach(c: &mut Command) {
    use std::os::unix::process::CommandExt;
    c.process_group(0);
}

#[cfg(windows)]
fn detach(c: &mut Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    c.creation_flags(CREATE_NO_WINDOW);
}

/// Whether the child has exited, leaving it unreaped until `wait`: its ID, which is its process
/// group's, stays taken meanwhile, so `kill` can't reach a process that reused it.
#[cfg(unix)]
fn exited(child: &mut std::process::Child) -> bool {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let flags = libc::WEXITED | libc::WNOHANG | libc::WNOWAIT;
    let r = unsafe { libc::waitid(libc::P_PID, child.id() as libc::id_t, &mut info, flags) };
    r != 0 || info.si_signo != 0
}

#[cfg(windows)]
fn exited(child: &mut std::process::Child) -> bool {
    child.try_wait().map_or(true, |s| s.is_some())
}

#[cfg(unix)]
fn kill(child: &mut std::process::Child) {
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
}

#[cfg(windows)]
fn kill(child: &mut std::process::Child) {
    let _ = child.kill();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_background_process_holding_the_pipe_does_not_outlast_the_timeout() {
        let start = Instant::now();
        let out = run(Cmd::Shell("echo hi; sleep 5 &"), Path::new(""), &[], Duration::from_millis(300), None);
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        assert_eq!(out.status, 0);
        assert_eq!(out.stdout, "hi\n");
    }

    #[test]
    fn a_head_ends_the_command_once_its_lines_are_in() {
        let start = Instant::now();
        let endless = Cmd::Shell("i=0; while :; do echo $i; i=$((i+1)); done");
        let out = run_head(endless, Path::new(""), &[], Duration::from_secs(5), None, 3);
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        assert_eq!((out.status, out.stdout.as_str()), (0, "0\n1\n2\n"));
        // Fewer lines than asked for: all of them, as `run` gives them.
        let out = run_head(Cmd::Shell("echo a; echo b; exit 2"), Path::new(""), &[], Duration::from_secs(5), None, 3);
        assert_eq!((out.status, out.stdout.as_str()), (2, "a\nb\n"));
    }

    #[test]
    fn a_byte_limit_and_a_cancellation_end_the_command() {
        fn run(script: &str, limits: Limits<'_>) -> (i32, String) {
            let start = Instant::now();
            let out = run_limited(Cmd::Shell(script), Path::new(""), &[], Duration::from_secs(5), None, limits);
            assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
            (out.status, out.stdout)
        }
        let bytes = Limits { bytes: Some(5), ..Limits::default() };
        assert_eq!(run("while :; do echo abc; done", bytes), (0, "abc\na".into()));
        let both = Limits { lines: Some(1), ..bytes };
        assert_eq!(run("while :; do echo abc; done", both), (0, "abc\n".into()));
        let cancel = |script| {
            let start = Instant::now();
            let cancelled = || start.elapsed() > Duration::from_millis(300);
            run(script, Limits { cancelled: Some(&cancelled), ..Limits::default() }).0
        };
        assert_eq!(cancel("sleep 5"), 130);
        // Also when only a background process is left.
        assert_eq!(cancel("sleep 5 &"), 0);
    }

    #[test]
    fn exit_codes_and_timeouts() {
        assert_eq!(run(Cmd::Shell("exit 3"), Path::new(""), &[], Duration::from_secs(5), None).status, 3);
        let start = Instant::now();
        let out = run(Cmd::Shell("echo a; sleep 5"), Path::new(""), &[], Duration::from_millis(200), None);
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        assert_eq!((out.status, out.stdout.as_str()), (124, "a\n"));
    }
}
