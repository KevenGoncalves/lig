//! The automatic update check (`[update]`): `lig shell` looks for a new release in the
//! background, and the next terminal opened asks about it, or only tells, before its shell starts.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::config::{Config, Update};

const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// `~/.local/state/lig/update.json`.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct State {
    /// When the last check was made, in seconds since the epoch.
    checked: u64,
    /// A newer release the check found that no terminal has asked about yet.
    available: Option<String>,
}

fn state_path() -> PathBuf {
    crate::state_dir().join("update.json")
}

fn load(path: &Path) -> State {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default()
}

/// Written whole, then renamed over the old one, so a terminal opening meanwhile reads either.
fn save(path: &Path, state: &State) {
    let Some(dir) = path.parent() else { return };
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    let ok = std::fs::create_dir_all(dir).is_ok()
        && serde_json::to_vec(state).is_ok_and(|json| std::fs::write(&tmp, json).is_ok())
        && std::fs::rename(&tmp, path).is_ok();
    if !ok {
        let _ = std::fs::remove_file(&tmp);
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// `[update]`, without the warning about a bad config file that `lig shell` gives anyway.
fn settings() -> Update {
    let text = std::fs::read_to_string(crate::config::config_path()).unwrap_or_default();
    Config::parse(&text).map(|c| c.update).unwrap_or_default()
}

/// Whether to check at all: not in a development build or in CI, nor when it isn't [`wanted`].
fn enabled(settings: &Update, exe: &Path) -> bool {
    !cfg!(debug_assertions) && std::env::var_os("CI").is_none() && wanted(settings, exe)
}

/// Not when it's off (or set to anything unknown), or for a lig from Nix (whose store can't be written to, and whose updates
/// come with the flake or channel).
fn wanted(settings: &Update, exe: &Path) -> bool {
    matches!(settings.mode.as_str(), "prompt" | "reminder") && !exe.starts_with("/nix/store")
}

fn this_exe() -> Option<PathBuf> {
    std::env::current_exe().ok()?.canonicalize().ok()
}

fn newer(version: &str) -> bool {
    crate::version_key(version) > crate::version_key(CURRENT)
}

/// What `checked` says while a check runs: the next one is due in ten minutes, not in `days`, so
/// a terminal closed before the answer came doesn't put it off.
fn started(days: u64, now: u64) -> u64 {
    now.saturating_sub(days.saturating_mul(24 * 3600)).saturating_add(600)
}

/// Whether a check is due, `days` after the last one.
fn due(state: &State, days: u64, now: u64) -> bool {
    now.saturating_sub(state.checked) >= days.saturating_mul(24 * 3600)
}

/// In `lig shell`: looks up the latest release on a thread, when a check is due, and keeps it
/// for the next terminal to ask about.
pub fn check_in_background() {
    let settings = settings();
    if !this_exe().is_some_and(|exe| enabled(&settings, &exe)) {
        return;
    }
    let path = state_path();
    let before = load(&path);
    if !due(&before, settings.days, now()) {
        return;
    }
    std::thread::spawn(move || {
        // Taken first, so terminals opened during the lookup don't look too.
        save(&path, &State { checked: started(settings.days, now()), ..load(&path) });
        match crate::latest_release() {
            Ok((_, latest)) => {
                crate::log(&format!("update: the latest release is {latest}"));
                save(&path, &State { checked: now(), available: newer(&latest).then_some(latest) });
            }
            Err(e) => {
                // Offline, say: the next terminal tries again.
                crate::log(&format!("update: checking failed: {e:#}"));
                save(&path, &State { checked: before.checked, ..load(&path) });
            }
        }
    });
}

/// Before a terminal's shell starts: when the check found a new release, asks whether to install
/// it. The path of the new lig when it was installed, for the caller to run instead of this one.
pub fn ask_at_start() -> Option<PathBuf> {
    let settings = settings();
    let exe = this_exe()?;
    if !enabled(&settings, &exe) || !crate::term::is_terminal() {
        return None;
    }
    let path = state_path();
    let mut state = load(&path);
    let latest = state.available.take()?;
    // Asked once: terminals opening now don't ask too, and after a no the next check asks again.
    save(&path, &state);
    if !newer(&latest) {
        return None; // Already installed some other way.
    }
    if let Some(text) = reminder(&settings.mode, &latest, crate::package_manager(&exe).map(|(_, how)| how)) {
        println!("{text}");
        return None;
    }
    print!("lig: {CURRENT} → {latest} is ready. Update now? [Y/n] ");
    let _ = std::io::Write::flush(&mut std::io::stdout());
    if !yes() {
        println!("lig: not now; `lig update` installs it when you want");
        return None;
    }
    let installed = without_interrupts(|| {
        // The release could be newer still than the one the check found.
        let (release, latest) = crate::latest_release()?;
        crate::install_release(&release, &latest, &exe)?;
        Ok(latest)
    });
    match installed {
        Ok(latest) => {
            println!("lig: updated {CURRENT} → {latest}");
            Some(exe)
        }
        Err(e) => {
            eprintln!("lig: the update failed: {e:#}");
            eprintln!("lig: starting {CURRENT}; `lig update` tries again");
            // Pause so the message isn't lost to a shell that clears the screen.
            std::thread::sleep(Duration::from_secs(2));
            None
        }
    }
}

/// What to say instead of asking: a package manager's lig is updated there (`how`), and
/// `"reminder"` only tells. `None`: ask.
fn reminder(mode: &str, latest: &str, how: Option<&str>) -> Option<String> {
    match how {
        Some(how) => Some(format!("lig: {latest} is available (you have {CURRENT}); update it with `{how}`")),
        None if mode == "reminder" => {
            Some(format!("lig: {latest} is available (you have {CURRENT}); run `lig update` to install it"))
        }
        None => None,
    }
}

/// One key: y, Y or Enter is a yes, anything else (n, Esc, Ctrl+C) a no, as in oh-my-zsh.
#[cfg(unix)]
fn yes() -> bool {
    use nix::sys::termios::{FlushArg, LocalFlags, SetArg, SpecialCharacterIndices, tcflush, tcgetattr, tcsetattr};
    let stdin = std::io::stdin();
    let Ok(cooked) = tcgetattr(&stdin) else { return false };
    let mut one_key = cooked.clone();
    // Without ISIG, Ctrl+C is a key here: a signal would end lig, and close the tab.
    one_key.local_flags.remove(LocalFlags::ICANON | LocalFlags::ECHO | LocalFlags::ISIG);
    one_key.control_chars[SpecialCharacterIndices::VMIN as usize] = 1;
    one_key.control_chars[SpecialCharacterIndices::VTIME as usize] = 0;
    // Keys typed before the question don't answer it.
    let _ = tcflush(&stdin, FlushArg::TCIFLUSH);
    if tcsetattr(&stdin, SetArg::TCSANOW, &one_key).is_err() {
        return false;
    }
    let mut key = [0u8; 1];
    let read = crate::term::read(&mut key);
    let _ = tcsetattr(&stdin, SetArg::TCSANOW, &cooked);
    let yes = read.is_ok_and(|n| n == 1) && is_yes(key[0]);
    println!("{}", if yes { "y" } else { "n" });
    yes
}

#[cfg(windows)]
fn yes() -> bool {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line).is_ok_and(|_| line.trim().bytes().next().is_none_or(is_yes))
}

fn is_yes(key: u8) -> bool {
    matches!(key, b'y' | b'Y' | b'\r' | b'\n')
}

/// Runs `f` with Ctrl+C stopping only what it runs (curl, tar), not lig: lig ending here would
/// close the terminal tab.
fn without_interrupts<T>(f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    #[cfg(unix)]
    {
        use std::sync::{Arc, atomic::AtomicBool};
        // A handler, not SIG_IGN: programs lig starts get the default back, so Ctrl+C stops them.
        let id = signal_hook::flag::register(libc::SIGINT, Arc::new(AtomicBool::new(false))).ok();
        let result = f();
        if let Some(id) = id {
            signal_hook::low_level::unregister(id);
        }
        result
    }
    #[cfg(windows)]
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_check_is_due_days_after_the_last() {
        let day = 24 * 3600;
        let state = State { checked: 10 * day, available: None };
        assert!(!due(&state, 7, 16 * day));
        assert!(due(&state, 7, 17 * day));
        assert!(due(&State::default(), 7, 10 * day), "never checked");
        assert!(due(&state, 0, 10 * day), "days = 0 checks every time");
        assert!(!due(&state, u64::MAX, 20 * day));
    }

    #[test]
    fn a_check_cut_short_is_due_again_soon() {
        let now = 100 * 24 * 3600;
        let state = State { checked: started(7, now), available: None };
        assert!(!due(&state, 7, now + 599));
        assert!(due(&state, 7, now + 600));
    }

    #[test]
    fn state_survives_a_round_trip_and_bad_files() {
        let dir = std::env::temp_dir().join(format!("lig-update-{}", std::process::id()));
        let path = dir.join("update.json");
        let state = State { checked: 42, available: Some("9.9.9".into()) };
        save(&path, &state);
        assert_eq!(load(&path), state);
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(load(&path), State::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_later_release_is_newer() {
        assert!(newer("999.0.0"));
        assert!(!newer(CURRENT));
        assert!(!newer("0.1.0"));
    }

    #[test]
    fn off_and_nix_dont_check() {
        let on = Update { mode: "prompt".into(), ..Update::default() };
        let off = Update { mode: "off".into(), ..Update::default() };
        let home = Path::new("/home/me/.local/bin/lig");
        assert!(wanted(&on, home));
        assert!(!wanted(&off, home));
        for unknown in ["none", "remind", "Prompt", ""] {
            assert!(!wanted(&Update { mode: unknown.into(), ..Update::default() }, home), "{unknown:?}");
        }
        assert!(!wanted(&on, Path::new("/nix/store/abc-lig/bin/lig")));
    }

    #[test]
    fn package_managers_and_reminder_mode_only_tell() {
        let brew = reminder("prompt", "9.9.9", Some("brew upgrade lig")).unwrap();
        assert_eq!(brew, format!("lig: 9.9.9 is available (you have {CURRENT}); update it with `brew upgrade lig`"));
        let told = reminder("reminder", "9.9.9", None).unwrap();
        assert_eq!(told, format!("lig: 9.9.9 is available (you have {CURRENT}); run `lig update` to install it"));
        // A package manager's command, even in reminder mode: `lig update` would refuse.
        assert!(reminder("reminder", "9.9.9", Some("sudo dnf upgrade lig")).unwrap().contains("dnf"));
        assert_eq!(reminder("prompt", "9.9.9", None), None);
    }

    #[test]
    fn y_and_enter_say_yes() {
        assert!(is_yes(b'y') && is_yes(b'Y') && is_yes(b'\r') && is_yes(b'\n'));
        assert!(!is_yes(b'n') && !is_yes(0x1b) && !is_yes(0x03));
    }
}
