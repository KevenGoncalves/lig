//! Built-in JSON specs: hand-written in `specs/lig/` (generators by id, see `gens.rs`) and
//! ~1500 converted from withfig/autocomplete in `specs/fig/`. When both exist they are merged,
//! the lig spec winning; user specs in `~/.config/lig/specs/` override both. On Windows,
//! `specs/windows/` replaces both: its `dir`, `find` or `ping` aren't the Unix ones.

pub mod archive;
pub mod gens;

use crate::spec::Subcommand;

pub use archive::{FIG, LIG, WINDOWS};

/// Commands with a hand-written spec (Windows' own ones too, on Windows).
pub fn lig_names() -> impl Iterator<Item = &'static str> {
    LIG.names().chain(WINDOWS.names().filter(|_| cfg!(windows)))
}

/// The spec for `name`: hand-written merged with the converted one (unless
/// the hand-written one says `skipFigSpec`). Spec files are lowercase, so `Get-ChildItem`
/// (PowerShell) and `PING` (Windows) find theirs.
pub fn builtin(name: &str) -> Option<Subcommand> {
    let name = if name == "." { "source" } else { name };
    if cfg!(windows)
        && let Some(s) = WINDOWS.load(name)
    {
        return Some(s);
    }
    let found = match (LIG.load(name), FIG.load(name)) {
        (Some(b), Some(f)) if !b.skip_fig_spec => Some(merge(&b, &f)),
        (b, f) => b.or(f),
    };
    let lower = name.to_lowercase();
    found.or_else(|| (lower != name).then(|| builtin(&lower)).flatten())
}

/// Merge `extra` into `base`: `base` wins, `extra` adds what's missing.
pub fn merge(base: &Subcommand, extra: &Subcommand) -> Subcommand {
    let mut out = base.clone();
    if out.meta.description.is_none() {
        out.meta.description = extra.meta.description.clone();
    }
    for o in &extra.options {
        if !out.options.iter().any(|b| b.meta.names.iter().any(|n| o.meta.names.contains(n))) {
            out.options.push(o.clone());
        }
    }
    for s in &extra.subcommands {
        match out.subcommands.iter().position(|b| b.meta.names.iter().any(|n| s.meta.names.contains(n))) {
            Some(i) => out.subcommands[i] = std::sync::Arc::new(merge(&out.subcommands[i], s)),
            None => out.subcommands.push(s.clone()),
        }
    }
    if out.args.is_empty() {
        out.args = extra.args.clone();
    } else {
        // Same position: keep ours, add their values (e.g. Fig's popular pip packages).
        for (i, ea) in extra.args.iter().enumerate().take(out.args.len()) {
            out.args[i] = std::sync::Arc::new(merge_arg(&out.args[i], ea));
        }
    }
    if out.additional_suggestions.is_empty() {
        out.additional_suggestions = extra.additional_suggestions.clone();
    }
    if out.directives.is_none() {
        out.directives = extra.directives.clone();
    }
    if out.load_spec.is_none() && base.subcommands.is_empty() && base.args.is_empty() {
        out.load_spec = extra.load_spec.clone();
    }
    out
}

/// `base`'s argument plus the suggestions and generators only `extra` has.
fn merge_arg(base: &crate::spec::Arg, extra: &crate::spec::Arg) -> crate::spec::Arg {
    let mut out = base.clone();
    for s in &extra.suggestions {
        if !out.suggestions.iter().any(|b| b.meta.names == s.meta.names) {
            out.suggestions.push(s.clone());
        }
    }
    // Our templates are precise (`cd`: folders only); theirs only count when we have none.
    if out.template.is_empty() {
        out.template = extra.template.clone();
    }
    for g in &extra.generators {
        // The two worktree status IDs name the same generator.
        if !out
            .generators
            .iter()
            .any(|b| b.id == g.id || (gens::is_git_worktree(&b.id) && gens::is_git_worktree(&g.id)))
        {
            out.generators.push(g.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    #[test]
    fn merge_combines_args() {
        use crate::spec::{arg, cmd};
        let ours = cmd("pip", "").sub(cmd("install", "").arg(arg("package").files()));
        let fig = cmd("pip", "")
            .sub(cmd("install", "Install packages").arg(arg("package").suggest(&["requests", "numpy"])))
            .sub(cmd("freeze", ""));
        let m = super::merge(&ours, &fig);
        let install = m.find_subcommand("install").unwrap();
        assert_eq!(install.args[0].suggestions.len(), 2);
        assert_eq!(install.args[0].template.len(), 1);
        let cd = cmd("cd", "").arg(arg("dir").folders());
        let fig_cd = cmd("cd", "").arg(arg("dir").files());
        assert_eq!(super::merge(&cd, &fig_cd).args[0].template, [crate::spec::Template::Folders]);
        assert_eq!(install.meta.description.as_deref(), Some("Install packages"));
        assert!(m.find_subcommand("freeze").is_some());
    }

    #[test]
    fn merge_keeps_one_git_worktree_generator() {
        use crate::spec::{arg, cmd};

        let spec = |id| cmd("git", "").arg(arg("pathspec").generator(super::gens::builtin(id).unwrap()));
        for (base, extra) in [("git:add", "git:unstaged"), ("git:unstaged", "git:add")] {
            let merged = super::merge(&spec(base), &spec(extra));
            assert_eq!(merged.args[0].generators.len(), 1);
            assert_eq!(merged.args[0].generators[0].id, base);
        }
    }

    /// What `lig specs new` writes for a built-in spec reads back unchanged, without problems.
    #[test]
    fn written_builtin_specs_check_clean() {
        for n in super::LIG.names().chain(super::FIG.names()) {
            let v = crate::spec::to_value(&super::builtin(n).unwrap());
            assert_eq!(crate::spec::check(&v), Vec::<String>::new(), "{n}");
            assert_eq!(crate::spec::to_value(&crate::spec::from_value(&v)), v, "{n}");
        }
    }

    #[test]
    fn merge_keeps_their_parser_directives() {
        use crate::spec::cmd;
        let m = super::merge(&cmd("npm", ""), &cmd("npm", "").posix_noncompliant());
        assert!(m.directives().flags_are_posix_noncompliant);
    }

    /// `uv add` and `uv pip install` search PyPI like `pip install`, next to Fig's options.
    #[test]
    fn uv_packages_come_from_pypi() {
        let uv = super::builtin("uv").unwrap();
        let gens = |path: &[&str]| -> Vec<String> {
            let mut node = uv.clone();
            for name in path {
                node = (*node.find_subcommand(name).unwrap().clone()).clone();
            }
            node.args[0].generators.iter().map(|g| g.id.clone()).collect()
        };
        assert_eq!(gens(&["add"]), ["online:pypi-top", "online:pypi"]);
        assert_eq!(gens(&["pip", "install"]), ["online:pypi-top", "online:pypi"]);
        // Fig's options are still there.
        assert!(uv.find_subcommand("add").unwrap().options.iter().any(|o| o.meta.names.iter().any(|n| n == "--dev")));
    }

    /// Specs round-trip through JSON unchanged (no unknown keys) and use only existing generators.
    #[test]
    fn lig_specs_are_valid() {
        let names: Vec<(&str, &super::archive::Archive)> = (super::LIG.names().map(|n| (n, &super::LIG)))
            .chain(super::WINDOWS.names().map(|n| (n, &super::WINDOWS)))
            .collect();
        assert!(names.len() >= 100, "{}", names.len());
        for (n, archive) in names {
            let v = archive.json(n).unwrap();
            let spec = crate::spec::from_value(&v);
            assert_eq!(spec.meta.names[0], n, "{n}: name doesn't match the file name");
            assert_eq!(crate::spec::to_value(&spec), v, "{n}: keys lig doesn't understand");
            assert_eq!(crate::spec::check(&v), Vec::<String>::new(), "{n}");
            let text = v.to_string();
            for id in text.split("\"builtin\":\"").skip(1).map(|r| r.split('"').next().unwrap()) {
                assert!(super::gens::builtin(id).is_some(), "{n}: unknown generator {id}");
            }
        }
    }
}
