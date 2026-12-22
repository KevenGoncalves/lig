//! lig: IDE-style autocomplete for zsh, bash, fish, nushell, PowerShell and cmd, in any terminal.
//! `lig shell` ([`session`]) runs the shell in a PTY and draws the popup; [`engine`] makes the suggestions.

mod autoupdate;
mod config;
mod engine;
mod exec;
mod help;
mod history;
mod icons;
mod images;
mod keys;
#[cfg(target_os = "linux")]
mod mirror;
#[cfg(target_os = "macos")]
#[path = "mirror_macos.rs"]
mod mirror;
#[cfg(target_os = "macos")]
#[path = "mirror_argv_macos.rs"]
mod mirror_argv;
#[cfg(unix)]
mod mirror_policy;
mod nushell;
mod osc;
mod parser;
mod popup;
mod preview;
mod process;
#[cfg(target_os = "linux")]
mod procfs;
mod pty;
mod remote;
mod resume;
mod seqjoin;
mod session;
mod spec;
mod specs;
mod store;
mod term;
mod theme;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand, ValueEnum};

const PRE_ZSH: &str = include_str!("../shell/pre.zsh");
const POST_ZSH: &str = include_str!("../shell/post.zsh");
const PRE_FISH: &str = include_str!("../shell/pre.fish");
const POST_FISH: &str = include_str!("../shell/post.fish");
const PRE_BASH: &str = include_str!("../shell/pre.bash");
const POST_BASH: &str = include_str!("../shell/post.bash");
const PRE_PWSH: &str = include_str!("../shell/pre.ps1");
const PRE_NU: &str = include_str!("../shell/pre.nu");
const POST_NU: &str = include_str!("../shell/post.nu");

#[derive(Parser)]
#[command(name = "lig", version, about = "IDE-style autocomplete for your terminal")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    #[command(hide = true)]
    ShellPath { pid: u32 },
    /// Run a shell inside lig (the shell integration does this for you)
    Shell {
        /// Shell to run (default: $SHELL)
        #[arg(long)]
        shell: Option<PathBuf>,
        /// Start it as a login shell
        #[arg(long)]
        login: bool,
        /// Spaces added by the re-exec: room for the mirrored argv
        #[arg(hide = true, value_parser = parse_pad)]
        pad: Option<String>,
        /// A program for the shell to run at its first prompt (program resume, see
        /// `behavior.program_resume`)
        #[arg(last = true, value_name = "PROGRAM")]
        resume: Vec<String>,
    },
    /// Print shell integration code for fish, zsh, bash, nu or PowerShell
    Init {
        #[arg(value_enum)]
        shell: ShellKind,
        /// `pre` goes at the top of the rc file, `post` at the bottom; `all` does both
        #[arg(value_enum, default_value_t = Part::All)]
        part: Part,
    },
    /// Add lig to your fish, zsh, bash, nu or PowerShell configuration (default: your shell); for
    /// cmd, add a Windows Terminal profile
    Install {
        #[arg(value_enum)]
        shell: Option<ShellKind>,
    },
    /// Remove lig from your fish, zsh, bash, nu or PowerShell configuration, or cmd's profile
    Uninstall {
        #[arg(value_enum)]
        shell: Option<ShellKind>,
    },
    /// Manage completion specs
    Specs {
        #[command(subcommand)]
        cmd: SpecsCmd,
    },
    /// Print the suggestions for a command line (for debugging specs)
    Complete {
        /// Working directory to complete in
        #[arg(long)]
        cwd: Option<PathBuf>,
        /// Pretend this shell alias exists (`--alias gco='git checkout'`)
        #[arg(long = "alias", value_name = "NAME=VALUE")]
        aliases: Vec<String>,
        /// Text left of the cursor, e.g. "git checkout "
        line: String,
    },
    /// Check the installation
    Doctor,
    /// ssh with lig's popup on the host (zsh, bash, fish or nu there; nothing is installed)
    Ssh {
        /// Arguments for ssh: options and the destination
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// mosh with lig's popup on the host (zsh, bash, fish or nu there; nothing is installed)
    Mosh {
        /// Arguments for mosh: options and the destination
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        args: Vec<String>,
    },
    /// Update lig to the latest release on GitHub
    Update {
        /// Only check whether a newer release is available
        #[arg(long)]
        check: bool,
        /// Reinstall even if this is already the latest release
        #[arg(long)]
        force: bool,
    },
    /// List every icon (in the mode you use, next to its Unicode fallback)
    Icons,
    /// Show the name of each key you press, for the [keys] config
    Keys,
    /// Show a sample popup with your settings (or try others)
    Preview(PreviewArgs),
    /// Print the default configuration (save it to `lig config path`)
    Config {
        #[arg(value_enum, default_value_t = ConfigCmd::Default)]
        what: ConfigCmd,
    },
}

/// The hidden `lig shell` pad: only spaces, so `lig shell typo` is still an error.
fn parse_pad(s: &str) -> std::result::Result<String, String> {
    if !s.is_empty() && s.bytes().all(|b| b == b' ') {
        Ok(s.to_string())
    } else {
        Err(format!("unexpected argument '{s}'"))
    }
}

#[derive(Args)]
struct PreviewArgs {
    /// Theme: default, catppuccin, nord, dracula, gruvbox, tokyonight, light, terminal
    #[arg(long)]
    theme: Option<String>,
    /// rounded, square or none
    #[arg(long)]
    border: Option<String>,
    /// compact, normal or relaxed
    #[arg(long)]
    density: Option<String>,
    /// auto, nerd, unicode or none
    #[arg(long)]
    icons: Option<String>,
    /// auto, columns (60) or percent ("50%")
    #[arg(long)]
    width: Option<String>,
    /// rows (8) or percent ("30%")
    #[arg(long)]
    height: Option<String>,
    /// right or bottom
    #[arg(long)]
    description: Option<String>,
    /// Show every theme
    #[arg(long)]
    all: bool,
    /// Show every density
    #[arg(long)]
    densities: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ShellKind {
    Fish,
    Zsh,
    Bash,
    /// PowerShell 7
    Pwsh,
    /// Windows PowerShell 5.1
    Powershell,
    /// cmd.exe (a Windows Terminal profile; cmd has no configuration file)
    Cmd,
    /// Nushell
    Nu,
}

impl ShellKind {
    fn detect(shell: &str) -> Result<Self> {
        let name = Path::new(shell).file_name().and_then(|s| s.to_str()).unwrap_or_default().to_lowercase();
        match name.strip_suffix(".exe").unwrap_or(&name) {
            "fish" => Ok(Self::Fish),
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "pwsh" => Ok(Self::Pwsh),
            "powershell" => Ok(Self::Powershell),
            "cmd" => Ok(Self::Cmd),
            "nu" => Ok(Self::Nu),
            _ => anyhow::bail!("unsupported shell {shell:?}; specify fish, bash, zsh, nu, pwsh, powershell or cmd"),
        }
    }

    /// `$SHELL`; on Windows the shell lig was started from, or PowerShell.
    fn current() -> Result<Self> {
        #[cfg(windows)]
        {
            let parent = process::parent(std::process::id()).and_then(|(_, name)| Self::detect(&name).ok());
            Ok(parent.unwrap_or(if find_on_path("pwsh").is_some() { Self::Pwsh } else { Self::Powershell }))
        }
        #[cfg(unix)]
        Self::detect(&std::env::var("SHELL").unwrap_or_default())
    }

    fn name(self) -> &'static str {
        match self {
            ShellKind::Fish => "fish",
            ShellKind::Zsh => "zsh",
            ShellKind::Bash => "bash",
            ShellKind::Pwsh => "pwsh",
            ShellKind::Powershell => "powershell",
            ShellKind::Cmd => "cmd",
            ShellKind::Nu => "nu",
        }
    }

    fn powershell(self) -> bool {
        matches!(self, ShellKind::Pwsh | ShellKind::Powershell)
    }

    fn rc(self) -> PathBuf {
        let documents =
            || dirs::document_dir().unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join("Documents"));
        match self {
            ShellKind::Fish => {
                fish_rc(std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from), dirs::home_dir().unwrap_or_default())
            }
            ShellKind::Zsh => {
                let dir = std::env::var_os("ZDOTDIR").map(PathBuf::from).or_else(dirs::home_dir).unwrap_or_default();
                dir.join(".zshrc")
            }
            ShellKind::Bash => dirs::home_dir().unwrap_or_default().join(".bashrc"),
            ShellKind::Pwsh if cfg!(windows) => documents().join("PowerShell/Microsoft.PowerShell_profile.ps1"),
            ShellKind::Pwsh => {
                dirs::config_dir().unwrap_or_default().join("powershell/Microsoft.PowerShell_profile.ps1")
            }
            ShellKind::Powershell => documents().join("WindowsPowerShell/Microsoft.PowerShell_profile.ps1"),
            // nu reads `$XDG_CONFIG_HOME` on every system, else the system's config folder.
            ShellKind::Nu => std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|d| d.is_absolute())
                .or_else(dirs::config_dir)
                .unwrap_or_default()
                .join("nushell/config.nu"),
            // A Windows Terminal profile fragment (see `cmd_profile`).
            ShellKind::Cmd => {
                dirs::data_local_dir().unwrap_or_default().join("Microsoft/Windows Terminal/Fragments/lig/lig.json")
            }
        }
    }
}

/// A program on `PATH`, trying `PATHEXT`'s extensions on Windows.
fn find_on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_default();
    let exts: Vec<String> = if cfg!(windows) {
        std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE".into()).split(';').map(str::to_string).collect()
    } else {
        vec![String::new()]
    };
    engine::path_dirs(&path)
        .flat_map(|d| exts.iter().map(move |e| Path::new(d).join(format!("{name}{e}"))))
        .find(|p| engine::command_name(p).is_some())
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Part {
    Pre,
    Post,
    All,
}

#[derive(Clone, Copy, ValueEnum)]
enum ConfigCmd {
    Default,
    Path,
}

#[derive(Subcommand)]
enum SpecsCmd {
    /// List commands with a built-in or user spec
    List,
    /// Show where user specs and the --help cache live
    Path,
    /// Forget cached --help parsing results
    ClearCache,
    /// List the native generators spec files can use (`{"builtin": "<id>"}`)
    Generators,
    /// Start a user spec from the one lig uses (built-in, or parsed from --help)
    New {
        command: String,
        /// Parse `<command> --help` even if there is a built-in spec
        #[arg(long)]
        from_help: bool,
        /// Replace an existing user spec
        #[arg(long)]
        force: bool,
    },
    /// Report what lig can't use in spec files (default: every user spec)
    Check {
        /// Spec files, or command names in the user specs folder
        specs: Vec<String>,
    },
}

/// Append a line to the debug log when `LIG_LOG` is set.
/// Where lig keeps its sockets and per-session files: `$XDG_RUNTIME_DIR/lig`, else `lig-<uid>`
/// in the temporary folder (a shared `/tmp` must not get one name for every user).
pub fn lig_dir() -> PathBuf {
    match dirs::runtime_dir() {
        Some(runtime) => runtime.join("lig"),
        #[cfg(unix)]
        None => std::env::temp_dir().join(format!("lig-{}", unsafe { libc::geteuid() })),
        #[cfg(windows)]
        None => std::env::temp_dir().join("lig"),
    }
}

/// Writes `data` to a file beside `path`, then renames it there: another session reading
/// `path` meanwhile never sees half of it.
pub fn write_whole(path: &Path, data: impl AsRef<[u8]>) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, data).and_then(|()| std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// [`lig_dir`], made if needed: only a folder of this user's that no one else can write in.
/// Another user could create it first in a shared `/tmp` and plant links in it, which lig would
/// then write through.
pub fn private_dir() -> std::io::Result<PathBuf> {
    let dir = lig_dir();
    make_private(&dir)?;
    Ok(dir)
}

fn make_private(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        let meta = std::fs::symlink_metadata(dir)?;
        // SAFETY: geteuid has no preconditions.
        if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } {
            return Err(std::io::Error::other(format!("{} isn't a folder of this user's", dir.display())));
        }
        // Made by an older lig with the default mode: it's ours, so close it.
        if meta.mode() & 0o077 != 0 {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        }
    }
    #[cfg(windows)]
    std::fs::create_dir_all(dir)?;
    Ok(())
}

/// `~/.local/state/lig`: history and the log.
pub fn state_dir() -> PathBuf {
    dirs::state_dir().or_else(dirs::data_local_dir).unwrap_or_else(std::env::temp_dir).join("lig")
}

pub fn log(msg: &str) {
    if std::env::var_os("LIG_LOG").is_none() {
        return;
    }
    let dir = state_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("lig.log")) {
        let _ = writeln!(f, "{msg}");
    }
}

fn exe() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .map(|p| homebrew_opt(&p).filter(|opt| opt.exists()).unwrap_or(p))
        .map(|p| plain_path(&p.to_string_lossy()).to_string())
        .unwrap_or_else(|| "lig".into())
}

/// Windows' canonical paths start with `\\?\`, which shells and profiles don't expect.
fn plain_path(p: &str) -> &str {
    p.strip_prefix(r"\\?\").filter(|rest| rest.as_bytes().get(1) == Some(&b':')).unwrap_or(p)
}

/// A PowerShell single-quoted string.
fn ps_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Homebrew keeps each version in `Cellar/<formula>/<version>`, removed after an upgrade;
/// `opt/<formula>` always links to the current one.
pub(crate) fn homebrew_opt(exe: &Path) -> Option<PathBuf> {
    let parts: Vec<_> = exe.components().collect();
    let cellar = parts.iter().rposition(|c| c.as_os_str() == "Cellar")?;
    let formula = parts.get(cellar + 1)?;
    let rest = parts.get(cellar + 3..).filter(|rest| !rest.is_empty())?;
    let mut opt: PathBuf = parts[..cellar].iter().collect();
    opt.push("opt");
    opt.push(formula);
    opt.extend(rest);
    Some(opt)
}

/// The package manager that installed `exe`, and how to update lig with it.
fn package_manager(exe: &Path) -> Option<(&'static str, &'static str)> {
    if homebrew_opt(exe).is_some() {
        return Some(("Homebrew", "brew upgrade lig"));
    }
    if exe.starts_with("/nix/store") {
        return Some(("Nix", "update the flake input or channel it comes from"));
    }
    if !exe.starts_with("/usr") || exe.starts_with("/usr/local") {
        return None;
    }
    [
        ("dpkg", "-S", "apt", "sudo apt update && sudo apt install --only-upgrade lig"),
        ("rpm", "-qf", "dnf", "sudo dnf upgrade lig"),
        ("pacman", "-Qo", "pacman", "your AUR helper, e.g. yay -Syu"),
    ]
    .into_iter()
    .find(|(tool, arg, ..)| {
        std::process::Command::new(tool)
            .arg(arg)
            .arg(exe)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    })
    .map(|(_, _, name, how)| (name, how))
}

fn init_script(shell: ShellKind, part: Part) -> String {
    // PowerShell's integration is loaded by lig itself (see shell/lig.ps1); cmd has none.
    let (pre, post) = match shell {
        ShellKind::Fish => (PRE_FISH, POST_FISH),
        ShellKind::Zsh => (PRE_ZSH, POST_ZSH),
        ShellKind::Bash => (PRE_BASH, POST_BASH),
        ShellKind::Nu => (PRE_NU, POST_NU),
        ShellKind::Pwsh | ShellKind::Powershell => (PRE_PWSH, ""),
        ShellKind::Cmd => ("", ""),
    };
    let mut s = String::new();
    if part != Part::Post {
        s.push_str(pre);
    }
    if part != Part::Pre {
        s.push_str(post);
    }
    let bin = match shell {
        ShellKind::Fish => fish_quote(&exe()),
        // Inside '…' in pre.ps1.
        ShellKind::Pwsh | ShellKind::Powershell => exe().replace('\'', "''"),
        _ => exe(),
    };
    s.replace("@LIG_BIN@", &bin)
}

// Markers around the blocks `lig install` adds to the rc file.
const PRE_BEGIN: &str = "# >>> lig pre >>>";
const PRE_END: &str = "# <<< lig pre <<<";
const POST_BEGIN: &str = "# >>> lig post >>>";
const POST_END: &str = "# <<< lig post <<<";
// macOS terminals start bash as a login shell, which skips ~/.bashrc unless the login file sources it.
const LOGIN_BEGIN: &str = "# >>> lig bashrc >>>";
const LOGIN_END: &str = "# <<< lig bashrc <<<";

fn strip_block(text: &str, begin: &str, end: &str) -> String {
    let mut out = String::new();
    let mut skipping = false;
    for line in text.split_inclusive('\n') {
        let t = line.trim_end();
        if t == begin {
            skipping = true;
        } else if t == end && skipping {
            skipping = false;
        } else if !skipping {
            out.push_str(line);
        }
    }
    out
}

/// A relative `$XDG_CONFIG_HOME` is ignored.
fn fish_rc(xdg: Option<PathBuf>, home: PathBuf) -> PathBuf {
    xdg.filter(|p| p.is_absolute()).unwrap_or_else(|| home.join(".config")).join("fish/config.fish")
}

fn fish_quote(s: &str) -> String {
    format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// `text` without its UTF-8 byte order mark, and the mark (Windows PowerShell's editors write one).
fn split_bom(text: &str) -> (&str, &str) {
    text.strip_prefix('\u{feff}').map_or(("", text), |rest| ("\u{feff}", rest))
}

fn managed_body(old: &str) -> Result<String> {
    let (bom, old) = split_bom(old);
    let mut expected_end = None;
    for line in old.lines().map(str::trim_end) {
        if let Some(end) = match line {
            PRE_BEGIN => Some(PRE_END),
            POST_BEGIN => Some(POST_END),
            _ => None,
        } {
            anyhow::ensure!(expected_end.is_none(), "nested lig configuration block");
            expected_end = Some(end);
        } else if line == PRE_END || line == POST_END {
            anyhow::ensure!(expected_end == Some(line), "unmatched lig configuration marker");
            expected_end = None;
        }
    }
    anyhow::ensure!(expected_end.is_none(), "unterminated lig configuration block");
    Ok(format!("{bom}{}", strip_block(&strip_block(old, PRE_BEGIN, PRE_END), POST_BEGIN, POST_END)))
}

fn installed_text(shell: ShellKind, old: &str, bin: &str) -> Result<String> {
    let body = managed_body(old)?;
    let (bom, body) = split_bom(&body);
    let sh = shell.name();
    if shell.powershell() {
        // Only the top: lig loads the rest itself.
        let line = format!("Invoke-Expression (& {} init {sh} pre | Out-String)", ps_quote(bin));
        return Ok(format!("{bom}{PRE_BEGIN}\n{line}\n{PRE_END}\n{body}"));
    }
    let command = |part| {
        if matches!(shell, ShellKind::Nu) {
            // nu can't eval a command's output: the integration itself goes in the file.
            let script = if part == "pre" { PRE_NU } else { POST_NU };
            script.replace("@LIG_BIN@", bin).trim_end().to_string()
        } else if matches!(shell, ShellKind::Fish) {
            format!("eval ({} init fish {part} | string collect)", fish_quote(bin))
        } else {
            format!("eval \"$(\"{bin}\" init {sh} {part})\"")
        }
    };
    Ok(format!(
        "{bom}{PRE_BEGIN}\n{}\n{PRE_END}\n{body}{}{POST_BEGIN}\n{}\n{POST_END}\n",
        command("pre"),
        if body.is_empty() || body.ends_with('\n') { "" } else { "\n" },
        command("post")
    ))
}

/// Backs up the original rc file once, as `<rc>.lig-backup`.
fn install_at(shell: ShellKind, rc: &Path, bin: &str) -> Result<()> {
    let old = match std::fs::read_to_string(rc) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let new = installed_text(shell, &old, bin)?;
    std::fs::create_dir_all(rc.parent().context("configuration has no parent")?)?;
    let backup = rc.with_file_name(format!("{}.lig-backup", rc.file_name().unwrap().to_string_lossy()));
    if rc.exists() && !backup.exists() {
        std::fs::copy(rc, &backup)?;
    }
    std::fs::write(rc, new).with_context(|| format!("writing {}", rc.display()))
}

/// The file a login bash reads, in bash's order; `.bash_profile` when none exists.
fn bash_login_file(home: &Path) -> PathBuf {
    [".bash_profile", ".bash_login", ".profile"]
        .iter()
        .map(|n| home.join(n))
        .find(|p| p.exists())
        .unwrap_or_else(|| home.join(".bash_profile"))
}

fn login_text(old: &str) -> String {
    let body = strip_block(old, LOGIN_BEGIN, LOGIN_END);
    if body.contains(".bashrc") {
        return body;
    }
    let sep = if body.is_empty() || body.ends_with('\n') { "" } else { "\n" };
    format!("{body}{sep}{LOGIN_BEGIN}\n[ -r ~/.bashrc ] && . ~/.bashrc\n{LOGIN_END}\n")
}

/// Makes a login bash source `~/.bashrc`, where lig is installed.
fn install_bash_login(login: &Path) -> Result<()> {
    let old = match std::fs::read_to_string(login) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let new = login_text(&old);
    if new != old {
        std::fs::write(login, new).with_context(|| format!("writing {}", login.display()))?;
        println!("lig: updated {} so login shells read ~/.bashrc", login.display());
    }
    Ok(())
}

/// A Windows Terminal profile that runs cmd inside lig (cmd reads no configuration file).
fn cmd_profile(bin: &str) -> String {
    let profile = serde_json::json!({
        "profiles": [{
            "name": "Command Prompt (lig)",
            "commandline": format!("\"{bin}\" shell --shell cmd.exe"),
            "icon": "ms-appx:///ProfileIcons/{0caa0dad-35be-5f56-a8ff-afceeeaa6101}.png",
            "startingDirectory": "%USERPROFILE%",
        }]
    });
    serde_json::to_string_pretty(&profile).unwrap_or_default() + "\n"
}

fn install(shell: ShellKind) -> Result<()> {
    let rc = shell.rc();
    if shell == ShellKind::Cmd {
        std::fs::create_dir_all(rc.parent().context("no folder for the profile")?)?;
        std::fs::write(&rc, cmd_profile(&exe()))?;
        println!("lig: added the Windows Terminal profile \"Command Prompt (lig)\" ({})", rc.display());
        println!("lig: open it from Windows Terminal's new-tab menu (restart Windows Terminal if it isn't there).");
        return Ok(());
    }
    // The shell inside lig finds it by its terminal, which Windows' pseudo consoles don't name.
    anyhow::ensure!(!(cfg!(windows) && shell == ShellKind::Nu), "lig supports nu on Linux and macOS");
    install_at(shell, &rc, &exe())?;
    println!("lig: updated {}", rc.display());
    if cfg!(target_os = "macos") && matches!(shell, ShellKind::Bash) {
        install_bash_login(&bash_login_file(&dirs::home_dir().unwrap_or_default()))?;
    }
    if shell.powershell() {
        println!("lig: open a new terminal to start using it.");
    } else {
        println!("lig: open a new terminal (or run `exec {}`) to start using it.", shell.name());
    }
    Ok(())
}

fn uninstall(shell: ShellKind) -> Result<()> {
    let rc = shell.rc();
    if shell == ShellKind::Cmd {
        if rc.exists() {
            std::fs::remove_file(&rc)?;
            println!("lig: removed {}", rc.display());
        }
        return Ok(());
    }
    let old = match std::fs::read_to_string(&rc) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let new = managed_body(&old)?;
    if new == old {
        println!("lig: not set up in {}", rc.display());
        return Ok(());
    }
    std::fs::write(&rc, new)?;
    println!("lig: removed from {}; new {} sessions start without it", rc.display(), shell.name());
    if cfg!(target_os = "macos") && matches!(shell, ShellKind::Bash) {
        let login = bash_login_file(&dirs::home_dir().unwrap_or_default());
        if let Ok(text) = std::fs::read_to_string(&login) {
            std::fs::write(&login, strip_block(&text, LOGIN_BEGIN, LOGIN_END))?;
        }
    }
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "lig".into());
    println!("To remove lig itself, delete {exe} (or uninstall its package), then if you like:");
    println!("  {}  (settings)", config::config_dir().display());
    println!("  {}  (caches)", help::cache_dir().parent().unwrap_or(Path::new("")).display());
    println!("  {}  (history)", state_dir().display());
    Ok(())
}

fn run(cmd: &mut std::process::Command) -> Result<()> {
    let status = cmd.status().with_context(|| format!("running {:?}", cmd.get_program()))?;
    anyhow::ensure!(status.success(), "{:?} failed ({status})", cmd.get_program());
    Ok(())
}

/// A part of a pre-release (`rc.2`): numbers sort before words, as in semver.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PreRelease {
    Number(u64),
    Word(String),
}

/// A version for comparing, as semver orders them: `v1.0.10` > `1.0.9`, and
/// `1.4.0` > `1.4.0-rc.2` > `1.4.0-rc.1`.
fn version_key(v: &str) -> (Vec<u64>, bool, Vec<PreRelease>) {
    let v = v.trim_start_matches('v');
    let v = v.split('+').next().unwrap_or(v);
    let (core, pre) = v.split_once('-').map_or((v, None), |(core, pre)| (core, Some(pre)));
    let mut numbers: Vec<u64> = core.split('.').map_while(|p| p.parse().ok()).collect();
    while numbers.last() == Some(&0) {
        numbers.pop();
    }
    let parts = pre
        .unwrap_or_default()
        .split('.')
        .filter(|p| !p.is_empty())
        .map(|p| p.parse().map_or_else(|_| PreRelease::Word(p.into()), PreRelease::Number))
        .collect();
    (numbers, pre.is_none(), parts)
}

fn release_target(os: &str, arch: &str) -> Option<&'static str> {
    match (os, arch) {
        ("linux", "x86_64") => Some("x86_64-unknown-linux-musl"),
        ("linux", "aarch64") => Some("aarch64-unknown-linux-musl"),
        ("macos", "aarch64") => Some("aarch64-apple-darwin"),
        ("macos", "x86_64") => Some("x86_64-apple-darwin"),
        ("windows", "x86_64") => Some("x86_64-pc-windows-msvc"),
        ("windows", "aarch64") => Some("aarch64-pc-windows-msvc"),
        _ => None,
    }
}

/// Checks `archive` in `dir` against its `.sha256` file, with the system's tool.
fn verify_checksum(dir: &Path, archive: &str) -> Result<()> {
    if cfg!(windows) {
        let expected = std::fs::read_to_string(dir.join(format!("{archive}.sha256")))?;
        let expected = expected.split_whitespace().next().unwrap_or_default().to_lowercase();
        let out =
            std::process::Command::new("certutil").arg("-hashfile").arg(dir.join(archive)).arg("SHA256").output()?;
        let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
        // The hash is the line of hex digits (older Windows spaces them out).
        let actual = text
            .lines()
            .map(|l| l.replace(' ', ""))
            .find(|l| l.len() == 64 && l.bytes().all(|b| b.is_ascii_hexdigit()));
        anyhow::ensure!(actual.as_deref() == Some(expected.as_str()), "the download doesn't match its checksum");
        return Ok(());
    }
    let mut cmd = if cfg!(target_os = "macos") {
        let mut cmd = std::process::Command::new("shasum");
        cmd.args(["-a", "256"]);
        cmd
    } else {
        std::process::Command::new("sha256sum")
    };
    run(cmd.arg("-c").arg(format!("{archive}.sha256")).current_dir(dir))
        .context("the download doesn't match its checksum")
}

fn curl(args: &[&str]) -> Result<String> {
    let out = std::process::Command::new("curl")
        .args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "--connect-timeout", "10", "--max-time", "60"])
        .args(args)
        .output()
        .context("running curl (is it installed?)")?;
    anyhow::ensure!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// The latest release on GitHub, as its API describes it, and its version.
fn latest_release() -> Result<(serde_json::Value, String)> {
    let repo = env!("CARGO_PKG_REPOSITORY").trim_start_matches("https://github.com/");
    let release: serde_json::Value = serde_json::from_str(
        &curl(&[
            "-H",
            "Accept: application/vnd.github+json",
            &format!("https://api.github.com/repos/{repo}/releases/latest"),
        ])
        .context("looking up the latest release")?,
    )?;
    let tag = release["tag_name"].as_str().context("the latest release has no tag")?;
    let version = tag.trim_start_matches('v').to_string();
    Ok((release, version))
}

/// Downloads `release` (version `latest`) and puts its lig in place of `target`.
fn install_release(release: &serde_json::Value, latest: &str, target: &Path) -> Result<()> {
    use std::process::Command;
    let tag = release["tag_name"].as_str().unwrap_or(latest);
    let platform = release_target(std::env::consts::OS, std::env::consts::ARCH)
        .context("no prebuilt lig for this platform; build from source instead")?;
    let name = format!("lig-{latest}-{platform}");
    let asset = |file: &str| {
        release["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|a| a["name"] == file)
            .and_then(|a| a["browser_download_url"].as_str().map(str::to_string))
    };
    let archive = if cfg!(windows) { format!("{name}.zip") } else { format!("{name}.tar.gz") };
    let url = asset(&archive).with_context(|| format!("{tag} has no {archive}"))?;
    let sum_url = asset(&format!("{archive}.sha256")).with_context(|| format!("{tag} has no checksum"))?;

    // Next to the binary being replaced, so the final rename stays on one filesystem.
    let dir = target.parent().context("lig has no parent folder")?;
    let work = tempfile_dir(dir).with_context(|| {
        format!("can't write to {} (install the update with sudo, or as the owner of that folder)", dir.display())
    })?;
    let result = (|| -> Result<()> {
        println!("lig: downloading {archive}");
        let https = ["--proto", "=https", "--proto-redir", "=https"];
        run(Command::new("curl")
            .args(["-fsSL", "--max-time", "300"])
            .args(https)
            .arg("-o")
            .arg(work.join(&archive))
            .arg(&url))?;
        std::fs::write(work.join(format!("{archive}.sha256")), curl(&[&sum_url])?)?;
        verify_checksum(&work, &archive)?;
        // Windows' tar also reads zip files.
        run(Command::new("tar").args(["xf", &archive]).current_dir(&work))?;
        let new = work.join(&name).join(if cfg!(windows) { "lig.exe" } else { "lig" });
        let version = Command::new(&new).arg("--version").output().context("the new lig doesn't run")?;
        anyhow::ensure!(version.status.success(), "the new lig doesn't run");
        if cfg!(windows) {
            // A running program can't be replaced on Windows, but it can be renamed.
            let old = target.with_extension("old.exe");
            let _ = std::fs::remove_file(&old);
            std::fs::rename(target, &old).with_context(|| format!("moving {} aside", target.display()))?;
        }
        std::fs::rename(&new, target).with_context(|| format!("replacing {}", target.display()))?;
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&work);
    result
}

fn update(check: bool, force: bool) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let target = std::env::current_exe()?.canonicalize()?;
    let manager = package_manager(&target);
    let (release, latest) = latest_release()?;
    if version_key(&latest) <= version_key(current) && !force {
        let note = if version_key(&latest) < version_key(current) { " (newer than the latest release)" } else { "" };
        println!("lig: {current} is up to date{note}.");
        return Ok(());
    }
    if check {
        let how = manager.map_or("lig update", |(_, how)| how);
        println!("lig: {latest} is available (you have {current}). Run `{how}` to install it.");
        return Ok(());
    }
    if let Some((name, how)) = manager {
        anyhow::bail!("lig was installed with {name}, so update it there: {how}");
    }
    install_release(&release, &latest, &target)?;
    let what =
        if latest == current { format!("reinstalled {latest}") } else { format!("updated {current} → {latest}") };
    println!("lig: {what} ({}). Open a new terminal tab to use it (open tabs keep the old version).", target.display());
    Ok(())
}

fn tempfile_dir(parent: &Path) -> std::io::Result<PathBuf> {
    let dir = parent.join(format!(".lig-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir)?;
    Ok(dir)
}

/// `read` returns the lig shell's argv, NUL-joined and already polled.
#[cfg(unix)]
fn mirror_status(lig_pid: Option<u32>, no_mirror: bool, read: impl Fn() -> Option<Vec<u8>>) -> String {
    if no_mirror {
        return "[off ] mirror: LIG_NO_MIRROR set".into();
    }
    if lig_pid.is_none() {
        return "[off ] mirror: not in a lig pane".into();
    }
    match lig_pid.and_then(|_| read()) {
        Some(c) if shows_doctor(&c) => format!("[ok  ] mirror: on, argv area {} bytes", c.len()),
        _ => "[off ] mirror: not mirroring (see LIG_LOG)".into(),
    }
}

#[cfg(unix)]
fn shows_doctor(cmdline: &[u8]) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let mut args = cmdline.split(|&b| b == 0);
    let lig =
        args.next().is_some_and(|a| Path::new(std::ffi::OsStr::from_bytes(a)).file_name() == Some("lig".as_ref()));
    lig && args.next() == Some(b"doctor")
}

/// Polls for up to 1.5 s, until the mirror shows `lig doctor`.
#[cfg(unix)]
fn read_lig_cmdline(pid: u32) -> Option<Vec<u8>> {
    let mut last = None;
    for _ in 0..15 {
        #[cfg(target_os = "linux")]
        {
            last = std::fs::read(format!("/proc/{pid}/cmdline")).ok();
        }
        #[cfg(not(target_os = "linux"))]
        {
            use std::os::unix::ffi::OsStrExt;
            last = process::argv(pid).map(|a| a.iter().flat_map(|a| a.as_bytes().iter().copied().chain([0])).collect());
        }
        if last.as_deref().is_some_and(shows_doctor) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    last
}

/// Whether this command runs in a shell that lig started.
fn inside_lig() -> bool {
    #[cfg(unix)]
    {
        let tty = unsafe {
            let p = libc::ttyname(0);
            (!p.is_null()).then(|| std::ffi::CStr::from_ptr(p).to_string_lossy().into_owned())
        };
        tty.is_some() && std::env::var("LIG_TTY").ok() == tty
    }
    #[cfg(windows)]
    {
        // lig → the shell → this command.
        let lig = std::env::var("LIG_PID").ok().and_then(|p| p.parse::<u32>().ok());
        let shell = process::parent(std::process::id()).map(|(pid, _)| pid);
        lig.is_some() && shell.and_then(process::parent).map(|(pid, _)| pid) == lig
    }
}

fn doctor() -> Result<()> {
    let ok = |b: bool| if b { "ok  " } else { "FAIL" };
    let shells: &[ShellKind] = if cfg!(windows) {
        &[ShellKind::Pwsh, ShellKind::Powershell, ShellKind::Cmd]
    } else {
        &[ShellKind::Zsh, ShellKind::Bash, ShellKind::Fish, ShellKind::Nu]
    };
    for &shell in shells {
        let path = shell.rc();
        let rc = std::fs::read_to_string(&path).unwrap_or_default();
        let has = match shell {
            ShellKind::Cmd => path.exists(),
            s if s.powershell() => rc.contains(PRE_BEGIN),
            _ => rc.contains(PRE_BEGIN) && rc.contains(POST_BEGIN),
        };
        if has || ShellKind::current().is_ok_and(|current| shell == current) {
            println!("[{}] {} integration", ok(has), path.display());
        }
    }
    println!("[{}] this terminal is running inside lig", ok(inside_lig()));
    let cfg = config::config_path();
    if cfg.exists() {
        let valid =
            std::fs::read_to_string(&cfg).ok().and_then(|t| toml::from_str::<config::Config>(&t).ok()).is_some();
        println!("[{}] config {}", ok(valid), cfg.display());
    } else {
        println!("[ok  ] config: defaults ({} not present)", cfg.display());
    }
    let mut e = engine::Engine::new(store::Store::default(), config::Config::load().behavior);
    let env =
        engine::ShellEnv { cwd: std::env::current_dir()?, path: std::env::var("PATH").ok(), ..Default::default() };
    let n = e.complete("git ", &env, false, false).items.len();
    println!("[{}] engine: `git ` → {n} suggestions", ok(n > 0));
    // Windows has no `ls` program to parse.
    if cfg!(unix) {
        let n = e.complete("ls --", &env, true, false).items.len();
        println!("[{}] --help parsing: `ls --` → {n} suggestions", ok(n > 0));
    }
    #[cfg(unix)]
    let lig_pid = std::env::var("LIG_PID").ok().and_then(|v| v.parse::<u32>().ok());
    #[cfg(unix)]
    println!(
        "{}",
        mirror_status(lig_pid, std::env::var_os("LIG_NO_MIRROR").is_some(), || lig_pid.and_then(read_lig_cmdline))
    );
    // zellij's resurrection takes its own API on macOS.
    #[cfg(target_os = "macos")]
    if std::env::var_os("ZELLIJ").is_some() {
        println!("{}", mirror::doctor_status(lig_pid, true, std::env::var_os("LIG_NO_MIRROR").is_some()));
    }
    #[cfg(windows)]
    if pty::conpty_is_bundled() {
        println!("[ok  ] pseudo console: conpty.dll and OpenConsole.exe next to lig.exe (images pass through)");
    } else {
        println!(
            "[warn] pseudo console: Windows' own, which drops images (kitty graphics, sixel); \
             put conpty.dll and OpenConsole.exe from the release zip next to lig.exe"
        );
    }
    Ok(())
}

fn complete(line: &str, cwd: Option<PathBuf>, aliases: Vec<String>) -> Result<()> {
    let cwd = match cwd {
        Some(c) => c,
        None => std::env::current_dir()?,
    };
    let mut e = engine::Engine::new(store::Store::default(), config::Config::load().behavior);
    let env = engine::ShellEnv {
        cwd,
        path: std::env::var("PATH").ok(),
        aliases: std::sync::Arc::new(
            aliases
                .into_iter()
                .filter_map(|a| a.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
                .collect(),
        ),
        // For the shell's own completions (`behavior.completers`), as in a session.
        shell: std::env::var_os("SHELL").map(PathBuf::from),
        ..Default::default()
    };
    let t = std::time::Instant::now();
    let c = e.complete(line, &env, true, true);
    let elapsed = t.elapsed();
    for s in &c.items {
        println!(
            "{:<11} {:<32} {:<28} {}",
            format!("{:?}", s.kind),
            s.label,
            format!("{:?}-{}", s.insert, s.delete),
            s.description
        );
    }
    eprintln!("{} suggestions in {:.1?}", c.items.len(), elapsed);
    Ok(())
}

fn list_specs() {
    let mut all: BTreeMap<String, &str> = BTreeMap::new();
    for c in specs::FIG.names() {
        all.insert(c.to_string(), "fig");
    }
    for c in specs::lig_names() {
        let src = if all.contains_key(c) { "lig + fig" } else { "lig" };
        all.insert(c.to_string(), src);
    }
    for c in store::Store::default().commands() {
        all.insert(c, "user");
    }
    for (c, src) in &all {
        println!("{c:<32} {src}");
    }
    eprintln!("{} commands ({} lig + {} fig spec files embedded)", all.len(), specs::LIG.count(), specs::FIG.count());
}

fn new_spec(command: &str, from_help: bool, force: bool) -> Result<()> {
    anyhow::ensure!(store::safe(command), "invalid command name {command:?}");
    let path = store::user_dir().join(format!("{command}.json"));
    for p in [&path, &path.with_extension("toml")] {
        anyhow::ensure!(force || !p.exists(), "{} already exists (--force replaces it)", p.display());
    }
    let builtin = if from_help { None } else { specs::builtin(command).map(std::sync::Arc::new) };
    let (spec, source) = match builtin {
        Some(s) => (s, "the built-in spec".to_string()),
        None => {
            let cfg = config::Config::load().behavior;
            let mut loader = help::HelpLoader::new(std::time::Duration::from_millis(cfg.help_timeout_ms), vec![]);
            loader.any_program = true;
            let cwd = std::env::current_dir()?;
            match loader.lookup(&[command.to_string()], &cwd, &[], true) {
                // The popup won't run a script's `--help`, so the subcommands' is read now.
                help::Lookup::Found(Some(s)) if !help::runs_help(command) => {
                    (std::sync::Arc::new(with_subcommand_help(&mut loader, &s, &cwd)), format!("`{command} --help`"))
                }
                help::Lookup::Found(Some(s)) => (s, format!("`{command} --help`")),
                _ => anyhow::bail!(
                    "lig has no spec for {command}, and couldn't parse `{command} --help` or its man page"
                ),
            }
        }
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&spec::to_value(&spec))? + "\n")?;
    println!("lig: wrote {} from {source}", path.display());
    println!("lig: {command} completes from it now; check your edits with `lig specs check {command}`");
    Ok(())
}

/// `spec` with the options and subcommands of each subcommand that loads them from `--help`.
fn with_subcommand_help(loader: &mut help::HelpLoader, spec: &spec::Subcommand, cwd: &Path) -> spec::Subcommand {
    let names = |s: &spec::Subcommand| s.subcommands.iter().map(|c| c.meta.names.clone()).collect::<Vec<_>>();
    let parent = names(spec);
    let mut spec = spec.clone();
    for sub in &mut spec.subcommands {
        let Some(spec::LoadSpec::Help(argv)) = &sub.load_spec else { continue };
        println!("lig: reading `{} --help`", argv.join(" "));
        let found = match loader.lookup(argv, cwd, &[], true) {
            help::Lookup::Found(found) => found,
            _ => None,
        };
        // The same commands again: the parent's help, the program ignoring the word (`mole touchid enable`).
        if found.as_ref().is_some_and(|f| !f.subcommands.is_empty() && names(f) == parent) {
            std::sync::Arc::make_mut(sub).load_spec = None;
            continue;
        }
        if let Some(found) = found {
            let found = with_subcommand_help(loader, &found, cwd);
            let sub = std::sync::Arc::make_mut(sub);
            sub.options = found.options;
            sub.subcommands = found.subcommands;
            sub.args = found.args;
            sub.load_spec = None;
        }
    }
    spec
}

/// Prints what each spec can't use; `false` if any has a problem.
fn check_specs(targets: &[String]) -> Result<bool> {
    let dir = store::user_dir();
    let files: Vec<PathBuf> = if targets.is_empty() {
        let mut f: Vec<PathBuf> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json" || e == "toml"))
            .collect();
        f.sort();
        anyhow::ensure!(!f.is_empty(), "no user specs in {}", dir.display());
        f
    } else {
        targets
            .iter()
            .map(|t| {
                let named = ["json", "toml"].map(|e| dir.join(format!("{t}.{e}")));
                [PathBuf::from(t)]
                    .into_iter()
                    .chain(named)
                    .find(|p| p.is_file())
                    .with_context(|| format!("no spec file {t} (nor {t}.json/.toml in {})", dir.display()))
            })
            .collect::<Result<_>>()?
    };
    let mut ok = true;
    for path in files {
        let problems = check_spec_file(&path);
        if problems.is_empty() {
            println!("{}: ok", path.display());
        }
        for p in &problems {
            println!("{}: {p}", path.display());
        }
        ok &= problems.is_empty();
    }
    Ok(ok)
}

fn check_spec_file(path: &Path) -> Vec<String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => return vec![e.to_string()],
    };
    let value: Result<serde_json::Value, String> = if path.extension().is_some_and(|e| e == "toml") {
        toml::from_str(&text).map_err(|e| e.to_string())
    } else {
        serde_json::from_str(&text).map_err(|e| e.to_string())
    };
    let value = match value {
        Ok(v) => v,
        Err(e) => return vec![e.trim().to_string()],
    };
    let mut problems = spec::check(&value);
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    if problems.is_empty() && !spec::from_value(&value).meta.names.contains(&stem) {
        problems.push(format!("`name` doesn't include {stem:?}: lig finds specs by file name"));
    }
    problems
}

fn list_icons() {
    icons::detect();
    let cfg = config::Config::load();
    icons::set_overrides(&cfg);
    let style = cfg.ui.icons;
    let nerd = icons::use_nerd(&style);
    println!("icons = \"{style}\" → using {}\n", if nerd { "Nerd Font glyphs" } else { "Unicode symbols" });
    let fallback = icons::legend(false);
    for (i, (g, c, name, what)) in icons::legend(nerd).into_iter().enumerate() {
        let alt = fallback.get(i).filter(|_| nerd).map_or(String::new(), |(ug, ..)| format!("   (unicode: {ug})"));
        println!("  \x1b[{c}m{g}\x1b[0m  {name:<12} {what}{alt}");
    }
    println!("\nChange any of them in the [icons] section of {}.", config::config_path().display());
}

fn preview(args: PreviewArgs) {
    icons::detect();
    let cfg = config::Config::load();
    icons::set_overrides(&cfg);
    let mut ui = cfg.ui;
    ui.theme = args.theme.unwrap_or(ui.theme);
    ui.border = args.border.unwrap_or(ui.border);
    ui.density = args.density.unwrap_or(ui.density);
    ui.icons = args.icons.unwrap_or(ui.icons);
    if let Some(w) = args.width {
        ui.width = config::Size::Text(w);
    }
    if let Some(h) = args.height {
        ui.height = config::Size::Text(h);
    }
    if let Some(d) = args.description {
        ui.description_position = d;
    }
    let cols = term::size().map_or(100, |(_, cols)| cols);
    if args.densities {
        for d in ["compact", "normal", "relaxed"] {
            ui.density = d.into();
            println!("\x1b[1m{d}\x1b[0m");
            println!("{}", popup::preview(&ui, cols));
        }
        return;
    }
    let names: Vec<String> =
        if args.all { theme::NAMES.iter().map(|s| s.to_string()).collect() } else { vec![ui.theme.clone()] };
    for name in names {
        ui.theme = name.clone();
        println!("\x1b[1m{name}\x1b[0m  (border = {}, density = {}, icons = {})", ui.border, ui.density, ui.icons);
        println!("{}", popup::preview(&ui, cols));
    }
}

fn default_shell() -> PathBuf {
    if cfg!(windows) {
        return find_on_path("pwsh").unwrap_or_else(|| "powershell.exe".into());
    }
    std::env::var_os("SHELL").map(PathBuf::from).filter(|p| Path::new(p).exists()).unwrap_or_else(|| "/bin/zsh".into())
}

/// What `lig config` adds after the defaults.
const CONFIG_EXAMPLES: &str = r##"
# External preview tools. Enable previews in the [preview] section to show them.
# Preview contents come from the configured external tools.
[preview.git]
backend = "shell"
interpreter = "sh"
script = '''
set -- git --no-pager --literal-pathspecs diff --no-ext-diff --no-textconv --color=always; if [ "$LIG_PREVIEW_GIT_MODE" = staged ]; then set -- "$@" --cached; fi
if [ "$LIG_PREVIEW_GIT_MODE" = add ] && { [ -f "$LIG_PREVIEW_FILE" ] || [ -L "$LIG_PREVIEW_FILE" ]; }; then
    git --literal-pathspecs ls-files --error-unmatch -- "$LIG_PREVIEW_FILE" >/dev/null 2>&1
    if [ "$?" = 1 ]; then "$@" --no-index -- /dev/null "$LIG_PREVIEW_FILE"; [ "$?" -le 1 ]; exit; fi
fi; exec "$@" -- "$LIG_PREVIEW_FILE"
'''
formatter = ["delta", "--paging=never", "--width={width}"]

[preview.directory]
backend = "shell"
interpreter = "sh"
script = '''
if command -v eza >/dev/null 2>&1; then exec eza --color=always --icons=always --group-directories-first --git --git-ignore --tree --level=3 -a -- "$LIG_PREVIEW_FILE"
elif command -v tree >/dev/null 2>&1; then exec tree -a -C -L 3 --gitignore -- "$LIG_PREVIEW_FILE"
else exec ls -la -- "$LIG_PREVIEW_FILE"; fi
'''
output = "ansi"

[preview.text]
backend = "shell"
interpreter = "sh"
script = '''
if command -v bat >/dev/null 2>&1; then exec bat --color=always --style=numbers --paging=never --line-range=:500 -- "$LIG_PREVIEW_FILE"
elif command -v batcat >/dev/null 2>&1; then exec batcat --color=always --style=numbers --paging=never --line-range=:500 -- "$LIG_PREVIEW_FILE"
else exec sed -n '1,500p' "$LIG_PREVIEW_FILE"; fi
'''
max_lines = 500
output = "ansi"

[preview.image]
backend = "shell"
interpreter = "sh"
script = '''
set --
if [ "${LIG_PREVIEW_FORCE_SYMBOLS:-0}" = 1 ] || [ -n "${TMUX:-}${STY:-}" ]; then set -- --format=symbols; fi
case "${TERM:-}" in tmux*|screen*) set -- --format=symbols ;; esac
exec chafa "$@" --probe=off --animate=off --size="${LIG_PREVIEW_WIDTH}x${LIG_PREVIEW_HEIGHT}" --view-size="${LIG_PREVIEW_WIDTH}x${LIG_PREVIEW_HEIGHT}" --margin-bottom=0 --margin-right=0 --relative=off -- "$LIG_PREVIEW_FILE"
'''
output = "graphics"

[preview.media]
backend = "shell"
interpreter = "sh"
script = '''
if command -v mediainfo >/dev/null 2>&1; then exec mediainfo -- "$LIG_PREVIEW_FILE"; fi
exec file -- "$LIG_PREVIEW_FILE"
'''
output = "plain"

[preview.archive]
backend = "shell"
interpreter = "sh"
script = '''
if command -v 7zz >/dev/null 2>&1; then tool=7zz; elif command -v 7z >/dev/null 2>&1; then tool=7z; else exit 1; fi
info=$("$tool" l -bd -p- -- "$LIG_PREVIEW_FILE") || exit 1
printf '%s\n' "$info" | while IFS= read -r line; do
    case "$line" in 'Path = '*) show=1; path=${line#Path = }; printf 'Path = %s\n' "${path##*/}"; continue;; esac; [ "${show:-0}" = 1 ] && printf '%s\n' "$line"
done
'''
max_lines = 300
output = "plain"
"##;

const CONFIG_EXAMPLE_COMMENTS: &str = r##"
# [colors] changes any of the theme's: "#rrggbb", a 256-color number, or "default".
# [colors]
# bg = "#1e1e2e"
# fg = "#cdd6f4"
# selected_bg = "#45475a"
# selected_fg = "#ffffff"
# description_fg = "244"
# selected_description_fg = "250"
# match_fg = "214"
# border_fg = "240"
# border_bg = "default"
# scrollbar_fg = "238"
# scrollbar_thumb = "244"
# info_fg = "244"

# [icons] by name (`lig icons` lists them), by extension ("*.rs") or file name: a glyph,
# a color, or both.
# [icons]
# folder = "📁"
# git-branch = { color = "208" }
# "*.rs" = { glyph = "🦀", color = "#dea584" }
"##;

const WINDOWS_CONFIG_EXAMPLES: &str = r##"
[preview.git]
backend = "shell"
interpreter = "powershell.exe"
script = '''
$git = Get-Command git -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1; if (-not $git) { exit 1 }
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new()
$opts = @('--no-pager', '--literal-pathspecs', 'diff', '--no-ext-diff', '--no-textconv', '--color=always'); if ($env:LIG_PREVIEW_GIT_MODE -eq 'staged') { $opts += '--cached' }
if ($env:LIG_PREVIEW_GIT_MODE -eq 'add' -and (Test-Path -LiteralPath $env:LIG_PREVIEW_FILE -PathType Leaf)) { & $git.Source --literal-pathspecs ls-files --error-unmatch -- $env:LIG_PREVIEW_FILE 2>$null | Out-Null; if ($LASTEXITCODE -eq 1) { & $git.Source @opts --no-index -- /dev/null $env:LIG_PREVIEW_FILE; exit [int]($LASTEXITCODE -gt 1) } }
& $git.Source @opts -- $env:LIG_PREVIEW_FILE; exit $LASTEXITCODE
'''
formatter = ["delta", "--paging=never", "--width={width}"]

[preview.directory]
backend = "shell"
interpreter = "powershell.exe"
script = '''
$eza = Get-Command eza -CommandType Application -ErrorAction SilentlyContinue
if ($eza) { & $eza.Source --color=always --icons=always --group-directories-first --git --git-ignore --tree --level=3 -a -- $env:LIG_PREVIEW_FILE; exit $LASTEXITCODE }
else { Get-ChildItem -Force -LiteralPath $env:LIG_PREVIEW_FILE | Format-Table -AutoSize }
'''
output = "ansi"

[preview.text]
backend = "shell"
interpreter = "powershell.exe"
script = '''
$bat = Get-Command bat, batcat -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
if ($bat) { & $bat.Source --color=always --style=numbers --paging=never --line-range=:500 -- $env:LIG_PREVIEW_FILE; exit $LASTEXITCODE }
else { Get-Content -LiteralPath $env:LIG_PREVIEW_FILE -TotalCount 500 }
'''
max_lines = 500
output = "ansi"

[preview.image]
backend = "shell"
interpreter = "powershell.exe"
script = '''
$tool = Get-Command chafa -CommandType Application -ErrorAction SilentlyContinue; if (-not $tool) { exit 1 }
$opts = @(); if ($env:LIG_PREVIEW_FORCE_SYMBOLS -eq '1' -or $env:TMUX -or $env:STY -or $env:TERM -match '^(screen|tmux)') { $opts += '--format=symbols' }
& $tool.Source @opts --probe=off --animate=off --size="$($env:LIG_PREVIEW_WIDTH)x$($env:LIG_PREVIEW_HEIGHT)" --view-size="$($env:LIG_PREVIEW_WIDTH)x$($env:LIG_PREVIEW_HEIGHT)" --margin-bottom=0 --margin-right=0 --relative=off -- $env:LIG_PREVIEW_FILE
if ($LASTEXITCODE -ne 0) { exit 1 }
'''
output = "graphics"

[preview.media]
backend = "shell"
interpreter = "powershell.exe"
script = '''
$tool = Get-Command mediainfo -CommandType Application -ErrorAction SilentlyContinue
if ($tool) { & $tool.Source -- $env:LIG_PREVIEW_FILE; exit $LASTEXITCODE }
else { Get-Item -LiteralPath $env:LIG_PREVIEW_FILE | Format-List Name, Length, Extension }
'''
output = "plain"

[preview.archive]
backend = "shell"
interpreter = "powershell.exe"
script = '''
$tool = Get-Command 7zz, 7z -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $tool) { exit 1 }
$lines = @(& $tool.Source l -bd -p- -- $env:LIG_PREVIEW_FILE); if ($LASTEXITCODE -ne 0) { exit 1 }
$show = $false; foreach ($line in $lines) { if ($line -like 'Path = *') { $show = $true; $line = 'Path = ' + [IO.Path]::GetFileName($line.Substring(7)) }; if ($show) { $line } }
'''
max_lines = 300
output = "plain"
"##;

fn default_config_for_platform(windows: bool) -> Result<String> {
    let mut defaults = toml::Value::try_from(config::Config::default())?;
    let preview = defaults
        .get_mut("preview")
        .and_then(toml::Value::as_table_mut)
        .ok_or_else(|| anyhow::anyhow!("default preview configuration is not a table"))?;
    for engine in ["text", "image", "archive", "media", "directory", "git"] {
        preview.remove(engine);
    }
    let providers = if windows { WINDOWS_CONFIG_EXAMPLES } else { CONFIG_EXAMPLES };
    Ok(format!("{}{providers}{CONFIG_EXAMPLE_COMMENTS}", toml::to_string_pretty(&defaults)?))
}

fn default_config() -> Result<String> {
    default_config_for_platform(cfg!(windows))
}

/// Bytes of padding the re-exec appends to `lig shell`'s argv.
#[cfg(unix)]
const ARGV_PAD: usize = 4096;

/// Re-exec `lig shell` with a pad positional so the mirror has room for long command lines.
/// Detected by the positional, not an env var, so a nested lig doesn't inherit it.
#[cfg(unix)]
fn needs_reexec(args: &[std::ffi::OsString], no_mirror: bool) -> bool {
    !no_mirror && starts_terminal(args)
}

/// `lig shell` as a terminal starts it, before any re-exec (which pads its argv).
fn starts_terminal(args: &[std::ffi::OsString]) -> bool {
    let padded = args.get(2).is_some_and(|a| !a.is_empty() && a.as_encoded_bytes().iter().all(|&b| b == b' '));
    args.get(1).is_some_and(|a| a == "shell") && !padded
}

/// Runs `exe`, a lig just installed in place of this one, with this one's arguments.
fn run_instead(exe: &Path, args: &[std::ffi::OsString]) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = std::process::Command::new(exe).arg0(&args[0]).args(&args[1..]).exec();
        log(&format!("update: running the new lig failed: {err}; continuing with this one"));
    }
    // Windows has no exec: the new lig runs under this one, which ends with it.
    #[cfg(windows)]
    match std::process::Command::new(exe).args(&args[1..]).status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(err) => log(&format!("update: running the new lig failed: {err}; continuing with this one")),
    }
}

fn main() -> Result<()> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    // A new release the background check found: asked about once, as the terminal opens.
    if starts_terminal(&args)
        && let Some(new) = autoupdate::ask_at_start()
    {
        run_instead(&new, &args);
    }
    #[cfg(unix)]
    if needs_reexec(&args, std::env::var_os("LIG_NO_MIRROR").is_some()) {
        use std::os::unix::process::CommandExt;
        // On Linux, the running binary even if `lig update` replaced the file.
        let exe = if cfg!(target_os = "linux") {
            PathBuf::from("/proc/self/exe")
        } else {
            std::env::current_exe().unwrap_or_else(|_| PathBuf::from(&args[0]))
        };
        // Right after `shell`: anything after `--` is the program to resume.
        let err = std::process::Command::new(exe)
            .arg0(&args[0])
            .arg(&args[1])
            .arg(" ".repeat(ARGV_PAD))
            .args(&args[2..])
            .exec();
        log(&format!("mirror: re-exec with argv padding failed: {err}; continuing unpadded"));
    }
    let cli = Cli::parse();
    // Rust ignores SIGPIPE, so `lig doctor | head` panics on the closed pipe. Printing commands
    // die of it quietly like other tools; `lig shell` keeps it ignored and handles EPIPE itself.
    #[cfg(unix)]
    if !matches!(cli.cmd, Cmd::Shell { .. }) {
        // SAFETY: no other threads exist yet, and SIG_DFL is a valid disposition.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    }
    match cli.cmd {
        Cmd::ShellPath { pid } => {
            let path = process::executable(pid).context("cannot resolve shell executable")?;
            println!("{}", path.display());
        }
        Cmd::Shell { shell, login, pad, resume } => {
            if pad.is_some() {
                // The /proc/self/exe re-exec names the process "exe"; restore "lig" before spawning threads.
                // SAFETY: PR_SET_NAME reads a NUL-terminated string of at most 16 bytes.
                #[cfg(target_os = "linux")]
                unsafe {
                    libc::prctl(libc::PR_SET_NAME, c"lig".as_ptr())
                };
            }
            // The terminal's program resume token: the shell gets it, or lig's own (see
            // resume.rs); nothing else lig starts does. Taken before lig starts threads.
            let token = std::env::var("OSC7577_TOKEN").ok().filter(|t| !t.is_empty());
            // SAFETY: no other threads exist yet.
            unsafe { std::env::remove_var("OSC7577_TOKEN") };
            icons::detect_in_background();
            autoupdate::check_in_background();
            let code = session::run(shell.unwrap_or_else(default_shell), login, resume, token)?;
            std::process::exit(code);
        }
        Cmd::Init { shell, part } => print!("{}", init_script(shell, part)),
        Cmd::Install { shell } => install(shell.map(Ok).unwrap_or_else(ShellKind::current)?)?,
        Cmd::Uninstall { shell } => uninstall(shell.map(Ok).unwrap_or_else(ShellKind::current)?)?,
        Cmd::Specs { cmd: SpecsCmd::List } => list_specs(),
        Cmd::Specs { cmd: SpecsCmd::Path } => {
            println!("user specs: {}", store::user_dir().display());
            println!("--help cache: {}", help::cache_dir().display());
        }
        Cmd::Specs { cmd: SpecsCmd::Generators } => {
            for (id, what) in specs::gens::BUILTIN_IDS {
                println!("{id:<30} {what}");
            }
            println!("{:<30} <prefix> then local paths (e.g. files:file://)", "files:<prefix>");
            println!("{:<30} names of a kubernetes resource type", "kube:names:<type>");
        }
        Cmd::Specs { cmd: SpecsCmd::New { command, from_help, force } } => new_spec(&command, from_help, force)?,
        Cmd::Specs { cmd: SpecsCmd::Check { specs } } => {
            if !check_specs(&specs)? {
                std::process::exit(1);
            }
        }
        Cmd::Specs { cmd: SpecsCmd::ClearCache } => {
            let dir = help::cache_dir();
            if dir.exists() {
                std::fs::remove_dir_all(&dir)?;
            }
            println!("lig: cleared {}", dir.display());
        }
        Cmd::Complete { cwd, aliases, line } => complete(&line, cwd, aliases)?,
        Cmd::Doctor => doctor()?,
        Cmd::Ssh { args } => std::process::exit(remote::ssh(&args)?),
        Cmd::Mosh { args } => std::process::exit(remote::mosh(&args)?),
        Cmd::Update { check, force } => update(check, force)?,
        Cmd::Icons => list_icons(),
        Cmd::Keys => keys::show(&keys::Bindings::new(&config::Config::load().keys))?,
        Cmd::Preview(args) => preview(args),
        Cmd::Config { what: ConfigCmd::Path } => println!("{}", config::config_path().display()),
        Cmd::Config { what: ConfigCmd::Default } => {
            print!("{}", default_config()?);
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod shell_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn homebrew_paths_point_at_opt() {
        let opt = |p: &str| homebrew_opt(Path::new(p));
        assert_eq!(opt("/opt/homebrew/Cellar/lig/1.2.0/bin/lig"), Some("/opt/homebrew/opt/lig/bin/lig".into()));
        assert_eq!(
            opt("/home/linuxbrew/.linuxbrew/Cellar/lig/1.2.0_1/bin/lig"),
            Some("/home/linuxbrew/.linuxbrew/opt/lig/bin/lig".into())
        );
        assert_eq!(opt("/opt/homebrew/Cellar/lig"), None);
        assert_eq!(opt("/home/me/.local/bin/lig"), None);
        assert_eq!(package_manager(Path::new("/home/me/.local/bin/lig")), None);
        assert_eq!(package_manager(Path::new("/usr/local/bin/lig")), None);
        assert_eq!(package_manager(Path::new("/opt/homebrew/Cellar/lig/1.2.0/bin/lig")).unwrap().0, "Homebrew");
    }

    fn os(v: &[&str]) -> Vec<std::ffi::OsString> {
        v.iter().map(std::ffi::OsString::from).collect()
    }

    #[test]
    fn ligs_own_spec_offers_every_shell() {
        let spec: serde_json::Value = serde_json::from_str(include_str!("../specs/lig/lig.json")).unwrap();
        let offered = |sub: &str| -> Vec<String> {
            let s = spec["subcommands"].as_array().unwrap().iter().find(|s| s["name"] == sub).unwrap();
            let args = if s["args"].is_array() { s["args"][0].clone() } else { s["args"].clone() };
            args["suggestions"].as_array().unwrap().iter().map(|v| v["name"].as_str().unwrap().to_string()).collect()
        };
        for shell in ShellKind::value_variants() {
            let name = shell.to_possible_value().unwrap().get_name().to_string();
            for sub in ["install", "uninstall"] {
                assert!(offered(sub).contains(&name), "{sub} {name}");
            }
            assert!(*shell == ShellKind::Cmd || offered("init").contains(&name), "init {name}");
        }
    }

    #[test]
    fn config_examples_are_valid_settings() {
        for windows in [false, true] {
            let generated = default_config_for_platform(windows).unwrap();
            let sections: Vec<_> = generated.lines().filter(|line| line.starts_with('[')).collect();
            assert_eq!(&sections[..4], ["[ui]", "[keys]", "[behavior]", "[preview]"]);
            let cfg = crate::config::Config::parse(&generated).unwrap();
            assert!(!cfg.preview.enabled);
            assert_eq!(cfg.preview.git.formatter, ["delta", "--paging=never", "--width={width}"]);
            for (name, engine) in [
                ("directory", &cfg.preview.directory),
                ("text", &cfg.preview.text),
                ("image", &cfg.preview.image),
                ("media", &cfg.preview.media),
                ("archive", &cfg.preview.archive),
                ("git", &cfg.preview.git),
            ] {
                assert_eq!(engine.backend, preview::config::Backend::Shell, "{name}");
                assert_eq!(engine.interpreter.as_deref(), Some(if windows { "powershell.exe" } else { "sh" }));
                let script = engine.script.as_deref().unwrap();
                assert!(script.lines().filter(|line| !line.trim().is_empty()).count() <= 5, "{name}: {script}");
                assert!(script.contains("LIG_PREVIEW_FILE"), "{name}");
            }
            assert_eq!(cfg.preview.image.output, preview::config::Output::Graphics);
        }

        // The commented color/icon examples remain valid when uncommented.
        let examples: String = CONFIG_EXAMPLE_COMMENTS
            .lines()
            .filter_map(|l| l.strip_prefix("# "))
            .filter(|l| l.contains(" = ") || matches!(*l, "[colors]" | "[icons]"))
            .map(|l| format!("{l}\n"))
            .collect();
        let cfg: config::Config = toml::from_str(&examples).unwrap();
        assert_eq!(cfg.colors.match_fg.as_deref(), Some("214"));
        assert_eq!(cfg.icons.len(), 3);
    }

    #[test]
    fn needs_reexec_only_for_shell() {
        let a = os(&["lig", "shell", "--shell", "/usr/bin/zsh"]);
        assert!(needs_reexec(&a, false));
        assert!(!needs_reexec(&a, true));
        assert!(!needs_reexec(&os(&["lig", "doctor"]), false));
    }

    #[test]
    fn mirror_status_off_when_disabled() {
        assert_eq!(mirror_status(Some(1), true, || None), "[off ] mirror: LIG_NO_MIRROR set");
    }

    #[test]
    fn mirror_status_on_when_cmdline_shows_doctor() {
        let mut area = b"lig\0doctor\0".to_vec();
        area.resize(4105, 0);
        assert_eq!(mirror_status(Some(1), false, || Some(area.clone())), "[ok  ] mirror: on, argv area 4105 bytes");
    }

    #[test]
    fn mirror_status_on_with_full_lig_path() {
        let mut area = b"/usr/bin/lig\0doctor\0".to_vec();
        area.resize(4105, 0);
        assert_eq!(mirror_status(Some(1), false, || Some(area.clone())), "[ok  ] mirror: on, argv area 4105 bytes");
        let other = b"/usr/bin/liggy\0doctor\0".to_vec();
        assert!(mirror_status(Some(1), false, || Some(other.clone())).contains("not mirroring"));
        let other = b"lig\0doctors\0".to_vec();
        assert!(mirror_status(Some(1), false, || Some(other.clone())).contains("not mirroring"));
    }

    #[test]
    fn mirror_status_not_mirroring() {
        let orig = b"lig\0shell\0--shell\0/usr/bin/zsh\0".to_vec();
        let want = "[off ] mirror: not mirroring (see LIG_LOG)";
        assert_eq!(mirror_status(Some(1), false, || Some(orig.clone())), want);
        assert_eq!(mirror_status(Some(1), false, || None), want);
    }

    #[test]
    fn mirror_status_without_lig_pid_is_not_a_lig_pane() {
        let want = "[off ] mirror: not in a lig pane";
        assert_eq!(mirror_status(None, false, || panic!("read without LIG_PID")), want);
    }

    #[test]
    fn shell_pad_accepts_only_spaces() {
        let pad = " ".repeat(4096);
        assert!(Cli::try_parse_from(["lig", "shell", pad.as_str(), "--shell", "/usr/bin/zsh"]).is_ok());
        assert!(Cli::try_parse_from(["lig", "shell"]).is_ok());
        assert!(Cli::try_parse_from(["lig", "shell", "typo"]).is_err());
        assert!(Cli::try_parse_from(["lig", "shell", " x "]).is_err());
        assert!(Cli::try_parse_from(["lig", "shell", ""]).is_err());
    }

    #[test]
    fn needs_reexec_false_when_padded() {
        let pad = " ".repeat(4096);
        let a = os(&["lig", "shell", &pad, "--shell", "/usr/bin/zsh"]);
        assert!(!needs_reexec(&a, false));
        // A program to resume may have an argument of spaces: that's not the pad.
        let a = os(&["lig", "shell", "--shell", "/usr/bin/zsh", "--", "printf", "  "]);
        assert!(needs_reexec(&a, false));
    }

    #[test]
    fn shell_takes_a_program_to_resume_after_the_pad_and_options() {
        let pad = " ".repeat(4096);
        let args = ["lig", "shell", pad.as_str(), "--shell", "/bin/zsh", "--login", "--", "nvim", "-S", "--", ""];
        let Cmd::Shell { shell, login, pad: p, resume } = Cli::try_parse_from(args).unwrap().cmd else { panic!() };
        assert_eq!((shell.unwrap(), login, p.is_some()), (PathBuf::from("/bin/zsh"), true, true));
        assert_eq!(resume, ["nvim", "-S", "--", ""]);
        let Cmd::Shell { resume, .. } = Cli::try_parse_from(["lig", "shell"]).unwrap().cmd else { panic!() };
        assert!(resume.is_empty());
    }

    #[test]
    fn release_targets_cover_linux_macos_and_windows() {
        assert_eq!(release_target("linux", "x86_64"), Some("x86_64-unknown-linux-musl"));
        assert_eq!(release_target("linux", "aarch64"), Some("aarch64-unknown-linux-musl"));
        assert_eq!(release_target("macos", "aarch64"), Some("aarch64-apple-darwin"));
        assert_eq!(release_target("macos", "x86_64"), Some("x86_64-apple-darwin"));
        assert_eq!(release_target("windows", "x86_64"), Some("x86_64-pc-windows-msvc"));
        assert_eq!(release_target("windows", "aarch64"), Some("aarch64-pc-windows-msvc"));
        assert_eq!(release_target("freebsd", "x86_64"), None);
    }
    #[test]
    fn release_versions_compare_as_numbers() {
        assert!(version_key("v1.0.10") > version_key("1.0.9"));
        assert!(version_key("v1.1.0") > version_key("1.0.99"));
        assert_eq!(version_key("v1.0.5"), version_key("1.0.5"));
        assert!(version_key("2.0.0-rc1") > version_key("1.9.9"));
        assert!(version_key("v1.4.0") > version_key("1.4.0-rc1"));
        assert!(version_key("1.4.0-rc.10") > version_key("1.4.0-rc.2"));
        assert!(version_key("1.4.0-rc.1") > version_key("1.4.0-beta"));
        assert_eq!(version_key("1.4"), version_key("v1.4.0+build.5"));
    }

    #[test]
    fn lig_spec_matches_the_cli() {
        use clap::CommandFactory;
        fn check(cli: &clap::Command, spec: &spec::Subcommand, path: &str) {
            for a in cli.get_arguments() {
                if let Some(long) = a.get_long() {
                    let flag = format!("--{long}");
                    assert!(
                        spec.options.iter().any(|o| o.meta.names.contains(&flag)),
                        "specs/lig/lig.json lacks `{path} {flag}`"
                    );
                }
            }
            for sub in cli.get_subcommands().filter(|s| !s.is_hide_set()) {
                let name = sub.get_name();
                let s =
                    spec.find_subcommand(name).unwrap_or_else(|| panic!("specs/lig/lig.json lacks `{path} {name}`"));
                // clap's `help` repeats every command under it; nothing to complete there.
                if name != "help" {
                    check(sub, s, &format!("{path} {name}"));
                }
            }
        }
        let mut cli = Cli::command();
        cli.build();
        check(&cli, &specs::builtin("lig").expect("specs/lig/lig.json"), "lig");
    }

    #[test]
    fn detection_paths_and_quoting() {
        assert!(matches!(ShellKind::detect("/usr/bin/fish").unwrap(), ShellKind::Fish));
        assert!(matches!(ShellKind::detect("bash").unwrap(), ShellKind::Bash));
        assert!(matches!(ShellKind::detect("/bin/zsh").unwrap(), ShellKind::Zsh));
        assert!(ShellKind::detect("/bin/notfish").is_err());
        assert_eq!(fish_rc(Some("/custom".into()), "/home/test".into()), PathBuf::from("/custom/fish/config.fish"));
        assert_eq!(
            fish_rc(Some("relative".into()), "/home/test".into()),
            PathBuf::from("/home/test/.config/fish/config.fish")
        );
        assert_eq!(fish_quote("a'b\\c"), "'a\\'b\\\\c'");
        for part in [Part::Pre, Part::Post, Part::All] {
            let script = init_script(ShellKind::Fish, part);
            assert!(!script.contains("@LIG_BIN@"));
            assert!(!script.contains("$("));
        }
    }

    #[test]
    fn install_preserves_content_backup_and_permissions() {
        let dir = std::env::temp_dir().join(format!(
            "lig-install-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let rc = dir.join("fish/config.fish");
        install_at(ShellKind::Fish, &rc, "/tmp/a 'quoted' lig").unwrap();
        let first = std::fs::read_to_string(&rc).unwrap();
        install_at(ShellKind::Fish, &rc, "/tmp/a 'quoted' lig").unwrap();
        assert_eq!(first, std::fs::read_to_string(&rc).unwrap());
        let body = "# user config\nset -g thing 'hello'\n\n";
        std::fs::write(&rc, body).unwrap();
        let backup = rc.with_file_name("config.fish.lig-backup");
        let existing_backup = std::fs::read(&backup).unwrap();
        std::fs::set_permissions(&rc, std::fs::Permissions::from_mode(0o600)).unwrap();
        install_at(ShellKind::Fish, &rc, "/tmp/lig").unwrap();
        assert_eq!(std::fs::read(&backup).unwrap(), existing_backup);
        assert_eq!(managed_body(&std::fs::read_to_string(&rc).unwrap()).unwrap(), body);
        assert_eq!(std::fs::metadata(&rc).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn lig_keeps_its_files_in_a_folder_only_its_user_can_use() {
        let base = std::env::temp_dir().join(format!("lig-private-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let fresh = base.join("fresh");
        make_private(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);
        // An older lig's, with the default mode: closed.
        let open = base.join("open");
        std::fs::create_dir(&open).unwrap();
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
        make_private(&open).unwrap();
        assert_eq!(mode(&open), 0o700);
        // Planted in its place: a link to another folder, or a file.
        let link = base.join("link");
        std::os::unix::fs::symlink(&open, &link).unwrap();
        assert!(make_private(&link).is_err());
        let file = base.join("file");
        std::fs::write(&file, "").unwrap();
        assert!(make_private(&file).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn nu_gets_its_integration_in_the_file() {
        // nu can't eval a command's output: the code itself goes in config.nu, with lig's path.
        assert!(matches!(ShellKind::detect("/usr/bin/nu").unwrap(), ShellKind::Nu));
        let body = "$env.config.show_banner = false\n";
        let text = installed_text(ShellKind::Nu, body, "/opt/lig").unwrap();
        assert!(text.starts_with(&format!("{PRE_BEGIN}\n# lig: run this interactive nu")));
        assert!(text.contains("exec r#'/opt/lig'# shell --shell $nu.current-exe"));
        assert!(text.contains(&format!("{body}{POST_BEGIN}\n")));
        assert!(text.contains("def --env __lig_insert"));
        assert!(!text.contains("@LIG_BIN@") && !text.contains("eval"));
        assert_eq!(managed_body(&text).unwrap(), body);
        assert_eq!(installed_text(ShellKind::Nu, &text, "/opt/lig").unwrap(), text);
    }

    #[test]
    fn bash_login_sources_bashrc_once_and_uninstall_restores_it() {
        let user = "export PATH=/x:$PATH";
        let installed = login_text(user);
        assert!(installed.starts_with(user), "user content kept");
        assert!(installed.contains("[ -r ~/.bashrc ] && . ~/.bashrc"));
        assert_eq!(login_text(&installed), installed, "idempotent");
        assert_eq!(strip_block(&installed, LOGIN_BEGIN, LOGIN_END), format!("{user}\n"));
        let own = "[ -f ~/.bashrc ] && source ~/.bashrc\n";
        assert_eq!(login_text(own), own, "user's own bashrc hook is respected");
    }

    #[test]
    fn byte_order_mark_stays_first() {
        let hand = format!("\u{feff}{PRE_BEGIN}\nold line\n{PRE_END}\n$x = 1\n");
        let text = installed_text(ShellKind::Powershell, &hand, "lig").unwrap();
        assert!(text.starts_with(&format!("\u{feff}{PRE_BEGIN}\n")));
        assert!(text.ends_with(&format!("{PRE_END}\n$x = 1\n")) && !text.contains("old line"));
        assert_eq!(managed_body(&text).unwrap(), "\u{feff}$x = 1\n");
        let text = installed_text(ShellKind::Zsh, "\u{feff}x=1\n", "lig").unwrap();
        assert_eq!(text.matches('\u{feff}').count(), 1);
        assert!(text.starts_with(&format!("\u{feff}{PRE_BEGIN}\n")));
    }

    #[test]
    fn malformed_blocks_are_rejected() {
        for body in [
            format!("{PRE_BEGIN}\nkeep this\n"),
            format!("{POST_END}\n"),
            format!("{PRE_BEGIN}  \nkeep this\n"),
            format!("{PRE_BEGIN}\n{POST_BEGIN}\n{PRE_END}\n{POST_END}\n"),
            format!("{PRE_BEGIN}\n{PRE_BEGIN}\n{PRE_END}\n"),
        ] {
            assert!(installed_text(ShellKind::Fish, &body, "lig").is_err());
        }
        assert_eq!(managed_body("ordinary content").unwrap(), "ordinary content");
    }
}
