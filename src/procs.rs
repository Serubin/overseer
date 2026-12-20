//! Process probe (D-27): which processes of this user belong to a worker's terminal or run in
//! its worktree, read from `/proc` on Linux and from libproc and sysctl on macOS.

use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};

const ENVIRON_LIMIT: u64 = 2 * 1024 * 1024;
const HANDLE_VAR: &str = "ORCA_TERMINAL_HANDLE";
const RUNTIME_VAR: &str = "ORCA_RUNTIME_SOURCE_INCARNATION";

/// Why a process was matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Why {
    Handle(String),
    Cwd(PathBuf),
    /// Its environment was too large to read, so it may carry any handle.
    Oversized,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    pub pid: u32,
    pub comm: String,
    pub why: Why,
}

impl Match {
    pub fn describe(&self) -> String {
        let what = match &self.why {
            Why::Handle(h) => format!("has {HANDLE_VAR} {h}"),
            Why::Cwd(w) => format!("has its working directory in {}", w.display()),
            Why::Oversized => {
                "has an environment too large to read, so it may belong to it".to_owned()
            }
        };
        format!("pid {} ({}): {what}", self.pid, self.comm)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// No process matched, and the scan saw Orca's runtime, so it can see its terminals.
    NoneFound {
        scanned: usize,
        runtime: String,
    },
    Found(Vec<Match>),
    /// The scan cannot prove absence.
    Inconclusive(String),
}

struct Proc {
    pid: u32,
    comm: String,
    cwd: Option<PathBuf>,
    handles: Vec<String>,
    oversized: bool,
}

/// One pass over the process list.
pub struct Scan {
    procs: Vec<Proc>,
    scanned: usize,
    runtimes: HashSet<String>,
    unavailable: Option<String>,
    unreadable: usize,
}

impl Scan {
    pub fn unavailable(why: impl Into<String>) -> Self {
        Scan {
            procs: Vec::new(),
            scanned: 0,
            runtimes: HashSet::new(),
            unavailable: Some(why.into()),
            unreadable: 0,
        }
    }

    /// Reads `root` (`/proc`): processes of `uid` other than `own_pid`; `ignore_exe` names a
    /// binary whose processes never match (sr's own sccache server).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn read(root: &Path, own_pid: u32, uid: u32, ignore_exe: Option<&Path>) -> Self {
        let entries = match std::fs::read_dir(root) {
            Ok(e) => e,
            Err(e) => return Scan::unavailable(format!("cannot read {}: {e}", root.display())),
        };
        let mut scan = Scan {
            procs: Vec::new(),
            scanned: 0,
            runtimes: HashSet::new(),
            unavailable: None,
            unreadable: 0,
        };
        for e in entries.flatten() {
            let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<u32>().ok()) else {
                continue;
            };
            scan.one(&e.path(), pid, own_pid, uid, ignore_exe);
        }
        scan
    }

    fn env_entry(&mut self, proc: &mut Proc, entry: &[u8]) {
        if let Some(h) = entry.strip_prefix(format!("{HANDLE_VAR}=").as_bytes()) {
            proc.handles.push(String::from_utf8_lossy(h).into_owned());
        } else if let Some(r) = entry.strip_prefix(format!("{RUNTIME_VAR}=").as_bytes()) {
            self.runtimes
                .insert(String::from_utf8_lossy(r).into_owned());
        }
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn one(&mut self, dir: &Path, pid: u32, own_pid: u32, uid: u32, ignore_exe: Option<&Path>) {
        let Ok(status) = std::fs::read_to_string(dir.join("status")) else {
            return;
        };
        let field = |k: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(k))
                .map(str::trim)
                .unwrap_or_default()
        };
        if field("Uid:")
            .split_whitespace()
            .next()
            .and_then(|u| u.parse::<u32>().ok())
            != Some(uid)
        {
            return;
        }
        if field("State:").starts_with('Z') {
            return;
        }
        let comm = std::fs::read_to_string(dir.join("stat"))
            .ok()
            .and_then(|s| {
                let (a, b) = (s.find('(')?, s.rfind(')')?);
                s.get(a + 1..b).map(str::to_owned)
            })
            .unwrap_or_default();
        let mut proc = Proc {
            pid,
            comm,
            cwd: None,
            handles: Vec::new(),
            oversized: false,
        };
        match std::fs::File::open(dir.join("environ")) {
            Ok(f) => {
                let mut buf = Vec::new();
                match f.take(ENVIRON_LIMIT + 1).read_to_end(&mut buf) {
                    Ok(_) if buf.len() as u64 > ENVIRON_LIMIT => proc.oversized = true,
                    Ok(_) => {
                        for entry in buf.split(|b| *b == 0) {
                            self.env_entry(&mut proc, entry);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                    Err(_) => self.unreadable += 1,
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => self.unreadable += 1,
        }
        match std::fs::read_link(dir.join("cwd")) {
            Ok(p) => {
                let s = p.to_string_lossy();
                proc.cwd = Some(PathBuf::from(s.strip_suffix(" (deleted)").unwrap_or(&s)));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => self.unreadable += 1,
        }
        self.scanned += 1;
        if pid == own_pid {
            return;
        }
        if let Some(bin) = ignore_exe
            && std::fs::read_link(dir.join("exe")).is_ok_and(|exe| exe == bin)
        {
            return;
        }
        self.procs.push(proc);
    }

    /// What the scan says about a worker: processes with `handle` in their environment or a
    /// working directory in `worktree`. Absence counts only when the scan saw a process of
    /// Orca's `runtime_id`.
    pub fn probe(
        &self,
        handle: Option<&str>,
        worktree: Option<&Path>,
        runtime_id: Option<&str>,
    ) -> Probe {
        if let Some(why) = &self.unavailable {
            return Probe::Inconclusive(why.clone());
        }
        let roots: Vec<PathBuf> = worktree
            .into_iter()
            .flat_map(|w| {
                let canonical = std::fs::canonicalize(w).ok();
                std::iter::once(w.to_owned()).chain(canonical)
            })
            .collect();
        let mut found = Vec::new();
        for p in &self.procs {
            let why = if p.oversized {
                Some(Why::Oversized)
            } else if let Some(h) = handle.filter(|h| p.handles.iter().any(|x| x == h)) {
                Some(Why::Handle(h.to_owned()))
            } else {
                p.cwd
                    .as_ref()
                    .filter(|c| roots.iter().any(|r| c.starts_with(r)))
                    .map(|_| Why::Cwd(worktree.map(Path::to_owned).unwrap_or_default()))
            };
            if let Some(why) = why {
                found.push(Match {
                    pid: p.pid,
                    comm: p.comm.clone(),
                    why,
                });
            }
        }
        if !found.is_empty() {
            return Probe::Found(found);
        }
        match runtime_id {
            Some(r) if self.runtimes.contains(r) => Probe::NoneFound {
                scanned: self.scanned,
                runtime: r.to_owned(),
            },
            _ => Probe::Inconclusive("cannot see Orca's terminal processes".to_owned()),
        }
    }

    /// Processes whose environment names Orca's runtime `runtime_id`, for a calibration check
    /// that needs no Orca call (the list hint uses sr's own).
    pub fn sees_runtime(&self, runtime_id: &str) -> bool {
        self.runtimes.contains(runtime_id)
    }

    /// Same-uid processes whose environment or working directory could not be read.
    pub fn unreadable(&self) -> usize {
        self.unreadable
    }
}

/// Scans the processes once. Elsewhere than Linux and macOS the scan is unavailable and every
/// probe is inconclusive.
pub fn scan(ignore_exe: Option<&Path>) -> Scan {
    // SAFETY: getuid never fails and touches no memory.
    let uid = unsafe { libc::getuid() };
    let ignore = ignore_exe.map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned()));
    let me = std::process::id();
    #[cfg(target_os = "macos")]
    return macos::read(me, uid, ignore.as_deref());
    #[cfg(target_os = "linux")]
    return Scan::read(Path::new("/proc"), me, uid, ignore.as_deref());
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (me, uid, ignore);
        Scan::unavailable("no process probe on this platform")
    }
}

/// The environment strings of a `KERN_PROCARGS2` answer; `None` when the kernel withheld them.
#[cfg(target_os = "macos")]
fn environ_of(raw: &[u8]) -> Option<Vec<&[u8]>> {
    let argc = usize::try_from(i32::from_ne_bytes(raw.get(..4)?.try_into().ok()?)).ok()?;
    let rest = &raw[4..];
    let end = rest.iter().position(|b| *b == 0)?;
    let args = end + rest[end..].iter().position(|b| *b != 0)?;
    let env: Vec<&[u8]> = rest[args..]
        .split(|b| *b == 0)
        .skip(argc)
        .filter(|e| !e.is_empty())
        .collect();
    (!env.is_empty()).then_some(env)
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    fn info<T>(pid: i32, flavor: i32) -> Option<T> {
        let size = std::mem::size_of::<T>() as i32;
        let mut v = std::mem::MaybeUninit::<T>::zeroed();
        // SAFETY: the kernel writes at most `size` bytes of plain data into `v`.
        let n = unsafe { libc::proc_pidinfo(pid, flavor, 0, v.as_mut_ptr().cast(), size) };
        // SAFETY: `n == size` means it was filled; zeroed is valid for these C structs.
        (n == size).then(|| unsafe { v.assume_init() })
    }

    fn pids() -> Option<Vec<i32>> {
        let mut buf = vec![0i32; 4096];
        loop {
            let bytes = std::mem::size_of_val(&buf[..]) as i32;
            // SAFETY: the buffer is `bytes` long.
            let n = unsafe { libc::proc_listallpids(buf.as_mut_ptr().cast(), bytes) };
            let n = usize::try_from(n).ok().filter(|n| *n > 0)?;
            if n < buf.len() {
                buf.truncate(n);
                return Some(buf);
            }
            buf = vec![0; buf.len() * 2];
        }
    }

    fn cstr(b: &[libc::c_char]) -> Vec<u8> {
        b.iter()
            .take_while(|c| **c != 0)
            .map(|c| *c as u8)
            .collect()
    }

    pub(super) fn read(own_pid: u32, uid: u32, ignore_exe: Option<&Path>) -> Scan {
        let Some(pids) = pids() else {
            return Scan::unavailable("cannot list processes");
        };
        let mut scan = Scan {
            procs: Vec::new(),
            scanned: 0,
            runtimes: HashSet::new(),
            unavailable: None,
            unreadable: 0,
        };
        let mut buf = vec![0u8; 1 << 20];
        for pid in pids {
            let Some(b) = info::<libc::proc_bsdinfo>(pid, libc::PROC_PIDTBSDINFO) else {
                continue;
            };
            if b.pbi_ruid != uid || b.pbi_status == libc::SZOMB {
                continue;
            }
            let mut proc = Proc {
                pid: pid as u32,
                comm: String::from_utf8_lossy(&cstr(&b.pbi_comm)).into_owned(),
                cwd: None,
                handles: Vec::new(),
                oversized: false,
            };
            let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
            let mut len = buf.len();
            // SAFETY: `len` is the buffer's size and the kernel writes no more.
            let rc = unsafe {
                libc::sysctl(
                    mib.as_mut_ptr(),
                    3,
                    buf.as_mut_ptr().cast(),
                    &mut len,
                    std::ptr::null_mut(),
                    0,
                )
            };
            match (rc == 0).then(|| environ_of(&buf[..len])).flatten() {
                Some(env) => {
                    for e in env {
                        scan.env_entry(&mut proc, e)
                    }
                }
                None => scan.unreadable += 1,
            }
            match info::<libc::proc_vnodepathinfo>(pid, libc::PROC_PIDVNODEPATHINFO) {
                Some(v) => {
                    let p = cstr(v.pvi_cdir.vip_path.as_flattened());
                    proc.cwd = Some(PathBuf::from(std::ffi::OsStr::from_bytes(&p)));
                }
                None => scan.unreadable += 1,
            }
            scan.scanned += 1;
            if proc.pid == own_pid {
                continue;
            }
            if let Some(bin) = ignore_exe {
                let mut p = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
                // SAFETY: the buffer has the size passed.
                let n = unsafe { libc::proc_pidpath(pid, p.as_mut_ptr().cast(), p.len() as u32) };
                if n > 0 && Path::new(std::ffi::OsStr::from_bytes(&p[..n as usize])) == bin {
                    continue;
                }
            }
            scan.procs.push(proc);
        }
        scan
    }
}

/// The Orca runtime id of sr's own process, when sr runs inside an Orca terminal.
pub fn own_runtime() -> Option<String> {
    std::env::var(RUNTIME_VAR).ok().filter(|r| !r.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: u32 = 1;

    #[cfg(target_os = "macos")]
    #[test]
    fn procargs_environment_starts_after_argv() {
        let mut raw = 3i32.to_ne_bytes().to_vec();
        raw.extend_from_slice(b"/bin/env\0\0\0\0env\0\0ORCA_TERMINAL_HANDLE=arg\0");
        assert_eq!(environ_of(&raw), None, "withheld");
        raw.extend_from_slice(b"ORCA_TERMINAL_HANDLE=term_a\0X=\0\0");
        assert_eq!(
            environ_of(&raw).unwrap(),
            [b"ORCA_TERMINAL_HANDLE=term_a".as_slice(), b"X="]
        );
        for n in 0..raw.len() {
            environ_of(&raw[..n]);
        }
    }

    fn uid() -> u32 {
        // SAFETY: getuid never fails.
        unsafe { libc::getuid() }
    }

    /// A fake `/proc` entry.
    fn proc_entry(root: &Path, pid: u32, env: &[&str], cwd: &Path) {
        let d = root.join(pid.to_string());
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("status"),
            format!(
                "Name:\tx\nState:\tS (sleeping)\nUid:\t{0}\t{0}\t{0}\t{0}\n",
                uid()
            ),
        )
        .unwrap();
        std::fs::write(d.join("stat"), format!("{pid} (sl eep) S 1 2 3\n")).unwrap();
        let mut environ = Vec::new();
        for e in env {
            environ.extend_from_slice(e.as_bytes());
            environ.push(0);
        }
        std::fs::write(d.join("environ"), environ).unwrap();
        std::os::unix::fs::symlink(cwd, d.join("cwd")).unwrap();
    }

    fn scan_of(root: &Path) -> Scan {
        Scan::read(root, ME, uid(), None)
    }

    #[test]
    fn environ_match_is_whole_entry() {
        let dir = tempfile::tempdir().unwrap();
        proc_entry(
            dir.path(),
            10,
            &["ORCA_TERMINAL_HANDLE=term_ab"],
            Path::new("/"),
        );
        proc_entry(
            dir.path(),
            11,
            &["X_ORCA_TERMINAL_HANDLE=term_a"],
            Path::new("/"),
        );
        proc_entry(
            dir.path(),
            12,
            &["ORCA_RUNTIME_SOURCE_INCARNATION=r1"],
            Path::new("/"),
        );
        let scan = scan_of(dir.path());
        assert!(matches!(
            scan.probe(Some("term_a"), None, Some("r1")),
            Probe::NoneFound { .. }
        ));
        let Probe::Found(m) = scan.probe(Some("term_ab"), None, Some("r1")) else {
            panic!("term_ab should match");
        };
        assert_eq!(m.len(), 1);
        assert_eq!((m[0].pid, m[0].comm.as_str()), (10, "sl eep"));
    }

    #[test]
    fn cwd_under_worktree_matches_and_sibling_prefix_does_not() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proc");
        let w = dir.path().join("w");
        std::fs::create_dir_all(w.join("t-1/src")).unwrap();
        std::fs::create_dir_all(w.join("t-10")).unwrap();
        proc_entry(&root, 20, &[], &w.join("t-10"));
        proc_entry(
            &root,
            21,
            &["ORCA_RUNTIME_SOURCE_INCARNATION=r1"],
            Path::new("/"),
        );
        let scan = scan_of(&root);
        let t1 = w.join("t-1");
        assert!(matches!(
            scan.probe(None, Some(&t1), Some("r1")),
            Probe::NoneFound { .. }
        ));
        proc_entry(&root, 22, &[], &w.join("t-1/src"));
        let Probe::Found(m) = scan_of(&root).probe(None, Some(&t1), Some("r1")) else {
            panic!("t-1/src is inside t-1");
        };
        assert_eq!(m.iter().map(|m| m.pid).collect::<Vec<_>>(), [22]);

        let gone = w.join("t-2");
        let deleted = PathBuf::from(format!("{} (deleted)", gone.display()));
        proc_entry(&root, 23, &[], &deleted);
        let Probe::Found(m) = scan_of(&root).probe(None, Some(&gone), Some("r1")) else {
            panic!("a deleted cwd still counts");
        };
        assert_eq!(m.iter().map(|m| m.pid).collect::<Vec<_>>(), [23]);
    }

    #[test]
    fn oversized_environ_counts_as_a_match() {
        let dir = tempfile::tempdir().unwrap();
        proc_entry(dir.path(), 30, &[], Path::new("/"));
        std::fs::write(
            dir.path().join("30/environ"),
            vec![b'a'; ENVIRON_LIMIT as usize + 1],
        )
        .unwrap();
        proc_entry(
            dir.path(),
            31,
            &["ORCA_RUNTIME_SOURCE_INCARNATION=r1"],
            Path::new("/"),
        );
        let Probe::Found(m) = scan_of(dir.path()).probe(Some("term_x"), None, Some("r1")) else {
            panic!("an unreadable environment may hide the handle");
        };
        assert_eq!((m[0].pid, &m[0].why), (30, &Why::Oversized));
    }

    #[test]
    fn no_runtime_process_is_inconclusive() {
        let dir = tempfile::tempdir().unwrap();
        proc_entry(
            dir.path(),
            40,
            &["ORCA_RUNTIME_SOURCE_INCARNATION=other"],
            Path::new("/"),
        );
        let scan = scan_of(dir.path());
        for runtime in [None, Some("r1")] {
            assert!(
                matches!(scan.probe(Some("t"), None, runtime), Probe::Inconclusive(_)),
                "{runtime:?}"
            );
        }
        let missing = Scan::read(&dir.path().join("none"), ME, uid(), None);
        assert!(matches!(
            missing.probe(Some("t"), None, Some("other")),
            Probe::Inconclusive(_)
        ));
    }

    #[test]
    fn zombies_other_users_and_sr_itself_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        proc_entry(dir.path(), 50, &["ORCA_TERMINAL_HANDLE=t"], Path::new("/"));
        std::fs::write(
            dir.path().join("50/status"),
            format!("State:\tZ (zombie)\nUid:\t{0}\t{0}\n", uid()),
        )
        .unwrap();
        proc_entry(dir.path(), 51, &["ORCA_TERMINAL_HANDLE=t"], Path::new("/"));
        std::fs::write(
            dir.path().join("51/status"),
            "State:\tS\nUid:\t4294967294\t4294967294\n",
        )
        .unwrap();
        proc_entry(
            dir.path(),
            ME,
            &[
                "ORCA_TERMINAL_HANDLE=t",
                "ORCA_RUNTIME_SOURCE_INCARNATION=r1",
            ],
            Path::new("/"),
        );
        assert!(matches!(
            scan_of(dir.path()).probe(Some("t"), None, Some("r1")),
            Probe::NoneFound { .. }
        ));
    }
}
