//! The check of a task's, and then a whole design's, result against the design (D-37).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::app::{self, Ctx, Dispatch, Placement, RunAs, resolve_task};
use crate::config::{self, ConfigRole, Overrides};
use crate::design::{self, escape};
use crate::done::{DoneWhen, Gate, Verdict};
use crate::flow::{self, JudgedState, TaskRow, load_task, read_input};
use crate::interrupt::{self, Decided};
use crate::pipeline::{self, Role, Stage};
use crate::status::{self, AttemptFacts, Status};
use crate::{git, lean, rerun, sha256, spec, store};

/// How long `sr check exec` waits for the gate to report on a plan step; a worker's shell
/// limit is 10 minutes.
pub const GATE_WAIT_SECS: u64 = 480;
const MAX_EXECS_PER_ITEM: i64 = 4;
const MAX_EXECS: i64 = 30;
const MAX_REASON_CHARS: usize = 2000;
const MAX_EVIDENCE: usize = 20;
const MAX_NOTES: usize = 100;
/// The shortest quote that need not be its whole line.
const MIN_QUOTE_CHARS: usize = 8;

// ---- the report ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckReport {
    pub items: Vec<Row>,
    /// Whole-design checks only: one row per "must not change" rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules: Option<Vec<RuleRow>>,
    #[serde(default)]
    pub deviations: Vec<Note>,
    #[serde(default)]
    pub choices: Vec<Note>,
    /// Standing entries of earlier checks that no longer hold.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved: Vec<Resolved>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleRow {
    pub rule: i64,
    pub status: RuleStatus,
    pub reason: String,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleStatus {
    Kept,
    Broken,
}

impl RuleStatus {
    fn as_str(self) -> &'static str {
        match self {
            RuleStatus::Kept => "kept",
            RuleStatus::Broken => "broken",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resolved {
    /// The entry's reference, such as `T-2#1`.
    pub note: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub item: i64,
    pub status: RowStatus,
    pub reason: String,
    #[serde(default)]
    pub evidence: Vec<Evidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_to: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RowStatus {
    Met,
    NotMet,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Evidence {
    Rerun {
        id: i64,
    },
    Line {
        path: String,
        line: usize,
        quote: String,
    },
    /// Context only.
    Interrupt {
        id: i64,
    },
    /// Not checked by sr.
    Observation {
        text: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Note {
    pub what: String,
    pub by: String,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct Stored {
    report: Option<CheckReport>,
    /// Changed files the plan does not name.
    #[serde(default)]
    outside_plan: Vec<String>,
    /// The rules as the checker was given them; rule `n` is `rules[n - 1]`.
    #[serde(default)]
    rules: Vec<String>,
}

fn parse_report(raw: &str) -> Result<CheckReport> {
    serde_json::from_str(raw).map_err(|e| {
        anyhow::anyhow!(
            "not a check report ({e}); want {{\"items\":[{{\"item\":1,\"status\":\"met|not_met\",\
             \"reason\":\"...\",\"evidence\":[{{\"kind\":\"rerun\",\"id\":1}},{{\"kind\":\"line\",\
             \"path\":\"src/a.rs\",\"line\":1,\"quote\":\"...\"}}]}}],\"deviations\":[],\
             \"choices\":[],\"resolved\":[{{\"note\":\"T-2#1\",\"reason\":\"...\"}}]}}; a \
             whole-design check also wants \"rules\":[{{\"rule\":1,\"status\":\"kept|broken\",\
             \"reason\":\"...\",\"evidence\":[...]}}]"
        )
    })
}

// ---- who is checked -----------------------------------------------------------------------

/// A `check` task's target, recorded when it is created.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Target {
    pub design_id: i64,
    /// The design doc task.
    pub head: i64,
    /// The commit judged.
    pub commit: String,
    /// The stack and assembly judged; `None` for the trunk.
    pub stack: Option<(i64, i64)>,
    /// The tasks that counted when the check started.
    pub tasks: Vec<i64>,
    /// The items those tasks covered; the rest are covered by no task.
    pub items: Vec<i64>,
}

fn target_of(conn: &Connection, check_task: i64) -> Result<Target> {
    let body: String = conn.query_row(
        "SELECT body FROM task_event WHERE task_id = ?1 AND kind = 'design_check_target'
         ORDER BY id DESC LIMIT 1",
        params![check_task],
        |r| r.get(0),
    )?;
    Ok(serde_json::from_str(&body)?)
}

struct Scope {
    design_id: i64,
    /// The design doc task, or the request's own task.
    head: i64,
    /// The items the checker reports on.
    items: Vec<(i64, String)>,
    /// Items no task covers; whole design only.
    uncovered: Vec<(i64, String)>,
    /// The "must not change" rules; whole design only.
    rules: Vec<String>,
    /// The tasks whose records the check reads.
    tasks: Vec<i64>,
    /// Set for a whole-design check.
    target: Option<Target>,
}

fn scope_of(conn: &Connection, t: &TaskRow) -> Result<Scope> {
    if t.kind == "check" {
        let target = target_of(conn, t.id)?;
        let (covered, uncovered): (Vec<_>, Vec<_>) = design::items_of(conn, target.design_id)?
            .into_iter()
            .partition(|(n, _)| target.items.contains(n));
        return Ok(Scope {
            design_id: target.design_id,
            head: target.head,
            items: covered,
            uncovered,
            rules: design::rules_of(conn, target.design_id)?,
            tasks: target.tasks.clone(),
            target: Some(target),
        });
    }
    let (_, d) = design::link_of(conn, t.id)?
        .with_context(|| format!("{} is linked to no design", t.task_ref))?;
    let pinned = design::pinned(conn, t.id)?.context("internal: a link without a design")?;
    Ok(Scope {
        design_id: d.id,
        head: d.task_id,
        items: pinned.covers,
        uncovered: Vec::new(),
        rules: Vec::new(),
        tasks: vec![t.id],
        target: None,
    })
}

fn numbers(items: &[(i64, String)]) -> String {
    items
        .iter()
        .map(|(n, _)| n.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Item texts compare apart from whitespace, as in [`design::coverage`].
fn same_text(a: &str, b: &str) -> bool {
    pipeline::collapse_ws(a) == pipeline::collapse_ws(b)
}

// ---- parts left by other tasks ------------------------------------------------------------

/// The rest of one "done" item, left to a task by another task's check.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct LeftPart {
    pub from: i64,
    pub to: i64,
    /// The item's number in the design of `from`.
    pub n: i64,
    pub text: String,
    pub reason: String,
}

/// The parts the newest check of each task leaves to another task.
fn left_parts(conn: &Connection) -> Result<Vec<LeftPart>> {
    let rows = conn
        .prepare(
            "SELECT c.task_id, i.left_to, i.n, d.text, i.reason
             FROM design_check c
             JOIN design_check_item i ON i.check_id = c.id
             JOIN design_item d ON d.design_id = c.design_id AND d.n = i.n
             WHERE c.scope = 'task' AND i.left_to IS NOT NULL
               AND c.id = (SELECT max(id) FROM design_check
                           WHERE task_id = c.task_id AND scope = 'task')
             ORDER BY c.task_id, i.n",
        )?
        .query_map([], |r| {
            Ok(LeftPart {
                from: r.get(0)?,
                to: r.get(1)?,
                n: r.get(2)?,
                text: r.get(3)?,
                reason: r.get(4)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

/// The parts left to `task`, numbered as its own design numbers them.
pub(crate) fn left_to_task(conn: &Connection, task: i64) -> Result<Vec<LeftPart>> {
    let Some(pinned) = design::pinned(conn, task)? else {
        return Ok(Vec::new());
    };
    Ok(left_parts(conn)?
        .into_iter()
        .filter(|p| p.to == task)
        .filter_map(|p| {
            let n = pinned.covers.iter().find(|(_, t)| same_text(t, &p.text))?.0;
            Some(LeftPart { n, ..p })
        })
        .collect())
}

pub(crate) fn left_text(parts: &[LeftPart]) -> String {
    parts
        .iter()
        .map(|p| {
            format!(
                "Item {}: T-{} left the rest to you: {}",
                p.n, p.from, p.reason
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What makes a left part the same one when a later check leaves it again.
type PartKey = (i64, String, String);

fn part_key(p: &LeftPart) -> PartKey {
    (p.from, pipeline::collapse_ws(&p.text), p.reason.clone())
}

/// Records the parts the checker of `attempt` has been told of.
fn record_told(conn: &Connection, task: i64, attempt: i64, parts: &[LeftPart]) -> Result<()> {
    let keys: Vec<PartKey> = parts.iter().map(part_key).collect();
    store::add_event(
        conn,
        task,
        Some(attempt),
        "check_parts_told",
        "sr",
        Some(&serde_json::to_string(&keys)?),
        None,
    )?;
    Ok(())
}

/// The parts left to `task` that the checker of `attempt` was never told of.
fn untold_parts(conn: &Connection, task: i64, attempt: i64) -> Result<Vec<LeftPart>> {
    let bodies: Vec<String> = conn
        .prepare("SELECT body FROM task_event WHERE attempt_id = ?1 AND kind = 'check_parts_told'")?
        .query_map(params![attempt], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut told: Vec<PartKey> = Vec::new();
    for body in bodies {
        told.extend(serde_json::from_str::<Vec<PartKey>>(&body)?);
    }
    Ok(left_to_task(conn, task)?
        .into_iter()
        .filter(|p| !told.contains(&part_key(p)))
        .collect())
}

/// Closed check tasks of the design whose worktree is still on disk, as a hint to remove it.
pub(crate) fn leftover_worktrees(conn: &Connection, head: i64) -> Result<Vec<String>> {
    let rows: Vec<(i64, String)> = conn
        .prepare(
            "SELECT DISTINCT t.id, t.worktree FROM task t
             JOIN task_event e ON e.task_id = t.id AND e.kind = 'design_check_target'
             JOIN design d ON d.id = CASE WHEN json_valid(e.body)
                                          THEN json_extract(e.body, '$.design_id') END
             WHERE t.kind = 'check' AND t.worktree IS NOT NULL AND d.task_id = ?1
             ORDER BY t.id",
        )?
        .query_map(params![head], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (id, wt) in rows {
        let closed = matches!(
            status::task_status(conn, id)?,
            Status::Done | Status::Canceled
        );
        if closed && Path::new(&wt).exists() {
            out.push(format!(
                "T-{id}'s worktree is still there; after its worker ends, `sr task cleanup T-{id}`"
            ));
        }
    }
    Ok(out)
}

/// The parts left to a task that was then canceled, for the design whose items these are.
pub(crate) fn left_undone(conn: &Connection, items: &[(i64, String)]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for p in left_parts(conn)? {
        let Some((n, _)) = items.iter().find(|(_, t)| same_text(t, &p.text)) else {
            continue;
        };
        if status::task_status(conn, p.to)? == Status::Canceled {
            out.push(format!(
                "item {n}: the part T-{} left to T-{} is left undone (T-{} was canceled): {}",
                p.from, p.to, p.to, p.reason
            ));
        }
    }
    Ok(out)
}

/// Why `me` may not leave the rest of item `text` to `to`.
fn check_left_to(conn: &Connection, me: i64, to: i64, design_head: i64, text: &str) -> Result<()> {
    let item = format!("\"{text}\"");
    if to == me {
        bail!("a task cannot leave part of an item to itself");
    }
    if !store::task_exists(conn, to)? {
        bail!("left_to names T-{to}, which does not exist");
    }
    let covers = match (design::link_of(conn, to)?, design::pinned(conn, to)?) {
        (Some((_, d)), Some(p)) => {
            design::chain(conn, design_head)?.contains(&d.task_id)
                && p.covers.iter().any(|(_, t)| same_text(t, text))
        }
        _ => false,
    };
    if !covers {
        bail!("T-{to} does not cover {item}");
    }
    let st = status::task_status(conn, to)?;
    if matches!(st, Status::Done | Status::Canceled) {
        bail!("T-{to} is {st}, so it cannot take the rest of {item}");
    }
    if !load_task(conn, to)?.result_check {
        bail!("T-{to} gets no design check, so nothing would judge the rest of {item}");
    }
    let facts = pipeline::load(conn, to)?;
    // A met report stands while its checker still runs, so nothing would judge the part.
    let reported = facts
        .attempts
        .iter()
        .rfind(|a| a.role == Role::DesignChecker)
        .is_some_and(|a| a.facts.is_running() && a.check.as_ref().is_some_and(|c| c.met));
    if reported || pipeline::derive_stage(&facts).is_some_and(Stage::passed_gate) {
        bail!("T-{to} already passed its design check, so it cannot take the rest of {item}");
    }
    let parts = left_parts(conn)?;
    let mut seen = BTreeSet::new();
    let mut next = vec![to];
    while let Some(t) = next.pop() {
        for p in parts
            .iter()
            .filter(|p| p.from == t && same_text(&p.text, text))
        {
            if p.to == me {
                bail!(
                    "T-{t} already leaves {item} to T-{me}: two tasks cannot leave the same item \
                     to each other"
                );
            }
            if seen.insert(p.to) {
                next.push(p.to);
            }
        }
    }
    Ok(())
}

// ---- deviations and choices across checks --------------------------------------------------

/// Whose checks an entry comes from.
#[derive(Debug, Clone, Copy)]
enum Subject {
    Task(i64),
    /// The whole-design checks of one design revision, up to check `upto`.
    Design {
        id: i64,
        head: i64,
        upto: i64,
    },
}

/// One recorded check, as an entry names it.
#[derive(Debug, Clone, Serialize)]
pub struct CheckRef {
    #[serde(skip)]
    whole: bool,
    pub task: String,
    /// Counts that task's checks from 1.
    pub check: i64,
    pub head: String,
}

impl CheckRef {
    fn name(&self) -> String {
        format!("{} check {}", self.task, self.check)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Resolution {
    #[serde(flatten)]
    pub by_check: CheckRef,
    pub reason: String,
}

/// What an entry has beyond the words of one report.
#[derive(Debug, Clone, Serialize)]
pub struct History {
    pub reference: String,
    /// `standing` or `resolved`.
    pub status: &'static str,
    pub reported_by: Vec<CheckRef>,
    pub resolved: Option<Resolution>,
}

/// One deviation or choice, over every check that reported it.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Entry {
    /// `deviation` or `choice`.
    kind: &'static str,
    what: String,
    by: String,
    /// The newest reason given.
    reason: Option<String>,
    reasons: Vec<String>,
    #[serde(flatten)]
    history: History,
    #[serde(skip)]
    at: String,
}

type EntryKey = (&'static str, String, String);

fn entry_key(kind: &'static str, what: &str, by: &str) -> EntryKey {
    (kind, pipeline::collapse_ws(what), pipeline::collapse_ws(by))
}

impl Entry {
    fn key(&self) -> EntryKey {
        entry_key(self.kind, &self.what, &self.by)
    }

    fn standing(&self) -> bool {
        self.history.resolved.is_none()
    }

    fn text(&self) -> String {
        let reasons = match self.reasons.is_empty() {
            true => "no reason given".to_owned(),
            false => self.reasons.join("; "),
        };
        format!("{} (by {}): {reasons}", self.what, self.by)
    }

    /// The entry as printed, unescaped; `kind` when no heading says it.
    fn lines(&self, kind: bool) -> Vec<String> {
        let kind = match kind {
            true => format!("{}: ", self.kind),
            false => String::new(),
        };
        let by: Vec<String> = self
            .history
            .reported_by
            .iter()
            .map(CheckRef::name)
            .collect();
        let mut out = vec![format!(
            "    {} {kind}{} [{}]",
            self.history.reference,
            pipeline::collapse_ws(&self.text()),
            by.join(", ")
        )];
        if let Some(r) = &self.history.resolved {
            out.push(format!(
                "        resolved by {}: {}",
                r.by_check.name(),
                pipeline::collapse_ws(&r.reason)
            ));
        }
        out
    }
}

/// Replays the subject's checks, oldest first. A task's replay also applies what whole-design
/// checks resolved of its entries. Only a `resolved` row closes an entry.
fn history(conn: &Connection, subject: Subject) -> Result<Vec<Entry>> {
    let (clause, args, head) = match subject {
        Subject::Task(t) => (
            "(c.task_id = ?1 AND c.scope = 'task') OR c.scope = 'design'",
            vec![t],
            t,
        ),
        Subject::Design { id, head, upto } => (
            "c.design_id = ?1 AND c.scope = 'design' AND c.id <= ?2",
            vec![id, upto],
            head,
        ),
    };
    type Row = (i64, String, String, String, String, i64);
    let rows: Vec<Row> = conn
        .prepare(&format!(
            "SELECT c.task_id, c.scope, c.head_sha, c.body, c.submitted_at,
                    (SELECT count(*) FROM design_check p
                     WHERE p.task_id = c.task_id AND p.scope = c.scope AND p.id <= c.id)
             FROM design_check c WHERE {clause} ORDER BY c.id"
        ))?
        .query_map(rusqlite::params_from_iter(args), |r| {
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
    let mut out: Vec<Entry> = Vec::new();
    for (task, scope, sha, body, at, number) in rows {
        let Some(report) = serde_json::from_str::<Stored>(&body)?.report else {
            continue;
        };
        let check = CheckRef {
            whole: scope == "design",
            task: format!("T-{task}"),
            check: number,
            head: sha,
        };
        let own = matches!(subject, Subject::Design { .. }) || !check.whole;
        if own {
            for (kind, notes) in [
                ("deviation", &report.deviations),
                ("choice", &report.choices),
            ] {
                for n in notes {
                    let key = entry_key(kind, &n.what, &n.by);
                    let i = out.iter().position(|e| e.key() == key).unwrap_or_else(|| {
                        out.push(Entry {
                            kind,
                            what: n.what.trim().to_owned(),
                            by: n.by.trim().to_owned(),
                            reason: None,
                            reasons: Vec::new(),
                            history: History {
                                reference: format!("T-{head}#{}", out.len() + 1),
                                status: "standing",
                                reported_by: Vec::new(),
                                resolved: None,
                            },
                            at: at.clone(),
                        });
                        out.len() - 1
                    });
                    let e = &mut out[i];
                    if let Some(r) = n.reason.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
                        e.reason = Some(r.to_owned());
                        if !e.reasons.iter().any(|x| same_text(x, r)) {
                            e.reasons.push(r.to_owned());
                        }
                    }
                    let by = &mut e.history.reported_by;
                    if by.last().map(CheckRef::name) != Some(check.name()) {
                        by.push(check.clone());
                    }
                    // Reported again, so it stands again.
                    e.history.status = "standing";
                    e.history.resolved = None;
                }
            }
        }
        for r in &report.resolved {
            if let Some(e) = out
                .iter_mut()
                .find(|e| e.history.reference == r.note.trim())
            {
                e.history.status = "resolved";
                e.history.resolved = Some(Resolution {
                    by_check: check.clone(),
                    reason: r.reason.trim().to_owned(),
                });
            }
        }
    }
    Ok(out)
}

/// The entries a check of `task` in `scope` may resolve.
fn in_reach(conn: &Connection, task: i64, scope: &Scope) -> Result<Vec<Entry>> {
    if scope.target.is_none() {
        return history(conn, Subject::Task(task));
    }
    let mut out = history(
        conn,
        Subject::Design {
            id: scope.design_id,
            head: scope.head,
            upto: i64::MAX,
        },
    )?;
    for t in &scope.tasks {
        out.extend(history(conn, Subject::Task(*t))?);
    }
    Ok(out)
}

fn standing_text(entries: &[Entry]) -> String {
    entries
        .iter()
        .filter(|e| e.standing())
        .map(|e| format!("{} {}: {}", e.history.reference, e.kind, e.text()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Refuses a `resolved` row that names no standing entry in reach.
fn check_resolved(conn: &Connection, task: i64, scope: &Scope, r: &CheckReport) -> Result<()> {
    if r.resolved.is_empty() {
        return Ok(());
    }
    let reach = in_reach(conn, task, scope)?;
    let listed: BTreeSet<EntryKey> = r
        .deviations
        .iter()
        .map(|n| entry_key("deviation", &n.what, &n.by))
        .chain(
            r.choices
                .iter()
                .map(|n| entry_key("choice", &n.what, &n.by)),
        )
        .collect();
    let mut seen = BTreeSet::new();
    for row in &r.resolved {
        let name = row.note.trim();
        if !seen.insert(name) {
            bail!("resolved: {name:?} is named twice");
        }
        if row.reason.trim().is_empty() || row.reason.chars().count() > MAX_REASON_CHARS {
            bail!("resolved {name:?}: the reason needs 1 to {MAX_REASON_CHARS} characters");
        }
        let Some(e) = reach.iter().find(|e| e.history.reference == name) else {
            let open: Vec<&str> = reach
                .iter()
                .filter(|e| e.standing())
                .map(|e| e.history.reference.as_str())
                .collect();
            bail!(
                "resolved: {name:?} is not an entry this check can resolve; name one of those \
                 standing by its full reference: {}",
                if open.is_empty() {
                    "none".to_owned()
                } else {
                    open.join(", ")
                }
            );
        };
        if !e.standing() {
            bail!("resolved: {name} is already resolved");
        }
        if listed.contains(&e.key()) {
            bail!("resolved: {name} is also listed in this report; it stands or it is resolved");
        }
    }
    Ok(())
}

// ---- refused commands ---------------------------------------------------------------------

/// The text of every step a validator refused, on any plan revision of `tasks`.
fn refused_steps(conn: &Connection, tasks: &[i64]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for task in tasks {
        let rows: Vec<(String, String)> = conn
            .prepare(
                "SELECT v.body, p.steps FROM verdict v
                 JOIN plan p ON p.id = v.plan_id
                 WHERE p.task_id = ?1 AND v.role = 'validator' ORDER BY v.id",
            )?
            .query_map(params![task], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (body, steps) in rows {
            let report: pipeline::ValidationReport = serde_json::from_str(&body)?;
            let steps: Vec<String> = serde_json::from_str(&steps)?;
            for s in report.steps.iter().filter(|s| s.is_refused()) {
                if let Some(text) = s.step.checked_sub(1).and_then(|i| steps.get(i))
                    && !out.contains(text)
                {
                    out.push(text.clone());
                }
            }
        }
    }
    Ok(out)
}

/// Whether the command names one a refused step names. A text match: it stops mistakes only.
fn is_refused_command(args: &[String], text: &str, refused: &[String]) -> bool {
    let mut forms = vec![
        pipeline::collapse_ws(text),
        pipeline::collapse_ws(&args.join(" ")),
    ];
    if let [shell, flag, script] = args
        && flag == "-c"
        && shell.ends_with("sh")
    {
        forms.push(pipeline::collapse_ws(script));
    }
    refused
        .iter()
        .flat_map(|s| pipeline::step_commands(s))
        .any(|c| forms.contains(&c))
}

// ---- starting a checker -------------------------------------------------------------------

/// Starts a fresh checker for a task whose gate passed, or for a `check` task.
pub(crate) fn start_checker(ctx: &mut Ctx, t: &TaskRow, agent: &str, ov: &Overrides) -> Result<()> {
    let worktree = t.worktree()?.to_owned();
    let run_id = t.run_id()?.to_owned();
    let scope = scope_of(&ctx.conn, t)?;
    let (tracked, _) = flow::changes(&worktree)?;
    if !tracked.is_empty() {
        bail!(
            "{}'s worktree has uncommitted tracked changes, so a design check would be \
             rejected:\n  {}",
            t.task_ref,
            tracked.join("\n  ")
        );
    }
    let head = flow::task_head(&ctx.conn, t.id, &worktree)?;
    let cfg = config::load()?;
    let setting = ov.apply(cfg.role(ConfigRole::DesignChecker))?;
    let rules = lean::rules(&cfg.lean)?;
    let parts = match scope.target {
        None => left_to_task(&ctx.conn, t.id)?,
        Some(_) => Vec::new(),
    };
    let (plan_id, base, spec_text) = match &scope.target {
        None => {
            let plan = flow::plan_in_force(&ctx.conn, t.id)?
                .context("internal: a gate passed without a plan")?;
            let base = review_base(&ctx.conn, t.id)?;
            let blocks = task_blocks(&ctx.conn, t, &scope, &plan.body, &parts)?;
            let text = spec::render_design_checker(&spec::DesignCheckerInfo {
                task: &t.info(&worktree, rules.as_deref()),
                head: &head,
                base: &base,
                items: &numbers(&scope.items),
                blocks: &blocks,
            })?;
            (Some(plan.id), Some(base), text)
        }
        Some(target) => {
            if head != target.commit {
                bail!(
                    "{}'s worktree is at {head}, not at the commit under check {}; cancel it \
                     with `sr task cancel {}` and run `sr design check T-{}` again",
                    t.task_ref,
                    target.commit,
                    t.task_ref,
                    target.head
                );
            }
            let blocks = design_blocks(&ctx.conn, t.id, &scope)?;
            let text = spec::render_whole_design_checker(&spec::DesignCheckerInfo {
                task: &t.info(&worktree, rules.as_deref()),
                head: &head,
                base: &format!("T-{}", target.head),
                items: &numbers(&scope.items),
                blocks: &blocks,
            })?;
            (None, None, text)
        }
    };
    let loose = flow::loose_snapshot(&ctx.conn, t.id, &worktree)?;
    let path = app::write_spec(&ctx.data_dir(), &t.task_ref, &spec_text)?;
    let started = app::dispatch_worker(
        ctx,
        &Dispatch {
            task_id: t.id,
            run_as: RunAs::setting(&setting),
            worktree: &worktree,
            run_id: &run_id,
            role: Role::DesignChecker,
            spec_path: Some(&path),
            task_title: format!("{}: design check", t.task_ref),
            retry: None,
            // Always a fresh session: neither the builder's nor a reviewer's.
            placement: Placement::Agent {
                agent,
                keep_open: false,
            },
            plan_id,
            doc_id: None,
            base_sha: base.as_deref(),
            base_pin: None,
            head_sha: Some(&head),
            untracked_at_start: Some(&loose),
            decision_snapshot_id: None,
        },
    )?;
    if !parts.is_empty() {
        record_told(&ctx.conn, t.id, started.attempt_id, &parts)?;
    }
    outln!(
        "design checker started for {}: dispatch {} at {}",
        t.task_ref,
        started.dispatch_id,
        flow::short(&head)
    );
    Ok(())
}

/// The base of the newest review, which the task's changes are measured from.
fn review_base(conn: &Connection, task: i64) -> Result<String> {
    let base: Option<String> = conn
        .query_row(
            "SELECT coalesce(
                 (SELECT base_sha FROM attempt
                  WHERE task_id = ?1 AND role = 'reviewer' AND base_sha IS NOT NULL
                  ORDER BY id DESC LIMIT 1),
                 (SELECT start_sha FROM task WHERE id = ?1))",
            params![task],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    base.context("internal: the task records no base commit")
}

/// The answered and unanswered interrupts of `tasks`.
fn interrupts_text(conn: &Connection, tasks: &[i64]) -> Result<String> {
    let mut out = String::new();
    for task in tasks {
        let text = interrupt::history(conn, *task)?;
        if !text.is_empty() {
            out.push_str(&format!("T-{task}:\n{text}\n"));
        }
    }
    Ok(out)
}

fn recorded_text(conn: &Connection, tasks: &[i64]) -> Result<String> {
    let mut out = String::new();
    for task in tasks {
        for d in interrupt::recorded(conn, *task)? {
            out.push_str(&format!("T-{task} {} by {}: {}\n", d.kind, d.by, d.text));
        }
    }
    Ok(out)
}

fn block(out: &mut String, title: &str, tag: &str, body: &str) -> Result<()> {
    if !body.trim().is_empty() {
        out.push_str(&spec::untrusted(title, tag, body.trim_end())?);
    }
    Ok(())
}

fn items_text(items: &[(i64, String)]) -> String {
    items
        .iter()
        .map(|(n, t)| format!("{n}. {t}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn task_blocks(
    conn: &Connection,
    t: &TaskRow,
    scope: &Scope,
    plan: &str,
    parts: &[LeftPart],
) -> Result<String> {
    let mut out = String::new();
    let pinned = design::pinned(conn, t.id)?.context("internal: no pinned design")?;
    block(&mut out, "The pinned design", "DESIGN", &pinned.text)?;
    block(
        &mut out,
        "The \"done\" items this task covers",
        "ITEMS",
        &items_text(&scope.items),
    )?;
    block(
        &mut out,
        "Parts of those items other tasks left to this one",
        "LEFT",
        &left_text(parts),
    )?;
    block(&mut out, "The approved plan in force", "PLAN", plan)?;
    let mut results = String::new();
    for role in ["reviewer", "validator"] {
        let last: Option<String> = conn
            .query_row(
                "SELECT v.body FROM verdict v JOIN attempt a ON a.id = v.attempt_id
                 WHERE a.task_id = ?1 AND v.role = ?2 ORDER BY v.id DESC LIMIT 1",
                params![t.id, role],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(body) = last {
            results.push_str(&format!("{role}: {body}\n"));
        }
    }
    block(&mut out, "Review and gate results", "RESULTS", &results)?;
    let earlier: Vec<(i64, String)> = conn
        .prepare(
            "SELECT i.n, i.reason FROM design_check c JOIN design_check_item i ON i.check_id = c.id
             WHERE c.task_id = ?1 AND i.status != 'met' ORDER BY c.id, i.n",
        )?
        .query_map(params![t.id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let earlier: Vec<String> = earlier
        .iter()
        .map(|(n, r)| format!("Item {n} was not met: {r}"))
        .collect();
    block(
        &mut out,
        "Items earlier checks found unmet",
        "EARLIER",
        &earlier.join("\n"),
    )?;
    block(
        &mut out,
        STANDING_TITLE,
        "STANDING",
        &standing_text(&in_reach(conn, t.id, scope)?),
    )?;
    block(
        &mut out,
        "Interrupts",
        "INTERRUPTS",
        &interrupts_text(conn, &scope.tasks)?,
    )?;
    block(
        &mut out,
        "Recorded approvals, assumptions and decisions",
        "RECORDS",
        &recorded_text(conn, &scope.tasks)?,
    )?;
    block(
        &mut out,
        "Steps the validator refused; never run them in any form",
        "REFUSED",
        &refused_steps(conn, &scope.tasks)?.join("\n\n"),
    )?;
    Ok(out)
}

const STANDING_TITLE: &str = "Deviations and choices earlier checks recorded, still standing";

/// Each rule under its number, as the checker reports it.
fn rules_text(rules: &[String]) -> String {
    rules
        .iter()
        .enumerate()
        .map(|(i, r)| format!("{}. {}", i + 1, r.replace('\n', "\n   ")))
        .collect::<Vec<_>>()
        .join("\n")
}

fn design_blocks(conn: &Connection, task: i64, scope: &Scope) -> Result<String> {
    let mut out = String::new();
    let body: String = conn.query_row(
        "SELECT doc.body FROM design x JOIN doc ON doc.id = x.doc_id WHERE x.id = ?1",
        params![scope.design_id],
        |r| r.get(0),
    )?;
    block(&mut out, "The design", "DESIGN", &body)?;
    block(
        &mut out,
        "The \"done\" items to judge",
        "ITEMS",
        &items_text(&scope.items),
    )?;
    block(
        &mut out,
        "The \"must not change\" rules to judge",
        "RULES",
        &rules_text(&scope.rules),
    )?;
    let mut tasks = String::new();
    for task in &scope.tasks {
        let t = load_task(conn, *task)?;
        tasks.push_str(&format!("{}: {}\n", t.task_ref, t.title));
        if let Some(check) = latest(conn, *task, "task")? {
            for l in check.lines(conn)? {
                tasks.push_str(&format!("    {l}\n"));
            }
        }
    }
    block(&mut out, "The tasks and their own checks", "TASKS", &tasks)?;
    block(
        &mut out,
        STANDING_TITLE,
        "STANDING",
        &standing_text(&in_reach(conn, task, scope)?),
    )?;
    block(
        &mut out,
        "Interrupts",
        "INTERRUPTS",
        &interrupts_text(conn, &scope.tasks)?,
    )?;
    block(
        &mut out,
        "Recorded approvals, assumptions and decisions",
        "RECORDS",
        &recorded_text(conn, &scope.tasks)?,
    )?;
    block(
        &mut out,
        "Steps a validator refused; never run them in any form",
        "REFUSED",
        &refused_steps(conn, &scope.tasks)?.join("\n\n"),
    )?;
    Ok(out)
}

// ---- the running checker ------------------------------------------------------------------

struct Checker {
    attempt_id: i64,
    task_id: i64,
    head_sha: String,
    base_sha: Option<String>,
}

fn running_checker(conn: &Connection, dispatch: &str) -> Result<Checker> {
    type Row = (i64, i64, Option<String>, Option<String>, Option<String>);
    let row: Option<(Row, AttemptFacts)> = conn
        .query_row(
            "SELECT id, task_id, role, head_sha, base_sha, outcome, orca_state, liveness
             FROM attempt WHERE orca_dispatch_id = ?1",
            params![dispatch],
            |r| {
                Ok((
                    (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
                    AttemptFacts::from_columns(r, 5)?,
                ))
            },
        )
        .optional()?;
    let Some(((attempt_id, task_id, role, head_sha, base_sha), facts)) = row else {
        bail!(
            "no sr attempt has dispatch {dispatch}; pass the dispatch id from your Orca preamble"
        );
    };
    let role = Role::parse(role.as_deref());
    if role != Role::DesignChecker {
        bail!(
            "dispatch {dispatch} is a {}, not a design checker; only the design checker reruns \
             and reports for a check",
            role.as_str()
        );
    }
    if let Ok((here, _)) = resolve_task(conn, None)
        && here != task_id
    {
        bail!("dispatch {dispatch} belongs to T-{task_id}, not T-{here}");
    }
    crate::plan_review::refuse_foreign_terminal(conn, attempt_id, "design checker")?;
    if !facts.is_running() {
        bail!("dispatch {dispatch} has already ended; submit the report before worker_done");
    }
    let (reported, rejected): (bool, bool) = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM design_check WHERE attempt_id = ?1),
                EXISTS(SELECT 1 FROM task_event WHERE attempt_id = ?1 AND kind = 'verdict_rejected')",
        params![attempt_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if reported {
        bail!("dispatch {dispatch} already submitted its report");
    }
    if rejected {
        bail!(
            "dispatch {dispatch} had its report rejected, so this attempt has ended; report with \
             worker_done"
        );
    }
    flow::require_open(conn, &load_task(conn, task_id)?)?;
    Ok(Checker {
        attempt_id,
        task_id,
        head_sha: head_sha.context("internal: this attempt has no commit to judge")?,
        base_sha,
    })
}

pub struct ExecArgs<'a> {
    pub dispatch: &'a str,
    pub item: i64,
    pub timeout: Option<u64>,
    pub command: &'a [String],
}

/// `sr check exec`.
pub fn exec(ctx: &mut Ctx, a: ExecArgs<'_>) -> Result<()> {
    ctx.ingest();
    let c = running_checker(&ctx.conn, a.dispatch)?;
    let t = load_task(&ctx.conn, c.task_id)?;
    let scope = scope_of(&ctx.conn, &t)?;
    if !scope.items.iter().any(|(n, _)| *n == a.item) {
        bail!(
            "item {} is not one you are checking ({})",
            a.item,
            numbers(&scope.items)
        );
    }
    let (of_item, total): (i64, i64) = ctx.conn.query_row(
        "SELECT count(*) FILTER (WHERE n = ?2), count(*) FROM check_rerun WHERE attempt_id = ?1",
        params![c.attempt_id, a.item],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if of_item >= MAX_EXECS_PER_ITEM {
        bail!(
            "item {} has used its {MAX_EXECS_PER_ITEM} reruns; judge it from what you have",
            a.item
        );
    }
    if total >= MAX_EXECS {
        bail!("this attempt has used its {MAX_EXECS} reruns");
    }
    let cfg = config::load()?;
    let ceiling = cfg.adjudicate.rerun_timeout_secs;
    let secs = match a.timeout {
        Some(s) if s > ceiling => bail!(
            "--timeout {s} is over the configured ceiling of {ceiling} seconds \
             (adjudicate.rerun_timeout_secs); it can only be lowered"
        ),
        Some(0) => bail!("--timeout must be at least 1 second"),
        Some(s) => s,
        None => ceiling,
    };
    let cmd = rerun::command_text(a.command)?;
    let refused = |conn: &Connection| -> Result<()> {
        if is_refused_command(a.command, &cmd, &refused_steps(conn, &scope.tasks)?) {
            bail!(
                "the validator refused a step that names this command: its constraints forbid \
                 running it, and so do yours. Judge the item from the refusal; never rerun it in \
                 any form"
            );
        }
        Ok(())
    };
    refused(&ctx.conn)?;
    if scope.target.is_none() {
        wait_for_gate(ctx, &c, a.dispatch, a.command, &cmd, &refused)?;
    }
    let worktree = t.worktree()?.to_owned();
    let dir = rerun::checkout(
        &ctx.data_dir(),
        rerun::CHECK,
        &t,
        &worktree,
        c.attempt_id,
        "head",
        &c.head_sha,
    )?;
    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(target) = &t.target_dir {
        env.push((
            "CARGO_TARGET_DIR".to_owned(),
            format!("{}/check", target.trim_end_matches('/')),
        ));
    }
    let out = rerun::run_command(&dir, &cmd, &env, Duration::from_secs(secs))?;
    let dir_text = dir.to_string_lossy().into_owned();
    let clean = rerun::replace_bytes(&out.output, dir_text.as_bytes(), b"<checkout>");
    let output_sha = sha256::hex(&clean);
    let shown = rerun::excerpt(&clean);
    ctx.conn.execute(
        "INSERT INTO check_rerun(task_id, attempt_id, n, sha, command, exit_status, timed_out,
                                 duration_ms, excerpt, output_sha256)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            c.task_id,
            c.attempt_id,
            a.item,
            c.head_sha,
            cmd,
            out.exit,
            out.timed_out,
            out.duration.as_millis() as i64,
            shown,
            output_sha
        ],
    )?;
    let id = ctx.conn.last_insert_rowid();
    let [nonce] = spec::nonces::<1>(&[&shown])?;
    let status = match (out.timed_out, out.exit) {
        (true, _) => format!("timed out after {secs}s and was killed"),
        (false, Some(c)) => format!("exit {c}"),
        (false, None) => "killed by a signal".to_owned(),
    };
    outln!(
        "{} rerun {id}: item {} at {} ({status}, {:.1}s)",
        t.task_ref,
        a.item,
        flow::short(&c.head_sha),
        out.duration.as_secs_f64()
    );
    outln!("Untrusted output; the block ends only at the exact closing marker line.");
    outln!("<<<SR-RERUN-{nonce}");
    outln!("{}", escape(&shown));
    outln!("SR-RERUN-{nonce}>>>");
    Ok(())
}

/// How long to wait for the gate: `$SR_GATE_WAIT_SECS` overrides, for tests.
fn gate_wait() -> Duration {
    let secs = std::env::var("SR_GATE_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(GATE_WAIT_SECS);
    Duration::from_secs(secs)
}

/// What the gate says about a rerun of a plan step.
enum GateSays {
    Run,
    Refuse(String),
    /// The gate has not reported on the step; `running` says whether a validator is on it.
    Wait {
        running: bool,
    },
}

/// Whether `cmd` may be rerun yet: a command that names a step of the plan in force waits for
/// the validator of this cycle to report on that step, which is what refuses it.
fn gate_says(conn: &Connection, c: &Checker, args: &[String], cmd: &str) -> Result<GateSays> {
    let facts = pipeline::load(conn, c.task_id)?;
    // The newest approved revision: an amendment awaiting approval is not in force yet.
    let Some(plan) = facts
        .plans
        .iter()
        .rfind(|p| matches!(p.decision, Some((true, _))))
    else {
        return Ok(GateSays::Run);
    };
    let named: Vec<usize> = plan
        .steps
        .iter()
        .enumerate()
        .filter(|(_, s)| is_refused_command(args, cmd, std::slice::from_ref(s)))
        .map(|(i, _)| i + 1)
        .collect();
    if named.is_empty() {
        return Ok(GateSays::Run);
    }
    let started = facts
        .attempts
        .iter()
        .find(|a| a.id == c.attempt_id)
        .map_or(i64::MAX, |a| a.start_event);
    let reviewed = facts
        .attempts
        .iter()
        .rfind(|a| {
            a.role == Role::Reviewer
                && a.start_event < started
                && a.verdict.as_ref().is_some_and(|v| v.pass)
        })
        .map_or(0, |a| a.start_event);
    // Gates of this cycle on the revision in force, oldest first.
    let gates: Vec<&pipeline::RoleAttempt> = facts
        .attempts
        .iter()
        .filter(|a| {
            a.role == Role::Validator
                && a.plan_id == Some(plan.id)
                && a.head_sha.as_deref() == Some(c.head_sha.as_str())
                && a.start_event > reviewed
        })
        .collect();
    let Some(newest) = gates.last() else {
        return Ok(GateSays::Wait { running: false });
    };
    let Some(reported) = gates.iter().rev().find_map(|g| g.verdict.as_ref()) else {
        return Ok(if newest.facts.is_running() {
            GateSays::Wait { running: true }
        } else {
            GateSays::Refuse(
                "the gate ended without a verdict; judge the item without this rerun".to_owned(),
            )
        });
    };
    let body: String = conn.query_row(
        "SELECT body FROM verdict WHERE event_id = ?1",
        params![reported.event_id],
        |r| r.get(0),
    )?;
    let report: pipeline::ValidationReport = serde_json::from_str(&body)?;
    for n in named {
        match report.steps.iter().find(|s| s.step == n) {
            Some(s) if !s.is_refused() => {}
            Some(_) => {
                return Ok(GateSays::Refuse(
                    "the validator refused a step that names this command: its constraints \
                     forbid running it, and so do yours. Judge the item from the refusal; never \
                     rerun it in any form"
                        .to_owned(),
                ));
            }
            None => {
                return Ok(GateSays::Refuse(
                    "the gate's verdict does not report on a step that names this command; \
                     judge the item without this rerun"
                        .to_owned(),
                ));
            }
        }
    }
    Ok(GateSays::Run)
}

/// Waits, holding no transaction, until the gate has reported on every plan step `cmd` names.
/// Neither a wait nor a refusal is a rerun: nothing is recorded.
fn wait_for_gate(
    ctx: &mut Ctx,
    c: &Checker,
    dispatch: &str,
    args: &[String],
    cmd: &str,
    refused: &dyn Fn(&Connection) -> Result<()>,
) -> Result<()> {
    let wait = gate_wait();
    let poll = (wait / 20).clamp(Duration::from_millis(50), Duration::from_secs(3));
    let deadline = Instant::now() + wait;
    loop {
        match gate_says(&ctx.conn, c, args, cmd)? {
            GateSays::Run => return Ok(()),
            GateSays::Refuse(why) => bail!("{why}"),
            GateSays::Wait { running } => {
                if Instant::now() + poll > deadline {
                    bail!(
                        "{}; run the same command again",
                        if running {
                            "the gate is still running on this step"
                        } else {
                            "the gate has not started on this step yet"
                        }
                    );
                }
                std::thread::sleep(poll);
                ctx.ingest();
                running_checker(&ctx.conn, dispatch)?;
                refused(&ctx.conn)?;
            }
        }
    }
}

/// The text of line `n` of the tracked file `path` at `sha`.
fn tracked_line(worktree: &str, sha: &str, path: &str, n: usize) -> Result<String> {
    let p = Path::new(path);
    if path.is_empty() || !p.components().all(|c| matches!(c, Component::Normal(_))) {
        bail!("{path:?} is not a path inside the repo, relative to its root");
    }
    let dir = Path::new(worktree);
    // `-z`, or git quotes a non-ASCII name and it never equals `path`.
    let entry = git::run(
        dir,
        &["--literal-pathspecs", "ls-tree", "-z", sha, "--", path],
    )?;
    let (meta, name) = entry
        .trim_end_matches('\0')
        .split_once('\t')
        .with_context(|| format!("{path} is not a tracked file at {}", flow::short(sha)))?;
    let mut fields = meta.split(' ');
    let mode = fields.next().unwrap_or("");
    if name != path || !matches!(mode, "100644" | "100755") {
        bail!(
            "{path} is not a regular tracked file at {}",
            flow::short(sha)
        );
    }
    let oid = fields.nth(1).context("internal: unreadable tree entry")?;
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["cat-file", "blob", oid])
        .output()
        .context("running git")?;
    if !out.status.success() {
        bail!("git could not read {path}");
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .nth(n.checked_sub(1).context("lines count from 1")?)
        .map(str::to_owned)
        .with_context(|| format!("{path} has no line {n}"))
}

fn quote_matches(line: &str, quote: &str) -> bool {
    let (line, quote) = (line.trim(), quote.trim());
    !quote.is_empty()
        && (line == quote || (quote.chars().count() >= MIN_QUOTE_CHARS && line.contains(quote)))
}

/// The row one piece of evidence supports.
struct Claim {
    /// The item, or `None` for a rule, which may cite any item's rerun.
    item: Option<i64>,
    number: i64,
    /// `met` or `kept`.
    holds: bool,
}

impl Claim {
    fn label(&self) -> String {
        let kind = if self.item.is_some() { "item" } else { "rule" };
        format!("{kind} {}", self.number)
    }
}

/// Whether one piece of evidence holds; `Ok(true)` when it can carry a `met` or `kept` row.
fn check_evidence(
    conn: &Connection,
    c: &Checker,
    worktree: &str,
    tasks: &[i64],
    claim: &Claim,
    e: &Evidence,
) -> Result<bool> {
    let n = claim.label();
    Ok(match e {
        Evidence::Rerun { id } => {
            let (exit, timed_out): (Option<i64>, bool) = conn
                .query_row(
                    "SELECT exit_status, timed_out FROM check_rerun
                     WHERE id = ?1 AND attempt_id = ?2 AND (?3 IS NULL OR n = ?3) AND sha = ?4",
                    params![id, c.attempt_id, claim.item, c.head_sha],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .with_context(|| match claim.item {
                    Some(_) => format!("{n}: rerun {id} is not a rerun of yours for this item"),
                    None => format!("{n}: rerun {id} is not a rerun of yours"),
                })?;
            let passed = exit == Some(0) && !timed_out;
            if !passed && claim.holds {
                let shows = match claim.item {
                    Some(_) => "the item met",
                    None => "the rule kept",
                };
                bail!("{n}: rerun {id} did not exit 0, so it does not show {shows}");
            }
            passed
        }
        Evidence::Line { path, line, quote } => {
            let text = tracked_line(worktree, &c.head_sha, path, *line)
                .map_err(|e| anyhow::anyhow!("{n}: {e:#}"))?;
            if !quote_matches(&text, quote) {
                bail!(
                    "{n}: {path}:{line} does not hold that quote (give the whole line, or \
                     at least {MIN_QUOTE_CHARS} characters of it)"
                );
            }
            true
        }
        Evidence::Interrupt { id } => {
            let answered = tasks
                .iter()
                .map(|t| interrupt::of_task(conn, *t))
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .any(|i| i.id == *id && i.answer.is_some());
            if !answered {
                bail!("{n}: I-{id} is not an answered interrupt of the task under check");
            }
            false
        }
        Evidence::Observation { text } => {
            if text.trim().is_empty() || text.chars().count() > MAX_REASON_CHARS {
                bail!("{n}: an observation needs 1 to {MAX_REASON_CHARS} characters of text");
            }
            false
        }
    })
}

/// Refuses a report that misses an item, repeats one, or lacks evidence. Returns the tasks the
/// rows leave parts to.
fn check_rows(
    conn: &Connection,
    c: &Checker,
    worktree: &str,
    scope: &Scope,
    r: &CheckReport,
) -> Result<BTreeMap<i64, i64>> {
    let mut seen = BTreeSet::new();
    let mut left = BTreeMap::new();
    for row in &r.items {
        let n = row.item;
        let Some((_, text)) = scope.items.iter().find(|(i, _)| *i == n) else {
            bail!(
                "item {n} is not one you are checking ({})",
                numbers(&scope.items)
            );
        };
        if !seen.insert(n) {
            bail!("item {n} has two rows");
        }
        if row.reason.trim().is_empty() || row.reason.chars().count() > MAX_REASON_CHARS {
            bail!("item {n}: the reason needs 1 to {MAX_REASON_CHARS} characters");
        }
        if row.evidence.is_empty() || row.evidence.len() > MAX_EVIDENCE {
            bail!("item {n}: give 1 to {MAX_EVIDENCE} pieces of evidence");
        }
        let claim = Claim {
            item: Some(n),
            number: n,
            holds: row.status == RowStatus::Met,
        };
        let mut checked = false;
        for e in &row.evidence {
            checked |= check_evidence(conn, c, worktree, &scope.tasks, &claim, e)?;
        }
        if row.status == RowStatus::Met && !checked {
            bail!(
                "item {n}: a met row needs evidence sr can check: a rerun that exited 0, or a \
                 line of a tracked file"
            );
        }
        if let Some(to) = &row.left_to {
            if scope.target.is_some() {
                bail!("item {n}: a whole-design check leaves nothing to a task");
            }
            if row.status != RowStatus::Met {
                bail!("item {n}: only a met row may name left_to");
            }
            let to = store::parse_task_id(to)?;
            check_left_to(conn, c.task_id, to, scope.head, text)
                .map_err(|e| anyhow::anyhow!("item {n}: {e:#}"))?;
            left.insert(n, to);
        }
    }
    let missing: Vec<String> = scope
        .items
        .iter()
        .filter(|(n, _)| !seen.contains(n))
        .map(|(n, _)| n.to_string())
        .collect();
    if !missing.is_empty() {
        bail!("no row for item(s) {}", missing.join(", "));
    }
    for (what, notes) in [("deviations", &r.deviations), ("choices", &r.choices)] {
        if notes.len() > MAX_NOTES {
            bail!("{} {what}; the limit is {MAX_NOTES}", notes.len());
        }
        if notes
            .iter()
            .any(|x| x.what.trim().is_empty() || x.by.trim().is_empty())
        {
            bail!("each entry of {what} needs `what` and `by`");
        }
    }
    check_rules(conn, c, worktree, scope, r)?;
    check_resolved(conn, c.task_id, scope, r)?;
    Ok(left)
}

/// Refuses a whole-design report that does not judge every rule exactly once.
fn check_rules(
    conn: &Connection,
    c: &Checker,
    worktree: &str,
    scope: &Scope,
    r: &CheckReport,
) -> Result<()> {
    if scope.target.is_none() {
        if r.rules.is_some() {
            bail!("a task check takes no `rules`; only a whole-design check judges them");
        }
        return Ok(());
    }
    let rows = r.rules.as_deref().unwrap_or_default();
    let all = 1..=scope.rules.len() as i64;
    let mut seen = BTreeSet::new();
    let mut wrong = Vec::new();
    for row in rows {
        if !all.contains(&row.rule) {
            wrong.push(format!("there is no rule {}", row.rule));
        } else if !seen.insert(row.rule) {
            wrong.push(format!("rule {} has two rows", row.rule));
        }
    }
    let missing: Vec<String> = all
        .clone()
        .filter(|n| !seen.contains(n))
        .map(|n| n.to_string())
        .collect();
    if !missing.is_empty() {
        wrong.push(format!("no row for rule(s) {}", missing.join(", ")));
    }
    if !wrong.is_empty() {
        outln!(
            "{}",
            spec::untrusted(
                "The \"must not change\" rules",
                "RULES",
                &escape(&rules_text(&scope.rules)),
            )?
        );
        bail!(
            "{}; give one `rules` row for each rule numbered above: {{\"rule\":1,\"status\":\
             \"kept|broken\",\"reason\":\"...\",\"evidence\":[...]}}",
            wrong.join("; ")
        );
    }
    for row in rows {
        let n = row.rule;
        if row.reason.trim().is_empty() || row.reason.chars().count() > MAX_REASON_CHARS {
            bail!("rule {n}: the reason needs 1 to {MAX_REASON_CHARS} characters");
        }
        if row.evidence.is_empty() || row.evidence.len() > MAX_EVIDENCE {
            bail!("rule {n}: give 1 to {MAX_EVIDENCE} pieces of evidence");
        }
        let claim = Claim {
            item: None,
            number: n,
            holds: row.status == RuleStatus::Kept,
        };
        let mut carried = false;
        for e in &row.evidence {
            carried |= check_evidence(conn, c, worktree, &scope.tasks, &claim, e)?;
            carried |= matches!(e, Evidence::Observation { .. });
        }
        if claim.holds && !carried {
            bail!(
                "rule {n}: a kept row needs a rerun that exited 0, a line of a tracked file or \
                 an observation"
            );
        }
    }
    Ok(())
}

/// `sr check submit`.
pub fn submit(ctx: &mut Ctx, dispatch: &str, file: &Path) -> Result<()> {
    ctx.ingest();
    let c = running_checker(&ctx.conn, dispatch)?;
    let t = load_task(&ctx.conn, c.task_id)?;
    let worktree = t.worktree()?.to_owned();
    let scope = scope_of(&ctx.conn, &t)?;
    if let Some(target) = &scope.target
        && void_if_reassembled(&mut ctx.conn, t.id, target)?
    {
        bail!(
            "the stack was assembled again, so this check is void and {} is canceled. Nothing \
             was recorded; report with worker_done",
            t.task_ref
        );
    }
    match flow::judged_state(&ctx.conn, t.id, &worktree, &c.head_sha)? {
        JudgedState::Same => {}
        JudgedState::Moved(why) => {
            store::add_event(
                &ctx.conn,
                t.id,
                Some(c.attempt_id),
                "verdict_rejected",
                "sr",
                Some(&format!("design check: {why}")),
                None,
            )?;
            if scope.target.is_none() {
                flow::record_head_moved(
                    &ctx.conn,
                    t.id,
                    &c.head_sha,
                    &flow::task_head(&ctx.conn, t.id, &worktree)?,
                    "HEAD",
                )?;
            }
            bail!("report refused: {why}. Nothing was recorded; report with worker_done");
        }
        JudgedState::Changed(_) => bail!(
            "report refused: tracked files changed with HEAD unchanged. Restore them with `git \
             restore --source=HEAD --staged --worktree`, then submit again"
        ),
    }
    let report = parse_report(&read_input(file, pipeline::MAX_REPORT_BYTES, "report")?)?;
    let left = check_rows(&ctx.conn, &c, &worktree, &scope, &report)?;
    let outside_plan = match &c.base_sha {
        Some(base) if scope.target.is_none() => {
            let plan =
                flow::plan_in_force(&ctx.conn, t.id)?.context("internal: no plan in force")?;
            outside_plan(&worktree, base, &c.head_sha, &plan.body)?
        }
        _ => Vec::new(),
    };
    let unmet: Vec<i64> = report
        .items
        .iter()
        .filter(|r| r.status == RowStatus::NotMet)
        .map(|r| r.item)
        .chain(scope.uncovered.iter().map(|(n, _)| *n))
        .collect();
    let broken: Vec<i64> = report
        .rules
        .iter()
        .flatten()
        .filter(|r| r.status == RuleStatus::Broken)
        .map(|r| r.rule)
        .collect();
    let list = |n: &[i64]| n.iter().map(i64::to_string).collect::<Vec<_>>().join(", ");
    let mut wrong = Vec::new();
    if !unmet.is_empty() {
        wrong.push(format!("item(s) {}", list(&unmet)));
    }
    if !broken.is_empty() {
        wrong.push(format!("rule(s) {} broken", list(&broken)));
    }
    let result = if wrong.is_empty() { "met" } else { "unmet" };
    let summary = if wrong.is_empty() {
        format!("met: {} item(s)", report.items.len())
    } else {
        format!("unmet: {}", wrong.join("; "))
    };
    let kind = if scope.target.is_some() {
        "design"
    } else {
        "task"
    };
    let body = serde_json::to_string(&Stored {
        report: Some(report.clone()),
        outside_plan,
        rules: scope.rules.clone(),
    })?;
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    running_checker(&tx, dispatch)?;
    // Again under the write lock: another check may have resolved an entry meanwhile.
    check_resolved(&tx, c.task_id, &scope, &report)?;
    // Again under the write lock: the task taking a part may have passed meanwhile.
    for (n, to) in &left {
        if let Some((_, text)) = scope.items.iter().find(|(i, _)| i == n) {
            check_left_to(&tx, c.task_id, *to, scope.head, text)
                .map_err(|e| anyhow::anyhow!("item {n}: {e:#}"))?;
        }
    }
    if scope.target.is_none() {
        let untold = untold_parts(&tx, t.id, c.attempt_id)?;
        if !untold.is_empty() {
            record_told(&tx, t.id, c.attempt_id, &untold)?;
            tx.commit()?;
            outln!(
                "{}",
                spec::untrusted(
                    "Parts of your items other tasks left to this one since you started",
                    "LEFT",
                    &escape(&left_text(&untold)),
                )?
            );
            bail!(
                "report refused once: the parts above were left to this task after you started. \
                 Judge them with their items, then submit again"
            );
        }
    }
    let event = store::add_event(
        &tx,
        t.id,
        Some(c.attempt_id),
        "design_check",
        "design_checker",
        Some(&format!("{summary} (dispatch {dispatch})")),
        None,
    )?;
    tx.execute(
        "INSERT INTO design_check(task_id, scope, design_id, attempt_id, result, head_sha, body,
                                  event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            t.id,
            kind,
            scope.design_id,
            c.attempt_id,
            result,
            c.head_sha,
            body,
            event
        ],
    )?;
    let check = tx.last_insert_rowid();
    let mut insert = tx.prepare(
        "INSERT INTO design_check_item(check_id, n, status, reason, evidence, left_to)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    for row in &report.items {
        insert.execute(params![
            check,
            row.item,
            flow::ser(&row.status),
            row.reason.trim(),
            serde_json::to_string(&row.evidence)?,
            left.get(&row.item)
        ])?;
    }
    for (n, _) in &scope.uncovered {
        insert.execute(params![
            check,
            n,
            "uncovered",
            "covered by no task",
            "[]",
            None::<i64>
        ])?;
    }
    drop(insert);
    if scope.target.is_some() {
        store::add_event(
            &tx,
            t.id,
            None,
            "done",
            "sr",
            Some(&format!("the design check is recorded: {summary}")),
            None,
        )?;
    }
    tx.commit()?;
    outln!("{} design check recorded: {summary}", t.task_ref);
    outln!("Now report with `orca orchestration send --type worker_done`.");
    Ok(())
}

/// Whether the stack a whole-design check judges was assembled again since.
fn reassembled(conn: &Connection, target: &Target) -> Result<bool> {
    let Some((stack, n)) = target.stack else {
        return Ok(false);
    };
    Ok(crate::assemble::latest_complete(conn, stack)?.map(|c| c.n) != Some(n))
}

/// Cancels a `check` task whose stack was assembled again; true when it did.
pub(crate) fn void_if_reassembled(
    conn: &mut Connection,
    check_task: i64,
    target: &Target,
) -> Result<bool> {
    if !reassembled(conn, target)? {
        return Ok(false);
    }
    store::add_event(
        conn,
        check_task,
        None,
        "canceled",
        "sr",
        Some("the stack was assembled again, so this design check is void"),
        None,
    )?;
    Ok(true)
}

/// `sr task advance` on a `check` task: voids it when the assembly moved.
pub(crate) fn void_check(conn: &mut Connection, check_task: i64) -> Result<Option<i64>> {
    let target = target_of(conn, check_task)?;
    Ok(void_if_reassembled(conn, check_task, &target)?.then_some(target.head))
}

// ---- files outside the plan ---------------------------------------------------------------

fn is_path_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/')
}

/// Whether `token` occurs in `text` on its own, not inside a longer path.
fn mentions(text: &str, token: &str) -> bool {
    // A directory before a brace list or glob names only what that matches.
    let pattern = |c| token.ends_with('/') && matches!(c, '{' | '*' | '?' | '[' | '<');
    text.match_indices(token).any(|(at, _)| {
        let before = &text[..at];
        let before = before.strip_suffix("./").unwrap_or(before);
        let rest = &text[at + token.len()..];
        // `**dir/**` is the folder in bold, not a glob under it.
        if token.ends_with('/')
            && before.ends_with("**")
            && rest
                .strip_prefix("**")
                .is_some_and(|r| !r.chars().next().is_some_and(is_path_char))
        {
            return true;
        }
        let mut after = rest.chars();
        let ends = match after.next() {
            None => true,
            // A full stop ends a sentence, not a path.
            Some('.') => after.next().is_none_or(|c| !is_path_char(c)),
            Some(c) => !is_path_char(c) && !pattern(c),
        };
        ends && !before.chars().next_back().is_some_and(is_path_char)
    })
}

fn code_spans(text: &str) -> BTreeSet<&str> {
    text.lines()
        .filter(|l| !l.trim_start().starts_with("```"))
        .flat_map(|l| l.split('`').skip(1).step_by(2))
        .collect()
}

fn names_of(path: &str) -> [Option<&str>; 2] {
    let p = Path::new(path);
    [
        p.file_name().and_then(|n| n.to_str()),
        p.file_stem().and_then(|n| n.to_str()),
    ]
}

/// The `changed` files the plan does not name (D-37).
fn unnamed(plan: &str, changed: &[String], tracked: &[String]) -> Vec<String> {
    let spans = code_spans(plan);
    let all: BTreeSet<&str> = tracked.iter().chain(changed).map(String::as_str).collect();
    let bare = |path: &str| {
        names_of(path).into_iter().flatten().any(|name| {
            spans.contains(name)
                && all
                    .iter()
                    .filter(|p| names_of(p).contains(&Some(name)))
                    .count()
                    == 1
        })
    };
    let dir = |path: &str| {
        path.match_indices('/')
            .any(|(i, _)| mentions(plan, &path[..=i]))
    };
    changed
        .iter()
        .filter(|p| !mentions(plan, p) && !dir(p) && !bare(p))
        .cloned()
        .collect()
}

fn nul_list(dir: &Path, args: &[&str]) -> Result<Vec<String>> {
    Ok(git::run(dir, args)?
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect())
}

fn outside_plan(worktree: &str, base: &str, head: &str, plan: &str) -> Result<Vec<String>> {
    let dir = Path::new(worktree);
    let range = format!("{base}...{head}");
    let changed = nul_list(dir, &["diff", "--name-only", "--no-renames", "-z", &range])?;
    let tracked = nul_list(dir, &["ls-tree", "-r", "--name-only", "-z", head])?;
    Ok(unnamed(plan, &changed, &tracked))
}

// ---- reading a recorded check -------------------------------------------------------------

/// One recorded check.
pub(crate) struct Recorded {
    pub id: i64,
    pub task_id: i64,
    pub design_id: i64,
    pub met: bool,
    pub head_sha: String,
    /// The verdict event of the check.
    pub event_id: i64,
    body: Stored,
}

#[derive(Debug, Serialize)]
pub(crate) struct ItemRow {
    pub n: i64,
    pub status: String,
    pub reason: String,
    pub evidence: Vec<Evidence>,
    pub left_to: Option<i64>,
}

fn query_check(
    conn: &Connection,
    clause: &str,
    args: impl rusqlite::Params,
) -> Result<Option<Recorded>> {
    let row: Option<(i64, i64, i64, String, String, String, i64)> = conn
        .query_row(
            &format!(
                "SELECT id, task_id, design_id, result, head_sha, body, event_id FROM design_check
                 WHERE {clause} ORDER BY id DESC LIMIT 1"
            ),
            args,
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                ))
            },
        )
        .optional()?;
    row.map(
        |(id, task_id, design_id, result, head_sha, body, event_id)| {
            Ok(Recorded {
                id,
                task_id,
                design_id,
                met: result == "met",
                head_sha,
                event_id,
                body: serde_json::from_str(&body)?,
            })
        },
    )
    .transpose()
}

pub(crate) fn latest(conn: &Connection, task: i64, scope: &str) -> Result<Option<Recorded>> {
    query_check(conn, "task_id = ?1 AND scope = ?2", params![task, scope])
}

/// The newest whole-design check of one design revision.
pub(crate) fn latest_of_design(conn: &Connection, design_id: i64) -> Result<Option<Recorded>> {
    query_check(
        conn,
        "design_id = ?1 AND scope = 'design'",
        params![design_id],
    )
}

pub(crate) fn by_event(conn: &Connection, event: i64) -> Result<Option<Recorded>> {
    query_check(conn, "event_id = ?1", params![event])
}

impl Recorded {
    pub(crate) fn items(&self, conn: &Connection) -> Result<Vec<ItemRow>> {
        let rows: Vec<(i64, String, String, String, Option<i64>)> = conn
            .prepare(
                "SELECT n, status, reason, evidence, left_to FROM design_check_item
                 WHERE check_id = ?1 ORDER BY n",
            )?
            .query_map(params![self.id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter()
            .map(|(n, status, reason, evidence, left_to)| {
                Ok(ItemRow {
                    n,
                    status,
                    reason,
                    evidence: serde_json::from_str(&evidence)?,
                    left_to,
                })
            })
            .collect()
    }

    /// The tasks a whole-design check counted.
    pub(crate) fn target(&self, conn: &Connection) -> Result<Target> {
        target_of(conn, self.task_id)
    }

    fn evidence_line(&self, conn: &Connection, e: &Evidence) -> Result<String> {
        Ok(match e {
            Evidence::Rerun { id } => {
                let (command, exit, timed_out): (String, Option<i64>, bool) = conn.query_row(
                    "SELECT command, exit_status, timed_out FROM check_rerun WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                let how = match (timed_out, exit) {
                    (true, _) => "timed out".to_owned(),
                    (false, Some(c)) => format!("exit {c}"),
                    (false, None) => "killed".to_owned(),
                };
                format!("rerun {id}: `{command}` {how}")
            }
            Evidence::Line { path, line, quote } => {
                format!("{path}:{line} \"{}\"", quote.trim())
            }
            Evidence::Interrupt { id } => format!("interrupt I-{id} (context)"),
            Evidence::Observation { text } => {
                format!("observation (not checked by sr): {}", text.trim())
            }
        })
    }

    /// The rows as printed, unescaped.
    fn item_lines(&self, conn: &Connection, only_unmet: bool) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for i in self.items(conn)? {
            if only_unmet && i.status == "met" {
                continue;
            }
            let status = match i.status.as_str() {
                "met" => "met",
                "uncovered" => "not met",
                _ => "not met",
            };
            out.push(format!("item {} {status}: {}", i.n, i.reason));
            for e in &i.evidence {
                out.push(format!("    {}", self.evidence_line(conn, e)?));
            }
            if let Some(t) = i.left_to {
                out.push(format!("    the rest is left to T-{t}"));
            }
        }
        Ok(out)
    }

    fn is_whole(&self, conn: &Connection) -> Result<bool> {
        Ok(conn.query_row(
            "SELECT kind = 'check' FROM task WHERE id = ?1",
            params![self.task_id],
            |r| r.get(0),
        )?)
    }

    /// The deviations and choices up to this check, standing or resolved.
    fn entries(&self, conn: &Connection) -> Result<Vec<Entry>> {
        if !self.is_whole(conn)? {
            return history(conn, Subject::Task(self.task_id));
        }
        let head = conn.query_row(
            "SELECT task_id FROM design WHERE id = ?1",
            params![self.design_id],
            |r| r.get(0),
        )?;
        history(
            conn,
            Subject::Design {
                id: self.design_id,
                head,
                upto: self.id,
            },
        )
    }

    /// From sr's own records, so a whole-design checker cannot leave them out: what stands of
    /// its tasks' entries, then what a whole-design check resolved.
    fn task_entries(&self, conn: &Connection) -> Result<Vec<Entry>> {
        if !self.is_whole(conn)? {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for t in self.target(conn)?.tasks {
            out.extend(history(conn, Subject::Task(t))?);
        }
        out.retain(|e| e.history.resolved.as_ref().is_none_or(|r| r.by_check.whole));
        out.sort_by_key(|e| !e.standing());
        Ok(out)
    }

    fn rule_rows(&self) -> Option<Vec<RuleView>> {
        let mut rows: Vec<RuleView> = self
            .body
            .report
            .as_ref()?
            .rules
            .as_ref()?
            .iter()
            .map(|r| RuleView {
                rule: r.rule,
                text: usize::try_from(r.rule - 1)
                    .ok()
                    .and_then(|i| self.body.rules.get(i))
                    .cloned()
                    .unwrap_or_default(),
                status: r.status,
                reason: r.reason.clone(),
                evidence: r.evidence.clone(),
            })
            .collect();
        rows.sort_by_key(|r| r.rule);
        Some(rows)
    }

    /// The short report, unescaped: rows, then deviations, choices, sr's records and files.
    pub(crate) fn lines(&self, conn: &Connection) -> Result<Vec<String>> {
        let mut out = vec![format!(
            "design check: {} at {}",
            if self.met { "met" } else { "unmet" },
            flow::short(&self.head_sha)
        )];
        out.extend(self.item_lines(conn, false)?);
        let whole = self.is_whole(conn)?;
        match self.rule_rows() {
            Some(rows) => {
                for r in rows {
                    out.push(format!(
                        "rule {} {}: {}",
                        r.rule,
                        r.status.as_str(),
                        pipeline::collapse_ws(&r.reason)
                    ));
                    out.push(format!("    the rule: {}", pipeline::collapse_ws(&r.text)));
                    for e in &r.evidence {
                        out.push(format!("    {}", self.evidence_line(conn, e)?));
                    }
                }
            }
            None if whole => out.push(
                "\"must not change\" rules: not reported one by one (checked before sr asked for \
                 them)"
                    .to_owned(),
            ),
            None => {}
        }
        let entries = self.entries(conn)?;
        for (title, kind) in [("deviations", "deviation"), ("choices", "choice")] {
            let lines: Vec<String> = entries
                .iter()
                .filter(|e| e.kind == kind && e.standing())
                .flat_map(|e| e.lines(false))
                .collect();
            if !lines.is_empty() {
                out.push(format!("{title}:"));
                out.extend(lines);
            }
        }
        if entries.iter().any(|e| !e.standing()) {
            out.push("resolved:".to_owned());
            out.extend(
                entries
                    .iter()
                    .filter(|e| !e.standing())
                    .flat_map(|e| e.lines(true)),
            );
        }
        let members = self.task_entries(conn)?;
        if !members.is_empty() {
            out.push("its tasks' deviations and choices:".to_owned());
            out.extend(members.iter().flat_map(|e| e.lines(true)));
        }
        let tasks = match whole {
            true => self.target(conn)?.tasks,
            false => vec![self.task_id],
        };
        let records = records(conn, &tasks)?;
        if !records.is_empty() {
            out.push("from sr's records:".to_owned());
            out.extend(records.iter().map(|r| format!("    {r}")));
        }
        if !self.body.outside_plan.is_empty() {
            out.push("changed files the plan does not name:".to_owned());
            out.extend(self.body.outside_plan.iter().map(|p| format!("    {p:?}")));
        }
        Ok(out)
    }

    /// The unmet rows, as the builder and the next reviewer read them.
    pub(crate) fn unmet_text(&self, conn: &Connection) -> Result<String> {
        Ok(self.item_lines(conn, true)?.join("\n"))
    }

    /// The unmet rows as `(shown, compared)` pairs, for a round's items.
    pub(crate) fn unmet_items(&self, conn: &Connection) -> Result<Vec<(String, String)>> {
        let items = self
            .items(conn)?
            .into_iter()
            .filter(|i| i.status != "met")
            .map(|i| {
                (
                    format!("Item {} not met: {}", i.n, i.reason),
                    i.reason.clone(),
                )
            });
        let rules = self
            .rule_rows()
            .unwrap_or_default()
            .into_iter()
            .filter(|r| r.status == RuleStatus::Broken)
            .map(|r| {
                (
                    format!(
                        "Rule {} broken (\"{}\"): {}",
                        r.rule,
                        pipeline::collapse_ws(&r.text),
                        r.reason.trim()
                    ),
                    r.reason.clone(),
                )
            });
        Ok(items.chain(rules).collect())
    }
}

/// Automatic approvals, assumptions, round decisions, and skipped, waived or overridden checks.
fn records(conn: &Connection, tasks: &[i64]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for task in tasks {
        let name = format!("T-{task}");
        for d in interrupt::recorded(conn, *task)? {
            out.push(format!("{name} {} by {}: {}", d.kind, d.by, d.text));
        }
        let events: Vec<(String, String, String)> = conn
            .prepare(
                "SELECT kind, actor, coalesce(body, '') FROM task_event
                 WHERE task_id = ?1 AND kind IN ('plan_review_skipped', 'round_limit_override',
                       'suspect_overridden', 'design_check_push_override', 'landing_confirmed')
                 ORDER BY id",
            )?
            .query_map(params![task], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        out.extend(
            events
                .into_iter()
                .map(|(kind, actor, body)| format!("{name} {kind} by {actor}: {body}")),
        );
        if let Some(w) = crate::adjudicate::waived_detail(conn, *task) {
            out.push(format!("{name} {w}"));
        }
    }
    Ok(out)
}

/// The deviations and choices of all the task's checks, for the `decided` list.
pub(crate) fn noted(conn: &Connection, task: i64) -> Result<Vec<Decided>> {
    let entries = if latest(conn, task, "task")?.is_some() {
        history(conn, Subject::Task(task))?
    } else if let Some(c) = latest(conn, task, "design")? {
        c.entries(conn)?
    } else {
        Vec::new()
    };
    Ok(entries
        .into_iter()
        .map(|e| Decided {
            kind: e.kind,
            text: e.text(),
            at: e.at,
            by: e.by,
            answer: None,
            answered_by: None,
            history: Some(e.history),
        })
        .collect())
}

/// The report `sr task advance` prints at `ready` or `awaiting_assembly`; empty without one.
pub(crate) fn report_lines(conn: &Connection, task: i64) -> Result<Vec<String>> {
    Ok(match latest(conn, task, "task")? {
        Some(c) => c.lines(conn)?.iter().map(|l| escape(l)).collect(),
        None => Vec::new(),
    })
}

/// The check `sr check show` and `sr task show` report for a task.
pub(crate) fn recorded_for(conn: &Connection, id: i64) -> Result<Option<Recorded>> {
    let kind: String = conn.query_row("SELECT kind FROM task WHERE id = ?1", params![id], |r| {
        r.get(0)
    })?;
    Ok(match kind.as_str() {
        "check" => latest(conn, id, "design")?,
        "doc" => match design::approved_design(conn, id)? {
            Some(d) => latest_of_design(conn, d.id)?,
            None => None,
        },
        _ => latest(conn, id, "task")?,
    })
}

#[derive(Serialize)]
pub(crate) struct RuleView {
    rule: i64,
    text: String,
    status: RuleStatus,
    reason: String,
    evidence: Vec<Evidence>,
}

/// One recorded check, as `--json` prints it.
#[derive(Serialize)]
pub(crate) struct View {
    task: String,
    result: &'static str,
    head: String,
    items: Vec<ItemRow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rules: Option<Vec<RuleView>>,
    deviations: Vec<Entry>,
    choices: Vec<Entry>,
    /// A whole-design check's: its tasks' entries, from their own checks.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    task_entries: Vec<Entry>,
    records: Vec<String>,
    outside_plan: Vec<String>,
}

impl Recorded {
    pub(crate) fn view(&self, conn: &Connection) -> Result<View> {
        let tasks = match self.target(conn) {
            Ok(t) => t.tasks,
            Err(_) => vec![self.task_id],
        };
        let (deviations, choices) = self
            .entries(conn)?
            .into_iter()
            .partition(|e| e.kind == "deviation");
        Ok(View {
            task: format!("T-{}", self.task_id),
            result: if self.met { "met" } else { "unmet" },
            head: self.head_sha.clone(),
            items: self.items(conn)?,
            rules: self.rule_rows(),
            deviations,
            choices,
            task_entries: self.task_entries(conn)?,
            records: records(conn, &tasks)?,
            outside_plan: self.body.outside_plan.clone(),
        })
    }
}

/// `sr check show`.
pub fn show(ctx: &mut Ctx, task: &str, json: bool) -> Result<()> {
    ctx.ingest();
    let id = store::parse_task_id(task)?;
    app::require_task(&ctx.conn, id)?;
    let Some(c) = recorded_for(&ctx.conn, id)? else {
        bail!("T-{id} has no recorded design check");
    };
    if json {
        outln!("{}", serde_json::to_string_pretty(&c.view(&ctx.conn)?)?);
        return Ok(());
    }
    outln!("T-{} (design {})", c.task_id, c.design_id);
    for l in c.lines(&ctx.conn)? {
        outln!("{}", escape(&l));
    }
    Ok(())
}

// ---- landings -----------------------------------------------------------------------------

struct RepoFacts {
    path: String,
    trunk: String,
    has_remote: bool,
}

fn repo_of(conn: &Connection, task: i64) -> Result<RepoFacts> {
    Ok(conn.query_row(
        "SELECT r.path, r.default_base, r.remote IS NOT NULL FROM task t
         JOIN workspace w ON w.id = t.workspace_id JOIN repo r ON r.id = w.repo_id
         WHERE t.id = ?1",
        params![task],
        |r| {
            Ok(RepoFacts {
                path: r.get(0)?,
                trunk: r.get(1)?,
                has_remote: r.get(2)?,
            })
        },
    )?)
}

/// The commit holding a task's work: its branch, else the last commit a verdict judged.
fn tip_of(conn: &Connection, repo: &Path, task: i64) -> Result<Option<String>> {
    let branch: Option<String> = conn.query_row(
        "SELECT branch FROM task WHERE id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    if let Some(b) = branch
        && let Ok(tip) = crate::cleanup::raw_commit(repo, &format!("refs/heads/{b}"))
    {
        return Ok(Some(tip));
    }
    Ok(conn
        .query_row(
            "SELECT head_sha FROM verdict WHERE task_id = ?1 ORDER BY id DESC LIMIT 1",
            params![task],
            |r| r.get(0),
        )
        .optional()?)
}

fn is_landed(conn: &Connection, task: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_landing WHERE task_id = ?1)",
        params![task],
        |r| r.get(0),
    )?)
}

fn record_landing(
    conn: &Connection,
    task: i64,
    how: &str,
    commit: Option<&str>,
    detail: &str,
    actor: &str,
) -> Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO task_landing(task_id, how, commit_sha, detail, actor)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![task, how, commit, detail, actor],
    )?;
    Ok(())
}

/// Stores the first sighting of a design-linked task's work on the trunk: the content test,
/// then the merged-PR lookup `sr task sweep` uses. Records why it was not seen otherwise.
pub(crate) fn probe_landing(conn: &Connection, task: i64, deadline: Option<Instant>) -> Result<()> {
    // A request's task is its own whole check, so only a design doc needs its landing.
    let linked: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM design_link l JOIN design d ON d.id = l.design_id
                       WHERE l.task_id = ?1 AND d.origin = 'doc')",
        params![task],
        |r| r.get(0),
    )?;
    if !linked || is_landed(conn, task)? {
        return Ok(());
    }
    let facts = repo_of(conn, task)?;
    let repo = Path::new(&facts.path);
    let note = |why: &str| -> Result<()> {
        conn.execute(
            "INSERT INTO done_probe(task_id, checked_at, outcome, detail)
             VALUES (?1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'unmet', ?2)
             ON CONFLICT(task_id) DO UPDATE SET
               checked_at = excluded.checked_at, outcome = 'unmet', detail = excluded.detail",
            params![task, why],
        )?;
        Ok(())
    };
    let Some(tip) = tip_of(conn, repo, task)? else {
        return note("sr knows no commit of its work");
    };
    let branch: Option<String> = conn.query_row(
        "SELECT branch FROM task WHERE id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    let gate = Gate::new(
        repo,
        DoneWhen::Merged,
        &facts.trunk,
        facts.has_remote,
        branch.as_deref().unwrap_or(""),
        crate::cleanup::shared_branches(conn, task)?,
        deadline,
    );
    let on_trunk = match gate.landed(&tip) {
        Ok(v) => v,
        // A pruned commit must not fail the commands that probe every design.
        Err(e) => return note(&format!("{e:#}")),
    };
    let trunk_commit = gate
        .trunk_if_fetched()
        .and_then(|r| r.ok())
        .and_then(|r| crate::cleanup::raw_commit(repo, &r).ok());
    if let Verdict::Met(why) = &on_trunk {
        return record_landing(conn, task, "content", trunk_commit.as_deref(), why, "sr");
    }
    let mut elsewhere = String::new();
    if facts.has_remote && branch.is_some() && gate.gh_error().is_none() {
        match gate.merged_into(&tip, &facts.trunk) {
            Ok(Some(url)) => {
                let detail = format!("merged: {url}");
                return record_landing(conn, task, "pr", trunk_commit.as_deref(), &detail, "sr");
            }
            Ok(None) => {}
            Err(why) => elsewhere = format!("; {why}"),
        }
    }
    match &on_trunk {
        Verdict::Met(why) | Verdict::Unmet(why) | Verdict::Unknown(why) => {
            note(&format!("{why}{elsewhere}"))
        }
    }
}

/// Probes the workspace's done, design-linked tasks that have no landing yet.
pub(crate) fn probe_closed(
    conn: &Connection,
    ws: i64,
    deadline: Instant,
    ttl: Duration,
) -> Result<()> {
    let tasks: Vec<i64> = conn
        .prepare(
            "SELECT t.id FROM task t
             WHERE t.workspace_id = ?1 AND t.kind IN ('build', 'debug')
               AND EXISTS (SELECT 1 FROM design_link l JOIN design d ON d.id = l.design_id
                           WHERE l.task_id = t.id AND d.origin = 'doc')
               AND EXISTS (SELECT 1 FROM task_event e WHERE e.task_id = t.id AND e.kind = 'done')
               AND NOT EXISTS (SELECT 1 FROM task_landing x WHERE x.task_id = t.id)
               AND NOT EXISTS (SELECT 1 FROM done_probe p WHERE p.task_id = t.id
                               AND p.outcome = 'unmet'
                               AND (julianday('now') - julianday(p.checked_at)) * 86400 < ?2)
             ORDER BY t.id",
        )?
        .query_map(params![ws, ttl.as_secs_f64()], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    for task in tasks {
        if Instant::now() >= deadline {
            break;
        }
        probe_landing(conn, task, Some(deadline))?;
    }
    Ok(())
}

// ---- the design's state -------------------------------------------------------------------

/// Where a whole design stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum State {
    /// Nothing makes a check due, and why.
    NotDue(String),
    Waiting(Vec<String>),
    Due,
    Checking(i64),
    /// What is missing.
    Open(Vec<String>),
    Met,
}

impl State {
    pub(crate) fn label(&self) -> &'static str {
        match self {
            State::NotDue(_) => "not due",
            State::Waiting(_) => "waiting",
            State::Due => "check due",
            State::Checking(_) => "checking",
            State::Open(_) => "open",
            State::Met => "met",
        }
    }

    /// As `sr design show` prints it, for design task `head`.
    pub(crate) fn lines(&self, head: i64) -> Vec<String> {
        let mut out = vec![format!("design check: {}", self.label())];
        match self {
            State::NotDue(why) => out.push(format!("    {why}")),
            State::Waiting(why) | State::Open(why) => {
                out.extend(why.iter().map(|w| format!("    {w}")))
            }
            State::Due => out.push(format!("    run `sr design check T-{head}`")),
            State::Checking(t) => out.push(format!("    T-{t} is checking it")),
            State::Met => {}
        }
        out
    }
}

/// The newest approved design of `task`'s chain, as its doc task.
pub(crate) fn head_of(conn: &Connection, task: i64) -> Result<i64> {
    Ok(design::replacement(conn, task)?.unwrap_or(task))
}

/// The tasks that count for the design: every one that covers an item of it.
pub(crate) fn counted_tasks(conn: &Connection, head: i64) -> Result<Vec<i64>> {
    let revisions = design::Revisions::load(conn)?;
    Ok(design::covering_tasks(conn, &revisions, &[head])?
        .remove(&head)
        .unwrap_or_default())
}

/// An open stack a counted task is in, with its latest assembly.
struct InStack {
    stack: i64,
    name: String,
    carrier: i64,
    assembly: Option<crate::assemble::Complete>,
}

fn stack_of(conn: &Connection, task: i64) -> Result<Option<InStack>> {
    let Some(m) = crate::stack::open_membership(conn, task)? else {
        return Ok(None);
    };
    Ok(Some(InStack {
        assembly: crate::assemble::latest_complete(conn, m.stack.id)?,
        stack: m.stack.id,
        name: m.stack.name,
        carrier: m.stack.carrier,
    }))
}

struct Readiness {
    waiting: Vec<String>,
    /// The one assembled stack that holds every task not landed.
    stack: Option<InStack>,
}

fn readiness(conn: &Connection, counted: &[i64]) -> Result<Readiness> {
    let mut waiting = Vec::new();
    let mut landed = Vec::new();
    let mut stack: Option<InStack> = None;
    for task in counted {
        if is_landed(conn, *task)? {
            landed.push(*task);
            continue;
        }
        let st = status::task_status(conn, *task)?;
        // A push closes its members while their stack stays open until the merge.
        let found = stack_of(conn, *task)?;
        if found.is_none() && st == Status::Done {
            let trunk = repo_of(conn, *task)?.trunk;
            let why: Option<String> = conn
                .query_row(
                    "SELECT detail FROM done_probe WHERE task_id = ?1",
                    params![task],
                    |r| r.get(0),
                )
                .optional()?;
            waiting.push(format!(
                "T-{task} is done, but its work was not found on {trunk}: {}",
                why.as_deref().unwrap_or("not looked for yet")
            ));
            continue;
        }
        let Some(found) = found else {
            waiting.push(format!("T-{task} has not landed ({st})"));
            continue;
        };
        let stage = pipeline::derive_stage(&pipeline::load(conn, found.carrier)?);
        // A design stack takes tasks as they finish, so a member may not have joined yet.
        let design = crate::gate::load_facts(conn, found.carrier)?.design;
        if let Some((_, why)) = design
            .iter()
            .flat_map(|d| d.unjoined.iter())
            .find(|(t, _)| t == task)
        {
            waiting.push(format!(
                "T-{task} has not joined stack {} at its current passed commit: it {why}",
                found.name
            ));
            continue;
        }
        if found.assembly.is_none()
            || !matches!(stage, Some(Stage::Ready | Stage::Pushing | Stage::Pushed))
        {
            waiting.push(format!(
                "T-{task} is in stack {}, which has not passed its gate",
                found.name
            ));
        } else if stack.as_ref().is_some_and(|s| s.stack != found.stack) {
            waiting.push(format!("T-{task} is in a second stack, {}", found.name));
        } else {
            stack = Some(found);
        }
    }
    if let Some(s) = &stack
        && let Some(assembly) = &s.assembly
    {
        for task in landed {
            if !on_commit(conn, task, &assembly.trunk_sha)? {
                waiting.push(format!(
                    "T-{task} landed after stack {} was assembled; run `sr stack assemble {}` \
                     again",
                    s.name, s.name
                ));
            }
        }
    }
    Ok(Readiness { waiting, stack })
}

/// Whether a landed task's work is in `commit`.
fn on_commit(conn: &Connection, task: i64, commit: &str) -> Result<bool> {
    let repo_path = repo_of(conn, task)?.path;
    let repo = Path::new(&repo_path);
    let seen: Option<String> = conn.query_row(
        "SELECT commit_sha FROM task_landing WHERE task_id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    if let Some(seen) = seen
        && git::run_status(repo, &["merge-base", "--is-ancestor", &seen, commit])?.0
    {
        return Ok(true);
    }
    Ok(match tip_of(conn, repo, task)? {
        // A commit git has pruned cannot be shown to be there.
        Some(tip) => matches!(crate::cleanup::unlanded(repo, commit, &tip), Ok(None)),
        None => false,
    })
}

fn open_check(conn: &Connection, design_id: i64) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT t.id FROM task t
             JOIN task_event e ON e.task_id = t.id AND e.kind = 'design_check_target'
             WHERE t.kind = 'check'
               -- SQLite may evaluate this before the kind filter, on a body that is not JSON.
               AND CASE WHEN json_valid(e.body) THEN json_extract(e.body, '$.design_id') END = ?1
               AND NOT EXISTS (SELECT 1 FROM task_event x
                               WHERE x.task_id = t.id AND x.kind IN ('done', 'canceled'))
             ORDER BY t.id DESC LIMIT 1",
            params![design_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// Where the design of doc or request task `head` stands; `None` without an approved design.
pub(crate) fn state(conn: &Connection, head: i64) -> Result<Option<State>> {
    let Some(design) = design::approved_design(conn, head)? else {
        return Ok(None);
    };
    if let Some(t) = open_check(conn, design.id)?
        && !reassembled(conn, &target_of(conn, t)?)?
    {
        return Ok(Some(State::Checking(t)));
    }
    let counted = counted_tasks(conn, head)?;
    if counted.is_empty() {
        return Ok(Some(State::NotDue("no task covers it".to_owned())));
    }
    if let Some(c) = latest_of_design(conn, design.id)? {
        let target = c.target(conn)?;
        let mut current = counted.iter().all(|t| target.tasks.contains(t));
        for t in &counted {
            if let Some(s) = stack_of(conn, *t)?
                && let Some(a) = &s.assembly
            {
                current &= target.stack == Some((s.stack, a.n));
            }
        }
        if current {
            return Ok(Some(if c.met {
                State::Met
            } else {
                State::Open(c.unmet_items(conn)?.into_iter().map(|(l, _)| l).collect())
            }));
        }
    }
    let ready = readiness(conn, &counted)?;
    if !ready.waiting.is_empty() {
        return Ok(Some(State::Waiting(ready.waiting)));
    }
    let checked = counted
        .iter()
        .map(|t| load_task(conn, *t).map(|t| t.result_check))
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(if checked.contains(&true) {
        State::Due
    } else {
        State::NotDue(format!(
            "its tasks predate the design check; `sr design check T-{head}` checks it by hand"
        ))
    }))
}

/// A one-off request's design: its task's own check is the whole check.
pub(crate) fn request_state(conn: &Connection, task: i64) -> Result<State> {
    Ok(match latest(conn, task, "task")? {
        Some(c) if c.met => match moved_since(conn, task, &c.head_sha)? {
            Some(why) => State::Waiting(vec![why]),
            None => State::Met,
        },
        Some(c) => State::Open(c.unmet_items(conn)?.into_iter().map(|(l, _)| l).collect()),
        None => State::Waiting(vec![format!("T-{task} has not had its check")]),
    })
}

/// Why `task`'s work is no longer what its check at `checked` judged.
fn moved_since(conn: &Connection, task: i64, checked: &str) -> Result<Option<String>> {
    let again = format!(
        "so its check at {} no longer counts; it needs a new one",
        flow::short(checked)
    );
    let stage = pipeline::derive_stage(&pipeline::load(conn, task)?);
    if !stage.is_some_and(Stage::passed_gate) {
        let at = stage.map_or("-", Stage::as_str);
        return Ok(Some(format!("T-{task} is at stage {at}, {again}")));
    }
    let repo = repo_of(conn, task)?.path;
    Ok(tip_of(conn, Path::new(&repo), task)?
        .filter(|tip| tip != checked)
        .map(|tip| format!("T-{task}'s work is at {}, {again}", flow::short(&tip))))
}

/// The designs, as doc tasks, that the tasks are linked to.
fn designs_of(conn: &Connection, tasks: &[i64]) -> Result<BTreeSet<i64>> {
    let mut out = BTreeSet::new();
    for task in tasks {
        if let Some((_, d)) = design::link_of(conn, *task)?
            && d.origin == "doc"
        {
            out.insert(head_of(conn, d.task_id)?);
        }
    }
    Ok(out)
}

/// What to print when work on the tasks may have made a whole-design check due.
pub(crate) fn due_lines(conn: &Connection, tasks: &[i64]) -> Vec<String> {
    let lines = || -> Result<Vec<String>> {
        let mut out = Vec::new();
        for head in designs_of(conn, tasks)? {
            if state(conn, head)? == Some(State::Due) {
                out.push(format!(
                    "design T-{head}: the whole-design check is due; run `sr design check \
                     T-{head}`"
                ));
            }
        }
        Ok(out)
    };
    lines().unwrap_or_else(|e| {
        errln!("sr: warning: could not tell whether a design check is due: {e:#}");
        Vec::new()
    })
}

// ---- the push -----------------------------------------------------------------------------

fn members_of(conn: &Connection, stack: i64) -> Result<Vec<i64>> {
    Ok(conn
        .prepare("SELECT task_id FROM stack_member WHERE stack_id = ?1 ORDER BY task_id")?
        .query_map(params![stack], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// A design a stack completes: every counted task not landed is in it.
fn completed_by(conn: &Connection, stack: i64, members: &[i64]) -> Result<Vec<i64>> {
    let mut out = Vec::new();
    for head in designs_of(conn, members)? {
        let counted = counted_tasks(conn, head)?;
        let (mut inside, mut outside, mut checked) = (false, false, false);
        for t in &counted {
            checked |= load_task(conn, *t)?.result_check;
            if stack_of(conn, *t)?.is_some_and(|s| s.stack == stack) {
                inside = true;
            } else if !is_landed(conn, *t)? {
                outside = true;
            }
        }
        if inside && !outside && checked {
            out.push(head);
        }
    }
    Ok(out)
}

/// The designs that hold stack `stack`'s first push, with where each stands.
pub(crate) fn push_holds(conn: &Connection, stack: i64) -> Result<Vec<(i64, State)>> {
    let members = members_of(conn, stack)?;
    for head in designs_of(conn, &members)? {
        for t in counted_tasks(conn, head)? {
            if status::task_status(conn, t)? == Status::Done {
                probe_landing(conn, t, None)?;
            }
        }
    }
    let mut out = Vec::new();
    for head in completed_by(conn, stack, &members)? {
        match state(conn, head)? {
            Some(State::Met) | None => {}
            Some(s) => out.push((head, s)),
        }
    }
    Ok(out)
}

/// Records the user's decision to push past the design check.
pub(crate) fn record_override(
    conn: &Connection,
    carrier: i64,
    holds: &[(i64, State)],
    words: &str,
) -> Result<()> {
    for (head, state) in holds {
        let body = format!(
            "pushed although the check of design T-{head} was {}; the user said: {words}",
            state.label()
        );
        let mut tasks = counted_tasks(conn, *head)?;
        tasks.push(carrier);
        for t in tasks {
            store::add_event(
                conn,
                t,
                None,
                "design_check_push_override",
                "user",
                Some(&body),
                None,
            )?;
        }
    }
    Ok(())
}

/// The design results `sr stack show --push-plan` prints after the plan, escaped.
pub(crate) fn push_lines(conn: &Connection, stack: i64) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for head in designs_of(conn, &members_of(conn, stack)?)? {
        if let Some(s) = state(conn, head)? {
            out.push(format!("design T-{head}:"));
            out.extend(s.lines(head).iter().map(|l| format!("  {}", escape(l))));
            if let Some(d) = design::approved_design(conn, head)?
                && let Some(c) = latest_of_design(conn, d.id)?
            {
                out.extend(c.lines(conn)?.iter().map(|l| format!("  {}", escape(l))));
            }
        }
    }
    Ok(out)
}

/// A design stack's design as `sr stack ready` shows and records it.
pub(crate) struct ReadyDesign {
    /// The newest doc task of the design's chain.
    pub head: i64,
    /// The approved revision now; `None` while no revision is approved.
    pub design_id: Option<i64>,
    /// The tasks that count for the design now.
    pub tasks: Vec<i64>,
    pub state: Option<State>,
    /// The whole-design check is met on exactly `(stack, assembly)`.
    pub met: bool,
}

/// The design of design stack `stack` and whether its check is met on `assembly` of it.
pub(crate) fn ready_design(
    conn: &Connection,
    stack: &crate::stack::Stack,
    assembly: i64,
) -> Result<ReadyDesign> {
    let first = stack
        .design_task_id
        .context("internal: a design stack names its design")?;
    let head = head_of(conn, first)?;
    let design = design::approved_design(conn, head)?;
    let state = state(conn, head)?;
    let mut met = false;
    if state == Some(State::Met)
        && let Some(d) = &design
        && let Some(c) = latest_of_design(conn, d.id)?
    {
        met = c.target(conn)?.stack == Some((stack.id, assembly));
    }
    Ok(ReadyDesign {
        head,
        design_id: design.map(|d| d.id),
        tasks: counted_tasks(conn, head)?,
        state,
        met,
    })
}

/// What `sr stack ready` prints of the design's check, escaped.
pub(crate) fn ready_lines(conn: &Connection, d: &ReadyDesign) -> Result<Vec<String>> {
    let mut out = vec![format!("design T-{}:", d.head)];
    match &d.state {
        Some(s) => out.extend(s.lines(d.head).iter().map(|l| format!("  {}", escape(l)))),
        None => out.push("  the design has no approved revision".to_owned()),
    }
    if let Some(id) = d.design_id
        && let Some(c) = latest_of_design(conn, id)?
    {
        out.extend(c.lines(conn)?.iter().map(|l| format!("  {}", escape(l))));
    }
    Ok(out)
}

/// Records the user's decision to mark a design stack's PRs ready past the design check.
pub(crate) fn record_ready_override(
    conn: &Connection,
    carrier: i64,
    d: &ReadyDesign,
    words: &str,
) -> Result<()> {
    let body = format!(
        "marked ready although the check of design T-{} was {}; the user said: {words}",
        d.head,
        d.state.as_ref().map_or("absent", State::label)
    );
    let mut tasks = d.tasks.clone();
    tasks.push(carrier);
    for t in tasks {
        store::add_event(
            conn,
            t,
            None,
            "design_check_ready_override",
            "user",
            Some(&body),
            None,
        )?;
    }
    Ok(())
}

// ---- the whole-design check ---------------------------------------------------------------

/// `sr design check`.
pub fn design_check(ctx: &mut Ctx, task: &str, agent: &str, ov: &Overrides) -> Result<()> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!("refusing `design check`: {why}. The Director starts a whole-design check");
    }
    ov.validate()?;
    ctx.sync(None);
    let id = store::parse_task_id(task)?;
    app::require_task(&ctx.conn, id)?;
    if design::approved_design(&ctx.conn, id)?.is_none() {
        bail!("T-{id} has no approved design");
    }
    crate::feature::guard_owner(ctx, id, "design check")?;
    let head = head_of(&ctx.conn, id)?;
    let design = design::approved_design(&ctx.conn, head)?.context("internal: no design")?;
    if design.origin != "doc" {
        bail!("T-{head} is a one-off request: its own design check is the whole check");
    }
    if let Some(open) = open_check(&ctx.conn, design.id)? {
        let target = target_of(&ctx.conn, open)?;
        if !void_if_reassembled(&mut ctx.conn, open, &target)? {
            bail!(
                "T-{open} is already checking this design; `sr task advance T-{open}` starts a \
                 fresh checker if its last one ended, or `sr task cancel T-{open}`"
            );
        }
        outln!("T-{open} judged an earlier assembly of the stack, so it is void and canceled");
    }
    let counted = counted_tasks(&ctx.conn, head)?;
    for t in &counted {
        if status::task_status(&ctx.conn, *t)? == Status::Done {
            probe_landing(&ctx.conn, *t, None)?;
        }
    }
    if counted.is_empty() {
        bail!("no task covers T-{head}, so there is nothing to check");
    }
    let ready = readiness(&ctx.conn, &counted)?;
    if !ready.waiting.is_empty() {
        bail!(
            "T-{head} is not ready for its check:\n  {}",
            ready.waiting.join("\n  ")
        );
    }
    let (commit, stack) = match &ready.stack {
        Some(s) => {
            let a = s.assembly.as_ref().context("internal: no assembly")?;
            (a.top().to_owned(), Some((s.stack, a.n)))
        }
        None => (trunk_commit(&ctx.conn, head)?, None),
    };
    let items = design::coverage(&ctx.conn, head)?
        .0
        .iter()
        .filter(|i| !i.covered_by.is_empty())
        .map(|i| i.n)
        .collect();
    let target = Target {
        items,
        design_id: design.id,
        head,
        commit,
        stack,
        tasks: counted,
    };
    let (ws, title): (i64, String) = ctx.conn.query_row(
        "SELECT workspace_id, title FROM task WHERE id = ?1",
        params![head],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    if let Some(open) = open_check(&tx, design.id)? {
        bail!("T-{open} is already checking this design");
    }
    tx.execute(
        "INSERT INTO task(workspace_id, title, kind, brief) VALUES (?1, ?2, 'check', '')",
        params![ws, format!("Design check: {title}")],
    )?;
    let check = tx.last_insert_rowid();
    store::add_event(&tx, check, None, "created", "coordinator", None, None)?;
    crate::goal::inherit(&tx, check, crate::goal::design_goal(&tx, head)?)?;
    if let Some(root) = crate::feature::design_root(&tx, head)? {
        crate::feature::bind_new(&tx, check, root)?;
    }
    store::add_event(
        &tx,
        check,
        None,
        "design_check_target",
        "sr",
        Some(&serde_json::to_string(&target)?),
        None,
    )?;
    tx.commit()?;
    outln!(
        "T-{check} checks design T-{head} at {}",
        flow::short(&target.commit)
    );
    ensure_check_worktree(ctx, check)?;
    let t = load_task(&ctx.conn, check)?;
    start_checker(ctx, &t, agent, ov)
}

/// The trunk as `origin` has it now, or the local branch without an origin.
fn trunk_commit(conn: &Connection, task: i64) -> Result<String> {
    let facts = repo_of(conn, task)?;
    let repo = Path::new(&facts.path);
    let gate = Gate::new(
        repo,
        DoneWhen::Merged,
        &facts.trunk,
        facts.has_remote,
        "",
        Vec::new(),
        None,
    );
    // Any commit makes the gate fetch and name the trunk.
    gate.landed("HEAD")?;
    let name = gate
        .trunk_if_fetched()
        .context("internal: the trunk was not looked up")?
        .map_err(|e| anyhow::anyhow!("could not read {}: {e}", facts.trunk))?;
    crate::cleanup::raw_commit(repo, &name)
}

/// Creates a `check` task's detached worktree, once.
pub(crate) fn ensure_check_worktree(ctx: &Ctx, check: i64) -> Result<()> {
    let target = target_of(&ctx.conn, check)?;
    let (recorded, ws_id, ws_path, repo_root): (Option<String>, i64, String, String) =
        ctx.conn.query_row(
            "SELECT t.worktree, w.id, w.path, r.path FROM task t
             JOIN workspace w ON w.id = t.workspace_id JOIN repo r ON r.id = w.repo_id
             WHERE t.id = ?1",
            params![check],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
    let path = match recorded {
        Some(wt) => wt,
        None => {
            let path = Path::new(&repo_root)
                .join(".claude/worktrees")
                .join(format!("t-{check}"));
            if path.exists() {
                bail!(
                    "{} already exists; sr will not reuse a path it did not record",
                    path.display()
                );
            }
            let wt = path.to_string_lossy().into_owned();
            git::run(
                Path::new(&repo_root),
                &["worktree", "add", "--detach", &wt, &target.commit],
            )?;
            let tx = ctx.conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE task SET worktree = ?2, start_sha = ?3 WHERE id = ?1",
                params![check, wt, target.commit],
            )?;
            store::add_event(
                &tx,
                check,
                None,
                "worktree_created",
                "sr",
                Some(&format!("{wt} (detached at {})", target.commit)),
                None,
            )?;
            tx.commit()?;
            wt
        }
    };
    let mut step = "trust";
    app::attach_worktree(
        ctx,
        &app::Attach {
            id: check,
            ws_id,
            repo_root: &repo_root,
            worktree: &path,
            ws_path: &ws_path,
            display: &format!("T-{check}: design check"),
            rerun: &format!("sr task advance T-{check}"),
        },
        &mut step,
    )
    .with_context(|| format!("step {step}"))
}

/// `sr design show --confirm-landed`: the user's word that a done task's work is on the trunk.
pub(crate) fn confirm_landed(ctx: &mut Ctx, head: i64, task: &str) -> Result<()> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!("refusing `--confirm-landed`: {why}. Only the user confirms a landing");
    }
    let id = store::parse_task_id(task)?;
    let head = head_of(&ctx.conn, head)?;
    if !counted_tasks(&ctx.conn, head)?.contains(&id) {
        bail!("T-{id} covers no item of design T-{head}");
    }
    let st = status::task_status(&ctx.conn, id)?;
    if st != Status::Done {
        bail!("T-{id} is {st}; only a done task's landing is confirmed");
    }
    probe_landing(&ctx.conn, id, None)?;
    if is_landed(&ctx.conn, id)? {
        outln!("T-{id}: its landing is already recorded");
        return Ok(());
    }
    // An assembly on or after this commit then holds the work.
    let trunk = trunk_commit(&ctx.conn, id)?;
    record_landing(
        &ctx.conn,
        id,
        "user",
        Some(&trunk),
        "confirmed by the user",
        "user",
    )?;
    store::add_event(
        &ctx.conn,
        id,
        None,
        "landing_confirmed",
        "user",
        Some("the user confirmed this task's work is on the trunk; sr did not find it"),
        None,
    )?;
    outln!("T-{id}: recorded as landed on your word");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn a_bold_folder_names_its_files() {
        let changed = ["src/a.rs".to_owned()];
        let left = |plan| unnamed(plan, &changed, &changed).len();
        for plan in ["Change **src/** only.", "**src/**: the parser"] {
            assert_eq!(left(plan), 0, "{plan}");
        }
        for plan in ["Change src/**/x.rs only.", "**src/**/x.rs**", "see src/**"] {
            assert_eq!(left(plan), 1, "{plan}");
        }
    }

    #[test]
    fn a_file_is_named_by_path_directory_or_unique_bare_name() {
        let plan = "Edit src/main.rs. Add tests/fixtures/ and `flow`, `mod` and docs/a.md.";
        let tracked = strings(&[
            "src/main.rs",
            "src/flow.rs",
            "src/mod.rs",
            "other/mod.rs",
            "docs/b.md",
        ]);
        let changed = strings(&[
            "src/main.rs",
            "src/flow.rs",
            "src/mod.rs",
            "tests/fixtures/x/y.json",
            "tests/cli.rs",
            "docs/a.md",
            "docs/b.md",
        ]);
        assert_eq!(
            unnamed(plan, &changed, &tracked),
            strings(&["src/mod.rs", "tests/cli.rs", "docs/b.md"])
        );
    }

    #[test]
    fn a_longer_path_does_not_name_a_shorter_one() {
        assert!(mentions("see ./src/a.rs, then", "src/a.rs"));
        assert!(!mentions("see x/src/a.rs", "src/a.rs"));
        assert!(!mentions("see src/a.rs.bak", "src/a.rs"));
        assert!(!mentions("edit src/a.rs", "src/"));
        for plan in [
            "edit src/{flow,push}.rs",
            "edit `src/*.rs`",
            "src/?.rs",
            "src/[ab].rs",
            "src/<name>.rs",
        ] {
            assert!(!mentions(plan, "src/"), "{plan}");
        }
    }

    #[test]
    fn a_refused_step_names_its_commands() {
        let refused = strings(&["`rm -rf  /x` exits 0", "```\n$ make deploy\n```"]);
        let hit = |args: &[&str]| {
            let args = strings(args);
            is_refused_command(&args, &rerun::command_text(&args).unwrap(), &refused)
        };
        assert!(hit(&["rm", "-rf", "/x"]));
        assert!(hit(&["sh", "-c", "make deploy"]));
        assert!(!hit(&["make", "test"]));
    }

    #[test]
    fn a_short_quote_must_be_the_whole_line() {
        assert!(quote_matches("    }", "}"));
        assert!(quote_matches("let total = 1;", "total = 1"));
        assert!(!quote_matches("let total = 1;", "total"));
        assert!(!quote_matches("x", ""));
    }

    #[test]
    fn records_list_plan_review_converging() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind, plan_approval, round_rules, plan_converging)
               VALUES (1, 't', 'build', 'auto', 'agent', 1);",
        )
        .unwrap();
        let text = "failed plan review 5: 1 failing finding, down from 3; stops at 8";
        store::add_event(
            &conn,
            1,
            None,
            "plan_review_converging",
            "sr",
            Some(text),
            None,
        )
        .unwrap();
        assert_eq!(
            records(&conn, &[1]).unwrap(),
            [format!("T-1 round by sr: {text}")]
        );
        assert!(
            recorded_text(&conn, &[1])
                .unwrap()
                .contains(&format!("round by sr: {text}"))
        );
    }
}
