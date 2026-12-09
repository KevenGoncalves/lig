//! Generators shared by the built-in specs.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::spec::{GenCtx, Generator, GitChange, GitStatus, Icon, Kind, SuggestionDef, Trigger, gen_fn, sug};

// ---------------------------------------------------------------- git

/// Local and remote branches, most recently committed first.
pub fn git_branches() -> Generator {
    gen_fn("git:branches", |cx| {
        let out = cx.lines(&[
            "git",
            "--no-optional-locks",
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname)%09%(subject)",
            "refs/heads",
            "refs/remotes",
        ]);
        out.iter()
            .filter_map(|l| {
                let (r, subject) = l.split_once('\t').unwrap_or((l, ""));
                if let Some(b) = r.strip_prefix("refs/heads/") {
                    Some(sug(b).desc(subject).priority(60.0))
                } else {
                    let b = r.strip_prefix("refs/remotes/")?;
                    (!b.ends_with("/HEAD")).then(|| sug(b).desc(subject).priority(40.0))
                }
            })
            .collect()
    })
}

pub fn git_local_branches() -> Generator {
    gen_fn("git:local-branches", |cx| {
        cx.lines(&[
            "git",
            "--no-optional-locks",
            "for-each-ref",
            "--sort=-committerdate",
            "--format=%(refname:short)%09%(subject)",
            "refs/heads",
        ])
        .iter()
        .map(|l| {
            let (b, s) = l.split_once('\t').unwrap_or((l, ""));
            sug(b).desc(s)
        })
        .collect()
    })
}

pub fn git_remotes() -> Generator {
    gen_fn("git:remotes", |cx| {
        cx.lines(&["git", "remote", "-v"])
            .iter()
            .filter_map(|l| {
                let mut p = l.split_whitespace();
                let (name, url) = (p.next()?, p.next().unwrap_or(""));
                l.ends_with("(fetch)").then(|| sug(name).desc(url))
            })
            .collect()
    })
}

pub fn git_tags() -> Generator {
    gen_fn("git:tags", |cx| {
        cx.lines(&["git", "tag", "--sort=-creatordate"]).into_iter().map(|t| sug(t).desc("tag")).collect()
    })
}

pub fn git_commits() -> Generator {
    gen_fn("git:commits", |cx| {
        cx.lines(&["git", "--no-optional-locks", "log", "-n", "100", "--format=%h%x09%s%x09%cr"])
            .iter()
            .map(|l| {
                let mut p = l.splitn(3, '\t');
                let (h, s, when) = (p.next().unwrap_or(""), p.next().unwrap_or(""), p.next().unwrap_or(""));
                sug(h).desc(format!("{s} ({when})"))
            })
            .collect()
    })
}

pub fn git_stashes() -> Generator {
    gen_fn("git:stashes", |cx| {
        cx.lines(&["git", "stash", "list", "--format=%gd%x09%s"])
            .iter()
            .map(|l| {
                let (n, s) = l.split_once('\t').unwrap_or((l, ""));
                sug(n).desc(s)
            })
            .collect()
    })
}

/// Which changed files a git command is interested in.
#[derive(Clone, Copy)]
pub enum Changes {
    /// Modified in the worktree or untracked.
    Unstaged,
    /// In the index (`git restore --staged`, `git reset`).
    Staged,
    /// Modified tracked files (`git restore`, `git checkout --`).
    Modified,
    /// Paths shown by `git diff`, switching to the index with --cached or --staged.
    Diff,
}

/// Files from `git status`, as paths relative to the shell's directory.
pub fn git_changed(which: Changes) -> Generator {
    let id = match which {
        Changes::Unstaged => "git:unstaged",
        Changes::Staged => "git:staged",
        Changes::Modified => "git:modified",
        Changes::Diff => "git:diff-paths",
    };
    gen_fn(id, move |cx| {
        let staged_diff = matches!(which, Changes::Diff)
            && cx.tokens[..cx.tokens.len().saturating_sub(1)]
                .iter()
                .take_while(|token| token.as_str() != "--")
                .any(|token| matches!(token.as_str(), "--cached" | "--staged"));
        let prefix = cx.run(&["git", "rev-parse", "--show-prefix"]).unwrap_or_default();
        let prefix = prefix.trim();
        let Some(out) =
            cx.run(&["git", "--no-optional-locks", "-c", "core.quotePath=false", "status", "--porcelain", "-uall"])
        else {
            return vec![];
        };
        let mut v = vec![];
        for l in out.lines() {
            if l.len() < 4 {
                continue;
            }
            let (x, y) = (l.as_bytes()[0], l.as_bytes()[1]);
            let keep = match which {
                Changes::Unstaged => y != b' ' || x == b'?',
                Changes::Staged => x != b' ' && x != b'?',
                Changes::Diff if staged_diff => x != b' ' && x != b'?',
                Changes::Modified | Changes::Diff => y != b' ' && x != b'?',
            };
            if !keep {
                continue;
            }
            let mut path = &l[3..];
            if let Some((_, new)) = path.split_once(" -> ") {
                path = new;
            }
            let path = path.trim_matches('"');
            let state = match (x, y) {
                (b'?', _) => "untracked",
                (_, b'M') | (b'M', _) => "modified",
                (_, b'D') | (b'D', _) => "deleted",
                (b'A', _) => "added",
                (b'R', _) => "renamed",
                (b'U', _) | (_, b'U') => "conflict",
                _ => "changed",
            };
            v.push(sug(relative_to(path, prefix)).desc(state).kind(Kind::File).priority(55.0));
        }
        v
    })
}

pub fn is_git_worktree(id: &str) -> bool {
    matches!(id, "git:add" | "git:unstaged")
}

pub(crate) fn git_worktree(id: &str) -> Generator {
    gen_fn(id, |cx| {
        let prefix = cx.run(&["git", "rev-parse", "--show-prefix"]).unwrap_or_default();
        let prefix = prefix.strip_suffix('\n').unwrap_or(&prefix);
        let Some(out) = cx.run(&["git", "--no-optional-locks", "status", "--porcelain=v1", "-z", "-uall"]) else {
            return vec![];
        };
        let mut records = out.split_terminator('\0');
        let mut files = Vec::new();
        let mut paths = HashMap::new();
        while let Some(record) = records.next() {
            let [x, y, b' ', ..] = *record.as_bytes() else { continue };
            let original = if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
                // In -z format the destination is first, followed by the original path.
                records.next()
            } else {
                None
            };
            let staged = y == b' ';
            let (description, change) = match (x, y) {
                (b'?', b'?') => ("untracked", GitChange::Added),
                (b'U', _) | (_, b'U') | (b'A', b'A') | (b'D', b'D') => ("conflict", GitChange::Modified),
                _ => match if staged { x } else { y } {
                    b'A' => ("added", GitChange::Added),
                    b'C' => ("copied", GitChange::Added),
                    b'D' => ("deleted", GitChange::Deleted),
                    b'R' => ("renamed", GitChange::Modified),
                    _ => ("modified", GitChange::Modified),
                },
            };
            let path = &record[3..];
            let kind = if path.ends_with('/') { Kind::Folder } else { Kind::File };
            let mut file = sug(relative_to(path, prefix)).desc(description).kind(kind).priority(55.0);
            file.git_status = Some(GitStatus::new(change, staged));
            if let Some(&i) = paths.get(path) {
                // A staged deletion and its untracked replacement can have the same path.
                if !staged {
                    files[i] = file;
                }
            } else {
                paths.insert(path, files.len());
                files.push(file);
            }
            if let Some(original) = original.filter(|_| x == b'R' || y == b'R') {
                let mut source = sug(relative_to(original, prefix));
                source.git_status = Some(GitStatus::new(GitChange::Deleted, y != b'R'));
                source.git_folder_only = true;
                files.push(source);
            }
        }
        files
    })
}

/// `path` is relative to the repo root; `prefix` is the cwd relative to it.
fn relative_to(path: &str, prefix: &str) -> String {
    if let Some(p) = path.strip_prefix(prefix) {
        return p.to_string();
    }
    let up = prefix.trim_end_matches('/').split('/').filter(|s| !s.is_empty()).count();
    format!("{}{path}", "../".repeat(up))
}

// ---------------------------------------------------------------- docker

pub fn docker_containers(all: bool) -> Generator {
    let id = if all { "docker:containers" } else { "docker:running" };
    gen_fn(id, move |cx| {
        let mut argv = vec!["docker", "ps", "--format", "{{.Names}}\t{{.Image}}\t{{.Status}}"];
        if all {
            argv.push("-a");
        }
        cx.lines(&argv)
            .iter()
            .map(|l| {
                let p: Vec<&str> = l.split('\t').collect();
                sug(p[0]).desc(format!("{} — {}", p.get(1).unwrap_or(&""), p.get(2).unwrap_or(&"")))
            })
            .collect()
    })
}

pub fn docker_images() -> Generator {
    gen_fn("docker:images", |cx| {
        cx.lines(&["docker", "images", "--format", "{{.Repository}}:{{.Tag}}\t{{.Size}}"])
            .iter()
            .filter(|l| !l.starts_with("<none>"))
            .map(|l| {
                let (n, s) = l.split_once('\t').unwrap_or((l, ""));
                sug(n).desc(s)
            })
            .collect()
    })
}

pub fn docker_list(id: &'static str, what: &'static str) -> Generator {
    gen_fn(id, move |cx| cx.lines(&["docker", what, "ls", "--format", "{{.Name}}"]).into_iter().map(sug).collect())
}

pub fn compose_services() -> Generator {
    gen_fn("docker:compose-services", |cx| {
        cx.lines(&["docker", "compose", "config", "--services"]).into_iter().map(|s| sug(s).desc("service")).collect()
    })
}

// ---------------------------------------------------------------- files in the project

pub fn find_up(cwd: &Path, name: &str) -> Option<PathBuf> {
    cwd.ancestors().map(|d| d.join(name)).find(|p| p.is_file())
}

/// `package.json` scripts.
pub fn npm_scripts() -> Generator {
    gen_fn("npm:scripts", |cx| {
        let Some(pj) = find_up(cx.cwd, "package.json") else { return vec![] };
        let Ok(v) =
            std::fs::read_to_string(pj).map(|t| serde_json::from_str::<serde_json::Value>(&t).unwrap_or_default())
        else {
            return vec![];
        };
        v["scripts"]
            .as_object()
            .map(|o| o.iter().map(|(k, c)| sug(k.clone()).desc(c.as_str().unwrap_or("")).priority(60.0)).collect())
            .unwrap_or_default()
    })
}

/// `package.json` dependencies.
pub fn npm_deps() -> Generator {
    gen_fn("npm:deps", |cx| {
        let Some(pj) = find_up(cx.cwd, "package.json") else { return vec![] };
        let v: serde_json::Value =
            std::fs::read_to_string(pj).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let mut out = vec![];
        for (section, label) in [
            ("dependencies", "dependency"),
            ("devDependencies", "dev dependency"),
            ("peerDependencies", "peer dependency"),
        ] {
            if let Some(o) = v[section].as_object() {
                out.extend(
                    o.iter().map(|(k, ver)| sug(k.clone()).desc(format!("{label} {}", ver.as_str().unwrap_or("")))),
                );
            }
        }
        out
    })
}

/// Cargo targets of a kind (`bin`, `example`, …) from conventional dirs and `[[bin]]` tables.
pub fn cargo_targets(kind: &'static str) -> Generator {
    gen_fn(&format!("cargo:{kind}"), move |cx| {
        let Some(manifest) = find_up(cx.cwd, "Cargo.toml") else { return vec![] };
        let root = manifest.parent().unwrap_or(cx.cwd);
        let dir = match kind {
            "bin" => "src/bin",
            "example" => "examples",
            "test" => "tests",
            _ => "benches",
        };
        let mut names: Vec<String> = std::fs::read_dir(root.join(dir))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if p.extension().is_some_and(|x| x == "rs") {
                    p.file_stem().map(|s| s.to_string_lossy().into_owned())
                } else if p.join("main.rs").is_file() {
                    p.file_name().map(|s| s.to_string_lossy().into_owned())
                } else {
                    None
                }
            })
            .collect();
        if let Ok(v) = std::fs::read_to_string(&manifest).map(|t| t.parse::<toml::Table>().unwrap_or_default()) {
            if let Some(arr) = v.get(kind).and_then(|x| x.as_array()) {
                names.extend(arr.iter().filter_map(|t| t.get("name")?.as_str().map(str::to_string)));
            }
            if kind == "bin"
                && root.join("src/main.rs").is_file()
                && let Some(n) = v.get("package").and_then(|p| p.get("name")).and_then(|n| n.as_str())
            {
                names.push(n.to_string());
            }
        }
        names.sort();
        names.dedup();
        names.into_iter().map(|n| sug(n).desc(kind)).collect()
    })
}

pub fn cargo_features() -> Generator {
    gen_fn("cargo:features", |cx| {
        let Some(manifest) = find_up(cx.cwd, "Cargo.toml") else { return vec![] };
        let v = std::fs::read_to_string(manifest).ok().and_then(|t| t.parse::<toml::Table>().ok()).unwrap_or_default();
        v.get("features")
            .and_then(|f| f.as_table())
            .map(|t| t.keys().map(|k| sug(k.clone()).desc("feature")).collect())
            .unwrap_or_default()
    })
    .query_after(",")
}

pub fn cargo_packages() -> Generator {
    gen_fn("cargo:packages", |cx| {
        let Some(out) = cx.run(&["cargo", "metadata", "--no-deps", "--format-version", "1", "--offline"]) else {
            return vec![];
        };
        let v: serde_json::Value = serde_json::from_str(&out).unwrap_or_default();
        v["packages"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|p| Some(sug(p["name"].as_str()?).desc(p["version"].as_str().unwrap_or(""))))
                    .collect()
            })
            .unwrap_or_default()
    })
    .ttl(30_000)
}

pub fn cargo_installed() -> Generator {
    gen_fn("cargo:installed", |cx| {
        cx.lines(&["cargo", "install", "--list"])
            .iter()
            .filter(|l| !l.starts_with(' '))
            .filter_map(|l| {
                let (n, rest) = l.split_once(' ')?;
                Some(sug(n).desc(rest.trim_end_matches(':')))
            })
            .collect()
    })
}

pub fn make_targets() -> Generator {
    gen_fn("make:targets", |cx| {
        let dir = cx.flag_value(&["-C", "--directory"]).map_or_else(|| cx.cwd.to_path_buf(), |d| cx.cwd.join(d));
        let file = cx
            .flag_value(&["-f", "--file", "--makefile"])
            .map(|f| dir.join(f))
            .or_else(|| ["GNUmakefile", "makefile", "Makefile"].iter().map(|n| dir.join(n)).find(|p| p.is_file()));
        let Some(text) = file.and_then(|f| std::fs::read_to_string(f).ok()) else { return vec![] };
        let mut out: Vec<SuggestionDef> = vec![];
        let mut last_comment = String::new();
        for line in text.lines() {
            if let Some(c) = line.strip_prefix("##").or_else(|| line.strip_prefix('#')) {
                last_comment = c.trim().to_string();
                continue;
            }
            if line.starts_with(['\t', ' ', '.']) || line.contains(":=") || line.contains("?=") {
                last_comment.clear();
                continue;
            }
            if let Some((targets, rest)) = line.split_once(':') {
                if rest.starts_with('=') || targets.contains(['$', '%', '=']) {
                    continue;
                }
                // `target: deps ## description`
                let desc =
                    rest.split_once("##").map(|(_, d)| d.trim().to_string()).unwrap_or_else(|| last_comment.clone());
                for t in targets.split_whitespace() {
                    if !out.iter().any(|s| s.meta.names[0] == t) {
                        out.push(sug(t).desc(desc.clone()));
                    }
                }
            }
            last_comment.clear();
        }
        out
    })
}

// ---------------------------------------------------------------- system

pub fn processes() -> Generator {
    gen_fn("sys:pids", |cx| {
        cx.lines(&["ps", "-eo", "pid=,comm="])
            .iter()
            .filter_map(|l| {
                let (pid, name) = l.trim().split_once(' ')?;
                Some(sug(pid).desc(name.trim()))
            })
            .rev()
            .collect()
    })
    .ttl(2000)
}

pub fn process_names() -> Generator {
    gen_fn("sys:process-names", |cx| {
        let mut names = cx.lines(&["ps", "-eo", "comm="]);
        names.sort();
        names.dedup();
        names.into_iter().map(|n| sug(n).desc("process")).collect()
    })
    .ttl(2000)
}

/// `systemctl` units; `--user` in the line lists user units.
pub fn systemd_units() -> Generator {
    gen_fn("systemd:units", |cx| {
        let user = cx.has_flag(&["--user"]);
        let mut base = vec!["systemctl", "--no-legend", "--plain", "--no-pager"];
        if user {
            base.push("--user");
        }
        let mut out: Vec<SuggestionDef> = vec![];
        let mut argv = base.clone();
        argv.extend(["list-units", "--all"]);
        for l in cx.lines(&argv) {
            let p: Vec<&str> = l.split_whitespace().collect();
            if p.len() >= 4 {
                let desc = format!("{} — {}", p[3], p[4..].join(" "));
                out.push(sug(p[0]).desc(desc).priority(if p[3] == "running" { 60.0 } else { 50.0 }));
            }
        }
        let mut argv = base;
        argv.push("list-unit-files");
        for l in cx.lines(&argv) {
            let p: Vec<&str> = l.split_whitespace().collect();
            if !p.is_empty() && !out.iter().any(|s| s.meta.names[0] == p[0]) {
                out.push(sug(p[0]).desc(p.get(1).copied().unwrap_or("")));
            }
        }
        out
    })
    .ttl(10_000)
}

pub fn apt_installed() -> Generator {
    gen_fn("apt:installed", |cx| {
        cx.lines(&["dpkg-query", "-W", "-f", "${Package}\n"]).into_iter().map(|p| sug(p).desc("installed")).collect()
    })
    .ttl(60_000)
}

/// Package names starting with the first two typed characters.
pub fn apt_available() -> Generator {
    gen_fn("apt:available", |cx| {
        let prefix: String = cx.current().chars().take(2).collect();
        if prefix.chars().count() < 2 {
            return vec![];
        }
        cx.lines(&["apt-cache", "pkgnames", &prefix]).into_iter().map(sug).collect()
    })
    .trigger(Trigger::Prefix(2))
    .ttl(300_000)
}

pub fn ssh_hosts() -> Generator {
    gen_fn("ssh:hosts", |_| ssh_host_list()).ttl(30_000)
}

/// Hosts from `~/.ssh/config` (following `Include`), the system config, and `known_hosts`.
pub fn ssh_host_list() -> Vec<SuggestionDef> {
    {
        let home = dirs::home_dir().unwrap_or_default();
        let mut hosts: Vec<SuggestionDef> = vec![];
        let mut add = |h: &str, desc: &str| {
            if !h.contains(['*', '?', '!']) && !hosts.iter().any(|s| s.meta.names[0] == h) {
                hosts.push(sug(h).desc(desc));
            }
        };
        let mut configs = vec![home.join(".ssh/config"), PathBuf::from("/etc/ssh/ssh_config")];
        let mut i = 0;
        while i < configs.len() && i < 32 {
            let text = std::fs::read_to_string(&configs[i]).unwrap_or_default();
            for line in text.lines() {
                let words = ssh_config_words(line);
                let mut p = words.iter().map(String::as_str);
                match p.next().map(str::to_ascii_lowercase).as_deref() {
                    Some("host") => p.for_each(|h| add(h, "ssh config")),
                    Some("include") => {
                        for inc in p {
                            let inc = inc.replace('~', &home.to_string_lossy());
                            let path =
                                if inc.starts_with('/') { PathBuf::from(&inc) } else { home.join(".ssh").join(&inc) };
                            if let Some(parent) = path.parent().filter(|_| inc.contains('*')) {
                                configs.extend(
                                    std::fs::read_dir(parent).into_iter().flatten().flatten().map(|e| e.path()),
                                );
                            } else {
                                configs.push(path);
                            }
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }
        let known = std::fs::read_to_string(home.join(".ssh/known_hosts")).unwrap_or_default();
        for h in known_host_names(&known) {
            add(h, "known host");
        }
        hosts
    }
}

/// Host names in a `known_hosts` file: `[host]:port` as `host`; hashed (`|1|…`) ones skipped.
/// A line of ssh_config as ssh reads it: `Keyword value…` or `Keyword=value`, `"quoted words"`,
/// and a `#` that starts a word comments out the rest.
fn ssh_config_words(line: &str) -> Vec<String> {
    let mut words = vec![];
    let mut word = String::new();
    let (mut in_word, mut quoted) = (false, false);
    for c in line.chars() {
        if quoted {
            if c == '"' {
                quoted = false;
            } else {
                word.push(c);
            }
            continue;
        }
        match c {
            '"' => (quoted, in_word) = (true, true),
            '#' if !in_word => break,
            // `=` only between the keyword and its first value.
            c if c.is_whitespace() || (c == '=' && words.len() + usize::from(in_word) <= 1) => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                word.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}

fn known_host_names(text: &str) -> Vec<&str> {
    let mut out = vec![];
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let first = fields.next().filter(|f| !f.starts_with('#'));
        // An optional `@cert-authority` or `@revoked` marker comes before the hosts.
        let hosts = if first.is_some_and(|f| f.starts_with('@')) { fields.next() } else { first };
        if let Some(h) = hosts.filter(|h| !h.starts_with('|')) {
            for h in h.split(',') {
                out.push(h.trim_start_matches('[').split(']').next().unwrap_or(h));
            }
        }
    }
    out
}

pub fn tmux_sessions() -> Generator {
    gen_fn("tmux:sessions", |cx| {
        cx.lines(&["tmux", "list-sessions", "-F", "#S\t#{session_windows} windows#{?session_attached, (attached),}"])
            .iter()
            .map(|l| {
                let (n, d) = l.split_once('\t').unwrap_or((l, ""));
                sug(n).desc(d)
            })
            .collect()
    })
}

pub fn pip_installed() -> Generator {
    gen_fn("pip:installed", |cx| {
        let prog = cx.tokens.first().map_or("pip", String::as_str);
        cx.lines(&[prog, "list", "--format=freeze", "--disable-pip-version-check"])
            .iter()
            .filter_map(|l| {
                let (n, v) = l.split_once("==")?;
                Some(sug(n).desc(v))
            })
            .collect()
    })
    .ttl(30_000)
}

pub fn rustup_toolchains() -> Generator {
    gen_fn("rustup:toolchains", |cx| {
        cx.lines(&["rustup", "toolchain", "list"])
            .iter()
            .map(|l| {
                let name = l.split_whitespace().next().unwrap_or(l);
                sug(name).desc(l.strip_prefix(name).unwrap_or("").trim())
            })
            .collect()
    })
}

pub fn rustup_list(id: &'static str, what: &'static str, installed: bool) -> Generator {
    gen_fn(id, move |cx| {
        let mut argv = vec!["rustup", what, "list"];
        if installed {
            argv.push("--installed");
        }
        cx.lines(&argv).into_iter().map(|t| sug(t.split_whitespace().next().unwrap_or("").to_string())).collect()
    })
    .ttl(60_000)
}

// ---------------------------------------------------------------- asdf

/// The plugin named on the line (`asdf list all nodejs …`).
fn asdf_plugin(cx: &GenCtx) -> Option<String> {
    cx.positionals().into_iter().skip(1).find(|p| *p != "all").map(str::to_string)
}

/// Installed plugins.
pub fn asdf_plugins() -> Generator {
    gen_fn("asdf:plugins", |cx| cx.lines(&["asdf", "plugin", "list"]).into_iter().map(sug).collect()).ttl(10_000)
}

/// Plugins in the asdf-plugins repository, with their URL.
pub fn asdf_plugins_all() -> Generator {
    gen_fn("asdf:plugins-all", |cx| {
        cx.lines(&["asdf", "plugin", "list", "all"])
            .into_iter()
            .filter_map(|l| {
                let mut words = l.split_whitespace();
                let name = words.next()?.to_string();
                Some(sug(name).desc(words.next().unwrap_or("")))
            })
            .collect()
    })
    .ttl(3_600_000)
}

/// Installed versions of the plugin on the line, the current one marked.
pub fn asdf_installed() -> Generator {
    gen_fn("asdf:installed", |cx| {
        let Some(plugin) = asdf_plugin(cx) else { return vec![] };
        cx.lines(&["asdf", "list", &plugin])
            .into_iter()
            // Skip messages like "No versions installed".
            .filter(|l| !l.contains(char::is_whitespace))
            .map(|l| match l.strip_prefix('*') {
                Some(v) => sug(v).desc("current").priority(60.0),
                None => sug(l),
            })
            .collect()
    })
    .ttl(5000)
}

/// Every version the plugin can install, newest first, after `latest`.
pub fn asdf_versions() -> Generator {
    gen_fn("asdf:versions", |cx| {
        let Some(plugin) = asdf_plugin(cx) else { return vec![] };
        let mut out = vec![sug("latest").desc("the latest stable version").priority(60.0)];
        let versions = cx.lines(&["asdf", "list", "all", &plugin]);
        out.extend(versions.into_iter().rev().filter(|l| !l.contains(char::is_whitespace)).map(sug));
        out
    })
    .ttl(3_600_000)
}

/// Commands with an asdf shim.
pub fn asdf_shims() -> Generator {
    gen_fn("asdf:shims", |_| {
        let data = std::env::var_os("ASDF_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".asdf")))
            .unwrap_or_default();
        let mut names: Vec<String> = std::fs::read_dir(data.join("shims"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names.into_iter().map(sug).collect()
    })
    .ttl(10_000)
}

// ---------------------------------------------------------------- php

/// Laravel Artisan commands. `artisan --help` only describes `list`, so these
/// come from `list --format=json`, falling back to `--raw`.
pub fn artisan_commands() -> Generator {
    gen_fn("php:artisan-commands", |cx| {
        let mut out: Vec<SuggestionDef> = cx
            .run(&["php", "artisan", "list", "--format=json"])
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
            .map(|v| {
                v["commands"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|c| c["hidden"] != true)
                    .filter_map(|c| Some(sug(c["name"].as_str()?).desc(c["description"].as_str().unwrap_or(""))))
                    .collect()
            })
            .unwrap_or_default();
        if out.is_empty() {
            out.extend(cx.lines(&["php", "artisan", "list", "--raw"]).into_iter().map(sug));
        }
        out
    })
    .ttl(30_000)
}

// ---------------------------------------------------------------- ghostty

/// Themes Ghostty can load, and where they come from.
pub fn ghostty_themes() -> Generator {
    gen_fn("ghostty:themes", |cx| {
        cx.lines(&["ghostty", "+list-themes", "--plain"])
            .into_iter()
            .map(|l| match l.rsplit_once(" (") {
                // `Dracula (resources)`: shipped with Ghostty, `(user)`: yours.
                Some((name, "resources)")) => sug(name).desc("built-in"),
                Some((name, _)) => sug(name).desc("your theme"),
                None => sug(&*l),
            })
            .collect()
    })
    .ttl(3_600_000)
}

/// Font families Ghostty finds.
pub fn ghostty_fonts() -> Generator {
    gen_fn("ghostty:fonts", |cx| {
        let out = cx.run(&["ghostty", "+list-fonts"]).unwrap_or_default();
        // Families start at the margin; their faces are indented below them.
        out.lines().filter(|l| !l.is_empty() && !l.starts_with(char::is_whitespace)).map(sug).collect()
    })
    .ttl(3_600_000)
}

// ---------------------------------------------------------------- opencode

/// Models of the configured providers, as `provider/model`.
pub fn opencode_models() -> Generator {
    gen_fn("opencode:models", |cx| {
        cx.lines(&["opencode", "models"]).into_iter().filter(|l| l.contains('/')).map(sug).collect()
    })
    .ttl(60_000)
}

/// Sessions of the current project, newest first, with their title.
pub fn opencode_sessions() -> Generator {
    gen_fn("opencode:sessions", |cx| {
        let out = cx.run(&["opencode", "session", "list", "--format", "json"]).unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap_or_default();
        v.as_array()
            .into_iter()
            .flatten()
            .filter_map(|s| Some(sug(s["id"].as_str()?).desc(s["title"].as_str().unwrap_or(""))))
            .collect()
    })
    .ttl(10_000)
}

/// Agents that can be chosen (internal ones left out).
pub fn opencode_agents() -> Generator {
    gen_fn("opencode:agents", |cx| {
        let out = cx.run(&["opencode", "debug", "agents"]).unwrap_or_default();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap_or_default();
        v.as_array()
            .into_iter()
            .flatten()
            .filter(|a| a["hidden"].as_bool() != Some(true))
            .filter_map(|a| Some(sug(a["id"].as_str()?).desc(a["description"].as_str().unwrap_or(""))))
            .collect()
    })
    .ttl(60_000)
}

// ---------------------------------------------------------------- dnf

/// Installed packages, from the rpm database.
pub fn dnf_installed() -> Generator {
    gen_fn("dnf:installed", |cx| {
        let mut names = cx.lines(&["rpm", "-qa", "--qf", "%{NAME}\\n"]);
        names.sort();
        names.dedup();
        names.into_iter().map(sug).collect()
    })
    .ttl(30_000)
}

/// Packages in the enabled repos, from dnf's metadata cache (`-C`: no downloads while typing).
pub fn dnf_available() -> Generator {
    gen_fn("dnf:available", |cx| {
        let argv = ["dnf", "-q", "-C", "repoquery", "--available", "--qf", "%{name}\\n"];
        let out = cached_output(cx, &argv, "dnf-available.txt", std::time::Duration::from_secs(6 * 3600));
        let mut names: Vec<&str> =
            out.as_deref().unwrap_or("").lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        names.sort_unstable();
        names.dedup();
        names.into_iter().map(sug).collect()
    })
    .ttl(600_000)
}

/// Repositories: `which` is `--all`, `--enabled` or `--disabled`.
pub fn dnf_repos(id: &'static str, which: &'static str) -> Generator {
    gen_fn(id, move |cx| {
        cx.lines(&["dnf", "-q", "-C", "repolist", which])
            .into_iter()
            .filter(|l| !l.starts_with("repo id"))
            .map(|l| {
                let (repo, name) = l.split_once(char::is_whitespace).unwrap_or((&l, ""));
                sug(repo).desc(name.trim())
            })
            .collect()
    })
    .ttl(60_000)
}

/// Transactions in the history, newest first, with what they did.
pub fn dnf_history() -> Generator {
    gen_fn("dnf:history", |cx| {
        cx.lines(&["dnf", "-q", "history", "list"])
            .into_iter()
            .filter_map(|l| {
                // dnf4 separates the columns with `|`, dnf5 with spaces.
                let (id, rest) = l.split_once(|c: char| c.is_whitespace() || c == '|')?;
                id.parse::<u64>().ok()?;
                let desc = rest.replace('|', " ").split_whitespace().collect::<Vec<_>>().join(" ");
                Some(sug(id).desc(desc))
            })
            .collect()
    })
    .ttl(10_000)
}

// ---------------------------------------------------------------- kubectl

fn kube_base(cx: &GenCtx) -> Vec<String> {
    let mut v = vec!["kubectl".to_string()];
    if let Some(ns) = cx.flag_value(&["-n", "--namespace"]) {
        v.push(format!("--namespace={ns}"));
    }
    if let Some(c) = cx.flag_value(&["--context"]) {
        v.push(format!("--context={c}"));
    }
    v
}

/// Names of the resource type typed before (`kubectl get deploy <here>`), or pods.
pub fn kube_names(default_type: Option<&str>) -> Generator {
    let default_type = default_type.map(str::to_string);
    gen_fn(&format!("kube:names:{}", default_type.as_deref().unwrap_or("")), move |cx| {
        let ty = match &default_type {
            Some(t) => t.clone(),
            None => match cx.positionals().get(1) {
                Some(t) => t.to_string(),
                None => return vec![],
            },
        };
        let mut argv = kube_base(cx);
        argv.extend(["get".into(), ty.clone(), "-o".into(), "name".into()]);
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        cx.lines(&argv).iter().map(|l| sug(l.rsplit('/').next().unwrap_or(l)).desc(ty.clone())).collect()
    })
    .ttl(5000)
}

pub fn kube_contexts() -> Generator {
    gen_fn("kube:contexts", |cx| {
        cx.lines(&["kubectl", "config", "get-contexts", "-o", "name"]).into_iter().map(sug).collect()
    })
}

pub fn kube_namespaces() -> Generator {
    gen_fn("kube:namespaces", |cx| {
        cx.lines(&["kubectl", "get", "namespaces", "-o", "name"])
            .iter()
            .map(|l| sug(l.trim_start_matches("namespace/")))
            .collect()
    })
    .ttl(30_000)
}

#[cfg(test)]
mod tests {
    use super::{known_host_names, relative_to, remote_target, ssh_config_words};

    #[test]
    fn ssh_config_lines_as_ssh_reads_them() {
        let words = |l: &str| ssh_config_words(l);
        // Issue #48: a trailing comment isn't more hosts.
        assert_eq!(words("Host nas nas-ts  # Can't have two consecutive Host entries"), ["Host", "nas", "nas-ts"]);
        assert_eq!(words("Host=pi"), ["Host", "pi"]);
        assert_eq!(words("  Host = pi box"), ["Host", "pi", "box"]);
        assert_eq!(words("Host \"my box\" x#y"), ["Host", "my box", "x#y"]);
        assert_eq!(words("# Host commented"), Vec::<String>::new());
        assert_eq!(words("Include ~/.ssh/conf.d/* # more"), ["Include", "~/.ssh/conf.d/*"]);
    }

    #[test]
    fn known_hosts_skip_comments_and_markers() {
        let text = "# comment\n@cert-authority *.example.com ssh-rsa AAAA\n@revoked old.example.com ssh-rsa AAAA\n\
                    |1|abc=|def= ssh-ed25519 AAAA\n[pi]:2222,10.0.0.2 ssh-ed25519 AAAA\n";
        assert_eq!(known_host_names(text), ["*.example.com", "old.example.com", "pi", "10.0.0.2"]);
    }

    #[test]
    fn every_listed_generator_exists() {
        for (id, _) in super::BUILTIN_IDS {
            assert!(super::builtin(id).is_some_and(|g| g.id == *id || id.starts_with("kube:")), "{id}");
        }
        assert!(super::builtin("files:file://").is_some() && super::builtin("kube:names:services").is_some());
    }

    #[test]
    fn remote_targets() {
        assert_eq!(remote_target("pi:"), Some(("pi", "")));
        assert_eq!(remote_target("admin@10.0.8.43:~/a b"), Some(("admin@10.0.8.43", "~/a b")));
        assert_eq!(remote_target("./a:b"), None);
        assert_eq!(remote_target(":x"), None);
        assert_eq!(remote_target("pi"), None);
    }

    #[test]
    fn git_paths_relative_to_cwd() {
        assert_eq!(relative_to("src/main.rs", ""), "src/main.rs");
        assert_eq!(relative_to("src/main.rs", "src/"), "main.rs");
        assert_eq!(relative_to("README.md", "src/specs/"), "../../README.md");
    }
}

/// `<prefix>` followed by local paths (`file://…`, `fileb://…`).
pub fn prefixed_files(prefix: String) -> Generator {
    gen_fn(&format!("files:{prefix}"), move |cx| {
        let cur = cx.current();
        let Some(rest) = cur.strip_prefix(prefix.as_str()) else {
            return vec![sug(prefix.clone()).desc("local file").insert(prefix.clone())];
        };
        let dir_part = rest.rfind('/').map_or("", |i| &rest[..=i]);
        let dir = if let Some(r) = dir_part.strip_prefix("~/") {
            dirs::home_dir().unwrap_or_default().join(r)
        } else {
            cx.cwd.join(dir_part)
        };
        let mut v: Vec<SuggestionDef> = std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                if e.path().is_dir() { sug(format!("{name}/")).kind(Kind::Folder) } else { sug(name).kind(Kind::File) }
            })
            .collect();
        v.sort_by(|a, b| a.meta.names[0].cmp(&b.meta.names[0]));
        v
    })
    .trigger(Trigger::Chars("/".into()))
    .query_after("/")
}

pub fn docker_contexts() -> Generator {
    gen_fn("docker:contexts", |cx| {
        cx.lines(&["docker", "context", "ls", "--format", "{{.Name}}"]).into_iter().map(sug).collect()
    })
}

/// Dependencies listed in the nearest `Cargo.toml`.
pub fn cargo_deps() -> Generator {
    gen_fn("cargo:deps", |cx| {
        let Some(m) = find_up(cx.cwd, "Cargo.toml") else { return vec![] };
        let v = std::fs::read_to_string(m).ok().and_then(|t| t.parse::<toml::Table>().ok()).unwrap_or_default();
        let mut out = vec![];
        for (sec, d) in [
            ("dependencies", "dependency"),
            ("dev-dependencies", "dev dependency"),
            ("build-dependencies", "build dependency"),
        ] {
            if let Some(t) = v.get(sec).and_then(|x| x.as_table()) {
                out.extend(t.keys().map(|k| sug(k.clone()).desc(d)));
            }
        }
        out
    })
}

/// ssh hosts as `host:` (for scp/rsync remote paths), then the paths on that host.
pub fn ssh_hosts_colon() -> Generator {
    gen_fn("ssh:hosts-colon", |cx| {
        if let Some((host, path)) = remote_target(cx.current()) {
            return remote_paths(cx, host, path);
        }
        ssh_host_list()
            .into_iter()
            .map(|s| {
                let n = format!("{}:", s.meta.names[0]);
                sug(n.clone()).desc("remote host").insert(n)
            })
            .collect()
    })
    .ttl(30_000)
    .trigger(Trigger::Chars(":/".into()))
    .query_after(":/")
}

/// `[user@]host:path` split at the colon; a local path with a colon (`./a:b`) isn't one.
fn remote_target(token: &str) -> Option<(&str, &str)> {
    let (host, path) = token.split_once(':')?;
    let ok = !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || "._-@".contains(c));
    ok.then_some((host, path))
}

/// The folder being typed on `host`, listed over ssh. `BatchMode`: with no key or agent
/// login, ssh fails at once instead of asking for a password.
fn remote_paths(cx: &GenCtx, host: &str, path: &str) -> Vec<SuggestionDef> {
    let base = path.rfind('/').map_or(path, |i| &path[i + 1..]);
    let ls = crate::remote::ls_command(path);
    let argv = ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=3", host, &ls];
    cx.lines(&argv)
        .into_iter()
        .filter(|name| !name.starts_with('.') || base.starts_with('.'))
        .map(|name| if name.ends_with('/') { sug(name).kind(Kind::Folder) } else { sug(name).kind(Kind::File) })
        .collect()
}

/// Local users from `/etc/passwd`.
pub fn sys_users() -> Generator {
    gen_fn("sys:users", |_| {
        std::fs::read_to_string("/etc/passwd")
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.split(':').next())
            .map(sug)
            .collect()
    })
}

/// Apps in `/Applications` and `~/Applications` (macOS), by name.
pub fn macos_apps() -> Generator {
    gen_fn("macos:apps", |_| {
        let dirs = [Some(PathBuf::from("/Applications")), dirs::home_dir().map(|h| h.join("Applications"))];
        let mut names: Vec<String> = dirs
            .iter()
            .flatten()
            .flat_map(|d| std::fs::read_dir(d).into_iter().flatten().flatten())
            .filter_map(|e| e.file_name().to_str()?.strip_suffix(".app").map(str::to_string))
            .collect();
        names.sort();
        names.dedup();
        names.iter().map(sug).collect()
    })
}

/// Ids accepted by [`builtin`] (besides `files:<prefix>` and `kube:names:<type>`).
pub const BUILTIN_IDS: &[(&str, &str)] = &[
    ("git:branches", "local and remote branches, recent first"),
    ("git:local-branches", "local branches"),
    ("git:remotes", "remotes"),
    ("git:tags", "tags"),
    ("git:commits", "the last 100 commits"),
    ("git:stashes", "stashes"),
    ("git:unstaged", "modified and untracked files"),
    ("git:add", "modified and untracked files"),
    ("git:staged", "staged files"),
    ("git:modified", "modified tracked files"),
    ("git:diff-paths", "tracked files changed in the worktree or index, as requested by git diff"),
    ("docker:containers", "all containers"),
    ("docker:running", "running containers"),
    ("docker:images", "local images"),
    ("docker:networks", "networks"),
    ("docker:volumes", "volumes"),
    ("docker:contexts", "contexts"),
    ("docker:compose-services", "compose services"),
    ("npm:scripts", "package.json scripts"),
    ("npm:deps", "package.json dependencies"),
    ("cargo:packages", "workspace packages"),
    ("cargo:features", "features of the nearest Cargo.toml"),
    ("cargo:deps", "dependencies of the nearest Cargo.toml"),
    ("cargo:bin", "binary targets"),
    ("cargo:example", "examples"),
    ("cargo:test", "integration tests"),
    ("cargo:bench", "benchmarks"),
    ("cargo:installed", "installed binaries (cargo install --list)"),
    ("rustup:toolchains", "installed toolchains"),
    ("rustup:targets", "all targets"),
    ("rustup:targets-installed", "installed targets"),
    ("rustup:components", "all components"),
    ("rustup:components-installed", "installed components"),
    ("asdf:plugins", "installed plugins"),
    ("asdf:plugins-all", "plugins in the asdf-plugins repository"),
    ("asdf:installed", "installed versions of the plugin on the line"),
    ("asdf:versions", "every version of the plugin on the line"),
    ("asdf:shims", "commands with a shim"),
    ("ghostty:themes", "Ghostty themes"),
    ("ghostty:fonts", "font families Ghostty finds"),
    ("opencode:models", "models of the configured providers"),
    ("opencode:sessions", "sessions of the current project"),
    ("opencode:agents", "agents"),
    ("dnf:installed", "installed packages (rpm)"),
    ("dnf:available", "packages in the enabled repositories (cached metadata)"),
    ("dnf:repos", "all repositories"),
    ("dnf:repos-enabled", "enabled repositories"),
    ("dnf:repos-disabled", "disabled repositories"),
    ("dnf:history", "transaction history"),
    ("make:targets", "Makefile targets"),
    ("sys:pids", "processes, by PID"),
    ("sys:process-names", "process names"),
    ("sys:users", "local users"),
    ("macos:apps", "apps in /Applications and ~/Applications"),
    ("systemd:units", "systemd units (--user aware)"),
    ("apt:installed", "installed packages"),
    ("apt:available", "packages in the apt index"),
    ("snap:installed", "installed snaps"),
    ("flatpak:installed", "installed flatpak apps and runtimes"),
    ("flatpak:apps", "installed flatpak apps"),
    ("flatpak:remotes", "flatpak remotes"),
    ("extrepo:available", "repositories in the extrepo index"),
    ("extrepo:enabled", "enabled extrepo repositories"),
    ("extrepo:disabled", "disabled extrepo repositories"),
    ("extrepo:installed", "configured extrepo repositories"),
    ("ssh:hosts", "hosts from ssh config and known_hosts"),
    ("ssh:hosts-colon", "ssh hosts as host:, then the paths on that host (scp, rsync)"),
    ("tmux:sessions", "tmux sessions"),
    ("pip:installed", "installed Python packages"),
    ("php:artisan-commands", "Laravel Artisan commands of the project"),
    ("kube:contexts", "kubeconfig contexts"),
    ("kube:namespaces", "namespaces"),
    ("kube:pods", "pods"),
    ("zoxide:dirs", "frecent directories (zoxide or ~/.z)"),
    ("online:npm", "npm registry search; versions after name@"),
    ("online:crates", "crates.io search; versions after name@"),
    ("online:dockerhub", "Docker Hub search; tags after image:"),
    ("online:pypi", "PyPI versions after name=="),
    ("online:pypi-top", "the 15,000 most downloaded PyPI packages"),
    ("online:snap", "Snap Store search"),
    ("online:flathub", "Flathub search (local appstream when offline)"),
];

/// Native generators referenced by id from spec files (`{"builtin": "git:branches"}`).
pub fn builtin(id: &str) -> Option<Generator> {
    if let Some(prefix) = id.strip_prefix("files:") {
        return Some(prefixed_files(prefix.to_string()));
    }
    if let Some(ty) = id.strip_prefix("kube:names:") {
        return Some(kube_names((!ty.is_empty()).then_some(ty)));
    }
    Some(match id {
        "git:branches" => git_branches(),
        "git:local-branches" => git_local_branches(),
        "git:remotes" => git_remotes(),
        "git:tags" => git_tags(),
        "git:commits" => git_commits(),
        "git:stashes" => git_stashes(),
        "git:add" => git_worktree(id),
        "git:unstaged" => git_changed(Changes::Unstaged),
        "git:staged" => git_changed(Changes::Staged),
        "git:modified" => git_changed(Changes::Modified),
        "git:diff-paths" => git_changed(Changes::Diff),
        "docker:containers" => docker_containers(true),
        "docker:running" => docker_containers(false),
        "docker:images" => docker_images(),
        "docker:networks" => docker_list("docker:networks", "network"),
        "docker:volumes" => docker_list("docker:volumes", "volume"),
        "docker:compose-services" => compose_services(),
        "npm:scripts" => npm_scripts(),
        "npm:deps" => npm_deps(),
        "make:targets" => make_targets(),
        "sys:pids" => processes(),
        "sys:process-names" => process_names(),
        "systemd:units" => systemd_units(),
        "apt:installed" => apt_installed(),
        "apt:available" => apt_available(),
        "ssh:hosts" => ssh_hosts(),
        "tmux:sessions" => tmux_sessions(),
        "pip:installed" => pip_installed(),
        "php:artisan-commands" => artisan_commands(),
        "rustup:toolchains" => rustup_toolchains(),
        "kube:contexts" => kube_contexts(),
        "kube:namespaces" => kube_namespaces(),
        "kube:pods" => kube_names(Some("pods")),
        "docker:contexts" => docker_contexts(),
        "cargo:deps" => cargo_deps(),
        "cargo:bin" => cargo_targets("bin"),
        "cargo:example" => cargo_targets("example"),
        "cargo:test" => cargo_targets("test"),
        "cargo:bench" => cargo_targets("bench"),
        "rustup:targets" => rustup_list("rustup:targets", "target", false),
        "rustup:targets-installed" => rustup_list("rustup:targets-installed", "target", true),
        "rustup:components" => rustup_list("rustup:components", "component", false),
        "rustup:components-installed" => rustup_list("rustup:components-installed", "component", true),
        "asdf:plugins" => asdf_plugins(),
        "asdf:plugins-all" => asdf_plugins_all(),
        "asdf:installed" => asdf_installed(),
        "asdf:versions" => asdf_versions(),
        "asdf:shims" => asdf_shims(),
        "ghostty:themes" => ghostty_themes(),
        "ghostty:fonts" => ghostty_fonts(),
        "opencode:models" => opencode_models(),
        "opencode:sessions" => opencode_sessions(),
        "opencode:agents" => opencode_agents(),
        "dnf:installed" => dnf_installed(),
        "dnf:available" => dnf_available(),
        "dnf:repos" => dnf_repos("dnf:repos", "--all"),
        "dnf:repos-enabled" => dnf_repos("dnf:repos-enabled", "--enabled"),
        "dnf:repos-disabled" => dnf_repos("dnf:repos-disabled", "--disabled"),
        "dnf:history" => dnf_history(),
        "ssh:hosts-colon" => ssh_hosts_colon(),
        "sys:users" => sys_users(),
        "macos:apps" => macos_apps(),
        "snap:installed" => snaps_installed(),
        "flatpak:installed" => flatpak_installed(false),
        "flatpak:apps" => flatpak_installed(true),
        "flatpak:remotes" => flatpak_remotes(),
        "extrepo:available" => extrepo_available(),
        "extrepo:enabled" => extrepo_installed(Some(true)),
        "extrepo:disabled" => extrepo_installed(Some(false)),
        "extrepo:installed" => extrepo_installed(None),
        "online:npm" => npm_registry(),
        "online:crates" => crates_io(),
        "online:dockerhub" => docker_hub(),
        "online:pypi" => pypi_versions(),
        "online:pypi-top" => pypi_top(),
        "online:snap" => snap_store(),
        "online:flathub" => flathub(),
        "cargo:packages" => cargo_packages(),
        "cargo:installed" => cargo_installed(),
        "cargo:features" => cargo_features(),
        "zoxide:dirs" => zoxide_dirs(),
        _ => return None,
    })
}

fn home_abbrev(p: &str) -> String {
    match dirs::home_dir().map(|h| h.to_string_lossy().into_owned()) {
        Some(h) if p == h => "~".into(),
        Some(h) => p.strip_prefix(&format!("{h}/")).map_or_else(|| p.to_string(), |r| format!("~/{r}")),
        None => p.to_string(),
    }
}

/// Directories from zoxide (or rupa/z's `~/.z`), matched on every keyword typed.
pub fn zoxide_dirs() -> Generator {
    gen_fn("zoxide:dirs", |cx| {
        let words: Vec<&str> =
            cx.tokens[1..].iter().map(String::as_str).filter(|t| !t.is_empty() && !t.starts_with('-')).collect();
        let mut argv = vec!["zoxide", "query", "--list", "--"];
        argv.extend(&words);
        // zoxide lists every folder it knows (it checks each still exists): only the top is shown.
        let mut paths = cx.first_lines(&argv, 40);
        if paths.is_empty() && cx.run(&["zoxide", "--version"]).is_none() {
            // rupa/z: `path|rank|time` lines.
            let data = std::env::var("_Z_DATA")
                .map(PathBuf::from)
                .unwrap_or_else(|_| dirs::home_dir().unwrap_or_default().join(".z"));
            let mut entries: Vec<(f64, String)> = std::fs::read_to_string(data)
                .unwrap_or_default()
                .lines()
                .filter_map(|l| {
                    let mut p = l.split('|');
                    let path = p.next()?.to_string();
                    let rank = p.next()?.parse().ok()?;
                    let lower = path.to_lowercase();
                    words.iter().all(|w| lower.contains(&w.to_lowercase())).then_some((rank, path))
                })
                .collect();
            entries.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
            paths = entries.into_iter().map(|e| e.1).collect();
        }
        paths.iter().take(40).map(|p| sug(home_abbrev(p)).desc("frecent directory")).collect()
    })
    .trigger(Trigger::Change)
    .unfiltered()
    .ttl(10_000)
}

// ---------------------------------------------------------------- online registries
// Ids start with `online:` so `behavior.online = false` turns them off.

fn urlencode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

fn http_json(cx: &GenCtx, url: &str, accept: Option<&str>) -> Option<serde_json::Value> {
    let mut argv = vec!["curl", "-fsSL", "--proto", "=https", "--proto-redir", "=https", "--max-time", "4"];
    argv.extend(["-A", "lig (https://github.com/lig autocomplete)"]);
    let header;
    if let Some(a) = accept {
        header = format!("Accept: {a}");
        argv.extend(["-H", header.as_str()]);
    }
    argv.push(url);
    serde_json::from_str(&cx.run(&argv)?).ok()
}

/// Split `name@version` (`@scope/name@1.2` keeps its leading `@`).
fn split_at_version(token: &str) -> Option<(&str, &str)> {
    let start = usize::from(token.starts_with('@'));
    token[start..].find('@').map(|i| (&token[..start + i], &token[start + i + 1..]))
}

/// Newest first, stable releases before pre-releases (`1.2.0` > `1.2.0-rc.1`).
fn sort_versions(list: &mut [(String, String)]) {
    fn key(v: &str) -> (bool, Vec<u64>) {
        let pre = v.contains(|c: char| c.is_ascii_alphabetic());
        let nums =
            v.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).filter_map(|p| p.parse().ok()).collect();
        (pre, nums)
    }
    list.sort_by(|a, b| {
        let (ka, kb) = (key(&a.0), key(&b.0));
        ka.0.cmp(&kb.0).then(kb.1.cmp(&ka.1))
    });
}

/// Exact name, then names starting with the query, then the rest; stable otherwise.
fn rank_by_prefix(q: &str, mut v: Vec<SuggestionDef>) -> Vec<SuggestionDef> {
    let q = q.to_lowercase();
    v.sort_by_key(|s| {
        let n = s.meta.names[0].to_lowercase();
        if n == q {
            0
        } else if n.starts_with(&q) {
            1
        } else {
            2
        }
    });
    v
}

fn version_suggestions(
    name: &str,
    sep: &str,
    typed: &str,
    versions: impl IntoIterator<Item = (String, String)>,
) -> Vec<SuggestionDef> {
    versions
        .into_iter()
        .filter(|(v, _)| v.starts_with(typed))
        .take(100)
        .map(|(v, d)| {
            let mut s = sug(format!("{name}{sep}{v}")).desc(d).icon(Icon::Version);
            s.meta.display_name = Some(v);
            s
        })
        .collect()
}

/// npm registry: package search, or versions/dist-tags after `name@`.
pub fn npm_registry() -> Generator {
    gen_fn("online:npm", |cx| {
        let q = cx.current();
        if q.is_empty() {
            return vec![];
        }
        if let Some((name, typed)) = split_at_version(q) {
            let url = format!("https://registry.npmjs.org/{}", name.replace('/', "%2F"));
            let Some(v) = http_json(cx, &url, Some("application/vnd.npm.install-v1+json")) else { return vec![] };
            let mut list: Vec<(String, String)> = v["dist-tags"]
                .as_object()
                .map(|o| {
                    o.iter().map(|(t, ver)| (t.clone(), format!("tag for {}", ver.as_str().unwrap_or("")))).collect()
                })
                .unwrap_or_default();
            let mut versions: Vec<(String, String)> = v["versions"]
                .as_object()
                .map(|o| o.keys().map(|k| (k.clone(), String::new())).collect())
                .unwrap_or_default();
            sort_versions(&mut versions);
            list.extend(versions);
            return version_suggestions(name, "@", typed, list);
        }
        // npms.io ranks prefixes by popularity but its versions are stale: names only.
        let url = format!("https://api.npms.io/v2/search/suggestions?q={}&size=25", urlencode(q));
        if let Some(serde_json::Value::Array(list)) = http_json(cx, &url, None)
            && !list.is_empty()
        {
            let v = list.iter().filter_map(|o| {
                let p = &o["package"];
                Some(sug(p["name"].as_str()?).desc(p["description"].as_str().unwrap_or("")))
            });
            return rank_by_prefix(q, v.collect());
        }
        // Fallback: the registry's own search (matches whole words only).
        let url = format!("https://registry.npmjs.org/-/v1/search?text={}&size=25", urlencode(q));
        let Some(v) = http_json(cx, &url, None) else { return vec![] };
        let list = v["objects"].as_array().into_iter().flatten().filter_map(|o| {
            let p = &o["package"];
            let desc = format!("{} · {}", p["version"].as_str().unwrap_or(""), p["description"].as_str().unwrap_or(""));
            Some(sug(p["name"].as_str()?).desc(desc))
        });
        rank_by_prefix(q, list.collect())
    })
    .trigger(Trigger::Change)
    .unfiltered()
    .ttl(30 * 60_000)
}

/// crates.io: crate search, or versions after `name@`.
pub fn crates_io() -> Generator {
    gen_fn("online:crates", |cx| {
        let q = cx.current();
        if q.is_empty() {
            return vec![];
        }
        if let Some((name, typed)) = q.split_once('@') {
            let url = format!("https://crates.io/api/v1/crates/{}/versions", urlencode(name));
            let Some(v) = http_json(cx, &url, None) else { return vec![] };
            let mut list: Vec<(String, String)> = v["versions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|x| x["yanked"] != true)
                .filter_map(|x| {
                    Some((
                        x["num"].as_str()?.to_string(),
                        x["created_at"].as_str().unwrap_or("").chars().take(10).collect(),
                    ))
                })
                .collect();
            sort_versions(&mut list);
            return version_suggestions(name, "@", typed, list);
        }
        // Relevance finds the exact name, downloads the popular ones (`ser` → serde).
        let mut out: Vec<(u64, SuggestionDef)> = vec![];
        for sort in ["relevance", "downloads"] {
            let url = format!("https://crates.io/api/v1/crates?q={}&per_page=25&sort={sort}", urlencode(q));
            let Some(v) = http_json(cx, &url, None) else { continue };
            for c in v["crates"].as_array().into_iter().flatten() {
                let Some(name) = c["name"].as_str() else { continue };
                if out.iter().any(|(_, s)| s.meta.names[0] == name) {
                    continue;
                }
                let ver = c["max_stable_version"].as_str().or(c["max_version"].as_str()).unwrap_or("");
                let s = sug(name).desc(format!("{ver} · {}", c["description"].as_str().unwrap_or("").trim()));
                out.push((c["recent_downloads"].as_u64().or(c["downloads"].as_u64()).unwrap_or(0), s));
            }
        }
        // Most downloaded first, then exact/prefix matches ahead (stable sort).
        out.sort_by_key(|x| std::cmp::Reverse(x.0));
        rank_by_prefix(q, out.into_iter().map(|(_, s)| s).collect())
    })
    .trigger(Trigger::Change)
    .unfiltered()
    .ttl(30 * 60_000)
}

/// Docker Hub: repository search, or tags after `image:`.
pub fn docker_hub() -> Generator {
    gen_fn("online:dockerhub", |cx| {
        let q = cx.current();
        if q.is_empty() {
            return vec![];
        }
        if let Some((image, typed)) = q.split_once(':') {
            let repo = if image.contains('/') { image.to_string() } else { format!("library/{image}") };
            let url = format!(
                "https://hub.docker.com/v2/repositories/{repo}/tags?page_size=50&ordering=last_updated&name={}",
                urlencode(typed)
            );
            let Some(v) = http_json(cx, &url, None) else { return vec![] };
            let list = v["results"].as_array().into_iter().flatten().filter_map(|t| {
                Some((
                    t["name"].as_str()?.to_string(),
                    t["last_updated"].as_str().unwrap_or("").chars().take(10).collect(),
                ))
            });
            return version_suggestions(image, ":", typed, list.collect::<Vec<_>>());
        }
        let url = format!("https://hub.docker.com/v2/search/repositories/?query={}&page_size=25", urlencode(q));
        let Some(v) = http_json(cx, &url, None) else { return vec![] };
        let mut repos: Vec<&serde_json::Value> = v["results"].as_array().into_iter().flatten().collect();
        repos.sort_by_key(|r| (r["is_official"] != true, std::cmp::Reverse(r["star_count"].as_u64().unwrap_or(0))));
        let list = repos.into_iter().filter_map(|r| {
            let official = if r["is_official"] == true { "official, " } else { "" };
            let stars = human_count(r["star_count"].as_u64().unwrap_or(0));
            let desc = format!("{official}{stars} stars · {}", r["short_description"].as_str().unwrap_or(""));
            Some(sug(r["repo_name"].as_str()?).desc(desc).priority(40.0))
        });
        rank_by_prefix(q, list.collect())
    })
    .trigger(Trigger::Change)
    .unfiltered()
    .ttl(30 * 60_000)
}

/// Download `url` into `~/.cache/lig/<file>`, reused for `max_age` (indefinitely when offline).
fn cached_download(cx: &GenCtx, url: &str, file: &str, max_age: std::time::Duration) -> Option<String> {
    let path = dirs::cache_dir()?.join("lig").join(file);
    let fresh = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age < max_age);
    if !fresh {
        let tmp = path.with_extension(format!("{}.part", std::process::id()));
        let _ = std::fs::create_dir_all(path.parent()?);
        let tmp_s = tmp.to_string_lossy().into_owned();
        let https = ["--proto", "=https", "--proto-redir", "=https"];
        if cx.run(&[&["curl", "-fsSL", "--max-time", "8"][..], &https, &["-o", &tmp_s, url]].concat()).is_some() {
            let _ = std::fs::rename(&tmp, &path);
        } else {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    std::fs::read_to_string(path).ok()
}

fn human_count(n: u64) -> String {
    match n {
        1_000_000_000.. => format!("{:.1}B", n as f64 / 1e9),
        1_000_000.. => format!("{:.1}M", n as f64 / 1e6),
        1_000.. => format!("{:.0}K", n as f64 / 1e3),
        _ => n.to_string(),
    }
}

/// The 15,000 most downloaded PyPI packages, since PyPI itself can't be searched.
pub fn pypi_top() -> Generator {
    gen_fn("online:pypi-top", |cx| {
        if cx.current().contains("==") {
            return vec![];
        }
        let url = "https://hugovk.github.io/top-pypi-packages/top-pypi-packages.min.json";
        let Some(text) = cached_download(cx, url, "top-pypi-packages.json", std::time::Duration::from_secs(7 * 86400))
        else {
            return vec![];
        };
        let v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        v["rows"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|r| {
                let downloads = r["download_count"].as_u64().unwrap_or(0);
                Some(
                    sug(r["project"].as_str()?)
                        .desc(format!("{} downloads/month", human_count(downloads)))
                        .priority(51.0),
                )
            })
            .collect()
    })
    .ttl(24 * 3_600_000)
}

/// PyPI versions after `name==`.
pub fn pypi_versions() -> Generator {
    gen_fn("online:pypi", |cx| {
        let Some((name, typed)) = cx.current().split_once("==") else { return vec![] };
        let url = format!("https://pypi.org/pypi/{}/json", urlencode(name));
        let Some(v) = http_json(cx, &url, None) else { return vec![] };
        let mut list: Vec<(String, String)> = v["releases"]
            .as_object()
            .map(|o| {
                o.iter()
                    .filter(|(_, files)| files.as_array().is_some_and(|f| !f.is_empty()))
                    .map(|(ver, files)| {
                        (ver.clone(), files[0]["upload_time"].as_str().unwrap_or("").chars().take(10).collect())
                    })
                    .collect()
            })
            .unwrap_or_default();
        sort_versions(&mut list);
        version_suggestions(name, "==", typed, list)
    })
    .trigger(Trigger::Change)
    .ttl(30 * 60_000)
}

/// Snap Store search (`snap find`).
pub fn snap_store() -> Generator {
    gen_fn("online:snap", |cx| {
        let q = cx.current();
        if q.chars().count() < 2 {
            return vec![];
        }
        cx.lines(&["snap", "find", q])
            .iter()
            .skip(1)
            .filter_map(|l| {
                // Name  Version  Publisher  Notes  Summary
                let cols: Vec<&str> = l.split_whitespace().collect();
                let summary = cols.get(4..).map(|c| c.join(" ")).unwrap_or_default();
                Some(sug(*cols.first()?).desc(format!("{} · {summary}", cols.get(1).unwrap_or(&""))))
            })
            .collect()
    })
    .trigger(Trigger::Change)
    .unfiltered()
    .ttl(30 * 60_000)
}

pub fn snaps_installed() -> Generator {
    gen_fn("snap:installed", |cx| {
        cx.lines(&["snap", "list"])
            .iter()
            .skip(1)
            .filter_map(|l| {
                let c: Vec<&str> = l.split_whitespace().collect();
                Some(sug(*c.first()?).desc(format!("{} · {}", c.get(1).unwrap_or(&""), c.get(3).unwrap_or(&""))))
            })
            .collect()
    })
    .ttl(30_000)
}

// ---------------------------------------------------------------- flatpak

/// Flathub's search API response → suggestions, most installed first, then
/// app ids starting with `q` ahead. `None` if it isn't a search response.
fn flathub_hits(q: &str, json: &str) -> Option<Vec<SuggestionDef>> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let mut hits: Vec<(u64, SuggestionDef)> = v["hits"]
        .as_array()?
        .iter()
        .filter_map(|h| {
            let installs = h["installs_last_month"].as_u64().unwrap_or(0);
            let count =
                if installs > 0 { format!(" · {} installs/month", human_count(installs)) } else { String::new() };
            let (name, summary) = (h["name"].as_str().unwrap_or(""), h["summary"].as_str().unwrap_or("").trim());
            Some((installs, sug(h["app_id"].as_str()?).desc(format!("{name}: {summary}{count}"))))
        })
        .collect();
    hits.sort_by_key(|h| std::cmp::Reverse(h.0));
    Some(rank_by_prefix(q, hits.into_iter().map(|h| h.1).collect()))
}

/// `flatpak search --columns=application,name,description` lines (one per remote) → suggestions.
fn flatpak_search_lines(lines: &[String]) -> Vec<SuggestionDef> {
    let mut seen = std::collections::HashSet::new();
    lines
        .iter()
        .filter_map(|l| {
            let mut c = l.split('\t').map(str::trim);
            let id = c.next()?;
            (id.contains('.') && seen.insert(id.to_string())).then(|| {
                let (name, desc) = (c.next().unwrap_or(""), c.next().unwrap_or(""));
                sug(id).desc(format!("{name}: {desc}"))
            })
        })
        .collect()
}

/// `flatpak list --columns=application,name,version,branch,installation` lines → one
/// suggestion per id (an id installed for both user and system, or in several branches,
/// is listed once). Runtimes without a version show their branch.
fn flatpak_list_lines(lines: &[String]) -> Vec<SuggestionDef> {
    let mut seen = std::collections::HashSet::new();
    lines
        .iter()
        .filter_map(|l| {
            let c: Vec<&str> = l.split('\t').map(str::trim).collect();
            let id = *c.first().filter(|id| !id.is_empty())?;
            if !seen.insert(id) {
                return None;
            }
            let get = |i: usize| c.get(i).copied().unwrap_or("");
            let ver = if get(2).is_empty() { get(3) } else { get(2) };
            Some(sug(id).desc(format!("{} · {ver} · {}", get(1), get(4))))
        })
        .collect()
}

/// `flatpak remotes --columns=name,title` lines → one suggestion per remote name.
fn flatpak_remote_lines(lines: &[String]) -> Vec<SuggestionDef> {
    let mut seen = std::collections::HashSet::new();
    lines
        .iter()
        .filter_map(|l| {
            let (name, title) = l.split_once('\t').unwrap_or((l, ""));
            let name = name.trim();
            (!name.is_empty() && seen.insert(name)).then(|| sug(name).desc(title.trim()).priority(60.0))
        })
        .collect()
}

/// Whether `q` is worth sending to Flathub: 2+ characters, not an option or a path.
fn flathub_query_ok(q: &str) -> bool {
    q.chars().count() >= 2 && !q.starts_with('-') && !q.contains('/')
}

/// Flathub search for `flatpak install`; the local appstream (`flatpak search`) when offline.
pub fn flathub() -> Generator {
    gen_fn("online:flathub", |cx| {
        let q = cx.current();
        if !flathub_query_ok(q) {
            return vec![];
        }
        let body = serde_json::json!({ "query": q, "hits_per_page": 25 }).to_string();
        let online = cx.run(&[
            "curl",
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--max-time",
            "4",
            "-A",
            "lig (https://github.com/lig autocomplete)",
            "-H",
            "Content-Type: application/json",
            "-d",
            &body,
            "https://flathub.org/api/v2/search",
        ]);
        if let Some(hits) = online.and_then(|json| flathub_hits(q, &json)) {
            return hits;
        }
        flatpak_search_lines(&cx.lines(&["flatpak", "search", "--columns=application,name,description", q]))
    })
    .trigger(Trigger::Change)
    .unfiltered()
    .ttl(30 * 60_000)
}

/// Installed refs (`apps_only`: applications, not runtimes), user and system merged.
pub fn flatpak_installed(apps_only: bool) -> Generator {
    let id = if apps_only { "flatpak:apps" } else { "flatpak:installed" };
    gen_fn(id, move |cx| {
        let mut argv = vec!["flatpak", "list", "--columns=application,name,version,branch,installation"];
        if apps_only {
            argv.push("--app");
        }
        flatpak_list_lines(&cx.lines(&argv))
    })
    .ttl(30_000)
}

/// Configured remotes, user and system merged.
pub fn flatpak_remotes() -> Generator {
    gen_fn("flatpak:remotes", |cx| flatpak_remote_lines(&cx.lines(&["flatpak", "remotes", "--columns=name,title"])))
        .ttl(60_000)
}

#[cfg(test)]
mod flatpak_tests {
    use super::*;

    fn lines(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn names(v: &[SuggestionDef]) -> Vec<&str> {
        v.iter().map(|s| s.meta.names[0].as_str()).collect()
    }

    fn desc(s: &SuggestionDef) -> &str {
        s.meta.description.as_deref().unwrap_or("")
    }

    #[test]
    fn flathub_hits_sorted_by_installs_then_prefix() {
        let json = r#"{"hits": [
            {"app_id": "one.ablaze.floorp", "name": "Floorp", "summary": "Browser ", "installs_last_month": 8000},
            {"app_id": "org.mozilla.firefox", "name": "Firefox", "summary": "Web Browser", "installs_last_month": 205528},
            {"name": "No id, skipped"},
            {"app_id": "org.mozilla.vpn", "name": "Mozilla VPN", "summary": "VPN"}
        ]}"#;
        let v = flathub_hits("firef", json).unwrap();
        assert_eq!(names(&v), ["org.mozilla.firefox", "one.ablaze.floorp", "org.mozilla.vpn"]);
        assert_eq!(desc(&v[0]), "Firefox: Web Browser · 206K installs/month");
        assert_eq!(desc(&v[1]), "Floorp: Browser · 8K installs/month");
        assert_eq!(desc(&v[2]), "Mozilla VPN: VPN");

        // A typed app id prefix outranks install counts.
        let v = flathub_hits("org.mozilla.v", json).unwrap();
        assert_eq!(names(&v)[0], "org.mozilla.vpn");
    }

    #[test]
    fn flathub_hits_rejects_non_search_responses() {
        assert!(flathub_hits("x", "not json").is_none());
        assert!(flathub_hits("x", r#"{"detail": "error"}"#).is_none());
        assert_eq!(flathub_hits("x", r#"{"hits": []}"#).map(|v| v.len()), Some(0));
    }

    #[test]
    fn flathub_query_threshold() {
        assert!(!flathub_query_ok(""));
        assert!(!flathub_query_ok("f"));
        assert!(!flathub_query_ok("--user"));
        assert!(!flathub_query_ok("./app.flatpakref"));
        assert!(flathub_query_ok("fi"));
        assert!(flathub_query_ok("org.gnome.Calc"));
    }

    #[test]
    fn local_search_fallback_dedups_across_remotes() {
        let v = flatpak_search_lines(&lines(&[
            "org.mozilla.firefox\tFirefox\tFast, Private & Safe Web Browser",
            "org.mozilla.firefox\tFirefox\tFast, Private & Safe Web Browser",
            "dev.qwery.AddWater\tAdd Water\tKeep Firefox in fashion",
            "No matches found",
        ]));
        assert_eq!(names(&v), ["org.mozilla.firefox", "dev.qwery.AddWater"]);
        assert_eq!(desc(&v[1]), "Add Water: Keep Firefox in fashion");
    }

    #[test]
    fn installed_list_dedups_and_falls_back_to_branch() {
        let v = flatpak_list_lines(&lines(&[
            "com.spotify.Client\tSpotify\t1.2.95\tstable\tuser",
            "com.spotify.Client\tSpotify\t1.2.95\tstable\tsystem",
            "org.freedesktop.Platform.GL.default\tMesa\t\t25.08\tuser",
            "org.freedesktop.Platform.GL.default\tMesa\t\t24.08\tuser",
        ]));
        assert_eq!(names(&v), ["com.spotify.Client", "org.freedesktop.Platform.GL.default"]);
        assert_eq!(desc(&v[0]), "Spotify · 1.2.95 · user");
        assert_eq!(desc(&v[1]), "Mesa · 25.08 · user");
    }

    #[test]
    fn remotes_dedup_user_and_system() {
        let v = flatpak_remote_lines(&lines(&[
            "flathub\tFlatpak Official Flathub",
            "flathub-beta\tFlathub beta",
            "flathub\tFlatpak Official Flathub",
            "local",
        ]));
        assert_eq!(names(&v), ["flathub", "flathub-beta", "local"]);
        assert_eq!(desc(&v[0]), "Flatpak Official Flathub");
        assert_eq!(v[2].meta.description, None);
    }

    /// The spec wires each argument to the right generator.
    #[test]
    fn spec_uses_flatpak_generators() {
        let spec = crate::specs::builtin("flatpak").unwrap();
        let gens = |sub: &str| -> Vec<String> {
            spec.find_subcommand(sub).unwrap().args[0].generators.iter().map(|g| g.id.clone()).collect()
        };
        assert_eq!(gens("install"), ["flatpak:remotes", "online:flathub"]);
        assert_eq!(gens("uninstall"), ["flatpak:installed"]);
        assert_eq!(gens("run"), ["flatpak:apps"]);
        assert_eq!(gens("remote-delete"), ["flatpak:remotes"]);
    }
}

#[cfg(test)]
mod online_tests {
    use super::*;

    #[test]
    fn helpers() {
        assert_eq!(urlencode("@types/no de"), "%40types%2Fno%20de");
        assert_eq!(split_at_version("react@18"), Some(("react", "18")));
        assert_eq!(split_at_version("@types/node@2"), Some(("@types/node", "2")));
        assert_eq!(split_at_version("@types/node"), None);
        let v = version_suggestions(
            "react",
            "@",
            "18",
            vec![("18.2.0".into(), String::new()), ("17.0.0".into(), String::new())],
        );
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].meta.names[0], "react@18.2.0");
        assert_eq!(v[0].meta.display_name.as_deref(), Some("18.2.0"));
        let mut l: Vec<(String, String)> =
            ["1.9.0", "1.10.0-rc.1", "1.10.0", "0.9.9"].iter().map(|v| (v.to_string(), String::new())).collect();
        sort_versions(&mut l);
        assert_eq!(l.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["1.10.0", "1.9.0", "0.9.9", "1.10.0-rc.1"]);
    }
}

// ---------------------------------------------------------------- extrepo

/// A command's stdout, cached in `~/.cache/lig/<file>` for `max_age` (stale copy on failure).
fn cached_output(cx: &GenCtx, argv: &[&str], file: &str, max_age: std::time::Duration) -> Option<String> {
    let path = dirs::cache_dir()?.join("lig").join(file);
    let age = std::fs::metadata(&path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok());
    if age.is_none_or(|a| a >= max_age)
        && let Some(out) = cx.run(argv).filter(|o| !o.trim().is_empty())
    {
        let _ = std::fs::create_dir_all(path.parent()?);
        let _ = crate::write_whole(&path, &out);
        return Some(out);
    }
    std::fs::read_to_string(path).ok()
}

/// `(name, description, policy)` for every repository `extrepo search` knows.
fn extrepo_index(cx: &GenCtx) -> Vec<(String, String, String)> {
    let Some(out) =
        cached_output(cx, &["extrepo", "search"], "extrepo-search.txt", std::time::Duration::from_secs(86400))
    else {
        return vec![];
    };
    let mut repos = vec![];
    let mut lines = out.lines().peekable();
    while let Some(line) = lines.next() {
        let Some(name) = line.strip_prefix("Found ").and_then(|n| n.strip_suffix(':')) else { continue };
        let (mut desc, mut policy) = (String::new(), String::new());
        while let Some(l) = lines.peek() {
            if l.starts_with("Found ") {
                break;
            }
            let l = lines.next().unwrap();
            if let Some(d) = l.strip_prefix("description:") {
                desc = d.trim().to_string();
                if desc == "|" || desc == ">" || desc.is_empty() {
                    // YAML block: the next indented line.
                    desc = lines.peek().map(|n| n.trim().to_string()).unwrap_or_default();
                }
            } else if let Some(p) = l.strip_prefix("policy:") {
                policy = p.trim().to_string();
            }
        }
        repos.push((name.to_string(), desc, policy));
    }
    repos
}

/// Repositories set up on this machine: name → enabled.
fn extrepo_local() -> Vec<(String, bool)> {
    let mut v: Vec<(String, bool)> = std::fs::read_dir("/etc/apt/sources.list.d")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            let name = file.strip_prefix("extrepo_")?.strip_suffix(".sources")?.to_string();
            let text = std::fs::read_to_string(e.path()).unwrap_or_default();
            let disabled = text.lines().any(|l| l.trim().eq_ignore_ascii_case("enabled: no"));
            Some((name, !disabled))
        })
        .collect();
    v.sort();
    v
}

/// All repositories in the extrepo index; disabled local ones first.
pub fn extrepo_available() -> Generator {
    gen_fn("extrepo:available", |cx| {
        let local = extrepo_local();
        let mut out: Vec<SuggestionDef> = extrepo_index(cx)
            .into_iter()
            .map(|(name, desc, policy)| {
                let state = local.iter().find(|(n, _)| *n == name).map(|(_, enabled)| *enabled);
                let (prio, tag) = match state {
                    Some(false) => (60.0, "disabled · "),
                    Some(true) => (40.0, "enabled · "),
                    None => (50.0, ""),
                };
                let policy = if policy.is_empty() || policy == "main" { String::new() } else { format!("[{policy}] ") };
                sug(name).desc(format!("{tag}{policy}{desc}")).priority(prio)
            })
            .collect();
        // Local ones the index no longer has.
        for (name, enabled) in local {
            if !out.iter().any(|s| s.meta.names[0] == name) {
                out.push(sug(name).desc(if enabled { "enabled" } else { "disabled" }).priority(55.0));
            }
        }
        out.sort_by(|a, b| a.meta.names[0].cmp(&b.meta.names[0]));
        out
    })
    .ttl(3_600_000)
}

/// Repositories configured here: `Some(true)` enabled only, `Some(false)` disabled only.
pub fn extrepo_installed(which: Option<bool>) -> Generator {
    let id = match which {
        Some(true) => "extrepo:enabled",
        Some(false) => "extrepo:disabled",
        None => "extrepo:installed",
    };
    gen_fn(id, move |_| {
        extrepo_local()
            .into_iter()
            .filter(|(_, enabled)| which.is_none_or(|w| w == *enabled))
            .map(|(name, enabled)| sug(name).desc(if enabled { "enabled" } else { "disabled" }))
            .collect()
    })
}
