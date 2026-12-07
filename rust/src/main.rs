mod agents;
mod compactor;
mod directive;
mod fs;
mod guards;
mod install;
mod model;
mod rules;
mod scan;

use directive::Directive;
use fs::*;
use model::*;
use scan::fmt_bytes;
use std::io::{IsTerminal, Write};

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Args {
    cmd: String,
    pos: Vec<String>,
    opts: std::collections::HashMap<String, String>,
    flags: std::collections::HashSet<String>,
}

impl Args {
    fn parse() -> Args {
        let mut it = std::env::args().skip(1).peekable();
        let cmd = it.next().unwrap_or_default();
        let mut pos: Vec<String> = vec![];
        let mut opts = std::collections::HashMap::new();
        let mut flags = std::collections::HashSet::new();
        let valued = ["--rule", "--only", "--every"];
        while let Some(a) = it.next() {
            if valued.contains(&a.as_str()) {
                if let Some(v) = it.next() { opts.insert(a, v); }
            } else if a.starts_with('-') && a.len() > 1 {
                flags.insert(a);
            } else {
                pos.push(a);
            }
        }
        Args { cmd, pos, opts, flags }
    }
    fn has(&self, names: &[&str]) -> bool { names.iter().any(|n| self.flags.contains(*n)) }
    fn json(&self) -> bool { self.has(&["--json"]) }
}

fn fail(msg: &str) -> ! {
    eprintln!("  ✗ {msg}");
    std::process::exit(1)
}

fn emit<T: serde::Serialize>(v: &T) {
    println!("{}", serde_json::to_string_pretty(v).unwrap_or_default());
}

fn dim(s: &str) -> String { if std::io::stdout().is_terminal() { format!("\x1b[2m{s}\x1b[0m") } else { s.to_string() } }
fn bold(s: &str) -> String { if std::io::stdout().is_terminal() { format!("\x1b[1m{s}\x1b[0m") } else { s.to_string() } }

fn print_candidate(c: &Candidate, full: bool) {
    let mark = if c.cleared() { "▣" } else { "▢" };
    println!("  {mark} {:>9}  {}  {}", fmt_bytes(c.bytes), bold(&c.title), dim(&format!("[{}] {}", c.id, c.tier.blurb())));
    if full {
        println!("      {}", dim(&c.why));
        println!("      {}", dim(&tilde(&c.path)));
        for p in &c.proofs {
            println!("      {} {}: {}", if p.ok { "✓" } else { "✗" }, p.check, p.detail);
        }
    }
}

fn run_scan(a: &Args, quiet: bool) -> ScanResult {
    let progress: Box<dyn Fn(&str)> = if quiet || !std::io::stderr().is_terminal() {
        Box::new(|_| {})
    } else {
        Box::new(|s| eprintln!("  {}", dim(&format!("… {s}"))))
    };
    scan::scan(a.has(&["--deep"]), a.opts.get("--only").map(|s| s.as_str()), Directive::load(), progress)
}

fn cmd_status() {
    let d = DiskStatus::current();
    let dir = Directive::load();
    let low = (d.free as f64) < dir.floor_gb * 1e9;
    println!();
    println!("  ▣ {} free of {}  ({:.0}% used){}", bold(&fmt_bytes(d.free)), fmt_bytes(d.total), d.fraction() * 100.0,
             if low { "  ← under your floor" } else { "" });
    if let Some(age) = scan::last_scan_age() {
        let ready: i64 = scan::last_scan_load().iter().filter(|c| c.cleared() && c.tier != Tier::Judgment).map(|c| c.bytes).sum();
        println!("  {}", dim(&format!("last scan {}m ago · {} ready", (age / 60.0) as i64, fmt_bytes(ready))));
    } else {
        println!("  {}", dim("no scan yet · walle scan"));
    }
    println!();
}

fn cmd_scan(a: &Args) {
    let r = run_scan(a, a.json());
    if a.json() { emit(&r); return; }
    println!();
    println!("  {} ready to clean, {} held back · {} free · {} workspaces · {:.1}s",
             bold(&fmt_bytes(r.ready_bytes())), r.held_back.len(), fmt_bytes(r.disk.free), r.workspaces, r.seconds);
    println!();
    for c in &r.candidates { print_candidate(c, a.has(&["--full", "-v"])); }
    if !r.held_back.is_empty() {
        println!("\n  {}", dim("held back (a guard said no):"));
        for c in &r.held_back { print_candidate(c, true); }
    }
    for adv in &r.advisories {
        println!("\n  ⚠ {} ({})\n    {}\n    fix: {}", bold(&adv.title), fmt_bytes(adv.bytes), adv.detail, adv.fix);
    }
    if !r.candidates.is_empty() { println!("\n  {}", dim("walle clean --ready  ·  walle clean <id>…")); }
    println!();
}

fn ask(q: &str) -> String {
    print!("{q}");
    let _ = std::io::stdout().flush();
    let mut s = String::new();
    let _ = std::io::stdin().read_line(&mut s);
    s.trim().to_lowercase()
}

fn cmd_clean(a: &Args) {
    let dir = Directive::load();
    let pool: Vec<Candidate> = if scan::last_scan_age().map_or(false, |x| x < 3600.0) && !a.has(&["--rescan"]) {
        scan::last_scan_load()
    } else {
        if !a.json() { println!("{}", dim("  scanning first (last scan is stale)…")); }
        let r = run_scan(a, a.json());
        r.candidates.into_iter().chain(r.held_back).collect()
    };
    let force = a.has(&["--force"]);
    let picked: Vec<Candidate> = if !a.pos.is_empty() {
        a.pos.iter().map(|id| {
            let c = pool.iter().find(|c| &c.id == id).unwrap_or_else(|| fail(&format!("no candidate {id} in the last scan (run walle scan)")));
            let only_writable = c.proofs.iter().filter(|p| !p.ok).all(|p| p.check == "writable");
            if !c.cleared() && !(force && only_writable) {
                fail(&format!("{id} failed a check: {}", c.proofs.iter().filter(|p| !p.ok).map(|p| p.detail.as_str()).collect::<Vec<_>>().join("; ")));
            }
            c.clone()
        }).collect()
    } else if a.has(&["--ready", "--safe"]) {
        let rule = a.opts.get("--rule");
        pool.into_iter().filter(|c| c.cleared() && c.tier != Tier::Judgment && !c.needs_force && rule.map_or(true, |r| c.rule.starts_with(r.as_str()))).collect()
    } else {
        fail("say which: walle clean <id>…, or walle clean --ready")
    };
    if picked.is_empty() { println!("{}", dim("  nothing to do.")); return; }
    let total: i64 = picked.iter().map(|c| c.bytes).sum();
    if a.has(&["--dry-run", "-n"]) {
        if a.json() { emit(&picked); return; }
        println!("{}", dim("  dry run, would clean:"));
        picked.iter().for_each(|c| print_candidate(c, true));
        return;
    }
    if !a.has(&["--yes", "-y"]) && a.pos.is_empty() {
        if !std::io::stdin().is_terminal() { fail("not a terminal: pass --yes to confirm"); }
        println!();
        picked.iter().for_each(|c| print_candidate(c, false));
        let ans = ask(&format!("\n  clean these {} (up to {})? [y/N] ", picked.len(), fmt_bytes(total)));
        if ans != "y" && ans != "yes" { println!("{}", dim("  ok, nothing touched.")); return; }
    }
    let hold = a.has(&["--hold"]);
    let before = DiskStatus::current().free;
    let mut done = std::collections::BTreeSet::new();
    for c in &picked {
        match compactor::run(c, hold, force, &dir) {
            Ok(r) => {
                done.insert(c.id.clone());
                println!("  ▣ {:>9}  {}", fmt_bytes(r.freed), c.title);
                if !r.note.is_empty() { println!("      {}", dim(&r.note)); }
            }
            Err(e) => println!("  ✗ skipped    {}\n      {}", c.title, dim(&e)),
        }
    }
    scan::last_scan_drop(&done);
    let after = DiskStatus::current();
    println!("\n  ▣ cleaned {} · now {} free\n", bold(&fmt_bytes((after.free - before).max(0))), fmt_bytes(after.free));
}

fn cmd_directive(a: &Args) {
    let mut d = Directive::load();
    let sub = a.pos.first().map(|s| s.as_str()).unwrap_or("show");
    let val = a.pos.get(1);
    let num = |v: Option<&String>| v.and_then(|s| s.parse::<f64>().ok()).unwrap_or_else(|| fail("needs a number"));
    let path = |v: Option<&String>| v.map(|s| s.to_string()).unwrap_or_else(|| fail("needs a path"));
    match sub {
        "show" => { emit(&d); return; }
        "quiet" => d.quiet_hours = num(val),
        "floor" => d.floor_gb = num(val),
        "hold" => d.hold_hours = num(val),
        "protect" => { let p = path(val); if !d.protect.contains(&p) { d.protect.push(p); } }
        "unprotect" => { let p = path(val); d.protect.retain(|x| *x != p); }
        "root" => { let p = path(val); if !d.roots.contains(&p) { d.roots.push(p); } }
        "rule" => {
            let (Some(name), Some(on)) = (a.pos.get(1), a.pos.get(2)) else { fail("walle directive rule <id> on|off") };
            d.rules.insert(name.clone(), matches!(on.as_str(), "on" | "true" | "yes"));
        }
        _ => fail("directive: show | quiet N | floor N | hold N | protect P | unprotect P | root P | rule ID on|off"),
    }
    d.save().unwrap_or_else(|e| fail(&format!("couldn't save: {e}")));
    println!("  ▣ saved {}", tilde(&Directive::file()));
}

fn cmd_rescue(a: &Args) {
    use compactor::Holding;
    if a.has(&["--purge"]) {
        println!("  ▣ holding bay emptied, freed {}", bold(&fmt_bytes(Holding::purge(&Directive::load(), true))));
    } else if let Some(id) = a.pos.first() {
        let h = Holding::rescue(id).unwrap_or_else(|e| fail(&e));
        println!("  ↺ put back {}", bold(&h.title));
        h.items.iter().take(5).for_each(|i| println!("    {}", dim(&tilde(&i.original))));
    } else {
        let list = Holding::list();
        if a.json() { emit(&list.iter().map(|(_, h)| h).collect::<Vec<_>>()); return; }
        if list.is_empty() { println!("{}", dim("  empty.")); return; }
        let hold_s = Directive::load().hold_hours * 3600.0;
        for (_, h) in &list {
            let left = hold_s - (now() - h.at);
            println!("  {}  {:>9}  {}{}", dim(&h.id), fmt_bytes(h.bytes), h.title,
                     dim(&format!("  purges in {}", if left > 0.0 { guards::hours(left) } else { "now".into() })));
        }
        println!("\n{}", dim("  walle rescue <id> to put back · walle rescue --purge to free it all now"));
    }
}

fn cmd_statusline(a: &Args) {
    let d = DiskStatus::current();
    let _ = a;
    println!("▣ {} free", fmt_bytes(d.free));
}

fn cmd_help() {
    println!(
        "\n  walle {VERSION} · cleans up after your coding agents (Claude Code, Codex)\n
  walle status            how's the disk
  walle scan [--deep]     look for agent exhaust; every candidate shows its proofs (--json)
  walle clean --ready     clean everything that passed every guard (--yes, --hold, --dry-run)
  walle clean <id>…       clean specific items from the last scan (--force unlocks read-only trees)
  walle rescue [id]       list the holding bay, put an item back, or --purge
  walle directive …       show | quiet N | floor N | hold N | protect P | unprotect P | root P | rule ID on|off
  walle watch [--silent]  one patrol tick: purge old holds, scan, notify if worth a look
  walle install           run `watch` every 10 min (systemd user timer / launchd); walle uninstall
  walle statusline        one line for prompts and status bars
"
    );
}

fn main() {
    let a = Args::parse();
    match a.cmd.as_str() {
        "" | "status" => cmd_status(),
        "scan" => cmd_scan(&a),
        "compact" | "clean" => cmd_clean(&a),
        "directive" | "config" => cmd_directive(&a),
        "rescue" => cmd_rescue(&a),
        "watch" => install::watch(a.has(&["--silent"])),
        "install" | "uninstall" => install::install(&a.cmd, a.opts.get("--every").and_then(|s| s.parse::<u64>().ok()).unwrap_or(10)),
        "statusline" => cmd_statusline(&a),
        "version" | "--version" | "-V" => println!("walle {VERSION}"),
        "help" | "--help" | "-h" => cmd_help(),
        other => fail(&format!("unknown command {other:?} (walle help)")),
    }
}
