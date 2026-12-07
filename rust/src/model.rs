use crate::fs::{DiskStatus, Ts};
use serde::{Deserialize, Serialize};

/// How much it costs you if walle is wrong about a candidate. Ordered safest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    /// Nothing is lost at all (identical files merged into reflinks).
    Lossless,
    /// Rebuilt or re-downloaded on demand.
    Regenerable,
    /// Leftovers nothing points to anymore.
    Orphan,
    /// Might be someone's work. walle only ever proposes these.
    Judgment,
}

impl Tier {
    pub fn blurb(self) -> &'static str {
        match self {
            Tier::Lossless => "nothing is lost",
            Tier::Regenerable => "rebuilds on demand",
            Tier::Orphan => "nothing points to it",
            Tier::Judgment => "your call",
        }
    }
}

/// Who most likely produced the exhaust.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    Codex,
    Claude,
    Git,
    Browser,
    Packages,
    Xcode,
    Apps,
    You,
    Unknown,
}

impl Agent {
    pub fn label(self) -> &'static str {
        match self {
            Agent::Codex => "codex",
            Agent::Claude => "claude",
            Agent::Git => "git",
            Agent::Browser => "browser",
            Agent::Packages => "pkg mgr",
            Agent::Xcode => "xcode",
            Agent::Apps => "app",
            Agent::You => "you",
            Agent::Unknown => "?",
        }
    }
}

/// What compacting a candidate actually does.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Action {
    /// Remove these paths (whole trees).
    Remove { paths: Vec<String> },
    /// Remove the *contents* of a directory, keep the directory itself.
    Empty { dir: String },
    /// Replace every file after the first in each set with a reflink of the first.
    CloneMerge { sets: Vec<Vec<String>> },
    /// `git prune --expire=<expire>` in a repository.
    GitPrune { repo: String, expire: String },
    /// Several small actions shown as one row.
    Many { actions: Vec<Action> },
}

impl Action {
    pub fn verb(&self) -> &'static str {
        match self {
            Action::Remove { .. } => "remove",
            Action::Empty { .. } => "empty",
            Action::CloneMerge { .. } => "clone-merge",
            Action::GitPrune { .. } => "git prune",
            Action::Many { .. } => "batch",
        }
    }

    /// Paths this action touches (for guards and the rescue manifest).
    pub fn touched(&self) -> Vec<String> {
        match self {
            Action::Remove { paths } => paths.clone(),
            Action::Empty { dir } => vec![dir.clone()],
            Action::CloneMerge { sets } => sets.iter().flatten().cloned().collect(),
            Action::GitPrune { repo, .. } => vec![repo.clone()],
            Action::Many { actions } => actions.iter().flat_map(|a| a.touched()).collect(),
        }
    }
}

/// One proof point: a check walle ran, and whether it passed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proof {
    pub ok: bool,
    pub check: String,
    pub detail: String,
}

impl Proof {
    pub fn new(ok: bool, check: &str, detail: impl Into<String>) -> Proof {
        Proof { ok, check: check.into(), detail: detail.into() }
    }
}

/// Something walle thinks you can reclaim, plus everything it checked.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub rule: String,
    pub title: String,
    pub path: String,
    pub bytes: i64,
    pub tier: Tier,
    pub agent: Agent,
    pub why: String,
    pub action: Action,
    pub proofs: Vec<Proof>,
    pub newest: Option<Ts>,
    pub newest_path: Option<String>,
    /// Read-only trees need an explicit OK before walle makes them writable.
    #[serde(default)]
    pub needs_force: bool,
}

impl Candidate {
    #[allow(clippy::too_many_arguments)]
    pub fn new(rule: &str, title: impl Into<String>, path: &str, bytes: i64, tier: Tier, agent: Agent,
               why: impl Into<String>, action: Action, proofs: Vec<Proof>) -> Candidate {
        Candidate {
            id: Candidate::make_id(rule, path),
            rule: rule.into(),
            title: title.into(),
            path: path.into(),
            bytes,
            tier,
            agent,
            why: why.into(),
            action,
            proofs,
            newest: None,
            newest_path: None,
            needs_force: false,
        }
    }

    /// All guards passed.
    pub fn cleared(&self) -> bool {
        self.proofs.iter().all(|p| p.ok)
    }

    /// Short stable id so `walle compact 3fa9c1` works across scans (FNV-1a, last 6 hex digits).
    pub fn make_id(rule: &str, path: &str) -> String {
        let mut h: u64 = 1469598103934665603;
        for b in format!("{rule}|{path}").bytes() {
            h = (h ^ b as u64).wrapping_mul(1099511628211);
        }
        let s = format!("{h:x}");
        s[s.len().saturating_sub(6)..].to_string()
    }
}

/// Not something to delete: a leak at the source worth fixing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Advisory {
    pub title: String,
    pub detail: String,
    pub fix: String,
    pub bytes: i64,
    pub agent: Agent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanResult {
    pub at: Ts,
    pub disk: DiskStatus,
    pub candidates: Vec<Candidate>,
    pub held_back: Vec<Candidate>,
    pub advisories: Vec<Advisory>,
    pub seconds: f64,
    pub workspaces: usize,
}

impl ScanResult {
    pub fn ready(&self) -> impl Iterator<Item = &Candidate> {
        self.candidates.iter().filter(|c| c.cleared())
    }
    pub fn ready_bytes(&self) -> i64 {
        self.ready().map(|c| c.bytes).sum()
    }
}

pub const MB: i64 = 1 << 20;
pub const GB: i64 = 1 << 30;
