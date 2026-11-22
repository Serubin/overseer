//! Automatic done detection (D-13): closes `review` tasks whose branch meets the repo's rule.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::cleanup::{self, raw_commit};
use crate::done::{self, DoneWhen, Gate, Verdict};
use crate::orca::Orca;
use crate::status::{self, Status};
use crate::store;

pub struct Limits {
    /// Tasks probed per command.
    pub max: usize,
    /// Total network time per command, and again for each automatic cleanup.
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
    let candidates = candidates(conn, &repo, dw, ws_id, exclude, limits)?;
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
            Some(deadline),
        );
        let verdict = gate
            .check(&c.tip)
            .unwrap_or_else(|e| Verdict::Unknown(format!("{e:#}")));
        record_probe(conn, &c, &verdict, dw)?;
        if let Verdict::Met(detail) = &verdict
            && close(conn, c.id, detail, dw, gate.pr_url().as_deref())?
        {
            cleanup::run(
                conn,
                orca,
                c.id,
                &cleanup::Options {
                    keep_worktree: false,
                    orca_state_fresh: true,
                    worker_ended: false,
                    rerun_workspace: None,
                    deadline: Some(Instant::now() + limits.budget),
                    to_stderr: true,
                },
            );
        }
    }
    Ok(())
}

/// `review` tasks with a branch of their own, due for a probe, never-probed and oldest first.
fn candidates(
    conn: &Connection,
    repo: &Repo,
    dw: DoneWhen,
    ws_id: i64,
    exclude: Option<i64>,
    limits: &Limits,
) -> Result<Vec<Candidate>> {
    type Row = (
        i64,
        String,
        Option<String>,
        Option<f64>,
        Option<String>,
        Option<String>,
    );
    let rows: Vec<Row> = conn
        .prepare(
            "SELECT t.id, t.branch, t.start_sha,
                    (julianday('now') - julianday(p.checked_at)) * 86400.0, p.outcome, p.detail
             FROM task t LEFT JOIN done_probe p ON p.task_id = t.id
             WHERE t.workspace_id = ?1 AND t.branch IS NOT NULL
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
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (id, branch, start_sha, age, outcome, detail) in rows {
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
        // An untouched branch is an ancestor of the trunk; it must not read as merged work.
        match start_sha.as_deref() {
            Some(s) if s == tip => continue,
            None if dw == DoneWhen::Merged => continue,
            _ => {}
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
/// runs as the coordinator. A worker (`SR_TASK`, or a cwd inside a task worktree) gets none.
pub fn acting_workspace(conn: &Connection, ws: Option<i64>, cwd_top: &str) -> Result<Option<i64>> {
    if std::env::var("SR_TASK").is_ok_and(|t| !t.is_empty()) {
        return Ok(None);
    }
    let in_task: Option<i64> = conn
        .query_row(
            "SELECT id FROM task WHERE worktree = ?1",
            params![cwd_top],
            |r| r.get(0),
        )
        .optional()?;
    Ok(if in_task.is_some() { None } else { ws })
}
