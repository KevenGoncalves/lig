use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::keys::Key;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ShowOn {
    #[default]
    Always,
    KeyToggle,
    OnHover,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Backend {
    #[default]
    Native,
    Command,
    Shell,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Fallback {
    #[default]
    Native,
    Metadata,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Animation {
    #[default]
    None,
    Fade,
    Reveal,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Output {
    Plain,
    #[default]
    Ansi,
    /// Keep terminal image protocol sequences from a trusted external provider.
    Graphics,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Engine {
    pub backend: Backend,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interpreter: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub script: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub formatter: Vec<String>,
    pub output: Output,
    pub max_lines: usize,
    #[serde(rename = "fallback", skip_serializing)]
    pub(super) _fallback: Option<Fallback>,
    #[serde(rename = "line_numbers", skip_serializing)]
    pub(super) _line_numbers: Option<bool>,
    #[serde(rename = "syntax_highlighting", skip_serializing)]
    pub(super) _syntax_highlighting: Option<bool>,
}

impl Default for Engine {
    fn default() -> Self {
        Self {
            backend: Backend::default(),
            command: Vec::new(),
            interpreter: None,
            script: None,
            formatter: Vec::new(),
            output: Output::default(),
            max_lines: 200,
            _fallback: None,
            _line_numbers: None,
            _syntax_highlighting: None,
        }
    }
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
    pub show_on: ShowOn,
    /// Delay before showing an unchanged selection in `on_hover` mode.
    pub on_hover_open_delay: u64,
    /// Visual transition when a preview becomes visible.
    pub animation: Animation,
    /// Duration of preview entrance transitions in milliseconds; 0 disables animation.
    pub animation_duration_ms: u64,
    pub min_height: u16,
    pub max_height: u16,
    pub adaptive_size: bool,
    pub scroll_step: usize,
    pub max_bytes: usize,
    pub graphics_max_bytes: usize,
    pub timeout_ms: u64,
    pub cache_entries: usize,
    #[serde(rename = "preserve_completion", skip_serializing)]
    pub(super) legacy_preserve_completion: bool,
    pub mouse: bool,
    pub show_title: bool,
    #[serde(rename = "show_controls", skip_serializing)]
    pub(super) legacy_show_controls: bool,
    pub keys: Keys,
    pub text: Engine,
    pub image: Engine,
    pub archive: Engine,
    pub media: Engine,
    pub directory: Engine,
    /// Produces the selected Git diff using an external provider.
    pub git: Engine,
    pub rules: BTreeMap<String, Engine>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            show_on: ShowOn::Always,
            on_hover_open_delay: 500,
            animation: Animation::None,
            animation_duration_ms: 300,
            min_height: 10,
            max_height: 20,
            adaptive_size: true,
            scroll_step: 3,
            max_bytes: 262_144,
            graphics_max_bytes: 4 * 1024 * 1024,
            timeout_ms: 2000,
            cache_entries: 16,
            legacy_preserve_completion: true,
            mouse: true,
            show_title: true,
            legacy_show_controls: true,
            keys: Keys::default(),
            text: Engine::default(),
            image: Engine::default(),
            archive: Engine::default(),
            media: Engine::default(),
            directory: Engine::default(),
            git: Engine::default(),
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
        if !(1..=16_777_216).contains(&self.graphics_max_bytes) {
            return Err("preview.graphics_max_bytes must be 1–16777216".into());
        }
        if !(1..=30_000).contains(&self.timeout_ms) || self.cache_entries > 64 {
            return Err("preview.timeout_ms must be 1–30000 and cache_entries must be 0–64".into());
        }
        if self.on_hover_open_delay > 30_000 {
            return Err("preview.on_hover_open_delay must be 0–30000".into());
        }
        if self.animation_duration_ms > 30_000 {
            return Err("preview.animation_duration_ms must be 0–30000".into());
        }
        if !(1..=128).contains(&self.scroll_step) {
            return Err("preview.scroll_step must be 1–128".into());
        }
        for (name, engine) in [
            ("text", &self.text),
            ("image", &self.image),
            ("archive", &self.archive),
            ("media", &self.media),
            ("directory", &self.directory),
            ("git", &self.git),
        ] {
            validate_engine(name, engine)?;
        }
        for (ext, engine) in &self.rules {
            validate_engine(&format!("rules.{ext}"), engine)?;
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
        let mut rules = BTreeMap::new();
        for (name, engine) in std::mem::take(&mut self.rules) {
            let ext = name.trim_start_matches('.').to_lowercase();
            if ext.is_empty() || ext.contains(['/', '\\']) || rules.insert(ext, engine).is_some() {
                return Err(format!("invalid or duplicate preview extension rule {name:?}"));
            }
        }
        self.rules = rules;
        for (name, engine) in [
            ("text", &self.text),
            ("image", &self.image),
            ("archive", &self.archive),
            ("media", &self.media),
            ("directory", &self.directory),
            ("git", &self.git),
        ]
        .into_iter()
        .chain(self.rules.iter().map(|(name, engine)| (name.as_str(), engine)))
        {
            match engine.backend {
                Backend::Command if engine.command.first().is_none_or(|exe| exe.trim().is_empty()) => {
                    return Err(format!("preview backend {name:?} requires a nonempty command array"));
                }
                Backend::Shell
                    if engine.script.as_ref().is_none_or(|script| script.trim().is_empty())
                        || engine.interpreter.as_ref().is_some_and(|exe| exe.trim().is_empty()) =>
                {
                    return Err(format!("preview backend {name:?} requires a script and a valid interpreter"));
                }
                _ => {}
            }
        }
        Ok(())
    }
}

fn validate_engine(name: &str, engine: &Engine) -> Result<(), String> {
    if !(1..=4096).contains(&engine.max_lines) {
        return Err(format!("preview.{name}.max_lines must be 1–4096"));
    }
    if let Some(exe) = engine.formatter.first() {
        if name != "git" || exe.trim().is_empty() {
            return Err("preview.git.formatter must name an executable and is only supported for Git".into());
        }
    }
    if name == "git" && engine.output == Output::Graphics {
        return Err("preview.git.output must be plain or ansi".into());
    }
    Ok(())
}
