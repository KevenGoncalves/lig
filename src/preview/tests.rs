use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::SystemTime;

use super::*;
use crate::engine::{Kind, Suggestion};
use crate::preview::config::Backend;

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
    Request { cwd: path.parent().unwrap().to_owned(), path, search_path: None, viewport: (32, 10) }
}

fn shell(script: &str) -> Provider {
    Provider {
        backend: Backend::Shell,
        command: Vec::new(),
        interpreter: None,
        script: Some(script.into()),
        output: Output::Ansi,
        max_lines: 200,
    }
}

fn read(request: &Request, config: &Config) -> Arc<Document> {
    load(request, config, &mut Cache::new(config.cache_entries), &|| false)
}

fn text(doc: &Document) -> String {
    doc.text
        .lines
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
        min_height = 11
        max_height = 18
        [preview.text]
        max_lines = 120
        [preview.directory]
        backend = "shell"
        script = "ls"
        [preview.rules.".JSON"]
        backend = "command"
        command = ["jq", ".", "{file}"]
        [preview.rules."tar.gz"]
        backend = "command"
        command = ["tar", "tf", "{file}"]
        [preview.rules.gz]
        backend = "command"
        command = ["zcat", "{file}"]
    "#,
    )
    .unwrap()
    .preview;
    assert_eq!((cfg.min_height, cfg.max_height), (11, 18));
    let default = Config::default();
    assert_eq!(cfg.text.max_lines, 120);
    assert_eq!((cfg.text.script, cfg.text.command), (default.text.script, default.text.command));
    assert_eq!((cfg.directory.backend, cfg.directory.command.len()), (Backend::Shell, 0));
    let rules = Config { rules: cfg.rules, ..Config::default() };
    let program = |name: &str| rule(&rules, Path::new(name)).map(|(_, p)| p.command[0].clone());
    assert_eq!(program("a.Json").as_deref(), Some("jq"));
    assert_eq!(program("backup.2026.TAR.GZ").as_deref(), Some("tar"));
    assert_eq!(program("log.gz").as_deref(), Some("zcat"));
    assert_eq!(program("notes.txt"), None);
    assert_eq!(program("json"), None);
    for table in [
        "[preview]\nwidth = 28",
        "[preview]\nmin_height = '60%'",
        "[preview]\nmin_height = 0",
        "[preview]\nmax_height = 0",
        "[preview]\nmax_bytes = 0",
        "[preview]\ntimeout_ms = 0",
        "[preview]\nunknown = 1",
        "[preview.text]\nmax_lines = 5000",
        "[preview.text]\nbackend = 'native'",
        "[preview.text]\nbackend = 'command'",
        "[preview.text]\nbackend = 'command'\ncommand = ['']",
        "[preview.text]\nbackend = 'command'\ncommand = ['cat']\nscript = 'cat'",
        "[preview.text]\nbackend = 'shell'",
        "[preview.text]\ncommand = ['cat', '{file}']",
        "[preview.rules.md]\nmax_lines = 10",
        "[preview.rules.'a/b']\nbackend = 'command'\ncommand = ['cat']",
        "[preview.rules.md]\nbackend = 'command'\ncommand = ['cat']\n[preview.rules.'.MD']\nbackend = 'command'\ncommand = ['cat']",
        "[preview.keys]\nup = 'not a key'",
        "[preview.keys]\nzoom = 'alt-P'\nopen = 'shift-alt-p'",
    ] {
        assert!(parse(table).is_err(), "{table}");
    }
    let defaults = toml::to_string_pretty(&crate::config::Config::default()).unwrap();
    let printed = parse(&defaults).unwrap().preview;
    assert!(!printed.enabled);
    assert_eq!(printed.text.script, Config::default().text.script);
    assert_eq!(printed.directory.command, Config::default().directory.command);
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
fn cache_reuses_external_content_and_checks_file_stamp_and_viewport() {
    let dir = Fixture::new();
    let path = dir.file("file.txt", "old contents");
    let request = request(path.clone());
    let mut cache = Cache::new(1);
    let script =
        if cfg!(windows) { "Get-Content -Raw -LiteralPath $env:LIG_PREVIEW_FILE" } else { "cat \"$LIG_PREVIEW_FILE\"" };
    let mut config = Config::default();
    config.text = shell(script);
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

/// Tools that don't exist, so lig shows the files itself.
fn without_tools() -> Config {
    crate::config::Config::parse(
        "[preview.text]\nbackend = 'command'\ncommand = ['lig-test-missing']\n\
         [preview.directory]\nbackend = 'command'\ncommand = ['lig-test-missing']\n",
    )
    .unwrap()
    .preview
}

#[test]
fn files_without_a_tool_are_shown_plainly() {
    let dir = Fixture::new();
    let config = without_tools();
    let show = |path: PathBuf| text(&read(&request(path), &config));
    assert_eq!(show(dir.file("a.txt", "one\ntwo\x1b[2J")), " 1 one\n 2 two\u{fffd}[2J");
    assert_eq!(show(dir.file("empty", "")), "Empty file");
    assert_eq!(show(dir.file("data.bin", b"\x7fELF\0\0")), "Binary file, 6 bytes");
    assert_eq!(show(dir.0.join("gone")), "Cannot open: entity not found");
    let short = Config { max_bytes: 6, ..without_tools() };
    assert_eq!(text(&read(&request(dir.0.join("a.txt")), &short)), " 1 one\n 2 tw");
}

#[test]
fn folders_without_a_tool_are_listed_folders_first() {
    let dir = Fixture::new();
    let mut config = without_tools();
    let root = dir.0.join("root");
    fs::create_dir_all(root.join("src")).unwrap();
    let show = |config: &Config| text(&read(&request(root.clone()), config));
    assert_eq!(text(&read(&request(root.join("src")), &config)), "Empty folder");
    for name in ["b.txt", "A.txt", "c.txt"] {
        fs::write(root.join(name), "").unwrap();
    }
    assert_eq!(show(&config), format!("src{}\nA.txt\nb.txt\nc.txt", std::path::MAIN_SEPARATOR));
    config.directory.max_lines = 3;
    assert_eq!(show(&config), format!("src{}\nA.txt\n… 2 more", std::path::MAIN_SEPARATOR));
}

#[cfg(unix)]
#[test]
fn a_binary_file_reaches_only_the_tool_set_for_its_extension() {
    let dir = Fixture::new();
    let config = crate::config::Config::parse(
        "[preview.text]\nbackend = 'command'\ncommand = ['printf', 'TEXT_TOOL']\n\
         [preview.rules.png]\nbackend = 'command'\ncommand = ['printf', 'PNG_TOOL']\n",
    )
    .unwrap()
    .preview;
    let show = |name| text(&read(&request(dir.file(name, b"\0\x01")), &config));
    assert_eq!(show("a.png"), "PNG_TOOL");
    assert_eq!(show("a.bin"), "Binary file, 2 bytes");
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
fn a_tool_that_fails_or_takes_too_long_is_replaced() {
    let dir = Fixture::new();
    let request = request(dir.file("file.txt", "contents"));
    for command in [
        vec!["lig-test-missing-preview-command"],
        vec!["sh", "-c", "printf partial; exit 3"],
        vec!["sh", "-c", "sleep 4"],
        vec!["printf", "\x1b[31m"],
    ] {
        let mut cfg = Config { timeout_ms: 90, ..Config::default() };
        cfg.text.backend = Backend::Command;
        cfg.text.command = command.iter().map(|s| (*s).to_owned()).collect();
        let start = Instant::now();
        assert_eq!(text(&read(&request, &cfg)), " 1 contents", "{command:?}");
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
    config.text = shell("cat \"$LIG_PREVIEW_FILE\"");
    config.rules.insert("txt".into(), shell("touch started; (sleep .8; touch leaked) & wait; printf obsolete"));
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

    let defaults = crate::config::Config::parse("").unwrap().preview;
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
