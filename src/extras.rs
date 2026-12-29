//! Extra worktrees a task's workers make (D-61): the rows that record them, and how cleanup
//! settles each one when the task closes.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::Value;

use crate::cleanup::{self, Hold, Outcome};
use crate::design::escape_inline;
use crate::orca::Orca;
use crate::procs::{Probe, Scan};
use crate::{git, reclaim};

/// One recorded worktree. `path`, `branch` and `reason` are worker text: escape them to print.
#[derive(Debug, Clone, Serialize)]
pub struct Row {
    pub id: i64,
    pub task_id: i64,
    pub attempt_id: Option<i64>,
    pub repo_id: i64,
    pub path: String,
    pub admin_id: String,
    pub stamp: String,
    pub branch: Option<String>,
    pub branch_created: bool,
    pub head: Option<String>,
    pub recorded_at: String,
    pub state: String,
    pub reason: Option<String>,
    pub branch_state: String,
    pub settled_at: Option<String>,
}

const COLS: &str = "id, task_id, attempt_id, repo_id, path, admin_id, stamp, branch, \
                    branch_created, head, recorded_at, state, reason, branch_state, settled_at";

fn row_of(r: &rusqlite::Row<'_>) -> rusqlite::Result<Row> {
    Ok(Row {
        id: r.get(0)?,
        task_id: r.get(1)?,
        attempt_id: r.get(2)?,
        repo_id: r.get(3)?,
        path: r.get(4)?,
        admin_id: r.get(5)?,
        stamp: r.get(6)?,
        branch: r.get(7)?,
        branch_created: r.get(8)?,
        head: r.get(9)?,
        recorded_at: r.get(10)?,
        state: r.get(11)?,
        reason: r.get(12)?,
        branch_state: r.get(13)?,
        settled_at: r.get(14)?,
    })
}

/// Every extra worktree recorded for the task, oldest first.
pub fn rows(conn: &Connection, task_id: i64) -> Result<Vec<Row>> {
    let rows = conn
        .prepare(&format!(
            "SELECT {COLS} FROM task_extra_worktree WHERE task_id = ?1 ORDER BY id"
        ))?
        .query_map(params![task_id], row_of)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// One line per row for `sr task show`: path, branch, state, reason, and the branch's fate. Every
/// worker-chosen part is escaped onto one line.
pub fn show_lines(rows: &[Row]) -> Vec<String> {
    rows.iter()
        .map(|r| {
            let mut line = format!("{} [{}]", escape_inline(&r.path), r.state);
            match &r.branch {
                Some(b) => line.push_str(&format!(
                    " branch {}{}",
                    escape_inline(b.strip_prefix("refs/heads/").unwrap_or(b)),
                    if r.branch_created {
                        format!(" (made for it: {})", r.branch_state)
                    } else {
                        " (existed before)".to_owned()
                    }
                )),
                None => line.push_str(" detached"),
            }
            if let Some(why) = r.reason.as_deref().filter(|w| !w.is_empty()) {
                line.push_str(&format!(": {}", escape_inline(why)));
            }
            line
        })
        .collect()
}

impl Row {
    /// Whether cleanup still has something to do for the row.
    fn open(&self) -> bool {
        matches!(self.state.as_str(), "recorded" | "kept")
            || matches!(self.branch_state.as_str(), "pending" | "kept")
    }
}

/// Whether the task has an extra worktree, or a branch made for one, cleanup has not settled.
pub fn has_open(conn: &Connection, task_id: i64) -> Result<bool> {
    Ok(rows(conn, task_id)?.iter().any(Row::open))
}

/// A worktree to record.
pub struct New<'a> {
    pub task_id: i64,
    pub attempt_id: i64,
    pub repo_id: i64,
    pub path: &'a str,
    pub admin_id: &'a str,
    pub stamp: &'a str,
    pub branch: Option<&'a str>,
    pub branch_created: bool,
    pub head: Option<&'a str>,
}

/// Records a worktree; `false` when the same registration was already recorded.
pub fn insert(conn: &Connection, n: &New) -> Result<bool> {
    let changed = conn.execute(
        "INSERT OR IGNORE INTO task_extra_worktree
            (task_id, attempt_id, repo_id, path, admin_id, stamp, branch, branch_created, head,
             branch_state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            n.task_id,
            n.attempt_id,
            n.repo_id,
            n.path,
            n.admin_id,
            n.stamp,
            n.branch,
            n.branch_created,
            n.head,
            if n.branch.is_some() && n.branch_created {
                "pending"
            } else {
                "none"
            },
        ],
    )?;
    Ok(changed > 0)
}

// ---- who owns a path ------------------------------------------------------------------------

/// What Orca says about its worktrees: their paths, or why the list cannot be trusted.
pub type OrcaPaths = Result<Vec<PathBuf>, String>;

/// The paths in `orca worktree list --json`'s result. A truncated list, or one that left out a
/// host, is no list: a worktree missing from it may still be Orca's.
pub fn orca_paths(result: &Value) -> OrcaPaths {
    let list = result
        .get("worktrees")
        .and_then(Value::as_array)
        .ok_or_else(|| "Orca's worktree list has no worktrees".to_owned())?;
    if result.get("truncated").and_then(Value::as_bool) == Some(true) {
        return Err("Orca's worktree list is truncated".to_owned());
    }
    let omitted = result
        .pointer("/hostScope/omittedHostIds")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    if omitted {
        return Err("Orca's worktree list left out some hosts".to_owned());
    }
    Ok(list
        .iter()
        .filter_map(|w| w.get("path").and_then(Value::as_str))
        .map(canonical)
        .collect())
}

/// `orca worktree list --json`: the paths, and Orca's runtime id when it gave one.
pub fn read_orca(orca: &Orca, deadline: Option<Instant>) -> (OrcaPaths, Option<String>) {
    match orca.json_with_runtime_by(["worktree", "list", "--json"], deadline) {
        Ok((v, runtime)) => (orca_paths(&v), runtime),
        Err(e) => (
            Err(format!("cannot read Orca's worktrees ({e:#})")),
            crate::orca::failure_runtime_id(&e).map(str::to_owned),
        ),
    }
}

fn canonical(p: impl AsRef<Path>) -> PathBuf {
    std::fs::canonicalize(p.as_ref()).unwrap_or_else(|_| p.as_ref().to_owned())
}

/// Whose a worktree is, when it is not the task's.
#[derive(Debug, PartialEq, Eq)]
pub enum Owned {
    Theirs(String),
    /// Orca's list could not be read, so ownership is unknown.
    Unknown(String),
}

impl Owned {
    pub fn why(&self) -> &str {
        match self {
            Owned::Theirs(w) | Owned::Unknown(w) => w,
        }
    }
}

/// The paths a task's extra worktree must never be: someone else's.
pub struct Owners {
    main: Vec<PathBuf>,
    tasks: Vec<(PathBuf, String)>,
    features: Vec<PathBuf>,
    off_limits: HashSet<PathBuf>,
    claude_dir: PathBuf,
    orca: OrcaPaths,
    orca_root: Option<PathBuf>,
}

impl Owners {
    /// `repo` is the task's repo path; `home` where Orca's default workspace root lives.
    pub fn load(
        conn: &Connection,
        repo: &str,
        orca: OrcaPaths,
        home: Option<&Path>,
    ) -> Result<Owners> {
        let mut main = vec![canonical(repo)];
        if let Ok(root) = git::repo_root(Path::new(repo)) {
            main.push(canonical(root));
        }
        let tasks = conn
            .prepare("SELECT id, worktree FROM task WHERE worktree IS NOT NULL")?
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(|(id, w)| (canonical(w), format!("T-{id}")))
            .collect();
        let features = conn
            .prepare("SELECT worktree FROM feature_chat WHERE worktree IS NOT NULL")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .map(canonical)
            .collect();
        let claude_dir = main[main.len() - 1].join(".claude/worktrees");
        Ok(Owners {
            main,
            tasks,
            features,
            off_limits: reclaim::off_limits(conn)?,
            claude_dir,
            orca,
            orca_root: home.map(|h| canonical(h.join("orca/workspaces"))),
        })
    }

    /// Why the worktree at `path` is not the task's to remove, or why that cannot be ruled out.
    pub fn owner(&self, path: &str) -> Option<Owned> {
        let canon = canonical(path);
        let is = |p: &PathBuf| *p == canon || p.as_path() == Path::new(path);
        let theirs = |why: &str| Some(Owned::Theirs(why.to_owned()));
        if self.main.iter().any(is) {
            return theirs("belongs to the repo's main checkout");
        }
        if let Some((_, t)) = self.tasks.iter().find(|(p, _)| is(p)) {
            return theirs(&format!("belongs to {t}"));
        }
        if self.features.iter().any(is) {
            return theirs("belongs to a feature chat");
        }
        if self.off_limits.iter().any(is) {
            return theirs("belongs to a repo or workspace checkout");
        }
        if canon.starts_with(&self.claude_dir) || Path::new(path).starts_with(&self.claude_dir) {
            return theirs("is under .claude/worktrees, where chats and tasks keep theirs");
        }
        if let Some(root) = &self.orca_root
            && (canon.starts_with(root) || Path::new(path).starts_with(root))
        {
            return theirs("is in Orca's workspace root");
        }
        match &self.orca {
            Ok(paths) if paths.iter().any(is) => theirs("belongs to Orca"),
            Ok(_) => None,
            Err(why) => Some(Owned::Unknown(format!("{why}, so it may belong to Orca"))),
        }
    }

    /// The repo and workspace checkouts, for [`reclaim::managed`].
    fn off_limits(&self) -> &HashSet<PathBuf> {
        &self.off_limits
    }
}

// ---- settling at close ------------------------------------------------------------------------

/// What one cleanup run reads: the repo, who owns what, and what runs where.
pub(crate) struct Settle<'a> {
    pub conn: &'a Connection,
    pub task_id: i64,
    pub repo: &'a Path,
    pub owners: &'a Owners,
    pub scan: &'a Scan,
    pub runtime: Option<&'a str>,
    pub durable: &'a Result<Vec<crate::config::Durable>, String>,
}

/// One printed result: `path: state: reason`, already escaped.
pub(crate) struct Line {
    pub outcome: Outcome,
    pub detail: String,
}

enum Live<'l> {
    Found(&'l git::Worktree),
    /// No registration under the recorded id, and no admin directory either.
    Removed,
    /// An admin directory with the recorded id exists but is not the one recorded.
    Changed(String),
}

fn resolve<'l>(list: &'l [git::Worktree], common: &Path, row: &Row) -> Live<'l> {
    let by_id = list
        .iter()
        .find(|w| w.admin.as_deref() == Some(row.admin_id.as_str()));
    let admin_dir = common.join("worktrees").join(&row.admin_id);
    match by_id {
        Some(w) => match git::creation_stamp(common, &row.admin_id) {
            Some(s) if s.line == row.stamp => Live::Found(w),
            Some(_) => {
                Live::Changed("git reused its registration name for another worktree".into())
            }
            None => Live::Changed(
                "its registration has no creation entry in the reflog any more".into(),
            ),
        },
        None if admin_dir.exists() => {
            Live::Changed("its registration cannot be matched to a path".into())
        }
        None => Live::Removed,
    }
}

fn set(
    conn: &Connection,
    row: &Row,
    state: &str,
    reason: &str,
    branch_state: &str,
    path: &str,
) -> Result<()> {
    let settled = matches!(state, "removed" | "gone");
    conn.execute(
        "UPDATE task_extra_worktree
         SET state = ?2, reason = ?3, branch_state = ?4, path = ?5,
             settled_at = CASE WHEN ?6 THEN COALESCE(settled_at, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
                               ELSE settled_at END
         WHERE id = ?1",
        params![row.id, state, reason, branch_state, path, settled],
    )?;
    Ok(())
}

/// Settles every open extra worktree of the task: removes the ones that hold nothing, keeps and
/// explains the rest. Never forces, and never prunes repo-wide.
pub(crate) fn settle(s: &Settle) -> Result<Vec<Line>> {
    let mut lines = Vec::new();
    for row in rows(s.conn, s.task_id)?.into_iter().filter(Row::open) {
        let line = match settle_one(s, &row) {
            Ok(l) => l,
            Err(e) => (
                Outcome::Failed,
                row.state.clone(),
                format!("{e:#}"),
                row.path.clone(),
            ),
        };
        let (outcome, state, reason, path) = line;
        lines.push(Line {
            outcome,
            detail: format!(
                "{}: {state}: {}",
                escape_inline(&path),
                escape_inline(&reason)
            ),
        });
    }
    Ok(lines)
}

type Settled = (Outcome, String, String, String);

fn settle_one(s: &Settle, row: &Row) -> Result<Settled> {
    let list = git::worktree_list(s.repo)?;
    let common = git::git_common_dir(s.repo)?;
    let mut path = row.path.clone();
    let mut outcome = Outcome::Skipped;
    let (state, mut reason): (&str, String);
    if matches!(row.state.as_str(), "recorded" | "kept") {
        match resolve(&list, &common, row) {
            Live::Removed => {
                (state, reason) = ("removed", "already removed".to_owned());
                outcome = Outcome::Taken;
            }
            Live::Changed(why) => {
                let reused = replaced_by_a_row(s.conn, row, &list, &common)?;
                if reused {
                    (state, reason) = ("removed", "already removed".to_owned());
                    outcome = Outcome::Taken;
                } else {
                    (state, reason) = ("kept", why);
                }
            }
            Live::Found(w) => {
                path = w.path.clone();
                let (o, st, why) = remove_live(s, w)?;
                (outcome, state, reason) = (o, st, why);
            }
        }
    } else {
        // Only its branch was left to settle.
        (state, reason) = if row.state == "gone" {
            ("gone", "its registration was dropped".to_owned())
        } else {
            ("removed", "its worktree is removed".to_owned())
        };
        outcome = Outcome::Taken;
    }
    let mut branch_state = row.branch_state.clone();
    if matches!(state, "removed" | "gone") && matches!(branch_state.as_str(), "pending" | "kept") {
        let (bs, note) = settle_branch(s, row)?;
        branch_state = bs.to_owned();
        if let Some(n) = note {
            reason = format!("{reason}; {n}");
        }
    }
    set(s.conn, row, state, &reason, &branch_state, &path)?;
    Ok((outcome, state.to_owned(), reason, path))
}

/// Whether another row of the repo holds the registration now living under this row's id.
fn replaced_by_a_row(
    conn: &Connection,
    row: &Row,
    list: &[git::Worktree],
    common: &Path,
) -> Result<bool> {
    if !list
        .iter()
        .any(|w| w.admin.as_deref() == Some(row.admin_id.as_str()))
    {
        return Ok(false);
    }
    let Some(now) = git::creation_stamp(common, &row.admin_id) else {
        return Ok(false);
    };
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM task_extra_worktree
         WHERE repo_id = ?1 AND admin_id = ?2 AND stamp = ?3 AND id != ?4",
        params![row.repo_id, row.admin_id, now.line, row.id],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Removes the registered worktree `w` of `row` when nothing is lost; otherwise says why not.
fn remove_live(s: &Settle, w: &git::Worktree) -> Result<(Outcome, &'static str, String)> {
    let kept = |why: String| Ok((Outcome::Skipped, "kept", why));
    match s.owners.owner(&w.path) {
        Some(Owned::Theirs(why)) => return kept(why),
        Some(Owned::Unknown(why)) => return Ok((Outcome::Failed, "kept", why)),
        None => {}
    }
    if let Some(reason) = &w.locked {
        let note = if reason.is_empty() {
            String::new()
        } else {
            format!(" ({reason})")
        };
        return kept(format!(
            "locked{note}; unlock it with `git worktree unlock {}` to remove it",
            w.path
        ));
    }
    let dir = Path::new(&w.path);
    if w.prunable.is_some() || !dir.exists() {
        // The registration's HEAD may be the last thing keeping commits reachable.
        if let Some(head) = w.head.as_deref().filter(|h| !h.bytes().all(|b| b == b'0')) {
            let own = w
                .branch
                .as_deref()
                .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b));
            let unique = git::commits_on_no_other_ref(s.repo, head, own)?;
            if unique > 0 {
                return kept(format!(
                    "its directory is gone but it had {unique} commit(s) that no other branch has; \
                     save them with `git branch <name> {head}` and rerun"
                ));
            }
        }
        git::run(s.repo, &["worktree", "remove", "--", &w.path])
            .context("git worktree remove (without --force)")?;
        return Ok((
            Outcome::Taken,
            "gone",
            "its directory was already gone; dropped its registration".to_owned(),
        ));
    }
    if let Err(why) = reclaim::managed(
        &w.path,
        &reclaim::worktrees_of(&s.repo.to_string_lossy()),
        s.owners.off_limits(),
    ) {
        return kept(format!("not a worktree sr can remove ({why})"));
    }
    match s.scan.probe(None, Some(dir), s.runtime) {
        Probe::NoneFound { .. } => {}
        Probe::Found(found) => {
            let names: Vec<String> = found.iter().map(crate::procs::Match::describe).collect();
            return kept(format!(
                "processes are still running in it ({})",
                names.join("; ")
            ));
        }
        Probe::Inconclusive(why) => {
            return kept(format!("cannot tell whether it is in use: {why}"));
        }
    }
    match cleanup::tree_checks(dir, s.durable)? {
        Ok(()) => {}
        Err(h) => return Ok((h.outcome(), "kept", h.why().to_owned())),
    }
    let head = cleanup::raw_commit(dir, "HEAD")?;
    let own = w
        .branch
        .as_deref()
        .map(|b| b.strip_prefix("refs/heads/").unwrap_or(b));
    let unique = git::commits_on_no_other_ref(s.repo, &head, own)?;
    if unique > 0 {
        return kept(format!(
            "it has {unique} commit(s) that no other branch has"
        ));
    }
    git::run(s.repo, &["worktree", "remove", "--", &w.path])
        .context("git worktree remove (without --force)")?;
    Ok((
        Outcome::Taken,
        "removed",
        "it held no unsaved work".to_owned(),
    ))
}

/// Deletes the branch made for a removed worktree when it holds nothing no other ref has.
/// Returns the new branch state and a note for the line.
fn settle_branch(s: &Settle, row: &Row) -> Result<(&'static str, Option<String>)> {
    let Some(full) = row.branch.as_deref().filter(|_| row.branch_created) else {
        return Ok(("none", None));
    };
    let short = full.strip_prefix("refs/heads/").unwrap_or(full);
    let kept = |why: &str| Ok(("kept", Some(format!("branch {short} kept: {why}"))));
    if cleanup::branch_tip(s.repo, full)?.is_none() {
        return Ok(("deleted", Some(format!("branch {short} no longer exists"))));
    }
    if cleanup::shared_branches(s.conn, s.task_id)?
        .iter()
        .any(|b| b == short)
    {
        return kept("another task or the repo uses it");
    }
    if git::worktree_list(s.repo)?
        .iter()
        .any(|w| w.branch.as_deref() == Some(full))
    {
        return kept("a worktree has it checked out");
    }
    if let Some(h) = cleanup::branch_in_progress(s.repo, full)? {
        return kept(h.why());
    }
    let tip = cleanup::raw_commit(s.repo, full)?;
    let unique = git::commits_on_no_other_ref(s.repo, &tip, Some(short))?;
    if unique > 0 {
        return kept(&format!(
            "it has {unique} commit(s) that no other branch has"
        ));
    }
    match cleanup::delete_if_at(s.repo, short, &tip)? {
        Ok(_) => Ok(("deleted", Some(format!("deleted branch {short}")))),
        Err(Hold::Keep(why) | Hold::Error(why) | Hold::Uncheckable(why, _)) => kept(&why),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn extra_worktree_orca_paths_need_a_complete_list() {
        let ok = json!({"worktrees": [{"path": "/a"}, {"path": "/b"}, {"id": "no path"}],
                        "truncated": false, "hostScope": {"omittedHostIds": []}});
        assert_eq!(
            orca_paths(&ok).unwrap(),
            [PathBuf::from("/a"), PathBuf::from("/b")]
        );
        let truncated = json!({"worktrees": [], "truncated": true});
        assert!(orca_paths(&truncated).unwrap_err().contains("truncated"));
        let partial = json!({"worktrees": [], "hostScope": {"omittedHostIds": ["h2"]}});
        assert!(orca_paths(&partial).unwrap_err().contains("hosts"));
        assert!(orca_paths(&json!({})).is_err());
    }
}
