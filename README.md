<div align="center">

<img src="assets/banner.svg" width="720" alt="walle, a small pixel robot, sweeping a pile of agent exhaust">

Claude Code and Codex generate a lot of artifacts, snapshots, and more while they work.<br>
**walle cleans up after them.**

<img src="https://img.shields.io/badge/macOS-13%2B-555?style=flat-square" alt="macOS 13+">
<a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue?style=flat-square" alt="MIT"></a>

</div>

---

## Why

Agents leave things behind as they work: undo snapshots of whole folders, half-written git packs,
scratch clones in `/tmp`, old task worktrees, copies of copies. On a busy machine that's tens of GB
a week, and you find out when the disk is full.

You could ask your agent to clean up. walle is better at it because:

- **It uses your own Claude Code or Codex.** No third-party AI or service sees your files. The only
  thing that looks is the agent you already use, under your account.
- **It remembers what you want.** What you keep, what you skip, and any notes you give it carry over
  to every future cleanup. You don't explain it twice.
- **It keeps watching.** It checks every 10 minutes, tells you when a pile builds up, and points
  out what keeps filling the disk so you can fix it at the source.
- **It checks before it deletes.** Nothing that's in use, recently changed, or not yet pushed.

## Install

```bash
curl -fsSL https://raw.githubusercontent.com/sidharthrajaram/walle/main/install.sh | bash
```

macOS 13+, Apple silicon or Intel. Installs `walle` to `~/.local/bin` and the menu bar app to
`~/Applications`, then asks two quick setup questions.

**Linux (any distro):** the same command builds the Rust port in [`rust/`](rust) (needs `cargo`:
[rustup](https://rustup.rs) or your distro's `rust` package), installs `walle` to `~/.local/bin`
and enables a systemd user timer that patrols every 10 minutes (`walle uninstall` stops it).
Differences from macOS: no menu bar app, TUI or `cozy` room; notifications use `notify-send`;
open files come from `/proc` (no `lsof` needed); duplicate-merging uses reflinks and only runs on
filesystems that support them (btrfs, XFS, bcachefs). Commands: `walle help`.
Tests: `cargo test --manifest-path rust/Cargo.toml`.

<sub>Or paste into Claude Code or Codex: <i>Install walle from https://github.com/sidharthrajaram/walle. Follow "For agents" in its README.</i> · From source: clone, then <code>./install.sh</code> (needs Xcode command line tools).</sub>

## Use

```bash
walle review
```

One item at a time: what it is, how big, and why it's safe to delete. **c** to clean, **n** to skip.

Or just ask your agent: *"use walle to clean up."*

## Menu bar

walle sits in your menu bar showing how many GB can be cleaned. It checks every 10 minutes and pings you when there's a lot.

## Tell it what to keep

```bash
walle note "keep everything in ~/Documents/renders"
walle note --file ~/notes/projects.md
```

Or put a `WALLE.md` in a project folder.

## Commands

| | |
|---|---|
| `walle` | how's the disk |
| `walle scan` | look for stuff to clean |
| `walle review` | go through it one at a time |
| `walle clean` | clean everything that's safe |
| `walle note` | tell walle what to keep |
| `walle cozy` | watch it live |
| `walle theme` | change the look |

<img src="assets/themes.svg" width="660" alt="Five themes: standard, noir, cyberpunk, martian, contrast">

<details>
<summary><b>For agents</b></summary>

1. `curl -fsSL https://raw.githubusercontent.com/sidharthrajaram/walle/main/install.sh | bash -s -- --no-setup`
2. Ask the user: may walle use Claude Code or Codex for analysis (claude / codex / off)? Any folders
   to never touch? Menu bar icon (yes / no)?
3. `walle setup --yes --analyst <claude|codex|off> [--protect a,b] [--menubar]`
4. `walle scan --fast --json`, show the user a short table, and clean only what they approve:
   `walle clean <id> …`. Never `rm` it yourself.

Then follow [`skills/walle/SKILL.md`](skills/walle/SKILL.md).

</details>

<details>
<summary><b>Privacy</b></summary>

Runs locally, no telemetry. If you turn on analysis, your own Claude or Codex sees file paths and
sizes, under your account. Everything walle does is logged in `~/.walle/`.

</details>

<details>
<summary><b>Uninstall</b></summary>

```bash
curl -fsSL https://raw.githubusercontent.com/sidharthrajaram/walle/main/install.sh | bash -s -- --uninstall
```

</details>

---

<div align="center"><sub>MIT</sub></div>
