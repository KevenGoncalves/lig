//! The completion engine: walks a command line through its spec and
//! produces ranked suggestions.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::config::Behavior;
use crate::exec::{self, Cmd};
use crate::help::{HelpLoader, Lookup};
use crate::parser::{self, CommandLine, Token};
use crate::remote::{self, Remote};
use crate::spec::{
    self, Arg, GenCtx, GenSource, Generator, GitChange, GitStatus, LoadSpec, Opt, Subcommand, SuggestionDef, Template,
    Trigger,
};
pub use crate::spec::{Icon, Kind};
use crate::specs;
use crate::store::Store;

/// The separator lig puts after folder names.
const SEP: char = std::path::MAIN_SEPARATOR;

/// A path separator: `/`, and on Windows `\\` too.
pub fn is_sep(c: char) -> bool {
    c == '/' || (cfg!(windows) && c == '\\')
}

/// The name a command is typed as, if `path` is a program: on Windows, one whose extension
/// is in `PATHEXT` (shown without it); elsewhere an executable file.
pub fn command_name(path: &std::path::Path) -> Option<String> {
    let m = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    let name = path.file_name()?.to_string_lossy().into_owned();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        (m.permissions().mode() & 0o111 != 0).then_some(name)
    }
    #[cfg(windows)]
    {
        let _ = m;
        let ext = path.extension()?.to_string_lossy().to_lowercase();
        let exts = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into()).to_lowercase();
        // Lowercase, as Windows commands are typed (System32 has `PING.EXE`).
        exts.split(';')
            .any(|e| e.trim_start_matches('.') == ext)
            .then(|| name[..name.len() - ext.len() - 1].to_lowercase())
    }
}

/// `PATH`'s folders: separated by `;` on Windows, `:` elsewhere.
pub fn path_dirs(path: &str) -> impl Iterator<Item = &str> {
    path.split(if cfg!(windows) { ';' } else { ':' }).filter(|d| !d.is_empty())
}

#[derive(Debug, Clone)]
pub struct Suggestion {
    pub label: String,
    pub description: String,
    pub kind: Kind,
    /// A more specific icon than the kind's, if known.
    pub icon: Option<Icon>,
    pub git_status: Option<GitStatus>,
    /// Text to insert after deleting `delete` characters left of the cursor.
    pub insert: String,
    pub delete: usize,
    /// Move the cursor this many characters back after inserting.
    pub back: usize,
    /// The text the suggestion was matched against (for highlighting).
    pub query: String,
}

#[derive(Debug, Default)]
pub struct Completion {
    pub items: Vec<Suggestion>,
    /// Some generators were skipped and still need to run.
    pub incomplete: bool,
    /// What is still being fetched, for a "loading" message.
    pub loading: Option<String>,
    /// The command the suggestions are for, aliases expanded (`gco ` → `git`); empty while
    /// completing a command name.
    pub command: String,
    /// Ask the shell (zsh, bash) what its Tab would offer for this line (`behavior.completers`);
    /// the answer comes back in `ShellEnv::shell_answers`.
    pub ask_shell: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ShellEnv {
    pub cwd: PathBuf,
    /// Changes at each prompt so worktree suggestions refresh after staging or resetting.
    pub prompt_stamp: Option<Instant>,
    pub path: Option<String>,
    pub aliases: Arc<HashMap<String, String>>,
    pub functions: Arc<Vec<String>>,
    pub builtins: Arc<Vec<String>>,
    /// Exported variables: (name, value).
    pub vars: Arc<Vec<(String, String)>>,
    /// The shell is on this host (`lig ssh`): files and commands are there.
    pub remote: Option<Arc<Remote>>,
    /// The shell's own commands, which come before built-in specs of the same names (nu's `ls`).
    pub shell_specs: Option<crate::nushell::ShellSpecs>,
    /// The shell lig runs, for its own completions (`behavior.completers`).
    pub shell: Option<PathBuf>,
    /// The live shell's recent answers (zsh, bash), oldest first, each with when it came.
    pub shell_answers: Arc<Vec<(Instant, ShellAnswer)>>,
}

/// What the shell's Tab offered for a line (left of the cursor): (name, description).
pub type ShellAnswer = Arc<(String, Vec<(String, String)>)>;

/// A candidate before filtering and ranking (see [`Engine::finish`]).
struct Cand {
    /// Every name it can be typed as (`-v`, `--verbose`); matched against `query`.
    names: Vec<String>,
    label: String,
    description: Option<String>,
    /// Inserted instead of the name, if set (may contain `{cursor}`).
    insert_value: Option<String>,
    priority: f64,
    /// Only shown when typed exactly.
    hidden: bool,
    kind: Kind,
    icon: Option<Icon>,
    git_status: Option<GitStatus>,
    query: String,
    /// Characters left of the cursor that accepting it replaces.
    delete: usize,
    /// Typed after the name: `" "`, an option's `=`, or nothing.
    suffix: String,
    /// Already matched by the generator itself; keep as is.
    unfiltered: bool,
    /// Ranked after the files and folders listed for the same argument: zoxide's frecent
    /// directories, as `z` itself goes to a folder under the current one first.
    after_paths: bool,
}

/// The state of one completion request.
struct Cx<'a> {
    /// The line as typed (left of the cursor).
    line: &'a str,
    cl: &'a CommandLine,
    /// The word being completed: `cl.current`, or the value part of `--opt=value`.
    word: Token,
    env: &'a ShellEnv,
    /// Token values, the one under the cursor last (what generators see).
    tokens: Vec<String>,
    cands: Vec<Cand>,
    /// Generators and `--help` may run (second pass); otherwise only caches are used.
    run_generators: bool,
    incomplete: bool,
    loading: Option<String>,
    /// The popup was asked for (Ctrl+Space).
    manual: bool,
    /// Offer `.` with paths: for option values and subcommand arguments
    /// (`cargo install --path .`), not a command's own argument (`cd .`).
    offer_dot: bool,
    /// The command whose arguments are being completed (`nvim` in `sudo nvim `).
    command: String,
    /// Completing `git add` or `git stage`, whose older specs list files with `git:unstaged`.
    git_add: bool,
    /// `behavior.git_status_badges`: `git add` lists files with what is left to stage.
    git_badges: bool,
    /// The argument has no generated values, so `.`, Enter and Back don't crowd them out.
    only_paths: bool,
    /// The shell needs asking (see [`Completion::ask_shell`]).
    ask_shell: Option<String>,
}

impl Cx<'_> {
    fn git_status_generator(&self, g: &Generator) -> bool {
        self.git_badges && (g.id == "git:add" || (g.id == "git:unstaged" && self.git_add))
    }

    /// Something needs to run before the suggestions are complete.
    fn wait(&mut self, what: String) {
        self.incomplete = true;
        self.loading.get_or_insert(what);
    }

    fn default_query(&self) -> (String, usize) {
        (self.word.value.clone(), self.word.raw.chars().count())
    }

    /// Add a candidate matched against `query`; accepting it replaces the last `delete` characters.
    fn push(&mut self, meta: &spec::Meta, kind: Kind, suffix: &str, query: &str, delete: usize) -> &mut Cand {
        let mut c = cand(meta, kind, suffix);
        c.query = query.to_string();
        c.delete = delete;
        self.cands.push(c);
        self.cands.last_mut().expect("just pushed")
    }

    fn push_def(&mut self, d: &SuggestionDef, fallback: Kind, query: &str, delete: usize) -> &mut Cand {
        let candidate = self.push(&d.meta, d.kind.unwrap_or(fallback), " ", query, delete);
        candidate.git_status = d.git_status;
        candidate
    }
}

fn cand(m: &spec::Meta, kind: Kind, suffix: &str) -> Cand {
    let label = m.display_name.clone().unwrap_or_else(|| match kind {
        Kind::Option => m.names.join(", "),
        _ => m.names.first().cloned().unwrap_or_default(),
    });
    let names = if m.names.is_empty() { vec![label.clone()] } else { m.names.clone() };
    Cand {
        names,
        label,
        description: m.description.clone(),
        insert_value: m.insert_value.clone(),
        priority: m.priority.unwrap_or(50.0),
        hidden: m.hidden,
        kind,
        icon: m.icon,
        git_status: None,
        query: String::new(),
        delete: 0,
        suffix: suffix.to_string(),
        unfiltered: false,
        after_paths: false,
    }
}

/// `(is_dir, name)` for each entry of a folder.
type Listing = Arc<Vec<(bool, String)>>;

/// A folder on a `lig ssh` host is listed again after this.
const REMOTE_DIR_TTL: Duration = Duration::from_secs(3);
/// Listings on a `lig ssh` host run while you type: give up quickly.
const REMOTE_TIMEOUT: Duration = Duration::from_secs(2);
/// More than this is never useful in a popup.
const MAX_SUGGESTIONS: usize = 500;

#[derive(Clone)]
struct Generated {
    at: Instant,
    prompt_stamp: Option<Instant>,
    defs: Arc<Vec<SuggestionDef>>,
}

pub struct Engine {
    store: Store,
    cfg: Behavior,
    help: HelpLoader,
    /// Loaded specs by command name (`None`: there is none).
    specs: HashMap<String, Option<Arc<Subcommand>>>,
    /// Generator results by generator, context and trigger state.
    gen_cache: HashMap<String, Generated>,
    /// The last results per generator and context, shown while fresh ones load.
    last_results: HashMap<String, Generated>,
    /// Executables on PATH: (when listed, the PATH, names).
    path_cmds: Option<(Instant, String, Arc<BTreeSet<String>>)>,
    spec_cmds: Option<Arc<HashSet<String>>>,
    /// What `behavior.completers` answered, by completer, folder and line.
    external: HashMap<String, (Instant, Answer)>,
    /// The `shell_specs` the caches were filled with.
    shell_specs: Option<crate::nushell::ShellSpecs>,
    /// Commands with a user spec: an alias with one keeps it (`alias ls=eza` and `ls.toml`).
    user_cmds: Option<Arc<HashSet<String>>>,
    /// The descriptions of the user's specs, by command: shown next to those commands' names.
    user_descriptions: Option<Arc<HashMap<String, String>>>,
    /// Folder listings on a `lig ssh` host, by host, cwd and folder.
    remote_dirs: HashMap<String, (Instant, Listing)>,
}

fn exec_vars(env: &ShellEnv) -> Vec<(String, String)> {
    env.path.iter().map(|p| ("PATH".to_string(), p.clone())).collect()
}

/// A completer's suggestions: (name, description, no space after), and whether it wants
/// paths listed (`Some(true)`: folders only).
#[derive(Clone, Default)]
struct Answer {
    items: Vec<(String, String, bool)>,
    paths: Option<bool>,
}

/// A command line to run, and the variables to run it with.
type Run = (Vec<String>, Vec<(String, String)>);

/// How to ask `completer` about the line, if it can answer for this command.
fn completer_command(completer: &str, cx: &Cx<'_>) -> Option<Run> {
    let cl = cx.cl;
    let mut vars = exec_vars(cx.env);
    match completer {
        // fish prints its own completions for a line, as Tab would show them.
        "shell" => {
            let fish = cx.env.shell.as_deref().filter(|s| basename(&s.to_string_lossy()) == "fish")?;
            let line = cl.tokens.iter().chain([&cl.current]).map(|t| t.raw.as_str()).collect::<Vec<_>>().join(" ");
            let fish = fish.to_string_lossy();
            let argv = [fish.as_ref(), "--no-config", "-c", "complete -C $argv[1]", "--", &line];
            Some((argv.map(str::to_string).to_vec(), vars))
        }
        // argc-completions: only for the commands it has a script for (`ARGC_COMPLETIONS_PATH`).
        "argc" => {
            let dirs = cx.env.vars.iter().find(|(k, _)| k == "ARGC_COMPLETIONS_PATH")?.1.clone();
            let command = basename(&cl.tokens.first()?.value).to_string();
            std::env::split_paths(&dirs).find(|d| d.join(format!("{command}.sh")).is_file())?;
            vars.push(("ARGC_COMPLETIONS_PATH".into(), dirs));
            // No script: argc finds `<command>.sh` in ARGC_COMPLETIONS_PATH.
            let mut argv: Vec<String> = ["argc", "--argc-compgen", "generic", ""].map(str::to_string).to_vec();
            argv.extend(cl.tokens.iter().chain([&cl.current]).map(|t| t.value.clone()));
            Some((argv, vars))
        }
        _ => None,
    }
}

/// `complete -C`: `<candidate>\t<description>` lines.
fn fish_answer(out: &str) -> Answer {
    let items = out
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let (name, desc) = l.split_once('\t').unwrap_or((l, ""));
            (name.to_string(), desc.to_string(), false)
        })
        .collect();
    Answer { items, paths: None }
}

/// `argc --argc-compgen generic`: `<value>[\0][\t/color:…][\t<description>]` lines, and
/// `__argc_…=` control lines: `__argc_value=file` (or `dir`) asks for paths, `__argc_prefix=`
/// is typed text the values follow.
fn argc_answer(out: &str) -> Answer {
    let mut answer = Answer::default();
    let mut prefix = String::new();
    let mut items = vec![];
    for line in out.lines().filter(|l| !l.trim().is_empty()) {
        if let Some(value) = line.strip_prefix("__argc_value=") {
            let value = value.to_lowercase();
            answer.paths = match value.split(':').next().unwrap_or("") {
                "dir" | "folder" => Some(true),
                "file" | "path" | "arg" | "any" => Some(false),
                _ => answer.paths,
            };
            continue;
        }
        if let Some(p) = line.strip_prefix("__argc_prefix=") {
            prefix = p.to_string();
            continue;
        }
        if line.starts_with("__argc_") {
            continue;
        }
        let mut fields = line.split('\t');
        let value = fields.next().unwrap_or_default();
        let (value, no_space) = match value.strip_suffix('\0') {
            Some(v) => (v, true),
            None => (value, false),
        };
        let desc = fields.rfind(|f| !f.starts_with("/color:")).unwrap_or_default();
        items.push((value.to_string(), desc.to_string(), no_space));
    }
    answer.items = items.into_iter().map(|(v, d, n)| (format!("{prefix}{v}"), d, n)).collect();
    answer
}

impl Engine {
    pub fn new(store: Store, cfg: Behavior) -> Self {
        let help = HelpLoader::new(Duration::from_millis(cfg.help_timeout_ms), cfg.help_skip.clone());
        Engine {
            store,
            cfg,
            help,
            specs: HashMap::new(),
            gen_cache: HashMap::new(),
            last_results: HashMap::new(),
            path_cmds: None,
            remote_dirs: HashMap::new(),
            spec_cmds: None,
            shell_specs: None,
            external: HashMap::new(),
            user_cmds: None,
            user_descriptions: None,
        }
    }

    /// Complete `line` (the text left of the cursor). Without `run_generators` only
    /// caches are used and `incomplete` tells whether running could add more.
    /// `manual` (Ctrl+Space) completes command names and empty words regardless of config.
    pub fn complete(&mut self, line: &str, env: &ShellEnv, run_generators: bool, manual: bool) -> Completion {
        let mut cl = parser::parse(line);
        let same = |a: &Option<crate::nushell::ShellSpecs>, b: &Option<crate::nushell::ShellSpecs>| match (a, b) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        if !same(&self.shell_specs, &env.shell_specs) {
            self.shell_specs = env.shell_specs.clone();
            self.specs.clear();
            self.spec_cmds = None;
        }
        let with_spec = self.spec_names();
        let user = self.user_names();
        expand_aliases(&mut cl, env, &with_spec, &user);
        let mut cx = Cx {
            line,
            tokens: cl.values(),
            word: cl.current.clone(),
            cl: &cl,
            env,
            cands: vec![],
            run_generators,
            incomplete: false,
            loading: None,
            manual,
            offer_dot: false,
            command: String::new(),
            git_add: false,
            git_badges: self.cfg.git_status_badges,
            only_paths: true,
            ask_shell: None,
        };

        if let Some((name, braced)) = var_prefix(&cl.current) {
            variables(&mut cx, name, braced, &self.cfg.hide_variable_values);
        } else if cl.current.redirect {
            self.files(&mut cx, false);
        } else if cl.tokens.is_empty() {
            let v = &cl.current.value;
            if (self.cfg.complete_commands && !v.is_empty()) || cx.manual {
                if v.contains(is_sep) {
                    self.files(&mut cx, false);
                } else {
                    self.commands(&mut cx);
                }
            }
        } else if self.cfg.show_on_empty_token || manual || !cl.current.raw.is_empty() {
            let cmd = basename(&cl.tokens[0].value).to_string();
            cx.command = cmd.clone();
            // A command with no spec: what the completers say, before its `--help`.
            let external = !self.cfg.disabled_commands.contains(&cmd)
                && !self.cfg.completers.is_empty()
                && !with_spec.contains(&cmd)
                && !self.specs.get(&cmd).is_some_and(Option::is_some)
                && self.external(&mut cx);
            if !external
                && !self.cfg.disabled_commands.contains(&cmd)
                && let Some(root) = self.spec(&cmd, &mut cx)
            {
                let root = self.resolve(&root, &mut cx);
                self.walk(root, &mut cx);
            }
        }
        let (incomplete, loading, command) = (cx.incomplete, cx.loading.take(), cx.command.clone());
        let ask_shell = cx.ask_shell.take();
        Completion { items: self.finish(cx), incomplete, loading, command, ask_shell }
    }

    /// The first of `behavior.completers` with suggestions for the line; `false` if none had
    /// any (or none applies), so the command's `--help` is read instead.
    fn external(&mut self, cx: &mut Cx<'_>) -> bool {
        let cl = cx.cl;
        let line: String = cl.tokens.iter().chain([&cl.current]).map(|t| t.raw.as_str()).collect::<Vec<_>>().join(" ");
        for completer in self.cfg.completers.clone() {
            // zsh and bash answer through the session, from the live shell.
            let live = cx.env.shell.as_deref().map(|s| basename(&s.to_string_lossy()).to_string());
            if let Some(shell) = live.filter(|s| completer == "shell" && matches!(s.as_str(), "zsh" | "bash")) {
                // At least a second, or with no cache at all an answer would be stale on arrival
                // and the line asked about again without end.
                let ttl = Duration::from_millis(self.cfg.generator_cache_ms).max(Duration::from_secs(1));
                let answers = cx.env.shell_answers.clone();
                let exact = answers.iter().rev().find(|(_, a)| a.0 == cx.line);
                let fresh = exact.filter(|(at, _)| at.elapsed() < ttl);
                if fresh.is_some_and(|(_, a)| a.1.is_empty()) {
                    continue;
                }
                if fresh.is_none() {
                    cx.ask_shell = Some(cx.line.to_string());
                }
                // While zsh works on this line, its last answer for it, or one for less of the
                // same word, stands in: narrowed by what was typed since, it is what zsh would
                // mostly offer.
                let shown = fresh.or(exact).or_else(|| stand_in(&answers, cx.line)).filter(|(_, a)| !a.1.is_empty());
                let Some((_, answer)) = shown else {
                    cx.loading.get_or_insert_with(|| format!("Asking {shell}"));
                    return true;
                };
                let answer = Answer {
                    items: answer.1.iter().map(|(n, d)| (n.clone(), d.clone(), false)).collect(),
                    paths: None,
                };
                self.use_answer(answer, cx);
                return true;
            }
            let Some((argv, vars)) = completer_command(&completer, cx) else { continue };
            let key = format!("{completer}\0{}\0{line}", cx.env.cwd.display());
            let ttl = Duration::from_millis(self.cfg.generator_cache_ms);
            let answer = match self.external.get(&key) {
                Some((at, answer)) if at.elapsed() < ttl => answer.clone(),
                _ if !cx.run_generators => {
                    cx.incomplete = true;
                    cx.loading.get_or_insert_with(|| format!("Asking {completer}"));
                    return true;
                }
                _ => {
                    let timeout = Duration::from_millis(self.cfg.generator_timeout_ms);
                    let out = exec::run(Cmd::Argv(&argv), &cx.env.cwd, &vars, timeout, None);
                    let answer = if completer == "argc" { argc_answer(&out.stdout) } else { fish_answer(&out.stdout) };
                    self.external.insert(key, (Instant::now(), answer.clone()));
                    answer
                }
            };
            if answer.items.is_empty() && answer.paths.is_none() {
                continue;
            }
            self.use_answer(answer, cx);
            return true;
        }
        false
    }

    /// A completer's suggestions, matched against the word under the cursor.
    fn use_answer(&mut self, answer: Answer, cx: &mut Cx<'_>) {
        {
            let (query, delete) = cx.default_query();
            for (name, desc, no_space) in answer.items {
                let (kind, suffix) = if name.starts_with('-') {
                    (Kind::Option, " ")
                } else if name.ends_with(is_sep) {
                    (Kind::Folder, "")
                } else {
                    (Kind::Arg, " ")
                };
                let meta = spec::Meta {
                    names: vec![name],
                    description: (!desc.is_empty()).then_some(desc),
                    ..Default::default()
                };
                cx.push(&meta, kind, if no_space { "" } else { suffix }, &query, delete);
            }
            if let Some(folders_only) = answer.paths {
                self.files(cx, folders_only);
            }
        }
    }

    // ------------------------------------------------------------ walking

    /// Follow the typed tokens through the spec, then suggest what fits the word under the cursor.
    fn walk(&mut self, root: Arc<Subcommand>, cx: &mut Cx<'_>) {
        let tokens: Vec<Token> = cx.cl.tokens[1..].to_vec();
        let mut node = root;
        let mut persistent: Vec<Arc<Opt>> = vec![];
        let mut used: Vec<Arc<Opt>> = vec![];
        let mut arg_idx = 0usize;
        // A positional value was typed: no more subcommands.
        let mut saw_positional = false;
        let mut no_more_opts = false;
        // An option still waiting for its argument number `k`.
        let mut pending: Option<(Arc<Opt>, usize)> = None;
        let mut directives = node.directives();
        // No subcommand reached yet: positionals are the command's own.
        let mut at_root = true;

        for tok in &tokens {
            let t = tok.value.as_str();
            if let Some((opt, k)) = pending.take() {
                let a = &opt.args[k];
                let breaks = a.is_variadic && a.options_can_break_variadic && is_flag(t);
                if !breaks {
                    if a.is_variadic {
                        pending = Some((opt, k));
                    } else if opt.args.get(k + 1).is_some_and(|n| !n.is_optional) {
                        pending = Some((opt.clone(), k + 1));
                    }
                    continue;
                }
            }
            if !no_more_opts && t == "--" {
                no_more_opts = true;
                continue;
            }
            if !no_more_opts && is_flag(t) {
                if let Some((opt, inline)) = match_option(&node, &persistent, t, &directives) {
                    if !inline && opt.takes_arg() {
                        pending = Some((opt.clone(), 0));
                    }
                    used.push(opt);
                }
                continue;
            }
            if !saw_positional && let Some(sub) = node.find_subcommand(t).cloned() {
                persistent.extend(node.options.iter().filter(|o| o.is_persistent).cloned());
                node = self.resolve(&sub, cx);
                if let Some(d) = &node.directives {
                    directives = d.clone();
                }
                arg_idx = 0;
                at_root = false;
                continue;
            }
            saw_positional = true;
            let Some(arg) = current_arg(&node, arg_idx) else { continue };
            if arg.is_command {
                // The rest of the line is another command.
                let Some(s) = self.spec(basename(t), cx) else { return };
                cx.command = basename(t).to_string();
                node = self.resolve(&s, cx);
                persistent.clear();
                used.clear();
                arg_idx = 0;
                saw_positional = false;
                no_more_opts = false;
                directives = node.directives();
                at_root = true;
                continue;
            }
            if !arg.is_variadic {
                arg_idx += 1;
            }
        }

        // Older Git specs use git:unstaged for add and stage.
        cx.git_add = cx.command == "git" && node.meta.names.iter().any(|name| matches!(name.as_str(), "add" | "stage"));

        // --- the token under the cursor
        let cur = cx.cl.current.clone();
        if let Some((opt, k)) = pending {
            let a = opt.args[k].clone();
            if !(a.is_variadic && a.options_can_break_variadic && is_flag(&cur.value)) {
                let (q, d) = cx.default_query();
                cx.offer_dot = true;
                self.arg_suggestions(&a, cx, &q, d);
                return;
            }
        }
        if !no_more_opts && (cur.value.starts_with('-') || is_switch(&cur.value)) {
            // `--opt=value`, `/opt:value`
            let seps: Vec<String> = if directives.option_arg_separators.is_empty() {
                vec!["=".into()]
            } else {
                directives.option_arg_separators.clone()
            };
            for sep in &seps {
                if let Some((name, value)) = cur.value.split_once(sep.as_str())
                    && let Some(opt) = find_option(&node, &persistent, name)
                {
                    if let Some(a) = opt.args.first().cloned() {
                        let raw = cur.raw.split_once(sep.as_str()).map_or("", |(_, r)| r);
                        cx.word = Token { raw: raw.to_string(), value: value.to_string(), ..cur.clone() };
                        let (q, d) = cx.default_query();
                        cx.offer_dot = true;
                        self.arg_suggestions(&a, cx, &q, d);
                    }
                    return;
                }
            }
            self.options(&node, &persistent, &used, cx);
            return;
        }
        if !saw_positional {
            let (q, d) = cx.default_query();
            for s in &node.subcommands {
                cx.push(&s.meta, Kind::Subcommand, " ", &q, d);
            }
            for s in &node.additional_suggestions {
                cx.push_def(s, Kind::Shortcut, &q, d);
            }
        }
        let arg = current_arg(&node, arg_idx);
        if let Some(a) = &arg {
            if a.is_command {
                // A command name (`sudo ls`): like the first word, only on demand.
                if (self.cfg.complete_commands && !cur.value.is_empty()) || cx.manual {
                    self.commands(cx);
                }
            } else if a.command_names {
                self.commands(cx);
            } else {
                let (q, d) = cx.default_query();
                cx.offer_dot = !at_root;
                self.arg_suggestions(a, cx, &q, d);
            }
        }
        // Options are offered when nothing else is, and next to plain file arguments (`java ` → `-jar`);
        // for `options_after_dash` commands, only once a `-` is typed.
        let after_dash = &self.cfg.options_after_dash;
        if !cur.value.starts_with('-') && after_dash.iter().any(|c| c == "*" || *c == cx.command) {
            return;
        }
        let files_only = arg.as_ref().is_some_and(|a| {
            a.suggestions.is_empty()
                && a.generators.is_empty()
                && !a.is_command
                && !a.command_names
                && !a.template.is_empty()
        });
        if !cx.incomplete && (files_only || (cx.cands.is_empty() && arg.is_none_or(|a| a.is_optional))) {
            self.options(&node, &persistent, &used, cx);
        }
    }

    /// Follow a subcommand's `load_spec` (another spec, or its `--help`).
    fn resolve(&mut self, sub: &Arc<Subcommand>, cx: &mut Cx<'_>) -> Arc<Subcommand> {
        let loaded = match &sub.load_spec {
            Some(LoadSpec::Name(n)) => self.spec(n, cx),
            Some(LoadSpec::Help(argv)) => self.help_spec(argv, cx),
            None => return sub.clone(),
        };
        match loaded {
            Some(l) => {
                let mut merged = (*l).clone();
                merged.meta = sub.meta.clone();
                // Each option once: the loaded one (`--help`'s `-r, --recursive`) over ours (`-r`).
                for o in &sub.options {
                    if !merged.options.iter().any(|m| m.meta.names.iter().any(|n| o.meta.names.contains(n))) {
                        merged.options.push(o.clone());
                    }
                }
                merged.subcommands.extend(sub.subcommands.iter().cloned());
                // Arguments the spec writes out win: `--help` only says what they're called, a
                // spec what they are (`template = "filepaths"`).
                if !sub.args.is_empty() {
                    merged.args = sub.args.clone();
                }
                merged.load_spec = None;
                Arc::new(merged)
            }
            None => sub.clone(),
        }
    }

    /// The spec for a command: user file, built-in, or parsed from `--help`.
    fn spec(&mut self, name: &str, cx: &mut Cx<'_>) -> Option<Arc<Subcommand>> {
        if let Some(s) = self.specs.get(name) {
            if s.is_some() || !self.cfg.help_parsing {
                return s.clone();
            }
        } else {
            let s = match self.store.load(name) {
                Some(Ok(s)) => Some(Arc::new(s)),
                Some(Err(e)) => {
                    crate::log(&format!("spec {e}"));
                    None
                }
                None => cx
                    .env
                    .shell_specs
                    .as_ref()
                    .and_then(|shell| shell.get(name).cloned())
                    .or_else(|| specs::builtin(name).map(Arc::new)),
            };
            self.specs.insert(name.to_string(), s.clone());
            if s.is_some() || !self.cfg.help_parsing {
                return s;
            }
        }
        self.help_spec(&[name.to_string()], cx)
    }

    fn help_spec(&mut self, argv: &[String], cx: &mut Cx<'_>) -> Option<Arc<Subcommand>> {
        if cx.env.remote.is_some() {
            return None;
        }
        match self.help.lookup(argv, &cx.env.cwd, &exec_vars(cx.env), cx.run_generators) {
            Lookup::Found(s) => s,
            Lookup::NeedsRun => {
                cx.wait(format!("Reading `{} --help`", argv.join(" ")));
                None
            }
        }
    }

    // ------------------------------------------------------------ sources

    fn options(&mut self, node: &Subcommand, persistent: &[Arc<Opt>], used: &[Arc<Opt>], cx: &mut Cx<'_>) {
        let (q, d) = cx.default_query();
        for o in node.options.iter().chain(persistent) {
            if !o.is_repeatable && used.iter().any(|u| Arc::ptr_eq(u, o)) {
                continue;
            }
            if used.iter().any(|u| u.meta.names.iter().any(|n| o.exclusive_on.contains(n))) {
                continue;
            }
            let suffix = match &o.separator {
                Some(sep) if o.takes_arg() => sep.as_str(),
                _ => " ",
            };
            cx.push(&o.meta, Kind::Option, suffix, &q, d);
        }
    }

    fn arg_suggestions(&mut self, a: &Arg, cx: &mut Cx<'_>, query: &str, delete: usize) {
        cx.only_paths = a.generators.is_empty();
        for s in &a.suggestions {
            cx.push_def(s, Kind::Arg, query, delete);
        }
        if a.template.contains(&Template::Filepaths) {
            self.files(cx, false);
        } else if a.template.contains(&Template::Folders) {
            self.files(cx, true);
        }
        for g in &a.generators {
            self.generator(g, cx, query, delete);
        }
        if a.generators.iter().any(|g| cx.git_status_generator(g)) {
            // Some shells receive the accepted path over a control-delimited terminal transport.
            cx.cands.retain(|c| !matches!(c.kind, Kind::File | Kind::Folder) || !c.label.chars().any(char::is_control));
        }
    }

    fn generator(&mut self, g: &Arc<Generator>, cx: &mut Cx<'_>, query: &str, delete: usize) {
        if !self.cfg.online && g.id.starts_with("online:") {
            return;
        }
        let cur = &cx.word;
        let git_worktree = cx.git_status_generator(g);
        let after_last =
            |s: &str, chars: &str| s.char_indices().rfind(|&(_, c)| chars.contains(c)).map(|(i, c)| i + c.len_utf8());
        let (query, delete) = match g.query_term.as_deref().and_then(|chars| after_last(&cur.value, chars)) {
            Some(i) => {
                let q = cur.value[i..].to_string();
                let d = q.chars().count();
                (q, d)
            }
            None => (query.to_string(), delete),
        };
        let v = &cur.value;
        let trigger_key = match &g.trigger {
            None => String::new(),
            Some(Trigger::Chars(chars)) => after_last(v, chars).map_or(String::new(), |i| v[..i].to_string()),
            Some(Trigger::Change) => v.clone(),
            Some(Trigger::Prefix(n)) => v.chars().take(*n).collect(),
        };
        let before = &cx.tokens[..cx.tokens.len() - 1];
        let host = cx.env.remote.as_ref().map_or("", |r| r.dest.as_str());
        let key = format!("{}\0{host}\0{}\0{}\0{}", g.id, cx.env.cwd.display(), before.join("\x1f"), trigger_key);
        let ttl = g.cache_ttl.unwrap_or(Duration::from_millis(self.cfg.generator_cache_ms));
        let prompt_stamp = if git_worktree { cx.env.prompt_stamp } else { None };

        // Same generator and context, any trigger state: shown while fresh results are fetched.
        let context = format!("{}\0{host}\0{}\0{}", g.id, cx.env.cwd.display(), before.join("\x1f"));
        let defs = match self.gen_cache.get(&key) {
            Some(cached) if cached.prompt_stamp == prompt_stamp && cached.at.elapsed() < ttl => {
                Arc::clone(&cached.defs)
            }
            _ if !cx.run_generators => {
                cx.wait(loading_label(&g.id));
                if let Some(stale) = self.last_results.get(&context).filter(|r| r.prompt_stamp == prompt_stamp) {
                    if git_worktree {
                        self.git_worktree_paths(cx, &stale.defs, &query, delete);
                    } else {
                        for d in stale.defs.iter() {
                            cx.push_def(d, Kind::Arg, &query, delete);
                        }
                    }
                }
                return;
            }
            _ => {
                // With badges on, `git add` lists files with their status; off, as it always did.
                let upgraded = match g.id.as_str() {
                    "git:unstaged" if git_worktree => Some(specs::gens::git_worktree(&g.id)),
                    "git:add" if !git_worktree => Some(specs::gens::git_changed(specs::gens::Changes::Unstaged)),
                    _ => None,
                };
                let defs = Arc::new(self.run_generator(upgraded.as_ref().unwrap_or(g), cx));
                let generated = Generated { at: Instant::now(), prompt_stamp, defs: Arc::clone(&defs) };
                self.gen_cache.insert(key, generated.clone());
                if !defs.is_empty() {
                    self.last_results.insert(context, generated);
                }
                defs
            }
        };
        if git_worktree {
            self.git_worktree_paths(cx, &defs, &query, delete);
            return;
        }
        let icon = generator_icon(&g.id);
        for d in defs.iter() {
            let c = cx.push_def(d, Kind::Arg, &query, delete);
            c.unfiltered = !g.filter;
            c.icon = c.icon.or(icon);
            c.after_paths = g.id == "zoxide:dirs";
        }
    }

    fn git_worktree_paths(&self, cx: &mut Cx<'_>, defs: &[SuggestionDef], query: &str, delete: usize) {
        let (dir, base, basename_delete) = file_query(&cx.word);
        let active = normalize_path(&file_dir(&cx.env.cwd, dir));
        let mut existing = HashMap::new();
        for (i, c) in cx.cands.iter().enumerate().filter(|(_, c)| {
            matches!(c.kind, Kind::File | Kind::Folder) && c.query == base && c.delete == basename_delete
        }) {
            let winner = existing.entry((c.kind == Kind::Folder, c.label.clone())).or_insert(i);
            // Match the final ranking so a duplicate from another generator cannot hide the badge.
            if c.priority.total_cmp(&cx.cands[*winner].priority).is_gt() {
                *winner = i;
            }
        }
        let base = base.to_owned();
        let mut folders = BTreeMap::new();
        for def in defs {
            let Some(name) = def.meta.names.first() else { continue };
            let Some(status) = def.git_status else { continue };
            // A name unsafe to insert can still prevent an enclosing folder from being fully staged.
            let offer = !def.git_folder_only && !name.chars().any(char::is_control);
            let path = normalize_path(&cx.env.cwd.join(name));
            let Ok(relative) = path.strip_prefix(&active) else {
                if offer {
                    cx.push_def(def, Kind::File, query, delete);
                }
                continue;
            };
            let mut parts = relative.iter();
            let Some(first) = parts.next().and_then(|part| part.to_str()) else { continue };
            if first.chars().any(char::is_control) {
                continue;
            }
            let descendant = parts.next().is_some();
            let folder = format!("{first}{SEP}");
            let directory = def.kind == Some(Kind::Folder)
                || (!descendant
                    && status.change != GitChange::Deleted
                    && existing.contains_key(&(true, folder.clone()))
                    && (cx.env.remote.is_some() || path.symlink_metadata().is_ok_and(|meta| meta.is_dir())));
            if descendant || directory {
                folders
                    .entry(folder)
                    .and_modify(|(summary, direct): &mut (GitStatus, bool)| {
                        *summary = summary.combine(status);
                        *direct |= !descendant;
                    })
                    .or_insert((status, !descendant));
                if descendant && offer {
                    cx.push_def(def, Kind::File, query, delete);
                }
            } else if !offer {
                continue;
            } else if let Some(&i) = existing.get(&(false, first.to_owned())) {
                let c = &mut cx.cands[i];
                c.git_status = def.git_status;
                c.description.clone_from(&def.meta.description);
                c.priority = c.priority.max(def.meta.priority.unwrap_or(c.priority));
            } else {
                let mut def = def.clone();
                def.meta.names = vec![first.to_owned()];
                cx.push_def(&def, Kind::File, &base, basename_delete);
            }
        }
        for (folder, (status, direct)) in folders {
            if let Some(&i) = existing.get(&(true, folder.clone())) {
                cx.cands[i].git_status = Some(status);
            } else if (direct || status.change == GitChange::Deleted)
                && (!folder.starts_with('.') || base.starts_with('.') || self.cfg.show_hidden_files)
            {
                let def = spec::sug(folder).kind(Kind::Folder).priority(55.0);
                cx.push_def(&def, Kind::Folder, &base, basename_delete).git_status = Some(status);
            }
        }
    }

    fn run_generator(&self, g: &Generator, cx: &Cx<'_>) -> Vec<SuggestionDef> {
        let vars = exec_vars(cx.env);
        let timeout = Duration::from_millis(self.cfg.generator_timeout_ms);
        match &g.source {
            GenSource::Rust(f) => f(&GenCtx {
                cwd: &cx.env.cwd,
                env: &vars,
                tokens: &cx.tokens,
                timeout,
                remote: cx.env.remote.as_deref(),
            }),
            GenSource::Script { argv, shell, output } => {
                let cmd = match shell {
                    Some(s) => Cmd::Shell(s),
                    None => Cmd::Argv(argv),
                };
                let out = exec::run(cmd, &cx.env.cwd, &vars, timeout, cx.env.remote.as_deref());
                output.suggestions(&out.stdout)
            }
            GenSource::Static(list) => list.clone(),
        }
    }

    fn files(&mut self, cx: &mut Cx<'_>, folders_only: bool) {
        // Next to generated values (zoxide's directories for `z`) only once a path is typed:
        // then it's folders being walked, and Enter and Back crowd out nothing.
        if folders_only && (cx.only_paths || cx.word.value.contains(is_sep)) {
            folder_navigation(cx);
        }
        let cur = &cx.word.clone();
        // The folder itself, first: on an empty word where `offer_dot` asks for it (Enter after
        // `--path ` picks it), and wherever `.` or `..` is typed out, so `code .` + Enter runs it
        // (hidden files come after).
        let dot = match cur.value.as_str() {
            "" if cx.offer_dot => Some((".", "The current folder")),
            "." => Some((".", "The current folder")),
            ".." => Some(("..", "The parent folder")),
            _ => None,
        };
        if let Some((name, description)) = dot.filter(|_| cx.only_paths) {
            let meta = spec::Meta {
                names: vec![name.into()],
                description: Some(description.into()),
                insert_value: Some(name.into()),
                priority: Some(1000.0),
                icon: Some(Icon::Folder),
                ..Default::default()
            };
            cx.push(&meta, Kind::Arg, "", &cur.value, cur.raw.chars().count());
            cx.offer_dot = false;
        }
        let (dir_part, base, delete) = file_query(cur);
        let listed = match cx.env.remote.clone() {
            Some(r) => self.remote_dir(&r, cx, dir_part),
            None => local_dir(&cx.env.cwd, dir_part),
        };
        let mut entries: Vec<(bool, String)> = listed
            .iter()
            .filter(|(is_dir, name)| {
                (!name.starts_with('.') || base.starts_with('.') || self.cfg.show_hidden_files)
                    && (*is_dir || !folders_only)
            })
            .cloned()
            .collect();
        // Folders first, then by name; dot entries (`show_hidden_files`) after the others unless
        // a dot was typed, so `cd ` in a home folder doesn't open on `.cache/`, `.config/`…
        let hidden = |name: &str| !base.starts_with('.') && name.starts_with('.');
        entries.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| hidden(&a.1).cmp(&hidden(&b.1)))
                .then_with(|| a.1.to_lowercase().cmp(&b.1.to_lowercase()))
        });
        for (is_dir, name) in entries {
            let (kind, label, suffix) =
                if is_dir { (Kind::Folder, format!("{name}{SEP}"), "") } else { (Kind::File, name, " ") };
            let meta = spec::Meta { names: vec![label], ..Default::default() };
            cx.push(&meta, kind, suffix, base, delete);
        }
    }

    /// [`local_dir`] on a `lig ssh` host, cached briefly. The first, quick pass doesn't wait on
    /// the network: it shows the last listing, if any, and the second one lists the folder.
    fn remote_dir(&mut self, r: &Remote, cx: &mut Cx<'_>, dir_part: &str) -> Listing {
        let key = format!("{}\0{}\0{dir_part}", r.dest, cx.env.cwd.display());
        let cached = self.remote_dirs.get(&key);
        if let Some((t, v)) = cached
            && t.elapsed() < REMOTE_DIR_TTL
        {
            return v.clone();
        }
        if !cx.run_generators {
            cx.wait("Listing the folder on the host".into());
            return cached.map(|(_, v)| v.clone()).unwrap_or_default();
        }
        let ls = remote::ls_command(dir_part);
        let out = exec::run(Cmd::Shell(&ls), &cx.env.cwd, &[], REMOTE_TIMEOUT, Some(r));
        let v: Listing = Arc::new(
            out.stdout
                .lines()
                .take(5000)
                .map(|l| match l.strip_suffix('/') {
                    Some(name) => (true, name.to_string()),
                    None => (false, l.to_string()),
                })
                .collect(),
        );
        self.remote_dirs.insert(key, (Instant::now(), v.clone()));
        v
    }

    /// Commands with a built-in or user spec.
    fn spec_names(&mut self) -> Arc<HashSet<String>> {
        let store = &self.store;
        let shell = &self.shell_specs;
        self.spec_cmds
            .get_or_insert_with(|| {
                let mut s: HashSet<String> = specs::lig_names().map(str::to_string).collect();
                s.extend(specs::FIG.names().map(str::to_string));
                s.extend(store.commands());
                s.extend(shell.iter().flat_map(|specs| specs.keys().cloned()));
                Arc::new(s)
            })
            .clone()
    }

    fn user_names(&mut self) -> Arc<HashSet<String>> {
        let store = &self.store;
        self.user_cmds.get_or_insert_with(|| Arc::new(store.commands().into_iter().collect())).clone()
    }

    /// The `description` of each user spec (few, so all read once; built-in specs would mean
    /// inflating hundreds for a list of names).
    fn user_descriptions(&mut self) -> Arc<HashMap<String, String>> {
        let store = &self.store;
        self.user_descriptions
            .get_or_insert_with(|| {
                Arc::new(
                    store
                        .commands()
                        .into_iter()
                        .filter_map(|name| {
                            let description = store.load(&name)?.ok()?.meta.description?;
                            Some((name, description))
                        })
                        .collect(),
                )
            })
            .clone()
    }

    /// Aliases, shell functions, builtins and executables on PATH; those with a spec first.
    fn commands(&mut self, cx: &mut Cx<'_>) {
        let path = self.path_commands(cx);
        let with_spec = self.spec_names();
        let described = self.user_descriptions();
        let (q, d) = cx.default_query();
        for (name, value) in cx.env.aliases.iter() {
            let meta = spec::Meta {
                names: vec![name.clone()],
                description: Some(format!("alias for {value}")),
                priority: Some(56.0),
                icon: Some(Icon::Alias),
                ..Default::default()
            };
            cx.push(&meta, Kind::Command, " ", &q, d);
        }
        let shell_names = cx
            .env
            .functions
            .iter()
            .map(|n| (n, "shell function", 54.0, Icon::Function))
            .chain(cx.env.builtins.iter().map(|n| (n, "shell builtin", 53.0, Icon::Builtin)));
        for (name, what, priority, icon) in shell_names {
            let meta = spec::Meta {
                names: vec![name.clone()],
                description: Some(what.into()),
                priority: Some(priority),
                icon: Some(icon),
                ..Default::default()
            };
            cx.push(&meta, Kind::Command, " ", &q, d);
        }
        for name in path.iter() {
            let meta = spec::Meta {
                names: vec![name.clone()],
                description: described.get(name).cloned(),
                priority: Some(if with_spec.contains(name) { 55.0 } else { 50.0 }),
                ..Default::default()
            };
            cx.push(&meta, Kind::Command, " ", &q, d);
        }
    }

    fn path_commands(&mut self, cx: &mut Cx<'_>) -> Arc<BTreeSet<String>> {
        let env = cx.env;
        let path = env.path.clone().or_else(|| std::env::var("PATH").ok()).unwrap_or_default();
        let key = format!("{}\0{path}", env.remote.as_ref().map_or("", |r| r.dest.as_str()));
        let cached = self.path_cmds.as_ref().filter(|(_, p, _)| *p == key);
        if let Some((t, _, set)) = cached
            && t.elapsed() < Duration::from_secs(30)
        {
            return set.clone();
        }
        // A host's commands, like its folders: listed in the second pass.
        if env.remote.is_some() && !cx.run_generators {
            let stale = cached.map(|(_, _, set)| set.clone()).unwrap_or_default();
            cx.wait("Listing the host's commands".into());
            return stale;
        }
        let mut set = BTreeSet::new();
        if let Some(r) = &env.remote {
            let list = r#"IFS=:; for d in $PATH; do ls -1 "$d" 2>/dev/null; done"#;
            let vars = [("PATH".to_string(), path)];
            let out = exec::run(Cmd::Shell(list), &env.cwd, &vars, REMOTE_TIMEOUT, Some(r));
            let set = Arc::new(out.stdout.lines().map(str::to_string).collect::<BTreeSet<_>>());
            self.path_cmds = Some((Instant::now(), key, set.clone()));
            return set;
        }
        for dir in path_dirs(&path) {
            for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if let Some(name) = command_name(&e.path()) {
                    set.insert(name);
                }
            }
        }
        let set = Arc::new(set);
        self.path_cmds = Some((Instant::now(), key, set.clone()));
        set
    }

    // ------------------------------------------------------------ ranking

    /// Filter the candidates by what's typed, rank them and build the suggestions.
    fn finish(&self, cx: Cx<'_>) -> Vec<Suggestion> {
        struct Scored {
            /// From [`match_tier`]: 0 exact, 1 prefix, 2 and up fuzzy.
            tier: u8,
            priority: f64,
            /// Index in `cx.cands` (spec order breaks ties).
            idx: usize,
            name: String,
        }

        let cur = &cx.word;
        let mut scored: Vec<Scored> = vec![];
        for (idx, c) in cx.cands.iter().enumerate() {
            if c.names.iter().all(|n| n.trim().is_empty())
                && c.insert_value.is_none()
                && !matches!(c.kind, Kind::Execute | Kind::Back)
            {
                continue;
            }
            // Rank by the best-matching name, but insert the first name (in
            // spec order) that matches as a prefix: `b` → `build`, not `b`.
            let tiers: Vec<Option<u8>> = if c.unfiltered {
                vec![Some(1); c.names.len()]
            } else {
                c.names.iter().map(|n| match_tier(n, &c.query, self.cfg.fuzzy)).collect()
            };
            let Some(tier) = tiers.iter().flatten().min().copied() else { continue };
            let pick = if tier <= 1 {
                tiers.iter().position(|t| matches!(t, Some(0 | 1)))
            } else {
                tiers.iter().position(|t| *t == Some(tier))
            };
            let pick = pick.unwrap_or(0);
            let name = &c.names[pick];
            if c.hidden && tier != 0 {
                continue;
            }
            scored.push(Scored { tier, priority: c.priority, idx, name: name.clone() });
        }
        // Fuzzy matches only when nothing matches by prefix.
        if scored.iter().any(|s| s.tier < 2) {
            scored.retain(|s| s.tier < 2);
        }
        // Subcommands and values first, then options, then files; files first
        // for commands that open them (`nvim `, `code `).
        let files_first = self.cfg.files_first || self.cfg.files_first_commands.contains(&cx.command);
        let kind_tier = |idx: usize| match cx.cands[idx].kind {
            _ if cx.cands[idx].after_paths => 3,
            Kind::Option => 1,
            Kind::File | Kind::Folder if !files_first => 2,
            _ => 0,
        };
        // Fuzzy matches (shown only when nothing matches by prefix) best match first.
        let fuzzy = |s: &Scored| s.tier.max(1) - 1;
        // Exactly what's typed first (`cl` before `clear`, #73), then by kind and priority.
        let inexact = |s: &Scored| s.tier != 0;
        scored.sort_by(|a, b| {
            fuzzy(a)
                .cmp(&fuzzy(b))
                .then(inexact(a).cmp(&inexact(b)))
                .then(kind_tier(a.idx).cmp(&kind_tier(b.idx)))
                .then(b.priority.total_cmp(&a.priority))
                .then(a.tier.cmp(&b.tier))
                .then(a.idx.cmp(&b.idx))
        });

        let mut seen = HashSet::new();
        let mut out = vec![];
        for Scored { idx, name, .. } in scored {
            let c = &cx.cands[idx];
            let (insert, back) = insertion(c, &name, cur, self.cfg.insert_space);
            // Enter and Back can both insert "": keep them apart from values.
            if !matches!(c.kind, Kind::Execute | Kind::Back) && !seen.insert(insert.clone()) {
                continue;
            }
            out.push(Suggestion {
                label: c.label.clone(),
                description: c.description.as_deref().unwrap_or("").lines().next().unwrap_or("").trim().to_string(),
                kind: c.kind,
                icon: c.icon,
                git_status: c.git_status,
                insert,
                delete: c.delete,
                back,
                query: c.query.clone(),
            });
            if out.len() >= MAX_SUGGESTIONS {
                break;
            }
        }
        // Nothing to offer if the only suggestion is exactly what's typed —
        // except a folder (accepting adds its `/`).
        if out.len() == 1 && out[0].kind != Kind::Folder && out[0].insert.trim_end() == cur.raw {
            out.clear();
        }
        out
    }
}

/// For a folder argument: "Enter" once a folder is complete (`cd src/`), then "Back" (one folder up).
fn folder_navigation(cx: &mut Cx<'_>) {
    // Not next to subcommands (`opencode [directory]`): they matter more.
    if cx.cands.iter().any(|c| c.kind == Kind::Subcommand) {
        return;
    }
    let cl = cx.cl;
    let cur = &cx.word.clone();
    if cur.value.ends_with(is_sep) && !cx.cands.iter().any(|c| c.kind == Kind::Execute) {
        let line = cl.tokens.iter().chain([&cl.current]).map(|t| t.raw.as_str()).collect::<Vec<_>>().join(" ");
        let meta = spec::Meta {
            names: vec![String::new()],
            display_name: Some("Enter".into()),
            description: Some(format!("Run `{line}`")),
            priority: Some(1000.0),
            ..Default::default()
        };
        cx.push(&meta, Kind::Execute, "", "", 0).unfiltered = true;
    }
    if (cur.value.is_empty() || cur.value.ends_with(is_sep))
        && !cx.cands.iter().any(|c| c.kind == Kind::Back)
        && let Some(up) = parent_path(&cur.raw)
    {
        let shown = if up.is_empty() { "the current folder".to_string() } else { format!("`{up}`") };
        let meta = spec::Meta {
            names: vec![String::new()],
            display_name: Some("Back".into()),
            description: Some(format!("Up to {shown}")),
            insert_value: Some(up),
            priority: Some(999.0),
            ..Default::default()
        };
        cx.push(&meta, Kind::Back, "", "", cur.raw.chars().count()).unfiltered = true;
    }
}

fn generator_icon(id: &str) -> Option<Icon> {
    let (ns, what) = id.split_once(':').unwrap_or((id, ""));
    Some(match (ns, what) {
        ("git", "branches" | "local-branches") => Icon::GitBranch,
        ("git", "tags") => Icon::GitTag,
        ("git", "commits") => Icon::GitCommit,
        ("git", "remotes") => Icon::GitRemote,
        ("git", "stashes") => Icon::GitStash,
        ("docker", "containers" | "running" | "compose-services") => Icon::Container,
        ("docker", "images") | ("online", "dockerhub") => Icon::Docker,
        ("docker", "networks") => Icon::Network,
        ("docker", "volumes") => Icon::Volume,
        ("docker", "contexts") | ("kube", _) => Icon::Cloud,
        ("npm", "scripts") | ("make", _) | ("cargo", "bin" | "example" | "test" | "bench") => Icon::Script,
        ("npm", "deps") | ("online", "npm") => Icon::Npm,
        ("sys", "pids" | "process-names") => Icon::Process,
        ("sys", "users") => Icon::User,
        ("systemd", _) => Icon::Service,
        ("apt", _)
        | ("snap", _)
        | ("extrepo", _)
        | ("flatpak", "installed" | "apps")
        | ("online", "snap" | "flathub") => Icon::Package,
        ("flatpak", "remotes") => Icon::Cloud,
        ("ssh", _) => Icon::Host,
        ("tmux", _) => Icon::Terminal,
        ("pip", _) | ("online", "pypi" | "pypi-top") => Icon::Python,
        ("rustup", _) | ("asdf", "installed" | "versions") => Icon::Version,
        ("asdf", "plugins" | "plugins-all") | ("dnf", "installed" | "available") => Icon::Package,
        ("dnf", "repos" | "repos-enabled" | "repos-disabled") => Icon::Cloud,
        ("cargo", _) | ("online", "crates") => Icon::Rust,
        ("zoxide", _) => Icon::Folder,
        _ => return None,
    })
}

/// A typed directory path (as typed, quotes/escapes kept) one level up:
/// `src/app/` → `src/`, `src/` → ``, `` → `../`, `../` → `../../`.
fn parent_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim_end_matches(is_sep);
    // A root: `/`, or a drive (`C:\\`).
    if trimmed.is_empty() && !raw.is_empty() || cfg!(windows) && trimmed.len() == 2 && trimmed.ends_with(':') {
        return None;
    }
    let (head, last) = match trimmed.rfind(is_sep) {
        Some(i) => (&trimmed[..=i], &trimmed[i + 1..]),
        None => ("", trimmed),
    };
    Some(match last {
        // Nothing to strip: go further up.
        "" | "." | ".." | "~" => format!("{raw}..{SEP}"),
        _ => head.to_string(),
    })
}

/// The latest answer for this line cut back within the word being typed, if any.
fn stand_in<'a>(answers: &'a [(Instant, ShellAnswer)], line: &str) -> Option<&'a (Instant, ShellAnswer)> {
    answers.iter().rev().filter(|(_, a)| line.len() > a.0.len() && line.starts_with(a.0.as_str())).find(|(_, a)| {
        !line[a.0.len()..].contains(|c: char| c.is_whitespace() || matches!(c, '/' | ':' | '=' | '\\' | '\'' | '"'))
    })
}

fn loading_label(id: &str) -> String {
    match id {
        "online:npm" => "Searching npm",
        "online:crates" => "Searching crates.io",
        "online:dockerhub" => "Searching Docker Hub",
        "online:pypi" => "Fetching versions from PyPI",
        "online:pypi-top" => "Fetching popular PyPI packages",
        "online:snap" => "Searching the Snap Store",
        "online:flathub" => "Searching Flathub",
        "apt:available" => "Searching apt packages",
        "extrepo:available" => "Fetching the extrepo index",
        "asdf:versions" => "Fetching versions with asdf",
        "asdf:plugins-all" => "Fetching the asdf plugin index",
        "dnf:available" => "Reading dnf's package list",
        "opencode:models" => "Listing opencode models",
        _ => "Loading suggestions",
    }
    .to_string()
}

/// Replace a leading alias (`gco` → `git checkout`), as zsh would; but not when the alias has a
/// spec of the user's (`ls.toml` for `alias ls=eza`), nor by a command lig knows nothing about
/// when the alias's own name has a spec (PowerShell's `cd` → `Set-Location`).
fn expand_aliases(cl: &mut CommandLine, env: &ShellEnv, with_spec: &HashSet<String>, user: &HashSet<String>) {
    let mut seen = HashSet::new();
    while let Some(first) = cl.tokens.first() {
        let Some(value) = env.aliases.get(&first.value) else { break };
        if user.contains(&first.value) || !seen.insert(first.value.clone()) {
            break;
        }
        let expanded = parser::parse(&format!("{value} ")).tokens;
        let Some(target) = expanded.first() else { break };
        // Spec names are lowercase; PowerShell's aliases point at `Set-Location`.
        let known = |n: &str| with_spec.contains(n) || with_spec.contains(&n.to_lowercase());
        if known(&first.value) && !known(basename(&target.value)) {
            break;
        }
        cl.tokens.splice(0..1, expanded);
    }
}

fn insertion(c: &Cand, name: &str, cur: &Token, space: bool) -> (String, usize) {
    if let Some(iv) = &c.insert_value {
        return match iv.split_once("{cursor}") {
            Some((a, b)) => (format!("{a}{b}"), b.chars().count()),
            None => (iv.clone(), 0),
        };
    }
    let is_dir = c.kind == Kind::Folder || name.ends_with(is_sep);
    let bare = if is_dir { name.trim_end_matches(is_sep) } else { name };
    let sep = SEP.to_string();
    // A trailing space only with `insert_space`; `=` and `/` always.
    let suffix = match (is_dir, c.suffix.as_str()) {
        (true, _) => sep.as_str(),
        (false, " ") if !space => "",
        (false, s) => s,
    };
    match cur.open_quote {
        Some(q) if c.kind != Kind::Option => {
            let body = match q {
                '\'' => bare.replace('\'', r"'\''"),
                _ => bare.chars().fold(String::new(), |mut s, ch| {
                    if matches!(ch, '"' | '\\' | '$' | '`') {
                        s.push('\\');
                    }
                    s.push(ch);
                    s
                }),
            };
            let open = if c.delete >= cur.raw.chars().count() { q.to_string() } else { String::new() };
            if is_dir { (format!("{open}{body}{SEP}"), 0) } else { (format!("{open}{body}{q}{suffix}"), 0) }
        }
        _ if matches!(c.kind, Kind::File | Kind::Folder) => (format!("{}{suffix}", parser::escape(bare)), 0),
        // Values from specs may be globs or `~/…`; only escape what would break the word.
        _ => (format!("{}{suffix}", parser::escape_minimal(bare)), 0),
    }
}

/// The variable name typed at the end of the word (`$HO`, `${HO`), and whether it's braced.
fn var_prefix(cur: &Token) -> Option<(&str, bool)> {
    if cur.open_quote == Some('\'') {
        return None;
    }
    let at = cur.raw.rfind('$')?;
    if cur.raw[..at].ends_with('\\') {
        return None;
    }
    let rest = &cur.raw[at + 1..];
    let (name, braced) = rest.strip_prefix('{').map_or((rest, false), |n| (n, true));
    // PowerShell's `$env:PATH`: its variables come named `env:…` (see shell/lig.ps1).
    let bare = name.get(..4).filter(|p| p.eq_ignore_ascii_case("env:")).map_or(name, |_| &name[4..]);
    bare.chars().all(|c| c.is_ascii_alphanumeric() || c == '_').then_some((name, braced))
}

/// Exported variables, with their value as the description: hidden for secret-looking names
/// and those matching `hide` (`hide_variable_values`).
fn variables(cx: &mut Cx<'_>, name: &str, braced: bool, hide: &[String]) {
    let close = if braced { "}" } else { "" };
    for (k, v) in cx.env.vars.iter() {
        let hidden = secret(k) || hide.iter().any(|p| glob(p, k));
        let meta = spec::Meta {
            names: vec![k.clone()],
            description: Some(if hidden { "••••••".into() } else { v.clone() }),
            insert_value: Some(format!("{k}{close}")),
            icon: Some(Icon::Variable),
            ..Default::default()
        };
        cx.push(&meta, Kind::Arg, "", name, name.chars().count());
    }
}

fn secret(name: &str) -> bool {
    let n = name.to_ascii_uppercase();
    // Short words only as a whole part of the name: `GITHUB_PAT`, not `PATH`; `DB_PWD`, not `OLDPWD`.
    let part = |w: &str| n != "PWD" && n.split('_').any(|p| p == w);
    ["TOKEN", "SECRET", "PASS", "KEY", "CREDENTIAL", "PRIVATE", "COOKIE"].iter().any(|w| n.contains(w))
        || ["PAT", "AUTH", "DSN", "JWT", "PWD"].iter().any(|w| part(w))
        || n.ends_with("_SESSION")
}

/// `*` and `?` wildcards, ignoring case: `GH_*` matches `GH_TOKEN`.
fn glob(pattern: &str, name: &str) -> bool {
    let (p, n): (Vec<char>, Vec<char>) =
        (pattern.to_ascii_uppercase().chars().collect(), name.to_ascii_uppercase().chars().collect());
    let (mut i, mut j, mut star, mut mark) = (0, 0, None, 0);
    while j < n.len() {
        if i < p.len() && (p[i] == '?' || p[i] == n[j]) {
            i += 1;
            j += 1;
        } else if i < p.len() && p[i] == '*' {
            star = Some(i);
            mark = j;
            i += 1;
        } else if let Some(s) = star {
            i = s + 1;
            mark += 1;
            j = mark;
        } else {
            return false;
        }
    }
    p[i..].iter().all(|&c| c == '*')
}

fn file_query(word: &Token) -> (&str, &str, usize) {
    let split = word.value.rfind(is_sep).map_or(0, |i| i + 1);
    let delete_from = word.raw.rfind(is_sep).map_or(0, |i| i + 1);
    (&word.value[..split], &word.value[split..], word.raw[delete_from..].chars().count())
}

fn file_dir(cwd: &Path, dir_part: &str) -> PathBuf {
    if let Some(rel) = dir_part.strip_prefix('~').filter(|r| r.starts_with(is_sep)).map(|r| &r[1..]) {
        dirs::home_dir().unwrap_or_default().join(rel)
    } else {
        // An absolute `dir_part` replaces the cwd.
        cwd.join(dir_part)
    }
}

// Deleted paths cannot be canonicalized through the filesystem.
fn normalize_path(path: &Path) -> PathBuf {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir if resolved.file_name().is_some_and(|name| name != "..") => {
                resolved.pop();
            }
            Component::ParentDir if resolved.has_root() => {}
            _ => resolved.push(component),
        }
    }
    resolved
}

/// The folder `dir_part` as typed: `src/`, `~/x/`, `/etc/`, or empty for `cwd`.
fn local_dir(cwd: &Path, dir_part: &str) -> Listing {
    let Ok(rd) = std::fs::read_dir(file_dir(cwd, dir_part)) else { return Arc::default() };
    Arc::new(
        rd.flatten()
            .take(5000)
            .map(|e| {
                let is_dir = std::fs::metadata(e.path()).map(|m| m.is_dir()).unwrap_or(false);
                (is_dir, e.file_name().to_string_lossy().into_owned())
            })
            .collect(),
    )
}

fn is_flag(t: &str) -> bool {
    t.len() > 1 && (t.starts_with('-') || is_switch(t))
}

/// A Windows switch: `/s`, `/?`, or just `/` being typed (`/Users/x` is a path).
fn is_switch(t: &str) -> bool {
    cfg!(windows) && t.starts_with('/') && !t[1..].contains(is_sep)
}

/// The command a word runs: `/usr/bin/git` → `git`; on Windows `C:\\Git\\git.EXE` → `git`.
fn basename(s: &str) -> &str {
    let name = s.rsplit(is_sep).next().unwrap_or(s);
    if cfg!(windows)
        && let Some((stem, ext)) = name.rsplit_once('.')
        && ["exe", "cmd", "bat", "com"].iter().any(|e| ext.eq_ignore_ascii_case(e))
    {
        return stem;
    }
    name
}

fn current_arg(node: &Subcommand, idx: usize) -> Option<Arc<Arg>> {
    node.args.get(idx).or_else(|| node.args.last().filter(|a| a.is_variadic)).cloned()
}

fn find_option(node: &Subcommand, persistent: &[Arc<Opt>], name: &str) -> Option<Arc<Opt>> {
    // Windows switches ignore case: `/S` is `/s`.
    let same = |n: &String| n == name || is_switch(name) && n.eq_ignore_ascii_case(name);
    node.options.iter().chain(persistent).find(|o| o.meta.names.iter().any(same)).cloned()
}

/// Returns the option a flag token refers to and whether its argument is
/// already part of the token (`--foo=bar`, `-ovalue`, `-abc`).
fn match_option(node: &Subcommand, persistent: &[Arc<Opt>], t: &str, d: &spec::Directives) -> Option<(Arc<Opt>, bool)> {
    if let Some(o) = find_option(node, persistent, t) {
        return Some((o, false));
    }
    if let Some((name, _)) = t.split_once('=')
        && let Some(o) = find_option(node, persistent, name)
    {
        return Some((o, true));
    }
    for sep in &d.option_arg_separators {
        if let Some((name, _)) = t.split_once(sep.as_str())
            && let Some(o) = find_option(node, persistent, name)
        {
            return Some((o, true));
        }
    }
    if t.starts_with('-') && !t.starts_with("--") && !d.flags_are_posix_noncompliant {
        let chars: Vec<char> = t[1..].chars().collect();
        let mut last = None;
        for (j, ch) in chars.iter().enumerate() {
            match find_option(node, persistent, &format!("-{ch}")) {
                Some(o) if o.takes_arg() => return Some((o, j + 1 < chars.len())),
                Some(o) => last = Some(o),
                None => break,
            }
        }
        return last.map(|o| (o, true));
    }
    None
}

/// 0 = exact, 1 = prefix; fuzzy, best first: 2 = a subsequence from the first character,
/// 3 = contained (`top` in `btop`), 4 = a subsequence anywhere. Smart-case.
pub fn match_tier(name: &str, query: &str, fuzzy: bool) -> Option<u8> {
    if query.is_empty() {
        return Some(1);
    }
    let sensitive = !is_switch(query) && query.chars().any(char::is_uppercase);
    let (n, q) =
        if sensitive { (name.to_string(), query.to_string()) } else { (name.to_lowercase(), query.to_lowercase()) };
    if n == q {
        return Some(0);
    }
    if n.starts_with(&q) {
        return Some(1);
    }
    // Fuzzy, after any leading dashes: `-v` doesn't make every option a match.
    let (n, q) = (n.trim_start_matches('-'), q.trim_start_matches('-'));
    if !fuzzy || q.chars().count() < 2 {
        return None;
    }
    let mut it = n.chars();
    if !q.chars().all(|qc| it.by_ref().any(|nc| nc == qc)) {
        return None;
    }
    Some(if n.chars().next() == q.chars().next() {
        2
    } else if n.contains(q) {
        3
    } else {
        4
    })
}

impl Engine {
    #[cfg(test)]
    fn insert_spec(&mut self, s: Subcommand) {
        self.specs.insert(s.meta.names[0].clone(), Some(Arc::new(s)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{arg, cmd, gen_fn, opt, sug};

    #[cfg(windows)]
    #[test]
    fn windows_parent_paths_and_command_names() {
        assert_eq!(parent_path(r"src\app\").as_deref(), Some(r"src\"));
        assert_eq!(parent_path(r"C:\"), None);
        assert_eq!(parent_path("").as_deref(), Some(r"..\"));
        assert_eq!(basename(r"C:\Program Files\Git\cmd\git.EXE"), "git");
        assert!(is_sep('\\') && is_sep('/'));
    }

    #[test]
    fn a_shorter_word_answer_stands_in_only_within_the_word() {
        let now = Instant::now();
        let answers: Vec<(Instant, ShellAnswer)> = ["leech ", "leech host:", "leech host:dir"]
            .into_iter()
            .map(|l| (now, Arc::new((l.to_string(), vec![]))))
            .collect();
        let line = |l: &str| stand_in(&answers, l).map(|(_, a)| a.0.clone());
        assert_eq!(line("leech host:dirt").as_deref(), Some("leech host:dir"));
        assert_eq!(line("leech host:x").as_deref(), Some("leech host:"));
        assert_eq!(line("leech ho").as_deref(), Some("leech "));
        // Past a separator the shell would list somewhere else.
        assert_eq!(line("leech host:dir/a"), None);
        assert_eq!(line("leech host:dir b"), None);
        // The line itself is not a stand-in for itself.
        assert_eq!(line("leech host:"), None);
    }

    fn tool() -> Subcommand {
        cmd("tool", "")
            .opts([
                opt("-v, --verbose", "Loud").persistent(),
                opt("--color", "").eq().arg(arg("when").suggest(&["always", "never", "auto"])),
                opt("-o, --output", "").arg(arg("file").files()),
            ])
            .subs([
                cmd("build, b", "Build it").arg(arg("target").generator(gen_fn("test:targets", |cx| {
                    let out = cx.run(&["printf", "alpha\nbeta\n"]).unwrap_or_default();
                    out.lines().map(|l| sug(l).desc("from gen")).collect()
                }))),
                cmd("bench", ""),
                cmd("commit", "").opt(opt("-m", "").insert("-m '{cursor}'").arg(arg("msg"))),
                cmd("hidden-cmd", "").hidden(),
                cmd("run", "").arg(arg("cmd").command()),
                cmd("edit", "").opt(opt("--force", "")).arg(arg("file").files()),
            ])
    }

    fn engine() -> (Engine, ShellEnv) {
        let dir =
            std::env::temp_dir().join(format!("lig-test-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(dir.join("specs")).unwrap();
        std::fs::create_dir_all(dir.join("work/sub dir")).unwrap();
        std::fs::write(dir.join("work/file.txt"), "").unwrap();
        std::fs::write(
            dir.join("specs/mytool.toml"),
            "name = \"mytool\"\n[[subcommands]]\nname = [\"hello\", \"hi\"]\ndescription = \"Say hello\"\n[[subcommands.args]]\nname = \"who\"\nsuggestions = [\"world\", \"you\"]\n",
        )
        .unwrap();
        let cfg = Behavior { help_parsing: false, insert_space: true, ..Behavior::default() };
        let mut e = Engine::new(Store::with_dirs(vec![dir.join("specs")]), cfg);
        e.insert_spec(tool());
        (e, ShellEnv { cwd: dir.join("work"), ..Default::default() })
    }

    fn labels(e: &mut Engine, env: &ShellEnv, line: &str) -> Vec<(String, String, usize)> {
        e.complete(line, env, true, false).items.into_iter().map(|s| (s.label, s.insert, s.delete)).collect()
    }

    #[test]
    fn a_typed_dot_offers_the_folder_itself_first() {
        let (mut e, env) = engine();
        e.insert_spec(cmd("edit", "").arg(arg("path").files()));
        // Without hidden entries `.` is all there is, exactly what's typed: no popup, Enter runs it.
        assert!(labels(&mut e, &env, "edit .").is_empty());
        std::fs::create_dir_all(env.cwd.join(".hidden")).unwrap();
        // With them, `.` comes first (Enter on the complete word runs `edit .`), hidden ones next.
        let r = labels(&mut e, &env, "edit .");
        assert_eq!(r[0], (".".to_string(), ".".to_string(), 1));
        assert!(r[1].0.starts_with(".hidden"), "{r:?}");
        assert!(labels(&mut e, &env, "edit ..").is_empty());
        // Before anything is typed, Enter picks a real entry: no `.` there.
        assert!(!labels(&mut e, &env, "edit ").iter().any(|s| s.0 == "."));
    }

    #[test]
    fn show_hidden_files_lists_dot_entries_without_a_dot_prefix() {
        let dir = std::env::temp_dir().join(format!(
            "lig-test-hidden-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("work")).unwrap();
        std::fs::write(dir.join("work/.secret"), "").unwrap();
        std::fs::write(dir.join("work/visible.txt"), "").unwrap();
        let cfg = Behavior { show_hidden_files: true, ..Behavior::default() };
        let mut e = Engine::new(Store::with_dirs(vec![dir.join("specs")]), cfg);
        e.insert_spec(cmd("edit", "").arg(arg("path").files()));
        let env = ShellEnv { cwd: dir.join("work"), ..Default::default() };
        let r = labels(&mut e, &env, "edit ");
        assert!(r.iter().any(|s| s.0 == ".secret"), "{r:?}");
        assert!(r.iter().any(|s| s.0 == "visible.txt"), "{r:?}");
        // Folders, then files; each with its dot entries last.
        std::fs::create_dir_all(dir.join("work/.config")).unwrap();
        std::fs::create_dir_all(dir.join("work/src")).unwrap();
        let r: Vec<String> =
            labels(&mut e, &env, "edit ").into_iter().map(|s| s.0).filter(|l| l != "." && l != "..").collect();
        let at = |l: &str| r.iter().position(|x| *x == l.replace('/', &SEP.to_string())).unwrap();
        assert!(
            at("src/") < at(".config/") && at(".config/") < at("visible.txt") && at("visible.txt") < at(".secret"),
            "{r:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hidden_files_stay_hidden_by_default() {
        let (mut e, env) = engine();
        e.insert_spec(cmd("edit", "").arg(arg("path").files()));
        std::fs::write(env.cwd.join(".secret"), "").unwrap();
        let r = labels(&mut e, &env, "edit ");
        assert!(!r.iter().any(|s| s.0.starts_with('.')), "{r:?}");
    }

    #[test]
    fn path_commands_show_their_user_spec_description() {
        let (mut e, mut env) = engine();
        let bin = env.cwd.parent().unwrap().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        for name in ["mytool", "plain"] {
            let file = bin.join(if cfg!(windows) { format!("{name}.bat") } else { name.to_string() });
            std::fs::write(&file, "").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let specs = env.cwd.parent().unwrap().join("specs");
        std::fs::write(specs.join("mytool.toml"), "name = \"mytool\"\ndescription = \"Deploy the app\"\n").unwrap();
        env.path = Some(bin.display().to_string());
        let described = |e: &mut Engine, line: &str| -> Vec<(String, String)> {
            e.complete(line, &env, true, true).items.into_iter().map(|s| (s.label, s.description)).collect()
        };
        assert_eq!(described(&mut e, "mytoo"), [("mytool".to_string(), "Deploy the app".to_string())]);
        assert_eq!(described(&mut e, "plai"), [("plain".to_string(), String::new())]);
    }

    #[test]
    fn powershell_cmdlets_and_env_variables() {
        let (mut e, mut env) = engine();
        // Any case finds the cmdlet's spec, and an alias leads to it.
        assert!(labels(&mut e, &env, "Get-ChildItem -Rec").iter().any(|r| r.0 == "-Recurse"));
        assert!(labels(&mut e, &env, "get-childitem -rec").iter().any(|r| r.0 == "-Recurse"));
        env.aliases = Arc::new([("gci".to_string(), "Get-ChildItem".to_string())].into_iter().collect());
        assert!(labels(&mut e, &env, "gci -Fi").iter().any(|r| r.0 == "-File"));
        env.vars = Arc::new(vec![("env:PATH".into(), "C:\\bin".into()), ("PSHOME".into(), "C:\\ps".into())]);
        let r = labels(&mut e, &env, "echo $env:PA");
        assert_eq!(r, [("env:PATH".to_string(), "env:PATH".to_string(), 6)]);
        assert_eq!(labels(&mut e, &env, "echo $PSH")[0].0, "PSHOME");
    }

    #[cfg(windows)]
    #[test]
    fn windows_switches() {
        let (mut e, env) = engine();
        let r = labels(&mut e, &env, "dir /");
        assert!(r.iter().any(|r| r.0 == "/s"), "{r:?}");
        assert!(labels(&mut e, &env, "DIR /S").iter().any(|r| r.0 == "/s"));
        // A used switch isn't offered again; the value of `/t:` is.
        assert!(!labels(&mut e, &env, "dir /s /").iter().any(|r| r.0 == "/s"));
        assert!(labels(&mut e, &env, "shutdown /t:").iter().any(|r| r.0 == "60"));
    }

    #[cfg(unix)]
    #[test]
    fn the_shells_completions_fill_in_for_commands_without_a_spec() {
        use std::os::unix::fs::PermissionsExt;
        let (mut e, mut env) = engine();
        // Prints what `fish --no-config -c 'complete -C $argv[1]' -- <line>` would, line included.
        let fish = env.cwd.parent().unwrap().join("bin/fish");
        std::fs::create_dir_all(fish.parent().unwrap()).unwrap();
        std::fs::write(&fish, "#!/bin/sh\nshift 4\nprintf 'start\\tStart units\\nstop\\tfor %s\\nsrc/\\n' \"$1\"\n")
            .unwrap();
        std::fs::set_permissions(&fish, std::fs::Permissions::from_mode(0o755)).unwrap();
        env.shell = Some(fish);
        let found = |e: &mut Engine, line| {
            e.complete(line, &env, true, false).items.into_iter().map(|s| (s.label, s.description)).collect::<Vec<_>>()
        };
        // Off by default.
        assert!(found(&mut e, "nospec s").is_empty());
        e.cfg.completers = vec!["shell".into()];
        let items = found(&mut e, "nospec s");
        assert!(items.contains(&("start".into(), "Start units".into())), "{items:?}");
        assert!(items.contains(&("stop".into(), "for nospec s".into())), "{items:?}");
        let src = e.complete("nospec s", &env, true, false).items.into_iter().find(|s| s.label == "src/").unwrap();
        assert_eq!(src.insert, "src/");
        // A command with a spec keeps it.
        assert!(found(&mut e, "tool b").iter().any(|(l, _)| l == "build"));
    }

    #[test]
    fn argc_answers_are_read_as_argc_prints_them() {
        let a = argc_answer("build\t/color:yellow\tBuild it\ndocs/\0\t/color:blue\nplain\n");
        assert_eq!(
            a.items,
            [
                ("build".into(), "Build it".into(), false),
                ("docs/".into(), "".into(), true),
                ("plain".into(), "".into(), false)
            ]
        );
        assert_eq!(a.paths, None);
        let a = argc_answer("__argc_prefix=key=\nvalue\t/color:default\n__argc_value=dir\n");
        assert_eq!(a.items, [("key=value".into(), "".into(), false)]);
        assert_eq!(a.paths, Some(true));
        assert_eq!(argc_answer("__argc_value=file:.toml\n").paths, Some(false));
    }

    #[cfg(unix)]
    #[test]
    fn argc_answers_for_the_commands_it_has_a_script_for() {
        use std::os::unix::fs::PermissionsExt;
        let (mut e, mut env) = engine();
        let root = env.cwd.parent().unwrap().join("argc");
        std::fs::create_dir_all(root.join("bin")).unwrap();
        std::fs::create_dir_all(root.join("completions")).unwrap();
        std::fs::write(root.join("completions/argctool.sh"), "").unwrap();
        // Prints what `argc --argc-compgen generic '' <words>` would, the words included.
        let argc = root.join("bin/argc");
        std::fs::write(&argc, "#!/bin/sh\nshift 3\nprintf 'deploy\\t/color:green\\tfor %s\\n' \"$*\"\n").unwrap();
        std::fs::set_permissions(&argc, std::fs::Permissions::from_mode(0o755)).unwrap();
        env.path = Some(format!("{}:/usr/bin:/bin", root.join("bin").display()));
        env.vars = Arc::new(vec![("ARGC_COMPLETIONS_PATH".into(), root.join("completions").display().to_string())]);
        e.cfg.completers = vec!["argc".into()];
        let items = e.complete("argctool d", &env, true, false).items;
        assert_eq!(items.len(), 1, "{:?}", items.iter().map(|s| &s.label).collect::<Vec<_>>());
        assert_eq!((items[0].label.as_str(), items[0].description.as_str()), ("deploy", "for argctool d"));
        // No script for it: argc isn't asked.
        assert!(e.complete("otherthing d", &env, true, false).items.is_empty());
    }

    #[test]
    fn a_loaded_spec_and_ours_list_each_option_once() {
        let (mut e, env) = engine();
        e.insert_spec(cmd("gnu", "").opts([opt("-r, --recursive", "Copy folders"), opt("--debug", "")]));
        let mut ours = cmd("mine", "").opts([opt("-r", "Recursive"), opt("-x", "Ours only")]);
        ours.load_spec = Some(LoadSpec::Name("gnu".into()));
        e.insert_spec(ours);
        let labels: Vec<String> = labels(&mut e, &env, "mine -").into_iter().map(|r| r.0).collect();
        assert_eq!(labels.iter().filter(|l| l.contains("-r")).count(), 1, "{labels:?}");
        assert!(labels.contains(&"-r, --recursive".into()) && labels.contains(&"-x".into()), "{labels:?}");
    }

    #[test]
    fn a_specs_own_arguments_win_over_loaded_ones() {
        let (mut e, env) = engine();
        e.insert_spec(cmd("helped", "").opt(opt("-o, --output", "Output file")).arg(arg("inputs")));
        let mut ours = cmd("mine", "").arg(arg("file").files());
        ours.load_spec = Some(LoadSpec::Name("helped".into()));
        e.insert_spec(ours);
        e.insert_spec(cmd("bare", "").load("helped"));
        let names = |e: &mut Engine, line| labels(e, &env, line).into_iter().map(|r| r.0).collect::<Vec<_>>();
        let mine = names(&mut e, "mine ");
        assert!(mine.contains(&"file.txt".into()) && mine.contains(&"-o, --output".into()), "{mine:?}");
        // Without arguments of its own, the loaded spec's stay.
        assert!(!names(&mut e, "bare ").contains(&"file.txt".into()));
    }

    #[test]
    fn options_wait_for_a_dash_where_configured() {
        let (mut e, env) = engine();
        e.insert_spec(cmd("ls", "").opt(opt("-l", "Long")).arg(arg("path").files()));
        let names = |e: &mut Engine, line| labels(e, &env, line).into_iter().map(|r| r.0).collect::<Vec<_>>();
        let r = names(&mut e, "ls ");
        assert!(r.contains(&"file.txt".into()) && !r.contains(&"-l".into()), "{r:?}");
        assert_eq!(names(&mut e, "ls -"), ["-l"]);
        // Other commands keep their options next to their files; "*" is every command.
        assert!(names(&mut e, "tool edit ").contains(&"--force".into()));
        e.cfg.options_after_dash = vec!["*".into()];
        assert!(!names(&mut e, "tool edit ").contains(&"--force".into()));
        assert_eq!(names(&mut e, "tool edit --f"), ["--force"]);
    }

    #[test]
    fn an_alias_with_a_user_spec_keeps_it() {
        let (mut e, mut env) = engine();
        e.insert_spec(cmd("eza", "").opt(opt("--icons", "")));
        env.aliases = Arc::new(HashMap::from([("mytool".into(), "eza".into()), ("e".into(), "eza".into())]));
        // mytool.toml is the user's: `mytool` completes from it, not as the eza it runs.
        assert!(labels(&mut e, &env, "mytool h")[0].0.starts_with("hello"));
        assert!(labels(&mut e, &env, "mytool --i").is_empty());
        // Without a spec of its own, an alias completes as what it runs.
        assert_eq!(labels(&mut e, &env, "e --i")[0].0, "--icons");
    }

    #[test]
    fn subcommands_and_aliases() {
        let (mut e, env) = engine();
        let r = labels(&mut e, &env, "tool b");
        assert_eq!(r[0], ("build".into(), "build ".into(), 1));
        assert_eq!(r[1].0, "bench");
        assert!(!labels(&mut e, &env, "tool ").iter().any(|r| r.0 == "hidden-cmd"));
        assert_eq!(labels(&mut e, &env, "tool hidden-c").len(), 0);
    }

    #[test]
    fn completion_names_its_command() {
        let (mut e, mut env) = engine();
        env.aliases = Arc::new([("t".to_string(), "tool b".to_string())].into_iter().collect());
        assert_eq!(e.complete("tool b", &env, false, false).command, "tool");
        assert_eq!(e.complete("/usr/bin/tool ", &env, false, false).command, "tool");
        // An alias is reported as the command it expands to.
        assert_eq!(e.complete("t ", &env, false, false).command, "tool");
        // A command name being typed belongs to no command yet.
        assert_eq!(e.complete("to", &env, false, true).command, "");
    }

    #[test]
    fn fuzzy_matches_anywhere_best_first() {
        assert_eq!(match_tier("git-checkout", "gco", true), Some(2));
        assert_eq!(match_tier("btop", "top", true), Some(3));
        assert_eq!(match_tier("xtxoxp", "top", true), Some(4));
        assert_eq!(match_tier("--no-verify", "-ver", true), Some(3));
        assert_eq!(match_tier("btop", "top", false), None);
        assert_eq!(match_tier("btop", "t", true), None);
        assert_eq!(match_tier("btop", "pot", true), None);
        let (mut e, env) = engine();
        e.insert_spec(cmd("pick", "").arg(arg("x").suggest(&["xtxoxp", "btop", "taxoxp", "other"])));
        let r: Vec<String> = labels(&mut e, &env, "pick top").into_iter().map(|s| s.0).collect();
        assert_eq!(r, ["taxoxp", "btop", "xtxoxp"]);
        // Fuzzy only when nothing starts with what's typed.
        let r: Vec<String> = labels(&mut e, &env, "pick ot").into_iter().map(|s| s.0).collect();
        assert_eq!(r, ["other"]);
        e.insert_spec(cmd("edit", "").arg(arg("path").files()));
        std::fs::create_dir_all(env.cwd.join("conf/btop")).unwrap();
        let r: Vec<String> = labels(&mut e, &env, "edit conf/top").into_iter().map(|s| s.0).collect();
        assert_eq!(r, [format!("btop{SEP}")]);
    }

    #[test]
    fn variables() {
        let (mut e, mut env) = engine();
        env.vars = Arc::new(vec![
            ("HOME".into(), "/home/me".into()),
            ("HOSTNAME".into(), "box".into()),
            ("GITHUB_TOKEN".into(), "ghp_x".into()),
        ]);
        let r = labels(&mut e, &env, "echo $HO");
        assert_eq!(r, vec![("HOME".into(), "HOME".into(), 2), ("HOSTNAME".into(), "HOSTNAME".into(), 2)]);
        assert_eq!(labels(&mut e, &env, "cd \"${HO")[0], ("HOME".into(), "HOME}".into(), 2));
        assert_eq!(labels(&mut e, &env, "ls $HOME/$HOS")[0].0, "HOSTNAME");
        assert!(labels(&mut e, &env, "echo '$HO").is_empty());
        assert!(labels(&mut e, &env, "echo \\$HO").is_empty());
        let c = e.complete("echo $GIT", &env, true, false);
        assert_eq!(c.items[0].description, "••••••");
    }

    #[test]
    fn secret_looking_values_stay_hidden() {
        for name in
            ["GH_TOKEN", "GITHUB_PAT", "DB_PWD", "SENTRY_DSN", "NPM_AUTH", "API_JWT", "AWS_SESSION", "DB_PASSWORD"]
        {
            assert!(secret(name), "{name}");
        }
        for name in ["PATH", "PWD", "OLDPWD", "GIT_AUTHOR_NAME", "XDG_SESSION_TYPE", "HOME", "EDITOR"] {
            assert!(!secret(name), "{name}");
        }
        let (mut e, mut env) = engine();
        env.vars =
            Arc::new(vec![("DATABASE_URL".into(), "postgres://a:pw@db".into()), ("EDITOR".into(), "vim".into())]);
        assert_eq!(e.complete("echo $DATA", &env, true, false).items[0].description, "postgres://a:pw@db");
        e.cfg.hide_variable_values = vec!["database_*".into()];
        assert_eq!(e.complete("echo $DATA", &env, true, false).items[0].description, "••••••");
        assert_eq!(e.complete("echo $EDI", &env, true, false).items[0].description, "vim");
        e.cfg.hide_variable_values = vec!["*".into()];
        assert_eq!(e.complete("echo $EDI", &env, true, false).items[0].description, "••••••");
    }

    #[test]
    fn globs() {
        assert!(glob("GH_*", "GH_TOKEN") && glob("*_url", "DATABASE_URL") && glob("*", "X") && glob("A?C", "abc"));
        assert!(glob("*_KEY_*", "MY_KEY_ID") && glob("**", ""));
        assert!(!glob("GH_*", "GITHUB_TOKEN") && !glob("*_URL", "URLS") && !glob("A?C", "AC"));
    }

    // POSIX paths and quoting; Windows has its own tests.
    #[cfg(unix)]
    #[test]
    fn options_args_and_generators() {
        let (mut e, env) = engine();
        let r = labels(&mut e, &env, "tool --c");
        assert_eq!(r, vec![("--color".into(), "--color=".into(), 3)]);
        let r = labels(&mut e, &env, "tool --color=a");
        assert_eq!(r, vec![("always".into(), "always ".into(), 1), ("auto".into(), "auto ".into(), 1)]);
        let r = labels(&mut e, &env, "tool build -");
        assert!(r.iter().any(|x| x.0 == "-v, --verbose"));
        let r = labels(&mut e, &env, "tool -v build ");
        assert_eq!(r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), ["alpha", "beta"]);
        let c = e.complete("tool commit -", &env, true, false);
        assert_eq!((c.items[0].insert.as_str(), c.items[0].back), ("-m ''", 1));
    }

    // POSIX paths and quoting; Windows has its own tests.
    #[cfg(unix)]
    #[test]
    fn files_and_option_args() {
        let (mut e, env) = engine();
        let r = labels(&mut e, &env, "tool -o ");
        assert_eq!(
            r,
            vec![
                (".".into(), ".".into(), 0),
                ("sub dir/".into(), "sub\\ dir/".into(), 0),
                ("file.txt".into(), "file.txt ".into(), 0)
            ]
        );
        assert_eq!(labels(&mut e, &env, "tool edit ")[0].0, ".");
        assert!(labels(&mut e, &env, "tool -o .").is_empty());
        e.insert_spec(cmd("view", "").arg(arg("file").files()));
        assert!(labels(&mut e, &env, "view ").iter().all(|r| r.0 != "."));
        let r = labels(&mut e, &env, "tool -o \"su");
        assert_eq!(r, vec![("sub dir/".into(), "\"sub dir/".into(), 3)]);
    }

    // POSIX paths and quoting; Windows has its own tests.
    #[cfg(unix)]
    #[test]
    fn generators_are_deferred() {
        let (mut e, env) = engine();
        let c = e.complete("tool build ", &env, false, false);
        assert!(c.incomplete && c.items.is_empty());
        assert_eq!(c.loading.as_deref(), Some("Loading suggestions"));
        assert_eq!(e.complete("tool build ", &env, true, false).items.len(), 2);
        let c = e.complete("tool build a", &env, false, false);
        assert!(!c.incomplete);
        assert_eq!(c.items[0].label, "alpha");
    }

    #[cfg(unix)]
    #[test]
    fn values_after_an_option_and_its_separator() {
        let (mut e, env) = engine();
        e.insert_spec(cmd("deploy", "").opts([
            opt("--out", "").eq().arg(arg("file").files()),
            opt("--define", "").eq().arg(arg("kv").suggest(&["FOO=bar"])),
        ]));
        assert_eq!(labels(&mut e, &env, "deploy --out=su"), [("sub dir/".into(), "sub\\ dir/".into(), 2)]);
        assert_eq!(labels(&mut e, &env, "deploy --out=sub\\ dir/"), []);
        assert_eq!(labels(&mut e, &env, "deploy --define=FOO=b"), [("FOO=bar".into(), "FOO=bar ".into(), 5)]);
    }

    #[test]
    fn a_multibyte_query_term_or_trigger() {
        let (mut e, env) = engine();
        let g = gen_fn("test:arrow", |_| vec![sug("one")]).query_after("→").trigger(Trigger::Chars("→".into()));
        e.insert_spec(cmd("arrow", "").arg(arg("v").generator(g)));
        assert_eq!(labels(&mut e, &env, "arrow x→o"), [("one".into(), "one ".into(), 1)]);
    }

    #[test]
    fn user_toml_spec_and_nested_commands() {
        let (mut e, env) = engine();
        let r = labels(&mut e, &env, "mytool h");
        assert_eq!(r, vec![("hello".into(), "hello ".into(), 1)]);
        let r = labels(&mut e, &env, "mytool hi w");
        assert_eq!(r, vec![("world".into(), "world ".into(), 1)]);
        let r = labels(&mut e, &env, "tool run mytool he");
        assert_eq!(r[0].0, "hello");
    }

    #[test]
    fn every_embedded_spec_loads() {
        let names: Vec<&str> = specs::FIG.names().collect();
        assert!(names.len() > 700, "only {} specs", names.len());
        for n in names {
            assert!(specs::FIG.load(n).is_some_and(|s| !s.meta.names.is_empty()), "{n}");
        }
    }

    #[test]
    fn converted_and_merged_specs() {
        let (mut e, env) = engine();
        assert_eq!(labels(&mut e, &env, "brew ins")[0].0, "install");
        assert!(labels(&mut e, &env, "aws s3 ").iter().any(|r| r.0 == "cp"));
        assert!(!labels(&mut e, &env, "heroku ").is_empty());
        let r = labels(&mut e, &env, "git rebase --");
        assert!(r.iter().any(|x| x.0 == "--autosquash"));
        assert!(r.iter().any(|x| x.0 == "--keep-base"), "{r:?}");
    }

    #[test]
    fn an_exact_match_comes_first() {
        let (mut e, mut env) = engine();
        // An alias ranks above a shell function, but `cl` is what's typed (#73).
        env.aliases = Arc::new(HashMap::from([("clx".to_string(), "ls".to_string())]));
        env.functions = Arc::new(vec!["cl".to_string()]);
        let r: Vec<String> = e.complete("cl", &env, true, true).items.into_iter().map(|s| s.label).collect();
        assert_eq!(r.first().map(String::as_str), Some("cl"), "{r:?}");
        assert!(r.iter().any(|x| x == "clx"), "{r:?}");
    }

    #[test]
    fn aliases_functions_and_ranking() {
        let (mut e, mut env) = engine();
        env.aliases = Arc::new(HashMap::from([
            ("t".to_string(), "tool -v".to_string()),
            ("loop".to_string(), "loop x".to_string()),
        ]));
        env.functions = Arc::new(vec!["toolfn".to_string()]);
        env.builtins = Arc::new(vec!["exit".to_string()]);
        assert!(labels(&mut e, &env, "exi").is_empty());
        assert_eq!(e.complete("exi", &env, true, true).items[0].label, "exit");
        assert!(labels(&mut e, &env, "sudo exi").is_empty());
        assert!(labels(&mut e, &env, "sudo -u root exi").is_empty());
        assert_eq!(e.complete("sudo exi", &env, true, true).items[0].label, "exit");
        let r = labels(&mut e, &env, "t b");
        assert_eq!(r[0].0, "build");
        assert!(!labels(&mut e, &env, "t build -").iter().any(|x| x.0 == "-v, --verbose"));
        assert!(labels(&mut e, &env, "loop ").is_empty());
        let r: Vec<String> = e.complete("t", &env, true, true).items.into_iter().map(|s| s.label).collect();
        assert!(r.iter().any(|x| x == "t") && r.iter().any(|x| x == "toolfn"));
        let r = labels(&mut e, &env, "mytool hello ");
        assert_eq!(r[0].0, "world");
        let r = labels(&mut e, &env, "tool edit ");
        let opt = r.iter().position(|x| x.0 == "--force").unwrap();
        let file = r.iter().position(|x| x.0 == "file.txt").unwrap();
        assert!(opt < file, "{r:?}");
    }

    // POSIX paths and quoting; Windows has its own tests.
    #[cfg(unix)]
    #[test]
    fn files_first_for_commands_that_open_them() {
        let (mut e, env) = engine();
        let mut file_arg = arg("file").variadic();
        file_arg.template = vec![Template::Filepaths, Template::Folders];
        e.insert_spec(cmd("nvim", "").opts([opt("-R", "Read-only")]).arg(file_arg.clone()));
        e.insert_spec(cmd("java", "").opts([opt("-jar", "Run a jar")]).arg(file_arg));
        let r = labels(&mut e, &env, "nvim ");
        let kinds: Vec<&str> = r.iter().map(|x| x.0.as_str()).collect();
        assert_eq!(kinds, ["sub dir/", "file.txt", "-R"]);
        assert!(labels(&mut e, &env, "sudo nvim ").first().is_some_and(|x| x.0 == "sub dir/"));
        assert_eq!(labels(&mut e, &env, "java ")[0].0, "-jar");
    }

    // POSIX paths and quoting; Windows has its own tests.
    #[cfg(unix)]
    #[test]
    fn no_space_after_completion_by_default() {
        let (_, env) = engine();
        let dir = env.cwd.parent().unwrap().join("specs");
        let mut e = Engine::new(Store::with_dirs(vec![dir]), Behavior { help_parsing: false, ..Behavior::default() });
        e.insert_spec(tool());
        let r = labels(&mut e, &env, "tool b");
        assert_eq!(r[0], ("build".into(), "build".into(), 1));
        assert_eq!(labels(&mut e, &env, "tool build --verb")[0].1, "--verbose");
        assert_eq!(labels(&mut e, &env, "tool --out")[0].1, "--output");
        assert_eq!(labels(&mut e, &env, "tool --c")[0].1, "--color=");
        assert!(labels(&mut e, &env, "tool -o").is_empty());
        assert!(labels(&mut e, &env, "tool bench").is_empty());
        assert_eq!(labels(&mut e, &env, "tool -o su")[0].1, "sub\\ dir/");
        assert_eq!(labels(&mut e, &env, "tool -o \"fi")[0].1, "\"file.txt\"");
    }

    // POSIX paths and quoting; Windows has its own tests.
    #[cfg(unix)]
    #[test]
    fn enter_item_on_top_of_folders() {
        let (mut e, env) = engine();
        e.insert_spec(cmd("go-to", "").arg(arg("dir").folders()));
        let c = e.complete("go-to sub\\ dir/", &env, true, false);
        assert_eq!(c.items[0].kind, Kind::Execute);
        assert_eq!(c.items[0].label, "Enter");
        assert_eq!(c.items[0].description, "Run `go-to sub\\ dir/`");
        assert_eq!((c.items[1].kind, c.items[1].insert.as_str(), c.items[1].delete), (Kind::Back, "", 9));
        let c = e.complete("go-to ", &env, true, false);
        assert_eq!((c.items[0].kind, c.items[0].insert.as_str()), (Kind::Back, "../"));
        assert!(e.complete("go-to su", &env, true, false).items.iter().all(|s| s.kind != Kind::Execute));
        assert!(e.complete("tool -o sub\\ dir/", &env, true, false).items.iter().all(|s| s.kind != Kind::Execute));
    }

    #[cfg(unix)]
    #[test]
    fn zoxide_comes_after_local_folders_and_paths_get_enter_and_back() {
        let (mut e, env) = engine();
        let frecent = spec::gen_fn("zoxide:dirs", |_| vec![spec::sug("~/far/away")]).unfiltered();
        e.insert_spec(cmd("jump", "").arg(arg("dir").folders().generator(frecent)));
        let c = e.complete("jump ", &env, true, false).items;
        let names: Vec<&str> = c.iter().map(|s| s.label.as_str()).collect();
        // Like `z` itself, a folder here comes before a frecent one; no Back next to them.
        assert_eq!(names, ["sub dir/", "~/far/away"]);
        let c = e.complete("jump sub\\ dir/", &env, true, false).items;
        assert_eq!((c[0].kind, c[1].kind), (Kind::Execute, Kind::Back), "{c:?}");
    }

    // POSIX paths and quoting; Windows has its own tests.
    #[cfg(unix)]
    #[test]
    fn parent_paths() {
        assert_eq!(parent_path("src/app/").as_deref(), Some("src/"));
        assert_eq!(parent_path("src/").as_deref(), Some(""));
        assert_eq!(parent_path("").as_deref(), Some("../"));
        assert_eq!(parent_path("../").as_deref(), Some("../../"));
        assert_eq!(parent_path("~/").as_deref(), Some("~/../"));
        assert_eq!(parent_path("/usr/lib/").as_deref(), Some("/usr/"));
        assert_eq!(parent_path("/usr/").as_deref(), Some("/"));
        assert_eq!(parent_path("/"), None);
        assert_eq!(parent_path("my\\ dir/sub/").as_deref(), Some("my\\ dir/"));
    }

    #[test]
    fn builtin_git() {
        let (mut e, env) = engine();
        let r = labels(&mut e, &env, "git chec");
        assert_eq!(r[0].0, "checkout");
        let r = labels(&mut e, &env, "sudo git commit --am");
        assert_eq!(r[0].0, "--amend");
    }

    #[cfg(unix)]
    #[test]
    fn git_add_badges_keep_paths_and_aggregate_folders() {
        use GitChange::{Added, Deleted, Modified};

        let worktree = |change| Some(GitStatus::new(change, false));
        let staged = |change| Some(GitStatus::new(change, true));

        struct TestRepo(PathBuf);
        impl Drop for TestRepo {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let (mut e, mut env) = engine();
        e.cfg.git_status_badges = true;
        let path = env.cwd.join("git-add-test");
        std::fs::create_dir(&path).unwrap();
        let repo = TestRepo(path);
        let cwd = &repo.0;
        let git = |args: &[&str]| {
            let result = std::process::Command::new("git")
                .current_dir(cwd)
                .args([
                    "-c",
                    "user.name=Lig Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "core.hooksPath=.git/no-hooks",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(result.status.success(), "{args:?}: {}", String::from_utf8_lossy(&result.stderr));
        };
        let write = |path: &str, content| std::fs::write(cwd.join(path), content).unwrap();
        git(&["init", "-q"]);
        for dir in ["sub", "gone", "new", "move-from", "move-to"] {
            std::fs::create_dir(cwd.join(dir)).unwrap();
        }
        write("sub/modify.txt", "old");
        write("gone/delete me.txt", "old");
        write("clean.txt", "old");
        write("rename.txt", "rename source");
        write("move-from/only.txt", "cross-directory rename source");
        write("recreated.txt", "removed and recreated file");
        write("swap", "old");
        git(&["add", "."]);
        git(&["commit", "-qm", "Initial", "--no-gpg-sign"]);
        git(&["mv", "rename.txt", "renamed.txt"]);
        git(&["mv", "move-from/only.txt", "move-to/relocated.txt"]);
        write("renamed.txt", "updated after rename");
        git(&["rm", "--cached", "recreated.txt"]);
        write("recreated.txt", "untracked replacement");
        write("sub/modify.txt", "updated");
        write("sub/new.txt", "new");
        write("new/new.txt", "new");
        write("new/staged.txt", "staged alongside an untracked file");
        std::fs::remove_file(cwd.join("swap")).unwrap();
        std::fs::create_dir(cwd.join("swap")).unwrap();
        write("swap/child.txt", "replacement");
        let unusual = "new \"x\" -> y.txt";
        write(unusual, "new");
        write("staged.txt", "staged");
        git(&["add", "staged.txt", "sub/modify.txt", "new/staged.txt"]);
        write("unsafe\u{7}.txt", "new");
        git(&["init", "-q", "embedded"]);
        write("embedded/README", "nested repository");
        git(&["-C", "embedded", "add", "README"]);
        git(&["-C", "embedded", "commit", "-qm", "Initial", "--no-gpg-sign"]);
        std::fs::remove_dir_all(cwd.join("gone")).unwrap();

        env.cwd = cwd.to_owned();
        let items = e.complete("git add ", &env, true, false).items;
        let by_name = |name| items.iter().find(|s| s.label == name).unwrap();
        for (name, kind, status) in [
            ("sub/", Kind::Folder, worktree(Modified)),
            ("new/", Kind::Folder, worktree(Added)),
            ("embedded/", Kind::Folder, worktree(Added)),
            ("gone/", Kind::Folder, worktree(Deleted)),
            ("gone/delete me.txt", Kind::File, worktree(Deleted)),
            ("swap", Kind::File, worktree(Deleted)),
            ("swap/", Kind::Folder, worktree(Added)),
            ("renamed.txt", Kind::File, worktree(Modified)),
            ("recreated.txt", Kind::File, worktree(Added)),
            ("move-from/", Kind::Folder, staged(Deleted)),
            ("move-to/", Kind::Folder, staged(Modified)),
            (unusual, Kind::File, worktree(Added)),
            ("staged.txt", Kind::File, staged(Added)),
            ("clean.txt", Kind::File, None),
        ] {
            let item = by_name(name);
            assert_eq!((item.kind, item.git_status), (kind, status), "{item:?}");
            assert_eq!(items.iter().filter(|s| s.label == name).count(), 1, "{name}");
        }
        assert_eq!(by_name("gone/").insert, "gone/");
        assert_eq!(by_name(unusual).insert, format!("{} ", parser::escape(unusual)));
        assert!(items.iter().all(|s| s.label != "rename.txt"));
        assert!(items.iter().all(|s| s.label != "move-from/only.txt"));
        assert!(items.iter().all(|s| s.label != "embedded" && !s.insert.chars().any(char::is_control)));
        let immediate = e.complete("git add unsafe", &env, false, false).items;
        assert!(immediate.iter().all(|s| !s.insert.chars().any(char::is_control)));

        let nested = e.complete("git add ./gone/del", &env, true, false).items;
        let deleted = nested.iter().find(|s| s.git_status == worktree(Deleted)).unwrap();
        assert_eq!((&*deleted.label, &*deleted.insert, deleted.delete), ("delete me.txt", "delete\\ me.txt ", 3));
        let restore = e.complete("git restore ", &env, true, false).items;
        assert!(restore.iter().any(|s| s.label == "staged.txt"));
        assert!(restore.iter().all(|s| s.git_status.is_none()));
        e.insert_spec(
            cmd("worktree-changes", "").arg(arg("path").generator(specs::gens::builtin("git:unstaged").unwrap())),
        );
        let legacy = e.complete("worktree-changes ", &env, true, false).items;
        assert!(legacy.iter().any(|s| s.label == "renamed.txt"));
        assert!(legacy.iter().all(|s| s.label != "staged.txt" && s.git_status.is_none()));

        env.cwd = cwd.join("sub");
        let nested = e.complete("git add ", &env, true, false).items;
        assert!(
            nested
                .iter()
                .any(|s| s.label == "modify.txt" && s.insert == "modify.txt " && s.git_status == staged(Modified))
        );
        assert!(nested.iter().any(|s| s.label == "new.txt" && s.git_status == worktree(Added)));
        let sibling = e.complete("git add ../gone/del", &env, true, false).items;
        assert!(sibling.iter().any(|s| s.insert == "delete\\ me.txt " && s.git_status == worktree(Deleted)));

        env.cwd = cwd.to_owned();
        for id in ["git:add", "git:unstaged"] {
            let generator = specs::gens::builtin(id).unwrap();
            e.insert_spec(cmd("git", "").sub(cmd("add", "").arg(arg("pathspec").files().generator(generator))));
            let suggestions = e.complete("git add ", &env, true, false).items;
            for name in ["sub/", "new/", "gone/", "embedded/", "renamed.txt", "staged.txt", unusual] {
                let expected = by_name(name);
                let mut matches = suggestions.iter().filter(|s| s.label == name);
                let actual = matches.next().unwrap();
                assert!(matches.next().is_none(), "{id}: {name}");
                assert_eq!(
                    (actual.git_status, &actual.insert),
                    (expected.git_status, &expected.insert),
                    "{id}: {name}"
                );
            }
        }
        git(&["add", "--", "sub/new.txt", "new/new.txt", "gone"]);
        write("new/uninsertable\u{7}.txt", "outstanding change");
        env.prompt_stamp = Some(Instant::now());
        let quick = e.complete("git add ", &env, false, false);
        assert!(quick.incomplete);
        assert!(quick.items.iter().all(|s| s.git_status.is_none()));
        let items = e.complete("git add ", &env, true, false).items;
        for (name, status) in [
            ("sub/", staged(Modified)),
            ("new/", worktree(Added)),
            ("gone/", staged(Deleted)),
            ("gone/delete me.txt", staged(Deleted)),
        ] {
            assert!(items.iter().any(|s| s.label == name && s.git_status == status), "{name}");
        }
        assert!(items.iter().all(|s| !s.insert.chars().any(char::is_control)));
    }

    #[cfg(unix)]
    #[test]
    fn git_add_lists_files_as_before_without_badges() {
        let (mut e, mut env) = engine();
        e.cfg.git_status_badges = false;
        let dir = env.cwd.join("git-add-plain-test");
        std::fs::create_dir(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git").current_dir(&dir).args(args).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        git(&["init", "-q"]);
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/new.txt"), "new").unwrap();
        std::fs::write(dir.join("top.txt"), "new").unwrap();
        env.cwd = dir.clone();
        let with = |e: &mut Engine, line| e.complete(line, &env, true, false).items;
        let plain = with(&mut e, "git add ");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(plain.iter().all(|s| s.git_status.is_none()), "{plain:?}");
        assert!(plain.iter().any(|s| s.label == "sub/new.txt"), "{plain:?}");
        assert!(plain.iter().any(|s| s.label == "top.txt"), "{plain:?}");
    }

    #[test]
    fn builtin_php() {
        let (mut e, env) = engine();
        assert!(labels(&mut e, &env, "php --i").iter().any(|r| r.0 == "--ini"));
        assert!(labels(&mut e, &env, "php art").iter().any(|r| r.0 == "artisan"));
    }
}
