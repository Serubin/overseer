//! The cleanup hint of `sr task list` and `sr ui` (D-27): which closed tasks that still hold a
//! worktree or branch cleanup would now remove, judged without network or Orca calls.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::{Connection, params};

use crate::cleanup::{self, ScanCell};
use crate::db;
use crate::git;
use crate::project::Scope;
use crate::view::TaskRow;

/// How long a cached check is trusted before a listing re-checks it.
const TTL_SECS: f64 = 300.0;

fn budget() -> Duration {
    let ms = std::env::var("SR_HINT_BUDGET_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1000);
    Duration::from_millis(ms)
}

/// A closed task that still has a worktree on disk or a branch ref.
struct Held {
    id: i64,
    age: Option<f64>,
}

/// Closed tasks of `workspace` (every workspace when `None`) holding a worktree or branch, with
/// the age of their cached check. One `git for-each-ref` per repo, no more.
fn held(conn: &Connection, workspace: Option<&Scope>) -> Result<Vec<Held>> {
    let mut stmt = conn.prepare(
        "SELECT t.id, t.worktree, t.branch, r.path,
                (julianday('now') - julianday(h.checked_at)) * 86400.0
         FROM task t JOIN workspace w ON w.id = t.workspace_id JOIN repo r ON r.id = w.repo_id
              LEFT JOIN cleanup_hint h ON h.task_id = t.id
         WHERE (?1 IS NULL OR t.workspace_id IN (SELECT value FROM json_each(?1)))
           AND EXISTS (SELECT 1 FROM task_event e
                       WHERE e.task_id = t.id AND e.kind IN ('done', 'canceled'))
           AND (t.worktree IS NOT NULL OR t.branch IS NOT NULL)
         ORDER BY t.id",
    )?;
    let rows = stmt
        .query_map(params![workspace], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<f64>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut branches: HashMap<String, HashSet<String>> = HashMap::new();
    let mut out = Vec::new();
    for (id, worktree, branch, repo, age) in rows {
        let has_wt = worktree.is_some_and(|w| std::fs::symlink_metadata(w).is_ok());
        let has_branch = match branch {
            Some(b) => {
                let set = branches.entry(repo.clone()).or_insert_with(|| {
                    git::run(
                        Path::new(&repo),
                        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
                    )
                    .map(|o| o.lines().map(str::to_owned).collect())
                    .unwrap_or_default()
                });
                set.contains(b.strip_prefix("refs/heads/").unwrap_or(&b))
            }
            None => false,
        };
        if has_wt || has_branch {
            out.push(Held { id, age });
        }
    }
    Ok(out)
}

/// Re-checks, oldest first and within the time budget, the held tasks whose cached check is
/// older than the TTL. Returns the ids of every held task.
pub fn refresh(conn: &Connection, workspace: Option<&Scope>) -> Result<HashSet<i64>> {
    let held = held(conn, workspace)?;
    let ids: HashSet<i64> = held.iter().map(|h| h.id).collect();
    let mut due: Vec<&Held> = held
        .iter()
        .filter(|h| h.age.is_none_or(|a| a > TTL_SECS))
        .collect();
    // Never-checked first, then the oldest check.
    due.sort_by(|a, b| {
        b.age.is_none().cmp(&a.age.is_none()).then(
            b.age
                .partial_cmp(&a.age)
                .unwrap_or(std::cmp::Ordering::Equal),
        )
    });
    let deadline = Instant::now() + budget();
    let scan = ScanCell::default();
    for h in due {
        if Instant::now() >= deadline {
            break;
        }
        let (eligible, why) = if cleanup::kept_on_request(conn, h.id)? {
            (
                false,
                format!(
                    "kept on request (--keep-worktree); run `sr task cleanup T-{}{}` to remove it",
                    h.id,
                    cleanup::keep_remote(crate::flow::is_stack_task(conn, h.id).unwrap_or(false))
                ),
            )
        } else {
            cleanup::offline_verdict(conn, h.id, &scan)
                .unwrap_or_else(|e| (false, format!("could not check: {e:#}")))
        };
        conn.execute(
            "INSERT INTO cleanup_hint(task_id, checked_at, eligible, why)
             VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?2, ?3)
             ON CONFLICT(task_id) DO UPDATE SET checked_at = excluded.checked_at,
               eligible = excluded.eligible, why = excluded.why",
            params![h.id, eligible, why],
        )?;
    }
    Ok(ids)
}

/// Fills each row's `cleanup_eligible` and `cleanup_hint` from the cache. A task in `held`
/// without a cached check reads `not checked yet`; without `held`, only cached rows are filled.
pub fn annotate(
    conn: &Connection,
    rows: &mut [TaskRow],
    held: Option<&HashSet<i64>>,
) -> Result<()> {
    let id_of = |r: &TaskRow| -> i64 { r.id.trim_start_matches("T-").parse().unwrap_or_default() };
    let ids: Vec<i64> = rows.iter().map(id_of).collect();
    let mut cache = db::by_id(
        conn,
        "SELECT task_id, eligible, why, (julianday('now') - julianday(checked_at)) * 86400.0
         FROM cleanup_hint WHERE task_id IN (SELECT value FROM json_each(?1))",
        &ids,
        // A row that does not parse reads as no cached check.
        |c| Ok(c.get(1).and_then(|e| Ok((e, c.get(2)?, c.get(3)?))).ok()),
    )?;
    for r in rows {
        let id = id_of(r);
        let cached: Option<(bool, String, f64)> = cache
            .remove(&id)
            .and_then(|c| c.into_iter().flatten().next());
        match cached {
            Some((eligible, why, age)) => {
                r.cleanup_eligible = Some(eligible);
                r.cleanup_hint = Some(if age > TTL_SECS {
                    format!("{why} (checked {} ago)", ago(age))
                } else {
                    why
                });
            }
            None if held.is_some_and(|h| h.contains(&id)) => {
                r.cleanup_hint = Some("not checked yet".to_owned());
            }
            None => {}
        }
    }
    Ok(())
}

fn ago(secs: f64) -> String {
    let s = secs as u64;
    match s {
        0..=119 => format!("{s}s"),
        120..=7199 => format!("{} min", s / 60),
        _ => format!("{} h", s / 3600),
    }
}

/// One footer line for the acting scope's eligible tasks, and one per other workspace; `scope`
/// holds the paths `sr task cleanup --all` covers without `--confirm-workspace`.
pub fn footers(rows: &[TaskRow], scope: &[String]) -> Vec<String> {
    let mut per: Vec<(&str, usize)> = Vec::new();
    for r in rows.iter().filter(|r| r.cleanup_eligible == Some(true)) {
        let key = if scope.contains(&r.workspace) {
            ""
        } else {
            r.workspace.as_str()
        };
        match per.iter_mut().find(|(w, _)| *w == key) {
            Some((_, n)) => *n += 1,
            None => per.push((key, 1)),
        }
    }
    per.into_iter()
        .map(|(ws, n)| {
            let confirm = if ws.is_empty() {
                String::new()
            } else {
                format!(" --confirm-workspace {ws}")
            };
            let (noun, verb) = if n == 1 {
                ("worktree", "can")
            } else {
                ("worktrees", "can")
            };
            format!(
                "{n} kept {noun} {verb} now be cleaned up: run `sr task cleanup --all{confirm}`"
            )
        })
        .collect()
}
