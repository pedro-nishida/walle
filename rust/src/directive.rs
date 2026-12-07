use crate::fs::{expand, home};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionStore {
    pub path: String,
    pub keep: usize,
    /// Folder is write-protected on purpose; only clean it if you said so.
    pub allow_read_only: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStore {
    pub path: String,
    pub older_than_hours: f64,
}

/// Your standing orders. Lives at ~/.walle/directive.json. Every field is optional on read.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Directive {
    /// Never touch anything with a file modified in this window.
    pub quiet_hours: f64,
    /// Below this much free space walle considers it a crisis.
    pub floor_gb: f64,
    /// Leftovers in the holding bay get freed after this long.
    pub hold_hours: f64,
    /// Extra agent workspaces. Normally empty: walle learns them from the agents' session records.
    pub roots: Vec<String>,
    /// "auto", "claude", "codex" or "off".
    pub analyst: String,
    pub analyst_model: Option<String>,
    pub onboarded: bool,
    pub theme: String,
    pub context_files: Vec<String>,
    /// Never touched, never proposed. Prefix match.
    pub protect: Vec<String>,
    /// Per-rule switch. Missing = rule default.
    pub rules: BTreeMap<String, bool>,
    pub version_stores: Vec<VersionStore>,
    pub session_stores: Vec<SessionStore>,
    pub stale_days: f64,
    pub stale_min_gb: f64,
    /// Identical files at least this big get clone-merged.
    pub dupe_min_mb: f64,
}

impl Default for Directive {
    fn default() -> Self {
        Directive {
            quiet_hours: 24.0,
            floor_gb: 20.0,
            hold_hours: 72.0,
            roots: vec![],
            analyst: "auto".into(),
            analyst_model: None,
            onboarded: false,
            theme: "standard".into(),
            context_files: vec![],
            protect: vec![],
            rules: BTreeMap::new(),
            version_stores: vec![],
            session_stores: vec![],
            stale_days: 7.0,
            stale_min_gb: 1.0,
            dupe_min_mb: 32.0,
        }
    }
}

/// Places walle refuses to touch no matter what you configure (Linux and macOS).
const HARD_PROTECT: &[&str] = &[
    "~/.ssh", "~/.gnupg", "~/.walle/directive.json", "~/.password-store",
    "~/.local/share/keyrings", "~/.local/share/gnome-keyring", "~/.config/1Password",
    "~/Library/Messages", "~/Library/Mail", "~/Library/Keychains", "~/Library/Mobile Documents",
    "~/Library/CloudStorage", "~/Library/Photos", "~/Pictures/Photos Library.photoslibrary",
    "~/Library/Group Containers/group.com.apple.notes", "~/Library/Containers/com.apple.Notes",
    "~/Library/Calendars", "~/Library/Application Support/AddressBook",
];

impl Directive {
    pub fn quiet(&self) -> f64 {
        self.quiet_hours * 3600.0
    }

    /// Which protect rule covers `path`, if any.
    pub fn is_protected(&self, path: &str) -> Option<String> {
        HARD_PROTECT.iter().map(|s| s.to_string()).chain(self.protect.iter().cloned()).find(|p| {
            let e = expand(p);
            path == e || path.starts_with(&format!("{e}/")) || e.starts_with(&format!("{path}/"))
        })
    }

    pub fn enabled(&self, rule: &str, default: bool) -> bool {
        if let Some(v) = self.rules.get(rule) {
            return *v;
        }
        // prefix switch: "cache": false disables cache.*
        if let Some((pre, _)) = rule.split_once('.') {
            if let Some(v) = self.rules.get(pre) {
                return *v;
            }
        }
        default
    }

    pub fn dir() -> String {
        std::env::var("WALLE_HOME").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| format!("{}/.walle", home()))
    }

    pub fn file() -> String {
        format!("{}/directive.json", Directive::dir())
    }

    pub fn load() -> Directive {
        std::fs::read(Directive::file()).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> std::io::Result<()> {
        std::fs::create_dir_all(Directive::dir())?;
        let tmp = format!("{}.tmp", Directive::file());
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(tmp, Directive::file())
    }
}
