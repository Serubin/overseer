//! Deletes the build output of a task: the ignored entries of a worktree sr keeps (D-21) and the
//! per-task Rust target directory sr recorded (D-23). Used by cleanup, `sr gc` and the automatic
//! reclaim that runs when a task is parked.

use std::collections::{HashMap, HashSet};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::config::{Build, TargetRoot};
use crate::status::{self, AttemptFacts, Status};
use crate::{git, store};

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
            "--no-optional-locks",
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

/// The statuses where a task's build output is not needed until someone acts on it: automatic
/// reclaim and `sr gc --parked` act on exactly these. `review` and the states between pipeline
/// rounds keep their build so the next round does not start from scratch.
pub(crate) const PARKED: [Status; 5] = [
    Status::Ready,
    Status::NeedsAttention,
    Status::Failed,
    Status::Done,
    Status::Canceled,
];

/// The dispatch of an attempt that may still be working, judged as cleanup judges it: only an
/// exited process, a released or never-started worker, or a reported outcome rules it out.
pub(crate) fn live_worker(conn: &Connection, task_id: i64) -> Result<Option<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT a.orca_dispatch_id, a.outcome, a.orca_state, a.liveness,
                EXISTS(SELECT 1 FROM task_event e
                       WHERE e.attempt_id = a.id AND e.kind = 'worker_released'),
                EXISTS(SELECT 1 FROM task_event e
                       WHERE e.attempt_id = a.id AND e.kind = 'attempt_failed')
         FROM attempt a WHERE a.task_id = ?1 ORDER BY a.id",
    )?;
    let rows = stmt.query_map(params![task_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            AttemptFacts::from_columns(r, 1)?,
            r.get::<_, bool>(4)?,
            r.get::<_, bool>(5)?,
        ))
    })?;
    for row in rows {
        let (dispatch, facts, released, start_failed) = row?;
        if !(released || start_failed || !facts.may_be_live() || facts.reported()) {
            return Ok(Some(dispatch));
        }
    }
    Ok(None)
}

// ---- what sr may delete ---------------------------------------------------------------------

/// The checkouts and worktrees sr must never delete or sit a target directory in or over, and
/// the registered worktrees of each repo, read once per run.
pub(crate) struct Ground {
    off_limits: HashSet<PathBuf>,
    protected: Vec<PathBuf>,
    lists: HashMap<String, Result<Vec<PathBuf>, String>>,
}

impl Ground {
    pub(crate) fn new(conn: &Connection) -> Result<Self> {
        let off_limits = off_limits(conn)?;
        let mut protected: Vec<PathBuf> = off_limits.iter().cloned().collect();
        let mut stmt = conn.prepare("SELECT worktree FROM task WHERE worktree IS NOT NULL")?;
        for w in stmt.query_map([], |r| r.get::<_, String>(0))? {
            let w = w?;
            protected.push(std::fs::canonicalize(&w).unwrap_or_else(|_| PathBuf::from(w)));
        }
        Ok(Ground {
            off_limits,
            protected,
            lists: HashMap::new(),
        })
    }

    /// Whether `wt` is a worktree sr manages, as [`managed`] decides it for `repo`.
    pub(crate) fn managed(&mut self, repo: &str, wt: &str) -> Result<(), String> {
        let list = self
            .lists
            .entry(repo.to_owned())
            .or_insert_with(|| worktrees_of(repo));
        managed(wt, list, &self.off_limits)
    }
}

/// A task's recorded target directory: the path sr created, the root it was created under, and
/// the device and inode it had.
#[derive(Debug, Clone)]
pub(crate) struct Recorded {
    pub dir: String,
    pub root: String,
    pub dev: u64,
    pub ino: u64,
}

pub(crate) fn recorded(conn: &Connection, task_id: i64) -> Result<Option<Recorded>> {
    let row = conn
        .query_row(
            "SELECT target_dir, target_root, target_dev, target_ino FROM task WHERE id = ?1",
            params![task_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            },
        )
        .optional()?;
    Ok(match row {
        Some((Some(dir), Some(root), Some(dev), Some(ino))) => Some(Recorded {
            dir,
            root,
            dev: dev as u64,
            ino: ino as u64,
        }),
        _ => None,
    })
}

/// `t-<id>-<8 lowercase hex>`, the only leaf name sr gives a task's target directory.
fn leaf_ok(leaf: &str, task_id: i64) -> bool {
    leaf.strip_prefix(&format!("t-{task_id}-"))
        .is_some_and(|h| h.len() == 8 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// `rec`'s path once it has the shape sr creates: absolute and normalized, `<root>/<repo>/<leaf>`
/// with `root` the recorded root and a leaf named for this task.
fn shape(rec: &Recorded, task_id: i64) -> Result<PathBuf, String> {
    let path = PathBuf::from(&rec.dir);
    let plain = path
        .components()
        .all(|c| matches!(c, Component::RootDir | Component::Normal(_)));
    // `components` hides `.`, `//` and a trailing `/`, so compare the text as well.
    let rebuilt: String = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(n) => Some(format!("/{}", n.to_string_lossy())),
            _ => None,
        })
        .collect();
    if !path.is_absolute() || !plain || rebuilt != rec.dir {
        return Err("the recorded path is not an absolute, normalized path".to_owned());
    }
    let root = Path::new(&rec.root);
    let leaf = path
        .file_name()
        .and_then(|l| l.to_str())
        .unwrap_or_default();
    let under_root = path
        .parent()
        .and_then(Path::parent)
        .is_some_and(|r| r == root && r.parent().is_some());
    if !under_root || !leaf_ok(leaf, task_id) {
        return Err("the recorded path is not <root>/<repo>/t-<id>-<hex>".to_owned());
    }
    Ok(path)
}

/// Why `canon`, a canonical directory, may not be a target directory: it is, holds, or lies in
/// a repo, workspace or task worktree.
fn conflicts(canon: &Path, protected: &[PathBuf]) -> Option<String> {
    protected
        .iter()
        .find(|p| canon.starts_with(p) || p.starts_with(canon))
        .map(|p| {
            format!(
                "it overlaps {}, a repo, workspace or task worktree",
                p.display()
            )
        })
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// A recorded target directory that passed every identity check.
enum Verified {
    Gone,
    Dir(std::fs::Metadata),
}

fn verify(rec: &Recorded, task_id: i64, protected: &[PathBuf]) -> Result<Verified, String> {
    let path = shape(rec, task_id)?;
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Verified::Gone),
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    if !meta.is_dir() {
        return Err("it is not a real directory (a link or file took its place)".to_owned());
    }
    let canon = std::fs::canonicalize(&path).map_err(|e| e.to_string())?;
    if canon != path {
        return Err(format!(
            "it resolves to {}, so a link lies on its path",
            canon.display()
        ));
    }
    if meta.uid() != euid() {
        return Err("it is not owned by this user".to_owned());
    }
    if (meta.dev(), meta.ino()) != (rec.dev, rec.ino) {
        return Err("it is not the directory sr created (device or inode differ)".to_owned());
    }
    if let Some(why) = conflicts(&canon, protected) {
        return Err(why);
    }
    Ok(Verified::Dir(meta))
}

/// What deleting a task's recorded target directory did, or would do in a dry run.
#[derive(Debug)]
pub(crate) struct Target {
    pub path: String,
    pub bytes: u64,
    pub deleted: bool,
    /// Why the directory was left in place.
    pub kept: Option<String>,
    pub error: Option<String>,
}

impl Target {
    /// `target dir <path> (12.0 GiB freed)`, `kept target dir <path>: <why>` or the failure.
    pub(crate) fn describe(&self, dry_run: bool) -> String {
        if let Some(e) = &self.error {
            return format!("failed on target dir {}: {e}", self.path);
        }
        match &self.kept {
            Some(why) => format!("kept target dir {}: {why}", self.path),
            None if dry_run => {
                format!("target dir {} (would free {})", self.path, size(self.bytes))
            }
            None => format!("target dir {} ({} freed)", self.path, size(self.bytes)),
        }
    }
}

/// Deletes the target directory recorded for `task_id`, when it passes every check, or with
/// `dry_run` only measures it. `None` when none is recorded or it is already gone. The record
/// stays, so the next worker start re-creates the same path.
pub(crate) fn target_output(
    conn: &Connection,
    task_id: i64,
    dry_run: bool,
    seen: &mut Inodes,
    ground: &Ground,
) -> Result<Option<Target>> {
    let Some(rec) = recorded(conn, task_id)? else {
        return Ok(None);
    };
    let mut t = Target {
        path: rec.dir.clone(),
        bytes: 0,
        deleted: false,
        kept: None,
        error: None,
    };
    let meta = match verify(&rec, task_id, &ground.protected) {
        Ok(Verified::Gone) => return Ok(None),
        Ok(Verified::Dir(m)) => m,
        Err(why) => {
            t.kept = Some(why);
            return Ok(Some(t));
        }
    };
    let path = Path::new(&rec.dir);
    match measure(path, true, meta.dev(), seen) {
        Ok(Measured::Size(bytes, inodes)) => {
            seen.extend(inodes);
            t.bytes = bytes;
        }
        Ok(Measured::Skip(why)) => {
            t.kept = Some(why.to_owned());
            return Ok(Some(t));
        }
        Ok(Measured::Gone) => return Ok(None),
        Err(e) => {
            t.error = Some(format!("{e:#}"));
            return Ok(Some(t));
        }
    }
    if dry_run {
        t.deleted = true;
        return Ok(Some(t));
    }
    match std::fs::remove_dir_all(path) {
        Ok(()) => t.deleted = true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => t.deleted = true,
        Err(e) => t.error = Some(format!("could not delete it: {e}")),
    }
    Ok(Some(t))
}

// ---- allocating a task's target directory ---------------------------------------------------

/// What a worker start does about the task's Rust target directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TargetUse {
    Dir(PathBuf),
    Off(String),
}

impl TargetUse {
    pub(crate) fn line(&self) -> String {
        match self {
            TargetUse::Dir(p) => format!("target dir {}", p.display()),
            TargetUse::Off(why) => format!("target dir off ({why})"),
        }
    }
}

/// `repo`'s directory name reduced to `[A-Za-z0-9._-]`, or `repo`.
fn repo_name(repo_path: &str) -> String {
    let base = Path::new(repo_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let clean: String = base
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect();
    if clean.is_empty() || clean.chars().all(|c| c == '.') {
        "repo".to_owned()
    } else {
        clean
    }
}

/// The target directory for a worker start of `task_id`: the recorded one (re-created at the
/// same path when it was reclaimed), or, at the task's first start of a build or debug task, a
/// new one under the configured root. Never fails a start: `Off` says why there is none.
pub(crate) fn target_for_start(
    conn: &Connection,
    cfg: &Build,
    task_id: i64,
    kind: &str,
    repo_path: &str,
) -> TargetUse {
    match target_for_start_inner(conn, cfg, task_id, kind, repo_path) {
        Ok(t) => t,
        Err(e) => TargetUse::Off(format!("{e:#}")),
    }
}

fn target_for_start_inner(
    conn: &Connection,
    cfg: &Build,
    task_id: i64,
    kind: &str,
    repo_path: &str,
) -> Result<TargetUse> {
    let ground = Ground::new(conn)?;
    if let Some(rec) = recorded(conn, task_id)? {
        return match verify(&rec, task_id, &ground.protected) {
            Ok(Verified::Dir(_)) => Ok(TargetUse::Dir(PathBuf::from(rec.dir))),
            Ok(Verified::Gone) => recreate(conn, &rec, task_id, &ground.protected),
            Err(why) => Ok(TargetUse::Off(format!(
                "the recorded target dir {} failed its check: {why}",
                rec.dir
            ))),
        };
    }
    if !matches!(kind, "build" | "debug") {
        return Ok(TargetUse::Off(format!("a {kind} task keeps ./target")));
    }
    let root = match cfg.target_root_state() {
        TargetRoot::On(r) => r,
        TargetRoot::Off(why) => return Ok(TargetUse::Off(why)),
    };
    let started: i64 = conn.query_row(
        "SELECT count(*) FROM attempt WHERE task_id = ?1",
        params![task_id],
        |r| r.get(0),
    )?;
    if started > 0 {
        return Ok(TargetUse::Off(
            "the task started before it had a target dir, so it keeps ./target".to_owned(),
        ));
    }
    let parent = root.join(repo_name(repo_path));
    ensure_parent(&parent)?;
    for _ in 0..3 {
        let leaf = format!("t-{task_id}-{}", crate::spec::random_hex(4)?);
        let dir = parent.join(&leaf);
        match std::fs::create_dir(&dir) {
            Ok(()) => return record_new(conn, &dir, &root, task_id, &ground.protected),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
        }
    }
    bail!("could not find an unused name under {}", parent.display())
}

/// Creates `<root>/<repo>` if it is missing; an existing one must be a real directory.
fn ensure_parent(parent: &Path) -> Result<()> {
    match std::fs::create_dir(parent) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", parent.display())),
    }
    let meta = std::fs::symlink_metadata(parent)?;
    if !meta.is_dir() || meta.uid() != euid() {
        bail!("{} is not a directory of this user", parent.display());
    }
    Ok(())
}

/// Records `dir`, just created, as the task's target directory, after checking it is clear of
/// every repo and worktree.
fn record_new(
    conn: &Connection,
    dir: &Path,
    root: &Path,
    task_id: i64,
    protected: &[PathBuf],
) -> Result<TargetUse> {
    let canon = std::fs::canonicalize(dir)?;
    if canon != dir {
        let _ = std::fs::remove_dir(dir);
        bail!("{} resolves to {}", dir.display(), canon.display());
    }
    if let Some(why) = conflicts(&canon, protected) {
        let _ = std::fs::remove_dir(dir);
        bail!("{}: {why}", dir.display());
    }
    let meta = std::fs::symlink_metadata(dir)?;
    conn.execute(
        "UPDATE task SET target_dir = ?2, target_root = ?3, target_dev = ?4, target_ino = ?5
         WHERE id = ?1",
        params![
            task_id,
            dir.to_string_lossy(),
            root.to_string_lossy(),
            meta.dev() as i64,
            meta.ino() as i64
        ],
    )?;
    Ok(TargetUse::Dir(dir.to_owned()))
}

/// Re-creates a reclaimed target directory at exactly its recorded path, when its recorded root
/// still passes the root checks.
fn recreate(
    conn: &Connection,
    rec: &Recorded,
    task_id: i64,
    protected: &[PathBuf],
) -> Result<TargetUse> {
    let path = shape(rec, task_id).map_err(anyhow::Error::msg)?;
    let root = match crate::config::check_root_path(Path::new(&rec.root)) {
        Ok(r) if r == Path::new(&rec.root) => r,
        Ok(r) => bail!(
            "the recorded root {} now resolves to {}",
            rec.root,
            r.display()
        ),
        Err(why) => bail!("the recorded root is unusable: {why}"),
    };
    let parent = path.parent().context("target dir has no parent")?;
    ensure_parent(parent)?;
    match std::fs::create_dir(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            bail!("{} appeared while it was being re-created", path.display());
        }
        Err(e) => return Err(e).with_context(|| format!("creating {}", path.display())),
    }
    record_new(conn, &path, &root, task_id, protected)
}

// ---- automatic reclaim ----------------------------------------------------------------------

/// The task's derived status and the key that names this parked state: status, last attempt and
/// the close event, so a task examined once is not examined again until one of them changes.
pub(crate) fn mark_key(conn: &Connection, task_id: i64) -> Result<(Status, String)> {
    let facts = status::load_facts(conn, task_id)?;
    let st = status::derive(&facts);
    let last: Option<i64> = conn.query_row(
        "SELECT max(id) FROM attempt WHERE task_id = ?1",
        params![task_id],
        |r| r.get(0),
    )?;
    let part = |n: Option<i64>| n.map_or_else(|| "-".to_owned(), |n| n.to_string());
    Ok((
        st,
        format!("{st}:{}:{}", part(last), part(facts.terminal_event_id)),
    ))
}

pub(crate) fn write_mark(conn: &Connection, task_id: i64, key: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO reclaim_mark(task_id, key) VALUES (?1, ?2)
         ON CONFLICT(task_id) DO UPDATE SET
             key = excluded.key, at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
        params![task_id, key],
    )?;
    Ok(())
}

fn read_mark(conn: &Connection, task_id: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT key FROM reclaim_mark WHERE task_id = ?1",
            params![task_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// Records the current parked state of `task_id` as handled; a failure is only a warning.
pub(crate) fn mark_handled(conn: &Connection, task_id: i64) {
    let res = mark_key(conn, task_id).and_then(|(_, key)| write_mark(conn, task_id, &key));
    if let Err(e) = res {
        errln!("sr: warning: could not record the reclaim state of T-{task_id}: {e:#}");
    }
}

/// Deletes the build output of every task that is parked or closed and has no live worker, once
/// per parked state. Needs fresh Orca state, so the caller runs it after a successful ingest.
/// Never fails the command: a problem is a warning.
pub(crate) fn auto(conn: &Connection) {
    if let Err(e) = auto_run(conn) {
        errln!("sr: warning: automatic build-output reclaim failed: {e:#}");
    }
}

struct Candidate {
    id: i64,
    worktree: Option<String>,
    repo: String,
    target_dir: Option<String>,
}

fn auto_run(conn: &Connection) -> Result<()> {
    let candidates: Vec<Candidate> = conn
        .prepare(
            "SELECT t.id, t.worktree, r.path, t.target_dir
             FROM task t JOIN workspace w ON w.id = t.workspace_id JOIN repo r ON r.id = w.repo_id
             WHERE t.worktree IS NOT NULL OR t.target_dir IS NOT NULL ORDER BY t.id",
        )?
        .query_map([], |r| {
            Ok(Candidate {
                id: r.get(0)?,
                worktree: r.get(1)?,
                repo: r.get(2)?,
                target_dir: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let on_disk = |p: &Option<String>| {
        p.as_deref()
            .is_some_and(|p| std::fs::symlink_metadata(p).is_ok())
    };
    let mut ground: Option<Ground> = None;
    let mut seen = Inodes::new();
    for c in candidates {
        if !on_disk(&c.worktree) && !on_disk(&c.target_dir) {
            continue;
        }
        let (st, key) = mark_key(conn, c.id)?;
        if !PARKED.contains(&st) || read_mark(conn, c.id)?.as_deref() == Some(&key) {
            continue;
        }
        if live_worker(conn, c.id)?.is_some() {
            continue;
        }
        if ground.is_none() {
            ground = Some(Ground::new(conn)?);
        }
        let ground = ground.as_mut().expect("set above");
        let (what, bytes, failure) = auto_one(conn, ground, &c, &mut seen);
        if let Err(e) = write_mark(conn, c.id, &key) {
            errln!(
                "sr: warning: could not record the reclaim state of T-{}: {e:#}",
                c.id
            );
        }
        let freed = size(bytes);
        if let Some(why) = failure {
            errln!(
                "sr: warning: reclaiming build output of T-{} failed: {why}",
                c.id
            );
            record_auto(conn, c.id, &format!("failed: {why}"));
        } else if !what.is_empty() {
            errln!(
                "sr: reclaimed {freed} of build output from T-{} ({st})",
                c.id
            );
            record_auto(
                conn,
                c.id,
                &format!("taken: deleted {} ({freed} freed)", what.join(", ")),
            );
        }
    }
    Ok(())
}

/// Reclaims one parked task; returns what went, the bytes, and a failure if one stopped it.
fn auto_one(
    conn: &Connection,
    ground: &mut Ground,
    c: &Candidate,
    seen: &mut Inodes,
) -> (Vec<String>, u64, Option<String>) {
    let (mut what, mut bytes, mut failures) = (Vec::new(), 0, Vec::new());
    if let Some(wt) = c
        .worktree
        .as_deref()
        .filter(|w| std::fs::symlink_metadata(w).is_ok())
        && ground.managed(&c.repo, wt).is_ok()
    {
        let r = build_output(Path::new(wt), false, seen);
        what.extend(r.deleted);
        bytes += r.bytes;
        failures.extend(r.error);
    }
    match target_output(conn, c.id, false, seen, ground) {
        Ok(Some(t)) => {
            if t.deleted {
                what.push(format!("target dir {}", t.path));
                bytes += t.bytes;
            }
            failures.extend(t.error.map(|e| format!("target dir {}: {e}", t.path)));
        }
        Ok(None) => {}
        Err(e) => failures.push(format!("{e:#}")),
    }
    (
        what,
        bytes,
        (!failures.is_empty()).then(|| failures.join("; ")),
    )
}

fn record_auto(conn: &Connection, task_id: i64, body: &str) {
    if let Err(e) = store::add_event(conn, task_id, None, "auto_build", "sr", Some(body), None) {
        errln!("sr: warning: could not record auto_build for T-{task_id}: {e:#}");
    }
}

fn reclaim(wt: &Path, dry_run: bool, seen: &mut Inodes, out: &mut Reclaim) -> Result<()> {
    let dev = worktree_dev(wt)?;
    let mut entries = Vec::new();
    for e in ignored(wt)? {
        let link = is_bazel_link(wt, &e)?;
        if link || is_junk_or_listed_dir(wt, &e)? {
            entries.push((e, link));
        }
    }
    let names: Vec<&str> = entries.iter().map(|(e, _)| e.as_str()).collect();
    let repos = nested_repos(wt, &names).map_err(anyhow::Error::msg)?;

    let mut todo = Vec::new();
    for (e, link) in &entries {
        if let Some(r) = repos.iter().find(|r| overlaps(e, r)) {
            out.skipped
                .push(format!("{e} (holds a nested git repo: {r})"));
        } else if let Some(why) = if *link { None } else { unsafe_path(wt, e)? } {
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
/// Convenience symlinks Bazel creates at the workspace root, besides `bazel-<workspace dir>`.
const BAZEL_LINKS: [&str; 3] = ["bazel-bin", "bazel-out", "bazel-testlogs"];

/// Whether `entry` is one of Bazel's root convenience symlinks: a bare name, a symlink on disk,
/// ignored and untracked. The link is only ever unlinked, never followed.
fn is_bazel_link(wt: &Path, entry: &str) -> Result<bool> {
    let workspace = wt
        .file_name()
        .and_then(|n| n.to_str())
        .map(|n| format!("bazel-{n}"));
    if entry.contains('/') || !(BAZEL_LINKS.contains(&entry) || workspace.as_deref() == Some(entry))
    {
        return Ok(false);
    }
    match std::fs::symlink_metadata(wt.join(entry)) {
        Ok(m) if m.file_type().is_symlink() => {}
        Ok(_) => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => bail!("could not read {entry}: {e}"),
    }
    let (ignored, _) = git::run_status(wt, &["check-ignore", "-q", "--", entry])?;
    Ok(ignored && git::run(wt, &["ls-files", "-z", "--", entry])?.is_empty())
}

/// Whether an ignored entry from `git status --ignored=matching` is build output: a junk file,
/// a root Bazel symlink, or anything under an allowlisted directory that an ignore rule matches
/// itself and that holds no tracked file. A directory whose files merely match a rule like
/// `*.local` is not one.
pub(crate) fn is_build_output(wt: &Path, entry: &str) -> Result<bool> {
    Ok(is_bazel_link(wt, entry)? || is_junk_or_listed_dir(wt, entry)?)
}

fn is_junk_or_listed_dir(wt: &Path, entry: &str) -> Result<bool> {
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

    fn rec(dir: &str, root: &str) -> Recorded {
        Recorded {
            dir: dir.to_owned(),
            root: root.to_owned(),
            dev: 1,
            ino: 2,
        }
    }

    #[test]
    fn a_recorded_path_must_have_the_shape_sr_creates() {
        let ok = rec("/c/sr-target/repo/t-7-0a1b2c3d", "/c/sr-target");
        assert_eq!(shape(&ok, 7).unwrap(), PathBuf::from(&ok.dir));
        for (dir, root, id) in [
            ("/c/sr-target/repo/t-7-0a1b2c3d", "/c/sr-target", 8),
            ("/c/sr-target/repo/t-7-0A1B2C3D", "/c/sr-target", 7),
            ("/c/sr-target/repo/t-7-0a1b2c3", "/c/sr-target", 7),
            ("/c/sr-target/repo/t-7-0a1b2c3d/", "/c/other", 7),
            ("/c/sr-target/t-7-0a1b2c3d", "/c/sr-target", 7),
            ("/c/sr-target/a/repo/t-7-0a1b2c3d", "/c/sr-target", 7),
            (
                "/c/sr-target/../x/repo/t-7-0a1b2c3d",
                "/c/sr-target/../x",
                7,
            ),
            ("/c/sr-target/./repo/t-7-0a1b2c3d", "/c/sr-target", 7),
            ("c/repo/t-7-0a1b2c3d", "c", 7),
            ("/repo/t-7-0a1b2c3d", "/", 7),
        ] {
            let r = rec(dir, root);
            assert!(shape(&r, id).is_err(), "{dir} under {root} for T-{id}");
        }
    }

    #[test]
    fn repo_names_are_reduced_to_safe_characters() {
        assert_eq!(repo_name("/home/u/lwcode/tools/overseer"), "overseer");
        assert_eq!(repo_name("/x/my repo!/"), "myrepo");
        assert_eq!(repo_name("/x/.."), "repo");
        assert_eq!(repo_name("/"), "repo");
        assert_eq!(repo_name("/x/\u{e9}t\u{e9}"), "t");
    }

    #[test]
    fn a_target_dir_may_not_overlap_a_repo_or_worktree() {
        let protected = vec![
            PathBuf::from("/r/repo"),
            PathBuf::from("/r/repo/.claude/wt/t-1"),
        ];
        assert!(conflicts(Path::new("/r/repo"), &protected).is_some());
        assert!(conflicts(Path::new("/r/repo/sub/t-1-aaaaaaaa"), &protected).is_some());
        assert!(conflicts(Path::new("/r"), &protected).is_some());
        assert!(conflicts(Path::new("/r/repo-two/x"), &protected).is_none());
        assert!(conflicts(Path::new("/c/sr-target/repo/t-1-aaaaaaaa"), &protected).is_none());
    }

    fn memory_task(kind: &str) -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/work/my repo', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/work/my repo', 1, '/work/my repo');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind, branch) VALUES (1, 't', ?1, 'sr/t-1')",
            params![kind],
        )
        .unwrap();
        conn
    }

    fn build_cfg(root: &Path) -> Build {
        Build {
            target_root: root.to_string_lossy().into_owned(),
            ..Build::default()
        }
    }

    #[test]
    fn a_start_allocates_once_reuses_and_re_creates_the_same_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let conn = memory_task("build");
        let cfg = build_cfg(&root);

        let TargetUse::Dir(dir) = target_for_start(&conn, &cfg, 1, "build", "/work/my repo") else {
            panic!("a first start allocates");
        };
        assert_eq!(dir.parent().unwrap(), root.join("myrepo"));
        assert!(leaf_ok(dir.file_name().unwrap().to_str().unwrap(), 1));
        assert_eq!(
            recorded(&conn, 1).unwrap().unwrap().dir,
            dir.to_string_lossy()
        );

        // A later start, even after attempts exist, reuses it.
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'd1')",
            [],
        )
        .unwrap();
        let again = target_for_start(&conn, &cfg, 1, "build", "/work/my repo");
        assert_eq!(again, TargetUse::Dir(dir.clone()));

        // Reclaimed: the next start re-creates exactly that path and records the new inode.
        std::fs::write(dir.join("f"), "x").unwrap();
        let ground = Ground::new(&conn).unwrap();
        let t = target_output(&conn, 1, false, &mut Inodes::new(), &ground)
            .unwrap()
            .unwrap();
        assert!(t.deleted && !dir.exists(), "{t:?}");
        let back = target_for_start(&conn, &cfg, 1, "build", "/work/my repo");
        assert_eq!(back, TargetUse::Dir(dir.clone()));
        assert!(dir.is_dir());
        let t = target_output(&conn, 1, true, &mut Inodes::new(), &ground)
            .unwrap()
            .unwrap();
        assert!(
            t.deleted && t.kept.is_none() && dir.exists(),
            "a dry run measures only"
        );

        // A different directory at the path is not the one sr created.
        std::fs::rename(&dir, root.join("moved")).unwrap();
        std::fs::create_dir(&dir).unwrap();
        let TargetUse::Off(why) = target_for_start(&conn, &cfg, 1, "build", "/work/my repo") else {
            panic!("a swapped directory is refused");
        };
        assert!(why.contains("device or inode differ"), "{why}");
        let t = target_output(&conn, 1, false, &mut Inodes::new(), &ground)
            .unwrap()
            .unwrap();
        assert!(!t.deleted && t.kept.is_some() && dir.exists(), "{t:?}");
    }

    #[test]
    fn only_a_first_start_of_a_build_or_debug_task_allocates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let cfg = build_cfg(&root);

        let misc = memory_task("misc");
        assert!(matches!(
            target_for_start(&misc, &cfg, 1, "misc", "/work/my repo"),
            TargetUse::Off(_)
        ));

        let started = memory_task("build");
        started
            .execute(
                "INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'd1')",
                [],
            )
            .unwrap();
        let TargetUse::Off(why) = target_for_start(&started, &cfg, 1, "build", "/work/my repo")
        else {
            panic!("a started task gets none");
        };
        assert!(why.contains("started before"), "{why}");

        let off = memory_task("debug");
        let none = Build::default();
        assert!(matches!(
            target_for_start(&off, &none, 1, "debug", "/work/my repo"),
            TargetUse::Off(_)
        ));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        assert!(matches!(
            target_for_start(&off, &cfg, 1, "debug", "/work/my repo"),
            TargetUse::Dir(_)
        ));
    }

    #[test]
    fn a_recorded_dir_under_a_repo_is_never_deleted() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let conn = crate::db::open_memory().unwrap();
        // A repo checked out inside the root: a recorded dir that is the repo, or holds it.
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join("t-1-aaaaaaaa")).unwrap();
        let leaf = repo.join("t-1-aaaaaaaa");
        conn.execute_batch(&format!(
            "INSERT INTO repo(path, default_base) VALUES ('{0}', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::{0}', 1, '{0}');
             INSERT INTO task(workspace_id, title, kind, branch) VALUES (1, 't', 'build', 'b');",
            leaf.display()
        ))
        .unwrap();
        use std::os::unix::fs::MetadataExt as _;
        let m = std::fs::symlink_metadata(&leaf).unwrap();
        conn.execute(
            "UPDATE task SET target_dir = ?1, target_root = ?2, target_dev = ?3, target_ino = ?4",
            params![
                leaf.to_string_lossy(),
                root.to_string_lossy(),
                m.dev() as i64,
                m.ino() as i64
            ],
        )
        .unwrap();
        let ground = Ground::new(&conn).unwrap();
        let t = target_output(&conn, 1, false, &mut Inodes::new(), &ground)
            .unwrap()
            .unwrap();
        assert!(
            !t.deleted && t.kept.as_deref().unwrap().contains("overlaps"),
            "{t:?}"
        );
        assert!(leaf.is_dir());
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
    }

    /// A repo in `<tmp>/ws` that ignores `/bazel-*`, and a separate directory for the output base.
    fn bazel_workspace() -> (tempfile::TempDir, PathBuf, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let wt = std::fs::canonicalize(tmp.path()).unwrap().join("ws");
        std::fs::create_dir(&wt).unwrap();
        git_in(&wt, &["init", "-q", "-b", "main"]);
        git_in(&wt, &["config", "core.excludesFile", "/dev/null"]);
        std::fs::write(wt.join(".gitignore"), "/bazel-*\n").unwrap();
        git_in(&wt, &["add", ".gitignore"]);
        git_in(&wt, &["commit", "-q", "-m", "one"]);
        (tmp, wt, tempfile::tempdir().unwrap())
    }

    #[test]
    fn bazel_links_at_the_root_are_build_output() {
        let (_tmp, wt, ob) = bazel_workspace();
        let link = |name: &str, to: &Path| std::os::unix::fs::symlink(to, wt.join(name)).unwrap();
        std::fs::write(ob.path().join("file"), "x").unwrap();
        link("bazel-bin", ob.path());
        link("bazel-out", &ob.path().join("file"));
        link("bazel-testlogs", &ob.path().join("missing"));
        link("bazel-ws", &wt.join("inside"));
        std::fs::create_dir(wt.join("inside")).unwrap();
        for p in ["bazel-bin", "bazel-out", "bazel-testlogs", "bazel-ws"] {
            assert!(is_build_output(&wt, p).unwrap(), "{p}");
        }

        link("bazel-other", ob.path());
        link("bazel-notws", ob.path());
        std::fs::create_dir(wt.join("sub")).unwrap();
        link("sub/bazel-bin", ob.path());
        for p in ["bazel-other", "bazel-notws", "sub/bazel-bin", "bazel-bin/"] {
            assert!(!is_build_output(&wt, p).unwrap(), "{p}");
        }

        let (_tmp2, real, _ob2) = bazel_workspace();
        std::fs::create_dir(real.join("bazel-bin")).unwrap();
        std::fs::write(real.join("bazel-out"), "x").unwrap();
        for p in ["bazel-bin/", "bazel-bin", "bazel-out"] {
            assert!(!is_build_output(&real, p).unwrap(), "{p}");
        }

        let (_tmp3, tracked, ob3) = bazel_workspace();
        std::os::unix::fs::symlink(ob3.path(), tracked.join("bazel-testlogs")).unwrap();
        assert!(is_build_output(&tracked, "bazel-testlogs").unwrap());
        git_in(&tracked, &["add", "-f", "bazel-testlogs"]);
        git_in(&tracked, &["commit", "-q", "-m", "two"]);
        assert!(!is_build_output(&tracked, "bazel-testlogs").unwrap());
    }

    #[test]
    fn a_bazel_link_that_is_not_ignored_is_not_build_output() {
        let (_tmp, wt, ob) = bazel_workspace();
        std::fs::write(wt.join(".gitignore"), "").unwrap();
        std::os::unix::fs::symlink(ob.path(), wt.join("bazel-bin")).unwrap();
        assert!(!is_build_output(&wt, "bazel-bin").unwrap());
    }

    #[test]
    fn reclaim_unlinks_bazel_links_and_leaves_their_targets() {
        let (_tmp, wt, ob) = bazel_workspace();
        let payload = ob.path().join("bin/payload");
        std::fs::create_dir(ob.path().join("bin")).unwrap();
        std::fs::write(&payload, vec![9u8; 1 << 20]).unwrap();
        let names = ["bazel-bin", "bazel-out", "bazel-testlogs", "bazel-ws"];
        for (name, to) in names.iter().zip([
            ob.path().join("bin"),
            ob.path().to_path_buf(),
            ob.path().join("missing"),
            ob.path().to_path_buf(),
        ]) {
            std::os::unix::fs::symlink(to, wt.join(name)).unwrap();
        }
        let sorted = |mut v: Vec<String>| {
            v.sort();
            v
        };

        let dry = build_output(&wt, true, &mut Inodes::new());
        assert_eq!(dry.error, None);
        assert_eq!(sorted(dry.deleted), names);
        for n in names {
            assert!(std::fs::symlink_metadata(wt.join(n)).is_ok(), "{n}");
        }

        let out = build_output(&wt, false, &mut Inodes::new());
        assert_eq!(out.error, None);
        assert_eq!(sorted(out.deleted), names);
        assert!(out.skipped.is_empty(), "{:?}", out.skipped);
        for n in names {
            let err = std::fs::symlink_metadata(wt.join(n)).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{n}");
        }
        assert_eq!(std::fs::read(&payload).unwrap(), vec![9u8; 1 << 20]);
        assert!(out.bytes < 1 << 20, "{}", out.bytes);
    }

    #[test]
    fn a_real_bazel_bin_directory_is_kept() {
        let (_tmp, wt, _ob) = bazel_workspace();
        std::fs::create_dir(wt.join("bazel-bin")).unwrap();
        std::fs::write(wt.join("bazel-bin/f"), "x").unwrap();
        let out = build_output(&wt, false, &mut Inodes::new());
        assert_eq!(out.error, None);
        assert!(!out.deleted.iter().any(|d| d.starts_with("bazel-bin")));
        assert!(wt.join("bazel-bin/f").is_file());
    }
}
