//! `sr stack ready`: marks a design stack's draft PRs ready, on the user's yes, once the
//! whole-design check passed on the assembly they hold; and turns them back to draft (D-44).
//!
//! usage: `sr stack ready <name>`, then `sr stack ready <name> --sha <hex>`; `--undo` turns back.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, params};

use crate::app::Ctx;
use crate::check::{self, ReadyDesign};
use crate::design::Revisions;
use crate::done::{self, PullFull};
use crate::push::{self, GhRepo, PlanLayer, PushRow};
use crate::stack::{self, Stack};
use crate::{assemble, db, decisions, sha256, store};

const SHA_MIN: usize = 12;
const WORDS_MAX: usize = 2000;

// ---- one PR as GitHub shows it ----------------------------------------------------------------

/// A PR as the pulls API returns it, with its place in a GitHub stack.
#[derive(Debug, Clone)]
struct Seen {
    full: PullFull,
    /// `(stack number, position, size)`.
    stack: Option<(i64, i64, i64)>,
}

impl Seen {
    fn number(&self) -> i64 {
        self.full.pr.number
    }

    fn is_ready(&self) -> bool {
        self.full.pr.open && !self.full.pr.draft
    }
}

fn seen(dir: &Path, gh: &GhRepo, n: i64) -> Result<Seen> {
    let endpoint = format!("repos/{}/{}/pulls/{n}", gh.owner, gh.name);
    let v = push::gh_json(dir, &["api", "--hostname", &gh.host, &endpoint])?;
    let full = done::parse_pull_api(&v).map_err(|e| anyhow!("PR #{n}: {e}"))?;
    let stack = v.get("stack").filter(|s| !s.is_null()).and_then(|s| {
        Some((
            s.get("number")?.as_i64()?,
            s.get("position")?.as_i64()?,
            s.get("size")?.as_i64()?,
        ))
    });
    Ok(Seen { full, stack })
}

fn seen_all(dir: &Path, gh: &GhRepo, prs: &[i64]) -> Result<Vec<Seen>> {
    prs.iter().map(|n| seen(dir, gh, *n)).collect()
}

fn gh_slug(gh: &GhRepo) -> String {
    format!("{}/{}/{}", gh.host, gh.owner, gh.name)
}

fn gh_ready(dir: &Path, gh: &GhRepo, n: i64, undo: bool) -> Result<()> {
    let num = n.to_string();
    let slug = gh_slug(gh);
    let mut args = vec!["pr", "ready", num.as_str(), "--repo", slug.as_str()];
    if undo {
        args.push("--undo");
    }
    let out = push::gh_run(dir, &args, &[], push::WRITE_SECS)?;
    if !out.status.success() {
        bail!(
            "gh pr ready{} for PR #{n} failed: {}",
            if undo { " --undo" } else { "" },
            push::text_of(&out)
        );
    }
    Ok(())
}

// ---- the record --------------------------------------------------------------------------------

/// One `stack_ready` row.
#[derive(Debug, Clone)]
struct ReadyRow {
    id: i64,
    assembly: i64,
    kind: String,
    plan_sha256: Option<String>,
    words: Option<String>,
    done: bool,
    design_id: Option<i64>,
    tasks: Vec<i64>,
}

type RawReadyRow = (
    i64,
    i64,
    String,
    Option<String>,
    Option<String>,
    bool,
    Option<i64>,
    String,
);

fn ready_row(raw: RawReadyRow) -> Result<ReadyRow> {
    let (id, assembly, kind, plan_sha256, words, done, design_id, tasks) = raw;
    Ok(ReadyRow {
        id,
        assembly,
        kind,
        plan_sha256,
        words,
        done,
        design_id,
        tasks: serde_json::from_str(&tasks).context("reading stack_ready tasks")?,
    })
}

fn ready_rows(conn: &Connection, stack_id: i64) -> Result<Vec<ReadyRow>> {
    Ok(ready_rows_many(conn, &[stack_id])?
        .remove(&stack_id)
        .unwrap_or_default())
}

fn ready_rows_many(conn: &Connection, stack_ids: &[i64]) -> Result<HashMap<i64, Vec<ReadyRow>>> {
    let raw: HashMap<i64, Vec<RawReadyRow>> = db::by_id(
        conn,
        "SELECT stack_id, id, assembly, kind, plan_sha256, words, done_at IS NOT NULL, design_id,
                tasks
         FROM stack_ready WHERE stack_id IN (SELECT value FROM json_each(?1)) ORDER BY id",
        stack_ids,
        |r| {
            Ok((
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
            ))
        },
    )?;
    raw.into_iter()
        .map(|(stack, raw)| {
            Ok((
                stack,
                raw.into_iter().map(ready_row).collect::<Result<_>>()?,
            ))
        })
        .collect()
}

/// Inserts a row before any GitHub write; `kind` is `ready` or `undo`.
#[allow(clippy::too_many_arguments)]
fn begin(
    conn: &Connection,
    st: &Stack,
    assembly: i64,
    kind: &str,
    plan_sha: Option<&str>,
    by: &str,
    words: Option<&str>,
    d: &ReadyDesign,
) -> Result<i64> {
    conn.execute(
        "INSERT INTO stack_ready(stack_id, assembly, kind, plan_sha256, by, design_id, tasks, words)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            st.id,
            assembly,
            kind,
            plan_sha,
            by,
            d.design_id,
            serde_json::to_string(&d.tasks)?,
            words
        ],
    )?;
    let id = conn.last_insert_rowid();
    store::add_event(
        conn,
        st.carrier,
        None,
        if kind == "ready" {
            "stack_ready_begun"
        } else {
            "stack_ready_undo_begun"
        },
        "coordinator",
        Some(&format!("assembly {assembly}, row {id}, by {by}")),
        None,
    )?;
    Ok(id)
}

/// Marks the row finished, with the GitHub stack the run linked or found, if any.
fn finish(conn: &Connection, st: &Stack, id: i64, gh_stack: Option<i64>) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE stack_ready SET done_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                                gh_stack_number = ?2
         WHERE id = ?1 AND done_at IS NULL",
        params![id, gh_stack],
    )?;
    store::add_event(
        &tx,
        st.carrier,
        None,
        "stack_ready_done",
        "sr",
        Some(&format!("row {id}")),
        None,
    )?;
    tx.commit()?;
    Ok(())
}

/// The `sr stack show` lines for the stack's ready and undo rows, oldest first.
pub(crate) fn rows_for_show(conn: &Connection, stack_id: i64) -> Result<Vec<String>> {
    Ok(ready_rows(conn, stack_id)?
        .iter()
        .map(|r| {
            format!(
                "{} of assembly {}{}{}",
                if r.kind == "ready" {
                    "marked ready"
                } else {
                    "turned back to draft"
                },
                r.assembly,
                if r.done { "" } else { " (not finished)" },
                if r.words.is_some() {
                    ", past the design check on the user's word"
                } else {
                    ""
                }
            )
        })
        .collect())
}

/// Whether the stack's PRs are marked ready now, from the database alone.
pub(crate) fn marked_ready(conn: &Connection, st: &Stack) -> Result<bool> {
    Ok(ready_rows(conn, st.id)?
        .iter()
        .rev()
        .find(|r| r.done)
        .is_some_and(|r| r.kind == "ready"))
}

/// The readiness plan's sha256 and why the design check does not allow marking ready, as
/// `sr stack ready <name>` shows them. Reads GitHub.
pub(crate) fn readiness(
    conn: &Connection,
    dir: &Path,
    st: &Stack,
) -> Result<(String, Option<String>)> {
    let f = gather(conn, dir, st)?;
    Ok((f.sha256, f.check_problem))
}

// ---- the flag ----------------------------------------------------------------------------------

/// Why a design stack with ready PRs needs attention, from the database alone: no GitHub call.
pub(crate) fn flag_reason(conn: &Connection, st: &Stack) -> Result<Option<String>> {
    Ok(flag_reasons(conn, &[st])?.remove(&st.id))
}

/// Why each design stack of `stacks` with ready PRs needs attention, by stack id, from the
/// database alone: no GitHub call. In a fixed number of queries.
pub(crate) fn flag_reasons(conn: &Connection, stacks: &[&Stack]) -> Result<HashMap<i64, String>> {
    let design: Vec<&&Stack> = stacks.iter().filter(|s| s.is_design()).collect();
    if design.is_empty() {
        return Ok(HashMap::new());
    }
    let ids: Vec<i64> = design.iter().map(|s| s.id).collect();
    let carriers: Vec<i64> = design.iter().map(|s| s.carrier).collect();
    // Read from events, not the task's status: the status itself asks for this flag.
    let closed = crate::status::closing_events(conn, &carriers)?;
    let hand = newest_hand_events(conn, &carriers)?;
    let mut ready = ready_rows_many(conn, &ids)?;
    let refused = push::drafts_refused_many(conn, &ids)?;
    let pushed = db::by_id(
        conn,
        "SELECT stack_id, assembly FROM stack_push
         WHERE stack_id IN (SELECT value FROM json_each(?1)) AND completed_at IS NOT NULL",
        &ids,
        |r| r.get::<_, i64>(1),
    )?;
    let revisions = Revisions::load(conn)?;
    let firsts: Vec<i64> = design.iter().filter_map(|s| s.design_task_id).collect();
    let heads: Vec<i64> = firsts
        .iter()
        .map(|&t| revisions.replacement(t).unwrap_or(t))
        .collect();
    let counted = crate::design::covering_tasks(conn, &revisions, &heads)?;

    let mut out = HashMap::new();
    for st in design {
        if closed.contains_key(&st.carrier) {
            continue;
        }
        if let Some((EV_BY_HAND, Some(detail))) =
            hand.get(&st.carrier).map(|(k, b)| (k.as_str(), b.as_ref()))
            && let Some((prs, rest)) = detail.split_once(" on assembly ")
            && let Some((n, check)) = rest.split_once(", check ")
            && let Ok(n) = n.parse::<i64>()
        {
            out.insert(st.id, hand_marked_text(&st.name, prs, n, check == "met"));
            continue;
        }
        let rows = ready.remove(&st.id).unwrap_or_default();
        let Some(last) = rows.iter().rev().find(|r| r.done) else {
            continue;
        };
        if last.kind != "ready" {
            continue;
        }
        let first = st
            .design_task_id
            .context("internal: a design stack names its design")?;
        let head = revisions.replacement(first).unwrap_or(first);
        let design = revisions.approved(head).map(|d| d.id);
        let changed = design != last.design_id
            || counted
                .get(&head)
                .is_some_and(|c| c.iter().any(|t| !last.tasks.contains(t)));
        let pushed_later = pushed
            .get(&st.id)
            .is_some_and(|p| p.iter().any(|&n| n > last.assembly));
        if let Some(text) = flag_text(&st.name, refused.contains(&st.id), changed, pushed_later) {
            out.insert(st.id, text);
        }
    }
    Ok(out)
}

/// The flag: `changed` is a new task or revision since the ready row, `pushed_later` a push of
/// a later assembly. Where drafts are refused only a later `sr stack ready` clears it.
fn flag_text(name: &str, refused: bool, changed: bool, pushed_later: bool) -> Option<String> {
    if refused && (changed || pushed_later) {
        Some(format!(
            "stack {name}'s PRs are ready and this repo refuses draft PRs, so they cannot go back; \
             {}; run `sr stack ready {name}` once the design check has passed on the new top",
            if changed {
                "the design has a new task or revision"
            } else {
                "a fix was pushed to them"
            }
        ))
    } else if !refused && changed {
        Some(format!(
            "stack {name}'s PRs are ready and the design has a new task or revision, so the \
             whole-design check is due again; run `sr stack ready {name} --undo`"
        ))
    } else {
        None
    }
}

// ---- a PR marked ready by hand -----------------------------------------------------------------

const EV_BY_HAND: &str = "stack_ready_by_hand";
const EV_CLEARED: &str = "stack_ready_by_hand_cleared";
const EV_DONE: &str = "stack_ready_done";

/// What `sr watch --once` found of a design stack's open PRs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HandMarked {
    /// A turn-back to draft that sr began did not finish.
    UnfinishedUndo,
    /// Open PRs that are ready though sr did not mark them, on the assembly the push holds.
    Marked {
        prs: Vec<i64>,
        assembly: i64,
        met: bool,
    },
}

impl HandMarked {
    pub(crate) fn text(&self, name: &str) -> String {
        match self {
            HandMarked::UnfinishedUndo => format!(
                "stack {name}: sr did not finish turning its PRs back to draft; rerun \
                 `sr stack ready {name} --undo`"
            ),
            HandMarked::Marked { prs, assembly, met } => {
                hand_marked_text(name, &pr_list(prs), *assembly, *met)
            }
        }
    }

    /// The detail of the `stack_ready_by_hand` event; none for an unfinished undo. It carries
    /// the check's state because the flag is read without the check's own (recursive) reads.
    fn detail(&self) -> Option<String> {
        match self {
            HandMarked::UnfinishedUndo => None,
            HandMarked::Marked { prs, assembly, met } => Some(format!(
                "{} on assembly {assembly}, check {}",
                pr_list(prs),
                if *met { "met" } else { "not met" }
            )),
        }
    }
}

fn pr_list(prs: &[i64]) -> String {
    prs.iter()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// What to tell the coordinator; `prs` is `#a, #b`. The words of the user's choice are theirs.
fn hand_marked_text(name: &str, prs: &str, assembly: i64, met: bool) -> String {
    let go = if met {
        format!("go ahead with `sr stack ready {name}` (show its plan, then `--sha`)")
    } else {
        format!(
            "go ahead with `sr stack ready {name}` (show its plan; `--despite-design-check \
             \"<their words>\"` only on their word, as the check has not passed)"
        )
    };
    format!(
        "stack {name} needs you: PR {prs} marked ready outside sr while the whole-design check \
         {} on assembly {assembly}; ask the user: `sr stack ready {name} --undo` turns them back \
         to draft, or {go}",
        if met { "passed" } else { "has not passed" }
    )
}

/// The newest `stack_ready_by_hand`, `_cleared` or `stack_ready_done` event of the stack task.
fn newest_hand_event(conn: &Connection, carrier: i64) -> Result<Option<(String, Option<String>)>> {
    Ok(newest_hand_events(conn, &[carrier])?.remove(&carrier))
}

/// Each stack task's latest event about a PR marked ready by hand: its kind and body.
fn newest_hand_events(
    conn: &Connection,
    carriers: &[i64],
) -> Result<HashMap<i64, (String, Option<String>)>> {
    let rows = db::by_id(
        conn,
        &format!(
            "SELECT task_id, kind, body FROM task_event
             WHERE task_id IN (SELECT value FROM json_each(?1))
               AND kind IN ('{EV_BY_HAND}', '{EV_CLEARED}', '{EV_DONE}') ORDER BY id"
        ),
        carriers,
        |r| Ok((r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?)),
    )?;
    Ok(rows
        .into_iter()
        .filter_map(|(task, events)| Some((task, events.into_iter().next_back()?)))
        .collect())
}

/// Whether the open PRs of a pushed design stack include one marked ready by something other
/// than sr. Reads GitHub (the pulls API, numbers and state only) and changes nothing.
pub(crate) fn hand_marked(ctx: &Ctx, dir: &Path, st: &Stack) -> Result<Option<HandMarked>> {
    if !st.is_design() || stack::is_closed(&ctx.conn, st)? {
        return Ok(None);
    }
    let rows = push::push_rows(&ctx.conn, st.id)?;
    let Some(last) = rows.iter().rev().find(|r| r.complete()) else {
        return Ok(None);
    };
    // Where drafts are refused sr opens every PR ready, so none is marked by hand.
    if push::drafts_refused(&ctx.conn, st.id)? {
        return Ok(None);
    }
    let all = ready_rows(&ctx.conn, st.id)?;
    match all.last() {
        Some(r) if r.kind == "undo" && !r.done => return Ok(Some(HandMarked::UnfinishedUndo)),
        // The run that marked them, finished or not: a rerun finishes it.
        Some(r) if r.kind == "ready" && r.assembly == last.assembly => return Ok(None),
        _ => {}
    }
    let prs = push::open_recorded_prs(&ctx.conn, st, &rows)?;
    if prs.is_empty() {
        return Ok(None);
    }
    // A push from before drafts opened its PRs ready, and nothing has touched them since.
    if last.pr_mode.as_deref() == Some("ready") && all.iter().all(|r| r.assembly < last.assembly) {
        return Ok(None);
    }
    let repo_s = done::origin_gh_repo(
        dir,
        Some(std::time::Instant::now() + std::time::Duration::from_secs(30)),
    )
    .context("resolving origin for gh")?;
    let gh = GhRepo::parse(&repo_s)?;
    let marked: Vec<i64> = seen_all(dir, &gh, &prs)?
        .iter()
        .filter(|s| s.is_ready())
        .map(Seen::number)
        .collect();
    if marked.is_empty() {
        return Ok(None);
    }
    let met = check::ready_design(&ctx.conn, st, last.assembly)?.met;
    Ok(Some(HandMarked::Marked {
        prs: marked,
        assembly: last.assembly,
        met,
    }))
}

/// Records what `sr watch --once` found, so the flag shows with no GitHub call and a timer run
/// that finds the same PRs writes nothing. Returns whether a new report was recorded.
pub(crate) fn record_hand_marked(
    conn: &Connection,
    st: &Stack,
    found: Option<&HandMarked>,
) -> Result<bool> {
    let newest = newest_hand_event(conn, st.carrier)?;
    let Some(detail) = found.and_then(HandMarked::detail) else {
        if newest.as_ref().is_some_and(|(k, _)| k == EV_BY_HAND) {
            store::add_event(conn, st.carrier, None, EV_CLEARED, "sr", None, None)?;
        }
        return Ok(false);
    };
    if let Some((k, body)) = &newest
        && k == EV_BY_HAND
        && body.as_deref() == Some(detail.as_str())
    {
        return Ok(false);
    }
    store::add_event(
        conn,
        st.carrier,
        None,
        EV_BY_HAND,
        "sr",
        Some(&detail),
        None,
    )?;
    Ok(true)
}

// ---- turning PRs back to draft -----------------------------------------------------------------

/// Reads each PR and turns every open ready one back to draft, then reads them again. An error
/// leaves the PRs it could not turn back as they are.
fn turn_back(dir: &Path, gh: &GhRepo, prs: &[i64]) -> Result<Vec<i64>> {
    let ready: Vec<i64> = seen_all(dir, gh, prs)?
        .iter()
        .filter(|s| s.is_ready())
        .map(Seen::number)
        .collect();
    for n in &ready {
        gh_ready(dir, gh, *n, true)?;
    }
    if !ready.is_empty() {
        let still: Vec<String> = seen_all(dir, gh, &ready)?
            .iter()
            .filter(|s| s.is_ready())
            .map(|s| format!("#{}", s.number()))
            .collect();
        if !still.is_empty() {
            bail!(
                "{} still ready after `gh pr ready --undo`; sr cannot turn it back to draft",
                still.join(", ")
            );
        }
    }
    Ok(ready)
}

/// The unfinished `undo` row of the stack, or a new one.
fn undo_row(
    conn: &Connection,
    st: &Stack,
    assembly: i64,
    by: &str,
    rows: &[ReadyRow],
) -> Result<i64> {
    if let Some(r) = rows
        .iter()
        .rev()
        .find(|r| r.kind == "undo" && !r.done && r.assembly == assembly)
    {
        return Ok(r.id);
    }
    let d = check::ready_design(conn, st, assembly)?;
    begin(conn, st, assembly, "undo", None, by, None, &d)
}

/// Before a design stack's push sends anything: every open PR sr recorded is a draft again, or
/// an error stops the push. The check runs whether sr or a person marked a PR ready.
pub(crate) fn turn_back_before_push(
    ctx: &mut Ctx,
    dir: &Path,
    st: &Stack,
    gh: &GhRepo,
    rows: &[PushRow],
) -> Result<()> {
    let Some(last) = rows.iter().rev().find(|r| r.complete()) else {
        return Ok(());
    };
    let prs = push::open_recorded_prs(&ctx.conn, st, rows)?;
    if prs.is_empty() {
        return Ok(());
    }
    let ready: Vec<i64> = seen_all(dir, gh, &prs)?
        .iter()
        .filter(|s| s.is_ready())
        .map(Seen::number)
        .collect();
    let all = ready_rows(&ctx.conn, st.id)?;
    let flagged = all
        .iter()
        .rev()
        .find(|r| r.done)
        .is_some_and(|r| r.kind == "ready");
    if ready.is_empty() && !flagged {
        return Ok(());
    }
    let id = undo_row(&ctx.conn, st, last.assembly, "push", &all)?;
    let turned = turn_back(dir, gh, &prs).map_err(|e| {
        anyhow!(
            "{e:#}; the push sent nothing. `sr stack ready {} --undo` retries it",
            st.name
        )
    })?;
    finish(&ctx.conn, st, id, None)?;
    if !turned.is_empty() {
        outln!(
            "turned {} back to draft before pushing",
            turned
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

fn undo_cmd(ctx: &mut Ctx, dir: &Path, st: &Stack) -> Result<()> {
    if push::drafts_refused(&ctx.conn, st.id)? {
        bail!(
            "this repo refuses draft PRs, so a PR sr opened as ready cannot be turned back; \
             nothing was changed. A fix is pushed with `sr stack push {} --sha <sha of its push \
             plan>`, and `sr stack ready {}` marks the stack again once the check passed",
            st.name,
            st.name
        );
    }
    let rows = push::push_rows(&ctx.conn, st.id)?;
    let Some(last) = rows.iter().rev().find(|r| r.complete()) else {
        bail!("stack {} has no completed push, so no PR is open", st.name);
    };
    let repo_s = done::origin_gh_repo(
        dir,
        Some(std::time::Instant::now() + std::time::Duration::from_secs(30)),
    )
    .context("resolving origin for gh")?;
    let gh = GhRepo::parse(&repo_s)?;
    let prs = push::open_recorded_prs(&ctx.conn, st, &rows)?;
    let all = ready_rows(&ctx.conn, st.id)?;
    let id = undo_row(&ctx.conn, st, last.assembly, "coordinator", &all)?;
    let turned = turn_back(dir, &gh, &prs)?;
    finish(&ctx.conn, st, id, None)?;
    if turned.is_empty() {
        outln!("every open PR of stack {} is already a draft", st.name);
    } else {
        outln!(
            "turned {} back to draft",
            turned
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(())
}

// ---- the readiness plan ------------------------------------------------------------------------

/// One open layer of the pushed assembly.
struct Item {
    position: i64,
    task: i64,
    branch: String,
    /// The sha sr pushed.
    sha: String,
    /// The base the PR must have.
    base: String,
    /// The PR now, or `None` when `sr stack ready` opens it.
    pr: Option<Seen>,
    /// The PR was opened by the unfinished run being finished: the plan shows it as to open.
    own: bool,
    /// The text a PR opens with.
    title: String,
    body: String,
}

impl Item {
    fn opens(&self) -> bool {
        self.pr.is_none() || self.own
    }
}

struct Facts {
    items: Vec<Item>,
    design: ReadyDesign,
    assembly: i64,
    text: String,
    sha256: String,
    /// What keeps `--sha` from marking anything ready.
    problems: Vec<String>,
    /// Why the design check does not allow it; lifted by the user's words only.
    check_problem: Option<String>,
    gh: GhRepo,
    unfinished: Option<ReadyRow>,
}

fn norm(s: &str) -> String {
    push::norm_body(s)
}

fn gather(conn: &Connection, dir: &Path, st: &Stack) -> Result<Facts> {
    let rows = push::push_rows(conn, st.id)?;
    let Some(last) = rows.iter().rev().find(|r| r.complete()) else {
        bail!(
            "stack {} has no completed push, so it has no PR to mark ready; `sr task advance T-{}` \
             pushes it",
            st.name,
            st.carrier
        );
    };
    let repo_s = done::origin_gh_repo(
        dir,
        Some(std::time::Instant::now() + std::time::Duration::from_secs(30)),
    )
    .context("resolving origin for gh")?;
    let gh = GhRepo::parse(&repo_s)?;
    let refused = push::drafts_refused(conn, st.id)?;
    let merged = stack::merged_tasks(conn, st.id)?;
    let pushed = assemble::layers_of(conn, st.id, last.assembly)?;
    let n = pushed.len();
    let recorded = push::recorded_prs_by_branch(conn, st, &rows)?;
    let all = ready_rows(conn, st.id)?;
    // A run that was started and not finished, with no finished row after it.
    let last_done = all
        .iter()
        .filter(|r| r.done)
        .map(|r| r.id)
        .max()
        .unwrap_or(0);
    let unfinished = all
        .iter()
        .rev()
        .find(|r| r.kind == "ready" && !r.done && r.assembly == last.assembly && r.id > last_done)
        .cloned();
    let own: BTreeSet<String> = match &unfinished {
        Some(r) => conn
            .prepare("SELECT branch FROM stack_ready_pr WHERE ready_id = ?1")?
            .query_map(params![r.id], |x| x.get(0))?
            .collect::<rusqlite::Result<_>>()?,
        None => BTreeSet::new(),
    };
    let mut problems = Vec::new();
    let mut items: Vec<Item> = Vec::new();
    let mut below: Option<String> = None;
    for l in pushed.iter().filter(|l| !merged.contains(&l.task)) {
        let sha = last
            .shas
            .as_ref()
            .and_then(|s| s.get(&l.branch))
            .cloned()
            .unwrap_or_else(|| l.sha.clone());
        let base = below.clone().unwrap_or_else(|| st.trunk.clone());
        below = Some(l.branch.clone());
        let msg = push::commit_message(dir, &sha)?;
        let (title, body) = push::pr_text(&msg, l.position, n, &st.name);
        let pr = match recorded.get(&l.branch) {
            Some(pr) => Some(seen(dir, &gh, *pr)?),
            None => None,
        };
        let is_own = own.contains(&l.branch);
        match &pr {
            Some(p) if !p.full.pr.open => problems.push(format!(
                "PR #{} ({}) is not open (it is {})",
                p.number(),
                l.branch,
                if p.full.pr.merged { "merged" } else { "closed" }
            )),
            Some(p) if !p.full.pr.head_sha.eq_ignore_ascii_case(&sha) => problems.push(format!(
                "PR #{} ({}) is at {} on GitHub, not at {} where sr pushed it",
                p.number(),
                l.branch,
                assemble::escape(&p.full.pr.head_sha),
                sha
            )),
            Some(p) if p.full.pr.base_ref != base => problems.push(format!(
                "PR #{} ({}) targets {} and the stack expects {}",
                p.number(),
                l.branch,
                assemble::escape(&p.full.pr.base_ref),
                base
            )),
            Some(p) if p.full.pr.head_ref != l.branch => problems.push(format!(
                "PR #{} is from {}, not {}",
                p.number(),
                assemble::escape(&p.full.pr.head_ref),
                l.branch
            )),
            Some(p) if is_own && (p.full.title != title || norm(&p.full.body) != norm(&body)) => {
                problems.push(format!(
                    "PR #{} ({}) no longer has the title and body sr opened it with",
                    p.number(),
                    l.branch
                ))
            }
            Some(_) => {}
            None if refused => {
                if let Err(why) = push::check_text(&title, &body) {
                    bail!(
                        "layer {} (T-{}): {why}, so its PR cannot be shown or opened as it is",
                        l.position,
                        l.task
                    );
                }
            }
            None => problems.push(format!(
                "layer {} ({}) has no PR, and this repo accepts drafts; push the stack again \
                 first",
                l.position, l.branch
            )),
        }
        items.push(Item {
            position: l.position,
            task: l.task,
            branch: l.branch.clone(),
            sha,
            base,
            pr,
            own: is_own,
            title,
            body,
        });
    }
    if items.is_empty() {
        bail!("stack {} has no open layer", st.name);
    }
    // GitHub's own title and body, as a person sees them, must show as they are.
    for it in &mut items {
        if it.own {
            continue;
        }
        if let Some(p) = it.pr.as_mut() {
            p.full.body = norm(&p.full.body);
            if let Err(why) = push::check_text(&p.full.title, &p.full.body) {
                bail!(
                    "PR #{} ({}): {why}, so it cannot be shown or marked ready as it is",
                    p.number(),
                    it.branch
                );
            }
        }
    }
    let design = check::ready_design(conn, st, last.assembly)?;
    let latest = assemble::latest_complete(conn, st.id)?.map(|c| c.n);
    if latest != Some(last.assembly) {
        problems.push(format!(
            "the latest assembly is {}, but the PRs hold assembly {}; push the new work first",
            latest.map_or("-".to_owned(), |n| n.to_string()),
            last.assembly
        ));
    }
    let check_problem = (!design.met).then(|| {
        format!(
            "the whole-design check did not pass on the assembly the PRs hold ({}): {}",
            last.assembly,
            design
                .state
                .as_ref()
                .map_or("the design has no approved revision", |s| s.label())
        )
    });
    // Existing PRs that are not linked as planned are refused before anything is written.
    let existing: Vec<&Seen> = items
        .iter()
        .filter(|i| !i.opens())
        .filter_map(|i| i.pr.as_ref())
        .collect();
    if let Some(why) = stack_problem(&existing, existing.len() as i64) {
        problems.push(why);
    }
    let text = plan_text(conn, st, last.assembly, &repo_s, &design, &items)?;
    let sha256 = sha256::hex(text.as_bytes());
    Ok(Facts {
        items,
        design,
        assembly: last.assembly,
        text,
        sha256,
        problems,
        check_problem,
        gh,
        unfinished,
    })
}

/// Why `prs` (bottom first) are not in one GitHub stack in order, or not all outside one.
fn stack_problem(prs: &[&Seen], m: i64) -> Option<String> {
    let nums: BTreeSet<i64> = prs.iter().filter_map(|p| p.stack.map(|s| s.0)).collect();
    if nums.len() > 1 {
        return Some(format!("the PRs report different GitHub stacks: {nums:?}"));
    }
    let linked = prs.iter().filter(|p| p.stack.is_some()).count();
    if linked == 0 {
        return None;
    }
    if linked != prs.len() {
        return Some("some of the PRs are in a GitHub stack and some are not".to_owned());
    }
    let size = prs[0].stack.map_or(0, |s| s.2);
    if size < m {
        return Some(format!(
            "GitHub's stack holds {size} PR(s), fewer than the {m} open"
        ));
    }
    for (i, p) in prs.iter().enumerate() {
        let want = size - m + i as i64 + 1;
        if p.stack.map(|s| s.1) != Some(want) {
            return Some(format!(
                "PR #{} is at position {} of GitHub's stack, not {want}",
                p.number(),
                p.stack.map_or(0, |s| s.1)
            ));
        }
    }
    None
}

fn plan_text(
    conn: &Connection,
    st: &Stack,
    assembly: i64,
    repo_s: &str,
    design: &ReadyDesign,
    items: &[Item],
) -> Result<String> {
    let mut t = String::new();
    let _ = writeln!(
        t,
        "sr ready plan for stack {} (s{}), assembly {assembly}",
        st.name, st.id
    );
    let _ = writeln!(t, "repo: {repo_s}   trunk: {}", st.trunk);
    for line in check::ready_lines(conn, design)? {
        let _ = writeln!(t, "{line}");
    }
    let n = items.len();
    for (k, it) in items.iter().enumerate() {
        let _ = writeln!(t);
        let _ = writeln!(t, "layer {} of {n}: {}", k + 1, it.branch);
        let (base, commit, title, body) = match (&it.pr, it.own) {
            (Some(p), false) => {
                let _ = writeln!(t, "  PR: #{}", p.number());
                (
                    p.full.pr.base_ref.clone(),
                    p.full.pr.head_sha.clone(),
                    p.full.title.clone(),
                    p.full.body.clone(),
                )
            }
            _ => {
                let _ = writeln!(t, "  PR: none yet; sr opens it, ready, with this text");
                (
                    it.base.clone(),
                    it.sha.clone(),
                    it.title.clone(),
                    it.body.clone(),
                )
            }
        };
        let _ = writeln!(t, "  base: {base}");
        let _ = writeln!(t, "  commit: {commit}");
        let _ = writeln!(t, "  title: {title}");
        let _ = writeln!(t, "  body:");
        for line in body.split('\n') {
            if line.is_empty() {
                let _ = writeln!(t, "  |");
            } else {
                let _ = writeln!(t, "  | {line}");
            }
        }
    }
    Ok(t)
}

fn check_sha(given: &str, plan_sha: &str, name: &str) -> Result<()> {
    let sha = given.trim().to_ascii_lowercase();
    if sha.len() < SHA_MIN || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("--sha needs at least {SHA_MIN} hex characters of the readiness plan's sha256");
    }
    if !plan_sha.starts_with(&sha) {
        bail!(
            "--sha {sha} does not match the current readiness plan (sha256 {plan_sha}); the user \
             has not seen this text. Show `sr stack ready {name}` again"
        );
    }
    Ok(())
}

// ---- the command ---------------------------------------------------------------------------------

/// `sr stack ready <name> [--sha <hex>] [--despite-design-check "<words>"] | --undo`.
pub fn ready_cmd(
    ctx: &mut Ctx,
    name: &str,
    sha: Option<&str>,
    undo: bool,
    despite: Option<&str>,
    workspace: Option<&str>,
) -> Result<()> {
    stack::refuse_worker(ctx, "sr stack ready")?;
    if undo && (sha.is_some() || despite.is_some()) {
        bail!("--undo turns PRs back to draft and takes neither --sha nor --despite-design-check");
    }
    if despite.is_some() && sha.is_none() {
        bail!(
            "--despite-design-check goes with --sha: the user sees the plan (`sr stack ready \
             {name}`), then says to go ahead past the check"
        );
    }
    let words = despite.map(str::trim);
    if words.is_some_and(|w| w.is_empty() || w.chars().count() > WORDS_MAX) {
        bail!("--despite-design-check takes the user's words, 1 to {WORDS_MAX} characters");
    }
    let w = stack::locate(ctx, workspace)?;
    crate::jj::refuse_stacks_in_workspace(&ctx.conn, w.ws)?;
    let st = stack::require_stack(&ctx.conn, w.ws, name)?;
    crate::feature::guard_owner(ctx, st.carrier, "sr stack ready")?;
    ctx.ingest();
    if !st.is_design() {
        bail!(
            "stack {name} is not a design stack: its PRs open ready with its push, and \
             `sr stack ready` is only for a design's draft PRs"
        );
    }
    if stack::is_closed(&ctx.conn, &st)? {
        bail!(
            "stack {name} is closed (its stack task T-{} is done or canceled)",
            st.carrier
        );
    }
    let dir: PathBuf = w.repo.clone();
    if undo {
        return undo_cmd(ctx, &dir, &st);
    }
    let f = gather(&ctx.conn, &dir, &st)?;
    let Some(given) = sha else {
        print_plan(&f, &st);
        return Ok(());
    };
    check_sha(given, &f.sha256, name)?;
    let item_pin = format!("{} {}", st.name, &f.sha256[..12]);
    crate::needs::guard(
        &ctx.conn,
        st.carrier,
        crate::needs::Kind::StackReady,
        0,
        &item_pin,
        true,
    )?;
    refuse_if_unready(&ctx.conn, &f, &st, words, name)?;

    let row = match &f.unfinished {
        Some(r) if r.plan_sha256.as_deref() == Some(f.sha256.as_str()) => r.clone(),
        _ => {
            let id = begin(
                &ctx.conn,
                &st,
                f.assembly,
                "ready",
                Some(&f.sha256),
                "coordinator",
                words,
                &f.design,
            )?;
            decisions::record_chat(&ctx.conn, st.carrier, "stack ready");
            if let (Some(words), Some(_)) = (words, &f.check_problem) {
                check::record_ready_override(&ctx.conn, st.carrier, &f.design, words)?;
            }
            ReadyRow {
                id,
                assembly: f.assembly,
                kind: "ready".to_owned(),
                plan_sha256: Some(f.sha256.clone()),
                words: words.map(str::to_owned),
                done: false,
                design_id: f.design.design_id,
                tasks: f.design.tasks.clone(),
            }
        }
    };
    apply(ctx, &dir, &st, &f, &row)?;
    crate::needs::settle(
        &ctx.conn,
        st.carrier,
        crate::needs::Kind::StackReady,
        0,
        &item_pin,
        "approve",
        None,
    )
}

fn print_plan(f: &Facts, st: &Stack) {
    outln!("{}", crate::design::escape(f.text.trim_end()));
    outln!("sha256 {}", f.sha256);
    for it in &f.items {
        match (&it.pr, it.own) {
            (Some(p), false) => outln!(
                "PR #{}: {}",
                p.number(),
                if p.full.pr.draft { "draft" } else { "ready" }
            ),
            _ => outln!("layer {} ({}): no PR yet", it.position, it.branch),
        }
    }
    for p in &f.problems {
        errln!("sr: note: `--sha` will refuse: {p}");
    }
    if let Some(why) = &f.check_problem {
        errln!(
            "sr: note: `--sha` will refuse: {why}. Only on the user's word: \
             `sr stack ready {} --sha <sha> --despite-design-check \"<their words>\"`",
            st.name
        );
    }
}

fn refuse_if_unready(
    conn: &Connection,
    f: &Facts,
    st: &Stack,
    words: Option<&str>,
    name: &str,
) -> Result<()> {
    if !f.problems.is_empty() {
        bail!(
            "stack {name} was not marked ready; nothing was changed:\n  - {}",
            f.problems.join("\n  - ")
        );
    }
    let given = words.map(str::to_owned).or_else(|| {
        f.unfinished
            .as_ref()
            .filter(|r| r.plan_sha256.as_deref() == Some(f.sha256.as_str()))
            .and_then(|r| r.words.clone())
    });
    if let (Some(why), None) = (&f.check_problem, given) {
        bail!(
            "stack {name} was not marked ready; nothing was changed: {why}.\n  {}\nOnly on the \
             user's word: `sr stack ready {name} --sha <sha> --despite-design-check \"<their \
             words>\"` (stack task T-{})",
            check::ready_lines(conn, &f.design)?.join("\n  "),
            st.carrier
        );
    }
    Ok(())
}

/// The writes: ready each draft, open each missing PR, link, verify, record.
fn apply(ctx: &mut Ctx, dir: &Path, st: &Stack, f: &Facts, row: &ReadyRow) -> Result<()> {
    let gh = &f.gh;
    refuse_strangers(&ctx.conn, dir, st, f)?;
    let mut numbers: Vec<i64> = Vec::new();
    for it in &f.items {
        match (&it.pr, it.own) {
            (Some(p), false) => {
                if p.full.pr.draft {
                    gh_ready(dir, gh, p.number(), false)?;
                    outln!("PR #{} marked ready", p.number());
                }
                numbers.push(p.number());
            }
            (Some(p), true) => {
                numbers.push(p.number());
            }
            (None, _) => {
                let layer = PlanLayer {
                    position: it.position,
                    task: it.task,
                    branch: it.branch.clone(),
                    sha: it.sha.clone(),
                    base: it.base.clone(),
                    title: it.title.clone(),
                    body: it.body.clone(),
                    previous: None,
                };
                let existing = push::existing_prs(dir, gh, &it.branch)?;
                let num = match push::choose_pr(&existing, &layer).map_err(|e| anyhow!(e))? {
                    push::PrAction::Reuse(p) => p.number,
                    push::PrAction::Create => match push::create_pr(dir, gh, &layer, false)? {
                        push::Created::Opened(n) => n,
                        push::Created::DraftsRefused => {
                            bail!("GitHub refused a ready PR for {}", it.branch)
                        }
                    },
                };
                ctx.conn.execute(
                    "INSERT INTO stack_ready_pr(ready_id, stack_id, task_id, branch, pr_number)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![row.id, st.id, it.task, it.branch, num],
                )?;
                store::add_event(
                    &ctx.conn,
                    st.carrier,
                    None,
                    "stack_pr_opened",
                    "sr",
                    Some(&format!(
                        "layer {}: PR #{num} {}",
                        it.position,
                        gh.pr_url(num)
                    )),
                    None,
                )?;
                outln!(
                    "layer {}: opened PR #{num} ({})",
                    it.position,
                    gh.pr_url(num)
                );
                numbers.push(num);
            }
        }
    }
    let stack_number = link_and_verify(&ctx.conn, dir, gh, st, f, &numbers)?;
    finish(&ctx.conn, st, row.id, stack_number)?;
    outln!(
        "stack {} is ready: {}{}",
        st.name,
        numbers
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", "),
        stack_number.map_or_else(String::new, |n| format!(" (GitHub stack #{n})"))
    );
    Ok(())
}

/// Stops before any PR is marked ready or opened when GitHub's stack holds a PR that is neither
/// one of this stack's nor recorded merged.
fn refuse_strangers(conn: &Connection, dir: &Path, st: &Stack, f: &Facts) -> Result<()> {
    let ours: Vec<i64> = f
        .items
        .iter()
        .filter_map(|i| i.pr.as_ref())
        .map(Seen::number)
        .collect();
    let mut linked: Vec<i64> = f
        .items
        .iter()
        .filter_map(|i| i.pr.as_ref().and_then(|p| p.stack))
        .map(|s| s.0)
        .collect();
    linked.sort_unstable();
    linked.dedup();
    let merged = stack::merged_prs(conn, st.id)?;
    for n in linked {
        push::check_below(dir, &f.gh, n, &ours, &merged)?;
    }
    Ok(())
}

/// Links two or more open PRs as one GitHub stack unless they already are, and checks order,
/// base, head and ready state through the API. Returns the stack number, if there is one.
fn link_and_verify(
    conn: &Connection,
    dir: &Path,
    gh: &GhRepo,
    st: &Stack,
    f: &Facts,
    numbers: &[i64],
) -> Result<Option<i64>> {
    let m = numbers.len() as i64;
    let mut now = seen_all(dir, gh, numbers)?;
    if m >= 2 {
        let refs: Vec<&Seen> = now.iter().collect();
        let as_planned = stack_problem(&refs, m).is_none() && now.iter().all(|s| s.stack.is_some());
        if !as_planned {
            let linked: Vec<&Seen> = now.iter().filter(|s| s.stack.is_some()).collect();
            let unlinked_on_top = now.iter().skip(linked.len()).all(|s| s.stack.is_none());
            if !linked.is_empty() && !unlinked_on_top {
                bail!(
                    "the open PRs are linked in an order other than the plan's; nothing was linked"
                );
            }
            if let Some(why) = stack_problem(&linked, linked.len() as i64) {
                bail!("{why}; nothing was linked");
            }
            let urls: Vec<String> = numbers.iter().map(|n| gh.pr_url(*n)).collect();
            push::link_with(
                dir,
                gh,
                &st.trunk,
                &urls,
                &format!("Rerun `sr stack ready {}` with the same --sha", st.name),
            )?;
            now = seen_all(dir, gh, numbers)?;
        }
    }
    let mut problems = Vec::new();
    for (it, s) in f.items.iter().zip(&now) {
        if s.full.pr.base_ref != it.base {
            problems.push(format!(
                "PR #{} targets {}, not {}",
                s.number(),
                assemble::escape(&s.full.pr.base_ref),
                it.base
            ));
        }
        if !s.full.pr.head_sha.eq_ignore_ascii_case(&it.sha) {
            problems.push(format!(
                "PR #{} is at {}, not {}",
                s.number(),
                assemble::escape(&s.full.pr.head_sha),
                it.sha
            ));
        }
        if !s.is_ready() {
            problems.push(format!("PR #{} is not ready", s.number()));
        }
    }
    let refs: Vec<&Seen> = now.iter().collect();
    if m >= 2 {
        if let Some(why) = stack_problem(&refs, m) {
            problems.push(why);
        } else if now.iter().any(|s| s.stack.is_none()) {
            problems.push("the PRs are not in a GitHub stack".to_owned());
        }
    }
    if !problems.is_empty() {
        bail!(
            "GitHub does not show the PRs as planned (nothing was undone):\n  - {}\nRerun `sr stack \
             ready {}` with the same --sha to check again",
            problems.join("\n  - "),
            st.name
        );
    }
    let number = if m >= 2 {
        now.first().and_then(|s| s.stack.map(|x| x.0))
    } else {
        None
    };
    if let Some(n) = number {
        push::check_below(dir, gh, n, numbers, &stack::merged_prs(conn, st.id)?)?;
    }
    Ok(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(n: i64, stack: Option<(i64, i64, i64)>) -> Seen {
        Seen {
            full: PullFull {
                pr: done::ApiPr {
                    number: n,
                    open: true,
                    merged: false,
                    head_ref: String::new(),
                    head_sha: String::new(),
                    base_ref: String::new(),
                    draft: false,
                },
                title: String::new(),
                body: String::new(),
            },
            stack,
        }
    }

    #[test]
    fn prs_not_in_one_stack_in_order_are_refused() {
        let ok = |v: &[Seen], m: i64| {
            let r: Vec<&Seen> = v.iter().collect();
            stack_problem(&r, m)
        };
        assert!(
            ok(&[seen(1, None), seen(2, None)], 2).is_none(),
            "not linked yet"
        );
        let linked = [seen(1, Some((7, 1, 2))), seen(2, Some((7, 2, 2)))];
        assert!(ok(&linked, 2).is_none());
        // A merged PR below keeps the open ones at the top of a larger stack.
        let above = [seen(2, Some((7, 2, 3))), seen(3, Some((7, 3, 3)))];
        assert!(ok(&above, 2).is_none());
        let misordered = [seen(1, Some((7, 2, 2))), seen(2, Some((7, 1, 2)))];
        assert!(ok(&misordered, 2).unwrap().contains("position"));
        let two = [seen(1, Some((7, 1, 2))), seen(2, Some((8, 2, 2)))];
        assert!(ok(&two, 2).unwrap().contains("different GitHub stacks"));
        let mixed = [seen(1, Some((7, 1, 1))), seen(2, None)];
        assert!(ok(&mixed, 2).unwrap().contains("some of the PRs"));
    }

    #[test]
    fn the_flag_follows_what_changed_and_whether_drafts_are_refused() {
        // Drafts accepted: only a new task or revision flags it, and undo is the way out.
        assert!(
            flag_text("s", false, false, true).is_none(),
            "a push turns PRs back itself"
        );
        assert!(
            flag_text("s", false, true, false)
                .unwrap()
                .contains("--undo")
        );
        // Drafts refused: a fix push flags it too, and only `sr stack ready` is the way out.
        let fix = flag_text("s", true, false, true).unwrap();
        assert!(
            fix.contains("a fix was pushed") && !fix.contains("--undo"),
            "{fix}"
        );
        assert!(
            flag_text("s", true, true, false)
                .unwrap()
                .contains("new task or revision")
        );
        assert!(flag_text("s", true, false, false).is_none());
    }

    #[test]
    fn a_ready_sha_needs_twelve_hex_characters_of_the_plan() {
        let plan = "ab".repeat(32);
        assert!(check_sha(&plan[..12], &plan, "s").is_ok());
        assert!(check_sha(&plan[..11], &plan, "s").is_err());
        assert!(check_sha("0123456789ab", &plan, "s").is_err());
        assert!(check_sha("zzzzzzzzzzzz", &plan, "s").is_err());
    }

    #[test]
    fn text_read_back_from_github_is_normalised_then_checked() {
        assert_eq!(norm("a\r\nb\r\n"), "a\nb");
        assert!(push::check_text("T", &norm("a\r\nb")).is_ok());
        assert!(
            push::check_text("T", "a\rb").is_err(),
            "a lone CR is refused"
        );
        assert!(push::check_text("T\u{202e}", "b").is_err());
    }
}
