use std::collections::BTreeMap;

use serde::de::Error;
use serde::{Deserialize, Deserializer, Serialize};

use crate::keys::Key;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    /// Runs `command`, without a shell.
    Command,
    /// Runs `script` with `interpreter`.
    Shell,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    Plain,
    #[default]
    Ansi,
}

const MAX_LINES: usize = 500;

/// The external tool that shows a kind of file.
#[derive(Debug, Clone, Serialize)]
pub struct Provider {
    pub backend: Backend,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interpreter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    pub output: Output,
    pub max_lines: usize,
}

impl Provider {
    fn command(words: &[&str]) -> Self {
        Self {
            backend: Backend::Command,
            command: words.iter().map(|word| (*word).to_owned()).collect(),
            interpreter: None,
            script: None,
            output: Output::Ansi,
            max_lines: MAX_LINES,
        }
    }

    fn text() -> Self {
        if cfg!(windows) {
            let lines = "--line-range=:{max_lines}";
            let options = ["--color=always", "--style=numbers", "--paging=never", "--wrap=never", lines];
            return Self::command(&[&["bat"], &options[..], &["--", "{file}"]].concat());
        }
        // Debian and Ubuntu install bat as `batcat`.
        let script = r#"
bat=$(command -v bat || command -v batcat) || exit 1
exec "$bat" --color=always --style=numbers --paging=never --wrap=never --line-range=":$LIG_PREVIEW_MAX_LINES" -- "$LIG_PREVIEW_FILE"
"#;
        Self {
            backend: Backend::Shell,
            interpreter: Some("sh".into()),
            script: Some(script.trim_start().into()),
            ..Self::command(&[])
        }
    }

    fn directory() -> Self {
        Self::command(&[
            "eza",
            "--color=always",
            "--icons=always",
            "--group-directories-first",
            "--git-ignore",
            "--ignore-glob=.git",
            "--tree",
            "--level=3",
            "--all",
            "--",
            "{file}",
        ])
    }
}

/// A provider as the user writes it.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Table {
    backend: Option<Backend>,
    command: Option<Vec<String>>,
    interpreter: Option<String>,
    script: Option<String>,
    output: Option<Output>,
    max_lines: Option<usize>,
}

impl Table {
    /// Without a `backend`, the options apply to the `default` provider.
    fn over(self, default: Option<Provider>) -> Result<Provider, String> {
        let mut provider = match (self.backend, default) {
            (Some(Backend::Command), _) => {
                let command = self.command.unwrap_or_default();
                if command.first().is_none_or(|program| program.trim().is_empty()) {
                    return Err("backend = \"command\" needs a command".into());
                }
                if self.script.is_some() || self.interpreter.is_some() {
                    return Err("script and interpreter need backend = \"shell\"".into());
                }
                Provider { command, ..Provider::command(&[]) }
            }
            (Some(Backend::Shell), _) => {
                let Some(script) = self.script.filter(|script| !script.trim().is_empty()) else {
                    return Err("backend = \"shell\" needs a script".into());
                };
                if self.command.is_some() {
                    return Err("command needs backend = \"command\"".into());
                }
                if self.interpreter.as_ref().is_some_and(|program| program.trim().is_empty()) {
                    return Err("interpreter is empty".into());
                }
                Provider {
                    backend: Backend::Shell,
                    interpreter: self.interpreter,
                    script: Some(script),
                    ..Provider::command(&[])
                }
            }
            (None, Some(default)) if self.command.is_none() && self.script.is_none() && self.interpreter.is_none() => {
                default
            }
            _ => return Err("backend must be \"command\" or \"shell\"".into()),
        };
        provider.output = self.output.unwrap_or(provider.output);
        provider.max_lines = self.max_lines.unwrap_or(provider.max_lines);
        if !(1..=4096).contains(&provider.max_lines) {
            return Err("max_lines must be 1–4096".into());
        }
        Ok(provider)
    }
}

fn text<'de, D: Deserializer<'de>>(table: D) -> Result<Provider, D::Error> {
    Table::deserialize(table)?.over(Some(Provider::text())).map_err(D::Error::custom)
}

fn directory<'de, D: Deserializer<'de>>(table: D) -> Result<Provider, D::Error> {
    Table::deserialize(table)?.over(Some(Provider::directory())).map_err(D::Error::custom)
}

fn rules<'de, D: Deserializer<'de>>(tables: D) -> Result<BTreeMap<String, Provider>, D::Error> {
    let mut rules = BTreeMap::new();
    for (name, table) in BTreeMap::<String, Table>::deserialize(tables)? {
        let provider = table.over(None).map_err(|e| D::Error::custom(format!("preview.rules.{name}: {e}")))?;
        let extension = name.trim_start_matches('.').to_lowercase();
        if extension.is_empty() || extension.contains(['/', '\\']) || rules.insert(extension, provider).is_some() {
            return Err(D::Error::custom(format!("invalid or duplicate preview extension rule {name:?}")));
        }
    }
    Ok(rules)
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Keys {
    pub toggle: String,
    #[serde(default)]
    pub zoom: Option<String>,
    pub open: String,
    pub close: String,
    pub up: String,
    pub down: String,
    pub page_up: String,
    pub page_down: String,
}

const DEFAULT_ZOOM_KEY: &str = "alt-z";

impl Default for Keys {
    fn default() -> Self {
        Self {
            toggle: "alt-p".into(),
            zoom: Some(DEFAULT_ZOOM_KEY.into()),
            open: String::new(),
            close: String::new(),
            up: "alt-up".into(),
            down: "alt-down".into(),
            page_up: "page-up".into(),
            page_down: "page-down".into(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub enabled: bool,
    pub min_height: u16,
    pub max_height: u16,
    pub adaptive_size: bool,
    pub scroll_step: usize,
    /// Output past this many bytes is left out.
    pub max_bytes: usize,
    pub timeout_ms: u64,
    pub cache_entries: usize,
    pub mouse: bool,
    pub show_title: bool,
    pub keys: Keys,
    #[serde(deserialize_with = "text")]
    pub text: Provider,
    #[serde(deserialize_with = "directory")]
    pub directory: Provider,
    /// Providers by file extension, over `text`.
    #[serde(deserialize_with = "rules", skip_serializing_if = "BTreeMap::is_empty")]
    pub rules: BTreeMap<String, Provider>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            min_height: 10,
            max_height: 20,
            adaptive_size: true,
            scroll_step: 3,
            max_bytes: 262_144,
            timeout_ms: 2000,
            cache_entries: 16,
            mouse: true,
            show_title: true,
            keys: Keys::default(),
            text: Provider::text(),
            directory: Provider::directory(),
            rules: BTreeMap::new(),
        }
    }
}

impl Config {
    pub fn validate(&mut self) -> Result<(), String> {
        if self.min_height == 0 || self.max_height == 0 {
            return Err("preview.min_height and preview.max_height must be positive row counts".into());
        }
        if !(1..=1_048_576).contains(&self.max_bytes) {
            return Err("preview.max_bytes must be 1–1048576".into());
        }
        if !(1..=30_000).contains(&self.timeout_ms) || self.cache_entries > 64 {
            return Err("preview.timeout_ms must be 1–30000 and cache_entries must be 0–64".into());
        }
        if !(1..=128).contains(&self.scroll_step) {
            return Err("preview.scroll_step must be 1–128".into());
        }
        let mut keys = Vec::new();
        for (name, binding) in [
            ("toggle", self.keys.toggle.as_str()),
            ("zoom", self.keys.zoom.as_deref().unwrap_or_default()),
            ("open", self.keys.open.as_str()),
            ("close", self.keys.close.as_str()),
            ("up", self.keys.up.as_str()),
            ("down", self.keys.down.as_str()),
            ("page_up", self.keys.page_up.as_str()),
            ("page_down", self.keys.page_down.as_str()),
        ] {
            if binding.is_empty() {
                continue;
            }
            let Some(key) = Key::parse_name(binding) else {
                return Err(format!("unknown preview.keys.{name} binding {binding:?}"));
            };
            if keys.contains(&key) {
                return Err(format!("duplicate preview.keys.{name} binding {binding:?}"));
            }
            keys.push(key);
        }
        if self.keys.zoom.is_none() {
            // An explicitly configured shortcut takes priority over the default zoom key.
            let taken = Key::parse_name(DEFAULT_ZOOM_KEY).is_some_and(|key| keys.contains(&key));
            self.keys.zoom = Some(if taken { String::new() } else { DEFAULT_ZOOM_KEY.into() });
        }
        Ok(())
    }
}
