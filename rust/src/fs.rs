//! Filesystem, process and disk primitives. Linux first; macOS keeps working where libc allows.
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds since the epoch. Plain f64 keeps serde, comparisons and ages trivial.
pub type Ts = f64;

pub fn now() -> Ts {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

pub fn home() -> String {
    match std::env::var("HOME") {
        Ok(h) if !h.is_empty() => h,
        _ => "/".into(),
    }
}

pub fn expand(p: &str) -> String {
    if p == "~" {
        home()
    } else if let Some(r) = p.strip_prefix("~/") {
        format!("{}/{}", home(), r)
    } else {
        p.to_string()
    }
}

pub fn tilde(p: &str) -> String {
    let h = home();
    match p.strip_prefix(&format!("{h}/")) {
        Some(r) => format!("~/{r}"),
        None => p.to_string(),
    }
}

pub fn exists(p: &str) -> bool {
    fs::symlink_metadata(p).is_ok() || Path::new(p).exists()
}

pub fn is_dir(p: &str) -> bool {
    fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

pub fn mtime(p: &str) -> Option<Ts> {
    fs::symlink_metadata(p).ok().map(|m| m.mtime() as f64)
}

/// Sorted full paths of a directory's entries.
pub fn children(dir: &str) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .map(|r| r.flatten().map(|e| format!("{}/{}", dir, e.file_name().to_string_lossy())).collect())
        .unwrap_or_default();
    v.sort();
    v
}

pub fn file_name(p: &str) -> &str {
    p.rsplit('/').next().unwrap_or(p)
}

pub fn parent(p: &str) -> &str {
    match p.rfind('/') {
        Some(0) => "/",
        Some(i) => &p[..i],
        None => ".",
    }
}

// MARK: disk

#[derive(Debug, Clone, Copy, Default, serde::Serialize, serde::Deserialize)]
pub struct DiskStatus {
    pub total: i64,
    pub free: i64,
}

impl DiskStatus {
    pub fn used(&self) -> i64 {
        self.total - self.free
    }
    pub fn fraction(&self) -> f64 {
        if self.total > 0 { self.used() as f64 / self.total as f64 } else { 0.0 }
    }
    /// The volume that holds the home folder. Same numbers `df` shows.
    pub fn current() -> DiskStatus {
        let c = std::ffi::CString::new(home()).unwrap_or_default();
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return DiskStatus::default();
        }
        let bs = s.f_frsize as i64;
        DiskStatus { total: s.f_blocks as i64 * bs, free: s.f_bavail as i64 * bs }
    }
}

// MARK: tree measurement

#[derive(Debug, Clone, Default)]
pub struct TreeInfo {
    pub bytes: i64,
    pub files: usize,
    pub newest: Ts,
    pub newest_path: String,
    pub read_only: usize,
    pub exists: bool,
}

/// Allocated size, file count and newest file mtime anywhere inside. Only *files* count as
/// activity: folder dates move whenever anything is added or removed, so they'd make dead
/// folders look alive. Stays on one filesystem and never follows symlinks.
pub fn measure(path: &str, ignoring: &dyn Fn(&str) -> bool) -> TreeInfo {
    let mut info = TreeInfo { exists: true, ..Default::default() };
    let Ok(root) = fs::symlink_metadata(path) else {
        info.exists = false;
        return info;
    };
    let dev = root.dev();
    fn note(info: &mut TreeInfo, p: &str, m: &fs::Metadata, ignoring: &dyn Fn(&str) -> bool) {
        info.bytes += m.blocks() as i64 * 512;
        info.files += 1;
        if m.mode() & 0o200 == 0 {
            info.read_only += 1;
        }
        let t = m.mtime() as f64;
        if t > info.newest && !ignoring(p) {
            info.newest = t;
            info.newest_path = p.to_string();
        }
    }
    if !root.is_dir() {
        note(&mut info, path, &root, ignoring);
        return info;
    }
    let mut stack = vec![path.to_string()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = format!("{}/{}", dir, e.file_name().to_string_lossy());
            let Ok(m) = fs::symlink_metadata(&p) else { continue };
            if m.is_dir() {
                if m.dev() == dev {
                    stack.push(p);
                }
            } else {
                note(&mut info, &p, &m, ignoring);
            }
        }
    }
    if info.files == 0 {
        info.newest = root.mtime() as f64;
        info.newest_path = path.to_string();
    }
    info
}

// MARK: processes

/// stdout of a command, "" on any failure. Kills it after `timeout` seconds.
pub fn run(exe: &str, args: &[&str]) -> String {
    run_in(exe, args, None, 120)
}

pub fn run_in(exe: &str, args: &[&str], cwd: Option<&str>, timeout: u64) -> String {
    let mut c = Command::new(exe);
    c.args(args).stdout(Stdio::piped()).stderr(Stdio::null()).stdin(Stdio::null());
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let Ok(mut child) = c.spawn() else { return String::new() };
    let mut out = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        let _ = out.read_to_end(&mut s);
        s
    });
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => break,
            Ok(None) if start.elapsed().as_secs() >= timeout => {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(15)),
        }
    }
    String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned()
}

pub fn run_status(exe: &str, args: &[&str]) -> i32 {
    Command::new(exe)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .status()
        .ok()
        .and_then(|s| s.code())
        .unwrap_or(-1)
}

/// First executable called `name` on PATH or in the usual per-user bin dirs.
pub fn which(name: &str) -> Option<String> {
    let mut dirs: Vec<String> =
        std::env::var("PATH").unwrap_or_default().split(':').filter(|s| !s.is_empty()).map(String::from).collect();
    for d in ["~/.local/bin", "/opt/homebrew/bin", "/usr/local/bin", "~/.npm-global/bin", "~/.bun/bin", "/usr/bin", "/bin"] {
        dirs.push(expand(d));
    }
    dirs.into_iter().map(|d| format!("{d}/{name}")).find(|p| {
        fs::metadata(p).map(|m| m.is_file() && m.mode() & 0o111 != 0).unwrap_or(false)
    })
}

/// Full command lines of every process (`ps -axo command=`; procps on Linux, BSD ps on macOS).
pub fn process_list() -> Vec<String> {
    let ps = which("ps").unwrap_or_else(|| "/bin/ps".into());
    run_in(&ps, &["-axo", "command="], None, 10).lines().map(String::from).collect()
}

// MARK: who has what open

/// path -> process name, for files and working dirs held by *this user's* processes.
/// Linux reads /proc directly (no lsof needed); macOS falls back to one lsof pass.
pub struct OpenFiles {
    paths: std::collections::BTreeMap<String, String>,
}

impl OpenFiles {
    pub fn load() -> OpenFiles {
        let mut paths = std::collections::BTreeMap::new();
        if Path::new("/proc/self/fd").exists() {
            let uid = unsafe { libc::getuid() };
            if let Ok(rd) = fs::read_dir("/proc") {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().into_owned();
                    if !name.bytes().all(|b| b.is_ascii_digit()) {
                        continue;
                    }
                    let base = e.path();
                    if fs::metadata(&base).map(|m| m.uid() != uid).unwrap_or(true) {
                        continue;
                    }
                    let comm = fs::read_to_string(base.join("comm")).unwrap_or_default().trim().to_string();
                    let mut add = |link: std::path::PathBuf| {
                        if let Ok(t) = fs::read_link(link) {
                            let s = t.to_string_lossy().trim_end_matches(" (deleted)").to_string();
                            if s.starts_with('/') {
                                paths.entry(s).or_insert_with(|| comm.clone());
                            }
                        }
                    };
                    add(base.join("cwd"));
                    if let Ok(fds) = fs::read_dir(base.join("fd")) {
                        for fd in fds.flatten() {
                            add(fd.path());
                        }
                    }
                }
            }
        } else if let Some(lsof) = which("lsof") {
            let out = run_in(&lsof, &["-n", "-P", "-w", "-F", "cn", "-u", &unsafe { libc::getuid() }.to_string()], None, 45);
            let mut cmd = "?".to_string();
            for l in out.lines() {
                if let Some(c) = l.strip_prefix('c') {
                    cmd = c.to_string();
                } else if let Some(n) = l.strip_prefix('n') {
                    if n.starts_with('/') {
                        paths.insert(n.to_string(), cmd.clone());
                    }
                }
            }
        }
        OpenFiles { paths }
    }

    pub fn empty() -> OpenFiles {
        OpenFiles { paths: Default::default() }
    }

    /// First process holding something at or under `prefix`: (process, file).
    pub fn holder(&self, prefix: &str) -> Option<(String, String)> {
        if let Some(p) = self.paths.get(prefix) {
            return Some((p.clone(), prefix.to_string()));
        }
        let pre = if prefix.ends_with('/') { prefix.to_string() } else { format!("{prefix}/") };
        self.paths
            .range(pre.clone()..)
            .next()
            .filter(|(k, _)| k.starts_with(&pre))
            .map(|(k, v)| (v.clone(), k.clone()))
    }
}

// MARK: identical files and reflinks

pub fn sha256(path: &str, limit: Option<u64>) -> Option<String> {
    let mut f = fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    let mut left = limit.unwrap_or(u64::MAX);
    let mut buf = vec![0u8; 1 << 20];
    while left > 0 {
        let want = buf.len().min(left.min(usize::MAX as u64) as usize);
        let n = f.read(&mut buf[..want]).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        left -= n as u64;
    }
    Some(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Physical offset of a file's first extent. Equal offsets mean the files already share
/// storage (a reflink), so merging them would free nothing. None = unknown (treated as unshared).
#[cfg(target_os = "linux")]
pub fn physical_offset(path: &str) -> Option<i64> {
    use std::os::unix::io::AsRawFd;
    let f = fs::File::open(path).ok()?;
    // struct fiemap (32 bytes) + one struct fiemap_extent (56 bytes)
    let mut buf = [0u8; 32 + 56];
    buf[8..16].copy_from_slice(&u64::MAX.to_ne_bytes()); // fm_length: whole file
    buf[24..28].copy_from_slice(&1u32.to_ne_bytes()); // fm_extent_count
    const FS_IOC_FIEMAP: libc::c_ulong = 0xC020_660B;
    if unsafe { libc::ioctl(f.as_raw_fd(), FS_IOC_FIEMAP, buf.as_mut_ptr()) } != 0 {
        return None;
    }
    let mapped = u32::from_ne_bytes(buf[20..24].try_into().ok()?);
    if mapped == 0 {
        return None;
    }
    Some(i64::from_ne_bytes(buf[32 + 8..32 + 16].try_into().ok()?))
}

#[cfg(target_os = "macos")]
pub fn physical_offset(path: &str) -> Option<i64> {
    use std::os::unix::io::AsRawFd;
    let f = fs::File::open(path).ok()?;
    let mut l: libc::log2phys = unsafe { std::mem::zeroed() };
    l.l2p_contigbytes = 1;
    const F_LOG2PHYS_EXT: libc::c_int = 65;
    if unsafe { libc::fcntl(f.as_raw_fd(), F_LOG2PHYS_EXT, &mut l) } == -1 { None } else { Some(l.l2p_devoffset) }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn physical_offset(_: &str) -> Option<i64> {
    None
}

/// Copy-on-write clone of `src` at `dst` (dst must not exist). Err on filesystems without
/// reflinks (ext4, tmpfs…): callers must treat that as "can't merge", never as fatal.
#[cfg(target_os = "linux")]
pub fn clone_file(src: &str, dst: &str) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let s = fs::File::open(src)?;
    let d = fs::OpenOptions::new().write(true).create_new(true).open(dst)?;
    const FICLONE: libc::c_ulong = 0x4004_9409;
    if unsafe { libc::ioctl(d.as_raw_fd(), FICLONE, s.as_raw_fd()) } != 0 {
        let e = std::io::Error::last_os_error();
        drop(d);
        let _ = fs::remove_file(dst);
        return Err(e);
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn clone_file(src: &str, dst: &str) -> std::io::Result<()> {
    extern "C" {
        fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> libc::c_int;
    }
    let (s, d) = (std::ffi::CString::new(src)?, std::ffi::CString::new(dst)?);
    if unsafe { clonefile(s.as_ptr(), d.as_ptr(), 0) } == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn clone_file(_: &str, _: &str) -> std::io::Result<()> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no reflink support"))
}

/// Shared by the whole crate: memoizes tree measurements within one scan.
#[derive(Default)]
pub struct MeasureCache(pub std::cell::RefCell<HashMap<String, TreeInfo>>);
