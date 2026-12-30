//! Claude Code hooks for workers: the Stop gate that blocks a worker from ending its turn before
//! it has handed back to sr or Orca (D-30), and the SessionStart hook that re-injects task state
//! after compaction (D-31, in [`compact`]), and the tool hooks that record a worker's own git
//! worktrees (D-61, in [`worktrees`]).

mod compact;
mod worktrees;

pub use compact::{context_main, session_start_main, session_start_with};
pub use worktrees::{Add, ToolDeps, counted_adds, post_main, post_with, pre_main, pre_with};

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::bind::RUNNING_SQL;
use crate::{config, db, git, ingest, orca::Orca, store};

const MAX_STDIN: u64 = 1024 * 1024;
/// Claude Code treats a timed-out hook as non-blocking.
const TIMEOUT_SECS: u32 = 30;

/// What registering the hooks did for one dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Off,
    Written,
    Skipped(String),
}

impl Outcome {
    /// What `sr task start` prints after `hooks`. `agent` is the non-claude agent that will
    /// not read the settings file; `reused` is a terminal whose session may predate the file.
    pub fn line(&self, agent: Option<&str>, reused: bool) -> String {
        match (self, agent) {
            (Outcome::Off, _) => "off".to_owned(),
            (Outcome::Skipped(why), _) => format!("skipped: {why}"),
            (Outcome::Written, Some(a)) => {
                format!("on; {a} does not read .claude/settings.local.json")
            }
            (Outcome::Written, None) if reused => {
                "on; applies only if that session started with it".to_owned()
            }
            (Outcome::Written, None) => "on".to_owned(),
        }
    }
}

/// The `hooks` object for the settings file; `sr` is [`sr_path`]. `|| true` keeps a foreign or
/// stale `sr`, which exits 2 on a usage error, from blocking every stop: only JSON on stdout may
/// block.
pub fn settings(sr: &str) -> Value {
    let hook = |sub: &str| {
        json!({
            "type": "command",
            "command": format!("{sr} worker-hook {sub} || true"),
            "timeout": TIMEOUT_SECS,
        })
    };
    json!({
        "Stop": [{ "hooks": [hook("stop")] }],
        "SessionStart": [{ "matcher": "compact", "hooks": [hook("session-start")] }],
        "PreToolUse": [
            { "matcher": "Bash", "hooks": [hook("pre-tool")] },
            { "matcher": "Agent|Task", "hooks": [hook("pre-tool")] },
        ],
        "PostToolUse": [{ "matcher": "Bash", "hooks": [hook("post-tool")] }],
        "PostToolUseFailure": [{ "matcher": "Bash", "hooks": [hook("post-tool")] }],
    })
}

/// A shell-quoted absolute path to this binary. The `sr` on `PATH` is used when it is this
/// binary, because a package manager's symlink outlives upgrades.
pub fn sr_path() -> Result<String> {
    let exe = std::env::current_exe().context("finding the sr binary")?;
    let real = std::fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());
    let on_path = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .filter(|d| d.is_absolute())
            .map(|d| d.join("sr"))
            .find(|p| p.is_file() && std::fs::canonicalize(p).is_ok_and(|c| c == real))
    });
    let path = on_path.unwrap_or(exe);
    let Some(path) = path.to_str() else {
        bail!("the sr path is not valid UTF-8");
    };
    Ok(shell_quote(path))
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// The process facts the hook reads from its environment.
#[derive(Debug, Default, Clone)]
pub struct Env {
    pub handle: Option<String>,
    pub worktree_id: Option<String>,
}

impl Env {
    fn from_process() -> Env {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Env {
            handle: var("ORCA_TERMINAL_HANDLE"),
            worktree_id: var("ORCA_WORKTREE_ID"),
        }
    }
}

/// A stop the hook refused, and the reason Claude is shown.
#[derive(Debug, PartialEq, Eq)]
pub struct Block {
    pub task_id: i64,
    pub attempt_id: i64,
    pub reason: String,
}

#[derive(Debug, Default)]
struct Input {
    cwd: Option<String>,
    stop_hook_active: bool,
    event: Option<String>,
    source: Option<String>,
}

fn parse_input(raw: &[u8]) -> Result<Input> {
    if raw.len() as u64 > MAX_STDIN {
        bail!("hook input is larger than {MAX_STDIN} bytes");
    }
    let v: Value = serde_json::from_slice(raw).context("hook input is not JSON")?;
    if !v.is_object() {
        bail!("hook input is not a JSON object");
    }
    Ok(Input {
        cwd: v.get("cwd").and_then(Value::as_str).map(str::to_owned),
        stop_hook_active: v
            .get("stop_hook_active")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        event: v
            .get("hook_event_name")
            .and_then(Value::as_str)
            .map(str::to_owned),
        source: v.get("source").and_then(Value::as_str).map(str::to_owned),
    })
}

/// The directories the session may be running in: the git toplevel of `cwd`, and the path in
/// `ORCA_WORKTREE_ID`.
fn session_worktrees(cwd: Option<&str>, env: &Env, deps: &Deps<'_>) -> Vec<PathBuf> {
    let mut worktrees: Vec<PathBuf> = Vec::new();
    if let Some(top) = cwd.and_then(|c| (deps.toplevel)(c)) {
        worktrees.push(PathBuf::from(top));
    }
    if let Some(id) = &env.worktree_id {
        worktrees.push(PathBuf::from(
            id.split_once("::").map_or(id.as_str(), |(_, p)| p),
        ));
    }
    worktrees
}

/// What the hook touches outside its inputs, so tests can stand in for each.
pub struct Deps<'a> {
    pub hooks_enabled: &'a dyn Fn() -> Result<bool>,
    /// `None` when there is no database to read.
    pub open: &'a dyn Fn() -> Result<Option<Connection>>,
    /// Brings the database up to date with Orca's inbox.
    pub refresh: &'a dyn Fn(&mut Connection) -> Result<()>,
    /// The git toplevel of a directory.
    pub toplevel: &'a dyn Fn(&str) -> Option<String>,
}

/// `sr worker-hook stop`: reads the hook input from stdin and prints a block decision, or
/// nothing. It always exits 0; every failure allows the stop.
pub fn stop_main() {
    let mut raw = Vec::new();
    let read = std::io::stdin()
        .take(MAX_STDIN + 1)
        .read_to_end(&mut raw)
        .context("reading hook input");
    let res = read.and_then(|_| {
        stop_with(
            &raw,
            &Env::from_process(),
            &Deps {
                hooks_enabled: &|| Ok(config::load()?.hooks.enabled),
                open: &|| {
                    let path = db::default_path()?;
                    path.exists().then(|| db::open(&path)).transpose()
                },
                refresh: &|conn| ingest::ingest(conn, &Orca::from_env()).map(drop),
                toplevel: &|dir| git::toplevel(Path::new(dir)),
            },
        )
    });
    let (stdout, stderr) = render(res);
    if let Some(line) = stderr {
        crate::out::stderr_raw_line(format_args!("{line}"));
    }
    if let Some(json) = stdout {
        outln!("{json}");
    }
}

/// The decision as `(stdout, stderr)`: a block is JSON on stdout, a failure one line on stderr.
fn render(res: Result<Option<Block>>) -> (Option<String>, Option<String>) {
    match res {
        Ok(Some(b)) => (
            Some(json!({ "decision": "block", "reason": b.reason }).to_string()),
            None,
        ),
        Ok(None) => (None, None),
        Err(e) => (None, Some(format!("sr worker-hook: {e:#}; allowing stop"))),
    }
}

/// Decides one stop. `Ok(None)` allows it, `Ok(Some)` blocks it, `Err` is a failure the
/// caller turns into an allow.
pub fn stop_with(raw: &[u8], env: &Env, deps: &Deps<'_>) -> Result<Option<Block>> {
    let input = parse_input(raw)?;
    if input.stop_hook_active || !(deps.hooks_enabled)()? {
        return Ok(None);
    }
    let Some(handle) = env.handle.as_deref() else {
        return Ok(None);
    };
    let Some(mut conn) = (deps.open)()? else {
        return Ok(None);
    };
    (deps.refresh)(&mut conn)?;
    let worktrees = session_worktrees(input.cwd.as_deref(), env, deps);
    let block = decide(&conn, handle, &worktrees)?;
    if let Some(b) = &block {
        // Best effort: a failure to record must not change the decision.
        let _ = store::add_event(
            &conn,
            b.task_id,
            Some(b.attempt_id),
            "stop_blocked",
            "sr",
            Some(&b.reason),
            None,
        );
    }
    Ok(block)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Reviewer,
    DocReviewer,
    Validator,
    RoundDecider,
    DesignChecker,
    Planner,
    DocWriter,
    Builder,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Reviewer => "reviewer",
            Kind::DocReviewer => "doc reviewer",
            Kind::Validator => "validator",
            Kind::RoundDecider => "round decider",
            Kind::DesignChecker => "design checker",
            Kind::Planner => "planner",
            Kind::DocWriter => "doc writer",
            Kind::Builder => "builder",
        }
    }
}

struct Row {
    id: i64,
    task_id: i64,
    dispatch: String,
    orca_task: Option<String>,
    terminal: Option<String>,
    role: Option<String>,
    config_role: Option<String>,
    doc_id: Option<i64>,
    running: bool,
    plan_id: Option<i64>,
    spec_path: Option<String>,
    base_pin_sha: Option<String>,
    base_pin_ref: Option<String>,
    base_pin_at: Option<String>,
    base_sha: Option<String>,
    head_sha: Option<String>,
}

/// An attempt with its task's fields and the role it plays.
struct Tied {
    a: Row,
    kind: Kind,
    title: String,
    worktree: Option<String>,
    branch: Option<String>,
    /// Whether the task runs the plan, review and validation pipeline.
    pipeline: bool,
}

/// The attempt whose row matches `clause` (a `WHERE` tail taking `?1`).
fn attempt_row(conn: &Connection, clause: &str, arg: &str) -> Result<Option<Row>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT id, task_id, orca_dispatch_id, orca_task_id, terminal, role, config_role,
                        doc_id, {RUNNING_SQL}, plan_id, spec_path, base_pin_sha, base_pin_ref,
                        base_pin_at, base_sha, head_sha
                 FROM attempt WHERE {clause}"
            ),
            params![arg],
            |r| {
                Ok(Row {
                    id: r.get(0)?,
                    task_id: r.get(1)?,
                    dispatch: r.get(2)?,
                    orca_task: r.get(3)?,
                    terminal: r.get(4)?,
                    role: r.get(5)?,
                    config_role: r.get(6)?,
                    doc_id: r.get(7)?,
                    running: r.get(8)?,
                    plan_id: r.get(9)?,
                    spec_path: r.get(10)?,
                    base_pin_sha: r.get(11)?,
                    base_pin_ref: r.get(12)?,
                    base_pin_at: r.get(13)?,
                    base_sha: r.get(14)?,
                    head_sha: r.get(15)?,
                })
            },
        )
        .optional()?)
}

/// Joins an attempt to its task and classifies its role.
fn tie(conn: &Connection, a: Row) -> Result<Tied> {
    let (task_kind, title, worktree, branch, legacy): (
        String,
        String,
        Option<String>,
        Option<String>,
        bool,
    ) = conn.query_row(
        "SELECT kind, title, worktree, branch, legacy FROM task WHERE id = ?1",
        params![a.task_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let pipeline = crate::pipeline::uses_pipeline(&task_kind, legacy);
    let kind = match (a.role.as_deref(), a.doc_id) {
        (Some("reviewer"), Some(_)) => Kind::DocReviewer,
        (Some("reviewer"), None) => Kind::Reviewer,
        (Some("validator"), _) => Kind::Validator,
        (Some("round_decider"), _) => Kind::RoundDecider,
        (Some("design_checker"), _) => Kind::DesignChecker,
        _ if task_kind == "doc" => Kind::DocWriter,
        _ if a.config_role.as_deref() == Some("planner") => Kind::Planner,
        _ => Kind::Builder,
    };
    Ok(Tied {
        a,
        kind,
        title,
        worktree,
        branch,
        pipeline,
    })
}

/// The newest attempt on terminal `handle`, if it is running in one of `worktrees`.
fn session_attempt(conn: &Connection, handle: &str, worktrees: &[PathBuf]) -> Result<Option<Tied>> {
    let Some(a) = attempt_row(conn, "terminal = ?1 ORDER BY id DESC LIMIT 1", handle)? else {
        return Ok(None);
    };
    let t = tie(conn, a)?;
    let canon = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned());
    let Some(wt) = t.worktree.as_deref().map(|w| canon(Path::new(w))) else {
        return Ok(None);
    };
    if !worktrees.iter().any(|w| canon(w) == wt) || !t.a.running {
        return Ok(None);
    }
    Ok(Some(t))
}

/// Decides whether the attempt that owns `handle` in one of `worktrees` may stop.
fn decide(conn: &Connection, handle: &str, worktrees: &[PathBuf]) -> Result<Option<Block>> {
    let Some(tied) = session_attempt(conn, handle, worktrees)? else {
        return Ok(None);
    };
    let (a, kind) = (&tied.a, tied.kind);
    let asked: bool = conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM question
                           WHERE attempt_id = ?1 AND {}
                             AND kind IN ('question', 'escalation'))",
            crate::store::OPEN_QUESTION
        ),
        params![a.id],
        |r| r.get(0),
    )?;
    // Waiting on an interrupt, or on the relay of an approval, outlasts its question.
    if asked
        || crate::interrupt::raised_and_open(conn, a.id)?
        || crate::relay::owed_approval(conn, a.id)?
    {
        return Ok(None);
    }
    if matches!(kind, Kind::Builder | Kind::Planner)
        && let Some(rw) = crate::jj::rewritten(conn, a.task_id)?
    {
        return Ok(Some(Block {
            task_id: a.task_id,
            attempt_id: a.id,
            reason: rw.worker_text(),
        }));
    }
    let exists = |sql: &str| -> Result<bool> {
        Ok(conn.query_row(
            &format!("SELECT EXISTS({sql})"),
            params![a.id, a.task_id],
            |r| r.get(0),
        )?)
    };
    let sent_worker_done: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_event WHERE attempt_id = ?1 AND kind = 'worker_done')",
        params![a.id],
        |r| r.get(0),
    )?;
    if sent_worker_done {
        return Ok(None);
    }
    let handed_back = match kind {
        Kind::Reviewer | Kind::Validator => {
            exists("SELECT 1 FROM verdict WHERE attempt_id = ?1 AND task_id = ?2")?
        }
        Kind::RoundDecider => {
            exists("SELECT 1 FROM round_decision WHERE attempt_id = ?1 AND task_id = ?2")?
        }
        Kind::DesignChecker => {
            exists("SELECT 1 FROM design_check WHERE attempt_id = ?1 AND task_id = ?2")?
        }
        Kind::DocReviewer => {
            exists("SELECT 1 FROM doc_verdict WHERE attempt_id = ?1 AND task_id = ?2")?
        }
        Kind::Planner | Kind::Builder => exists(&format!(
            "{LINEAGE} SELECT 1 FROM plan p WHERE p.task_id = ?2
               AND p.attempt_id IN (SELECT id FROM lineage)
               AND p.revision = (SELECT MAX(revision) FROM plan WHERE task_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM plan_decision d WHERE d.plan_id = p.id)"
        ))?,
        Kind::DocWriter => exists(&format!(
            "{LINEAGE} SELECT 1 FROM doc p WHERE p.task_id = ?2
               AND p.attempt_id IN (SELECT id FROM lineage)
               AND p.revision = (SELECT MAX(revision) FROM doc WHERE task_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM doc_decision d WHERE d.doc_id = p.id)"
        ))?,
    };
    if handed_back {
        return Ok(None);
    }
    // The decision on this attempt's own latest revision picks the missing command: an approved
    // plan or doc only waits for `worker_done`, a revised or replaced one needs a new submit.
    let own_decision = |sql: &str| -> Result<Option<String>> {
        Ok(conn
            .query_row(&format!("{LINEAGE} {sql}"), params![a.id, a.task_id], |r| {
                r.get(0)
            })
            .optional()?)
    };
    let replaced = crate::relay::approval_replaced(conn, a.task_id)?;
    let missing = match kind {
        Kind::Reviewer
        | Kind::DocReviewer
        | Kind::Validator
        | Kind::RoundDecider
        | Kind::DesignChecker => {
            if verdict_rejected(conn, a.id)? {
                Missing::Rejected
            } else {
                Missing::Submit
            }
        }
        Kind::Planner | Kind::Builder => own_decision(
            "SELECT d.decision FROM plan p JOIN plan_decision d ON d.plan_id = p.id
             WHERE p.attempt_id IN (SELECT id FROM lineage) AND p.task_id = ?2
               AND p.revision = (SELECT MAX(revision) FROM plan WHERE task_id = ?2)",
        )?
        .map_or(kind != Kind::Builder, |d| {
            d == "changes_requested" || replaced
        })
        .into(),
        Kind::DocWriter => own_decision(
            "SELECT d.decision FROM doc p JOIN doc_decision d ON d.doc_id = p.id
             WHERE p.attempt_id IN (SELECT id FROM lineage) AND p.task_id = ?2
               AND p.revision = (SELECT MAX(revision) FROM doc WHERE task_id = ?2)",
        )?
        .is_none_or(|d| d == "changes_requested")
        .into(),
    };
    Ok(Some(Block {
        task_id: a.task_id,
        attempt_id: a.id,
        reason: reason(a, handle, kind, missing),
    }))
}

/// The attempt and every attempt it retries, as a CTE named `lineage` over `?1`. `UNION`, so a
/// malformed `retry_of` cycle ends.
const LINEAGE: &str = "WITH RECURSIVE lineage(id) AS (
    SELECT ?1
    UNION SELECT a.retry_of FROM attempt a JOIN lineage l ON a.id = l.id
    WHERE a.retry_of IS NOT NULL)";

/// What the Stop hook says the attempt still owes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Missing {
    /// The role's own submit: a verdict, plan or doc.
    Submit,
    /// `worker_done` with the outcome `succeeded`.
    WorkerDone,
    /// `worker_done` with the outcome `failed`: sr rejected the verdict, so the attempt is over.
    Rejected,
}

impl From<bool> for Missing {
    fn from(submit: bool) -> Missing {
        if submit {
            Missing::Submit
        } else {
            Missing::WorkerDone
        }
    }
}

/// Whether sr rejected a verdict from the attempt, which then cannot submit again.
fn verdict_rejected(conn: &Connection, attempt_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_event WHERE attempt_id = ?1 AND kind = 'verdict_rejected')",
        params![attempt_id],
        |r| r.get(0),
    )?)
}

/// An id safe to quote into the reason: DB and env values are data, so anything outside the
/// usual id characters becomes a placeholder.
fn ident<'a>(v: &'a str, placeholder: &'a str) -> &'a str {
    ident_with(v, b"", placeholder)
}

/// [`ident`] that also admits the bytes in `extra`.
fn ident_with<'a>(v: &'a str, extra: &[u8], placeholder: &'a str) -> &'a str {
    let ok = !v.is_empty()
        && v.len() <= 128
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:@-".contains(&b) || extra.contains(&b));
    if ok { v } else { placeholder }
}

/// The command that hands the attempt back, as the Stop hook names it. `missing` says whether a
/// planner, doc writer or builder still owes its plan or doc, and whether a rejected verdict
/// leaves only `worker_done` with the outcome `failed`.
fn hand_back(a: &Row, handle: &str, kind: Kind, missing: Missing) -> String {
    let dispatch = ident(&a.dispatch, "<dispatch id>");
    let from = ident(handle, "<your terminal handle>");
    let orca_task = a
        .orca_task
        .as_deref()
        .map_or("<task id>", |t| ident(t, "<task id>"));
    let worker_done = |outcome: &str| {
        format!(
            "orca orchestration send --from {from} --type worker_done --subject \"<short status>\" \
             --body \"<what you did, what you found, what is left>\" --task-id {orca_task} \
             --dispatch-id {dispatch} --outcome {outcome}"
        )
    };
    if missing == Missing::Rejected {
        return worker_done("failed");
    }
    let submit = missing == Missing::Submit;
    match kind {
        Kind::Reviewer | Kind::DocReviewer => {
            format!("sr review submit --dispatch {dispatch} --file <report.json>")
        }
        Kind::Validator => format!("sr validate submit --dispatch {dispatch} --file <report.json>"),
        Kind::RoundDecider => {
            format!("sr round decide --dispatch {dispatch} --file <decision.json>")
        }
        Kind::DesignChecker => {
            format!("sr check submit --dispatch {dispatch} --file <report.json>")
        }
        Kind::Planner | Kind::Builder if submit => format!(
            "sr plan submit --file <path>, then orca orchestration ask --from {from} \
             --question \"<plan r<n> (sha256 <sha>) is submitted; approve it?>\""
        ),
        Kind::DocWriter if submit => "sr doc submit <file>".to_owned(),
        Kind::Planner | Kind::Builder | Kind::DocWriter => worker_done("succeeded"),
    }
}

fn reason(a: &Row, handle: &str, kind: Kind, missing: Missing) -> String {
    let dispatch = ident(&a.dispatch, "<dispatch id>");
    let from = ident(handle, "<your terminal handle>");
    let command = hand_back(a, handle, kind, missing);
    let state = if missing == Missing::Rejected {
        "had its verdict rejected, so this attempt is over and cannot submit again"
    } else {
        "has not handed back to sr or Orca, so it cannot stop yet"
    };
    format!(
        "sr: T-{} ({}, dispatch {dispatch}) {state}. Run: {command}. If you are blocked, ask \
         with `orca orchestration ask --from {from} --question \"<question>\"` or send an \
         escalation, then stop.",
        a.task_id,
        kind.name(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    pub(super) const HANDLE: &str = "term_1";

    pub(super) fn seed(kind: &str) -> (Connection, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let wt = std::fs::canonicalize(dir.path()).unwrap();
        let conn = db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind, worktree) VALUES (1, 't', ?1, ?2)",
            params![kind, wt.to_str().unwrap()],
        )
        .unwrap();
        (conn, dir)
    }

    pub(super) fn attempt(
        conn: &Connection,
        role: Option<&str>,
        config_role: &str,
        doc_id: Option<i64>,
    ) -> i64 {
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, orca_task_id, role, config_role,
                                 terminal, doc_id)
             VALUES (1, ?1, 'task_a', ?2, ?3, ?4, ?5)",
            params![
                format!("ctx_{}", role.unwrap_or(config_role)),
                role,
                config_role,
                HANDLE,
                doc_id
            ],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn event(conn: &Connection) -> i64 {
        store::add_event(conn, 1, None, "note", "test", None, None).unwrap()
    }

    fn plan(conn: &Connection, rev: i64, attempt: i64) -> i64 {
        let ev = event(conn);
        conn.execute(
            "INSERT INTO plan(task_id, revision, body, sha256, steps, attempt_id, event_id)
             VALUES (1, ?1, 'b', 's', '[]', ?2, ?3)",
            params![rev, attempt, ev],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn doc(conn: &Connection, rev: i64, attempt: i64) -> i64 {
        let ev = event(conn);
        conn.execute(
            "INSERT INTO doc(task_id, revision, body, sha256, attempt_id, event_id)
             VALUES (1, ?1, 'b', 's', ?2, ?3)",
            params![rev, attempt, ev],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    fn here(dir: &tempfile::TempDir) -> Vec<PathBuf> {
        vec![dir.path().to_owned()]
    }

    fn blocked(conn: &Connection, dir: &tempfile::TempDir) -> Option<Block> {
        decide(conn, HANDLE, &here(dir)).unwrap()
    }

    fn reason_of(conn: &Connection, dir: &tempfile::TempDir) -> String {
        blocked(conn, dir).expect("blocked").reason
    }

    #[test]
    fn reviewer_needs_a_verdict() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, Some("reviewer"), "reviewer", None);
        let r = reason_of(&conn, &dir);
        assert!(
            r.contains("sr review submit --dispatch ctx_reviewer --file"),
            "{r}"
        );
        assert!(
            r.contains("reviewer") && r.contains("orca orchestration ask"),
            "{r}"
        );
        let p = plan(&conn, 1, a);
        conn.execute(
            "INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body, event_id)
             VALUES (1, ?1, 'reviewer', ?2, 'pass', 'h', '{}', ?3)",
            params![a, p, event(&conn)],
        )
        .unwrap();
        assert_eq!(blocked(&conn, &dir), None);
    }

    #[test]
    fn validator_needs_a_verdict() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, Some("validator"), "validator", None);
        let r = reason_of(&conn, &dir);
        assert!(
            r.contains("sr validate submit --dispatch ctx_validator --file"),
            "{r}"
        );
        let p = plan(&conn, 1, a);
        conn.execute(
            "INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body, event_id)
             VALUES (1, ?1, 'validator', ?2, 'pass', 'h', '{}', ?3)",
            params![a, p, event(&conn)],
        )
        .unwrap();
        assert_eq!(blocked(&conn, &dir), None);
    }

    #[test]
    fn round_decider_needs_a_decision() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, Some("round_decider"), "round-decider", None);
        let r = reason_of(&conn, &dir);
        assert!(
            r.contains("round decider")
                && r.contains("sr round decide --dispatch ctx_round_decider --file"),
            "{r}"
        );
        let ev = event(&conn);
        conn.execute(
            "INSERT INTO round_decision(task_id, scope, decision, decided_by, actor, attempt_id,
                                        failure_event_id, lifetime_count, reason, event_id)
             VALUES (1, 'build', 'replan', 'agent', 'x', ?1, ?2, 2, 'r', ?2)",
            params![a, ev],
        )
        .unwrap();
        assert_eq!(blocked(&conn, &dir), None);
    }

    #[test]
    fn a_replaced_approval_is_no_longer_owed() {
        for (actor, findings_first) in [("plan-reviewer:ctx_r", true), ("coordinator", false)] {
            let (conn, dir) = seed("build");
            let a = attempt(&conn, None, "planner", None);
            let p = plan(&conn, 1, a);
            let findings = || {
                store::add_event(&conn, 1, None, "plan_findings_sent", "sr", None, None).unwrap()
            };
            let approve = || {
                conn.execute(
                    "INSERT INTO plan_decision(plan_id, decision, actor, event_id)
                     VALUES (?1, 'approved', ?2, ?3)",
                    params![p, actor, event(&conn)],
                )
                .unwrap()
            };
            // An automatic approval is replaced even by findings sent before it.
            if findings_first {
                findings();
                approve();
            } else {
                approve();
                store::add_event(&conn, 1, None, "plan_relay_failed", "sr", None, None).unwrap();
                assert_eq!(blocked(&conn, &dir), None, "{actor}: owed");
                findings();
            }
            let r = reason_of(&conn, &dir);
            assert!(r.contains("sr plan submit"), "{actor}: {r}");
        }
    }

    #[test]
    fn doc_reviewer_needs_a_doc_verdict() {
        let (conn, dir) = seed("doc");
        let w = attempt(&conn, None, "builder", None);
        let d = doc(&conn, 1, w);
        conn.execute(
            "UPDATE attempt SET outcome = 'succeeded' WHERE id = ?1",
            [w],
        )
        .unwrap();
        conn.execute("UPDATE attempt SET terminal = 'term_w' WHERE id = ?1", [w])
            .unwrap();
        let a = attempt(&conn, Some("reviewer"), "reviewer", Some(d));
        let r = reason_of(&conn, &dir);
        assert!(
            r.contains("doc reviewer") && r.contains("sr review submit --dispatch ctx_reviewer"),
            "{r}"
        );
        conn.execute(
            "INSERT INTO doc_verdict(task_id, attempt_id, doc_id, result, body, event_id)
             VALUES (1, ?1, ?2, 'pass', '{}', ?3)",
            params![a, d, event(&conn)],
        )
        .unwrap();
        assert_eq!(blocked(&conn, &dir), None);
    }

    #[test]
    fn planner_needs_a_pending_latest_plan() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "planner", None);
        let r = reason_of(&conn, &dir);
        assert!(
            r.contains("sr plan submit --file <path>") && r.contains("ctx_planner"),
            "{r}"
        );
        assert!(r.contains("planner"), "{r}");
        let p1 = plan(&conn, 1, a);
        assert_eq!(blocked(&conn, &dir), None);
        // Changes requested on r1: stopping without an r2 is blocked.
        conn.execute(
            "INSERT INTO plan_decision(plan_id, decision, note, actor, event_id)
             VALUES (?1, 'changes_requested', 'n', 'u', ?2)",
            params![p1, event(&conn)],
        )
        .unwrap();
        assert!(blocked(&conn, &dir).is_some());
        plan(&conn, 2, a);
        assert_eq!(blocked(&conn, &dir), None);
    }

    #[test]
    fn a_plan_from_another_attempt_does_not_allow_a_stop() {
        let (conn, dir) = seed("build");
        let old = attempt(&conn, None, "planner", None);
        plan(&conn, 1, old);
        conn.execute(
            "UPDATE attempt SET outcome = 'succeeded' WHERE id = ?1",
            [old],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, orca_task_id, config_role, terminal)
             VALUES (1, 'ctx_new', 'task_b', 'planner', ?1)",
            params![HANDLE],
        )
        .unwrap();
        assert!(reason_of(&conn, &dir).contains("ctx_new"));
    }

    #[test]
    fn planner_with_only_an_answered_question_is_blocked() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "planner", None);
        conn.execute(
            "INSERT INTO question(task_id, attempt_id, kind, text, answer, answered_at, answered_by)
             VALUES (1, ?1, 'question', 'q', 'a', 'now', 'u')",
            params![a],
        )
        .unwrap();
        assert!(blocked(&conn, &dir).is_some());
    }

    #[test]
    fn any_role_with_an_open_question_or_escalation_may_stop() {
        for (role, config_role, kind) in [
            (None, "builder", "build"),
            (None, "planner", "build"),
            (None, "builder", "doc"),
            (Some("reviewer"), "reviewer", "build"),
            (Some("validator"), "validator", "build"),
        ] {
            for q in ["question", "escalation"] {
                let (conn, dir) = seed(kind);
                let a = attempt(&conn, role, config_role, None);
                assert!(blocked(&conn, &dir).is_some(), "{role:?} {kind}");
                conn.execute(
                    "INSERT INTO question(task_id, attempt_id, kind, text) VALUES (1, ?1, ?2, 'q')",
                    params![a, q],
                )
                .unwrap();
                assert_eq!(blocked(&conn, &dir), None, "{role:?} {kind} {q}");
            }
        }
    }

    #[test]
    fn doc_writer_needs_a_pending_latest_doc() {
        let (conn, dir) = seed("doc");
        let a = attempt(&conn, None, "builder", None);
        let r = reason_of(&conn, &dir);
        assert!(
            r.contains("sr doc submit <file>") && r.contains("doc writer"),
            "{r}"
        );
        let d = doc(&conn, 1, a);
        assert_eq!(blocked(&conn, &dir), None);
        conn.execute(
            "INSERT INTO doc_decision(doc_id, decision, note, actor, event_id)
             VALUES (?1, 'changes_requested', 'n', 'u', ?2)",
            params![d, event(&conn)],
        )
        .unwrap();
        assert!(blocked(&conn, &dir).is_some());
    }

    #[test]
    fn builder_needs_worker_done() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "builder", None);
        let r = reason_of(&conn, &dir);
        for want in [
            "orca orchestration send --from term_1 --type worker_done",
            "--task-id task_a",
            "--dispatch-id ctx_builder",
            "orca orchestration ask",
        ] {
            assert!(r.contains(want), "{want}: {r}");
        }
        conn.execute(
            "UPDATE attempt SET outcome = 'succeeded' WHERE id = ?1",
            [a],
        )
        .unwrap();
        assert_eq!(blocked(&conn, &dir), None);
    }

    fn decide_plan(conn: &Connection, plan_id: i64, decision: &str) {
        conn.execute(
            "INSERT INTO plan_decision(plan_id, decision, note, actor, event_id)
             VALUES (?1, ?2, 'n', 'u', ?3)",
            params![plan_id, decision, event(conn)],
        )
        .unwrap();
    }

    const SUBMIT_PLAN: &str = "sr plan submit --file <path>, then orca orchestration ask";
    const WORKER_DONE: &str = "--type worker_done";

    #[test]
    fn an_approved_plan_or_doc_leaves_only_worker_done_missing() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "planner", None);
        let p = plan(&conn, 1, a);
        decide_plan(&conn, p, "approved");
        let r = reason_of(&conn, &dir);
        assert!(
            r.contains(WORKER_DONE) && r.contains("--dispatch-id ctx_planner"),
            "{r}"
        );
        assert!(!r.contains("sr plan submit"), "{r}");

        let (conn, dir) = seed("doc");
        let a = attempt(&conn, None, "builder", None);
        let d = doc(&conn, 1, a);
        conn.execute(
            "INSERT INTO doc_decision(doc_id, decision, note, actor, event_id)
             VALUES (?1, 'approved', 'n', 'u', ?2)",
            params![d, event(&conn)],
        )
        .unwrap();
        let r = reason_of(&conn, &dir);
        assert!(
            r.contains(WORKER_DONE) && !r.contains("sr doc submit"),
            "{r}"
        );
    }

    #[test]
    fn a_revision_with_changes_requested_still_needs_a_new_submit() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "planner", None);
        let p = plan(&conn, 1, a);
        decide_plan(&conn, p, "changes_requested");
        let r = reason_of(&conn, &dir);
        assert!(r.contains(SUBMIT_PLAN) && !r.contains(WORKER_DONE), "{r}");

        let (conn, dir) = seed("doc");
        let a = attempt(&conn, None, "builder", None);
        let d = doc(&conn, 1, a);
        conn.execute(
            "INSERT INTO doc_decision(doc_id, decision, note, actor, event_id)
             VALUES (?1, 'changes_requested', 'n', 'u', ?2)",
            params![d, event(&conn)],
        )
        .unwrap();
        let r = reason_of(&conn, &dir);
        assert!(
            r.contains("sr doc submit <file>") && !r.contains(WORKER_DONE),
            "{r}"
        );
    }

    #[test]
    fn a_builder_whose_own_plan_needs_changes_is_told_to_resubmit() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "builder", None);
        let p = plan(&conn, 1, a);
        decide_plan(&conn, p, "changes_requested");
        let r = reason_of(&conn, &dir);
        assert!(r.contains(SUBMIT_PLAN) && !r.contains(WORKER_DONE), "{r}");
        assert!(r.contains("builder"), "{r}");
        // An approved plan of its own leaves the builder with worker_done.
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "builder", None);
        let p = plan(&conn, 1, a);
        decide_plan(&conn, p, "approved");
        let r = reason_of(&conn, &dir);
        assert!(
            r.contains(WORKER_DONE) && !r.contains("sr plan submit"),
            "{r}"
        );
    }

    #[test]
    fn a_builder_waits_for_approval_of_its_own_plan() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "builder", None);
        assert!(blocked(&conn, &dir).is_some());
        plan(&conn, 1, a);
        assert_eq!(blocked(&conn, &dir), None);
    }

    fn reject_verdict(conn: &Connection, attempt: i64) {
        store::add_event(conn, 1, Some(attempt), "verdict_rejected", "sr", None, None).unwrap();
    }

    fn worker_done_event(conn: &Connection, attempt: i64) {
        store::add_event(conn, 1, Some(attempt), "worker_done", "orca", None, None).unwrap();
    }

    #[test]
    fn a_rejected_verdict_names_worker_done() {
        for (kind, role, submit) in [
            ("build", "reviewer", "sr review submit"),
            ("build", "validator", "sr validate submit"),
            ("doc", "doc reviewer", "sr review submit"),
        ] {
            let (conn, dir) = seed(kind);
            let doc_id = (role == "doc reviewer").then(|| {
                let w = attempt(&conn, None, "builder", None);
                let d = doc(&conn, 1, w);
                conn.execute(
                    "UPDATE attempt SET outcome = 'succeeded', terminal = 'term_w'",
                    [],
                )
                .unwrap();
                d
            });
            let a = attempt(
                &conn,
                Some(role.trim_start_matches("doc ")),
                role.trim_start_matches("doc "),
                doc_id,
            );
            assert!(reason_of(&conn, &dir).contains(submit), "{role}");
            reject_verdict(&conn, a);
            let r = reason_of(&conn, &dir);
            assert!(
                r.contains(WORKER_DONE) && r.contains("--outcome failed"),
                "{role}: {r}"
            );
            assert!(
                r.contains("verdict rejected") && r.contains(role),
                "{role}: {r}"
            );
            assert!(!r.contains(submit), "{role}: {r}");
            // The worker_done it is told to send ends the gate.
            worker_done_event(&conn, a);
            assert_eq!(blocked(&conn, &dir), None, "{role}");
        }
    }

    #[test]
    fn a_verdict_beats_a_later_rejection_for_the_gate() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, Some("validator"), "validator", None);
        let p = plan(&conn, 1, a);
        conn.execute(
            "INSERT INTO verdict(task_id, attempt_id, role, plan_id, result, head_sha, body, event_id)
             VALUES (1, ?1, 'validator', ?2, 'pass', 'h', '{}', ?3)",
            params![a, p, event(&conn)],
        )
        .unwrap();
        reject_verdict(&conn, a);
        assert_eq!(blocked(&conn, &dir), None);
    }

    #[test]
    fn worker_done_without_an_outcome_hands_back() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "builder", None);
        assert!(blocked(&conn, &dir).is_some());
        worker_done_event(&conn, a);
        let outcome: Option<String> = conn
            .query_row("SELECT outcome FROM attempt WHERE id = ?1", [a], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(outcome, None);
        assert_eq!(blocked(&conn, &dir), None);

        let (conn, dir) = seed("build");
        let a = attempt(&conn, Some("reviewer"), "reviewer", None);
        assert!(blocked(&conn, &dir).is_some());
        worker_done_event(&conn, a);
        assert_eq!(blocked(&conn, &dir), None);

        // Another attempt's worker_done does not count.
        let (conn, dir) = seed("build");
        let old = attempt(&conn, None, "planner", None);
        conn.execute("UPDATE attempt SET outcome = 'failed' WHERE id = ?1", [old])
            .unwrap();
        worker_done_event(&conn, old);
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, orca_task_id, config_role, terminal)
             VALUES (1, 'ctx_new', 'task_b', 'builder', ?1)",
            params![HANDLE],
        )
        .unwrap();
        assert!(blocked(&conn, &dir).is_some());
    }

    #[test]
    fn an_outcome_less_worker_done_from_ingest_allows_the_stop() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "builder", None);
        let cell = RefCell::new(Some(conn));
        let top = dir.path().to_str().unwrap().to_owned();
        let b = stop_with(
            INPUT,
            &env(),
            &Deps {
                hooks_enabled: &|| Ok(true),
                open: &|| Ok(cell.borrow_mut().take()),
                refresh: &|c| {
                    worker_done_event(c, a);
                    Ok(())
                },
                toplevel: &|_| Some(top.clone()),
            },
        )
        .unwrap();
        assert_eq!(b, None);
    }

    /// Attempt `id` retrying `retry_of`, on the test terminal and newest.
    fn retry(conn: &Connection, id: i64, retry_of: Option<i64>, config_role: &str) {
        conn.execute(
            "INSERT INTO attempt(id, task_id, orca_dispatch_id, orca_task_id, retry_of, config_role,
                                 terminal)
             VALUES (?1, 1, ?2, 'task_r', ?3, ?4, ?5)",
            params![id, format!("ctx_r{id}"), retry_of, config_role, HANDLE],
        )
        .unwrap();
    }

    #[test]
    fn a_retried_attempt_owns_its_earlier_revision() {
        // Attempt 1 submitted r1 and failed; attempt 2 retries it.
        let setup = || {
            let (conn, dir) = seed("build");
            let a = attempt(&conn, None, "planner", None);
            let p = plan(&conn, 1, a);
            conn.execute("UPDATE attempt SET outcome = 'failed' WHERE id = ?1", [a])
                .unwrap();
            retry(&conn, 2, Some(a), "planner");
            (conn, dir, p)
        };
        let (conn, dir, p) = setup();
        assert_eq!(blocked(&conn, &dir), None, "pending");
        decide_plan(&conn, p, "approved");
        let r = reason_of(&conn, &dir);
        assert!(
            r.contains(WORKER_DONE) && !r.contains("sr plan submit"),
            "{r}"
        );
        let (conn, dir, p) = setup();
        decide_plan(&conn, p, "changes_requested");
        assert!(reason_of(&conn, &dir).contains(SUBMIT_PLAN));

        // A fresh attempt, not a retry, is not credited with the earlier one's revision.
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "planner", None);
        plan(&conn, 1, a);
        conn.execute("UPDATE attempt SET outcome = 'failed' WHERE id = ?1", [a])
            .unwrap();
        retry(&conn, 2, None, "planner");
        assert!(reason_of(&conn, &dir).contains(SUBMIT_PLAN));

        // A retry of a retry still finds r1.
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "planner", None);
        plan(&conn, 1, a);
        conn.execute("UPDATE attempt SET outcome = 'failed' WHERE id = ?1", [a])
            .unwrap();
        retry(&conn, 2, Some(a), "planner");
        conn.execute("UPDATE attempt SET outcome = 'failed' WHERE id = 2", [])
            .unwrap();
        retry(&conn, 3, Some(2), "planner");
        assert_eq!(blocked(&conn, &dir), None);

        // A plan-phase builder and a doc writer share the rule.
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "builder", None);
        plan(&conn, 1, a);
        conn.execute("UPDATE attempt SET outcome = 'failed' WHERE id = ?1", [a])
            .unwrap();
        retry(&conn, 2, Some(a), "builder");
        assert_eq!(blocked(&conn, &dir), None);
        let (conn, dir) = seed("doc");
        let a = attempt(&conn, None, "builder", None);
        let d = doc(&conn, 1, a);
        conn.execute("UPDATE attempt SET outcome = 'failed' WHERE id = ?1", [a])
            .unwrap();
        retry(&conn, 2, Some(a), "builder");
        assert_eq!(blocked(&conn, &dir), None);
        conn.execute(
            "INSERT INTO doc_decision(doc_id, decision, note, actor, event_id)
             VALUES (?1, 'changes_requested', 'n', 'u', ?2)",
            params![d, event(&conn)],
        )
        .unwrap();
        assert!(reason_of(&conn, &dir).contains("sr doc submit"));
    }

    #[test]
    fn a_retry_cycle_ends() {
        let (conn, dir) = seed("build");
        conn.execute("PRAGMA foreign_keys = OFF", []).unwrap();
        retry(&conn, 1, Some(2), "planner");
        retry(&conn, 2, Some(1), "planner");
        assert!(blocked(&conn, &dir).is_some());
    }

    #[test]
    fn an_ended_attempt_may_stop() {
        for sql in [
            "UPDATE attempt SET orca_state = 'failed'",
            "UPDATE attempt SET liveness = 'exited'",
            "UPDATE attempt SET outcome = 'failed'",
        ] {
            let (conn, dir) = seed("build");
            attempt(&conn, None, "builder", None);
            assert!(blocked(&conn, &dir).is_some());
            conn.execute(sql, []).unwrap();
            assert_eq!(blocked(&conn, &dir), None, "{sql}");
        }
    }

    #[test]
    fn the_newest_attempt_in_a_terminal_decides() {
        let (conn, dir) = seed("build");
        let a = attempt(&conn, None, "builder", None);
        conn.execute(
            "UPDATE attempt SET outcome = 'succeeded' WHERE id = ?1",
            [a],
        )
        .unwrap();
        assert_eq!(blocked(&conn, &dir), None);
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, role, config_role, terminal)
             VALUES (1, 'ctx_two', 'validator', 'validator', ?1)",
            params![HANDLE],
        )
        .unwrap();
        assert!(reason_of(&conn, &dir).contains("sr validate submit"));
    }

    #[test]
    fn an_unknown_terminal_or_worktree_is_never_blocked() {
        let (conn, dir) = seed("build");
        attempt(&conn, None, "builder", None);
        assert_eq!(decide(&conn, "term_other", &here(&dir)).unwrap(), None);
        assert_eq!(
            decide(&conn, HANDLE, &[PathBuf::from("/elsewhere")]).unwrap(),
            None
        );
        assert_eq!(decide(&conn, HANDLE, &[]).unwrap(), None);
        conn.execute("UPDATE task SET worktree = NULL", []).unwrap();
        assert_eq!(decide(&conn, HANDLE, &here(&dir)).unwrap(), None);
    }

    #[test]
    fn reasons_never_carry_odd_ids() {
        let (conn, dir) = seed("build");
        conn.execute(
            "INSERT INTO attempt(task_id, orca_dispatch_id, orca_task_id, config_role, terminal)
             VALUES (1, 'ctx a; b', 'x; rm -rf /', 'builder', 'term $(x)')",
            [],
        )
        .unwrap();
        let r = decide(&conn, "term $(x)", &here(&dir))
            .unwrap()
            .unwrap()
            .reason;
        for bad in ["rm -rf", "$(x)", "a; b"] {
            assert!(!r.contains(bad), "{bad}: {r}");
        }
        for want in ["<task id>", "<your terminal handle>", "<dispatch id>"] {
            assert!(r.contains(want), "{want}: {r}");
        }
    }

    struct Fixture {
        conn: RefCell<Option<Connection>>,
        dir: tempfile::TempDir,
        enabled: bool,
    }

    impl Fixture {
        fn new(kind: &str) -> Self {
            let (conn, dir) = seed(kind);
            attempt(&conn, None, "builder", None);
            Fixture {
                conn: RefCell::new(Some(conn)),
                dir,
                enabled: true,
            }
        }

        fn run(&self, raw: &[u8], env: &Env) -> Result<Option<Block>> {
            let top = self.dir.path().to_str().unwrap().to_owned();
            self.run_at(raw, env, &top)
        }

        /// Runs the hook as if the session's git toplevel were `top`.
        fn run_at(&self, raw: &[u8], env: &Env, top: &str) -> Result<Option<Block>> {
            stop_with(
                raw,
                env,
                &Deps {
                    hooks_enabled: &|| Ok(self.enabled),
                    open: &|| Ok(self.conn.borrow_mut().take()),
                    refresh: &|_| Ok(()),
                    toplevel: &|_| Some(top.to_owned()),
                },
            )
        }
    }

    fn env() -> Env {
        Env {
            handle: Some(HANDLE.to_owned()),
            worktree_id: None,
        }
    }

    const INPUT: &[u8] = br#"{"session_id":"s","cwd":"/wt","stop_hook_active":false}"#;

    #[test]
    fn a_blocking_state_prints_a_block_decision() {
        let f = Fixture::new("build");
        let b = f.run(INPUT, &env()).unwrap().expect("blocked");
        let (out, err) = render(Ok(Some(b)));
        assert_eq!(err, None);
        let v: Value = serde_json::from_str(&out.unwrap()).unwrap();
        assert_eq!(v["decision"], "block");
        assert!(v["reason"].as_str().unwrap().contains("worker_done"));
    }

    #[test]
    fn the_worktree_may_come_from_the_orca_environment() {
        let f = Fixture::new("build");
        let mut e = env();
        e.worktree_id = Some(format!("repo::{}", f.dir.path().display()));
        let b = f.run_at(INPUT, &e, "/somewhere/else").unwrap();
        assert!(b.is_some());
    }

    #[test]
    fn a_block_is_recorded_as_a_task_event() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sr.db");
        let wt = tempfile::tempdir().unwrap();
        {
            let conn = db::open(&path).unwrap();
            conn.execute_batch(
                "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
                 INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO task(workspace_id, title, kind, worktree) VALUES (1, 't', 'build', ?1)",
                params![std::fs::canonicalize(wt.path()).unwrap().to_str().unwrap()],
            )
            .unwrap();
            attempt(&conn, None, "builder", None);
        }
        let top = wt.path().to_str().unwrap().to_owned();
        let b = stop_with(
            INPUT,
            &env(),
            &Deps {
                hooks_enabled: &|| Ok(true),
                open: &|| Ok(Some(db::open(&path)?)),
                refresh: &|_| Ok(()),
                toplevel: &|_| Some(top.clone()),
            },
        )
        .unwrap()
        .expect("blocked");
        let conn = db::open(&path).unwrap();
        let (attempt_id, body): (i64, String) = conn
            .query_row(
                "SELECT attempt_id, body FROM task_event WHERE kind = 'stop_blocked'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((attempt_id, body), (b.attempt_id, b.reason));
    }

    #[test]
    fn the_hook_refreshes_from_orca_before_deciding() {
        let (conn, dir) = seed("build");
        attempt(&conn, None, "builder", None);
        let cell = RefCell::new(Some(conn));
        let top = dir.path().to_str().unwrap().to_owned();
        // A worker_done that ingest applies a moment before the hook looks must count.
        let b = stop_with(
            INPUT,
            &env(),
            &Deps {
                hooks_enabled: &|| Ok(true),
                open: &|| Ok(cell.borrow_mut().take()),
                refresh: &|c| {
                    c.execute("UPDATE attempt SET outcome = 'succeeded'", [])?;
                    Ok(())
                },
                toplevel: &|_| Some(top.clone()),
            },
        )
        .unwrap();
        assert_eq!(b, None);
    }

    #[test]
    fn stop_hook_active_is_allowed_even_when_the_state_blocks() {
        let f = Fixture::new("build");
        let raw = br#"{"cwd":"/wt","stop_hook_active":true}"#;
        assert_eq!(f.run(raw, &env()).unwrap(), None);
    }

    #[test]
    fn a_disabled_switch_allows() {
        let mut f = Fixture::new("build");
        f.enabled = false;
        assert_eq!(f.run(INPUT, &env()).unwrap(), None);
    }

    #[test]
    fn an_unknown_session_is_allowed() {
        let f = Fixture::new("build");
        assert_eq!(f.run(INPUT, &Env::default()).unwrap(), None);
        let other = Env {
            handle: Some("term_other".into()),
            worktree_id: None,
        };
        let f = Fixture::new("build");
        assert_eq!(f.run(INPUT, &other).unwrap(), None);
        let f = Fixture::new("build");
        assert_eq!(f.run_at(INPUT, &env(), "/not/the/worktree").unwrap(), None);
    }

    #[test]
    fn a_missing_database_is_allowed() {
        let r = stop_with(
            INPUT,
            &env(),
            &Deps {
                hooks_enabled: &|| Ok(true),
                open: &|| Ok(None),
                refresh: &|_| panic!("no database to refresh"),
                toplevel: &|_| None,
            },
        )
        .unwrap();
        assert_eq!(r, None);
    }

    fn assert_fails_open(res: Result<Option<Block>>) {
        let (out, err) = render(res);
        assert_eq!(out, None);
        let err = err.expect("a stderr line");
        assert!(
            err.starts_with("sr worker-hook: ") && err.ends_with("; allowing stop"),
            "{err}"
        );
    }

    #[test]
    fn internal_errors_fail_open() {
        let f = Fixture::new("build");
        for bad in [&b"not json"[..], b"", b"[]", b"3"] {
            assert_fails_open(f.run(bad, &env()));
        }
        let big = vec![b' '; (MAX_STDIN + 1) as usize];
        assert_fails_open(f.run(&big, &env()));

        let deps = |open: &'static dyn Fn() -> Result<Option<Connection>>,
                    refresh: &'static dyn Fn(&mut Connection) -> Result<()>| {
            stop_with(
                INPUT,
                &env(),
                &Deps {
                    hooks_enabled: &|| Ok(true),
                    open,
                    refresh,
                    toplevel: &|_| None,
                },
            )
        };
        assert_fails_open(deps(&|| bail!("cannot open the database"), &|_| Ok(())));
        assert_fails_open(deps(&|| Ok(Some(db::open_memory().unwrap())), &|_| {
            bail!("orca is down")
        }));
        assert_fails_open(stop_with(
            INPUT,
            &env(),
            &Deps {
                hooks_enabled: &|| bail!("config is broken"),
                open: &|| Ok(None),
                refresh: &|_| Ok(()),
                toplevel: &|_| None,
            },
        ));
    }

    #[test]
    fn a_query_error_fails_open() {
        let (conn, dir) = seed("build");
        attempt(&conn, None, "builder", None);
        conn.execute_batch("DROP TABLE question").unwrap();
        let top = dir.path().to_str().unwrap().to_owned();
        let cell = RefCell::new(Some(conn));
        let res = stop_with(
            INPUT,
            &env(),
            &Deps {
                hooks_enabled: &|| Ok(true),
                open: &|| Ok(cell.borrow_mut().take()),
                refresh: &|_| Ok(()),
                toplevel: &|_| Some(top.clone()),
            },
        );
        assert_fails_open(res);
        let (conn, _dir) = seed("build");
        conn.execute_batch("DROP TABLE attempt").unwrap();
        assert!(decide(&conn, HANDLE, &[]).is_err());
    }

    #[test]
    fn the_settings_shape_and_command_quoting() {
        let v = settings("'/opt/sr'");
        let hook = &v["Stop"][0]["hooks"][0];
        assert_eq!(hook["type"], "command");
        assert_eq!(hook["command"], "'/opt/sr' worker-hook stop || true");
        assert_eq!(hook["timeout"], 30);
        assert_eq!(shell_quote("/a b/it's"), "'/a b/it'\\''s'");
        let sr = sr_path().unwrap();
        assert!(sr.ends_with('\'') && sr.starts_with("'/"), "{sr}");
    }

    #[test]
    fn settings_register_both_hooks() {
        let v = settings("'/opt/sr'");
        assert_eq!(v["Stop"].as_array().unwrap().len(), 1);
        assert_eq!(
            v["Stop"][0]["hooks"][0]["command"],
            "'/opt/sr' worker-hook stop || true"
        );
        let start = &v["SessionStart"];
        assert_eq!(start.as_array().unwrap().len(), 1);
        assert_eq!(start[0]["matcher"], "compact");
        let hook = &start[0]["hooks"][0];
        assert_eq!(hook["type"], "command");
        assert!(
            hook["command"]
                .as_str()
                .unwrap()
                .ends_with("worker-hook session-start || true"),
            "{hook}"
        );
        assert_eq!(hook["timeout"], 30);
    }

    #[test]
    fn outcome_lines() {
        let line = |o: Outcome, a, r| o.line(a, r);
        assert_eq!(line(Outcome::Off, None, false), "off");
        assert_eq!(line(Outcome::Written, None, false), "on");
        assert_eq!(
            line(Outcome::Skipped("tracked".into()), None, false),
            "skipped: tracked"
        );
        assert_eq!(
            line(Outcome::Written, Some("codex"), false),
            "on; codex does not read .claude/settings.local.json"
        );
        assert_eq!(
            line(Outcome::Written, None, true),
            "on; applies only if that session started with it"
        );
    }
}
