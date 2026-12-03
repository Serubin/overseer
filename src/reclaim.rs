//! Deletes the ignored build output of a worktree sr keeps (D-21), for cleanup and `sr gc`.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::Connection;

use crate::git;

const IGNORED_SHOWN: usize = 5;

/// Files already counted this run, by `(st_dev, st_ino)`, so a hard link counts once.
pub(crate) type Inodes = HashSet<(u64, u64)>;

/// What `build_output` deleted, or would delete in a dry run.
#[derive(Debug, Default)]
pub(crate) struct Reclaim {
    /// Entries deleted, as `git status` names them (`target/`).
    pub deleted: Vec<String>,
    /// Entries left in place, each with why.
    pub skipped: Vec<String>,
    /// Allocated bytes of `deleted`.
    pub bytes: u64,
    /// Set when the worktree could not be processed; `deleted` still lists what went first.
    pub error: Option<String>,
}

/// Deletes the build output of the worktree at `wt` (every ignored entry `is_build_output`
/// accepts) or, with `dry_run`, only measures it. Never follows a symlink out of the worktree.
pub(crate) fn build_output(wt: &Path, dry_run: bool, seen: &mut Inodes) -> Reclaim {
    let mut out = Reclaim::default();
    if let Err(e) = reclaim(wt, dry_run, seen, &mut out) {
        out.error = Some(format!("{e:#}"));
    }
    out
}

/// The device of `wt` once it is a real directory that is the top of a git worktree; a plain
/// directory inside a repo would otherwise show that repo's ignored paths.
pub(crate) fn worktree_dev(wt: &Path) -> Result<u64> {
    let meta = std::fs::symlink_metadata(wt)
        .with_context(|| format!("could not read {}", wt.display()))?;
    if !meta.is_dir() {
        bail!("{} is not a real directory", wt.display());
    }
    let top = git::run(wt, &["rev-parse", "--show-toplevel"])?;
    if std::fs::canonicalize(&top)? != std::fs::canonicalize(wt)? {
        bail!("{} is not the top of a git worktree", wt.display());
    }
    Ok(meta.dev())
}

/// The ignored entries of `wt` from `git status`, as it names them.
pub(crate) fn ignored(wt: &Path) -> Result<Vec<String>> {
    let status = git::run(
        wt,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--ignored=matching",
            "--untracked-files=normal",
        ],
    )?;
    Ok(status
        .split('\0')
        .filter_map(|l| l.strip_prefix("!! "))
        .map(str::to_owned)
        .collect())
}

/// Every repo and workspace checkout, which sr never touches even if a task records it.
pub(crate) fn off_limits(conn: &Connection) -> Result<HashSet<PathBuf>> {
    let mut stmt = conn.prepare("SELECT path FROM repo UNION SELECT path FROM workspace")?;
    let paths = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(paths
        .into_iter()
        .map(|p| std::fs::canonicalize(&p).unwrap_or_else(|_| PathBuf::from(p)))
        .collect())
}

/// The worktrees git lists for `repo`, canonical; `Err` says why they could not be listed.
pub(crate) fn worktrees_of(repo: &str) -> Result<Vec<PathBuf>, String> {
    let out = git::run(Path::new(repo), &["worktree", "list", "--porcelain"])
        .map_err(|e| format!("{e:#}"))?;
    Ok(out
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect())
}

/// Whether `wt` is a worktree sr manages: a real directory that is not a repo or workspace
/// checkout, is one of the task's repo's registered worktrees, and is the top of its own tree.
pub(crate) fn managed(
    wt: &str,
    listed: &Result<Vec<PathBuf>, String>,
    off_limits: &HashSet<PathBuf>,
) -> Result<(), String> {
    let path = Path::new(wt);
    let meta = std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_dir() {
        return Err("not a real directory".to_owned());
    }
    let canon = std::fs::canonicalize(path).map_err(|e| e.to_string())?;
    if off_limits.contains(&canon) {
        return Err("it is a repo or workspace checkout".to_owned());
    }
    let listed = listed
        .as_ref()
        .map_err(|e| format!("git could not list the repo's worktrees: {e}"))?;
    if !listed.contains(&canon) {
        return Err("the repo does not list it as a worktree".to_owned());
    }
    worktree_dev(path).map(drop).map_err(|e| format!("{e:#}"))
}

fn reclaim(wt: &Path, dry_run: bool, seen: &mut Inodes, out: &mut Reclaim) -> Result<()> {
    let dev = worktree_dev(wt)?;
    let mut entries = Vec::new();
    for e in ignored(wt)? {
        if is_build_output(wt, &e)? {
            entries.push(e);
        }
    }
    let names: Vec<&str> = entries.iter().map(String::as_str).collect();
    let repos = nested_repos(wt, &names).map_err(anyhow::Error::msg)?;

    let mut todo = Vec::new();
    for e in &entries {
        if let Some(r) = repos.iter().find(|r| overlaps(e, r)) {
            out.skipped
                .push(format!("{e} (holds a nested git repo: {r})"));
        } else if let Some(why) = unsafe_path(wt, e)? {
            out.skipped.push(format!("{e} ({why})"));
        } else {
            match measure(
                &wt.join(e.trim_end_matches('/')),
                e.ends_with('/'),
                dev,
                seen,
            )? {
                Measured::Size(bytes, inodes) => {
                    seen.extend(inodes);
                    todo.push((e, bytes));
                }
                Measured::Skip(why) => out.skipped.push(format!("{e} ({why})")),
                Measured::Gone => {}
            }
        }
    }

    for (e, bytes) in todo {
        if !dry_run {
            let path = wt.join(e.trim_end_matches('/'));
            let res = if e.ends_with('/') {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_file(&path)
            };
            match res {
                Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                    bail!("could not delete {e}: {err}");
                }
                _ => {}
            }
        }
        out.deleted.push(e.clone());
        out.bytes += bytes;
    }
    Ok(())
}

/// Whether `repo`, a directory found by `nested_repos`, is `entry` or lies on either side of it.
fn overlaps(entry: &str, repo: &str) -> bool {
    let e = entry.trim_end_matches('/');
    let under = |outer: &str, inner: &str| {
        inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
    };
    e == repo || under(e, repo) || under(repo, e)
}

/// Why `entry` may not be deleted by path: a component that is a symlink, or one that could
/// leave the worktree.
fn unsafe_path(wt: &Path, entry: &str) -> Result<Option<String>> {
    let mut path = PathBuf::from(wt);
    let mut rel = String::new();
    for part in entry.trim_end_matches('/').split('/') {
        if matches!(part, "" | "." | "..") {
            return Ok(Some("its path is not inside the worktree".to_owned()));
        }
        path.push(part);
        if !rel.is_empty() {
            rel.push('/');
        }
        rel.push_str(part);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => {
                return Ok(Some(format!("{rel} is a symlink")));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => bail!("could not read {rel}: {e}"),
        }
    }
    Ok(None)
}

enum Measured {
    /// Allocated bytes, and the hard-linked files counted in them.
    Size(u64, Inodes),
    Skip(&'static str),
    Gone,
}

/// Sizes `root` as `du` does (allocated blocks), without following links and counting each
/// hard-linked file once across `seen` and this walk. `dev` is the worktree's device.
fn measure(root: &Path, want_dir: bool, dev: u64, seen: &Inodes) -> Result<Measured> {
    let (mut bytes, mut local) = (0, Inodes::new());
    let mut stack = vec![root.to_path_buf()];
    while let Some(p) = stack.pop() {
        let m = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if p == root {
                    return Ok(Measured::Gone);
                }
                continue;
            }
            Err(e) => bail!("could not read {}: {e}", p.display()),
        };
        if p == root && m.is_dir() != want_dir {
            return Ok(Measured::Skip(if want_dir {
                "not a directory"
            } else {
                "not a regular file"
            }));
        }
        if m.dev() != dev {
            return Ok(Measured::Skip("a mount point under it"));
        }
        let first = !m.is_dir() && m.nlink() > 1;
        if first && (seen.contains(&(m.dev(), m.ino())) || !local.insert((m.dev(), m.ino()))) {
            continue;
        }
        bytes += m.blocks() * 512;
        if m.is_dir() {
            let dir =
                std::fs::read_dir(&p).with_context(|| format!("could not read {}", p.display()))?;
            for e in dir {
                stack.push(e?.path());
            }
        }
    }
    Ok(Measured::Size(bytes, local))
}

/// Binary units, one decimal from GiB up: `31.0 GiB`, `812 MiB`, `4 KiB`.
pub(crate) fn size(bytes: u64) -> String {
    const UNITS: [&str; 6] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB"];
    let (mut v, mut u) = (bytes as f64, 0);
    loop {
        let decimals = usize::from(u >= 3);
        let scale = 10f64.powi(decimals as i32);
        let shown = (v * scale).round() / scale;
        if shown >= 1024.0 && u < UNITS.len() - 1 {
            v /= 1024.0;
            u += 1;
        } else {
            return format!("{shown:.decimals$} {}", UNITS[u]);
        }
    }
}

/// Directory names whose ignored contents count as rebuildable build output.
const BUILD_OUTPUT: [&str; 15] = [
    "target",
    "node_modules",
    "dist",
    "build",
    ".venv",
    "venv",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".next",
    ".turbo",
    ".gradle",
    ".tox",
    "coverage",
];
const IGNORED_JUNK: [&str; 1] = [".DS_Store"];

/// Whether an ignored entry from `git status --ignored=matching` is build output: a junk file,
/// or anything under an allowlisted directory that an ignore rule matches itself and that holds
/// no tracked file. A directory whose files merely match a rule like `*.local` is not one.
pub(crate) fn is_build_output(wt: &Path, entry: &str) -> Result<bool> {
    let name = entry.rsplit('/').next().unwrap_or_default();
    if !entry.ends_with('/') && IGNORED_JUNK.contains(&name) {
        return Ok(true);
    }
    let parts: Vec<&str> = entry.trim_end_matches('/').split('/').collect();
    let dirs = if entry.ends_with('/') {
        parts.len()
    } else {
        parts.len() - 1
    };
    for i in 0..dirs {
        if !BUILD_OUTPUT.contains(&parts[i]) {
            continue;
        }
        let dir = format!("{}/", parts[..=i].join("/"));
        let (ignored, _) = git::run_status(wt, &["check-ignore", "-q", "--", &dir])?;
        let tracked = git::run(wt, &["ls-files", "-z", "--", &dir])?;
        if ignored && tracked.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Every directory under the ignored `entries` that holds a `.git` (dir, file or link, any
/// case) or is itself a bare repo: a nested repo, which `git worktree remove` deletes without
/// looking. Symlinks are not followed. `Err` names a directory that could not be read, since a
/// repo in it cannot be ruled out.
pub(crate) fn nested_repos(wt: &Path, entries: &[&str]) -> Result<Vec<String>, String> {
    let mut found = Vec::new();
    let mut stack: Vec<String> = Vec::new();
    for e in entries {
        let rel = e.trim_end_matches('/');
        if rel.rsplit('/').next().is_some_and(is_dot_git) {
            found.push(rel.rsplit_once('/').map_or(".", |(d, _)| d).to_owned());
            continue;
        }
        match std::fs::symlink_metadata(wt.join(rel)) {
            Ok(m) if m.is_dir() => stack.push(rel.to_owned()),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("could not scan {rel} for nested git repos: {e}")),
        }
    }
    while let Some(dir) = stack.pop() {
        let unreadable =
            |e: std::io::Error| format!("could not scan {dir} for nested git repos: {e}");
        if is_bare_repo(&wt.join(&dir)).map_err(unreadable)? {
            found.push(dir);
            continue;
        }
        for entry in std::fs::read_dir(wt.join(&dir)).map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            let name = entry.file_name();
            let rel = format!("{dir}/{}", name.to_string_lossy());
            if name.to_str().is_some_and(is_dot_git) {
                found.push(dir.clone());
            } else if entry.file_type().map_err(unreadable)?.is_dir() {
                stack.push(rel);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Case-insensitive, as git on a case-insensitive filesystem opens `.GIT` as `.git`.
fn is_dot_git(name: &str) -> bool {
    name.eq_ignore_ascii_case(".git")
}

/// Whether `dir` has the `HEAD`, `objects` and `refs` git looks for in a repo directory. Any
/// entry of those names counts, links included, so a repo is never ruled out by its layout.
fn is_bare_repo(dir: &Path) -> std::io::Result<bool> {
    for name in ["HEAD", "objects", "refs"] {
        match std::fs::symlink_metadata(dir.join(name)) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

pub(crate) fn list_some(paths: &[String]) -> String {
    let more = paths.len().saturating_sub(IGNORED_SHOWN);
    let mut s = paths[..paths.len().min(IGNORED_SHOWN)].join(", ");
    if more > 0 {
        s.push_str(&format!(" and {more} more"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(4096), "4 KiB");
        assert_eq!(size(812 * 1024 * 1024), "812 MiB");
        assert_eq!(size(31 << 30), "31.0 GiB");
        assert_eq!(size(7_600_000_000), "7.1 GiB");
        assert_eq!(size(1024 * 1024 - 1), "1 MiB");
    }

    #[test]
    fn a_hard_linked_file_counts_once() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        std::fs::write(a.join("f"), vec![7u8; 64 * 1024]).unwrap();
        std::fs::hard_link(a.join("f"), a.join("g")).unwrap();
        std::fs::hard_link(a.join("f"), b.join("h")).unwrap();
        let dev = std::fs::symlink_metadata(dir.path()).unwrap().dev();
        let mut seen = Inodes::new();
        let Measured::Size(first, inodes) = measure(&a, true, dev, &seen).unwrap() else {
            panic!("a is a directory");
        };
        assert!((64 * 1024..2 * 64 * 1024).contains(&first), "{first}");
        seen.extend(inodes);
        let Measured::Size(second, _) = measure(&b, true, dev, &seen).unwrap() else {
            panic!("b is a directory");
        };
        assert!(second < 64 * 1024, "{second}");
    }

    #[test]
    fn a_symlink_is_measured_as_a_link_and_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("big"), vec![1u8; 1 << 20]).unwrap();
        let t = dir.path().join("t");
        std::fs::create_dir(&t).unwrap();
        std::os::unix::fs::symlink(outside.path(), t.join("link")).unwrap();
        let dev = std::fs::symlink_metadata(dir.path()).unwrap().dev();
        let Measured::Size(n, _) = measure(&t, true, dev, &Inodes::new()).unwrap() else {
            panic!("t is a directory");
        };
        assert!(n < 1 << 20, "{n}");
        assert_eq!(
            unsafe_path(dir.path(), "t/link/").unwrap().as_deref(),
            Some("t/link is a symlink")
        );
    }
}
