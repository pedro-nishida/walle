//! Background patrol: a user-level systemd timer on Linux, a LaunchAgent on macOS.
//! walle never cleans on its own: the patrol only tells you when something is worth a look.
use crate::directive::Directive;
use crate::fs::*;
use crate::model::Tier;
use crate::scan::{self, fmt_bytes};
use std::collections::BTreeMap;

const LABEL: &str = "ai.walle.watch";

fn exe() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "walle".into())
}

pub fn service_unit(bin: &str) -> String {
    format!(
        "[Unit]\nDescription=walle patrol (cleans up after coding agents)\n\n[Service]\nType=oneshot\n\
         ExecStart={bin} watch\nNice=10\nIOSchedulingClass=idle\n"
    )
}

pub fn timer_unit(minutes: u64) -> String {
    format!(
        "[Unit]\nDescription=walle patrol every {minutes} min\n\n[Timer]\nOnBootSec=2min\nOnUnitActiveSec={minutes}min\n\
         Persistent=true\n\n[Install]\nWantedBy=timers.target\n"
    )
}

pub fn install(cmd: &str, minutes: u64) {
    if cfg!(target_os = "macos") { return install_launchd(cmd, minutes); }
    let dir = expand("~/.config/systemd/user");
    let (svc, timer) = (format!("{dir}/walle-watch.service"), format!("{dir}/walle-watch.timer"));
    let ctl = |args: &[&str]| { let mut a = vec!["--user"]; a.extend(args); run_status("systemctl", &a) };
    if cmd == "uninstall" {
        ctl(&["disable", "--now", "walle-watch.timer"]);
        let _ = std::fs::remove_file(&svc);
        let _ = std::fs::remove_file(&timer);
        ctl(&["daemon-reload"]);
        println!("  watch stopped and removed. ~/.walle (ledger, directive, holding bay) left in place.");
        return;
    }
    let minutes = minutes.max(1);
    if std::fs::create_dir_all(&dir).is_err()
        || std::fs::write(&svc, service_unit(&exe())).is_err()
        || std::fs::write(&timer, timer_unit(minutes)).is_err()
    {
        eprintln!("  ✗ couldn't write units in {dir}");
        std::process::exit(1);
    }
    ctl(&["daemon-reload"]);
    if ctl(&["enable", "--now", "walle-watch.timer"]) != 0 {
        eprintln!("  ✗ systemctl --user failed (no user systemd session?). Run `walle watch` from cron instead.");
        std::process::exit(1);
    }
    println!("  ▣ walle is on patrol: checks every {minutes} min, tells you when something's worth cleaning\n    {} · walle uninstall to stop", tilde(&timer));
}

fn install_launchd(cmd: &str, minutes: u64) {
    let plist = expand(&format!("~/Library/LaunchAgents/{LABEL}.plist"));
    let uid = unsafe { libc::getuid() }.to_string();
    let target = format!("gui/{uid}/{LABEL}");
    run_status("launchctl", &["bootout", &target]);
    if cmd == "uninstall" {
        let _ = std::fs::remove_file(&plist);
        println!("  watch stopped and removed. ~/.walle left in place.");
        return;
    }
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\n  <key>Label</key><string>{LABEL}</string>\n  \
         <key>ProgramArguments</key><array><string>{}</string><string>watch</string></array>\n  \
         <key>StartInterval</key><integer>{}</integer>\n  <key>RunAtLoad</key><true/>\n  <key>LowPriorityIO</key><true/>\n  \
         <key>Nice</key><integer>10</integer>\n</dict></plist>\n", exe(), minutes.max(1) * 60);
    let _ = std::fs::create_dir_all(expand("~/Library/LaunchAgents"));
    if std::fs::write(&plist, xml).is_err() { eprintln!("  ✗ couldn't write {plist}"); std::process::exit(1); }
    run_status("launchctl", &["bootstrap", &format!("gui/{uid}"), &plist]);
    println!("  ▣ walle is on patrol every {minutes} min · walle uninstall to stop");
}

fn notify(title: &str, body: &str) {
    if cfg!(target_os = "macos") {
        let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
        run_status("osascript", &["-e", &format!("display notification \"{}\" with title \"{}\"", esc(body), esc(title))]);
    } else if let Some(n) = which("notify-send") {
        run_status(&n, &["--app-name=walle", title, body]);
    }
}

/// One patrol tick: purge expired holds, scan rules only, nudge at most once a day.
pub fn watch(silent: bool) {
    let dir = Directive::load();
    let state_file = format!("{}/watch-state.json", Directive::dir());
    let mut st: BTreeMap<String, f64> =
        std::fs::read(&state_file).ok().and_then(|d| serde_json::from_slice(&d).ok()).unwrap_or_default();
    let t = now();
    let deep = t - st.get("deep").copied().unwrap_or(0.0) > 86400.0;
    let purged = crate::compactor::Holding::purge(&dir, false);
    // Rules only: an agent run in the background would cost tokens and poke through folders unannounced.
    let r = scan::scan(deep, None, dir.clone(), Box::new(|_| {}));
    if deep { st.insert("deep".into(), t); }
    let ready: i64 = r.candidates.iter().filter(|c| c.cleared() && c.tier != Tier::Judgment && !c.needs_force).map(|c| c.bytes).sum();
    let low = (r.disk.free as f64) < dir.floor_gb * 1e9;
    let worth = ready >= 5 * crate::model::GB || (low && ready > 0);
    if !silent && worth && t - st.get("nudged").copied().unwrap_or(0.0) > 86400.0 {
        notify("walle", &format!("{} of agent leftovers are ready to clean ({} free). Run: walle scan", fmt_bytes(ready), fmt_bytes(r.disk.free)));
        st.insert("nudged".into(), t);
    }
    let _ = std::fs::create_dir_all(Directive::dir());
    let _ = std::fs::write(&state_file, serde_json::to_vec(&st).unwrap_or_default());
    if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
        println!("  sampled {} free · {} ready{}{}", fmt_bytes(r.disk.free), fmt_bytes(ready),
                 if deep { " · deep scan" } else { "" }, if purged > 0 { " · freed old holding bay" } else { "" });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_carry_binary_and_interval() {
        assert!(service_unit("/x/walle").contains("ExecStart=/x/walle watch"));
        let t = timer_unit(10);
        assert!(t.contains("OnUnitActiveSec=10min") && t.contains("WantedBy=timers.target"));
    }
}
