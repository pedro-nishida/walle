use crate::directive::Directive;
use crate::fs::*;
use crate::guards::{age, Context};
use crate::model::*;
use crate::rules;
use std::collections::{BTreeMap, BTreeSet};

pub fn fmt_bytes(b: i64) -> String {
    let d = b as f64;
    if d >= 1e12 { format!("{:.1} TB", d / 1e12) }
    else if d >= 1e9 { format!("{:.1} GB", d / 1e9) }
    else if d >= 1e6 { format!("{:.0} MB", d / 1e6) }
    else if d >= 1e3 { format!("{:.0} KB", d / 1e3) }
    else { format!("{b} B") }
}

/// Run the rules and guard what they find. `only` restricts to one rule id/prefix.
/// Rules find leads; every candidate carries the proofs the guards produced.
pub fn scan(deep: bool, only: Option<&str>, directive: Directive, progress: Box<dyn Fn(&str)>) -> ScanResult {
    let t0 = now();
    let disk = DiskStatus::current();
    let ctx = Context::new(directive.clone(), deep, progress);
    let (mut all, mut adv) = (Vec::<Candidate>::new(), Vec::<Advisory>::new());
    for r in rules::all() {
        if let Some(o) = only {
            if !r.id().starts_with(o) && !o.starts_with(r.id()) { continue; }
        }
        if r.deep() && !deep && only.is_none() { continue; }
        (ctx.progress)(r.summary());
        all.extend(r.scan(&ctx));
        adv.extend(r.advise(&ctx));
    }
    // Protected paths never show up unless the rule itself flagged them.
    all.retain(|c| c.action.touched().iter().all(|p| directive.is_protected(p).is_none()) || !c.cleared());
    all.sort_by(|a, b| b.bytes.cmp(&a.bytes));

    // A path inside another candidate that removes it is already covered.
    fn removes(a: &Action) -> Vec<String> {
        match a {
            Action::Remove { paths } => paths.clone(),
            Action::Empty { dir } => vec![dir.clone()],
            Action::Many { actions } => actions.iter().flat_map(removes).collect(),
            _ => vec![],
        }
    }
    let mut kept: Vec<Candidate> = vec![];
    for c in all {
        let touched = c.action.touched();
        let covered = kept.iter().any(|k| {
            removes(&k.action).iter().any(|t| touched.iter().all(|p| p == t || p.starts_with(&format!("{t}/"))))
        });
        if !covered { kept.push(c); }
    }

    let (cleared, held): (Vec<_>, Vec<_>) = kept.into_iter().partition(|c| c.cleared());
    let mut ready = group(cleared);
    ready.sort_by(|a, b| (a.tier, -a.bytes).cmp(&(b.tier, -b.bytes)));
    let mut all_saved = ready.clone();
    all_saved.extend(held.iter().cloned());
    last_scan_save(&all_saved);
    adv.sort_by(|a, b| b.bytes.cmp(&a.bytes));
    ScanResult {
        at: now(), disk, candidates: ready, held_back: held, advisories: adv,
        seconds: now() - t0, workspaces: ctx.footprint().workspaces.len(),
    }
}

/// Many small rows of the same kind read better as one: "9 small scratch dirs".
fn group(cs: Vec<Candidate>) -> Vec<Candidate> {
    let small = 500 * MB;
    let groupable = ["agent.scratch", "git.unreachable", "git.garbage"];
    let (mut out, mut buckets) = (vec![], BTreeMap::<String, Vec<Candidate>>::new());
    for c in cs {
        if c.bytes < small && groupable.contains(&c.rule.as_str()) { buckets.entry(c.rule.clone()).or_default().push(c); }
        else { out.push(c); }
    }
    for (rule, g) in buckets {
        if g.len() < 3 { out.extend(g); continue; }
        let name = match rule.as_str() {
            "agent.scratch" => "small agent scratch dirs",
            "git.unreachable" => "repos with unreachable git objects",
            _ => "repos with dead git temp files",
        };
        let paths: Vec<&str> = g.iter().map(|c| c.path.as_str()).collect();
        let mut common = parent(paths[0]).to_string();
        while !paths.iter().all(|p| p.starts_with(&format!("{common}/"))) && common.len() > 1 { common = parent(&common).to_string(); }
        if common.len() <= 1 || common == home() {
            let places: BTreeSet<String> = paths.iter().map(|p| tilde(parent(p))).collect();
            common = if places.len() == 1 { places.into_iter().next().unwrap() } else { format!("{} places", places.len()) };
        }
        let first = &g[0];
        let newest = g.iter().filter_map(|c| c.newest).fold(None, |m: Option<f64>, x| Some(m.map_or(x, |y| y.max(x))));
        let names: Vec<&str> = g.iter().take(4).map(|c| file_name(&c.path)).collect();
        let agents: BTreeSet<Agent> = g.iter().map(|c| c.agent).collect();
        let mut c = Candidate::new(
            &rule, format!("{} {}", g.len(), name), &common, g.iter().map(|c| c.bytes).sum(), first.tier,
            if agents.len() == 1 { first.agent } else { Agent::Unknown },
            format!("{} · {}{}", first.why, names.join(", "), if g.len() > 4 { ", …" } else { "" }),
            Action::Many { actions: g.iter().map(|c| c.action.clone()).collect() },
            first.proofs.iter().map(|p| {
                if p.check == "quiet" && newest.is_some() {
                    Proof::new(true, "quiet", format!("newest file in any of them is {} old", age(newest.unwrap(), now())))
                } else { Proof::new(true, &p.check, format!("all {} passed", g.len())) }
            }).collect(),
        );
        c.newest = newest;
        out.push(c);
    }
    out
}

// MARK: last scan, so `walle clean <id>` acts on exactly what you were shown

fn last_scan_file() -> String { format!("{}/last-scan.json", Directive::dir()) }

pub fn last_scan_save(cs: &[Candidate]) {
    let _ = std::fs::create_dir_all(Directive::dir());
    if let Ok(b) = serde_json::to_vec(cs) {
        let tmp = format!("{}.tmp", last_scan_file());
        if std::fs::write(&tmp, b).is_ok() { let _ = std::fs::rename(tmp, last_scan_file()); }
    }
}

pub fn last_scan_load() -> Vec<Candidate> {
    std::fs::read(last_scan_file()).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
}

pub fn last_scan_age() -> Option<f64> { mtime(&last_scan_file()).map(|m| now() - m) }

pub fn last_scan_drop(ids: &BTreeSet<String>) {
    let left: Vec<Candidate> = last_scan_load().into_iter().filter(|c| !ids.contains(&c.id)).collect();
    // shortcut: rewriting refreshes the file's mtime, so a drop makes the scan look newer; fine for the 1h reuse window.
    last_scan_save(&left);
}
