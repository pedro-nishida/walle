//! Applying a candidate (Compactor.swift), the holding bay (rescue/purge) and the ledger (Ledger.swift).
use crate::directive::Directive;
use crate::fs::*;
use crate::guards::age;
use crate::model::{Action, Candidate, Tier, MB};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::fs::MetadataExt;

/// Serializes tests that point HOME / WALLE_HOME at a tempdir (process-global env).
#[cfg(test)]
pub static TEST_ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub struct Report {
    pub id: String,
    pub title: String,
    /// Measured with statvfs before/after.
    pub freed: i64,
    /// Went to the holding bay (not freed yet).
    pub held: bool,
    pub note: String,
}

/// Re-checks guards right before acting, then does it. Err(reason) = nothing was (fully) done.
/// - hold: move removals to the holding bay instead of deleting (auto mode).
/// - force: unlock write-protected trees the candidate flagged; also lets a removal that
///   can't be held (different volume than the bay) be deleted directly.
pub fn run(c: &Candidate, hold: bool, force: bool, d: &Directive) -> Result<Report, String> {
    run_with(c, hold, force, d, &OpenFiles::load())
}

pub fn run_with(c: &Candidate, hold: bool, force: bool, d: &Directive, open: &OpenFiles) -> Result<Report, String> {
    let before = DiskStatus::current().free;
    let (mut note, mut held) = (String::new(), false);
    recheck(c, d, open, force)?;
    perform(&c.action, c, hold, force, d, &mut note, &mut held)?;
    let freed = (DiskStatus::current().free - before).max(0);
    ledger::append(ledger::Event::new(
        if held { ledger::Kind::Held } else { ledger::Kind::Compacted },
        Some(&c.rule), Some(&c.path), Some(if held { c.bytes } else { freed }), None));
    if !held && freed < c.bytes / 3 && c.bytes > 100 * MB && note.is_empty() {
        note = "freed less than its size: some blocks are shared with other files (reflinks/snapshots)".into();
    }
    Ok(Report { id: c.id.clone(), title: c.title.clone(), freed, held, note })
}

fn perform(a: &Action, c: &Candidate, hold: bool, force: bool, d: &Directive, note: &mut String, held: &mut bool) -> Result<(), String> {
    match a {
        Action::Many { actions } => {
            for x in actions {
                perform(x, c, hold, force, d, note, held)?;
            }
        }
        Action::Remove { paths } => {
            let live: Vec<&String> = paths.iter().filter(|p| exists(p)).collect();
            if hold && c.tier != Tier::Regenerable && c.tier != Tier::Lossless {
                match Holding::hold(c, &live)? {
                    HoldResult::Held => {
                        *held = true;
                        *note = format!("in holding bay for {}h, `walle rescue {}` to undo", d.hold_hours as i64, c.id);
                        return Ok(());
                    }
                    HoldResult::OtherVolume if force => {
                        *note = "on another volume than the holding bay: removed directly (--force)".into();
                    }
                    HoldResult::OtherVolume => {
                        return Err(format!(
                            "{} is on another volume than the holding bay ({}), so it can't be held for rescue; rerun with --force to delete it directly",
                            tilde(&c.path), tilde(&Holding::dir())));
                    }
                }
            }
            for p in live {
                remove(p, force)?;
            }
        }
        Action::Empty { dir } => {
            for p in children(dir) {
                remove(&p, force)?;
            }
        }
        Action::CloneMerge { sets } => {
            let (mut n, mut skipped, mut why) = (0, 0, String::new());
            for s in sets {
                if s.len() < 2 {
                    continue;
                }
                let (a, b, e) = clone_merge(&s[0], &s[1..])?;
                n += a;
                skipped += b;
                if why.is_empty() {
                    why = e;
                }
            }
            *note = format!("{n} files now share storage");
            if skipped > 0 {
                note.push_str(&format!(", {skipped} skipped ({})", if why.is_empty() { "changed since the scan".into() } else { why }));
            }
        }
        Action::GitPrune { repo, expire } => {
            let git = which("git").unwrap_or_else(|| "git".into());
            let st = run_status(&git, &["-C", repo, "prune", &format!("--expire={expire}")]);
            if st != 0 {
                return Err(format!("git prune exited {st}"));
            }
        }
    }
    Ok(())
}

/// The real git dir of a work tree (a worktree's .git is a file pointing elsewhere).
fn git_dir(work: &str) -> String {
    let g = format!("{work}/.git");
    if let Ok(txt) = fs::read_to_string(&g) {
        if let Some(rest) = txt.strip_prefix("gitdir:") {
            let d = rest.trim();
            return if d.starts_with('/') { d.to_string() } else { format!("{work}/{d}") };
        }
    }
    g
}

fn recheck(c: &Candidate, d: &Directive, open: &OpenFiles, force: bool) -> Result<(), String> {
    let touched = c.action.touched();
    if !touched.iter().any(|p| exists(p)) {
        return Err("already gone".into());
    }
    for p in &touched {
        if let Some(r) = d.is_protected(p) {
            return Err(format!("guard failed: {} is protected ({r})", tilde(p)));
        }
        // A git prune only touches unreachable objects: what matters is the object store, not
        // someone working in the checkout.
        let scope = if matches!(c.action, Action::GitPrune { .. }) { format!("{}/objects", git_dir(p)) } else { p.clone() };
        if let Some((proc_, f)) = open.holder(&scope) {
            return Err(format!("guard failed: {proc_} has {} open", tilde(&f)));
        }
    }
    if c.needs_force && !force {
        return Err("guard failed: write-protected; rerun with --force if you mean it".into());
    }
    // Quiet window again: something may have been written since the scan.
    const QUIET_RULES: &[&str] = &["agent.scratch", "agent.stale-output", "codex.undo", "codex.worktrees", "agent.transcripts", "analyst.find"];
    if QUIET_RULES.contains(&c.rule.as_str()) {
        let window = if c.rule == "agent.stale-output" { d.stale_days * 86400.0 } else { d.quiet() };
        for p in &touched {
            let i = measure(p, &|_| false);
            if i.exists && now() - i.newest < window {
                return Err(format!("guard failed: {} was written {} ago", tilde(&i.newest_path), age(i.newest, now())));
            }
        }
    }
    Ok(())
}

fn chmod_writable(p: &str) {
    run_status(&which("chmod").unwrap_or_else(|| "chmod".into()), &["-R", "u+w", p]);
}

/// Removes a file, symlink (the link only) or tree. Never follows symlinks.
fn rm(p: &str) -> std::io::Result<()> {
    if fs::symlink_metadata(p)?.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) }
}

fn remove(p: &str, force: bool) -> Result<(), String> {
    match rm(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) if !force => Err(format!("{}: {e}", tilde(p))),
        Err(_) => {
            chmod_writable(p);
            rm(p).map_err(|e| format!("{}: {e}", tilde(p)))
        }
    }
}

/// Replace each dup with a reflink of `keep`, after re-verifying contents:
/// clone to a temp name, copy mode/mtime, atomic rename over the dup.
/// Returns (merged, skipped, first reason a file was skipped). A filesystem without reflinks
/// (ext4, tmpfs…) skips instead of failing: nothing is lost and nothing is changed.
fn clone_merge(keep: &str, dups: &[String]) -> Result<(usize, usize, String), String> {
    let want = sha256(keep, None).ok_or_else(|| "already gone".to_string())?;
    let keep_ino = fs::metadata(keep).map(|m| (m.dev(), m.ino())).ok();
    let (mut n, mut skipped, mut why) = (0, 0, String::new());
    for d in dups {
        let Ok(dm) = fs::symlink_metadata(d) else { skipped += 1; continue };
        // changed since scan, a symlink, or already the same inode: leave it
        if !dm.is_file() || Some((dm.dev(), dm.ino())) == keep_ino || sha256(d, None).as_deref() != Some(want.as_str()) {
            skipped += 1;
            continue;
        }
        let tmp = format!("{d}.walle-clone");
        let _ = fs::remove_file(&tmp);
        if let Err(e) = clone_file(keep, &tmp) {
            skipped += 1;
            if why.is_empty() {
                why = format!("this filesystem can't reflink ({e})");
            }
            continue;
        }
        let fixed = fs::OpenOptions::new().write(true).open(&tmp).and_then(|f| {
            f.set_modified(dm.modified()?)
        }).and_then(|_| fs::set_permissions(&tmp, dm.permissions()));
        if let Err(e) = fixed.and_then(|_| fs::rename(&tmp, d)) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("couldn't replace {}: {e}", tilde(d)));
        }
        n += 1;
    }
    Ok((n, skipped, why))
}

// MARK: holding bay

/// Auto-mode removals wait here so `walle rescue` can put them back. Same volume, so moving in
/// is instant. Space comes back when the bay is purged: after holdHours, or sooner, oldest
/// first, when free space drops under the floor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hold {
    pub id: String,
    pub rule: String,
    pub title: String,
    pub bytes: i64,
    pub at: Ts,
    pub items: Vec<HoldItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HoldItem {
    pub original: String,
    pub stored: String,
}

pub enum HoldResult {
    Held,
    /// Something isn't on the bay's volume: nothing was moved.
    OtherVolume,
}

pub struct Holding;

impl Holding {
    pub fn dir() -> String {
        format!("{}/holding", Directive::dir())
    }

    fn hold(c: &Candidate, paths: &[&String]) -> Result<HoldResult, String> {
        if paths.is_empty() {
            return Ok(HoldResult::Held);
        }
        let bay = format!("{}/{}-{}", Holding::dir(), now() as i64, c.id);
        fs::create_dir_all(&bay).map_err(|e| format!("can't create holding bay: {e}"))?;
        let bay_dev = fs::metadata(&bay).map(|m| m.dev()).map_err(|e| e.to_string())?;
        let same = paths.iter().all(|p| fs::symlink_metadata(p.as_str()).map(|m| m.dev() == bay_dev).unwrap_or(false));
        if !same {
            let _ = fs::remove_dir(&bay);
            return Ok(HoldResult::OtherVolume);
        }
        let mut items = vec![];
        let mut failure = None;
        for (i, p) in paths.iter().enumerate() {
            let dest = format!("{bay}/{i}-{}", file_name(p));
            match fs::rename(p.as_str(), &dest) {
                Ok(()) => items.push(HoldItem { original: p.to_string(), stored: dest }),
                Err(e) => {
                    failure = Some(format!("can't move {} to the holding bay: {e}", tilde(p)));
                    break;
                }
            }
        }
        // Write the manifest even after a partial move, so what already moved stays rescuable.
        if !items.is_empty() {
            let h = Hold { id: c.id.clone(), rule: c.rule.clone(), title: c.title.clone(), bytes: c.bytes, at: now(), items };
            let json = serde_json::to_vec_pretty(&h).map_err(|e| e.to_string())?;
            fs::write(format!("{bay}/manifest.json"), json).map_err(|e| format!("can't write the rescue manifest: {e}"))?;
        } else {
            let _ = fs::remove_dir(&bay);
        }
        match failure {
            Some(f) => Err(f),
            None => Ok(HoldResult::Held),
        }
    }

    /// (bay dir, hold), oldest first.
    pub fn list() -> Vec<(String, Hold)> {
        let mut v: Vec<(String, Hold)> = children(&Holding::dir())
            .into_iter()
            .filter_map(|bay| {
                let h: Hold = serde_json::from_slice(&fs::read(format!("{bay}/manifest.json")).ok()?).ok()?;
                Some((bay, h))
            })
            .collect();
        v.sort_by(|a, b| a.1.at.total_cmp(&b.1.at));
        v
    }

    /// Put a held candidate back (all bays whose id or dir suffix matches `id`).
    pub fn rescue(id: &str) -> Result<Hold, String> {
        let bays: Vec<(String, Hold)> = Holding::list().into_iter().filter(|(b, h)| h.id == id || b.ends_with(id)).collect();
        let Some((_, first)) = bays.first() else {
            return Err(format!("nothing with id {id} in the holding bay"));
        };
        let mut merged = first.clone();
        merged.items = bays.iter().flat_map(|(_, h)| h.items.clone()).collect();
        for (bay, h) in &bays {
            Holding::restore(bay, h)?;
        }
        Ok(merged)
    }

    fn restore(bay: &str, h: &Hold) -> Result<(), String> {
        for it in &h.items {
            if exists(&it.original) {
                return Err(format!("{} exists again; not overwriting", tilde(&it.original)));
            }
            fs::create_dir_all(parent(&it.original)).map_err(|e| e.to_string())?;
            fs::rename(&it.stored, &it.original).map_err(|e| format!("couldn't restore {}: {e}", tilde(&it.original)))?;
        }
        let _ = fs::remove_dir_all(bay);
        ledger::append(ledger::Event::new(ledger::Kind::Rescued, Some(&h.rule), h.items.first().map(|i| i.original.as_str()), Some(h.bytes), None));
        Ok(())
    }

    /// Purge expired holds, and (under pressure) the oldest ones until above the floor.
    /// `all` purges everything. Returns bytes freed.
    pub fn purge(d: &Directive, all: bool) -> i64 {
        let mut total = 0;
        let floor = (d.floor_gb * 1e9) as i64;
        for (bay, h) in Holding::list() {
            let expired = now() - h.at > d.hold_hours * 3600.0;
            let pressure = DiskStatus::current().free < floor;
            if !(all || expired || pressure) {
                continue;
            }
            let before = DiskStatus::current().free;
            chmod_writable(&bay);
            let _ = fs::remove_dir_all(&bay);
            let freed = (DiskStatus::current().free - before).max(0);
            total += freed;
            ledger::append(ledger::Event::new(ledger::Kind::Purged, Some(&h.rule), h.items.first().map(|i| i.original.as_str()), Some(freed), None));
        }
        total
    }
}

// MARK: ledger

/// Every disk sample and every decision, append-only in ~/.walle/ledger.jsonl. It powers the
/// burn-rate forecast and `walle report`. Timestamps are epoch seconds (f64).
pub mod ledger {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Write;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "lowercase")]
    pub enum Kind {
        /// free-space reading
        Sample,
        Approved,
        Declined,
        /// walle did it; bytes = measured freed
        Compacted,
        Held,
        Rescued,
        Purged,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Event {
        pub at: Ts,
        pub kind: Kind,
        pub rule: Option<String>,
        pub path: Option<String>,
        pub bytes: Option<i64>,
        pub free: Option<i64>,
    }

    impl Event {
        pub fn new(kind: Kind, rule: Option<&str>, path: Option<&str>, bytes: Option<i64>, free: Option<i64>) -> Event {
            Event { at: now(), kind, rule: rule.map(String::from), path: path.map(String::from), bytes, free }
        }
    }

    pub fn file() -> String {
        format!("{}/ledger.jsonl", Directive::dir())
    }

    pub fn append(e: Event) {
        let _ = fs::create_dir_all(Directive::dir());
        let Ok(mut line) = serde_json::to_vec(&e) else { return };
        line.push(b'\n');
        if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(file()) {
            let _ = f.write_all(&line);
        }
    }

    pub fn all() -> Vec<Event> {
        let Ok(txt) = fs::read_to_string(file()) else { return vec![] };
        txt.lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    /// Record a free-space sample (at most one per 5 minutes).
    pub fn sample(disk: DiskStatus) -> DiskStatus {
        let recent = all().iter().rev().find(|e| e.kind == Kind::Sample).map_or(false, |l| now() - l.at < 300.0);
        if !recent {
            append(Event::new(Kind::Sample, None, None, None, Some(disk.free)));
        }
        disk
    }

    /// rule -> (approved, declined, rescued)
    pub fn approvals() -> BTreeMap<String, (u32, u32, u32)> {
        let mut m: BTreeMap<String, (u32, u32, u32)> = BTreeMap::new();
        for e in all() {
            let Some(r) = e.rule else { continue };
            let v = m.entry(r).or_default();
            match e.kind {
                Kind::Approved => v.0 += 1,
                Kind::Declined => v.1 += 1,
                Kind::Rescued => v.2 += 1,
                _ => {}
            }
        }
        m
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Forecast {
        /// Bytes consumed per hour over the window (net of your cleanups).
        pub bytes_per_hour: f64,
        pub hours_to_full: Option<f64>,
        pub window: f64,
        pub samples: usize,
    }

    /// Burn rate from free-space samples. Cleanups make the line jump up, so what walle freed
    /// in the window is added back to measure what the agents actually wrote.
    pub fn forecast(events: &[Event], hours: f64, disk: DiskStatus) -> Option<Forecast> {
        let since = now() - hours * 3600.0;
        let samples: Vec<&Event> = events.iter().filter(|e| e.kind == Kind::Sample && e.at >= since && e.free.is_some()).collect();
        let first = samples.first()?;
        if samples.len() < 2 {
            return None;
        }
        let span = (now() - first.at) / 3600.0;
        if span < 0.5 {
            return None;
        }
        let freed: i64 = events
            .iter()
            .filter(|e| matches!(e.kind, Kind::Compacted | Kind::Purged) && e.at >= first.at)
            .map(|e| e.bytes.unwrap_or(0).max(0))
            .sum();
        let consumed = (first.free? - disk.free + freed) as f64;
        let rate = (consumed / span).max(0.0);
        Some(Forecast {
            bytes_per_hour: rate,
            hours_to_full: (rate > 1.0).then(|| disk.free as f64 / rate),
            window: span,
            samples: samples.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Agent, Candidate};

    struct Env {
        root: std::path::PathBuf,
        old: (Option<String>, Option<String>),
        _g: std::sync::MutexGuard<'static, ()>,
    }

    impl Env {
        fn new(name: &str) -> Env {
            let g = TEST_ENV.lock().unwrap_or_else(|e| e.into_inner());
            let root = std::env::temp_dir().join(format!("walle-test-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(&root).unwrap();
            let old = (std::env::var("HOME").ok(), std::env::var("WALLE_HOME").ok());
            std::env::set_var("HOME", &root);
            std::env::set_var("WALLE_HOME", root.join(".walle"));
            Env { root, old, _g: g }
        }
        fn p(&self, rel: &str) -> String {
            self.root.join(rel).to_string_lossy().into_owned()
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            for (k, v) in [("HOME", &self.old.0), ("WALLE_HOME", &self.old.1)] {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn cand(path: &str, action: Action, tier: Tier) -> Candidate {
        Candidate::new("test.rule", "test", path, 10, tier, Agent::Claude, "why", action, vec![])
    }

    #[test]
    fn hold_then_rescue_then_purge() {
        let e = Env::new("hold");
        let victim = e.p("work/old-output");
        fs::create_dir_all(&victim).unwrap();
        fs::write(format!("{victim}/f.txt"), "hello").unwrap();
        let c = cand(&victim, Action::Remove { paths: vec![victim.clone()] }, Tier::Orphan);
        let d = Directive::default();

        let r = run_with(&c, true, false, &d, &OpenFiles::empty()).unwrap();
        assert!(r.held && !exists(&victim));
        assert_eq!(Holding::list().len(), 1);

        Holding::rescue(&c.id).unwrap();
        assert_eq!(fs::read_to_string(format!("{victim}/f.txt")).unwrap(), "hello");
        assert!(Holding::list().is_empty());

        run_with(&c, true, false, &d, &OpenFiles::empty()).unwrap();
        Holding::purge(&d, true);
        assert!(Holding::list().is_empty() && !exists(&victim));
        let kinds: Vec<_> = ledger::all().iter().map(|x| x.kind).collect();
        assert!(kinds.contains(&ledger::Kind::Held) && kinds.contains(&ledger::Kind::Rescued) && kinds.contains(&ledger::Kind::Purged));
    }

    #[test]
    fn rescue_refuses_to_overwrite() {
        let e = Env::new("overwrite");
        let victim = e.p("a");
        fs::write(&victim, "x").unwrap();
        let c = cand(&victim, Action::Remove { paths: vec![victim.clone()] }, Tier::Orphan);
        run_with(&c, true, false, &Directive::default(), &OpenFiles::empty()).unwrap();
        fs::write(&victim, "new").unwrap();
        assert!(Holding::rescue(&c.id).is_err());
        assert_eq!(fs::read_to_string(&victim).unwrap(), "new");
    }

    #[test]
    fn protected_path_is_never_removed() {
        let e = Env::new("protect");
        let victim = e.p(".ssh/id");
        fs::create_dir_all(e.p(".ssh")).unwrap();
        fs::write(&victim, "k").unwrap();
        let c = cand(&victim, Action::Remove { paths: vec![victim.clone()] }, Tier::Regenerable);
        let err = run_with(&c, false, true, &Directive::default(), &OpenFiles::empty()).err().unwrap();
        assert!(err.contains("protected"), "{err}");
        assert!(exists(&victim));
    }

    #[test]
    fn open_file_blocks_removal() {
        let e = Env::new("open");
        let victim = e.p("busy");
        fs::create_dir_all(&victim).unwrap();
        let f = fs::File::create(format!("{victim}/log")).unwrap();
        let open = OpenFiles::load();
        let c = cand(&victim, Action::Remove { paths: vec![victim.clone()] }, Tier::Regenerable);
        let r = run_with(&c, false, false, &Directive::default(), &open);
        drop(f);
        if std::path::Path::new("/proc/self/fd").exists() {
            assert!(r.err().unwrap().contains("open"));
        }
        assert!(exists(&victim));
    }

    #[test]
    fn clone_merge_never_loses_data() {
        let e = Env::new("clone");
        let (a, b) = (e.p("a.bin"), e.p("b.bin"));
        fs::write(&a, vec![7u8; 4096]).unwrap();
        fs::write(&b, vec![7u8; 4096]).unwrap();
        let (n, skipped, why) = clone_merge(&a, std::slice::from_ref(&b)).unwrap();
        // Either the filesystem reflinked, or it couldn't and said why. Content is intact either way.
        assert_eq!(n + skipped, 1);
        if n == 0 {
            assert!(why.contains("reflink"), "{why}");
        }
        assert_eq!(fs::read(&b).unwrap(), vec![7u8; 4096]);
        assert!(!exists(&format!("{b}.walle-clone")));
        // different content is left alone
        fs::write(&b, "different").unwrap();
        assert_eq!(clone_merge(&a, std::slice::from_ref(&b)).unwrap().0, 0);
        assert_eq!(fs::read_to_string(&b).unwrap(), "different");
    }

    #[test]
    fn empty_keeps_the_directory() {
        let e = Env::new("empty");
        let dir = e.p("cache");
        fs::create_dir_all(format!("{dir}/sub")).unwrap();
        fs::write(format!("{dir}/sub/x"), "x").unwrap();
        fs::write(format!("{dir}/y"), "y").unwrap();
        let c = cand(&dir, Action::Empty { dir: dir.clone() }, Tier::Regenerable);
        run_with(&c, false, false, &Directive::default(), &OpenFiles::empty()).unwrap();
        assert!(is_dir(&dir) && children(&dir).is_empty());
    }

    #[test]
    fn forecast_adds_back_freed_bytes() {
        let _g = TEST_ENV.lock().unwrap_or_else(|e| e.into_inner());
        let s = |at: Ts, free: i64| ledger::Event { at, kind: ledger::Kind::Sample, rule: None, path: None, bytes: None, free: Some(free) };
        let t = now();
        let ev = vec![
            s(t - 7200.0, 100_000_000_000),
            s(t - 60.0, 98_000_000_000),
            ledger::Event { at: t - 3600.0, kind: ledger::Kind::Compacted, rule: None, path: None, bytes: Some(1_000_000_000), free: None },
        ];
        let f = ledger::forecast(&ev, 12.0, DiskStatus { total: 0, free: 98_000_000_000 }).unwrap();
        // 2 GB dropped + 1 GB freed by walle = 3 GB written over ~2h
        assert!((f.bytes_per_hour - 1.5e9).abs() < 0.1e9, "{}", f.bytes_per_hour);
    }
}
