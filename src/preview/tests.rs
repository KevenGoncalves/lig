use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use super::*;
use crate::engine::{Kind, Suggestion};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let index = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("lig-preview-test-{}-{index}", std::process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self, name: &str, body: impl AsRef<[u8]>) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, body).unwrap();
        path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn request(path: PathBuf) -> Request {
    Request {
        cwd: path.parent().unwrap().to_owned(),
        path,
        search_path: None,
        viewport: (32, 10),
        classify_only: false,
        git_mode: None,
    }
}

fn read(request: &Request, config: &Config) -> Arc<Document> {
    load(request, config, &mut Cache::new(config.cache_entries), &|| false)
}

fn text(doc: &Document) -> String {
    let Content::Text(doc) = &doc.content else { panic!("expected text") };
    doc.lines
        .iter()
        .map(|line| line.iter().map(|span| span.text.as_str()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn configuration_is_opt_in_validated_and_resolves_rules() {
    let parse = crate::config::Config::parse;
    assert!(!parse("").unwrap().preview.enabled);
    let cfg = parse(
        r#"
        [preview]
        enabled = true
        show_on = "on_hover"
        min_height = 11
        max_height = 18
        on_hover_open_delay = 450
        animation = "reveal"
        animation_duration_ms = 600
        [preview.text]
        max_lines = 120
        line_numbers = false
        syntax_highlighting = false
        backend = "shell"
        script = "printf '%s' \"$LIG_PREVIEW_FILE\""
        [preview.image]
        max_lines = 80
        [preview.rules.".JSON"]
        backend = "command"
        command = ["jq", ".", "{file}"]
    "#,
    )
    .unwrap()
    .preview;
    assert_eq!(cfg.min_height, 11);
    assert_eq!(cfg.max_height, 18);
    assert_eq!(cfg.show_on, config::ShowOn::OnHover);
    assert_eq!(cfg.on_hover_open_delay, 450);
    assert_eq!(cfg.animation, config::Animation::Reveal);
    assert_eq!(cfg.animation_duration_ms, 600);
    assert_eq!(cfg.text.max_lines, 120);
    assert_eq!(cfg.image.max_lines, 80);
    assert_eq!(routing::engine(&cfg, "json", routing::Category::Text).backend, Backend::Command);
    assert_eq!(routing::engine(&cfg, "yaml", routing::Category::Text).backend, Backend::Shell);
    assert_eq!(routing::engine(&cfg, "zip", routing::Category::Archive).backend, Backend::Native);
    for table in [
        "[preview]\nwidth = 28",
        "[preview]\nheight = 8",
        "[preview]\nmin_width = 28",
        "[preview]\nmax_width = 'auto'",
        "[preview]\nmin_height = '60%'",
        "[preview]\nmax_height = 'auto'",
        "[preview]\nmin_height = 0",
        "[preview]\nmax_height = 0",
        "[preview]\nmargin = 1",
        "[preview]\npreserve_prompt = true",
        "[preview.keys]\nresize_floating = 'alt-z'",
        "[preview.keys]\ntoggle_layout = 'alt-f'",
        "[preview]\nmax_bytes = 0",
        "[preview]\ngraphics_max_bytes = 0",
        "[preview]\ngraphics_max_bytes = 16777217",
        "[preview]\nmax_lines = 2",
        "[preview]\nposition = 'auto'",
        "[preview]\nstart_hidden = true",
        "[preview]\nauto_open_delay_ms = 10",
        "[preview]\nlayout = 'inline'",
        "[preview]\non_hover_open_delay = 30001",
        "[preview.text]\nmax_lines = 5000",
        "[preview]\nanimation_duration_ms = 30001",
        "[preview]\nscreen_margin = 41",
        "[preview]\nanimation = 'slide'",
        "[preview]\nunknown = 1",
        "[preview.text]\nbackend = 'command'",
        "[preview.text]\nbackend = 'shell'",
        "[preview.keys]\nup = 'not a key'",
    ] {
        assert!(parse(table).is_err(), "{table}");
    }
    let legacy =
        parse("[preview.image]\nline_numbers = false\nsyntax_highlighting = true\nfallback = 'native'").unwrap();
    let generated = toml::to_string(&legacy).unwrap();
    for key in ["line_numbers", "syntax_highlighting", "fallback"] {
        assert!(!generated.contains(key));
    }
    let defaults = toml::to_string_pretty(&crate::config::Config::default()).unwrap();
    assert!(!parse(&defaults).unwrap().preview.enabled);
}

#[test]
fn filesystem_adapter_uses_insert_value_and_respects_the_typed_path_prefix() {
    let dir = Fixture::new();
    let filenames = ["sp ace.rs", "é&x.rs", "a=b", "a's.rs"];
    let item = |insert: String, delete| Suggestion {
        label: "decorative display label".into(),
        description: String::new(),
        git_status: None,
        kind: Kind::File,
        icon: None,
        insert,
        delete,
        back: 0,
        query: String::new(),
    };
    for file in filenames {
        let s = item(format!("{} ", crate::parser::escape(file)), 1);
        assert_eq!(target::file_from_candidate("cat x", &s, &dir.0), Some(dir.0.join(file)));
    }
    let sep = std::path::MAIN_SEPARATOR;
    let prefix = format!("cat sub{sep}x");
    assert_eq!(
        target::file_from_candidate(&prefix, &item("ordinary.rs ".into(), 1), &dir.0),
        Some(dir.0.join("sub").join("ordinary.rs"))
    );
    assert!(target::file_from_candidate("cat x", &item("one.bin | another.bin ".into(), 1), &dir.0).is_none());
}

#[test]
fn category_routing_uses_extensions_only() {
    use routing::Category::*;
    assert_eq!(routing::extension(Path::new("data.TAR.GZ")), "tar.gz");
    assert_eq!(routing::category("webm", false), Media);
    assert_eq!(routing::category("mkv", false), Media);
    assert_eq!(routing::category("tar.gz", false), Archive);
    assert_eq!(routing::category("png", false), Image);
    assert_eq!(routing::category("ini", false), Text);
    assert_eq!(routing::category("", true), Directory);
}

#[test]
fn cache_reuses_external_content_and_checks_file_stamp_and_viewport() {
    let dir = Fixture::new();
    let path = dir.file("file.txt", "old contents");
    let request = request(path.clone());
    let mut cache = Cache::new(1);
    let script =
        if cfg!(windows) { "Get-Content -Raw -LiteralPath $env:LIG_PREVIEW_FILE" } else { "cat \"$LIG_PREVIEW_FILE\"" };
    let mut config = Config::default();
    config.text.backend = Backend::Shell;
    config.text.script = Some(script.into());
    let first = load(&request, &config, &mut cache, &|| false);
    assert!(Arc::ptr_eq(&first, &load(&request, &config, &mut cache, &|| false)));
    fs::write(&path, "new contents").unwrap();
    File::options().write(true).open(&path).unwrap().set_modified(SystemTime::UNIX_EPOCH).unwrap();
    let current = load(&request, &config, &mut cache, &|| false);
    assert_eq!(text(&current), "new contents");
    assert!(!Arc::ptr_eq(&first, &current));
    let mut moved = request.clone();
    moved.viewport = (44, 16);
    assert!(!Arc::ptr_eq(&current, &load(&moved, &config, &mut cache, &|| false)));
    moved.viewport = (45, 16);
    assert!(!Arc::ptr_eq(&current, &load(&moved, &config, &mut cache, &|| false)));
    assert_eq!(cache.items.len(), 1);
}

#[test]
fn missing_provider_never_reads_or_renders_file_contents() {
    let dir = Fixture::new();
    let source = request(dir.file("private.txt", "must stay unread"));
    assert_eq!(text(&read(&source, &Config::default())), "External preview unavailable");
}

#[cfg(unix)]
#[test]
fn external_directory_cache_expires_when_nested_files_change() {
    let dir = Fixture::new();
    let root = dir.0.join("root");
    fs::create_dir_all(root.join("child")).unwrap();
    fs::write(root.join("child/old.txt"), "").unwrap();
    let request = request(root.clone());
    let config = crate::config::Config::parse(
        "[preview.directory]\nbackend = 'shell'\nscript = '''printf '%s\\n' \"$LIG_PREVIEW_FILE\"/child/*'''\n",
    )
    .unwrap()
    .preview;
    let mut cache = Cache::new(1);
    let first = load(&request, &config, &mut cache, &|| false);
    assert!(text(&first).contains("old.txt"));
    assert!(cache.items.front().unwrap().expires.is_some());

    let root_stamp = root.metadata().unwrap().modified().unwrap();
    fs::write(root.join("child/new.txt"), "").unwrap();
    assert_eq!(root.metadata().unwrap().modified().unwrap(), root_stamp);
    assert!(Arc::ptr_eq(&first, &load(&request, &config, &mut cache, &|| false)));
    cache.items.front_mut().unwrap().expires = Some(Instant::now());
    let refreshed = load(&request, &config, &mut cache, &|| false);
    assert!(!Arc::ptr_eq(&first, &refreshed));
    assert!(text(&refreshed).contains("new.txt"));
}

#[cfg(unix)]
#[test]
fn external_argv_and_shell_keep_unicode_and_metacharacters_as_data() {
    let dir = Fixture::new();
    let request = request(dir.file("é '\" ; $({width}).txt", "native fallback"));
    let cfg = crate::config::Config::parse(
        r#"
        [preview]
        [preview.text]
        max_lines = 12
        backend = "command"
        command = ["printf", "%s\n", "file={file}", "{width}x{height}/{max_lines}:{extension}"]
        output = "plain"
    "#,
    )
    .unwrap()
    .preview;
    let rendered = text(&read(&request, &cfg));
    assert_eq!(rendered, format!("file={}\n32x10/12:txt", request.path.display()));
    let cfg = crate::config::Config::parse(r#"
        [preview.text]
        backend = "shell"
        interpreter = "sh"
        script = 'printf "%s:%sx%s:%s" "$LIG_PREVIEW_FILE" "$LIG_PREVIEW_WIDTH" "$LIG_PREVIEW_HEIGHT" "$LIG_PREVIEW_EXT"'
    "#).unwrap().preview;
    assert_eq!(text(&read(&request, &cfg)), format!("{}:32x10:txt", request.path.display()));
}

#[cfg(unix)]
#[test]
fn git_formatter_uses_provider_stdout_and_falls_back_on_error() {
    let dir = Fixture::new();
    let mut request = request(dir.0.join("selected path.txt"));
    request.git_mode = Some("staged");
    let mut config = crate::config::Config::parse(
        r#"
        [preview.git]
        backend = "command"
        command = ["printf", "raw %s", "{git_mode}"]
        formatter = ["sh", "-c", "printf 'formatted at %s: ' \"$1\"; cat", "_", "{width}"]
        "#,
    )
    .unwrap()
    .preview;
    assert_eq!(text(&read(&request, &config)), "formatted at 32: raw staged");
    for formatter in [vec!["lig-test-missing-formatter"], vec!["sh", "-c", "printf partial; exit 1"], vec!["true"]] {
        config.git.formatter = formatter.into_iter().map(String::from).collect();
        assert_eq!(text(&read(&request, &config)), "raw staged");
    }
}

#[cfg(unix)]
#[test]
fn external_failure_timeout_and_overflow_show_simple_message() {
    let dir = Fixture::new();
    let request = request(dir.file("file.txt", "native fallback"));
    for command in [
        vec!["lig-test-missing-preview-command"],
        vec!["sh", "-c", "exit 3"],
        vec!["sh", "-c", "sleep 4"],
        vec!["printf", "%0220d", "0"],
        vec!["printf", "\x1b[31m"],
        vec!["sh", "-c", "printf '%0400d' 0 >&2"],
    ] {
        let mut cfg = Config { max_bytes: 64, timeout_ms: 90, ..Config::default() };
        cfg.text.backend = Backend::Command;
        cfg.text.command = command.iter().map(|s| (*s).to_owned()).collect();
        let start = Instant::now();
        assert_eq!(text(&read(&request, &cfg)), "External preview unavailable", "{command:?}");
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}

#[cfg(unix)]
#[test]
fn obsolete_work_is_cancelled_and_only_the_latest_document_is_delivered() {
    let dir = Fixture::new();
    let first = request(dir.file("old.txt", "old"));
    let latest = request(dir.file("new.rs", "latest marker"));
    let started = dir.0.join("started");
    let leaked = dir.0.join("leaked");
    let mut config = Config { timeout_ms: 5000, ..Config::default() };
    config.text.backend = Backend::Shell;
    config.text.script = Some("cat \"$LIG_PREVIEW_FILE\"".into());
    config.rules.insert(
        "txt".into(),
        config::Engine {
            backend: Backend::Shell,
            script: Some("touch started; (sleep .8; touch leaked) & wait; printf obsolete".into()),
            ..Default::default()
        },
    );
    let (tx, rx) = crossbeam_channel::unbounded();
    let worker = Worker::start(config, move |id, doc| {
        tx.send((id, doc)).unwrap();
    })
    .unwrap();
    worker.request(first);
    let deadline = Instant::now() + Duration::from_secs(2);
    while !started.exists() {
        assert!(Instant::now() < deadline, "external preview did not start");
        std::thread::sleep(Duration::from_millis(10));
    }
    let expected = worker.request(latest);
    let (id, doc) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(id, expected);
    assert_eq!(text(&doc), "latest marker");
    assert!(rx.recv_timeout(Duration::from_millis(850)).is_err());
    assert!(!leaked.exists(), "an obsolete preview child survived");
}

#[cfg(windows)]
#[test]
fn windows_job_reaps_a_descendant_when_the_leader_exits() {
    let dir = Fixture::new();
    let source = request(dir.file("preview.txt", "native fallback"));
    let powershell =
        PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let descendant =
        "Start-Sleep -Milliseconds 500; [IO.File]::WriteAllText((Join-Path (Get-Location).Path 'leaked'), 'orphan')";
    let script: Vec<u8> = descendant.encode_utf16().flat_map(u16::to_le_bytes).collect();
    let script = crate::remote::base64(&script);
    let mut config = Config { timeout_ms: 8000, ..Config::default() };
    config.text.backend = Backend::Shell;
    config.text.interpreter = Some(powershell.to_string_lossy().into_owned());
    config.text.script = Some(format!(
        "$ErrorActionPreference = 'Stop'; Start-Process -FilePath (Join-Path $PSHOME 'powershell.exe') -WorkingDirectory (Get-Location).Path -ArgumentList '-NoProfile -EncodedCommand {script}'; [Console]::Write('parent result')"
    ));
    assert_eq!(text(&read(&source, &config)), "parent result");
    std::thread::sleep(Duration::from_secs(2));
    assert!(!dir.0.join("leaked").exists(), "the preview descendant escaped its job");
}

#[test]
fn preview_key_defaults_distinguish_visibility_and_zoom() {
    use crate::keys::{self, Key};
    let config = Config::default();
    let toggle = Key::parse_name(&config.keys.toggle).unwrap();
    let zoom = Key::parse_name(config.keys.zoom.as_deref().unwrap()).unwrap();
    assert_eq!(keys::split(b"\x1bz")[0].1, zoom);
    assert_eq!(keys::split(b"\x1b[122;3u")[0].1, zoom);
    assert_eq!(keys::split(b"\x1bp")[0].1, toggle);

    let config = crate::config::Config::parse("[preview]\nshow_controls=true\npreserve_completion=true").unwrap();
    let roundtrip = toml::to_string(&config).unwrap();
    assert!(!roundtrip.contains("show_controls") && !roundtrip.contains("preserve_completion"));
    assert!(crate::config::Config::parse("[preview.keys]\nzoom='alt-P'\nopen='shift-alt-p'").is_err());
    let defaults = crate::config::Config::parse("").unwrap().preview;
    assert_eq!(defaults.show_on, config::ShowOn::Always);
    assert_eq!(defaults.on_hover_open_delay, 500);
    assert_eq!(defaults.animation, config::Animation::None);
    assert_eq!(defaults.animation_duration_ms, 300);
    assert_eq!(defaults.min_height, 10);
    assert_eq!(defaults.max_height, 20);
}

#[test]
fn preview_key_overrides_survive_new_defaults() {
    for (input, zoom) in [("toggle='alt-p'", "alt-z"), ("zoom='alt-f'", "alt-f"), ("open='alt-z'", ""), ("zoom=''", "")]
    {
        let config = crate::config::Config::parse(&format!("[preview.keys]\n{input}")).unwrap();
        assert_eq!(config.preview.keys.zoom.as_deref(), Some(zoom), "{input}");
    }
}
