use crate::agents::{canonical, discover, Footprint};
use crate::directive::Directive;
use crate::fs::*;
use crate::model::Proof;
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;

/// Everything a rule needs to judge a path, gathered once per scan. Single-threaded.
pub struct Context {
    pub directive: Directive,
    pub open: OpenFiles,
    pub procs: Vec<String>,
    pub now: Ts,
    pub deep: bool,
    pub progress: Box<dyn Fn(&str)>,
    measured: RefCell<HashMap<String, TreeInfo>>,
    footprint: OnceCell<Footprint>,
    repos: OnceCell<Vec<String>>,
}

impl Context {
    pub fn new(directive: Directive, deep: bool, progress: Box<dyn Fn(&str)>) -> Context {
        progress("checking which files are open");
        let open = OpenFiles::load();
        let procs = process_list();
        Context {
            directive, open, procs, now: now(), deep, progress,
            measured: RefCell::new(HashMap::new()),
            footprint: OnceCell::new(),
            repos: OnceCell::new(),
        }
    }

    /// measure(), memoized for this scan.
    pub fn info(&self, path: &str) -> TreeInfo {
        if let Some(v) = self.measured.borrow().get(path) {
            return v.clone();
        }
        let v = measure(path, &|_| false);
        self.measured.borrow_mut().insert(path.to_string(), v.clone());
        v
    }

    /// Where Claude Code and Codex have worked, from their own records.
    pub fn footprint(&self) -> &Footprint {
        self.footprint.get_or_init(|| {
            (self.progress)("reading Claude Code and Codex session records");
            discover(60.0, 10.0, &self.directive)
        })
    }

    /// Git repos inside agent workspaces. Broad workspaces (~/Desktop…) only count if the folder is a repo.
    pub fn repos(&self) -> &[String] {
        self.repos.get_or_init(|| {
            (self.progress)("finding repos agents worked in");
            let fp = self.footprint();
            let roots: Vec<String> = fp.deep_workspaces().map(|w| w.path.clone()).collect();
            let mut set: std::collections::BTreeSet<String> = find_git_dirs(&roots, 3).into_iter().collect();
            for w in fp.workspaces.iter().filter(|w| w.broad) {
                if is_dir(&format!("{}/.git", w.path)) {
                    set.insert(format!("{}/.git", w.path));
                }
            }
            set.into_iter().filter(|d| self.directive.is_protected(d).is_none()).collect()
        })
    }
}

pub fn age(t: Ts, now: Ts) -> String {
    let s = now - t;
    if s < 0.0 { "just now".into() }
    else if s < 3600.0 { format!("{}m", (s / 60.0) as i64) }
    else if s < 86400.0 * 2.0 { format!("{}h", (s / 3600.0) as i64) }
    else { format!("{}d", (s / 86400.0) as i64) }
}

pub fn hours(t: f64) -> String {
    if t >= 86400.0 * 2.0 { format!("{}d", (t / 86400.0) as i64) } else { format!("{}h", (t / 3600.0) as i64) }
}

/// Last `n` characters with a leading ellipsis when cut.
pub fn suffix_path(s: &str, n: usize) -> String {
    let c: Vec<char> = s.chars().collect();
    if c.len() <= n { s.to_string() } else { format!("…{}", c[c.len() - (n - 1)..].iter().collect::<String>()) }
}

/// The checks the user asked for before every delete, as proof points.
pub mod guard {
    use super::*;
    use crate::agents::HOMES;

    /// Nothing anywhere inside was modified inside the quiet window.
    pub fn quiet(info: &TreeInfo, ctx: &Context, window: Option<f64>) -> Proof {
        let w = window.unwrap_or_else(|| ctx.directive.quiet());
        let a = ctx.now - info.newest;
        let newest = if info.newest_path.is_empty() { String::new() } else { format!(" ({})", suffix_path(&tilde(&info.newest_path), 48)) };
        if a >= w {
            Proof::new(true, "quiet", format!("newest file inside is {} old{}", age(info.newest, ctx.now), newest))
        } else {
            Proof::new(false, "quiet", format!("written {} ago{}, inside the {} quiet window", age(info.newest, ctx.now), newest, hours(w)))
        }
    }

    /// No process has a file open inside, and none is sitting in it.
    pub fn idle(path: &str, ctx: &Context) -> Proof {
        match ctx.open.holder(path) {
            Some((proc_, file)) => Proof::new(false, "idle", format!("{} has {} open", proc_, suffix_path(&tilde(&file), 40))),
            None => Proof::new(true, "idle", "no process has anything inside open"),
        }
    }

    pub fn unprotected(path: &str, ctx: &Context) -> Proof {
        match ctx.directive.is_protected(path) {
            Some(p) => Proof::new(false, "protected", format!("covered by protect rule {p}")),
            None => Proof::new(true, "unprotected", "not on your protect list"),
        }
    }

    /// For anything containing a git work tree: no uncommitted or unpushed work.
    pub fn git_safe(path: &str) -> Option<Proof> {
        let git = which("git").unwrap_or_else(|| "/usr/bin/git".into());
        let trees: Vec<String> = find_git_dirs(&[path.to_string()], 4).iter().map(|d| parent(d).to_string()).collect();
        if trees.is_empty() {
            return None;
        }
        let (mut dirty, mut unpushed) = (0, 0);
        for t in &trees {
            dirty += run_in(&git, &["--no-optional-locks", "-C", t, "status", "--porcelain"], None, 30).lines().count();
            unpushed += run_in(&git, &["-C", t, "log", "--branches", "--not", "--remotes", "--oneline"], None, 30).lines().count();
        }
        let s = |n: usize| if n == 1 { "" } else { "s" };
        Some(if dirty == 0 && unpushed == 0 {
            Proof::new(true, "git", format!("{} git checkout{} inside, all committed and pushed", trees.len(), s(trees.len())))
        } else {
            Proof::new(false, "git", format!("{dirty} uncommitted and {unpushed} unpushed change{} inside, salvage first", s(dirty + unpushed)))
        })
    }

    pub fn writable(info: &TreeInfo, allowed: bool) -> Option<Proof> {
        if info.read_only == 0 {
            return None;
        }
        Some(if allowed {
            Proof::new(true, "writable", format!("{} read-only files; you allowed walle to unlock them", info.read_only))
        } else {
            Proof::new(false, "writable", format!("{} files are write-protected, looks deliberate (allow with --force)", info.read_only))
        })
    }

    /// Conservative: any git pack/gc process anywhere counts (their cwd isn't in ps).
    pub fn no_writer(ctx: &Context) -> Proof {
        let verbs = ["pack-objects", "index-pack", "repack", " gc", "git-gc", " prune", "multi-pack-index", "maintenance"];
        let busy = ctx.procs.iter().find(|cmd| {
            let exe = cmd.split(' ').next().unwrap_or("");
            (exe.ends_with("/git") || exe == "git" || exe.contains("git-")) && verbs.iter().any(|v| cmd.contains(v))
        });
        match busy {
            Some(b) => Proof::new(false, "writer", format!("git is busy: {}", b.chars().take(60).collect::<String>())),
            None => Proof::new(true, "writer", "no git pack/gc process running"),
        }
    }

    /// Why walle believes an agent made this. No attribution, no candidate.
    pub fn agent(path: &str, ctx: &Context) -> Option<Proof> {
        let fp = ctx.footprint();
        let p = canonical(path);
        if let Some(a) = fp.scratch_refs.get(&p) {
            return Some(Proof::new(true, "agent", format!("a {} transcript from the last 10 days uses it", a.label())));
        }
        for (h, a) in HOMES {
            if p.starts_with(&format!("{}/", expand(h))) {
                return Some(Proof::new(true, "agent", format!("inside {}'s own folder ({})", a.label(), h)));
            }
        }
        if let Some(w) = fp.workspace_for(&p) {
            let mut who: Vec<&str> = w.agents.iter().filter(|a| **a != crate::model::Agent::You).map(|a| a.label()).collect();
            who.sort();
            if who.is_empty() {
                return Some(Proof::new(true, "agent", "inside a workspace you registered"));
            }
            return Some(Proof::new(true, "agent", format!(
                "made by {}: it works in {} ({} session{}, latest {} ago)",
                who.join(" + "), tilde(&w.path), w.sessions, if w.sessions == 1 { "" } else { "s" }, age(w.last_seen, ctx.now))));
        }
        let name = file_name(&p).to_lowercase();
        if name.contains("codex") { return Some(Proof::new(true, "agent", "named for codex")); }
        if name.contains("claude") { return Some(Proof::new(true, "agent", "named for claude")); }
        None
    }

    /// The standard set for a removable tree.
    pub fn standard(path: &str, info: &TreeInfo, ctx: &Context, quiet_: bool, window: Option<f64>, git: bool) -> Vec<Proof> {
        let mut p = vec![];
        if quiet_ { p.push(quiet(info, ctx, window)); }
        p.push(idle(path, ctx));
        p.push(unprotected(path, ctx));
        if git { if let Some(g) = git_safe(path) { p.push(g); } }
        p
    }
}

/// `.git` entries under roots, without descending into heavy dirs.
pub fn find_git_dirs(roots: &[String], max_depth: usize) -> Vec<String> {
    const SKIP: &[&str] = &["node_modules", ".build", "Library", ".Trash", "DerivedData", ".venv", "venv",
                            "__pycache__", "target", "dist", ".next", "Pods", ".cache", ".cargo", ".rustup"];
    fn walk(dir: &str, depth: usize, max: usize, out: &mut Vec<String>) {
        if depth > max { return; }
        let gd = format!("{dir}/.git");
        if exists(&gd) { out.push(gd); } // a dir, or a worktree's gitdir file
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || SKIP.contains(&name.as_str()) { continue; }
            if e.file_type().map(|t| t.is_dir()).unwrap_or(false) { walk(&format!("{dir}/{name}"), depth + 1, max, out); }
        }
    }
    let mut out = vec![];
    for r in roots { if is_dir(r) { walk(r, 0, max_depth, &mut out); } }
    out
}
