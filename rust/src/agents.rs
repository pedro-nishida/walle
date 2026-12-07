//! Where coding agents have been. walle only ever looks inside this footprint:
//! - workspaces: every folder Claude Code or Codex ran in (from their own session records)
//! - agent homes: ~/.claude, ~/.codex, ~/.local/share/claude
//! - scratch: /tmp entries an agent created or used (named for it, or referenced in a recent transcript)
use crate::directive::Directive;
use crate::fs::*;
use crate::model::Agent;
use std::collections::{BTreeSet, HashMap};
use std::fs;

#[derive(Debug, Clone)]
pub struct Workspace {
    pub path: String,
    pub agents: BTreeSet<Agent>,
    pub last_seen: Ts,
    pub sessions: usize,
    /// Home, ~/Desktop, ~/Documents… An agent ran there, but most of what's inside isn't its output.
    pub broad: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Footprint {
    pub workspaces: Vec<Workspace>,
    /// canonical tmp path -> which agent touched it
    pub scratch_refs: HashMap<String, Agent>,
    pub installed: HashMap<Agent, String>,
}

pub const HOMES: &[(&str, Agent)] =
    &[("~/.claude", Agent::Claude), ("~/.local/share/claude", Agent::Claude), ("~/.codex", Agent::Codex)];

impl Footprint {
    /// Folders worth searching for repos / twins / stale output (not the broad ones).
    pub fn deep_workspaces(&self) -> impl Iterator<Item = &Workspace> {
        self.workspaces.iter().filter(|w| !w.broad)
    }

    pub fn agent_for(&self, path: &str) -> Option<Agent> {
        let p = canonical(path);
        if let Some(a) = self.scratch_refs.get(&p) {
            return Some(*a);
        }
        for (h, a) in HOMES {
            if p.starts_with(&format!("{}/", expand(h))) {
                return Some(*a);
            }
        }
        let ws = self.workspace_for(&p)?;
        // most specific agent: prefer codex/claude over "you" (an extra root you added)
        ws.agents.iter().find(|a| **a != Agent::You).or_else(|| ws.agents.iter().next()).copied()
    }

    pub fn workspace_for(&self, path: &str) -> Option<&Workspace> {
        self.workspaces
            .iter()
            .filter(|w| path == w.path || path.starts_with(&format!("{}/", w.path)))
            .max_by_key(|w| w.path.len())
    }
}

/// macOS spells /tmp as /private/tmp (and /private/var as /var); Linux has one spelling already.
pub fn canonical(p: &str) -> String {
    if cfg!(target_os = "macos") {
        if p == "/tmp" || p.starts_with("/tmp/") {
            return format!("/private{p}");
        }
        if let Some(r) = p.strip_prefix("/private/var/") {
            return format!("/var/{r}");
        }
    }
    p.to_string()
}

/// Lexical clean-up: collapse `//`, `.` and `..` (no symlink resolution), like standardizingPath.
fn normalize(p: &str) -> String {
    let mut out: Vec<&str> = vec![];
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    format!("/{}", out.join("/"))
}

pub fn discover(days: f64, scratch_days: f64, directive: &Directive) -> Footprint {
    let mut ws: HashMap<String, Workspace> = HashMap::new();
    let since = now() - days * 86400.0;
    let homes: Vec<String> = HOMES.iter().map(|(h, _)| expand(h)).collect();

    let mut add = |ws: &mut HashMap<String, Workspace>, raw: &str, agent: Agent, at: Ts| {
        if !raw.starts_with('/') {
            return;
        }
        let p = normalize(raw);
        if !is_dir(&p) || directive.is_protected(&p).is_some() {
            return;
        }
        // agent homes and scratch are handled separately
        if homes.iter().any(|h| p == *h || p.starts_with(&format!("{h}/"))) {
            return;
        }
        if ["/private/tmp", "/tmp", "/var/tmp", "/var/folders", "/private/var"].iter().any(|t| p.starts_with(t)) {
            return;
        }
        let w = ws.entry(p.clone()).or_insert_with(|| Workspace {
            path: p.clone(),
            agents: BTreeSet::new(),
            last_seen: 0.0,
            sessions: 0,
            broad: is_broad(&p),
        });
        w.agents.insert(agent);
        w.last_seen = w.last_seen.max(at);
        w.sessions += 1;
    };

    // Claude Code: ~/.claude/projects/<encoded cwd>/<session>.jsonl, each line carries "cwd"
    for proj in children(&expand("~/.claude/projects")).into_iter().filter(|p| is_dir(p)) {
        let files: Vec<(String, Ts)> = children(&proj)
            .into_iter()
            .filter(|f| f.ends_with(".jsonl"))
            .map(|f| {
                let m = mtime(&f).unwrap_or(0.0);
                (f, m)
            })
            .collect();
        let Some((newest, m)) = files.iter().max_by(|a, b| a.1.total_cmp(&b.1)).cloned() else { continue };
        if m < since {
            continue;
        }
        let recent = files.iter().filter(|(_, t)| *t >= since).count();
        for cwd in grep_first(&newest, "\"cwd\":\"", 64 * 1024) {
            add(&mut ws, &cwd, Agent::Claude, m);
            if let Some(w) = ws.get_mut(&normalize(&cwd)) {
                w.sessions += recent.saturating_sub(1);
            }
        }
    }

    // Codex: ~/.codex/sessions/YYYY/MM/DD/*.jsonl, first line is session_meta with cwd + workspace roots
    for f in walk_jsonl(&expand("~/.codex/sessions")) {
        let Some(m) = mtime(&f) else { continue };
        if m < since {
            continue;
        }
        let head = first_line(&f, 32 * 1024);
        if let Some(cwd) = json_string(&head, "\"cwd\":\"") {
            add(&mut ws, &cwd, Agent::Codex, m);
        }
        if let Some(i) = head.find("\"runtime_workspace_roots\":[") {
            let rest = &head[i + "\"runtime_workspace_roots\":[".len()..];
            if let Some(end) = rest.find(']') {
                for part in rest[..end].split(',') {
                    add(&mut ws, part.trim_matches(|c| c == '"' || c == ' '), Agent::Codex, m);
                }
            }
        }
    }

    // Live agent processes: their working dirs count even before a session file exists.
    for cmd in process_list() {
        let agent = if cmd.contains("codex") { Agent::Codex } else if cmd.contains("claude") { Agent::Claude } else { continue };
        if let Some(i) = cmd.find("--working-dir ") {
            let tail = &cmd[i + "--working-dir ".len()..];
            add(&mut ws, tail.split(' ').next().unwrap_or(""), agent, now());
        }
    }

    for extra in &directive.roots {
        add(&mut ws, &expand(extra), Agent::You, now());
    }

    let mut installed = HashMap::new();
    if let Some(c) = which("claude") {
        installed.insert(Agent::Claude, c);
    }
    let mac_codex = "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex";
    if let Some(c) = which("codex").or_else(|| exists(mac_codex).then(|| mac_codex.to_string())) {
        installed.insert(Agent::Codex, c);
    }

    let mut workspaces: Vec<Workspace> = ws.into_values().collect();
    workspaces.sort_by(|a, b| b.last_seen.total_cmp(&a.last_seen));
    Footprint { workspaces, scratch_refs: scratch_refs(scratch_days), installed }
}

fn is_broad(p: &str) -> bool {
    const BROAD: &[&str] = &["~", "~/Desktop", "~/Documents", "~/Downloads", "~/Developer", "~/code", "~/src", "~/projects",
                             "~/Library", "/", "/Users", "/home", "/Applications"];
    BROAD.iter().any(|b| expand(b) == p) || p.len() <= home().len()
}

fn walk_jsonl(root: &str) -> Vec<String> {
    let mut out = vec![];
    let mut stack = vec![root.to_string()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = format!("{}/{}", d, e.file_name().to_string_lossy());
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(p),
                Ok(t) if t.is_file() && p.ends_with(".jsonl") => out.push(p),
                _ => {}
            }
        }
    }
    out
}

/// First occurrence of `needle` in `hay` at or after `from`.
fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    let first = *needle.first()?;
    let mut i = from;
    while i + needle.len() <= hay.len() {
        i += hay[i..=hay.len() - needle.len()].iter().position(|b| *b == first)?;
        if hay[i..].starts_with(needle) {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// /tmp entries that recent agent transcripts mention, i.e. ones an agent made or used.
/// Plain byte scan over the raw files: gigabytes of session logs in a couple of seconds.
fn scratch_refs(days: f64) -> HashMap<String, Agent> {
    let mut refs: HashMap<String, Agent> = HashMap::new();
    let since = now() - days * 86400.0;
    // (needle, prefix the name is appended to)
    let mut needles: Vec<(String, String)> = vec![("/tmp/".into(), canonical("/tmp/"))];
    let tmpdir = canonical(&normalize(&std::env::temp_dir().to_string_lossy()));
    if tmpdir != canonical("/tmp") {
        // $TMPDIR (macOS /var/folders/.../T, or a custom one on Linux): match its tail like the original "/T/".
        let tail = format!("/{}/", file_name(&tmpdir));
        needles.push((tail, format!("{tmpdir}/")));
    }
    let allowed = |b: u8| b.is_ascii_alphanumeric() || b"._@+-".contains(&b);
    for (dir, agent) in [(expand("~/.claude/projects"), Agent::Claude), (expand("~/.codex/sessions"), Agent::Codex)] {
        for f in walk_jsonl(&dir) {
            if mtime(&f).map_or(true, |m| m < since) {
                continue;
            }
            let Ok(data) = fs::read(&f) else { continue };
            for (needle, prefix) in &needles {
                let nb = needle.as_bytes();
                let mut off = 0;
                while let Some(start) = find(&data, nb, off) {
                    let name_start = start + nb.len();
                    let mut end = name_start;
                    while end < data.len() && allowed(data[end]) {
                        end += 1;
                    }
                    if end > name_start {
                        let name = String::from_utf8_lossy(&data[name_start..end]).into_owned();
                        refs.entry(format!("{prefix}{name}")).or_insert(agent);
                    }
                    off = end.max(start + 1);
                }
            }
        }
    }
    // Only names that exist right now, and not app-owned temp.
    refs.retain(|k, _| exists(k) && !app_owned(file_name(k)));
    refs
}

/// Reverse-DNS names (com.apple.foo, com.openai.sky…) and known app temp dirs belong to apps.
fn app_owned(name: &str) -> bool {
    let parts: Vec<&str> = name.split('.').collect();
    if parts.len() >= 3 && ["com", "org", "net", "io", "ai", "dev", "app"].contains(&parts[0].to_lowercase().as_str()) {
        return true;
    }
    ["Neutron", "Autodesk", "TemporaryItems", "Cleanup At Startup", "itunescloudd", "powerlog", "AlTauten", "msoclip",
     "ExmanProcessMutex", "WebKit", "CrashReporter"]
        .contains(&name)
}

// MARK: tiny readers

fn read_head(path: &str, limit: usize) -> String {
    use std::io::Read;
    let Ok(f) = fs::File::open(path) else { return String::new() };
    let mut buf = Vec::new();
    let _ = f.take(limit as u64).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

fn first_line(path: &str, limit: usize) -> String {
    let s = read_head(path, limit);
    s.split('\n').next().unwrap_or("").to_string()
}

fn grep_first(path: &str, key: &str, limit: usize) -> Vec<String> {
    let s = read_head(path, limit);
    let mut out = BTreeSet::new();
    let mut rest = s.as_str();
    while let Some(i) = rest.find(key) {
        let after = &rest[i + key.len()..];
        if let Some(end) = after.find('"') {
            out.insert(after[..end].to_string());
        }
        rest = after;
    }
    out.into_iter().collect()
}

fn json_string(s: &str, key: &str) -> Option<String> {
    let after = &s[s.find(key)? + key.len()..];
    Some(after[..after.find('"')?].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn normalize_and_canonical() {
        assert_eq!(normalize("/a//b/./c/../d"), "/a/b/d");
        assert_eq!(normalize("/"), "/");
        if cfg!(target_os = "linux") {
            assert_eq!(canonical("/tmp/x"), "/tmp/x");
        }
    }

    #[test]
    fn find_bytes() {
        assert_eq!(find(b"xx/tmp/ab", b"/tmp/", 0), Some(2));
        assert_eq!(find(b"xx/tmp/ab", b"/tmp/", 3), None);
        assert_eq!(find(b"", b"/tmp/", 0), None);
    }

    #[test]
    fn discover_reads_transcripts() {
        let _g = crate::compactor::TEST_ENV.lock().unwrap_or_else(|e| e.into_inner());
        // Not under /tmp: discover() deliberately ignores workspaces there.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("walle-test-agents-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let proj = root.join("proj");
        fs::create_dir_all(&proj).unwrap();
        let sdir = root.join(".claude/projects/p1");
        fs::create_dir_all(&sdir).unwrap();
        let scratch = format!("/tmp/walle-scratch-{}", std::process::id());
        fs::create_dir_all(&scratch).unwrap();
        let mut f = fs::File::create(sdir.join("s.jsonl")).unwrap();
        writeln!(f, "{{\"cwd\":\"{}\",\"x\":\"wrote {}/out.txt\"}}", proj.display(), scratch).unwrap();
        // codex session
        let cdir = root.join(".codex/sessions/2026/01/01");
        fs::create_dir_all(&cdir).unwrap();
        let mut c = fs::File::create(cdir.join("a.jsonl")).unwrap();
        writeln!(c, "{{\"cwd\":\"{}\",\"runtime_workspace_roots\":[\"{}\"]}}", proj.display(), proj.display()).unwrap();

        let old_home = std::env::var("HOME").ok();
        std::env::set_var("HOME", &root);
        let fp = discover(60.0, 10.0, &Directive::default());
        match old_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
        let w = fp.workspace_for(&proj.to_string_lossy()).expect("workspace found");
        assert!(w.agents.contains(&Agent::Claude) && w.agents.contains(&Agent::Codex));
        assert!(!w.broad);
        assert_eq!(fp.scratch_refs.get(&scratch), Some(&Agent::Claude));
        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&scratch);
    }
}
