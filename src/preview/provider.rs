//! Runs the tool that shows a file.

use std::path::Path;
use std::time::Duration;

use super::Request;
use super::config::{Backend, Config, Output, Provider};
use super::content::{self, Text};
use crate::exec::{self, Cmd, Limits};

/// What a provider can ask for: in a command's arguments, and in a script's environment.
type Values = [(&'static str, &'static str, String); 5];

fn expand(mut argument: &str, values: &Values) -> String {
    let mut out = String::new();
    while let Some(index) = argument.find('{') {
        let (before, tail) = argument.split_at(index);
        out.push_str(before);
        if let Some((key, _, value)) = values.iter().find(|(key, ..)| tail.starts_with(key)) {
            out.push_str(value);
            argument = &tail[key.len()..];
        } else {
            out.push('{');
            argument = &tail[1..];
        }
    }
    out + argument
}

fn argv(provider: &Provider, values: &Values) -> Vec<String> {
    if provider.backend == Backend::Command {
        let mut words = provider.command.iter();
        return words.next().cloned().into_iter().chain(words.map(|word| expand(word, values))).collect();
    }
    let interpreter = provider.interpreter.as_deref().unwrap_or(if cfg!(windows) { "powershell.exe" } else { "sh" });
    let script = provider.script.as_deref().unwrap_or_default();
    let name = Path::new(interpreter).file_stem().and_then(|name| name.to_str()).unwrap_or_default();
    if name.eq_ignore_ascii_case("pwsh") || name.eq_ignore_ascii_case("powershell") {
        let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let encoded = crate::remote::base64(&utf16);
        return [interpreter, "-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded]
            .map(String::from)
            .to_vec();
    }
    [interpreter, "-c", script].map(String::from).to_vec()
}

pub fn run(
    request: &Request,
    provider: &Provider,
    extension: &str,
    config: &Config,
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<Text> {
    let file = request.path.to_str().ok_or_else(|| anyhow::anyhow!("the path is not UTF-8"))?;
    let values = [
        ("{file}", "LIG_PREVIEW_FILE", file.to_owned()),
        ("{width}", "LIG_PREVIEW_WIDTH", request.viewport.0.to_string()),
        ("{height}", "LIG_PREVIEW_HEIGHT", request.viewport.1.to_string()),
        ("{max_lines}", "LIG_PREVIEW_MAX_LINES", provider.max_lines.to_string()),
        ("{extension}", "LIG_PREVIEW_EXT", extension.to_owned()),
    ];
    let argv = argv(provider, &values);
    let mut env: Vec<_> = values.into_iter().map(|(_, name, value)| (name.to_owned(), value)).collect();
    env.extend(request.search_path.clone().map(|path| ("PATH".to_owned(), path)));
    let limits = Limits { lines: Some(provider.max_lines), bytes: Some(config.max_bytes), cancelled: Some(cancelled) };
    let timeout = Duration::from_millis(config.timeout_ms);
    let out = exec::run_limited(Cmd::Argv(&argv), &request.cwd, &env, timeout, None, limits);
    anyhow::ensure!(out.status == 0, "{} ended with {} {}", argv[0], out.status, out.stderr.trim());
    content::external(&out.stdout, provider.max_lines, provider.output == Output::Ansi)
        .ok_or_else(|| anyhow::anyhow!("{} printed nothing", argv[0]))
}
