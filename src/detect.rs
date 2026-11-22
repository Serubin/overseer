//! Automatic done detection (D-13): closes `review` tasks whose branch meets the repo's rule.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::cleanup::{self, Scratch, raw_commit};
use crate::done::{self, DoneWhen, Gate, Verdict};
use crate::orca::Orca;
use crate::status::{self, Status};
use crate::store;

pub struct Limits {
    /// Tasks probed per command.
    pub max: usize,
    /// Network and Orca time per command, shared by every probe and automatic cleanup.
    pub budget: Duration,
    pub ttl_checked: Duration,
    pub ttl_unknown: Duration,
}

impl Limits {
    /// Defaults, overridden by `SR_DETECT_MAX`, `SR_DETECT_BUDGET_MS` and `SR_DETECT_TTL_SECS`.
    pub fn from_env() -> Self {
        let num = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
        let ttl = num("SR_DETECT_TTL_SECS");
        Limits {
            max: num("SR_DETECT_MAX").map_or(2, |n| n as usize),
            budget: Duration::from_millis(num("SR_DETECT_BUDGET_MS").unwrap_or(4000)),
            ttl_checked: Duration::from_secs(ttl.unwrap_or(120)),
            ttl_unknown: Duration::from_secs(ttl.unwrap_or(300)),
        }
    }
}

/// Checks the workspace's candidate tasks and closes those that meet the rule. Never fails:
/// errors are printed as warnings, and each probe's result is recorded on its task.
pub fn run(conn: &mut Connection, orca: &Orca, ws_id: i64, exclude: Option<i64>) {
    if let Err(e) = try_run(conn, orca, ws_id, exclude, &Limits::from_env()) {
        eprintln!("sr: warning: automatic done detection failed: {e:#}");
    }
}

struct Repo {
    path: String,
    trunk: String,
    has_remote: bool,
    done_when: Option<String>,
}

struct Candidate {
    id: i64,
    branch: String,
    tip: String,
    last: Option<(String, String)>,
}

fn try_run(
    conn: &mut Connection,
    orca: &Orca,
    ws_id: i64,
    exclude: Option<i64>,
    limits: &Limits,
) -> Result<()> {
    if limits.max == 0 {
        return Ok(());
    }
    let repo = conn.query_row(
        "SELECT r.path, r.default_base, r.remote IS NOT NULL, r.done_when
         FROM workspace w JOIN repo r ON r.id = w.repo_id WHERE w.id = ?1",
        params![ws_id],
        |r| {
            Ok(Repo {
                path: r.get(0)?,
                trunk: r.get(1)?,
                has_remote: r.get(2)?,
                done_when: r.get(3)?,
            })
        },
    )?;
    let Some(dw) = repo.done_when.as_deref() else {
        eprintln!(
            "sr: note: done-when is not set for {}, so tasks are not closed automatically; {}",
            repo.path,
            done::SET_HINT
        );
        return Ok(());
    };
    let dw = DoneWhen::parse(dw)?;
    let candidates = candidates(conn, &repo, ws_id, exclude, limits)?;
    let deadline = Instant::now() + limits.budget;
    for c in candidates {
        if Instant::now() >= deadline {
            break;
        }
        let gate = Gate::new(
            Path::new(&repo.path),
            dw,
            &repo.trunk,
            repo.has_remote,
            &c.branch,
            cleanup::shared_branches(conn, c.id)?,
            Some(deadline),
        );
        let verdict = gate
            .check(&c.tip)
            .unwrap_or_else(|e| Verdict::Unknown(format!("{e:#}")));
        record_probe(conn, &c, &verdict, dw)?;
        if let Verdict::Met(detail) = &verdict
            && close(conn, c.id, detail, dw, gate.pr_url().as_deref())?
        {
            cleanup::run_with(
                conn,
                orca,
                c.id,
                &cleanup::Options {
                    keep_worktree: false,
                    orca_state_fresh: true,
                    worker_ended: false,
                    rerun_workspace: None,
                    deadline: Some(deadline),
                    to_stderr: true,
                },
                Some(gate),
            );
        }
    }
    Ok(())
}

type Row = (
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<f64>,
    Option<String>,
    Option<String>,
);

/// Open tasks with a branch, never-probed and oldest probe first. Closed tasks never get a
/// probe row, so without the filter every historical task would sort first.
fn open_rows(conn: &Connection, ws_id: i64) -> Result<Vec<Row>> {
    Ok(conn
        .prepare(
            "SELECT t.id, t.branch, t.start_sha, t.base,
                    (julianday('now') - julianday(p.checked_at)) * 86400.0, p.outcome, p.detail
             FROM task t LEFT JOIN done_probe p ON p.task_id = t.id
             WHERE t.workspace_id = ?1 AND t.branch IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM task_event e
                               WHERE e.task_id = t.id AND e.kind IN ('done', 'canceled'))
             ORDER BY p.checked_at IS NOT NULL, p.checked_at, t.id",
        )?
        .query_map(params![ws_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// `review` tasks with commits of their own, due for a probe, never-probed and oldest first.
fn candidates(
    conn: &Connection,
    repo: &Repo,
    ws_id: i64,
    exclude: Option<i64>,
    limits: &Limits,
) -> Result<Vec<Candidate>> {
    let mut out = Vec::new();
    for (id, branch, start_sha, base, age, outcome, detail) in open_rows(conn, ws_id)? {
        if out.len() >= limits.max {
            break;
        }
        if Some(id) == exclude {
            continue;
        }
        if let (Some(age), Some(o)) = (age, outcome.as_deref()) {
            let ttl = if o == "unknown" {
                limits.ttl_unknown
            } else {
                limits.ttl_checked
            };
            if age < ttl.as_secs_f64() {
                continue;
            }
        }
        if status::task_status(conn, id)? != Status::Review {
            continue;
        }
        let Ok(tip) = raw_commit(Path::new(&repo.path), &format!("refs/heads/{branch}")) else {
            continue;
        };
        // An untouched branch is an ancestor of the trunk; it must not read as finished work.
        let own = match start_sha.as_deref() {
            Some(s) => s != tip,
            None => has_own_commits(repo, base.as_deref(), &tip).unwrap_or(false),
        };
        if !own {
            continue;
        }
        out.push(Candidate {
            id,
            branch,
            tip,
            last: outcome.zip(detail),
        });
    }
    Ok(out)
}

/// For a task with no recorded start (begun before D-13): whether `tip` is provably not on
/// its base or the trunk as last fetched, so it carries commits of its own. Reads no network.
fn has_own_commits(repo: &Repo, base: Option<&str>, tip: &str) -> Result<bool> {
    let path = Path::new(&repo.path);
    let tip = raw_commit(path, tip)?;
    let scratch = Scratch::new(path)?;
    for b in [Some(repo.trunk.as_str()), base].into_iter().flatten() {
        for r in [format!("refs/remotes/origin/{b}"), format!("refs/heads/{b}")] {
            let Ok(sha) = raw_commit(path, &r) else {
                continue;
            };
            let (code, _) = scratch.git(&["merge-base", "--is-ancestor", &tip, &sha], &[0, 1])?;
            if code == 0 {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// Upserts the probe; records a `done_check` event only when the result changed.
fn record_probe(conn: &Connection, c: &Candidate, v: &Verdict, dw: DoneWhen) -> Result<()> {
    let detail = format!("{} (done when {})", v.detail(), dw.as_str());
    conn.execute(
        "INSERT INTO done_probe(task_id, checked_at, outcome, detail)
         VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?2, ?3)
         ON CONFLICT(task_id) DO UPDATE SET checked_at = excluded.checked_at,
           outcome = excluded.outcome, detail = excluded.detail",
        params![c.id, v.outcome(), detail],
    )?;
    let changed = c
        .last
        .as_ref()
        .is_none_or(|(o, d)| o != v.outcome() || *d != detail);
    if changed && !matches!(v, Verdict::Met(_)) {
        let body = format!("{}: {detail}", v.outcome());
        store::add_event(conn, c.id, None, "done_check", "sr", Some(&body), None)?;
    }
    if matches!(v, Verdict::Unknown(_)) {
        eprintln!(
            "sr: warning: T-{}: could not check whether it is done: {detail}",
            c.id
        );
    }
    Ok(())
}

/// Closes the task as done unless another command already moved it out of `review`.
fn close(
    conn: &mut Connection,
    id: i64,
    detail: &str,
    dw: DoneWhen,
    pr_url: Option<&str>,
) -> Result<bool> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if status::task_status(&tx, id)? != Status::Review {
        return Ok(false);
    }
    let body = format!("auto: {detail} (done when {})", dw.as_str());
    store::add_event(&tx, id, None, "done", "sr", Some(&body), None)?;
    if let Some(url) = pr_url {
        tx.execute(
            "UPDATE task SET pr_url = ?2 WHERE id = ?1",
            params![id, url],
        )?;
    }
    tx.commit()?;
    eprintln!("T-{id} done ({body})");
    Ok(true)
}

/// The workspace whose tasks detection may close: the acting one, and only when the command
/// runs as the coordinator. A worker gets none: `SR_TASK` set, a cwd inside a task worktree,
/// or Orca's terminal environment (`ORCA_WORKTREE_ID`, `ORCA_TERMINAL_HANDLE`) naming a task's
/// worktree or worker terminal, which survives a `cd` out of the worktree.
pub fn acting_workspace(conn: &Connection, ws: Option<i64>, cwd_top: &str) -> Result<Option<i64>> {
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    if var("SR_TASK").is_some() {
        return Ok(None);
    }
    let orca_wt = var("ORCA_WORKTREE_ID").map(|v| match v.split_once("::") {
        Some((_, path)) => path.to_owned(),
        None => v,
    });
    let handle = var("ORCA_TERMINAL_HANDLE");
    let worker = worker_task(conn, cwd_top, orca_wt.as_deref(), handle.as_deref())?;
    Ok(if worker.is_some() { None } else { ws })
}

/// The task whose worktree is `cwd_top` or `orca_wt`, or whose attempt ran in terminal `handle`.
/// Paths compare canonicalized, so `/tmp` and `/private/tmp` or a symlinked path still match.
fn worker_task(
    conn: &Connection,
    cwd_top: &str,
    orca_wt: Option<&str>,
    handle: Option<&str>,
) -> Result<Option<i64>> {
    let canon = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    let here: Vec<std::path::PathBuf> = std::iter::once(cwd_top).chain(orca_wt).map(canon).collect();
    let mut stmt = conn.prepare("SELECT id, worktree FROM task WHERE worktree IS NOT NULL")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (id, wt) = row?;
        if here.contains(&canon(&wt)) {
            return Ok(Some(id));
        }
    }
    Ok(conn
        .query_row(
            "SELECT task_id FROM attempt WHERE terminal = ?1 LIMIT 1",
            params![handle],
            |r| r.get(0),
        )
        .optional()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_tasks_are_not_probe_rows() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind, branch) VALUES
               (1, 'open', 'misc', 'sr/t-1'), (1, 'done', 'misc', 'sr/t-2'),
               (1, 'canceled', 'misc', 'sr/t-3'), (1, 'no branch', 'misc', NULL);",
        )
        .unwrap();
        store::add_event(&conn, 2, None, "done", "test", None, None).unwrap();
        store::add_event(&conn, 3, None, "canceled", "test", None, None).unwrap();
        let ids: Vec<i64> = open_rows(&conn, 1).unwrap().iter().map(|r| r.0).collect();
        assert_eq!(ids, [1]);
    }

    #[test]
    fn worker_worktree_matches_through_symlinks_and_tmp_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap().join("wt");
        std::fs::create_dir(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind, branch, worktree)
             VALUES (1, 't', 'misc', 'sr/t-1', ?1)",
            params![link.to_str().unwrap()],
        )
        .unwrap();
        let real = real.to_str().unwrap();
        assert_eq!(worker_task(&conn, "/r", Some(real), None).unwrap(), Some(1));
        assert_eq!(worker_task(&conn, real, None, None).unwrap(), Some(1));
        assert_eq!(worker_task(&conn, "/r", Some("/elsewhere"), None).unwrap(), None);
        if std::fs::canonicalize("/tmp").is_ok_and(|p| p != std::path::Path::new("/tmp")) {
            let tmp = tempfile::tempdir_in("/tmp").unwrap();
            let alias = tmp.path().to_str().unwrap();
            let canonical = std::fs::canonicalize(alias).unwrap();
            conn.execute("UPDATE task SET worktree = ?1", params![alias]).unwrap();
            let canonical = canonical.to_str().unwrap();
            assert_eq!(worker_task(&conn, "/r", Some(canonical), None).unwrap(), Some(1));
        }
    }
}
