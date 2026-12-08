//! `~/.config/lig/config.toml`

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

pub fn config_dir() -> PathBuf {
    // The XDG spec says to ignore a relative (or empty) XDG_CONFIG_HOME.
    let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    resolve_config_dir(xdg, dirs::home_dir(), dirs::config_dir())
}

/// `~/.config/lig` wins on every platform; the native dir (macOS `~/Library/Application Support`)
/// is used only when it already holds a `lig` dir and `~/.config/lig` does not.
fn resolve_config_dir(xdg: Option<PathBuf>, home: Option<PathBuf>, native: Option<PathBuf>) -> PathBuf {
    if let Some(x) = xdg.filter(|p| p.is_absolute()) {
        return x.join("lig");
    }
    let dotconfig = home.map_or_else(|| PathBuf::from("~/.config"), |h| h.join(".config")).join("lig");
    match native.map(|n| n.join("lig")) {
        Some(n) if !dotconfig.exists() && n.exists() => n,
        _ => dotconfig,
    }
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[derive(Default)]
pub struct Config {
    pub ui: Ui,
    /// Override any color of the theme.
    #[serde(skip_serializing_if = "Colors::is_empty")]
    pub colors: Colors,
    pub keys: Keys,
    pub behavior: Behavior,
    /// Icon overrides by name: a kind or icon name (`folder`, `git-branch`;
    /// `lig icons` lists them), `"*.rs"` for files by extension, or a file name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub icons: BTreeMap<String, IconOverride>,
    #[serde(rename = "generator:git:add", deserialize_with = "deserialize_git_add")]
    pub git_add: GitAddConfig,
}

/// A glyph, a color, or both for a configurable icon.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IconOverride {
    Glyph(String),
    Style(IconStyle),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IconStyle {
    pub glyph: Option<String>,
    /// `"#rrggbb"`, a 256-color number, or `"default"`.
    pub color: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GitAddConfig {
    /// Show colored Git status badges beside changed files and folders.
    #[serde(serialize_with = "serialize_badge_toggle")]
    pub git_status_badges: Option<bool>,
    #[serde(rename = "git-added", skip_serializing_if = "Option::is_none")]
    pub added: Option<IconOverride>,
    #[serde(rename = "git-modified", skip_serializing_if = "Option::is_none")]
    pub modified: Option<IconOverride>,
    #[serde(rename = "git-deleted", skip_serializing_if = "Option::is_none")]
    pub deleted: Option<IconOverride>,
}

const DEFAULT_GIT_STATUS_BADGES: bool = true;

fn serialize_badge_toggle<S: serde::Serializer>(enabled: &Option<bool>, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_bool(enabled.unwrap_or(DEFAULT_GIT_STATUS_BADGES))
}

fn deserialize_git_add<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<GitAddConfig, D::Error> {
    use serde::de::Error;

    let mut normalized = toml::Table::new();
    for (key, value) in toml::Table::deserialize(deserializer)? {
        let name = crate::icons::normalize(&key);
        let key = if crate::icons::is_git_status_name(&name) { name } else { key };
        if normalized.insert(key.clone(), value).is_some() {
            return Err(D::Error::custom(format!("duplicate Git badge key {key:?}")));
        }
    }
    toml::Value::Table(normalized).try_into().map_err(D::Error::custom)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Ui {
    /// Popup width: `"auto"` (fit the content), columns (`60`), or a
    /// percentage of the terminal (`"50%"`).
    pub width: Size,
    /// Narrowest popup with `width = "auto"`.
    pub min_width: u16,
    /// Widest popup with `width = "auto"`: columns or `"80%"`.
    pub max_width: Size,
    /// How many suggestions are listed at most: rows (`8`), or a percentage
    /// of the terminal height (`"30%"`, border included).
    #[serde(alias = "max_rows")]
    pub height: Size,
    /// Keep at least this many rows (padded), so the popup's size is steadier.
    pub min_height: u16,
    /// Show descriptions.
    pub descriptions: bool,
    /// `"right"`: a column next to each name; `"bottom"`: the selected
    /// item's full description in a frame under the list.
    pub description_position: String,
    /// Lines of the bottom description frame (at most).
    pub description_lines: u16,
    /// `"auto"` (Nerd Font glyphs when the terminal/fonts have them),
    /// `"nerd"`, `"unicode"` or `"none"`.
    pub icons: String,
    /// Effective Git badge visibility. Accept the old `[ui]` key as a fallback.
    #[serde(skip_serializing)]
    pub git_status_badges: bool,
    /// `"rounded"`, `"square"` or `"none"`.
    pub border: String,
    /// `"compact"`, `"normal"` or `"relaxed"` (most space).
    pub density: String,
    /// `default`, `catppuccin`, `nord`, `dracula`, `gruvbox`, `tokyonight`,
    /// `light` or `terminal` (your terminal's own colors).
    pub theme: String,
    /// Legacy `[ui.colors]`; [`Config::load`] merges `[colors]` in here for drawing.
    #[serde(skip_serializing)]
    pub colors: Colors,
}

/// A size: a number of cells, a percentage of the terminal (`"50%"`), or `"auto"`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Size {
    Cells(u16),
    Text(String),
}

impl Size {
    /// Cells for a terminal dimension of `total`; `None` for `"auto"` or anything unrecognised.
    pub fn resolve(&self, total: u16) -> Option<u16> {
        match self {
            Size::Cells(n) => Some(*n),
            Size::Text(t) => {
                let t = t.trim();
                match t.strip_suffix('%') {
                    Some(p) => p.trim().parse::<f32>().ok().map(|p| (f32::from(total) * p / 100.0).round() as u16),
                    None => t.parse().ok(),
                }
            }
        }
    }

    pub fn is_percent(&self) -> bool {
        matches!(self, Size::Text(t) if t.trim().ends_with('%'))
    }
}

/// Colors: a 0-255 palette index, `"#rrggbb"`, or `"default"` (the
/// terminal's own). Unset ones come from the theme.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Colors {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_description_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scrollbar_fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scrollbar_thumb: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub info_fg: Option<String>,
}

impl Colors {
    fn is_empty(&self) -> bool {
        *self == Colors::default()
    }

    fn or(self, older: Colors) -> Colors {
        Colors {
            bg: self.bg.or(older.bg),
            fg: self.fg.or(older.fg),
            selected_bg: self.selected_bg.or(older.selected_bg),
            selected_fg: self.selected_fg.or(older.selected_fg),
            description_fg: self.description_fg.or(older.description_fg),
            selected_description_fg: self.selected_description_fg.or(older.selected_description_fg),
            match_fg: self.match_fg.or(older.match_fg),
            border_fg: self.border_fg.or(older.border_fg),
            border_bg: self.border_bg.or(older.border_bg),
            scrollbar_fg: self.scrollbar_fg.or(older.scrollbar_fg),
            scrollbar_thumb: self.scrollbar_thumb.or(older.scrollbar_thumb),
            info_fg: self.info_fg.or(older.info_fg),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Keys {
    pub accept: Vec<String>,
    pub next: Vec<String>,
    pub prev: Vec<String>,
    pub dismiss: Vec<String>,
    /// Show the popup now / hide it.
    pub toggle: Vec<String>,
    /// Show the commands you ran before (with `behavior.history`).
    pub history: Vec<String>,
    /// Show the commands you ran before in this folder.
    pub folder_history: Vec<String>,
    /// Accept the suggestion and run the line in one press.
    pub accept_and_run: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Behavior {
    /// When nothing starts with what's typed, match its letters in order anywhere, as fzf does
    /// (`gco` → `git-checkout`, `top` → `btop`).
    pub fuzzy: bool,
    /// When Enter picks the selected suggestion instead of running the line:
    /// `"auto"` (unless the typed word is already complete), `"after-space"` (only
    /// after a space), `"always"` (while the popup is open) or `"never"`. A selection
    /// moved with Tab/arrows is always picked; except with `"always"`, the Enter right
    /// after a pick runs the line.
    pub enter_accepts: String,
    /// Commands where an Enter that picks a suggestion (as `enter_accepts` decides) also runs
    /// the line, so one press does both: for commands whose argument is the whole point, like
    /// zoxide's `z` and `zi`. Where Enter wouldn't pick it runs the line as typed, as usual;
    /// with `"always"`, Enter on a complete word runs it instead of only closing the popup.
    /// The command is the one the cursor is in (after `&&`, `|`, `;`), aliases expanded.
    pub enter_runs_commands: Vec<String>,
    /// Add a space after an accepted suggestion (`checkout ` vs `checkout`).
    pub insert_space: bool,
    /// List files before options and subcommands.
    pub files_first: bool,
    /// Commands that open files (editors, viewers, players…): their files and
    /// folders come before their options, as if `files_first` were on.
    pub files_first_commands: Vec<String>,
    /// List hidden files and folders (dot files) even without a dot typed.
    pub show_hidden_files: bool,
    /// Variables whose value `$NAME` completion masks, as name patterns (`"GH_*"`, `"*"` for all),
    /// besides the secret-looking names (`*TOKEN*`, `*_PAT`…) it always masks.
    pub hide_variable_values: Vec<String>,
    /// Commands whose options show only once you type `-`, so their files and other
    /// suggestions get the room. `"*"` for every command.
    pub options_after_dash: Vec<String>,
    /// Show suggestions right after a space (empty current token).
    pub show_on_empty_token: bool,
    /// Pop up automatically for the first word (command names). Off by default so short
    /// commands run with one Enter; the toggle key (Ctrl+Space) always shows them.
    pub complete_commands: bool,
    /// Show completion suggestions only after the toggle key is pressed.
    pub toggle_only: bool,
    /// Up (`keys.prev`) on the first suggestion selects the last one, as Down on the last one
    /// selects the first, instead of closing the popup (so the next Up goes to shell history).
    pub wrap_around: bool,
    /// Search package registries while you type (npm, crates.io, Docker Hub,
    /// PyPI versions, Snap Store, Flathub). What you type for the package name is sent
    /// to them.
    pub online: bool,
    /// Keep the commands that ran, from every lig session (first seeded from your shells'
    /// histories), for `keys.history` to show. Off: nothing is kept, and the history key goes
    /// to the shell.
    pub history: bool,
    /// Keep only the commands that ran without error (exit status 0) in `history`.
    pub history_success_only: bool,
    /// Kill generator commands after this many milliseconds. zsh's own completion
    /// (`completers = ["shell"]`) answers nothing past it too.
    pub generator_timeout_ms: u64,
    /// Cache generator results for this long when the spec doesn't say.
    pub generator_cache_ms: u64,
    /// Commands for which lig never shows suggestions.
    pub disabled_commands: Vec<String>,
    /// For a command with no spec, ask these first, in order, before reading its `--help`:
    /// `"shell"` (what the shell's own Tab offers, in zsh, bash and fish) and `"argc"`
    /// ([argc-completions](https://github.com/sigoden/argc-completions), once set up).
    pub completers: Vec<String>,
    /// Build specs for other commands from their `--help` output / man page.
    pub help_parsing: bool,
    /// Kill `--help` / `man` after this many milliseconds.
    pub help_timeout_ms: u64,
    /// Never run `<command> --help` for these.
    pub help_skip: Vec<String>,
    /// Program resume (OSC 7577, Rex): lig takes the resume reports of the programs in its
    /// shell (Neovim…) and reports them to the terminal as its own, so a restored tab starts lig
    /// and its shell runs the program at the first prompt. zsh, bash and fish.
    pub program_resume: bool,
}

impl Default for Ui {
    fn default() -> Self {
        Ui {
            width: Size::Text("auto".into()),
            min_width: 30,
            max_width: Size::Cells(100),
            height: Size::Cells(8),
            min_height: 0,
            descriptions: true,
            description_position: "right".into(),
            description_lines: 3,
            icons: "auto".into(),
            git_status_badges: DEFAULT_GIT_STATUS_BADGES,
            border: "rounded".into(),
            density: "normal".into(),
            theme: "default".into(),
            colors: Colors::default(),
        }
    }
}

impl Default for Keys {
    fn default() -> Self {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect();
        Keys {
            accept: v(&["enter"]),
            next: v(&["tab", "down", "ctrl-n"]),
            prev: v(&["shift-tab", "up", "ctrl-p"]),
            dismiss: v(&["esc"]),
            toggle: v(&["ctrl-space"]),
            history: v(&["ctrl-r"]),
            folder_history: v(&["alt-r"]),
            accept_and_run: v(&["shift-enter"]),
        }
    }
}

/// File commands, where the files are what you're after.
const OPTIONS_AFTER_DASH: &[&str] = &["ls", "eza", "exa", "lsd", "cp", "mv", "rm", "ln", "mkdir", "rmdir", "touch"];

#[rustfmt::skip]
const FILES_FIRST_COMMANDS: &[&str] = &[
    // Editors
    "code", "code-insiders", "codium", "cursor", "zed", "subl", "atom", "gedit", "gnome-text-editor",
    "kate", "kwrite", "mousepad", "xed", "pluma", "vim", "vi", "nvim", "gvim", "view", "vimdiff", "nano",
    "pico", "micro", "emacs", "emacsclient", "hx", "helix", "kak", "joe", "ne", "mcedit",
    // Viewers and pagers
    "cat", "bat", "batcat", "less", "more", "most", "head", "tail", "glow", "xxd", "hexdump",
    // Opening files and folders
    "open", "xdg-open", "gio", "nautilus", "dolphin", "thunar", "nemo", "pcmanfm",
    // Images, documents and media
    "eog", "feh", "viu", "sxiv", "nsxiv", "imv", "gimp", "inkscape", "evince", "okular", "zathura",
    "xreader", "libreoffice", "soffice", "mpv", "vlc", "totem", "celluloid",
];

impl Default for Behavior {
    fn default() -> Self {
        Behavior {
            fuzzy: true,
            enter_accepts: "auto".into(),
            enter_runs_commands: vec![],
            insert_space: false,
            files_first: false,
            files_first_commands: FILES_FIRST_COMMANDS.iter().map(|c| c.to_string()).collect(),
            show_hidden_files: false,
            hide_variable_values: Vec::new(),
            options_after_dash: OPTIONS_AFTER_DASH.iter().map(|c| c.to_string()).collect(),
            show_on_empty_token: true,
            complete_commands: false,
            toggle_only: false,
            wrap_around: false,
            online: true,
            history: true,
            history_success_only: false,
            generator_timeout_ms: 5000,
            generator_cache_ms: 5000,
            disabled_commands: vec![],
            completers: vec![],
            help_parsing: true,
            help_timeout_ms: 2000,
            help_skip: vec![],
            program_resume: false,
        }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Config, toml::de::Error> {
        let mut c = toml::from_str::<Config>(text)?;
        // `[colors]`, over the older `[ui.colors]`; drawing reads them from `ui`.
        c.ui.colors = c.colors.clone().or(std::mem::take(&mut c.ui.colors));
        c.ui.git_status_badges = c.git_add.git_status_badges.unwrap_or(c.ui.git_status_badges);
        c.git_add.git_status_badges = Some(c.ui.git_status_badges);
        Ok(c)
    }

    /// Load the config file; problems are reported and defaults are used.
    pub fn load() -> Config {
        let path = config_path();
        match std::fs::read_to_string(&path) {
            Ok(text) => Config::parse(&text).unwrap_or_else(|e| {
                eprintln!("lig: ignoring {}: {e}", path.display());
                Config::default()
            }),
            Err(_) => Config::default(),
        }
    }
}

#[cfg(test)]
mod parse_tests {
    use super::Config;

    #[test]
    fn colors_win_over_legacy_ui_colors_and_bad_files_fail() {
        let c = Config::parse("[ui]\ntheme = 'light'\n[ui.colors]\nfg = '7'\nbg = '0'\n[colors]\nfg = '15'\n").unwrap();
        assert_eq!(c.ui.theme, "light");
        // Field by field: `[colors]` wins, `[ui.colors]` fills in.
        assert_eq!(c.ui.colors.fg.as_deref(), Some("15"));
        assert_eq!(c.ui.colors.bg.as_deref(), Some("0"));
        assert!(Config::parse("[colors\n").is_err());
    }

    #[test]
    fn toggle_only_is_opt_in() {
        assert!(!Config::default().behavior.toggle_only);
        assert!(toml::to_string_pretty(&Config::default()).unwrap().contains("toggle_only = false"));
        assert!(Config::parse("[behavior]\ntoggle_only = true\n").unwrap().behavior.toggle_only);
    }

    #[test]
    fn wrap_around_is_opt_in() {
        assert!(!Config::default().behavior.wrap_around);
        assert!(toml::to_string_pretty(&Config::default()).unwrap().contains("wrap_around = false"));
        assert!(Config::parse("[behavior]\nwrap_around = true\n").unwrap().behavior.wrap_around);
    }

    #[test]
    fn git_status_badges_use_generator_config_with_legacy_fallback() {
        let legacy = Config::parse("[ui]\ngit_status_badges = false").unwrap();
        assert!(!legacy.ui.git_status_badges);
        let canonical =
            Config::parse("[ui]\ngit_status_badges = true\n[\"generator:git:add\"]\ngit_status_badges = false")
                .unwrap();
        assert!(!canonical.ui.git_status_badges);
        let icons_only =
            Config::parse("[ui]\ngit_status_badges = false\n[\"generator:git:add\"]\nGit_Added = '+'").unwrap();
        assert!(!icons_only.ui.git_status_badges);
        assert!(matches!(icons_only.git_add.added, Some(super::IconOverride::Glyph(glyph)) if glyph == "+"));

        for (config, enabled) in [(Config::default(), true), (legacy, false)] {
            let defaults: toml::Table = toml::from_str(&toml::to_string_pretty(&config).unwrap()).unwrap();
            assert!(defaults["ui"].get("git_status_badges").is_none());
            assert_eq!(defaults["generator:git:add"]["git_status_badges"].as_bool(), Some(enabled));
        }
    }
}

/// SGR parameters for a color spec, as foreground (`38`) or background (`48`).
pub fn sgr_color(spec: &str, base: u8) -> String {
    let s = spec.trim();
    if let Some(hex) = s.strip_prefix('#')
        && hex.len() == 6
        && let Ok(n) = u32::from_str_radix(hex, 16)
    {
        return format!("{base};2;{};{};{}", n >> 16, (n >> 8) & 0xff, n & 0xff);
    }
    match s.parse::<u8>() {
        Ok(n) => format!("{base};5;{n}"),
        Err(_) => format!("{}", base + 1), // "default": the terminal's color
    }
}

#[cfg(test)]
mod config_dir_tests {
    use super::resolve_config_dir;
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lig-cfgdir-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn dotconfig_beats_native_when_both_exist() {
        let home = tmp("both");
        let native = home.join("Library/Application Support");
        std::fs::create_dir_all(home.join(".config/lig")).unwrap();
        std::fs::create_dir_all(native.join("lig")).unwrap();
        assert_eq!(resolve_config_dir(None, Some(home.clone()), Some(native)), home.join(".config/lig"));
    }

    #[test]
    fn dotconfig_is_default_when_nothing_exists() {
        let home = tmp("none");
        let native = home.join("Library/Application Support");
        assert_eq!(resolve_config_dir(None, Some(home.clone()), Some(native)), home.join(".config/lig"));
    }

    #[test]
    fn native_kept_for_existing_installs() {
        let home = tmp("native");
        let native = home.join("Library/Application Support");
        std::fs::create_dir_all(native.join("lig")).unwrap();
        assert_eq!(resolve_config_dir(None, Some(home), Some(native.clone())), native.join("lig"));
    }

    // `/x` is absolute only on Unix.
    #[cfg(unix)]
    #[test]
    fn absolute_xdg_wins_relative_ignored() {
        let home = tmp("xdg");
        assert_eq!(resolve_config_dir(Some("/x".into()), Some(home.clone()), None), PathBuf::from("/x/lig"));
        assert_eq!(resolve_config_dir(Some("rel".into()), Some(home.clone()), None), home.join(".config/lig"));
    }
}
