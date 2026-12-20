//! Read-only proof that an ignored worktree directory already has a durable copy (D-25).

use crate::config::Durable;
use crate::reclaim::list_some;
use std::fs::Metadata;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// A destination file newer than this past `now` is not trusted as "newer".
const FUTURE_SLACK: Duration = Duration::from_secs(2);

/// What was proven for one declared source.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Proven {
    pub source: String,
    pub root: PathBuf,
    pub identical: usize,
    /// Worktree-relative paths accepted because the destination copy is newer.
    pub newer: Vec<String>,
}

impl Proven {
    pub fn describe(&self) -> String {
        let mut s = format!(
            "{} → {} ({} identical, {} newer at the destination",
            self.source,
            self.root.display(),
            self.identical,
            self.newer.len()
        );
        if !self.newer.is_empty() {
            s.push_str(&format!(": {}", list_some(&self.newer)));
        }
        s.push(')');
        s
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Every candidate entry is covered by a verified copy.
    Copied(Vec<Proven>),
    /// Something has no verified copy; each item says what and why.
    Refused(Vec<String>),
    /// The check could not decide.
    Failed(String),
}

/// The declared source holding `entry` (equal to it or above it), if any.
pub fn declaring<'a>(durable: &'a [Durable], entry: &str) -> Option<&'a Durable> {
    durable
        .iter()
        .filter(|d| d.dest.is_some())
        .find(|d| entry == d.source || entry.starts_with(&d.source))
}

/// Whether `source` may be trusted as a durable-copy source: an ignore rule matches it and no
/// tracked file lives under it.
pub fn source_is_eligible(wt: &Path, source: &str) -> anyhow::Result<bool> {
    let (ignored, _) = crate::git::run_status(wt, &["check-ignore", "-q", "--", source])?;
    let tracked = crate::git::run(wt, &["ls-files", "-z", "--", source])?;
    Ok(ignored && tracked.is_empty())
}

/// Checks each `(declared source, ignored entry)` pair against the destination.
pub fn verify(wt: &Path, entries: &[(&Durable, &str)]) -> Verdict {
    let wt_real = match std::fs::canonicalize(wt) {
        Ok(p) => p,
        Err(e) => return Verdict::Failed(format!("could not resolve {}: {e}", wt.display())),
    };
    let mut proven: Vec<Proven> = Vec::new();
    let mut refused: Vec<String> = Vec::new();
    let mut roots: Vec<(String, Result<PathBuf, String>)> = Vec::new();
    let now = SystemTime::now();
    for (d, entry) in entries {
        let root = match roots.iter().find(|(s, _)| *s == d.source) {
            Some((_, r)) => r.clone(),
            None => {
                let r = match resolve_root(d, &wt_real) {
                    Ok(r) => Ok(r),
                    Err(Bad::Refuse(w)) => Err(w),
                    Err(Bad::Fail(w)) => return Verdict::Failed(w),
                };
                roots.push((d.source.clone(), r.clone()));
                r
            }
        };
        let root = match root {
            Ok(r) => r,
            Err(why) => {
                let item = format!("{} ({why})", d.source);
                if !refused.contains(&item) {
                    refused.push(item);
                }
                continue;
            }
        };
        let rel = &entry[d.source.len().min(entry.len())..];
        let rel = rel.trim_end_matches('/');
        let dest = if rel.is_empty() {
            root.clone()
        } else {
            root.join(rel)
        };
        if dest.starts_with(&wt_real) {
            refused.push(format!(
                "{entry} (destination {} is inside the worktree)",
                dest.display()
            ));
            continue;
        }
        let at = match proven.iter().position(|p| p.source == d.source) {
            Some(i) => i,
            None => {
                proven.push(Proven {
                    source: d.source.clone(),
                    root: root.clone(),
                    ..Proven::default()
                });
                proven.len() - 1
            }
        };
        let walk = Walk {
            wt,
            entry_rel: entry.trim_end_matches('/'),
            now,
        };
        match walk.run(&dest, &mut proven[at], &mut refused) {
            Ok(()) => {}
            Err(w) => return Verdict::Failed(w),
        }
    }
    if refused.is_empty() {
        Verdict::Copied(proven)
    } else {
        Verdict::Refused(refused)
    }
}

enum Bad {
    Refuse(String),
    Fail(String),
}

/// The canonical destination root, or why it cannot be used.
fn resolve_root(d: &Durable, wt_real: &Path) -> Result<PathBuf, Bad> {
    let dest = d
        .dest
        .as_deref()
        .expect("declaring() skips unexpanded entries");
    let real = match std::fs::canonicalize(dest) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(Bad::Refuse(format!(
                "durable root {} does not exist",
                dest.display()
            )));
        }
        Err(e) => {
            return Err(Bad::Fail(format!(
                "could not resolve durable root {}: {e}",
                dest.display()
            )));
        }
    };
    match std::fs::metadata(&real) {
        Ok(m) if m.is_dir() => {}
        Ok(_) => {
            return Err(Bad::Refuse(format!(
                "durable root {} is not a directory",
                real.display()
            )));
        }
        Err(e) => {
            return Err(Bad::Fail(format!(
                "could not read durable root {}: {e}",
                real.display()
            )));
        }
    }
    if real.starts_with(wt_real) {
        return Err(Bad::Refuse(format!(
            "durable root {} is inside the worktree",
            real.display()
        )));
    }
    Ok(real)
}

struct Walk<'a> {
    wt: &'a Path,
    /// The ignored entry, worktree-relative, without a trailing `/`.
    entry_rel: &'a str,
    now: SystemTime,
}

/// Paths named per run; the walk stops once this many differences are known.
const MAX_REFUSALS: usize = 5;

impl Walk<'_> {
    /// Walks the source and destination together. `Err` is an unreadable path.
    fn run(
        &self,
        dest: &Path,
        proven: &mut Proven,
        refused: &mut Vec<String>,
    ) -> Result<(), String> {
        let mut stack = vec![(
            self.entry_rel.to_owned(),
            self.wt.join(self.entry_rel),
            dest.to_owned(),
        )];
        while let Some((rel, src, dst)) = stack.pop() {
            if refused.len() >= MAX_REFUSALS {
                break;
            }
            let sm = std::fs::symlink_metadata(&src)
                .map_err(|e| format!("could not read {}: {e}", src.display()))?;
            let dm = match std::fs::symlink_metadata(&dst) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    refused.push(format!("{rel} (missing at {})", dst.display()));
                    continue;
                }
                Err(e) => return Err(format!("could not read {}: {e}", dst.display())),
            };
            let ft = sm.file_type();
            if ft.is_dir() {
                if !dm.file_type().is_dir() {
                    refused.push(format!("{rel} (not a directory at {})", dst.display()));
                    continue;
                }
                let mut names = Vec::new();
                for e in std::fs::read_dir(&src)
                    .map_err(|e| format!("could not read {}: {e}", src.display()))?
                {
                    let e = e.map_err(|e| format!("could not read {}: {e}", src.display()))?;
                    names.push(e.file_name());
                }
                names.sort();
                for n in names.into_iter().rev() {
                    let n_s = n.to_string_lossy();
                    stack.push((format!("{rel}/{n_s}"), src.join(&n), dst.join(&n)));
                }
            } else if ft.is_symlink() {
                if !dm.file_type().is_symlink() {
                    refused.push(format!("{rel} (not a symlink at {})", dst.display()));
                    continue;
                }
                let a = std::fs::read_link(&src)
                    .map_err(|e| format!("could not read {}: {e}", src.display()))?;
                let b = std::fs::read_link(&dst)
                    .map_err(|e| format!("could not read {}: {e}", dst.display()))?;
                if a == b {
                    proven.identical += 1;
                } else {
                    refused.push(format!(
                        "{rel} (symlink target differs at {})",
                        dst.display()
                    ));
                }
            } else if ft.is_file() {
                if !dm.file_type().is_file() {
                    refused.push(format!("{rel} (not a regular file at {})", dst.display()));
                    continue;
                }
                self.file(&rel, &src, &sm, &dst, &dm, proven, refused)?;
            } else {
                refused.push(format!("{rel} (not a regular file, directory or symlink)"));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn file(
        &self,
        rel: &str,
        src: &Path,
        sm: &Metadata,
        dst: &Path,
        dm: &Metadata,
        proven: &mut Proven,
        refused: &mut Vec<String>,
    ) -> Result<(), String> {
        if (sm.dev(), sm.ino()) == (dm.dev(), dm.ino()) {
            refused.push(format!("{rel} (same file as {})", dst.display()));
            return Ok(());
        }
        if sm.len() == dm.len() && same_bytes(src, dst)? {
            proven.identical += 1;
            return Ok(());
        }
        match newer_copy(sm, dm, self.now)? {
            Newer::Yes => proven.newer.push(rel.to_owned()),
            Newer::No(why) => {
                refused.push(format!("{rel} (differs at {} and {why})", dst.display()))
            }
        }
        Ok(())
    }
}

enum Newer {
    Yes,
    No(&'static str),
}

/// Whether `dst`, which differs from `src`, is a later edit of a copy taken from the source's
/// final state: modified after the source, created after the source's last change, and with no
/// timestamp in the future.
fn newer_copy(src: &Metadata, dst: &Metadata, now: SystemTime) -> Result<Newer, String> {
    let (Ok(sm), Ok(dm)) = (src.modified(), dst.modified()) else {
        return Ok(Newer::No("has no modification time"));
    };
    if dm <= sm {
        return Ok(Newer::No("is not newer there"));
    }
    let limit = now + FUTURE_SLACK;
    if dm > limit || sm > limit {
        return Ok(Newer::No("has a modification time in the future"));
    }
    match dst.created() {
        Ok(born) if born > sm => Ok(Newer::Yes),
        Ok(_) => Ok(Newer::No("was created before the last edit here")),
        Err(e) if e.kind() == std::io::ErrorKind::Unsupported => {
            Ok(Newer::No("has no birth time to prove it is a later edit"))
        }
        Err(e) => Err(format!("could not read the birth time of the copy: {e}")),
    }
}

/// Streams both files; the caller has checked the lengths match.
fn same_bytes(a: &Path, b: &Path) -> Result<bool, String> {
    let open = |p: &Path| {
        std::fs::File::open(p).map_err(|e| format!("could not read {}: {e}", p.display()))
    };
    let (mut fa, mut fb) = (open(a)?, open(b)?);
    let (mut ba, mut bb) = (vec![0u8; 64 * 1024], vec![0u8; 64 * 1024]);
    loop {
        let na = fill(&mut fa, &mut ba, a)?;
        let nb = fill(&mut fb, &mut bb, b)?;
        if na != nb || ba[..na] != bb[..nb] {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
    }
}

fn fill(f: &mut std::fs::File, buf: &mut [u8], p: &Path) -> Result<usize, String> {
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("could not read {}: {e}", p.display())),
        }
    }
    Ok(n)
}

// APFS refuses a name that is not UTF-8.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn a_non_utf8_name_is_compared_as_itself() {
        let dir = tempfile::tempdir().unwrap();
        let (wt, root) = (dir.path().join("wt"), dir.path().join("root"));
        let bad = OsStr::from_bytes(b"a\xff");
        let sibling = "a\u{FFFD}";
        std::fs::create_dir_all(&root).unwrap();
        for name in [bad, OsStr::new(sibling)] {
            std::fs::write(root.join(name), "sib").unwrap();
        }
        std::thread::sleep(Duration::from_millis(50));
        std::fs::create_dir_all(wt.join("x")).unwrap();
        std::fs::write(wt.join("x").join(bad), "real").unwrap();
        std::fs::write(wt.join("x").join(sibling), "sib").unwrap();
        let d = Durable {
            source: "x/".into(),
            dest: Some(root.clone()),
            shown: String::new(),
        };
        let got = verify(&wt, &[(&d, "x/")]);
        assert!(matches!(got, Verdict::Refused(_)), "{got:?}");
    }
}
