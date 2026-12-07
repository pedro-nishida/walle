//! Port of Rules.swift. A rule knows one kind of agent exhaust: where it lives, why it's safe,
//! and how to reclaim it. Only things Claude Code / Codex made are ever proposed.
use crate::agents::canonical;
use crate::fs::*;
use crate::guards::{age, guard, hours, suffix_path, Context};
use crate::model::{Action, Advisory, Agent, Candidate, Proof, Tier, GB, MB};
use std::collections::{BTreeMap, HashMap};
use std::os::unix::fs::MetadataExt;

pub trait Rule {
    fn id(&self) -> &'static str;
    fn summary(&self) -> &'static str;
    /// Deep rules walk whole work roots; they run on `scan --deep` and nightly in `watch`.
    fn deep(&self) -> bool {
        false
    }
    fn default_on(&self) -> bool {
        true
    }
    fn scan(&self, ctx: &Context) -> Vec<Candidate>;
    fn advise(&self, _ctx: &Context) -> Vec<Advisory> {
        vec![]
    }
}

pub fn all() -> Vec<Box<dyn Rule>> {
    vec![
        Box::new(ClaudeVersionsRule),
        Box::new(ClaudeTmpRule),
        Box::new(ScratchRule),
        Box::new(GitGarbageRule),
        Box::new(GitUnreachableRule),
        Box::new(CodexUndoStoreRule),
        Box::new(CodexWorktreeRule),
        Box::new(VersionStoreRule),
        Box::new(SessionStoreRule),
        Box::new(TranscriptRule),
        Box::new(DuplicateRule),
        Box::new(StaleWorkRule),
    ]
}

// MARK: helpers

fn m(p: &str) -> TreeInfo {
    measure(p, &|_| false)
}

fn git() -> String {
    which("git").unwrap_or_else(|| "/usr/bin/git".into())
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn fmt_bytes(b: i64) -> String {
    let f = b as f64;
    if f >= 1e9 { format!("{:.1} GB", f / 1e9) } else if f >= 1e6 { format!("{:.0} MB", f / 1e6) } else { format!("{:.0} KB", f / 1e3) }
}

fn mt(p: &str) -> Ts {
    mtime(p).unwrap_or(f64::NEG_INFINITY)
}

fn unprotected(path: &str, ctx: &Context) -> Proof {
    guard::unprotected(path, ctx)
}

fn version_key(s: &str) -> Vec<i64> {
    s.split(|c: char| !c.is_ascii_digit()).filter_map(|p| p.parse().ok()).collect()
}

fn repo_name(git_dir: &str) -> String {
    tilde(parent(git_dir))
}

fn agent_or(who: Option<Proof>, fallback: &str) -> Proof {
    who.unwrap_or_else(|| Proof::new(true, "agent", fallback))
}

// MARK: tool versions

/// Claude Code keeps every version it ever auto-updated to.
struct ClaudeVersionsRule;

impl Rule for ClaudeVersionsRule {
    fn id(&self) -> &'static str { "claude.versions" }
    fn summary(&self) -> &'static str { "old Claude Code versions (keeps newest 2 + any in use)" }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        if !ctx.directive.enabled(self.id(), true) {
            return vec![];
        }
        let dir = expand("~/.local/share/claude/versions");
        let mut vs = children(&dir);
        vs.sort_by_key(|p| version_key(file_name(p)));
        if vs.len() <= 2 {
            return vec![];
        }
        let (old_all, kept_all) = vs.split_at(vs.len() - 2);
        let old: Vec<String> = old_all
            .iter()
            .filter(|v| ctx.open.holder(v).is_none() && !ctx.procs.iter().any(|c| c.contains(v.as_str())))
            .cloned()
            .collect();
        if old.is_empty() {
            return vec![];
        }
        let bytes: i64 = old.iter().map(|o| m(o).bytes).sum();
        let kept: Vec<&str> = kept_all.iter().map(|p| file_name(p)).collect();
        let (first, last) = (file_name(&old[0]), file_name(&old[old.len() - 1]));
        vec![Candidate::new(
            self.id(),
            format!("{} old Claude Code version{} ({first}…{last})", old.len(), plural(old.len())),
            &dir, bytes, Tier::Regenerable, Agent::Claude,
            format!("keeps {} and anything a running session uses", kept.join(", ")),
            Action::Remove { paths: old },
            vec![
                Proof::new(true, "idle", "none of these are running or open"),
                Proof::new(true, "regenerable", format!("reinstallable; newest {} kept", kept.len())),
                unprotected(&dir, ctx),
            ],
        )]
    }
}

/// User-configured version stores (`walle directive store versions <path> --keep N`).
struct VersionStoreRule;

impl Rule for VersionStoreRule {
    fn id(&self) -> &'static str { "store.versions" }
    fn summary(&self) -> &'static str { "your configured tool version folders (keep newest N)" }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        if !ctx.directive.enabled(self.id(), true) {
            return vec![];
        }
        let dirs = |p: &str| -> Vec<String> { children(p).into_iter().filter(|c| is_dir(c)).collect() };
        let mut out = vec![];
        for store in &ctx.directive.version_stores {
            let root = expand(&store.path);
            // either root/<version> or root/<tool>/<version>
            let kids = dirs(&root);
            let groups: Vec<Vec<String>> = if kids.iter().all(|k| dirs(k).len() > store.keep) {
                kids.iter().map(|k| dirs(k)).collect()
            } else {
                vec![kids]
            };
            for mut g in groups {
                g.sort_by(|a, b| mt(a).total_cmp(&mt(b)));
                let cut = g.len().saturating_sub(store.keep);
                let old: Vec<String> = g[..cut].iter().filter(|o| ctx.open.holder(o).is_none()).cloned().collect();
                if old.is_empty() {
                    continue;
                }
                let (mut bytes, mut ro) = (0, 0);
                for o in &old {
                    let i = m(o);
                    bytes += i.bytes;
                    ro += i.read_only;
                }
                let par = parent(&old[0]).to_string();
                let mut proofs = vec![
                    Proof::new(true, "idle", "none open by any process"),
                    Proof::new(true, "keep", format!("newest {} kept", store.keep)),
                    unprotected(&par, ctx),
                ];
                if ro > 0 {
                    proofs.push(if store.allow_read_only {
                        Proof::new(true, "writable", format!("{ro} read-only files; you allowed unlocking"))
                    } else {
                        Proof::new(false, "writable", format!("{ro} files are write-protected, looks deliberate (allow with --force)"))
                    });
                }
                let mut c = Candidate::new(
                    self.id(), format!("{} old tool versions", old.len()), &par, bytes, Tier::Regenerable, Agent::Apps,
                    "tool keeps every version it ever installed", Action::Remove { paths: old }, proofs);
                c.needs_force = ro > 0;
                out.push(c);
            }
        }
        out
    }
}

/// User-configured session folders (`walle directive store sessions <path> --older 24h`).
struct SessionStoreRule;

impl Rule for SessionStoreRule {
    fn id(&self) -> &'static str { "store.sessions" }
    fn summary(&self) -> &'static str { "your configured per-run session folders older than N hours" }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        if !ctx.directive.enabled(self.id(), true) {
            return vec![];
        }
        let mut out = vec![];
        for store in &ctx.directive.session_stores {
            let window = (store.older_than_hours * 3600.0).max(ctx.directive.quiet());
            let root = expand(&store.path);
            let (mut stale, mut bytes, mut newest) = (vec![], 0i64, f64::NEG_INFINITY);
            for d in children(&root) {
                let i = m(&d);
                if ctx.now - i.newest < window || ctx.open.holder(&d).is_some() {
                    continue;
                }
                bytes += i.bytes;
                newest = newest.max(i.newest);
                stale.push(d);
            }
            if stale.is_empty() || bytes <= 10 * MB {
                continue;
            }
            out.push(Candidate::new(
                self.id(), format!("{} stale sessions", stale.len()), &root, bytes, Tier::Orphan, Agent::Apps,
                format!("finished runs nobody has touched in {}", hours(window)),
                Action::Remove { paths: stale },
                vec![
                    Proof::new(true, "quiet", format!("newest file in any of them is {} old", age(newest, ctx.now))),
                    Proof::new(true, "idle", "none open by any process"),
                    unprotected(&root, ctx),
                ],
            ));
        }
        out
    }
}

// MARK: scratch

fn guess_agent(name: &str) -> Agent {
    let n = name.to_lowercase();
    if n.contains("codex") { Agent::Codex } else if n.contains("claude") { Agent::Claude } else { Agent::Unknown }
}

fn tmp_base() -> String {
    // macOS keeps /tmp under /private; Linux has one spelling already.
    canonical("/tmp")
}

fn tmpdir() -> String {
    canonical(std::env::temp_dir().to_string_lossy().trim_end_matches('/'))
}

/// Top-level dirs agents leave in /tmp and $TMPDIR.
struct ScratchRule;

impl Rule for ScratchRule {
    fn id(&self) -> &'static str { "agent.scratch" }
    fn summary(&self) -> &'static str { "scratch in /tmp and $TMPDIR that Claude Code or Codex made or used" }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        if !ctx.directive.enabled(self.id(), true) {
            return vec![];
        }
        let uid = unsafe { libc::getuid() };
        let claude_own = format!("claude-{uid}");
        let skip = ["com.apple", "launch", ".", "powerlog", claude_own.as_str(), "walle", "TemporaryItems", "systemd-private", "snap-private-tmp"];
        // On Linux $TMPDIR is usually /tmp itself: scan each distinct root once.
        let td = tmpdir();
        let mut roots = vec![(tmp_base(), "/tmp")];
        if !roots.iter().any(|(r, _)| *r == td) {
            roots.push((td.clone(), "$TMPDIR"));
        }
        let mut out = vec![];
        for (root, label) in &roots {
            for p in children(root) {
                let name = file_name(&p).to_string();
                if skip.iter().any(|s| name.starts_with(s)) {
                    continue;
                }
                match std::fs::symlink_metadata(&p) {
                    Ok(md) if md.uid() == uid => {}
                    _ => continue,
                }
                // Not provably an agent's? Not walle's business.
                let Some(who) = guard::agent(&p, ctx) else { continue };
                let info = m(&p);
                if info.bytes < 10 * MB {
                    continue;
                }
                let agent = ctx.footprint().scratch_refs.get(&canonical(&p)).copied().unwrap_or_else(|| guess_agent(&name));
                let mut proofs = vec![who];
                proofs.extend(guard::standard(&p, &info, ctx, true, None, is_dir(&p)));
                let mut c = Candidate::new(
                    self.id(), name, &p, info.bytes, Tier::Orphan, agent, format!("agent scratch left in {label}"),
                    Action::Remove { paths: vec![p.clone()] }, proofs);
                c.newest = Some(info.newest);
                c.newest_path = Some(info.newest_path);
                out.push(c);
            }
        }
        out
    }
}

/// Claude Code's per-session temp dirs (/tmp/claude-<uid>/<project>/<session>).
struct ClaudeTmpRule;

impl Rule for ClaudeTmpRule {
    fn id(&self) -> &'static str { "claude.scratch" }
    fn summary(&self) -> &'static str { "Claude Code per-session temp dirs from finished sessions" }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        if !ctx.directive.enabled(self.id(), true) {
            return vec![];
        }
        let (mut stale, mut bytes) = (vec![], 0i64);
        let base = format!("{}/claude-{}", tmp_base(), unsafe { libc::getuid() });
        for proj in children(&base).into_iter().filter(|p| is_dir(p)) {
            for sess in children(&proj).into_iter().filter(|s| is_dir(s)) {
                let i = m(&sess);
                if ctx.now - i.newest < ctx.directive.quiet() || ctx.open.holder(&sess).is_some() {
                    continue;
                }
                bytes += i.bytes;
                stale.push(sess);
            }
        }
        if bytes < 10 * MB {
            return vec![];
        }
        vec![Candidate::new(
            self.id(), format!("{} finished Claude Code session temp dirs", stale.len()), &base, bytes,
            Tier::Orphan, Agent::Claude, "task output and scratchpads of sessions that ended",
            Action::Remove { paths: stale },
            vec![
                Proof::new(true, "quiet", format!("each untouched for {}+", hours(ctx.directive.quiet()))),
                Proof::new(true, "idle", "no process has anything inside open"),
                unprotected(&base, ctx),
            ],
        )]
    }
}

// MARK: git exhaust

/// tmp_pack_* / tmp_obj_* / tmp_idx_*: what git leaves when a pack or write dies (often: disk full).
struct GitGarbageRule;

fn git_garbage_files(git_dir: &str) -> Vec<String> {
    let objs = format!("{git_dir}/objects");
    let mut out: Vec<String> = children(&format!("{objs}/pack")).into_iter().filter(|f| file_name(f).starts_with("tmp_")).collect();
    for d in children(&objs).into_iter().filter(|d| file_name(d).chars().count() == 2) {
        out.extend(children(&d).into_iter().filter(|f| file_name(f).starts_with("tmp_obj_")));
    }
    out
}

impl Rule for GitGarbageRule {
    fn id(&self) -> &'static str { "git.garbage" }
    fn summary(&self) -> &'static str { "half-written git packs and objects left by crashed or out-of-space git runs" }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        if !ctx.directive.enabled(self.id(), true) {
            return vec![];
        }
        let mut out = vec![];
        for g in ctx.repos() {
            // A pack being written right now is fresh and held open. 1h quiet + not open = dead.
            let dead: Vec<String> = git_garbage_files(g)
                .into_iter()
                .filter(|f| ctx.open.holder(f).is_none() && ctx.now - mtime(f).unwrap_or(ctx.now) > 3600.0)
                .collect();
            let bytes: i64 = dead.iter().map(|f| m(f).bytes).sum();
            if bytes < 10 * MB {
                continue;
            }
            let newest = dead.iter().filter_map(|f| mtime(f)).fold(f64::NEG_INFINITY, f64::max);
            let newest = if newest.is_finite() { newest } else { ctx.now };
            let mut c = Candidate::new(
                self.id(), format!("{} dead git temp file{}", dead.len(), plural(dead.len())), parent(g), bytes,
                Tier::Orphan, Agent::Git, "half-written packs from git runs that died, nothing references them",
                Action::Remove { paths: dead },
                vec![
                    agent_or(guard::agent(g, ctx), "repo in an agent workspace"),
                    Proof::new(true, "quiet", format!("newest is {} old (live packs are written continuously)", age(newest, ctx.now))),
                    Proof::new(true, "idle", "no process has any of them open"),
                    guard::no_writer(ctx),
                    unprotected(g, ctx),
                ],
            );
            c.newest = Some(newest);
            out.push(c);
        }
        out
    }

    fn advise(&self, ctx: &Context) -> Vec<Advisory> {
        let mut out = vec![];
        for g in ctx.repos() {
            let today: Vec<String> = git_garbage_files(g).into_iter().filter(|f| ctx.now - mtime(f).unwrap_or(f64::NEG_INFINITY) < 86400.0).collect();
            if today.len() < 3 {
                continue;
            }
            let bytes: i64 = today.iter().map(|f| m(f).bytes).sum();
            out.push(Advisory {
                title: format!("Git keeps failing to tidy {}", repo_name(g)),
                detail: format!("{} half-finished files in the last day ({}). Each failure leaves one behind, which fills the disk, which makes the next one fail.", today.len(), fmt_bytes(bytes)),
                fix: "Nothing for you to do. walle cleans the leftovers, and it stops once there's enough free space.".into(),
                bytes,
                agent: Agent::Git,
            });
        }
        out
    }
}

thread_local! {
    static CODEX_STORES: std::cell::RefCell<HashMap<String, bool>> = Default::default();
}

/// Memoized per process (one scan = one process run).
fn is_codex(git_dir: &str) -> bool {
    if let Some(v) = CODEX_STORES.with(|c| c.borrow().get(git_dir).copied()) {
        return v;
    }
    let v = is_codex_store(git_dir);
    CODEX_STORES.with(|c| c.borrow_mut().insert(git_dir.to_string(), v));
    v
}

/// A `.git` that exists only to hold Codex per-turn undo checkpoints: no commits,
/// nothing staged, every ref under refs/codex/.
fn is_codex_store(git_dir: &str) -> bool {
    let packed = std::fs::read_to_string(format!("{git_dir}/packed-refs")).unwrap_or_default();
    if !(is_dir(&format!("{git_dir}/refs/codex")) || packed.contains("refs/codex/")) {
        return false;
    }
    let work = parent(git_dir);
    let git = git();
    if run_status(&git, &["-C", work, "rev-parse", "--verify", "-q", "HEAD"]) == 0 {
        return false;
    }
    let refs = run_in(&git, &["-C", work, "for-each-ref", "--format=%(refname)"], None, 30);
    let refs: Vec<&str> = refs.lines().filter(|l| !l.is_empty()).collect();
    if refs.is_empty() || !refs.iter().all(|r| r.starts_with("refs/codex/")) {
        return false;
    }
    run_in(&git, &["-C", work, "ls-files"], None, 30).is_empty()
}

/// Loose objects no ref or reflog can reach. Agent checkpoint tools create lots of these.
struct GitUnreachableRule;

impl GitUnreachableRule {
    fn one(&self, g: &str, expire: &str, ctx: &Context) -> Option<Candidate> {
        let objs = format!("{g}/objects");
        // Cheap pre-filter: only repos with a lot of loose objects are worth a prune dry-run.
        let loose = children(&objs).iter().filter(|c| file_name(c).chars().count() == 2).count();
        if loose < 64 {
            return None;
        }
        let work = parent(g);
        (ctx.progress)(&format!("dry-running git prune in {}", tilde(work)));
        let list = run_in(&git(), &["-C", work, "prune", "-n", &format!("--expire={expire}")], None, 180);
        let shas: Vec<&str> = list.lines().filter_map(|l| l.split(' ').next()).filter(|s| !s.is_empty()).collect();
        if shas.is_empty() {
            return None;
        }
        let mut bytes = 0i64;
        for s in shas.iter().filter(|s| s.len() >= 40) {
            if let Ok(md) = std::fs::symlink_metadata(format!("{objs}/{}/{}", &s[..2], &s[2..])) {
                bytes += md.blocks() as i64 * 512;
            }
        }
        if bytes < 50 * MB {
            return None;
        }
        Some(Candidate::new(
            self.id(), format!("{} unreachable git objects", shas.len()), work, bytes, Tier::Orphan,
            if is_codex(g) { Agent::Codex } else { Agent::Git },
            "snapshots no branch, tag, checkpoint or reflog points to",
            Action::GitPrune { repo: work.to_string(), expire: expire.to_string() },
            vec![
                agent_or(guard::agent(g, ctx), "repo in an agent workspace"),
                Proof::new(true, "unreachable", "git prune --dry-run lists them; every ref and reflog entry is kept"),
                Proof::new(true, "quiet", format!("only objects older than {}", hours(ctx.directive.quiet()))),
                guard::no_writer(ctx),
                unprotected(g, ctx),
            ],
        ))
    }
}

impl Rule for GitUnreachableRule {
    fn id(&self) -> &'static str { "git.unreachable" }
    fn summary(&self) -> &'static str { "loose git objects unreachable from any ref or reflog (git prune)" }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        if !ctx.directive.enabled(self.id(), true) {
            return vec![];
        }
        let expire = format!("{}.hours.ago", ctx.directive.quiet_hours as i64);
        // shortcut: sequential (Swift ran dry-runs concurrently), parallelize if many repos get slow.
        ctx.repos().iter().filter_map(|g| self.one(g, &expire, ctx)).collect()
    }
}

struct CodexUndoStoreRule;

impl Rule for CodexUndoStoreRule {
    fn id(&self) -> &'static str { "codex.undo" }
    fn summary(&self) -> &'static str { "Codex undo-checkpoint repos for folders nobody's worked in lately" }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        if !ctx.directive.enabled(self.id(), true) {
            return vec![];
        }
        let window = ctx.directive.quiet().max(72.0 * 3600.0);
        let mut out = vec![];
        for g in ctx.repos() {
            if !is_codex(g) {
                continue;
            }
            let info = ctx.info(g);
            if info.bytes < 100 * MB || ctx.now - info.newest < window {
                continue;
            }
            let mut proofs = vec![Proof::new(true, "codex-only", "no commits, nothing staged, every ref is refs/codex/*")];
            proofs.extend(guard::standard(g, &info, ctx, true, Some(window), false));
            let mut c = Candidate::new(
                self.id(), "Codex undo store (.git)", g, info.bytes, Tier::Judgment, Agent::Codex,
                "per-turn checkpoints only; no commits, nothing staged. You lose undo for those old turns",
                Action::Remove { paths: vec![g.clone()] }, proofs);
            c.newest = Some(info.newest);
            c.newest_path = Some(info.newest_path);
            out.push(c);
        }
        out
    }

    fn advise(&self, ctx: &Context) -> Vec<Advisory> {
        let mut out = vec![];
        for g in ctx.repos() {
            if !is_codex(g) {
                continue;
            }
            let info = ctx.info(g);
            if info.bytes < 5 * GB || ctx.now - info.newest >= 86400.0 {
                continue;
            }
            out.push(Advisory {
                title: format!("Codex keeps saving copies of {}", repo_name(g)),
                detail: format!("So it can undo, Codex snapshots the whole folder every turn, big generated files included. Those copies are {} and growing.", fmt_bytes(info.bytes)),
                fix: "Move generated files (meshes, zips, run folders) out of that folder, or add them to its .gitignore.".into(),
                bytes: info.bytes,
                agent: Agent::Codex,
            });
        }
        out
    }
}

/// Codex runs tasks in its own git worktrees (~/.codex/worktrees/<task>/<repo>).
/// Finished ones keep a full checkout around.
struct CodexWorktreeRule;

impl Rule for CodexWorktreeRule {
    fn id(&self) -> &'static str { "codex.worktrees" }
    fn summary(&self) -> &'static str { "Codex task worktrees nobody's touched lately (committed work stays in the repo)" }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        if !ctx.directive.enabled(self.id(), true) {
            return vec![];
        }
        let window = ctx.directive.quiet().max(72.0 * 3600.0);
        let mut out = vec![];
        for task in children(&expand("~/.codex/worktrees")).into_iter().filter(|t| is_dir(t)) {
            for wt in children(&task).into_iter().filter(|w| is_dir(w) && exists(&format!("{w}/.git"))) {
                let i = m(&wt);
                if i.bytes < 20 * MB {
                    continue;
                }
                let tname = file_name(&task);
                let mut proofs = vec![Proof::new(true, "agent", format!("Codex task worktree ({tname})"))];
                proofs.extend(guard::standard(&wt, &i, ctx, true, Some(window), true));
                let mut c = Candidate::new(
                    self.id(), format!("Codex worktree {tname}/{}", file_name(&wt)), &wt, i.bytes, Tier::Judgment, Agent::Codex,
                    "a finished task's checkout; committed work lives on in the main repo",
                    Action::Remove { paths: vec![wt.clone()] }, proofs);
                c.newest = Some(i.newest);
                c.newest_path = Some(i.newest_path);
                out.push(c);
            }
        }
        out
    }
}

// MARK: transcripts (held back by default)

struct TranscriptRule;

impl Rule for TranscriptRule {
    fn id(&self) -> &'static str { "agent.transcripts" }
    fn summary(&self) -> &'static str { "Codex/Claude session transcripts older than 30 days (off by default: they're context)" }
    fn default_on(&self) -> bool { false }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        let on = ctx.directive.enabled(self.id(), false);
        let month = 30.0 * 86400.0;
        let mut out = vec![];
        // ~/.codex/sessions/YYYY/MM
        for y in children(&expand("~/.codex/sessions")) {
            for mo in children(&y).into_iter().filter(|x| is_dir(x)) {
                let i = m(&mo);
                if i.bytes <= 50 * MB || ctx.now - i.newest <= month {
                    continue;
                }
                let mut proofs = guard::standard(&mo, &i, ctx, true, Some(month), false);
                if !on {
                    proofs.push(Proof::new(false, "opt-in", "transcripts are context for future sessions; enable with `walle directive rule agent.transcripts on`"));
                }
                let mut c = Candidate::new(
                    self.id(), "old Codex transcripts", &mo, i.bytes, Tier::Judgment, Agent::Codex, "old session logs",
                    Action::Remove { paths: vec![mo.clone()] }, proofs);
                c.newest = Some(i.newest);
                c.newest_path = Some(i.newest_path);
                out.push(c);
            }
        }
        out
    }
}

// MARK: duplicates (deep)

/// Identical big files (agents copy meshes, datasets, builds into every stage folder),
/// merged into reflinks: every path stays, contents shared until someone edits one.
/// Only proposed on filesystems that accept reflinks (btrfs, xfs, APFS…), never on ext4/tmpfs.
struct DuplicateRule;

/// Regular files under root as (path, metadata); same filesystem, no symlinks, skips heavy dirs.
fn walk_files(root: &str, mut body: impl FnMut(&str, &std::fs::Metadata)) {
    const SKIP: &[&str] = &[".git", "node_modules", ".build", "Library", ".Trash"];
    let Ok(rm) = std::fs::symlink_metadata(root) else { return };
    let dev = rm.dev();
    let mut stack = vec![root.to_string()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let p = format!("{dir}/{name}");
            let Ok(md) = std::fs::symlink_metadata(&p) else { continue };
            if md.is_dir() {
                if md.dev() == dev && !SKIP.contains(&name.as_str()) {
                    stack.push(p);
                }
            } else if md.is_file() {
                body(&p, &md);
            }
        }
    }
}

/// Can `dir`'s filesystem reflink? Tries two throwaway files, always cleans up.
fn reflink_ok(dir: &str, cache: &mut HashMap<u64, bool>) -> bool {
    let Ok(md) = std::fs::metadata(dir) else { return false };
    if let Some(v) = cache.get(&md.dev()) {
        return *v;
    }
    let pid = std::process::id();
    let (a, b) = (format!("{dir}/.walle-probe-{pid}-a"), format!("{dir}/.walle-probe-{pid}-b"));
    let ok = std::fs::write(&a, vec![1u8; 65536]).is_ok() && clone_file(&a, &b).is_ok();
    let _ = std::fs::remove_file(&a);
    let _ = std::fs::remove_file(&b);
    cache.insert(md.dev(), ok);
    ok
}

fn group_key(p: &str, roots: &[String]) -> String {
    let Some(r) = roots.iter().find(|r| p.starts_with(&format!("{r}/"))) else { return parent(p).to_string() };
    let rel: Vec<&str> = p[r.len() + 1..].split('/').filter(|s| !s.is_empty()).collect();
    let take = 2.min(rel.len().saturating_sub(1));
    let mut parts = vec![r.as_str()];
    parts.extend(&rel[..take]);
    parts.join("/")
}

impl Rule for DuplicateRule {
    fn id(&self) -> &'static str { "dupes.clone" }
    fn summary(&self) -> &'static str { "identical big files merged into reflink clones (lossless; needs btrfs/xfs/APFS)" }
    fn deep(&self) -> bool { true }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        if !ctx.directive.enabled(self.id(), true) {
            return vec![];
        }
        let min_bytes = (ctx.directive.dupe_min_mb * 1_048_576.0) as i64;
        let mut by_size: BTreeMap<i64, Vec<String>> = BTreeMap::new();
        let roots: Vec<String> = ctx.footprint().deep_workspaces().map(|w| w.path.clone())
            .filter(|p| is_dir(p) && ctx.directive.is_protected(p).is_none()).collect();
        for r in &roots {
            (ctx.progress)(&format!("looking for identical files in {}", tilde(r)));
            walk_files(r, |p, md| {
                let size = md.size() as i64;
                if size >= min_bytes && md.nlink() == 1 && ctx.directive.is_protected(p).is_none() {
                    by_size.entry(size).or_default().push(p.to_string());
                }
            });
        }
        let mut probe: HashMap<u64, bool> = HashMap::new();
        // group key = the folder two levels under its root, so proposals read like places
        let mut groups: BTreeMap<String, (Vec<Vec<String>>, i64)> = BTreeMap::new();
        for (size, paths) in &by_size {
            if paths.len() < 2 {
                continue;
            }
            let mut by_head: BTreeMap<String, Vec<&String>> = BTreeMap::new();
            for p in paths {
                if let Some(h) = sha256(p, Some(1 << 20)) {
                    by_head.entry(h).or_default().push(p);
                }
            }
            for ps in by_head.values().filter(|v| v.len() > 1) {
                let mut by_full: BTreeMap<String, Vec<&String>> = BTreeMap::new();
                for p in ps {
                    if let Some(h) = sha256(p, None) {
                        by_full.entry(h).or_default().push(p);
                    }
                }
                for same in by_full.values().filter(|v| v.len() > 1) {
                    let mut sorted: Vec<&String> = same.clone();
                    sorted.sort_by(|a, b| mt(a).total_cmp(&mt(b)));
                    let keep = sorted[0];
                    if !reflink_ok(parent(keep), &mut probe) {
                        continue;
                    }
                    let keep_dev = std::fs::metadata(keep).map(|x| x.dev()).ok();
                    let keep_off = physical_offset(keep);
                    // drop ones that already share blocks with the keeper, or live on another filesystem
                    let dups: Vec<&String> = sorted[1..].iter().copied().filter(|d| {
                        std::fs::metadata(d.as_str()).map(|x| Some(x.dev())).unwrap_or(None) == keep_dev
                            && (keep_off.is_none() || physical_offset(d) != keep_off)
                    }).collect();
                    if dups.is_empty() {
                        continue;
                    }
                    let g = groups.entry(group_key(keep, &roots)).or_default();
                    g.0.push(std::iter::once(keep).chain(dups.iter().copied()).cloned().collect());
                    g.1 += size * dups.len() as i64;
                }
            }
        }
        let mut out = vec![];
        for (key, (sets, bytes)) in groups {
            if bytes < 64 * MB {
                continue;
            }
            let files: usize = sets.iter().map(|s| s.len() - 1).sum();
            let busy = sets.iter().flatten().find(|p| ctx.open.holder(p).is_some() || ctx.now - mtime(p).unwrap_or(ctx.now) < 3600.0);
            let idle = match busy {
                None => Proof::new(true, "idle", "none open or written in the last hour"),
                Some(b) => Proof::new(false, "idle", format!("{} is open or just written", suffix_path(&tilde(b), 40))),
            };
            out.push(Candidate::new(
                self.id(), format!("{files} duplicate file{}", plural(files)), &key, bytes, Tier::Lossless,
                ctx.footprint().agent_for(&key).unwrap_or(Agent::Unknown),
                format!("{} set{} of byte-identical files; every path stays, storage gets shared", sets.len(), plural(sets.len())),
                Action::CloneMerge { sets },
                vec![
                    agent_or(guard::agent(&key, ctx), "agent workspace"),
                    Proof::new(true, "identical", "SHA-256 match, full contents"),
                    idle,
                    Proof::new(true, "lossless", "reflink clone: editing one later won't change the other"),
                ],
            ));
        }
        out
    }
}

// MARK: stale work (deep, judgment)

/// Big folders in your work roots nobody has touched for a week. Always your call.
struct StaleWorkRule;

fn stale_visit(ctx: &Context, dir: &str, depth: usize, min_bytes: i64, window: f64, out: &mut Vec<Candidate>) {
    for c in children(dir).into_iter().filter(|c| is_dir(c) && !file_name(c).starts_with('.')) {
        if ctx.directive.is_protected(&c).is_some() {
            continue;
        }
        let i = m(&c);
        if i.bytes < min_bytes {
            continue;
        }
        if ctx.now - i.newest >= window {
            let mut proofs = vec![agent_or(guard::agent(&c, ctx), "agent workspace")];
            proofs.extend(guard::standard(&c, &i, ctx, true, Some(window), true));
            let mut cand = Candidate::new(
                "agent.stale-output", file_name(&c), &c, i.bytes, Tier::Judgment,
                ctx.footprint().agent_for(&c).unwrap_or(Agent::Unknown),
                format!("agent output nobody has touched in {}+ days", ctx.directive.stale_days as i64),
                Action::Remove { paths: vec![c.clone()] }, proofs);
            cand.newest = Some(i.newest);
            cand.newest_path = Some(i.newest_path);
            out.push(cand);
        } else if depth < 3 {
            stale_visit(ctx, &c, depth + 1, min_bytes, window, out);
        }
    }
}

impl Rule for StaleWorkRule {
    fn id(&self) -> &'static str { "agent.stale-output" }
    fn summary(&self) -> &'static str { "big folders inside agent workspaces untouched for N days (always asks)" }
    fn deep(&self) -> bool { true }

    fn scan(&self, ctx: &Context) -> Vec<Candidate> {
        if !ctx.directive.enabled(self.id(), true) {
            return vec![];
        }
        let min_bytes = (ctx.directive.stale_min_gb * GB as f64) as i64;
        let window = ctx.directive.stale_days * 86400.0;
        let mut out = vec![];
        // Inside agent workspaces only, and never the workspace itself.
        for w in ctx.footprint().deep_workspaces() {
            if !is_dir(&w.path) || ctx.directive.is_protected(&w.path).is_some() {
                continue;
            }
            (ctx.progress)(&format!("measuring output in {}", tilde(&w.path)));
            stale_visit(ctx, &w.path, 1, min_bytes, window, &mut out);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> String {
        let d = std::env::temp_dir().join(format!("walle-rules-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d.to_string_lossy().into_owned()
    }

    #[test]
    fn version_key_orders_numerically() {
        let mut v = vec!["2.1.10", "2.1.9", "2.0.100", "10.0.0"];
        v.sort_by_key(|s| version_key(s));
        assert_eq!(v, ["2.0.100", "2.1.9", "2.1.10", "10.0.0"]);
        assert_eq!(version_key("v1.2-beta3"), vec![1, 2, 3]);
    }

    #[test]
    fn group_key_is_two_levels_under_root() {
        let roots = vec!["/w/proj".to_string()];
        assert_eq!(group_key("/w/proj/a/b/c/file.bin", &roots), "/w/proj/a/b");
        assert_eq!(group_key("/w/proj/a/file.bin", &roots), "/w/proj/a");
        assert_eq!(group_key("/w/proj/file.bin", &roots), "/w/proj");
        assert_eq!(group_key("/x/y/file.bin", &roots), "/x/y");
    }

    #[test]
    fn guess_agent_and_fmt() {
        assert_eq!(guess_agent("My-Codex-run"), Agent::Codex);
        assert_eq!(guess_agent("claude-eval"), Agent::Claude);
        assert_eq!(guess_agent("tmp123"), Agent::Unknown);
        assert_eq!(fmt_bytes(2_500_000_000), "2.5 GB");
        assert_eq!(fmt_bytes(12_000_000), "12 MB");
    }

    #[test]
    fn walk_files_skips_heavy_dirs_and_links() {
        let d = tmp("walk");
        std::fs::create_dir_all(format!("{d}/a/node_modules")).unwrap();
        std::fs::create_dir_all(format!("{d}/a/.git")).unwrap();
        std::fs::write(format!("{d}/a/keep.bin"), b"x").unwrap();
        std::fs::write(format!("{d}/a/node_modules/skip.bin"), b"x").unwrap();
        std::fs::write(format!("{d}/a/.git/skip.bin"), b"x").unwrap();
        std::os::unix::fs::symlink(format!("{d}/a/keep.bin"), format!("{d}/a/link.bin")).unwrap();
        let mut seen = vec![];
        walk_files(&d, |p, _| seen.push(p.to_string()));
        assert_eq!(seen, vec![format!("{d}/a/keep.bin")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn reflink_probe_cleans_up() {
        let d = tmp("probe");
        let mut cache = HashMap::new();
        let _ = reflink_ok(&d, &mut cache); // true or false depending on the filesystem
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0, "probe files must be removed");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn git_garbage_files_finds_tmp_only() {
        let d = tmp("git");
        std::fs::create_dir_all(format!("{d}/objects/pack")).unwrap();
        std::fs::create_dir_all(format!("{d}/objects/ab")).unwrap();
        std::fs::create_dir_all(format!("{d}/objects/info")).unwrap();
        for f in ["objects/pack/tmp_pack_X", "objects/pack/pack-1.pack", "objects/ab/tmp_obj_Y", "objects/ab/cdef", "objects/info/tmp_obj_Z"] {
            std::fs::write(format!("{d}/{f}"), b"x").unwrap();
        }
        let mut got = git_garbage_files(&d);
        got.sort();
        assert_eq!(got, vec![format!("{d}/objects/ab/tmp_obj_Y"), format!("{d}/objects/pack/tmp_pack_X")]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn all_rules_have_unique_ids() {
        let ids: Vec<&str> = all().iter().map(|r| r.id()).collect();
        let mut u = ids.clone();
        u.sort();
        u.dedup();
        assert_eq!(ids.len(), 12);
        assert_eq!(u.len(), 12);
    }
}
