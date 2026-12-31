//! Doc tasks (D-18): append-only doc revisions, their approval, optional review and file mirror.

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;
use serde_json::Value;

use crate::app::{
    self, CrossWorkspace, Ctx, Dispatch, Placement, RunAs, check_workspace, record_cross,
    require_task, resolve_task,
};
use crate::config::{self, ConfigRole, Overrides};
use crate::feature::Owner;
use crate::flow::{
    self, Decision, TaskRow, decision_text, load_task, open_question_after, read_input,
    require_open, shell_quote, short, worker_context,
};
use crate::pipeline::{self, HARD_ROUND_CAP, MAX_NO_VERDICT, ReviewReport, Role, Scope, Stage};
use crate::status::{self, AttemptFacts, Status};
use crate::{cleanup, db, lean, rounds, sha256, spec, store};

pub const MAX_DOC_BYTES: usize = 256 * 1024;
const SHA_PREFIX_MIN: usize = 12;
const SLUG_MAX: usize = 60;
const SHOWN_PATHS: usize = 10;

// ---- facts and stage ----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RevFacts {
    pub id: i64,
    pub revision: i64,
    pub event_id: i64,
    /// `(approved, decision event id)`.
    pub decision: Option<(bool, i64)>,
}

#[derive(Debug, Clone)]
pub struct VerdictFacts {
    pub pass: bool,
    pub doc_id: i64,
    pub event_id: i64,
}

#[derive(Debug, Clone)]
pub struct AttemptRow {
    pub id: i64,
    pub reviewer: bool,
    pub start_event: i64,
    pub facts: AttemptFacts,
    pub verdict: Option<VerdictFacts>,
}

#[derive(Debug, Clone)]
pub struct DocFacts {
    /// The task has one review, on the first revision, before the user sees it.
    pub review: bool,
    /// Oldest revision first.
    pub docs: Vec<RevFacts>,
    /// Oldest start first.
    pub attempts: Vec<AttemptRow>,
    pub last_override: Option<i64>,
    /// `findings_sent` events, which hand a failed review to the writer.
    pub findings_sent: Vec<i64>,
    pub max_failed_rounds: usize,
    /// Whether the task runs under the hard cap (D-36), and the failures the user answered.
    pub capped_rules: bool,
    pub answered: Vec<i64>,
}

impl DocFacts {
    fn writer_running(&self) -> bool {
        self.attempts
            .iter()
            .any(|a| !a.reviewer && a.facts.is_running())
    }

    /// A review passed some revision of the task; no later review runs.
    pub fn passed(&self) -> bool {
        self.verdicts().any(|v| v.pass)
    }

    fn verdicts(&self) -> impl Iterator<Item = &VerdictFacts> {
        self.attempts.iter().filter_map(|a| a.verdict.as_ref())
    }

    /// The verdict events of every failed review over the task's life, oldest first.
    fn failures(&self) -> Vec<i64> {
        let mut out: Vec<i64> = self
            .verdicts()
            .filter(|v| !v.pass)
            .map(|v| v.event_id)
            .collect();
        out.sort_unstable();
        out
    }

    /// Whether the hard cap holds the task for the user (D-36).
    fn capped(&self) -> bool {
        let failures = self.failures();
        self.capped_rules
            && failures.len() >= HARD_ROUND_CAP
            && failures.last().is_some_and(|f| !self.answered.contains(f))
    }

    /// Failed verdicts since the last round-limit override.
    pub fn failed_rounds(&self) -> usize {
        let since = self.last_override.unwrap_or(0);
        self.verdicts()
            .filter(|v| !v.pass && v.event_id > since)
            .count()
    }

    /// Reviewer attempts at the end of the timeline that ended without a verdict.
    fn trailing_no_verdict(&self) -> usize {
        let since = self.last_override.unwrap_or(0);
        self.attempts
            .iter()
            .rev()
            .take_while(|a| {
                a.reviewer && a.start_event > since && !a.facts.is_running() && a.verdict.is_none()
            })
            .count()
    }
}

/// The stage of an open doc task; `None` before the writer has started or after it failed.
pub fn derive_stage(f: &DocFacts) -> Option<Stage> {
    let writer_running = f.writer_running();
    let Some(doc) = f.docs.last() else {
        if writer_running {
            return Some(Stage::Writing);
        }
        let last_writer = f.attempts.iter().rev().find(|a| !a.reviewer);
        return last_writer
            .is_some_and(|a| a.facts.is_succeeded())
            .then_some(Stage::StuckNoDoc);
    };
    match doc.decision {
        Some((false, _)) => {
            return Some(if writer_running {
                Stage::Writing
            } else {
                Stage::DocChanges
            });
        }
        Some((true, _)) => return None,
        None => {}
    }
    if !f.review || f.passed() {
        return Some(Stage::DocApproval);
    }
    if f.failed_rounds() >= f.max_failed_rounds || f.capped() {
        return Some(Stage::StuckRoundLimit);
    }
    if f.trailing_no_verdict() >= MAX_NO_VERDICT {
        return Some(Stage::StuckNoVerdict);
    }
    if f.attempts
        .iter()
        .any(|a| a.reviewer && a.facts.is_running())
    {
        return Some(Stage::Reviewing);
    }
    let failed_here = f
        .verdicts()
        .filter(|v| !v.pass && v.doc_id == doc.id)
        .map(|v| v.event_id)
        .max();
    if let Some(v) = failed_here {
        let handed_over = f.findings_sent.iter().any(|e| *e > v)
            || f.attempts
                .iter()
                .any(|a| !a.reviewer && a.start_event > v && a.facts.is_running());
        if writer_running && handed_over {
            return Some(Stage::Writing);
        }
        return Some(Stage::ReviewFailed);
    }
    Some(match f.attempts.last() {
        Some(a) if a.reviewer && a.verdict.is_none() => Stage::ReviewIncomplete,
        _ => Stage::AwaitingReview,
    })
}

pub fn load(conn: &Connection, task_id: i64) -> Result<DocFacts> {
    load_many(conn, &[task_id])?
        .remove(&task_id)
        .with_context(|| format!("no such task T-{task_id}"))
}

/// The facts of every task of `ids` that exists, in a fixed number of queries.
pub(crate) fn load_many(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, DocFacts>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let tasks = db::by_id(
        conn,
        "SELECT id, review, round_rules = 'cap' FROM task
         WHERE id IN (SELECT value FROM json_each(?1))",
        ids,
        |r| Ok((r.get::<_, bool>(1)?, r.get::<_, bool>(2)?)),
    )?;
    let mut docs = db::by_id(
        conn,
        "SELECT d.task_id, d.id, d.revision, d.event_id, x.decision, x.event_id
         FROM doc d LEFT JOIN doc_decision x ON x.doc_id = d.id
         WHERE d.task_id IN (SELECT value FROM json_each(?1)) ORDER BY d.revision",
        ids,
        |r| {
            let decision: Option<String> = r.get(4)?;
            let ev: Option<i64> = r.get(5)?;
            Ok(RevFacts {
                id: r.get(1)?,
                revision: r.get(2)?,
                event_id: r.get(3)?,
                decision: decision.zip(ev).map(|(d, e)| (d == "approved", e)),
            })
        },
    )?;
    let mut attempts = db::by_id(
        conn,
        "SELECT a.task_id, a.id, a.role, a.outcome, a.orca_state, a.liveness, a.attention,
                (SELECT min(e.id) FROM task_event e WHERE e.attempt_id = a.id),
                v.result, v.doc_id, v.event_id
         FROM attempt a LEFT JOIN doc_verdict v ON v.attempt_id = a.id
         WHERE a.task_id IN (SELECT value FROM json_each(?1))",
        ids,
        |r| {
            let reviewer = r.get::<_, Option<String>>(2)?.as_deref() == Some("reviewer");
            let attention: Option<String> = r.get(6)?;
            let facts = AttemptFacts {
                outcome: r.get(3)?,
                orca_state: r.get(4)?,
                liveness: r.get(5)?,
                attention: attention
                    .and_then(|a| serde_json::from_str(&a).ok())
                    .unwrap_or_default(),
                role: if reviewer {
                    Role::Reviewer
                } else {
                    Role::Builder
                },
            };
            let start: Option<i64> = r.get(7)?;
            let result: Option<String> = r.get(8)?;
            let verdict = match (
                result,
                r.get::<_, Option<i64>>(9)?,
                r.get::<_, Option<i64>>(10)?,
            ) {
                (Some(res), Some(doc_id), Some(event_id)) => Some(VerdictFacts {
                    pass: res == "pass",
                    doc_id,
                    event_id,
                }),
                _ => None,
            };
            Ok(AttemptRow {
                id: r.get(1)?,
                reviewer,
                start_event: start.unwrap_or(0),
                facts,
                verdict,
            })
        },
    )?;
    let events = db::by_id(
        conn,
        "SELECT task_id, id, kind FROM task_event
         WHERE task_id IN (SELECT value FROM json_each(?1))
           AND kind IN ('round_limit_override', 'findings_sent') ORDER BY id",
        ids,
        |r| Ok((r.get::<_, i64>(1)?, r.get::<_, String>(2)?)),
    )?;
    let mut decisions = crate::pipeline::load_decisions_many(conn, ids)?;
    let max_failed_rounds = config::max_failed_rounds()?;
    Ok(tasks
        .into_iter()
        .map(|(task, flags)| {
            let (review, capped_rules) = flags[0];
            let mut attempts = attempts.remove(&task).unwrap_or_default();
            attempts.sort_by_key(|a| (a.start_event, a.id));
            let events = events.get(&task).map_or(&[][..], Vec::as_slice);
            let ids_of =
                |kind: &'static str| events.iter().filter(move |e| e.1 == kind).map(|e| e.0);
            let facts = DocFacts {
                review,
                docs: docs.remove(&task).unwrap_or_default(),
                attempts,
                last_override: ids_of("round_limit_override").max(),
                findings_sent: ids_of("findings_sent").collect(),
                max_failed_rounds,
                capped_rules,
                answered: decisions
                    .remove(&task)
                    .unwrap_or_default()
                    .iter()
                    .filter(|d| d.by_user)
                    .map(|d| d.failure)
                    .collect(),
            };
            (task, facts)
        })
        .collect())
}

// ---- rows ---------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct DocRow {
    #[serde(skip)]
    pub id: i64,
    pub revision: i64,
    pub sha256: String,
    #[serde(skip)]
    pub body: String,
    #[serde(skip)]
    pub attempt_id: Option<i64>,
    #[serde(skip)]
    pub event_id: i64,
    pub submitted_at: String,
    pub decision: Option<Decision>,
    /// The review verdict on this revision, `pass` or `fail`.
    pub review: Option<String>,
}

/// The task's doc at `rev`, else its latest revision.
pub fn doc_row(conn: &Connection, task_id: i64, rev: Option<i64>) -> Result<Option<DocRow>> {
    Ok(conn
        .query_row(
            "SELECT d.id, d.revision, d.sha256, d.body, d.attempt_id, d.event_id, d.submitted_at,
                    x.decision, x.note, x.actor, x.decided_at,
                    (SELECT v.result FROM doc_verdict v WHERE v.doc_id = d.id
                     ORDER BY v.id DESC LIMIT 1)
             FROM doc d LEFT JOIN doc_decision x ON x.doc_id = d.id
             WHERE d.task_id = ?1 AND (?2 IS NULL OR d.revision = ?2)
             ORDER BY d.revision DESC LIMIT 1",
            params![task_id, rev],
            |r| {
                let decision: Option<String> = r.get(7)?;
                Ok(DocRow {
                    id: r.get(0)?,
                    revision: r.get(1)?,
                    sha256: r.get(2)?,
                    body: r.get(3)?,
                    attempt_id: r.get(4)?,
                    event_id: r.get(5)?,
                    submitted_at: r.get(6)?,
                    decision: match decision {
                        Some(d) => Some(Decision {
                            decision: d,
                            note: r.get(8)?,
                            actor: r.get(9)?,
                            decided_at: r.get(10)?,
                        }),
                        None => None,
                    },
                    review: r.get(11)?,
                })
            },
        )
        .optional()?)
}

fn all_docs(conn: &Connection, task_id: i64) -> Result<Vec<DocRow>> {
    let revs: Vec<i64> = conn
        .prepare("SELECT revision FROM doc WHERE task_id = ?1 ORDER BY revision")?
        .query_map(params![task_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    revs.into_iter()
        .map(|r| doc_row(conn, task_id, Some(r))?.context("doc revision vanished"))
        .collect()
}

fn require_doc(t: &TaskRow) -> Result<()> {
    if t.kind != "doc" {
        bail!(
            "{} is a {} task; only doc tasks have documents (`sr task add --kind doc`)",
            t.task_ref,
            t.kind
        );
    }
    Ok(())
}

// ---- mirror -------------------------------------------------------------------------------

/// `s` lowercased with every run of characters outside `[a-z0-9]` turned into one `-`.
fn dashed(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_owned()
}

/// The file-name part of a doc: the title, at most 60 bytes, `doc` when nothing is left.
pub fn slug(title: &str) -> String {
    let mut s = dashed(title);
    s.truncate(SLUG_MAX);
    let s = s.trim_end_matches('-');
    if s.is_empty() {
        "doc".to_owned()
    } else {
        s.to_owned()
    }
}

/// The repo's folder under `docs/`: its basename, with `-<repo id>` appended when an earlier
/// registered repo has the same name.
fn repo_dir(conn: &Connection, repo_id: i64) -> Result<String> {
    let repos: Vec<(i64, String)> = conn
        .prepare("SELECT id, path FROM repo ORDER BY id")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let name = |p: &str| {
        let n = dashed(
            Path::new(p)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(""),
        );
        if n.is_empty() { "repo".to_owned() } else { n }
    };
    let mine = repos
        .iter()
        .find(|(id, _)| *id == repo_id)
        .map(|(_, p)| name(p))
        .context("the task's repo is not registered")?;
    let first = repos
        .iter()
        .find(|(_, p)| name(p) == mine)
        .map(|(id, _)| *id);
    Ok(if first == Some(repo_id) {
        mine
    } else {
        format!("{mine}-{repo_id}")
    })
}

/// Where the latest revision of `task_id` is mirrored.
pub fn mirror_path(conn: &Connection, data_dir: &Path, task_id: i64) -> Result<PathBuf> {
    let (repo_id, title): (i64, String) = conn.query_row(
        "SELECT r.id, t.title FROM task t JOIN workspace w ON w.id = t.workspace_id
         JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
        params![task_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(data_dir
        .join("docs")
        .join(repo_dir(conn, repo_id)?)
        .join(format!("T-{task_id}-{}.md", slug(&title))))
}

/// Writes `body` to `path` through a private temp file in the same directory and a rename, so
/// a reader never sees a partial file and a symlink at `path` is replaced, never followed.
fn write_mirror(path: &Path, body: &str) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path.parent().context("the mirror path has no directory")?;
    db::create_private_dir(dir)?;
    let tmp = dir.join(format!(".{}.tmp", spec::random_hex(8)?));
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("writing {}", tmp.display()))?;
    let res = f
        .write_all(body.as_bytes())
        .and_then(|()| f.sync_all())
        .and_then(|()| std::fs::rename(&tmp, path));
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(anyhow::Error::new(e).context(format!("writing {}", path.display())));
    }
    Ok(())
}

/// Whether `path` is a regular file holding exactly `sha`'s document.
fn mirror_matches(path: &Path, sha: &str) -> bool {
    let regular = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file());
    regular && std::fs::read(path).is_ok_and(|b| sha256::hex(&b) == sha)
}

/// Makes the mirror hold the latest revision: the path, and a note when it had to be rewritten.
/// The mirror is a cache of the DB, so rewriting it is safe to repeat.
fn ensure_mirror(
    conn: &Connection,
    data_dir: &Path,
    task_id: i64,
) -> Result<(PathBuf, Option<String>)> {
    let path = mirror_path(conn, data_dir, task_id)?;
    let Some(latest) = doc_row(conn, task_id, None)? else {
        return Ok((path, None));
    };
    if mirror_matches(&path, &latest.sha256) {
        return Ok((path, None));
    }
    write_mirror(&path, &latest.body)?;
    let note = format!(
        "restored the mirror {} from the database (r{})",
        path.display(),
        latest.revision
    );
    Ok((path, Some(note)))
}

fn mirror_for_show(ctx: &Ctx, task_id: i64) -> Result<PathBuf> {
    match ensure_mirror(&ctx.conn, &ctx.data_dir(), task_id) {
        Ok((path, note)) => {
            if let Some(n) = note {
                errln!("sr: {n}");
            }
            Ok(path)
        }
        Err(e) => {
            errln!("sr: warning: could not restore the doc mirror: {e:#}");
            mirror_path(&ctx.conn, &ctx.data_dir(), task_id)
        }
    }
}

// ---- submit -------------------------------------------------------------------------------

/// Why the worktree carries work: HEAD off the start commit, or changed paths.
fn worktree_problem(t: &TaskRow, start_sha: Option<&str>) -> Result<Option<String>> {
    let wt = t.worktree()?;
    let mut why = Vec::new();
    if let Some(start) = start_sha {
        let head = flow::head(wt)?;
        if head != start {
            why.push(format!(
                "HEAD {} is not the start commit {}",
                short(&head),
                short(start)
            ));
        }
    }
    let (tracked, untracked) = flow::changes(wt)?;
    let paths: Vec<String> = tracked.into_iter().chain(untracked).collect();
    if !paths.is_empty() {
        let mut shown: Vec<&str> = paths.iter().take(SHOWN_PATHS).map(String::as_str).collect();
        let more = paths.len().saturating_sub(SHOWN_PATHS);
        let tail = format!("and {more} more");
        if more > 0 {
            shown.push(&tail);
        }
        why.push(format!(
            "{} changed path(s): {}",
            paths.len(),
            shown.join("; ")
        ));
    }
    Ok((!why.is_empty()).then(|| why.join("; ")))
}

fn start_sha(conn: &Connection, id: i64) -> Result<Option<String>> {
    Ok(conn.query_row(
        "SELECT start_sha FROM task WHERE id = ?1",
        params![id],
        |r| r.get(0),
    )?)
}

pub fn submit(ctx: &mut Ctx, file: &Path) -> Result<()> {
    ctx.ingest();
    let (id, implicit) = resolve_task(&ctx.conn, None)?;
    require_task(&ctx.conn, id)?;
    let cross = check_workspace(
        ctx,
        id,
        &CrossWorkspace {
            action: "doc submit",
            confirm: None,
            implicit,
            owner: Owner::Skip("a worker command"),
        },
    )?;
    let t = load_task(&ctx.conn, id)?;
    require_doc(&t)?;
    require_open(&ctx.conn, &t)?;
    let body = read_input(file, MAX_DOC_BYTES, "document")?;
    let sha = sha256::hex(body.as_bytes());
    let design = crate::design::check_doc(&ctx.conn, id, &body)?;
    let writer: Option<i64> = load(&ctx.conn, id)?
        .attempts
        .iter()
        .rev()
        .find(|a| !a.reviewer && a.facts.is_running())
        .map(|a| a.id);
    if let Some(why) = worktree_problem(&t, start_sha(&ctx.conn, id)?.as_deref())? {
        store::add_event(
            &ctx.conn,
            id,
            writer,
            "doc_worktree_changed",
            "sr",
            Some(&why),
            None,
        )?;
        bail!(
            "{}'s worktree carries work ({why}), so the doc is refused. A doc worker changes \
             nothing in the repo and nothing here is merged: report it with `orca \
             orchestration send --type escalation` and end your turn",
            t.task_ref
        );
    }
    let tx = ctx.conn.transaction()?;
    record_cross(&tx, id, "worker", cross)?;
    let rev: i64 = tx.query_row(
        "SELECT coalesce(max(revision), 0) + 1 FROM doc WHERE task_id = ?1",
        params![id],
        |r| r.get(0),
    )?;
    let ev = store::add_event(
        &tx,
        id,
        writer,
        "doc_submitted",
        "worker",
        Some(&format!("r{rev} sha256 {}", &sha[..SHA_PREFIX_MIN])),
        None,
    )?;
    tx.execute(
        "INSERT INTO doc(task_id, revision, body, sha256, attempt_id, event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![id, rev, body, sha, writer, ev],
    )?;
    if let Some(p) = &design {
        crate::design::record_doc(&tx, id, tx.last_insert_rowid(), &sha, p)?;
    }
    close_approval_waits(&tx, id, &format!("superseded by r{rev}"), "sr")?;
    let in_review = derive_stage(&load(&tx, id)?) != Some(Stage::DocApproval);
    if !in_review {
        store::open_wait(
            &tx,
            id,
            "doc_approval",
            &format!("doc r{rev}"),
            writer,
            None,
            "sr",
        )?;
    }
    tx.commit()?;
    outln!("{} doc r{rev} sha256 {sha}", t.task_ref);
    match ensure_mirror(&ctx.conn, &ctx.data_dir(), id) {
        Ok((path, _)) => outln!("mirror {}", path.display()),
        Err(e) => errln!(
            "sr: warning: the doc is stored, but its mirror file could not be written: {e:#}"
        ),
    }
    if in_review {
        outln!(
            "This task has a review: the coordinator runs it before the user sees r{rev}. Ask the \
             coordinator with `orca orchestration ask`, naming r{rev} and sha256 {}, and end your turn.",
            &sha[..SHA_PREFIX_MIN]
        );
    } else {
        outln!(
            "Now ask the coordinator for approval with `orca orchestration ask`, naming r{rev} and \
             sha256 {}, and end your turn.",
            &sha[..SHA_PREFIX_MIN]
        );
    }
    Ok(())
}

fn close_approval_waits(conn: &Connection, id: i64, why: &str, actor: &str) -> Result<()> {
    let open: Vec<i64> = conn
        .prepare(
            "SELECT id FROM wait WHERE task_id = ?1 AND kind = 'doc_approval' AND closed_at IS NULL",
        )?
        .query_map(params![id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for w in open {
        store::close_wait(conn, w, why, actor)?;
    }
    Ok(())
}

// ---- list, show, diff ---------------------------------------------------------------------

fn resolve_doc_task(ctx: &Ctx, task: Option<&str>) -> Result<TaskRow> {
    let (id, _) = resolve_task(&ctx.conn, task)?;
    require_task(&ctx.conn, id)?;
    let t = load_task(&ctx.conn, id)?;
    require_doc(&t)?;
    Ok(t)
}

pub fn list(
    ctx: &mut Ctx,
    task: Option<&str>,
    all_workspaces: bool,
    json: bool,
    workspace: Option<&str>,
) -> Result<()> {
    ctx.ingest();
    if let Some(task) = task {
        return list_revisions(ctx, task, json);
    }
    let ws = if all_workspaces {
        None
    } else {
        Some(app::list_scope(&ctx.conn, workspace)?)
    };
    let ids: Vec<i64> = ctx
        .conn
        .prepare(
            "SELECT id FROM task WHERE kind = 'doc'
               AND (?1 IS NULL OR workspace_id IN (SELECT value FROM json_each(?1))) ORDER BY id",
        )?
        .query_map(params![ws], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut rows = Vec::new();
    for id in ids {
        let t = load_task(&ctx.conn, id)?;
        let facts = status::load_facts(&ctx.conn, id)?;
        let latest = doc_row(&ctx.conn, id, None)?;
        let path = mirror_path(&ctx.conn, &ctx.data_dir(), id)?;
        rows.push(serde_json::json!({
            "id": t.task_ref,
            "title": t.title,
            "status": status::derive(&facts),
            "stage": facts.stage,
            "latest_revision": latest.as_ref().map(|d| d.revision),
            "sha256": latest.as_ref().map(|d| d.sha256.clone()),
            "decision": latest.as_ref().and_then(|d| d.decision.as_ref().map(|x| x.decision.clone())),
            "review": latest.as_ref().and_then(|d| d.review.clone()),
            "path": latest.as_ref().map(|_| path.display().to_string()),
        }));
    }
    if json {
        outln!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        outln!("no doc tasks");
        return Ok(());
    }
    outln!(
        "{:<6} {:<16} {:<14} {:<5} {:<13} {:<18} TITLE",
        "ID",
        "STATUS",
        "STAGE",
        "REV",
        "SHA256",
        "DECISION"
    );
    for r in &rows {
        let text = |k: &str| r[k].as_str().unwrap_or("-").to_owned();
        let rev = r["latest_revision"]
            .as_i64()
            .map_or("-".to_owned(), |n| format!("r{n}"));
        let sha = r["sha256"].as_str().map_or("-", |s| &s[..SHA_PREFIX_MIN]);
        outln!(
            "{:<6} {:<16} {:<14} {:<5} {:<13} {:<18} {}",
            text("id"),
            text("status"),
            text("stage"),
            rev,
            sha,
            text("decision"),
            crate::design::escape(&text("title"))
        );
        if let Some(p) = r["path"].as_str() {
            outln!("       {p}");
        }
    }
    Ok(())
}

fn list_revisions(ctx: &mut Ctx, task: &str, json: bool) -> Result<()> {
    let t = resolve_doc_task(ctx, Some(task))?;
    let docs = all_docs(&ctx.conn, t.id)?;
    let path = if docs.is_empty() {
        mirror_path(&ctx.conn, &ctx.data_dir(), t.id)?
    } else {
        mirror_for_show(ctx, t.id)?
    };
    if json {
        let v = serde_json::json!({
            "task": t.task_ref,
            "title": t.title,
            "path": (!docs.is_empty()).then(|| path.display().to_string()),
            "revisions": docs,
        });
        outln!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    outln!("{} {}", t.task_ref, crate::design::escape(&t.title));
    if docs.is_empty() {
        outln!("no revisions yet");
        return Ok(());
    }
    outln!("path {}", path.display());
    for d in &docs {
        let decision = d
            .decision
            .as_ref()
            .map_or("undecided", |x| x.decision.as_str());
        outln!(
            "r{:<3} sha256 {} {}  {}  review {}",
            d.revision,
            d.sha256,
            d.submitted_at,
            decision,
            d.review.as_deref().unwrap_or("-")
        );
    }
    Ok(())
}

pub fn show(
    ctx: &mut Ctx,
    task: Option<&str>,
    rev: Option<i64>,
    summary: bool,
    json: bool,
) -> Result<()> {
    ctx.ingest();
    let t = resolve_doc_task(ctx, task)?;
    let d = doc_row(&ctx.conn, t.id, rev)?.with_context(|| match rev {
        Some(r) => format!("{} has no doc r{r}", t.task_ref),
        None => format!("{} has no doc yet", t.task_ref),
    })?;
    let latest = doc_row(&ctx.conn, t.id, None)?.map_or(d.revision, |l| l.revision);
    let path = mirror_for_show(ctx, t.id)?;
    if json {
        let mut v = serde_json::to_value(&d)?;
        v["task"] = Value::from(t.task_ref.clone());
        v["latest_revision"] = Value::from(latest);
        v["path"] = Value::from(path.display().to_string());
        if !summary {
            v["body"] = Value::from(d.body.clone());
        }
        outln!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    outln!("{} doc r{} (latest r{latest})", t.task_ref, d.revision);
    outln!("sha256    {}", d.sha256);
    outln!("submitted {}", d.submitted_at);
    outln!(
        "decision  {}",
        crate::design::escape(&decision_text(d.decision.as_ref()))
    );
    if t.review {
        outln!(
            "review    {}",
            d.review.as_deref().unwrap_or("not reviewed")
        );
    }
    if d.revision == latest {
        outln!("path      {}", path.display());
    } else {
        outln!("path      {} (holds the latest, r{latest})", path.display());
    }
    if !summary {
        outln!(
            "\n----- doc r{} -----\n{}",
            d.revision,
            crate::design::escape(d.body.trim_end())
        );
    }
    Ok(())
}

fn unified_diff(a: &DocRow, b: &DocRow) -> Result<String> {
    crate::git::unified_diff(
        &format!("r{}.md", a.revision),
        &a.body,
        &format!("r{}.md", b.revision),
        &b.body,
    )
}

pub fn diff(ctx: &mut Ctx, task: Option<&str>, from: i64, to: Option<i64>) -> Result<()> {
    ctx.ingest();
    let t = resolve_doc_task(ctx, task)?;
    let a = doc_row(&ctx.conn, t.id, Some(from))?
        .with_context(|| format!("{} has no doc r{from}", t.task_ref))?;
    let b = doc_row(&ctx.conn, t.id, to)?.with_context(|| match to {
        Some(r) => format!("{} has no doc r{r}", t.task_ref),
        None => format!("{} has no doc yet", t.task_ref),
    })?;
    let d = unified_diff(&a, &b)?;
    if d.is_empty() {
        outln!(
            "{} doc r{} and r{} are identical",
            t.task_ref,
            a.revision,
            b.revision
        );
    } else {
        outln!("{}", crate::design::escape(d.trim_end()));
    }
    Ok(())
}

// ---- decisions ----------------------------------------------------------------------------

pub struct Decide<'a> {
    pub task: &'a str,
    pub rev: i64,
    pub sha: &'a str,
    pub approve: bool,
    pub note: Option<&'a str>,
    pub skip_review: bool,
    pub confirm: Option<&'a str>,
}

pub fn decide(ctx: &mut Ctx, a: Decide<'_>) -> Result<()> {
    let fresh = ctx.try_ingest();
    let action = if a.approve {
        "doc approve"
    } else {
        "doc request-changes"
    };
    if let Some(why) = worker_context(&ctx.conn)? {
        bail!(
            "refusing `{action}`: {why}. Doc decisions are the user's, recorded by the \
             Director from its own workspace; a worker never decides its own doc"
        );
    }
    let id = store::parse_task_id(a.task)?;
    require_task(&ctx.conn, id)?;
    let cross = check_workspace(
        ctx,
        id,
        &CrossWorkspace {
            action,
            confirm: a.confirm,
            implicit: false,
            owner: Owner::Guard,
        },
    )?;
    let rerun = app::rerun_workspace(&ctx.conn, id, &cross)?;
    let t = load_task(&ctx.conn, id)?;
    require_doc(&t)?;
    require_open(&ctx.conn, &t)?;
    let d = doc_row(&ctx.conn, id, None)?
        .with_context(|| format!("{} has no doc to decide", t.task_ref))?;
    let rev = a.rev;
    if rev != d.revision {
        bail!(
            "{} doc r{rev} is not the latest revision (r{}); show the user r{} first",
            t.task_ref,
            d.revision,
            d.revision
        );
    }
    let sha = a.sha.trim().to_ascii_lowercase();
    if sha.len() < SHA_PREFIX_MIN || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("--sha needs at least {SHA_PREFIX_MIN} hex characters of the doc's sha256");
    }
    if !d.sha256.starts_with(&sha) {
        bail!(
            "--sha {sha} does not match {} doc r{rev} (sha256 {}); the user has not seen this text",
            t.task_ref,
            d.sha256
        );
    }
    if let Some(x) = &d.decision {
        bail!(
            "{} doc r{rev} is already decided: {}",
            t.task_ref,
            x.decision
        );
    }
    let note = a.note.map(str::trim).filter(|n| !n.is_empty());
    let item_pin = format!("r{rev} {}", &d.sha256[..SHA_PREFIX_MIN]);
    crate::needs::guard(
        &ctx.conn,
        id,
        crate::needs::Kind::Doc,
        0,
        &item_pin,
        a.approve,
    )?;
    if !a.approve && note.is_none() {
        bail!("say which changes the user wants");
    }
    if a.skip_review && !t.review {
        bail!(
            "--skip-review is for a doc task created with --review; {} has no review",
            t.task_ref
        );
    }
    if a.approve && t.review && !a.skip_review && !load(&ctx.conn, id)?.passed() {
        bail!(
            "{} has a review that has not passed; `sr task advance {}` runs it (`sr task show {}` \
             says where it stands). To approve without it, rerun with --skip-review",
            t.task_ref,
            t.task_ref,
            t.task_ref
        );
    }
    if let Some((_, msg)) = open_question_after(&ctx.conn, d.attempt_id, d.event_id)? {
        crate::bind::checked_reply_run(ctx, &t, d.attempt_id, &msg)?;
    }
    let short = &d.sha256[..SHA_PREFIX_MIN];
    let (kind, decision) = if a.approve {
        ("doc_approved", "approved")
    } else {
        ("doc_changes_requested", "changes_requested")
    };
    let tx = ctx.conn.transaction()?;
    record_cross(&tx, id, "coordinator", cross)?;
    let mut body = match note {
        Some(n) => format!("r{rev} sha256 {short}: {n}"),
        None => format!("r{rev} sha256 {short}"),
    };
    if a.approve && a.skip_review {
        body.push_str(" (review skipped by the Director)");
    }
    let ev = store::add_event(&tx, id, None, kind, "coordinator", Some(&body), None)?;
    tx.execute(
        "INSERT INTO doc_decision(doc_id, decision, note, actor, event_id)
         VALUES (?1, ?2, ?3, 'coordinator', ?4)",
        params![d.id, decision, note, ev],
    )?;
    crate::needs::settle(
        &tx,
        id,
        crate::needs::Kind::Doc,
        0,
        &item_pin,
        if a.approve { "approve" } else { "changes" },
        None,
    )?;
    close_approval_waits(&tx, id, &format!("r{rev} {decision}"), "coordinator")?;
    // The writer's open question is the approval's answer; it closes with the task only after.
    let done_body = format!("doc r{rev} sha256 {short} approved");
    if a.approve {
        store::insert_event(&tx, id, None, "done", "coordinator", Some(&done_body), None)?;
    }
    tx.commit()?;
    outln!("{} doc r{rev} {}", t.task_ref, decision.replace('_', " "));

    let text = if a.approve {
        format!(
            "Doc revision {rev} (sha256 {short}) approved by the user. Your doc task is \
             complete: change nothing, send worker_done with --outcome succeeded now."
        )
    } else {
        format!(
            "Doc revision {rev} (sha256 {short}): the user requested changes. Revise the doc and \
             resubmit it with \"sr doc submit\", then ask again. Requested changes: {}",
            note.unwrap_or("")
        )
    };
    let relayed = relay(ctx, &t, &d, &text);
    if a.approve {
        // The task is done, so no question of it stays open, whatever the relay did.
        let held = store::close_open_questions(&ctx.conn, id, "coordinator", "done", None)?;
        store::print_held(&held);
    }
    let writer_waiting = relayed?;
    if !a.approve {
        if !writer_waiting {
            outln!(
                "No writer is waiting on this doc; `sr task start {}` restarts one to revise it.",
                t.task_ref
            );
        }
        return Ok(());
    }
    close_out(ctx, &t, fresh, rev, rerun)
}

/// Relays `text` as the answer to the writer's open question about `d`. A failure is a warning
/// that says the writer was not told and the Orca command that tells it. Returns whether a
/// question was open.
fn relay(ctx: &mut Ctx, t: &TaskRow, d: &DocRow, text: &str) -> Result<bool> {
    let Some((qid, msg)) = open_question_after(&ctx.conn, d.attempt_id, d.event_id)? else {
        return Ok(false);
    };
    let mut cmd = vec![
        "orchestration",
        "reply",
        "--id",
        msg.as_str(),
        "--body",
        text,
        "--json",
    ];
    let run = crate::bind::reply_run(&ctx.conn, &msg, d.attempt_id, t.ws_run.as_deref())?;
    if let Some(r) = run.as_deref() {
        cmd.extend(["--run", r]);
    }
    match ctx.orca.run(&cmd) {
        Ok(_) => {
            store::record_answer(&ctx.conn, qid, text, "coordinator")?;
            outln!("relayed to the writer as the answer to Q-{qid}");
            Ok(true)
        }
        Err(e) => {
            let run_flag = run
                .map(|r| format!(" --run {}", shell_quote(&r)))
                .unwrap_or_default();
            errln!(
                "sr: warning: the decision is recorded and Q-{qid} is closed with the task, but \
                 relaying it to the writer failed: {e:#}\nThe writer was not told. If it still \
                 runs, tell it with: orca orchestration reply --id {}{run_flag} --body {}",
                shell_quote(&msg),
                shell_quote(text)
            );
            Ok(true)
        }
    }
}

/// After an approval: the mirror path and cleanup. The writer is usually still running, so the
/// worktree stays until its worker_done and `sr task cleanup`.
fn close_out(
    ctx: &mut Ctx,
    t: &TaskRow,
    fresh: bool,
    rev: i64,
    rerun_workspace: Option<String>,
) -> Result<()> {
    let id = t.id;
    match ensure_mirror(&ctx.conn, &ctx.data_dir(), id) {
        Ok((path, _)) => outln!("mirror {}", path.display()),
        Err(e) => errln!("sr: warning: could not restore the doc mirror: {e:#}"),
    }
    let report = cleanup::run(
        &ctx.conn,
        &ctx.orca,
        id,
        &cleanup::Options {
            keep_worktree: false,
            orca_state_fresh: fresh,
            worker_ended: false,
            rerun_workspace: rerun_workspace.clone(),
            deadline: None,
            to_stderr: false,
            expect_tip: None,
            scan: Default::default(),
            remote_layers: false,
            stack_task: false,
        },
    );
    crate::watch::on_done(ctx, &[id]);
    if !report.failed.is_empty() {
        bail!(
            "{} is done (doc r{rev} approved), but cleanup failed at {}; {}",
            t.task_ref,
            report.failed.join(", "),
            report.next_step(&format!(
                "sr task cleanup {}{}",
                t.task_ref,
                app::rerun_flag(&rerun_workspace)
            ))
        );
    }
    let facts = status::load_facts(&ctx.conn, id)?;
    if facts.attempts.iter().any(AttemptFacts::is_running) {
        outln!(
            "The writer is still running, so its worktree stays: run `sr task cleanup {}{}` \
             after the writer's worker_done.",
            t.task_ref,
            app::rerun_flag(&rerun_workspace)
        );
    }
    Ok(())
}

// ---- optional review ----------------------------------------------------------------------

/// Refuses `sr task advance` on a doc task that has no review to run.
pub(crate) fn check_can_advance(t: &TaskRow) -> Result<()> {
    if !t.review {
        bail!(
            "{} is a doc task without --review, so it has no step to advance; `sr doc show {}` \
             shows the doc to relay to the user",
            t.task_ref,
            t.task_ref
        );
    }
    Ok(())
}

pub(crate) fn advance(
    ctx: &mut Ctx,
    t: &TaskRow,
    agent: &str,
    allow_another_round: bool,
    ov: &Overrides,
) -> Result<()> {
    let mut facts = load(&ctx.conn, t.id)?;
    let mut stage = derive_stage(&facts);
    if allow_another_round {
        if !matches!(stage, Some(Stage::StuckRoundLimit | Stage::StuckNoVerdict)) {
            bail!(
                "--allow-another-round is only for a task at its round limit; {} is at stage {}",
                t.task_ref,
                stage.map_or("-", Stage::as_str)
            );
        }
        let at = stage.context("internal: no stage")?;
        let answers = (facts.capped_rules && at == Stage::StuckRoundLimit)
            .then(|| (Scope::Build, facts.failures()));
        rounds::record_user(&ctx.conn, t.id, at, rounds::Allowed::Round, answers)?;
        facts = load(&ctx.conn, t.id)?;
        stage = derive_stage(&facts);
    }
    let Some(stage) = stage else {
        bail!(
            "{} has no step to advance ({}); `sr task start {}` starts or retries its writer",
            t.task_ref,
            status::task_status(&ctx.conn, t.id)?,
            t.task_ref
        );
    };
    match stage {
        Stage::AwaitingReview | Stage::ReviewIncomplete => {
            start_reviewer(ctx, t, &facts, agent, ov)
        }
        Stage::ReviewFailed => send_findings(ctx, t, agent, ov),
        Stage::StuckRoundLimit | Stage::StuckNoVerdict => bail!(
            "{} is at its limit ({}). Show the user the findings history (`sr task show {}`) \
             and ask; if they want another round, rerun with --allow-another-round",
            t.task_ref,
            stage.label(),
            t.task_ref
        ),
        other => bail!(
            "nothing to advance: {} is at stage {other}. {}",
            t.task_ref,
            next_action(&ctx.conn, t, other)?
        ),
    }
}

/// The last review verdict of the task: `(revision reviewed, attempt id)`.
fn last_verdict(conn: &Connection, task_id: i64) -> Result<Option<(i64, i64)>> {
    Ok(conn
        .query_row(
            "SELECT d.revision, v.attempt_id FROM doc_verdict v JOIN doc d ON d.id = v.doc_id
             WHERE v.task_id = ?1 ORDER BY v.id DESC LIMIT 1",
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

fn verdict_findings(conn: &Connection, attempt_id: i64, prior: bool) -> Result<String> {
    let (body, rev): (String, i64) = conn.query_row(
        "SELECT v.body, d.revision FROM doc_verdict v JOIN doc d ON d.id = v.doc_id
         WHERE v.attempt_id = ?1",
        params![attempt_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let report = ReviewReport::from_stored(&body)?;
    Ok(flow::review_findings(
        &report,
        &format!("Review of doc r{rev}"),
        prior,
    ))
}

fn start_reviewer(
    ctx: &mut Ctx,
    t: &TaskRow,
    facts: &DocFacts,
    agent: &str,
    ov: &Overrides,
) -> Result<()> {
    let worktree = t.worktree()?.to_owned();
    let run_id = t.run_id()?.to_owned();
    let doc = doc_row(&ctx.conn, t.id, None)?.context("internal: no doc to review")?;
    if let Some(why) = worktree_problem(t, start_sha(&ctx.conn, t.id)?.as_deref())? {
        bail!(
            "{}'s worktree carries work ({why}); a doc worker's changes are an error to report, \
             not something to review",
            t.task_ref
        );
    }
    let loose = flow::loose_snapshot(&ctx.conn, t.id, &worktree)?;
    let head = flow::task_head(&ctx.conn, t.id, &worktree)?;
    let prior = last_verdict(&ctx.conn, t.id)?.filter(|(rev, _)| *rev < doc.revision);
    let role = if prior.is_some() {
        ConfigRole::ReReview
    } else {
        ConfigRole::Reviewer
    };
    let cfg = config::load()?;
    let setting = ov.apply(cfg.role(role))?;
    let rules = lean::rules(&cfg.lean)?;
    let round = facts.verdicts().count() + 1;
    let info = t.info(&worktree, rules.as_deref());
    let doc_info = spec::DocInfo {
        rev: doc.revision,
        sha: &doc.sha256,
        body: &doc.body,
    };
    let spec_text = match prior {
        Some((from, attempt)) => {
            let findings = verdict_findings(&ctx.conn, attempt, true)?;
            spec::render_doc_re_reviewer(&info, round, &findings, from, &doc_info)?
        }
        None => spec::render_doc_reviewer(&info, &doc_info, round)?,
    };
    let path = app::write_spec(&ctx.data_dir(), &t.task_ref, &spec_text)?;
    let started = app::dispatch_worker(
        ctx,
        &Dispatch {
            task_id: t.id,
            run_as: RunAs::setting(&setting),
            worktree: &worktree,
            run_id: &run_id,
            role: Role::Reviewer,
            spec_path: Some(&path),
            task_title: format!("{}: review doc r{}", t.task_ref, doc.revision),
            retry: None,
            placement: Placement::Agent {
                agent,
                keep_open: false,
            },
            plan_id: None,
            doc_id: Some(doc.id),
            base_sha: None,
            base_pin: None,
            head_sha: Some(&head),
            untracked_at_start: Some(&loose),
            decision_snapshot_id: None,
        },
    )?;
    outln!(
        "{} review round {round} of doc r{} started ({} on {} effort {}): {}",
        t.task_ref,
        doc.revision,
        role,
        setting.model,
        setting.effort,
        started.dispatch_id
    );
    outln!("lean      {}", started.lean);
    outln!("hooks     {}", started.hooks);
    Ok(())
}

/// Hands a failed review's blocking findings to the writer: as the answer to its open
/// question, or to a fresh writer when none runs.
fn send_findings(ctx: &mut Ctx, t: &TaskRow, agent: &str, ov: &Overrides) -> Result<()> {
    let doc = doc_row(&ctx.conn, t.id, None)?.context("internal: no doc")?;
    let (_, attempt) = last_verdict(&ctx.conn, t.id)?.context("internal: no verdict to send")?;
    let findings = verdict_findings(&ctx.conn, attempt, false)?;
    let short = &doc.sha256[..SHA_PREFIX_MIN];
    if let Some((qid, msg)) = open_question_after(&ctx.conn, doc.attempt_id, doc.event_id)? {
        let text = format!(
            "Doc revision {} (sha256 {short}) failed review. Revise it to fix only the findings \
             below, resubmit with \"sr doc submit\", then ask again.\n\n{findings}",
            doc.revision
        );
        let run = crate::bind::checked_reply_run(ctx, t, doc.attempt_id, &msg)?;
        let mut cmd = vec![
            "orchestration",
            "reply",
            "--id",
            msg.as_str(),
            "--body",
            text.as_str(),
            "--json",
        ];
        if let Some(r) = run.as_deref() {
            cmd.extend(["--run", r]);
        }
        ctx.orca.run(&cmd)?;
        store::record_answer(&ctx.conn, qid, &text, "coordinator")?;
        store::add_event(
            &ctx.conn,
            t.id,
            doc.attempt_id,
            "findings_sent",
            "sr",
            Some(&format!(
                "review findings of r{} sent as the answer to Q-{qid}",
                doc.revision
            )),
            None,
        )?;
        outln!(
            "{} review findings sent to the writer as the answer to Q-{qid}",
            t.task_ref
        );
        return Ok(());
    }
    if load(&ctx.conn, t.id)?.writer_running() {
        bail!(
            "{}'s writer is running but has no open question about r{}; wait for it to ask, \
             then run `sr task advance {}` again",
            t.task_ref,
            doc.revision,
            t.task_ref
        );
    }
    let started = start_writer(ctx, t, agent, ov, &findings)?;
    store::add_event(
        &ctx.conn,
        t.id,
        Some(started.attempt_id),
        "findings_sent",
        "sr",
        Some(&format!(
            "review findings of r{} sent to a fresh writer {}",
            doc.revision, started.dispatch_id
        )),
        None,
    )?;
    outln!(
        "{} review findings sent to a fresh writer: {}",
        t.task_ref,
        started.dispatch_id
    );
    outln!("lean      {}", started.lean);
    outln!("hooks     {}", started.hooks);
    Ok(())
}

/// Starts a doc writer in the task's existing worktree on the planner role.
fn start_writer(
    ctx: &mut Ctx,
    t: &TaskRow,
    agent: &str,
    ov: &Overrides,
    findings: &str,
) -> Result<app::Started> {
    let worktree = t.worktree()?.to_owned();
    let run_id = t.run_id()?.to_owned();
    let cfg = config::load()?;
    let setting = ov.apply(cfg.role(ConfigRole::Planner))?;
    let rules = lean::rules(&cfg.lean)?;
    let design = crate::design::writer_info(&ctx.conn, t.id)?;
    let text = spec::render_doc_writer(
        &t.info(&worktree, rules.as_deref()),
        findings,
        design
            .as_ref()
            .map(|r| spec::DesignDocInfo {
                revises: r.as_deref(),
            })
            .as_ref(),
    )?;
    let path = app::write_spec(&ctx.data_dir(), &t.task_ref, &text)?;
    app::dispatch_worker(
        ctx,
        &Dispatch {
            task_id: t.id,
            run_as: RunAs::setting(&setting),
            worktree: &worktree,
            run_id: &run_id,
            role: Role::Builder,
            spec_path: Some(&path),
            task_title: format!("{}: doc {}", t.task_ref, t.title),
            retry: None,
            placement: Placement::Agent {
                agent,
                keep_open: false,
            },
            plan_id: None,
            doc_id: None,
            base_sha: None,
            base_pin: None,
            head_sha: None,
            untracked_at_start: None,
            decision_snapshot_id: None,
        },
    )
}

// ---- review verdicts ----------------------------------------------------------------------

fn attempt_open_for_verdict(conn: &Connection, aid: i64, dispatch: &str) -> Result<()> {
    let (exists, rejected): (bool, bool) = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM doc_verdict WHERE attempt_id = ?1),
                EXISTS(SELECT 1 FROM task_event WHERE attempt_id = ?1 AND kind = 'verdict_rejected')",
        params![aid],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if exists {
        bail!("dispatch {dispatch} already submitted its verdict");
    }
    if rejected {
        bail!(
            "dispatch {dispatch} had a verdict rejected, so this review attempt has ended \
             without a verdict; report with worker_done and `sr task advance` starts a fresh \
             reviewer"
        );
    }
    Ok(())
}

/// `sr review submit` for a doc reviewer's attempt.
pub fn verdict_submit(ctx: &mut Ctx, role: Role, dispatch: &str, file: &Path) -> Result<()> {
    type Row = (
        i64,
        i64,
        Option<String>,
        Option<i64>,
        Option<String>,
        AttemptFacts,
    );
    let (aid, task_id, arole, doc_id, head_sha, facts): Row = ctx.conn.query_row(
        "SELECT a.id, a.task_id, a.role, a.doc_id, a.head_sha, a.outcome, a.orca_state, a.liveness
         FROM attempt a WHERE a.orca_dispatch_id = ?1",
        params![dispatch],
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                AttemptFacts::from_columns(r, 5)?,
            ))
        },
    )?;
    if role != Role::Reviewer {
        bail!("T-{task_id} is a doc task: it has no validation gate, only a review");
    }
    if arole.as_deref() != Some("reviewer") {
        bail!("dispatch {dispatch} is not a reviewer; only the doc reviewer may submit a review");
    }
    if let Ok((here, _)) = resolve_task(&ctx.conn, None)
        && here != task_id
    {
        bail!("dispatch {dispatch} belongs to T-{task_id}, not T-{here}");
    }
    if !facts.is_running() {
        bail!("dispatch {dispatch} has already ended; submit the verdict before worker_done");
    }
    attempt_open_for_verdict(&ctx.conn, aid, dispatch)?;
    let (doc_id, head_sha) = doc_id
        .zip(head_sha)
        .context("internal: this attempt has no doc or commit to judge")?;
    let t = load_task(&ctx.conn, task_id)?;
    require_open(&ctx.conn, &t)?;
    let current = doc_row(&ctx.conn, task_id, None)?.context("internal: no doc")?;
    if current.id != doc_id {
        bail!(
            "{} doc changed since this review started (now r{}); this verdict is void",
            t.task_ref,
            current.revision
        );
    }
    let raw = read_input(file, pipeline::MAX_REPORT_BYTES, "report")?;
    let report = pipeline::parse_review(&raw)?;
    pipeline::check_plan_rows(&report, None)?;
    pipeline::check_decision_rows(&report, None)?;
    let pass = report.pass();
    let mut summary = format!(
        "{}: {}",
        if pass { "pass" } else { "fail" },
        report.counts_line()
    );
    let body = serde_json::to_string(&report)?;
    let worktree = t.worktree()?.to_owned();

    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    attempt_open_for_verdict(&tx, aid, dispatch)?;
    let latest = doc_row(&tx, task_id, None)?.context("internal: no doc")?;
    if latest.id != doc_id {
        bail!(
            "{} doc changed since this review started (now r{}); this verdict is void",
            t.task_ref,
            latest.revision
        );
    }
    let decided: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM doc_decision WHERE doc_id = ?1)",
        params![doc_id],
        |r| r.get(0),
    )?;
    if decided {
        bail!(
            "{} doc r{} was already decided; this verdict is void",
            t.task_ref,
            latest.revision
        );
    }
    match flow::judged_state(&tx, t.id, &worktree, &head_sha)? {
        flow::JudgedState::Same => {}
        flow::JudgedState::Moved(why) => {
            store::add_event(
                &tx,
                task_id,
                Some(aid),
                "verdict_rejected",
                "sr",
                Some(&format!("review verdict from {dispatch} rejected: {why}")),
                None,
            )?;
            tx.commit()?;
            bail!(
                "verdict rejected: {why}. A reviewer never changes the worktree; this review \
                 attempt has ended without a verdict, so report with worker_done"
            );
        }
        flow::JudgedState::Changed(c) => {
            let msg = flow::refuse_verdict(
                &tx,
                &flow::Judged {
                    task_id,
                    attempt_id: aid,
                    dispatch,
                    role: Role::Reviewer,
                    worktree: &worktree,
                    head_sha: &head_sha,
                },
                &c,
            )?;
            tx.commit()?;
            bail!("{msg}");
        }
    }
    summary.push_str(&flow::new_untracked_note(&tx, aid, &worktree, "review")?);
    summary.push_str(&flow::refusal_note(&tx, aid)?);
    let ev = store::add_event(
        &tx,
        task_id,
        Some(aid),
        "review_verdict",
        "worker",
        Some(&format!("r{}: {summary}", latest.revision)),
        None,
    )?;
    tx.execute(
        "INSERT INTO doc_verdict(task_id, attempt_id, doc_id, result, body, event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            task_id,
            aid,
            doc_id,
            if pass { "pass" } else { "fail" },
            body,
            ev
        ],
    )?;
    if pass {
        close_approval_waits(&tx, task_id, "superseded by the passed review", "sr")?;
        store::open_wait(
            &tx,
            task_id,
            "doc_approval",
            &format!("doc r{}", latest.revision),
            latest.attempt_id,
            None,
            "sr",
        )?;
    }
    tx.commit()?;
    outln!("{} review verdict recorded: {summary}", t.task_ref);
    outln!("Now report with `orca orchestration send --type worker_done`.");
    Ok(())
}

// ---- show ---------------------------------------------------------------------------------

/// What to do next at `stage`, for `sr task show`.
pub(crate) fn next_action(conn: &Connection, t: &TaskRow, stage: Stage) -> Result<String> {
    let r = &t.task_ref;
    Ok(match stage {
        Stage::Writing => "the doc writer is writing".to_owned(),
        Stage::DocApproval => {
            let d = doc_row(conn, t.id, None)?.context("internal: no doc")?;
            let s = &d.sha256[..SHA_PREFIX_MIN];
            format!(
                "show the user `sr doc show {r} --summary` (r{} sha256 {s}) and its text, then \
                 `sr doc approve {r} --rev {} --sha {s}` or `sr doc request-changes {r} --rev {} \
                 --sha {s} \"<changes>\"`",
                d.revision, d.revision, d.revision
            )
        }
        Stage::DocChanges => format!("`sr task start {r}` restarts the writer to revise the doc"),
        Stage::StuckNoDoc => format!(
            "the writer finished without a doc; `sr task start {r}` restarts it to write one"
        ),
        Stage::AwaitingReview => format!("`sr task advance {r}` starts the review"),
        Stage::Reviewing => "the reviewer is reviewing".to_owned(),
        Stage::ReviewFailed => {
            format!("`sr task advance {r}` sends the review findings to the writer")
        }
        Stage::ReviewIncomplete => format!(
            "the last reviewer ended without a verdict; `sr task advance {r}` starts a fresh one"
        ),
        Stage::StuckRoundLimit | Stage::StuckNoVerdict => format!(
            "show the user the findings history and ask; `sr task advance {r} --allow-another-round` \
             if they want another round, else cancel"
        ),
        other => format!("stage {other}"),
    })
}

#[derive(Debug, Serialize)]
pub struct DocView {
    pub stage: Option<Stage>,
    pub next: String,
    pub review: bool,
    pub failed_rounds: usize,
    pub max_failed_rounds: usize,
    /// The lifetime count and the user's answers; `None` under the old flow.
    pub rounds: Option<rounds::RoundsView>,
    pub latest: Option<DocRow>,
    pub path: Option<String>,
}

/// The doc block of `sr task show`; `None` for other kinds.
pub fn view(conn: &Connection, data_dir: &Path, id: i64) -> Result<Option<DocView>> {
    let t = load_task(conn, id)?;
    if t.kind != "doc" {
        return Ok(None);
    }
    let st = status::task_status(conn, id)?;
    let closed = matches!(st, Status::Done | Status::Canceled);
    let facts = load(conn, id)?;
    let stage = (!closed).then(|| derive_stage(&facts)).flatten();
    let next = match stage {
        Some(s) => next_action(conn, &t, s)?,
        None if closed => format!("none; {} is {st}", t.task_ref),
        None => format!("`sr task start {}` starts the writer", t.task_ref),
    };
    let latest = doc_row(conn, id, None)?;
    let path = latest
        .as_ref()
        .map(|_| mirror_path(conn, data_dir, id).map(|p| p.display().to_string()))
        .transpose()?;
    let rounds = facts
        .capped_rules
        .then(|| -> Result<_> {
            Ok(rounds::RoundsView {
                plan_reviews: 0,
                code_and_validation: facts.failures().len(),
                cap: HARD_ROUND_CAP,
                plan_limit: HARD_ROUND_CAP,
                plan_converging: None,
                decisions: rounds::decisions(conn, id)?,
            })
        })
        .transpose()?;
    Ok(Some(DocView {
        rounds,
        stage,
        next,
        review: facts.review,
        failed_rounds: facts.failed_rounds(),
        max_failed_rounds: facts.max_failed_rounds,
        latest,
        path,
    }))
}

pub fn print_view(v: &DocView) {
    outln!(
        "\ndoc        stage {}{}",
        v.stage.map_or("-", Stage::as_str),
        if v.review {
            format!(
                "  review rounds failed {}/{}",
                v.failed_rounds, v.max_failed_rounds
            )
        } else {
            String::new()
        }
    );
    if let Some(r) = &v.rounds {
        outln!(
            "rounds     doc reviews {} of {}",
            r.code_and_validation,
            r.cap
        );
    }
    outln!("next       {}", v.next);
    if let Some(d) = &v.latest {
        outln!(
            "latest     r{} sha256 {} - {}",
            d.revision,
            d.sha256,
            crate::design::escape(&decision_text(d.decision.as_ref()))
        );
    }
    if let Some(p) = &v.path {
        outln!("mirror     {p}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn running() -> AttemptFacts {
        AttemptFacts {
            orca_state: Some("ready".into()),
            liveness: Some("live".into()),
            ..Default::default()
        }
    }

    fn ended(outcome: &str) -> AttemptFacts {
        AttemptFacts {
            outcome: Some(outcome.into()),
            orca_state: Some(outcome.into()),
            liveness: Some("exited".into()),
            ..Default::default()
        }
    }

    fn writer(start: i64, facts: AttemptFacts) -> AttemptRow {
        AttemptRow {
            id: start,
            reviewer: false,
            start_event: start,
            facts,
            verdict: None,
        }
    }

    fn reviewer(start: i64, facts: AttemptFacts, verdict: Option<(bool, i64, i64)>) -> AttemptRow {
        AttemptRow {
            id: start,
            reviewer: true,
            start_event: start,
            facts,
            verdict: verdict.map(|(pass, doc_id, event_id)| VerdictFacts {
                pass,
                doc_id,
                event_id,
            }),
        }
    }

    fn doc(id: i64, event: i64, decision: Option<(bool, i64)>) -> RevFacts {
        RevFacts {
            id,
            revision: id,
            event_id: event,
            decision,
        }
    }

    fn facts(review: bool, docs: Vec<RevFacts>, attempts: Vec<AttemptRow>) -> DocFacts {
        DocFacts {
            review,
            docs,
            attempts,
            last_override: None,
            findings_sent: Vec::new(),
            max_failed_rounds: 2,
            capped_rules: false,
            answered: Vec::new(),
        }
    }

    #[test]
    fn stages_without_a_review() {
        assert_eq!(derive_stage(&facts(false, vec![], vec![])), None);
        assert_eq!(
            derive_stage(&facts(false, vec![], vec![writer(1, running())])),
            Some(Stage::Writing)
        );
        assert_eq!(
            derive_stage(&facts(false, vec![], vec![writer(1, ended("succeeded"))])),
            Some(Stage::StuckNoDoc)
        );
        assert_eq!(
            derive_stage(&facts(false, vec![], vec![writer(1, ended("failed"))])),
            None
        );
        let one = vec![doc(1, 5, None)];
        assert_eq!(
            derive_stage(&facts(false, one.clone(), vec![writer(1, running())])),
            Some(Stage::DocApproval)
        );
        let asked = vec![doc(1, 5, Some((false, 7)))];
        assert_eq!(
            derive_stage(&facts(false, asked.clone(), vec![writer(1, running())])),
            Some(Stage::Writing)
        );
        assert_eq!(
            derive_stage(&facts(false, asked, vec![writer(1, ended("succeeded"))])),
            Some(Stage::DocChanges)
        );
        let approved = vec![doc(1, 5, Some((true, 7)))];
        assert_eq!(derive_stage(&facts(false, approved, vec![])), None);
    }

    #[test]
    fn review_stages_follow_verdicts_and_revisions() {
        let w = writer(1, running());
        let docs = vec![doc(1, 5, None)];
        assert_eq!(
            derive_stage(&facts(true, docs.clone(), vec![w.clone()])),
            Some(Stage::AwaitingReview)
        );
        let mut rv = reviewer(10, running(), None);
        assert_eq!(
            derive_stage(&facts(true, docs.clone(), vec![w.clone(), rv.clone()])),
            Some(Stage::Reviewing)
        );
        rv.facts = ended("succeeded");
        assert_eq!(
            derive_stage(&facts(true, docs.clone(), vec![w.clone(), rv.clone()])),
            Some(Stage::ReviewIncomplete)
        );
        rv.verdict = Some(VerdictFacts {
            pass: false,
            doc_id: 1,
            event_id: 12,
        });
        assert_eq!(
            derive_stage(&facts(true, docs.clone(), vec![w.clone(), rv.clone()])),
            Some(Stage::ReviewFailed)
        );
        // Findings handed to the running writer: it is revising.
        let mut f = facts(true, docs.clone(), vec![w.clone(), rv.clone()]);
        f.findings_sent = vec![13];
        assert_eq!(derive_stage(&f), Some(Stage::Writing));
        // A fresh writer started after the verdict is revising too.
        let fresh = writer(14, running());
        let old = writer(1, ended("succeeded"));
        assert_eq!(
            derive_stage(&facts(true, docs, vec![old, rv.clone(), fresh])),
            Some(Stage::Writing)
        );
        // r2 submitted after the failed review of r1: a re-review is due.
        let docs2 = vec![doc(1, 5, None), doc(2, 15, None)];
        assert_eq!(
            derive_stage(&facts(true, docs2.clone(), vec![w.clone(), rv.clone()])),
            Some(Stage::AwaitingReview)
        );
        // A pass anywhere on the task ends reviews: r2 goes straight to the user.
        let mut passed = reviewer(20, ended("succeeded"), Some((true, 2, 22)));
        passed.verdict.as_mut().unwrap().doc_id = 2;
        assert_eq!(
            derive_stage(&facts(true, docs2, vec![w, rv, passed])),
            Some(Stage::DocApproval)
        );
    }

    #[test]
    fn review_limits_stick() {
        let docs = vec![doc(1, 5, None), doc(2, 20, None)];
        let w = writer(1, running());
        let fail =
            |start, doc_id, ev| reviewer(start, ended("succeeded"), Some((false, doc_id, ev)));
        let f = facts(
            true,
            docs.clone(),
            vec![w.clone(), fail(10, 1, 11), fail(21, 2, 22)],
        );
        assert_eq!(derive_stage(&f), Some(Stage::StuckRoundLimit));
        let mut f = f;
        f.last_override = Some(30);
        assert_eq!(derive_stage(&f), Some(Stage::ReviewFailed));
        let none = |start| reviewer(start, ended("failed"), None);
        let f = facts(true, docs, vec![w, none(10), none(11), none(12)]);
        assert_eq!(derive_stage(&f), Some(Stage::StuckNoVerdict));
    }

    #[test]
    fn slugs_cut_clean_and_default() {
        assert_eq!(slug("Spec: the Phase 6 plan!"), "spec-the-phase-6-plan");
        assert_eq!(slug("  ..  "), "doc");
        assert_eq!(slug("Überschrift ✨"), "berschrift");
        assert_eq!(slug("../../etc/passwd"), "etc-passwd");
        let long = slug(&"abc def ".repeat(30));
        assert!(long.len() <= SLUG_MAX && !long.ends_with('-'), "{long}");
    }

    #[test]
    fn repos_sharing_a_basename_get_their_own_folder() {
        let conn = db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/a/api', 'main'), ('/b/api', 'main'),
                                                          ('/c/Web App', 'main'), ('/', 'main');",
        )
        .unwrap();
        assert_eq!(repo_dir(&conn, 1).unwrap(), "api");
        assert_eq!(repo_dir(&conn, 2).unwrap(), "api-2");
        assert_eq!(repo_dir(&conn, 3).unwrap(), "web-app");
        assert_eq!(repo_dir(&conn, 4).unwrap(), "repo");
    }

    #[test]
    fn the_mirror_replaces_a_symlink_and_never_follows_it() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        let target = dir.path().join("docs/repo/T-1-x.md");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&victim, &target).unwrap();
        write_mirror(&target, "body\n").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "body\n");
        assert!(
            !std::fs::symlink_metadata(&target)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(mirror_matches(&target, &sha256::hex(b"body\n")));
        assert!(!mirror_matches(&target, &sha256::hex(b"other")));
    }

    #[test]
    fn shell_quoted_relay_survives_quotes() {
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
    }
}
