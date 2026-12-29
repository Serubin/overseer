//! Automatic done detection (D-13): closes `ready` pipeline tasks, and `review` legacy and misc
//! tasks, whose branch meets the repo's rule.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{Connection, TransactionBehavior, params};

use crate::cleanup::{self, Scratch, raw_commit};
use crate::done::{self, DoneWhen, Gate, Verdict};
use crate::flow;
use crate::orca::Orca;
use crate::pipeline;
use crate::status::{self, Status};
use crate::store;
use crate::worker;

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

/// What one command has left to spend across every workspace it checks.
struct Spend {
    /// Probes still allowed.
    left: usize,
    /// Set when the first workspace starts probing.
    deadline: Option<Instant>,
}

/// Checks the candidate tasks of each workspace in `scope` and closes those that meet the rule;
/// returns the ids it closed. The probe count and time budget are the command's, not each
/// workspace's. Never fails: errors are printed as warnings, and each probe's result is recorded
/// on its task.
pub fn run(conn: &mut Connection, orca: &Orca, scope: &[i64], exclude: Option<i64>) -> Vec<i64> {
    let limits = Limits::from_env();
    let mut spend = Spend {
        left: limits.max,
        deadline: None,
    };
    let mut closed = Vec::new();
    for &ws_id in scope {
        if let Err(e) = try_run(conn, orca, ws_id, exclude, &limits, &mut spend, &mut closed) {
            errln!("sr: warning: automatic done detection failed: {e:#}");
        }
    }
    closed
}

struct Repo {
    path: String,
    trunk: String,
    has_remote: bool,
    done_when: Option<String>,
}

struct Candidate {
    id: i64,
    /// `None` for a stack task, which has no branch; its tip is the top pushed layer.
    branch: Option<String>,
    tip: String,
    last: Option<(String, String)>,
}

fn try_run(
    conn: &mut Connection,
    orca: &Orca,
    ws_id: i64,
    exclude: Option<i64>,
    limits: &Limits,
    spend: &mut Spend,
    closed: &mut Vec<i64>,
) -> Result<()> {
    if spend.left == 0 {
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
        errln!(
            "sr: note: done-when is not set for {}, so tasks are not closed automatically; {}",
            repo.path,
            done::SET_HINT
        );
        return Ok(());
    };
    let dw = DoneWhen::parse(dw)?;
    let candidates = candidates(conn, &repo, ws_id, exclude, limits, spend.left)?;
    spend.left -= candidates.len();
    let deadline = *spend
        .deadline
        .get_or_insert_with(|| Instant::now() + limits.budget);
    for c in candidates {
        if Instant::now() >= deadline {
            break;
        }
        let gate = match &c.branch {
            Some(branch) => Gate::new(
                Path::new(&repo.path),
                dw,
                &repo.trunk,
                repo.has_remote,
                branch,
                cleanup::shared_branches(conn, c.id)?,
                Some(deadline),
            ),
            None => {
                match crate::push::stack_gate(conn, c.id, Path::new(&repo.path), Some(deadline))? {
                    Some(crate::push::StackGate::Ready(g)) => *g,
                    _ => continue,
                }
            }
        };
        let verdict = gate
            .check(&c.tip)
            .unwrap_or_else(|e| Verdict::Unknown(format!("{e:#}")));
        record_probe(conn, &c, &verdict, dw)?;
        if let Verdict::Met(detail) = &verdict
            && let Some(validated) = close(conn, &repo, &c, detail, dw, gate.pr_url().as_deref())?
        {
            closed.push(c.id);
            // Before cleanup can delete the branch whose work is looked for.
            if let Err(e) = crate::check::probe_landing(conn, c.id, Some(deadline)) {
                errln!("sr: warning: could not look for T-{}'s work: {e:#}", c.id);
            }
            for line in crate::check::due_lines(conn, &[c.id]) {
                errln!("sr: {line}");
            }
            // Failed steps are already warned about; an automatic close never fails a command.
            let _ = cleanup::run_with(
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
                    expect_tip: validated,
                    scan: Default::default(),
                    remote_layers: false,
                    stack_task: false,
                },
                Some(gate),
            );
        }
    }
    // Tasks closed before their work reached the trunk.
    crate::check::probe_closed(conn, ws_id, deadline, limits.ttl_checked)
}

type Row = (
    i64,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<f64>,
    Option<String>,
    Option<String>,
);

/// Open tasks with a branch, and open stack tasks, never-probed and oldest probe first. Closed
/// tasks never get a probe row, so without the filter every historical task would sort first.
fn open_rows(conn: &Connection, ws_id: i64) -> Result<Vec<Row>> {
    Ok(conn
        .prepare(
            "SELECT t.id, t.branch, t.start_sha, t.base,
                    (julianday('now') - julianday(p.checked_at)) * 86400.0, p.outcome, p.detail
             FROM task t LEFT JOIN done_probe p ON p.task_id = t.id
             WHERE t.workspace_id = ?1 AND (t.branch IS NOT NULL OR t.kind = 'stack')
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

/// `review` and `ready` tasks with commits of their own, due for a probe, never-probed and oldest first.
fn candidates(
    conn: &Connection,
    repo: &Repo,
    ws_id: i64,
    exclude: Option<i64>,
    limits: &Limits,
    max: usize,
) -> Result<Vec<Candidate>> {
    let mut out = Vec::new();
    for (id, branch, start_sha, base, age, outcome, detail) in open_rows(conn, ws_id)? {
        if out.len() >= max {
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
        if !is_candidate(conn, id)? {
            continue;
        }
        let tip = match &branch {
            Some(branch) => {
                let Ok(tip) = raw_commit(Path::new(&repo.path), &format!("refs/heads/{branch}"))
                else {
                    continue;
                };
                if !has_work(
                    Path::new(&repo.path),
                    &repo.trunk,
                    start_sha.as_deref(),
                    base.as_deref(),
                    &tip,
                ) {
                    continue;
                }
                tip
            }
            None => match pushed_top(conn, id)? {
                Some(top) => top,
                None => continue,
            },
        };
        out.push(Candidate {
            id,
            branch,
            tip,
            last: outcome.zip(detail),
        });
    }
    Ok(out)
}

/// The top pushed layer of a stack task at stage `pushed`; `None` at any other stage.
fn pushed_top(conn: &Connection, id: i64) -> Result<Option<String>> {
    if pipeline::derive_stage(&pipeline::load(conn, id)?) != Some(pipeline::Stage::Pushed) {
        return Ok(None);
    }
    let Some(stack) = crate::stack::of_carrier(conn, id)? else {
        return Ok(None);
    };
    // A design stack closes only through `sr watch --once` and `sr stack show` (D-43).
    if stack.is_design() {
        return Ok(None);
    }
    Ok(crate::push::stack_pushed(conn, &stack)?
        .ok()
        .map(|p| p.top().to_owned()))
}

/// A pipeline task only once it is `ready` and in no open stack, past review and the validation gate (D-14); a
/// legacy or misc task once a worker reported success and nothing waits on the user (`review`); a
/// stack task once it is `pushed` (D-28).
fn is_candidate(conn: &Connection, id: i64) -> Result<bool> {
    let kind: String = conn.query_row("SELECT kind FROM task WHERE id = ?1", params![id], |r| {
        r.get(0)
    })?;
    match kind.as_str() {
        "doc" | "check" => return Ok(false),
        "stack" => return Ok(pushed_top(conn, id)?.is_some()),
        _ => {}
    }
    // A stacked task closes with its stack's push, never by itself.
    if crate::stack::open_membership(conn, id)?.is_some() {
        return Ok(false);
    }
    let st = status::task_status(conn, id)?;
    Ok(if uses_pipeline(conn, id)? {
        st == Status::Ready
    } else {
        matches!(st, Status::Review | Status::Ready)
    })
}

fn uses_pipeline(conn: &Connection, id: i64) -> Result<bool> {
    let (kind, legacy): (String, bool) = conn.query_row(
        "SELECT kind, legacy FROM task WHERE id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(pipeline::uses_pipeline(&kind, legacy))
}

/// Whether the branch at `tip` holds work of the task's own. An untouched branch is an ancestor
/// of the trunk and must not read as finished work.
pub(crate) fn has_work(
    path: &Path,
    trunk: &str,
    start_sha: Option<&str>,
    base: Option<&str>,
    tip: &str,
) -> bool {
    match start_sha {
        Some(s) => s != tip,
        None => has_own_commits(path, trunk, base, tip).unwrap_or(false),
    }
}

/// For a task with no recorded start (begun before D-13): whether `tip` is provably not on
/// its base or the trunk as last fetched, so it carries commits of its own. Reads no network.
fn has_own_commits(path: &Path, trunk: &str, base: Option<&str>, tip: &str) -> Result<bool> {
    let tip = raw_commit(path, tip)?;
    let scratch = Scratch::new(path)?;
    for b in [Some(trunk), base].into_iter().flatten() {
        for r in [
            format!("refs/remotes/origin/{b}"),
            format!("refs/heads/{b}"),
        ] {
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
        errln!(
            "sr: warning: T-{}: could not check whether it is done: {detail}",
            c.id
        );
    }
    Ok(())
}

/// Closes the task unless no longer a candidate; a pipeline task only at its validated, tested
/// branch tip, else records `head_moved` (D-14). `Some` holds the commit cleanup may remove.
fn close(
    conn: &mut Connection,
    repo: &Repo,
    c: &Candidate,
    detail: &str,
    dw: DoneWhen,
    pr_url: Option<&str>,
) -> Result<Option<Option<String>>> {
    let id = c.id;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if !is_candidate(&tx, id)? {
        return Ok(None);
    }
    let validated = if c.branch.is_none() {
        // A stack task closes only at the top it was pushed at.
        match pushed_top(&tx, id)? {
            Some(top) if top == c.tip => Some(top),
            _ => return Ok(None),
        }
    } else if uses_pipeline(&tx, id)? {
        let Some(validated) = flow::validated_head(&tx, id)? else {
            return Ok(None);
        };
        let Some(branch) = &c.branch else {
            return Ok(None);
        };
        let full = format!("refs/heads/{branch}");
        let Ok(tip) = raw_commit(Path::new(&repo.path), &full) else {
            return Ok(None);
        };
        let what = format!("{branch} tip");
        if let Some(msg) = flow::record_head_moved(&tx, id, &validated, &tip, &what)? {
            tx.commit()?;
            errln!("sr: T-{id} not closed: {msg}");
            return Ok(None);
        }
        if tip != c.tip {
            return Ok(None);
        }
        Some(validated)
    } else {
        None
    };
    let mut body = format!("auto: {detail} (done when {})", dw.as_str());
    if let Some(w) = crate::adjudicate::waived_detail(&tx, id) {
        body.push_str(&format!("; {w}"));
    }
    store::add_event(&tx, id, None, "done", "sr", Some(&body), None)?;
    if let Some(url) = pr_url {
        tx.execute(
            "UPDATE task SET pr_url = ?2 WHERE id = ?1",
            params![id, url],
        )?;
    }
    tx.commit()?;
    errln!("T-{id} done ({body})");
    store::eprint_held(&store::take_held());
    Ok(Some(validated))
}

/// The workspace whose tasks detection may close: the acting one, and only when the command
/// runs as the coordinator. A worker (see [`worker::context_at`]) gets none.
pub fn acting_workspace(conn: &Connection, ws: Option<i64>, cwd_top: &str) -> Result<Option<i64>> {
    Ok(if worker::context_at(conn, cwd_top)?.is_some() {
        None
    } else {
        ws
    })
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
}
