//! Watches (D-29): a condition on a task and one fixed, mechanical action. A deterministic
//! evaluator, with no LLM, checks them; the user's approval of an acting watch is pinned.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::app::{self, Ctx, StartArgs};
use crate::assemble::escape;
use crate::cleanup::{self, raw_commit};
use crate::config::Overrides;
use crate::done::{self, Checks, DoneWhen, Found, Gate};
use crate::project::Scope;
use crate::status::{self, Status};
use crate::{db, flow, git, procs, reclaim, sha256, store, worker};

/// Hex characters of a pin digest that `--confirm` must give at least, and that previews print.
const DIGEST_MIN: usize = 12;
/// Starts the reason of a notify watch whose Orca message could not be sent.
const SEND_FAILED: &str = "could not send the Orca message";
/// How much of a failed command's stderr goes into an event.
const STDERR_KEEP: usize = 4096;
/// A `firing` watch older than the action limit plus this is read as a dead watcher.
const STALE_GRACE_SECS: u64 = 60;

// ---- limits -----------------------------------------------------------------------------

/// Time limits: `SR_WATCH_CALL_MS` for each network or Orca call (default 30000) and
/// `SR_WATCH_ACTION_MS` for each action (default 300000).
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub call: Duration,
    pub action: Duration,
}

impl Limits {
    pub fn from_env() -> Self {
        let ms = |k: &str, d: u64| {
            Duration::from_millis(
                std::env::var(k)
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .filter(|v| *v > 0)
                    .unwrap_or(d),
            )
        };
        Limits {
            call: ms("SR_WATCH_CALL_MS", 30_000),
            action: ms("SR_WATCH_ACTION_MS", 300_000),
        }
    }

    pub fn call_deadline(&self) -> Option<Instant> {
        Some(Instant::now() + self.call)
    }

    fn action_deadline(&self) -> Option<Instant> {
        Some(Instant::now() + self.action)
    }
}

// ---- kinds ------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cond {
    PrReady,
    Done,
    Merged,
}

impl Cond {
    fn db(self) -> &'static str {
        match self {
            Cond::PrReady => "pr_ready",
            Cond::Done => "done",
            Cond::Merged => "merged",
        }
    }

    pub fn cli(self) -> &'static str {
        match self {
            Cond::PrReady => "pr-ready",
            Cond::Done => "done",
            Cond::Merged => "merged",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s.replace('_', "-").as_str() {
            "pr-ready" => Cond::PrReady,
            "done" => Cond::Done,
            "merged" => Cond::Merged,
            other => bail!("unknown condition {other:?}; one of pr-ready, done, merged"),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Merge,
    Start,
    Rebase,
    Notify,
}

impl Act {
    fn cli(self) -> &'static str {
        match self {
            Act::Merge => "merge",
            Act::Start => "start",
            Act::Rebase => "rebase",
            Act::Notify => "notify",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "merge" => Act::Merge,
            "start" => Act::Start,
            "rebase" => Act::Rebase,
            "notify" => Act::Notify,
            other => bail!("unknown action {other:?}; one of merge, start, rebase, notify"),
        })
    }

    fn acts(self) -> bool {
        self != Act::Notify
    }
}

/// The only condition and action pairs there are.
fn allowed(c: Cond, a: Act) -> bool {
    matches!(
        (c, a),
        (Cond::PrReady, Act::Merge | Act::Notify)
            | (Cond::Done, Act::Start | Act::Notify)
            | (Cond::Merged, Act::Rebase | Act::Notify)
    )
}

// ---- rows -------------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Watch {
    id: i64,
    workspace: i64,
    cond: Cond,
    source: i64,
    act: Act,
    target: Option<i64>,
    state: String,
    reason: Option<String>,
    approval_n: i64,
    last_outcome: Option<String>,
    last_detail: Option<String>,
}

impl Watch {
    fn r(&self) -> String {
        format!("W-{}", self.id)
    }

    /// `pr-ready T-5 -> merge`, `done T-5 -> start T-7`.
    fn describe(&self) -> String {
        let target = self.target.map_or(String::new(), |t| format!(" T-{t}"));
        format!(
            "{} T-{} -> {}{target}",
            self.cond.cli(),
            self.source,
            self.act.cli()
        )
    }
}

const WATCH_COLS: &str = "w.id, w.workspace_id, w.condition, w.source_task_id, w.action,
    w.target_task_id, w.state, w.reason, w.approval_n, w.last_outcome, w.last_detail";

fn watch_of(r: &rusqlite::Row) -> rusqlite::Result<Watch> {
    let cond: String = r.get(2)?;
    let act: String = r.get(4)?;
    let bad = |what: &str, v: &str| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            format!("unknown watch {what} {v}").into(),
        )
    };
    Ok(Watch {
        id: r.get(0)?,
        workspace: r.get(1)?,
        cond: Cond::parse(&cond).map_err(|_| bad("condition", &cond))?,
        source: r.get(3)?,
        act: Act::parse(&act).map_err(|_| bad("action", &act))?,
        target: r.get(5)?,
        state: r.get(6)?,
        reason: r.get(7)?,
        approval_n: r.get(8)?,
        last_outcome: r.get(9)?,
        last_detail: r.get(10)?,
    })
}

fn load(conn: &Connection, id: i64) -> Result<Watch> {
    conn.query_row(
        &format!("SELECT {WATCH_COLS} FROM watch w WHERE w.id = ?1"),
        params![id],
        watch_of,
    )
    .optional()?
    .with_context(|| format!("no such watch W-{id}"))
}

fn parse_watch_id(s: &str) -> Result<i64> {
    s.strip_prefix("W-")
        .and_then(|n| n.parse::<i64>().ok())
        .filter(|n| *n > 0)
        .with_context(|| format!("{s:?} is not a watch id like W-1"))
}

fn event(conn: &Connection, watch: i64, kind: &str, body: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO watch_event(watch_id, kind, actor, body) VALUES (?1, ?2, 'sr', ?3)",
        params![watch, kind, body],
    )?;
    Ok(())
}

fn task_event(conn: &Connection, task: i64, kind: &str, body: &str) -> Result<()> {
    store::add_event(conn, task, None, kind, "sr", Some(body), None)?;
    Ok(())
}

/// Untrusted text for an event or a message: control characters written out, bounded.
fn clean(s: &str, max: usize) -> String {
    let mut t = escape(s.trim());
    if t.len() > max {
        let mut cut = max;
        while !t.is_char_boundary(cut) {
            cut -= 1;
        }
        t.truncate(cut);
        t.push_str("...");
    }
    t
}

// ---- pins -------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PinPr {
    number: i64,
    url: String,
    head: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum Pin {
    Merge {
        workspace: String,
        source: String,
        branch: String,
        tip: String,
        worktree: String,
        trunk: String,
        spr_branch: String,
        count: Option<usize>,
        command: String,
        prs: Vec<PinPr>,
    },
    Start {
        workspace: String,
        source: String,
        target: String,
        status: String,
        agent: String,
        model: Option<String>,
        effort: Option<String>,
        base: String,
    },
    Rebase {
        workspace: String,
        source: String,
        parent_branch: String,
        parent_tip: String,
        parent_commits: Vec<String>,
        target: String,
        branch: String,
        worktree: String,
        child_tip: String,
        trunk: String,
    },
    Notify {
        workspace: String,
        condition: String,
        source: String,
        count: Option<usize>,
    },
}

impl Pin {
    fn json(&self) -> Result<String> {
        Ok(serde_json::to_string(self)?)
    }
}

fn digest_of(pin_json: &str) -> String {
    sha256::hex(pin_json.as_bytes())
}

fn short_digest(full: &str) -> &str {
    &full[..DIGEST_MIN.min(full.len())]
}

/// What `add` and `re-arm` are asked for besides the tasks.
#[derive(Debug, Clone, Default)]
struct Opts {
    count: Option<usize>,
    agent: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

struct Spec {
    cond: Cond,
    source: i64,
    act: Act,
    target: Option<i64>,
    opts: Opts,
}

impl Spec {
    /// The command line that approves exactly this spec.
    fn rerun(&self, digest: &str) -> String {
        let mut line = format!(
            "sr watch add --when {} T-{} --then {}",
            self.cond.cli(),
            self.source,
            self.act.cli()
        );
        if let Some(t) = self.target {
            line.push_str(&format!(" T-{t}"));
        }
        if let Some(c) = self.opts.count {
            line.push_str(&format!(" --count {c}"));
        }
        for (flag, v) in [
            ("--agent", &self.opts.agent),
            ("--model", &self.opts.model),
            ("--effort", &self.opts.effort),
        ] {
            if let Some(v) = v {
                line.push_str(&format!(" {flag} {}", flow::shell_quote(v)));
            }
        }
        line.push_str(&format!(" --confirm {}", short_digest(digest)));
        line
    }
}

/// The options an approved pin was made with, to rebuild it at re-arm.
fn opts_of(pin: &Pin) -> Opts {
    match pin {
        Pin::Merge { count, .. } | Pin::Notify { count, .. } => Opts {
            count: *count,
            ..Opts::default()
        },
        Pin::Start {
            agent,
            model,
            effort,
            ..
        } => Opts {
            count: None,
            agent: Some(agent.clone()),
            model: model.clone(),
            effort: effort.clone(),
        },
        Pin::Rebase { .. } => Opts::default(),
    }
}

// ---- workspace and task facts ---------------------------------------------------------------

struct Home {
    id: i64,
    path: String,
    repo_path: String,
    trunk: String,
    has_remote: bool,
}

fn home(conn: &Connection, ws: i64) -> Result<Home> {
    Ok(conn.query_row(
        "SELECT w.id, w.path, r.id, r.path, r.default_base, r.remote IS NOT NULL
         FROM workspace w JOIN repo r ON r.id = w.repo_id WHERE w.id = ?1",
        params![ws],
        |r| {
            Ok(Home {
                id: r.get(0)?,
                path: r.get(1)?,
                repo_path: r.get(3)?,
                trunk: r.get(4)?,
                has_remote: r.get(5)?,
            })
        },
    )?)
}

struct TaskFacts {
    kind: String,
    workspace: i64,
    worktree: Option<String>,
    branch: Option<String>,
    status: Status,
}

fn task_facts(conn: &Connection, id: i64) -> Result<TaskFacts> {
    app::require_task(conn, id)?;
    let (kind, workspace, worktree, branch): (String, i64, Option<String>, Option<String>) = conn
        .query_row(
        "SELECT kind, workspace_id, worktree, branch FROM task WHERE id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    Ok(TaskFacts {
        kind,
        workspace,
        worktree,
        branch,
        status: status::task_status(conn, id)?,
    })
}

/// Why `id` is a stack task or a member of an open stack, if it is.
fn stack_of(conn: &Connection, id: i64, kind: &str) -> Result<Option<String>> {
    if kind == "stack" {
        let name = crate::stack::of_carrier(conn, id)?.map_or_else(|| "?".to_owned(), |s| s.name);
        return Ok(Some(format!("T-{id} is the stack task of stack {name}")));
    }
    Ok(crate::stack::open_membership(conn, id)?.map(|m| {
        format!(
            "T-{id} is a member of stack {} (stack task T-{})",
            m.stack.name, m.stack.carrier
        )
    }))
}

/// Whether `id` is the stack task or a member of a design stack.
fn in_design_stack(conn: &Connection, id: i64) -> bool {
    let carried = crate::stack::of_carrier(conn, id).ok().flatten();
    let member = crate::stack::stack_of(conn, id).ok().flatten();
    carried.or(member).is_some_and(|s| s.is_design())
}

/// The design stack `id` has a layer in, and the first confirmed assembly that held it. A stack
/// whose task was canceled has freed its members, so it no longer counts.
fn joined_stack(conn: &Connection, id: i64) -> Result<Option<(String, i64)>> {
    let row: Option<(String, i64, i64)> = conn
        .query_row(
            "SELECT s.name, s.carrier_task_id, MIN(l.assembly)
             FROM stack_layer l
             JOIN stack s ON s.id = l.stack_id
             JOIN stack_member m ON m.stack_id = s.id AND m.task_id = l.task_id
             JOIN stack_assembly a ON a.stack_id = l.stack_id AND a.n = l.assembly
             WHERE l.task_id = ?1 AND s.kind = 'design' AND a.state = 'complete'
             GROUP BY s.id",
            params![id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(match row {
        Some((name, carrier, n)) if status::task_status(conn, carrier)? != Status::Canceled => {
            Some((name, n))
        }
        _ => None,
    })
}

fn refuse_stacked(why: &str, spec_cond: Cond, source: i64, design: bool) -> anyhow::Error {
    anyhow::anyhow!(
        "{why}. sr pushes a stack itself as one GitHub stack and closes it itself, so a {} watch \
         does not apply to it. Use `sr watch add --when done T-{source} --then notify` (or \
         `--then start T-m`): {}",
        spec_cond.cli(),
        if design {
            "a design task's `done` watch fires when the task joins its stack, and the stack's \
             members and its task close together once all the work is on the trunk and no PR is \
             open, at `sr watch --once` or `sr stack show`"
        } else {
            "a member is marked done when its stack's push closes it, and the stack task closes \
             by its own done-when"
        }
    )
}

fn tip_of(repo: &str, branch: &str) -> Result<String> {
    raw_commit(Path::new(repo), &format!("refs/heads/{branch}"))
        .with_context(|| format!("branch {branch} has no tip in {repo}"))
}

fn is_ancestor(repo: &str, a: &str, b: &str) -> Result<bool> {
    Ok(git::run_status(Path::new(repo), &["merge-base", "--is-ancestor", a, b])?.0)
}

fn shared_gate(
    conn: &Connection,
    h: &Home,
    task: i64,
    branch: &str,
    deadline: Option<Instant>,
) -> Result<Gate> {
    Ok(Gate::new(
        Path::new(&h.repo_path),
        DoneWhen::Pr,
        &h.trunk,
        h.has_remote,
        branch,
        cleanup::shared_branches(conn, task)?,
        deadline,
    ))
}

// ---- building a pin ---------------------------------------------------------------------

/// Resolves `spec` against the repo, GitHub and the tasks as they are now. Refuses what a
/// watch cannot act on; every network call is bounded.
fn build_pin(conn: &Connection, ws: i64, spec: &Spec, lim: &Limits) -> Result<Pin> {
    if !allowed(spec.cond, spec.act) {
        bail!(
            "a {} watch cannot {}; --when pr-ready takes merge or notify, --when done takes start \
             or notify, --when merged takes rebase or notify",
            spec.cond.cli(),
            spec.act.cli()
        );
    }
    let h = home(conn, ws)?;
    let src = task_facts(conn, spec.source)?;
    if src.workspace != ws {
        bail!("T-{} is in another workspace", spec.source);
    }
    if spec.opts.count.is_some() && !matches!(spec.cond, Cond::PrReady) {
        bail!("--count only applies to --when pr-ready");
    }
    if spec.opts.count == Some(0) {
        bail!("--count needs at least 1");
    }
    if (spec.opts.agent.is_some() || spec.opts.model.is_some() || spec.opts.effort.is_some())
        && spec.act != Act::Start
    {
        bail!("--agent, --model and --effort only apply to --then start");
    }
    if src.status == Status::Canceled {
        bail!("T-{} is canceled", spec.source);
    }
    match spec.cond {
        Cond::Done => {}
        Cond::PrReady | Cond::Merged => {
            if let Some(why) = stack_of(conn, spec.source, &src.kind)? {
                return Err(refuse_stacked(
                    &why,
                    spec.cond,
                    spec.source,
                    in_design_stack(conn, spec.source),
                ));
            }
            if matches!(src.kind.as_str(), "doc" | "stack" | "check") {
                bail!(
                    "T-{} is a {} task, which has no PR to watch",
                    spec.source,
                    src.kind
                );
            }
            if src.status == Status::Done {
                bail!("T-{} is already done", spec.source);
            }
            if src.branch.is_none() {
                bail!("T-{} has no branch yet; start it first", spec.source);
            }
        }
    }
    let workspace = h.path.clone();
    let source = format!("T-{}", spec.source);
    match (spec.cond, spec.act) {
        (_, Act::Notify) => Ok(Pin::Notify {
            workspace,
            condition: spec.cond.cli().to_owned(),
            source,
            count: spec.opts.count,
        }),
        (Cond::PrReady, Act::Merge) => merge_pin(conn, &h, spec, &src, lim),
        (Cond::Done, Act::Start) => start_pin(conn, &h, spec),
        (Cond::Merged, Act::Rebase) => rebase_pin(conn, &h, spec, &src, lim),
        _ => unreachable!("allowed() covers the pairs"),
    }
}

fn merge_pin(
    conn: &Connection,
    h: &Home,
    spec: &Spec,
    src: &TaskFacts,
    lim: &Limits,
) -> Result<Pin> {
    let (branch, worktree) = (
        src.branch.clone().context("no branch")?,
        src.worktree
            .clone()
            .filter(|w| Path::new(w).is_dir())
            .with_context(|| {
                format!(
                    "T-{} has no worktree on disk, so `git spr merge` has nowhere to run; use \
                     `--then notify`",
                    spec.source
                )
            })?,
    );
    if !h.has_remote {
        bail!(
            "{} has no origin remote, so there are no PRs to merge",
            h.repo_path
        );
    }
    if !Path::new(&worktree).join(".spr.yml").is_file()
        && !Path::new(&h.repo_path).join(".spr.yml").is_file()
    {
        bail!("the repo has no .spr.yml, so `git spr merge` does not apply; use `--then notify`");
    }
    let tip = tip_of(&h.repo_path, &branch)?;
    let gate = shared_gate(conn, h, spec.source, &branch, lim.call_deadline())?;
    let prs = gate
        .task_prs(&tip)
        .map_err(|e| anyhow::anyhow!("could not look up PRs: {}", e.why))?;
    if prs.commits.is_empty() {
        bail!("{branch} has no commits of its own beyond {}", h.trunk);
    }
    if let Some(c) = prs.commits.iter().find(|c| c.commit_id.is_none()) {
        bail!(
            "commit {} of {branch} has no commit-id trailer, so it is not an spr commit; use \
             `--then notify`",
            flow::short(&c.sha)
        );
    }
    let take = spec.opts.count.unwrap_or(prs.commits.len());
    if take > prs.commits.len() {
        bail!(
            "--count {take}, but {branch} has only {} commit(s) beyond {}",
            prs.commits.len(),
            h.trunk
        );
    }
    let mut pin_prs = Vec::new();
    for c in &prs.commits[..take] {
        let Some(p) = c.covering().filter(|p| p.state == "OPEN") else {
            bail!(
                "commit {} has no open spr PR (run `git spr update` in the worktree, or the PR is \
                 already merged or closed)",
                flow::short(&c.sha)
            );
        };
        pin_prs.push(PinPr {
            number: p.number,
            url: p.url.clone(),
            head: p.head_oid.clone().unwrap_or_default(),
        });
    }
    let count = spec.opts.count;
    let command = match count {
        Some(c) => format!("git spr merge --count {c}"),
        None => "git spr merge".to_owned(),
    };
    Ok(Pin::Merge {
        workspace: h.path.clone(),
        source: format!("T-{}", spec.source),
        branch,
        tip,
        worktree,
        trunk: h.trunk.clone(),
        spr_branch: done::spr_branch(Path::new(&h.repo_path), &h.trunk),
        count,
        command,
        prs: pin_prs,
    })
}

fn start_pin(conn: &Connection, h: &Home, spec: &Spec) -> Result<Pin> {
    let t = spec.target.context("start needs a task")?;
    let tf = task_facts(conn, t)?;
    if tf.workspace != h.id {
        bail!("T-{t} is in another workspace");
    }
    if t == spec.source {
        bail!("T-{t} cannot start itself");
    }
    if tf.kind == "stack" {
        bail!("T-{t} is a stack task; it gets its worktree at assembly");
    }
    if !matches!(tf.status, Status::Todo | Status::Failed) {
        bail!(
            "T-{t} is {}; only a todo or failed task can be started",
            tf.status
        );
    }
    if flow::load_task(conn, t)?.bound_run().is_some() {
        bail!("T-{t} is bound to a chat's run (--local-bind); a watch does not start it");
    }
    Overrides {
        model: spec.opts.model.clone(),
        effort: spec.opts.effort.clone(),
    }
    .validate()?;
    // A task in a test starts on the configured setting, so its pin names no model or effort.
    let in_test = crate::prompt_test::in_test(conn, t)?;
    let base = match crate::stack::start_default(conn, t)? {
        Some(crate::stack::StartDefault::Trunk { stack, trunk }) => {
            format!("trunk {trunk} (stack {stack})")
        }
        Some(crate::stack::StartDefault::After { stack, pred }) => {
            format!("the branch of T-{pred} (stack {stack})")
        }
        Some(crate::stack::StartDefault::Assembled { stack, .. }) => {
            format!("the top of the latest assembly of stack {stack}, or its trunk")
        }
        None => format!("the repo's base {}", h.trunk),
    };
    Ok(Pin::Start {
        workspace: h.path.clone(),
        source: format!("T-{}", spec.source),
        target: format!("T-{t}"),
        status: tf.status.as_str().to_owned(),
        agent: spec
            .opts
            .agent
            .clone()
            .unwrap_or_else(|| "claude".to_owned()),
        model: if in_test {
            None
        } else {
            spec.opts.model.clone()
        },
        effort: if in_test {
            None
        } else {
            spec.opts.effort.clone()
        },
        base,
    })
}

/// Director-only: says a start watch's `--model` and `--effort` go unused for a task in a test.
fn test_notice(conn: &Connection, spec: &Spec) -> Result<()> {
    if spec.act != Act::Start || (spec.opts.model.is_none() && spec.opts.effort.is_none()) {
        return Ok(());
    }
    if let Some(t) = spec.target
        && let Some(m) = crate::prompt_test::test_of(conn, t)?
    {
        outln!(
            "T-{t} is in prompt test PT-{m}. Its --model and --effort are not used: it starts on \
             the configured setting."
        );
    }
    Ok(())
}

fn rebase_pin(
    conn: &Connection,
    h: &Home,
    spec: &Spec,
    src: &TaskFacts,
    lim: &Limits,
) -> Result<Pin> {
    let t = spec.target.context("rebase needs a task")?;
    let tf = task_facts(conn, t)?;
    if tf.workspace != h.id {
        bail!("T-{t} is in another workspace");
    }
    if let Some(why) = stack_of(conn, t, &tf.kind)? {
        return Err(refuse_stacked(
            &why,
            spec.cond,
            spec.source,
            in_design_stack(conn, t),
        ));
    }
    if matches!(tf.kind.as_str(), "doc" | "stack" | "check") {
        bail!("T-{t} is a {} task; there is nothing to rebase", tf.kind);
    }
    if matches!(tf.status, Status::Done | Status::Canceled) {
        bail!("T-{t} is {}", tf.status);
    }
    if t == spec.source {
        bail!("T-{t} cannot be rebased onto itself");
    }
    let (branch, worktree) = (
        tf.branch
            .clone()
            .with_context(|| format!("T-{t} has no branch yet"))?,
        tf.worktree
            .clone()
            .filter(|w| Path::new(w).is_dir())
            .with_context(|| format!("T-{t} has no worktree on disk"))?,
    );
    let parent_branch = src.branch.clone().context("no branch")?;
    if parent_branch == branch {
        bail!("T-{} and T-{t} share a branch", spec.source);
    }
    if !h.has_remote {
        bail!(
            "{} has no origin remote, so the merge cannot be seen",
            h.repo_path
        );
    }
    let parent_tip = tip_of(&h.repo_path, &parent_branch)?;
    let child_tip = tip_of(&h.repo_path, &branch)?;
    if parent_tip == child_tip || !is_ancestor(&h.repo_path, &parent_tip, &child_tip)? {
        bail!(
            "T-{t} ({branch}) is not built on T-{} ({parent_branch}) at {}: the parent's tip is \
             not an ancestor of the child's, or the child has no commits of its own",
            spec.source,
            flow::short(&parent_tip)
        );
    }
    let gate = shared_gate(conn, h, spec.source, &parent_branch, lim.call_deadline())?;
    let parent_commits = match gate.task_prs(&parent_tip) {
        Ok(p) => p.commits.iter().map(|c| c.sha.clone()).collect(),
        Err(e) => bail!("could not look up the parent's PRs: {}", e.why),
    };
    Ok(Pin::Rebase {
        workspace: h.path.clone(),
        source: format!("T-{}", spec.source),
        parent_branch,
        parent_tip,
        parent_commits,
        target: format!("T-{t}"),
        branch,
        worktree,
        child_tip,
        trunk: h.trunk.clone(),
    })
}

// ---- previews ---------------------------------------------------------------------------

/// The exact action, for the user to read before approving.
fn preview_lines(pin: &Pin) -> Vec<String> {
    let mut v = Vec::new();
    match pin {
        Pin::Merge {
            source,
            branch,
            tip,
            worktree,
            trunk,
            spr_branch,
            command,
            prs,
            ..
        } => {
            v.push(format!("when    {source} is pr-ready: every PR below is open, approved, and every required check passes"));
            v.push(format!("then    run `{command}`"));
            v.push(format!("in      {worktree}"));
            v.push(format!("branch  {branch} at {tip}"));
            v.push(format!("trunk   {trunk} (spr branch {spr_branch})"));
            for p in prs {
                v.push(format!("PR      #{} {} head {}", p.number, p.url, p.head));
            }
            v.push(
                "it fires only while every PR head and the branch tip are exactly these".to_owned(),
            );
        }
        Pin::Start {
            source,
            target,
            status,
            agent,
            model,
            effort,
            base,
            ..
        } => {
            v.push(format!("when    {source} is recorded done"));
            v.push(format!(
                "then    run `sr task start {target}` ({target} is {status} now)"
            ));
            v.push(format!("agent   {agent}"));
            v.push(format!(
                "model   {}",
                model.as_deref().unwrap_or("the configured default")
            ));
            v.push(format!(
                "effort  {}",
                effort.as_deref().unwrap_or("the configured default")
            ));
            v.push(format!("base    {base}"));
            v.push(format!("it fires only while {target} is still {status}"));
        }
        Pin::Rebase {
            source,
            parent_branch,
            parent_tip,
            target,
            branch,
            worktree,
            child_tip,
            trunk,
            ..
        } => {
            v.push(format!(
                "when    every PR of {source} ({parent_branch} at {parent_tip}) is merged"
            ));
            v.push(format!(
                "then    in {worktree}: fetch origin {trunk}, `git rebase --onto origin/{trunk} {parent_tip}`, then `git spr update --no-rebase`"
            ));
            v.push(format!(
                "branch  {target} {branch} at {child_tip}; only its own commits are replayed"
            ));
            v.push(format!(
                "it fires only while {branch} is still at {child_tip}"
            ));
        }
        Pin::Notify {
            condition, source, ..
        } => {
            v.push(format!("when    {source} is {condition}"));
            v.push(
                "then    send the Director an Orca status message (it acts on nothing)".to_owned(),
            );
        }
    }
    v
}

/// What differs between two pins, as `field: old -> new` lines.
fn pin_diff(old: &Pin, new: &Pin) -> Vec<String> {
    let (Ok(a), Ok(b)) = (serde_json::to_value(old), serde_json::to_value(new)) else {
        return Vec::new();
    };
    let (Some(a), Some(b)) = (a.as_object(), b.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (k, new_v) in b {
        match a.get(k) {
            Some(old_v) if old_v == new_v => {}
            Some(old_v) => out.push(format!("  {k}: {old_v} -> {new_v}")),
            None => out.push(format!("  {k}: (none) -> {new_v}")),
        }
    }
    out
}

fn show_preview(pin: &Pin, digest: &str) {
    for l in preview_lines(pin) {
        outln!("  {l}");
    }
    outln!("pin digest {}", short_digest(digest));
}

fn check_digest(confirm: &str, digest: &str) -> Result<()> {
    let c = confirm.trim().to_ascii_lowercase();
    if c.len() < DIGEST_MIN || !c.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!(
            "--confirm needs at least {DIGEST_MIN} hex characters of the pin digest `add` printed"
        );
    }
    if !digest.starts_with(&c) {
        bail!(
            "--confirm {c} is not the digest of what resolves now ({})",
            short_digest(digest)
        );
    }
    Ok(())
}

// ---- commands: add, list, show, cancel, re-arm ----------------------------------------------

fn refuse_worker(ctx: &Ctx, what: &str) -> Result<()> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!(
            "refusing `{what}`: {why}. A watch is the user's approval of an action, set up by the \
             Director from its own workspace; a worker never creates, re-arms, cancels or \
             runs one"
        );
    }
    Ok(())
}

fn session_id() -> Option<String> {
    std::env::var("CLAUDE_CODE_SESSION_ID")
        .ok()
        .filter(|s| !s.is_empty())
}

pub struct AddArgs<'a> {
    pub when: &'a [String],
    pub then: &'a [String],
    pub count: Option<usize>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub confirm: Option<&'a str>,
    pub workspace: Option<&'a str>,
}

fn spec_of(a: &AddArgs) -> Result<Spec> {
    let [cond, source] = a.when else {
        bail!("--when takes a condition and a task, like `--when pr-ready T-5`");
    };
    let act = Act::parse(a.then.first().context("--then needs an action")?)?;
    let target = match (act, &a.then[1..]) {
        (Act::Start | Act::Rebase, [t]) => Some(store::parse_task_id(t)?),
        (Act::Start | Act::Rebase, _) => {
            bail!(
                "--then {} takes a task, like `--then {} T-7`",
                act.cli(),
                act.cli()
            )
        }
        (_, []) => None,
        (_, _) => bail!("--then {} takes no task", act.cli()),
    };
    Ok(Spec {
        cond: Cond::parse(cond)?,
        source: store::parse_task_id(source)?,
        act,
        target,
        opts: Opts {
            count: a.count,
            agent: a.agent.clone(),
            model: a.model.clone(),
            effort: a.effort.clone(),
        },
    })
}

pub fn add(ctx: &mut Ctx, a: AddArgs) -> Result<()> {
    refuse_worker(ctx, "watch add")?;
    ctx.ingest();
    let ws = app::resolve_workspace(&ctx.conn, a.workspace)?;
    let spec = spec_of(&a)?;
    if let Some(t) = spec.target {
        crate::feature::guard_owner(ctx, t, "watch add")?;
    }
    let lim = Limits::from_env();
    let pin = build_pin(&ctx.conn, ws, &spec, &lim)?;
    let json = pin.json()?;
    let digest = digest_of(&json);
    if spec.act.acts() {
        let Some(confirm) = a.confirm else {
            outln!("this watch is not stored yet; it would act on exactly this:");
            show_preview(&pin, &digest);
            test_notice(&ctx.conn, &spec)?;
            outln!("to approve exactly this, run:\n  {}", spec.rerun(&digest));
            bail!("preview only: nothing was stored");
        };
        if let Err(e) = check_digest(confirm, &digest) {
            outln!("what resolves now:");
            show_preview(&pin, &digest);
            test_notice(&ctx.conn, &spec)?;
            outln!("to approve exactly this, run:\n  {}", spec.rerun(&digest));
            return Err(
                e.context("nothing was stored; something moved between preview and confirm")
            );
        }
    }
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO watch(workspace_id, condition, source_task_id, action, target_task_id,
                           approval_n)
         VALUES (?1, ?2, ?3, ?4, ?5, 1)",
        params![ws, spec.cond.db(), spec.source, spec.act.cli(), spec.target],
    )?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO watch_approval(watch_id, n, pin, digest, approved_by, session_id)
         VALUES (?1, 1, ?2, ?3, 'coordinator', ?4)",
        params![id, json, digest, session_id()],
    )?;
    let w = load(&tx, id)?;
    event(
        &tx,
        id,
        "created",
        &format!(
            "{}; approved pin digest {}",
            w.describe(),
            short_digest(&digest)
        ),
    )?;
    tx.commit()?;
    outln!("W-{id}");
    if spec.cond == Cond::Done && status::task_status(&ctx.conn, spec.source)? == Status::Done {
        outln!(
            "T-{} is already done; the next `sr watch --once` fires it",
            spec.source
        );
    }
    if matches!(spec.cond, Cond::PrReady | Cond::Merged) {
        outln!(
            "this watch is checked only by `sr watch --once` (run it from a timer; see the README)"
        );
    }
    Ok(())
}

fn approved_pin(conn: &Connection, w: &Watch) -> Result<(Pin, String)> {
    let (json, digest): (String, String) = conn.query_row(
        "SELECT pin, digest FROM watch_approval WHERE watch_id = ?1 AND n = ?2",
        params![w.id, w.approval_n],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let pin = serde_json::from_str(&json).context("the stored pin no longer parses")?;
    Ok((pin, digest))
}

fn selected(conn: &Connection, ws: Option<&Scope>, all: bool) -> Result<Vec<Watch>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {WATCH_COLS} FROM watch w
         WHERE (?1 IS NULL OR w.workspace_id IN (SELECT value FROM json_each(?1)))
           AND (?2 = 1 OR w.state IN ('pending', 'firing', 'needs_attention'))
         ORDER BY w.id"
    ))?;
    let rows = stmt
        .query_map(params![ws, all], watch_of)?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows)
}

pub fn list(ctx: &mut Ctx, workspace: Option<&str>, all: bool, json: bool) -> Result<()> {
    let ws = app::list_scope(&ctx.conn, workspace)?;
    let rows = selected(&ctx.conn, Some(&ws), all)?;
    if json {
        let v: Vec<Value> = rows
            .iter()
            .map(|w| {
                serde_json::json!({
                    "id": w.r(), "condition": w.cond.cli(), "source": format!("T-{}", w.source),
                    "action": w.act.cli(), "target": w.target.map(|t| format!("T-{t}")),
                    "state": w.state, "reason": w.reason, "approval": w.approval_n,
                    "last_outcome": w.last_outcome, "last_detail": w.last_detail,
                })
            })
            .collect();
        outln!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    outln!("{}", heartbeat_line(&ctx.conn)?);
    if rows.is_empty() {
        outln!("no watches");
        return Ok(());
    }
    outln!("{:<6} {:<16} {:<34} REASON", "ID", "STATE", "WATCH");
    for w in rows {
        let why = w
            .reason
            .as_deref()
            .or(w.last_detail.as_deref().filter(|_| w.state == "pending"))
            .map(|r| crate::design::escape(&clean(r, 160)))
            .unwrap_or_default();
        outln!("{:<6} {:<16} {:<34} {why}", w.r(), w.state, w.describe());
    }
    Ok(())
}

pub fn show(ctx: &mut Ctx, id: &str, json: bool) -> Result<()> {
    let w = load(&ctx.conn, parse_watch_id(id)?)?;
    let mut stmt = ctx.conn.prepare(
        "SELECT n, pin, digest, approved_by, session_id, created_at FROM watch_approval
         WHERE watch_id = ?1 ORDER BY n",
    )?;
    let approvals = stmt
        .query_map(params![w.id], |r| {
            Ok(serde_json::json!({
                "n": r.get::<_, i64>(0)?,
                "pin": serde_json::from_str::<Value>(&r.get::<_, String>(1)?).unwrap_or(Value::Null),
                "digest": r.get::<_, String>(2)?, "approved_by": r.get::<_, String>(3)?,
                "session_id": r.get::<_, Option<String>>(4)?, "at": r.get::<_, String>(5)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut stmt = ctx.conn.prepare(
        "SELECT created_at, kind, actor, body FROM watch_event WHERE watch_id = ?1 ORDER BY id",
    )?;
    let events = stmt
        .query_map(params![w.id], |r| {
            Ok(serde_json::json!({
                "at": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?,
                "actor": r.get::<_, String>(2)?, "body": r.get::<_, Option<String>>(3)?,
            }))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if json {
        let v = serde_json::json!({
            "id": w.r(), "condition": w.cond.cli(), "source": format!("T-{}", w.source),
            "action": w.act.cli(), "target": w.target.map(|t| format!("T-{t}")),
            "state": w.state, "reason": w.reason, "approval": w.approval_n,
            "approvals": approvals, "events": events,
        });
        outln!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    outln!("{}  {}  {}", w.r(), w.describe(), w.state);
    if let Some(r) = &w.reason {
        outln!("reason  {}", crate::design::escape(&clean(r, 600)));
    }
    for a in &approvals {
        outln!(
            "approval {} at {} digest {}{}",
            a["n"],
            a["at"].as_str().unwrap_or(""),
            a["digest"].as_str().map_or("", short_digest),
            a["session_id"]
                .as_str()
                .map_or(String::new(), |s| format!(" chat session {s}"))
        );
        outln!("  pin {}", a["pin"]);
    }
    for e in &events {
        outln!(
            "{}  {:<16} {}",
            e["at"].as_str().unwrap_or(""),
            e["kind"].as_str().unwrap_or(""),
            crate::design::escape(e["body"].as_str().unwrap_or(""))
        );
    }
    Ok(())
}

pub fn cancel(ctx: &mut Ctx, id: &str, reason: Option<&str>) -> Result<()> {
    refuse_worker(ctx, "watch cancel")?;
    let w = load(&ctx.conn, parse_watch_id(id)?)?;
    if let Some(t) = w.target {
        crate::feature::guard_owner(ctx, t, "watch cancel")?;
    }
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE watch SET state = 'canceled', reason = ?2
         WHERE id = ?1 AND state IN ('pending', 'needs_attention')",
        params![w.id, reason.map(|r| clean(r, 400))],
    )?;
    if changed != 1 {
        let now = load(&tx, w.id)?.state;
        bail!(
            "{} is {now}; only a pending or needs_attention watch is canceled{}",
            w.r(),
            if now == "firing" {
                " (its action is running)"
            } else {
                ""
            }
        );
    }
    event(
        &tx,
        w.id,
        "canceled",
        reason.unwrap_or("canceled by the Director"),
    )?;
    tx.commit()?;
    outln!("{} canceled", w.r());
    Ok(())
}

pub fn rearm(
    ctx: &mut Ctx,
    id: &str,
    confirm: Option<&str>,
    workspace: Option<&str>,
) -> Result<()> {
    refuse_worker(ctx, "watch re-arm")?;
    ctx.ingest();
    let w = load(&ctx.conn, parse_watch_id(id)?)?;
    if let Some(t) = w.target {
        crate::feature::guard_owner(ctx, t, "watch re-arm")?;
    }
    let ws = app::resolve_workspace(&ctx.conn, workspace)?;
    if w.workspace != ws {
        bail!("{} belongs to another workspace; pass --workspace", w.r());
    }
    if w.state != "needs_attention" {
        bail!(
            "{} is {}; only a needs_attention watch is re-armed",
            w.r(),
            w.state
        );
    }
    let (old, _) = approved_pin(&ctx.conn, &w)?;
    let spec = Spec {
        cond: w.cond,
        source: w.source,
        act: w.act,
        target: w.target,
        opts: opts_of(&old),
    };
    let pin = build_pin(&ctx.conn, ws, &spec, &Limits::from_env())
        .with_context(|| format!("{} cannot be re-armed as it is", w.r()))?;
    let json = pin.json()?;
    let digest = digest_of(&json);
    if w.act.acts() {
        let Some(confirm) = confirm else {
            outln!(
                "{} needs attention: {}",
                w.r(),
                w.reason
                    .as_deref()
                    .map_or_else(String::new, |r| clean(r, 400))
            );
            outln!("what would be approved now:");
            show_preview(&pin, &digest);
            test_notice(&ctx.conn, &spec)?;
            let diff = pin_diff(&old, &pin);
            if diff.is_empty() {
                outln!("unchanged from the approved pin");
            } else {
                outln!("changed from the approved pin:");
                for d in diff {
                    outln!("{d}");
                }
            }
            outln!(
                "to approve exactly this, run:\n  sr watch re-arm {} --confirm {}",
                w.r(),
                short_digest(&digest)
            );
            bail!("preview only: {} is still needs_attention", w.r());
        };
        check_digest(confirm, &digest)
            .context("the watch was not re-armed; rerun without --confirm for the new preview")?;
    }
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let n = w.approval_n + 1;
    tx.execute(
        "INSERT INTO watch_approval(watch_id, n, pin, digest, approved_by, session_id)
         VALUES (?1, ?2, ?3, ?4, 'coordinator', ?5)",
        params![w.id, n, json, digest, session_id()],
    )?;
    let changed = tx.execute(
        "UPDATE watch SET state = 'pending', reason = NULL, approval_n = ?2, claimed_pid = NULL,
                          claimed_at = NULL, last_outcome = NULL, last_detail = NULL
         WHERE id = ?1 AND state = 'needs_attention'",
        params![w.id, n],
    )?;
    if changed != 1 {
        bail!(
            "{} changed state while re-arming; nothing was changed",
            w.r()
        );
    }
    event(
        &tx,
        w.id,
        "re-armed",
        &format!("approval {n}, pin digest {}", short_digest(&digest)),
    )?;
    tx.commit()?;
    outln!("{} pending", w.r());
    Ok(())
}

// ---- evaluation -------------------------------------------------------------------------

/// What one look at a watch found.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Eval {
    NotMet(String),
    Met(String),
    /// Something is wrong that waiting will not fix: the watch stops for the user.
    Attention(String),
}

fn evaluate(ctx: &Ctx, w: &Watch, pin: &Pin, lim: &Limits) -> Eval {
    eval_inner(ctx, w, pin, lim)
        .unwrap_or_else(|e| Eval::Attention(format!("could not evaluate it: {e:#}")))
}

fn eval_inner(ctx: &Ctx, w: &Watch, pin: &Pin, lim: &Limits) -> Result<Eval> {
    let conn = &ctx.conn;
    let src = task_facts(conn, w.source)?;
    if src.status == Status::Canceled {
        return Ok(Eval::Attention(format!("T-{} was canceled", w.source)));
    }
    if let Some(t) = w.target {
        let tf = task_facts(conn, t)?;
        if matches!(tf.status, Status::Canceled | Status::Done) {
            return Ok(Eval::Attention(format!("T-{t} is {}", tf.status)));
        }
        if w.act == Act::Rebase
            && let Some(why) = stack_of(conn, t, &tf.kind)?
        {
            return Ok(Eval::Attention(format!("{why}; nothing runs")));
        }
    }
    if matches!(w.cond, Cond::PrReady | Cond::Merged)
        && let Some(why) = stack_of(conn, w.source, &src.kind)?
    {
        return Ok(Eval::Attention(format!("{why}; nothing runs")));
    }
    let h = home(conn, w.workspace)?;
    match w.cond {
        Cond::Done => {
            if let (Pin::Start { target, status, .. }, Some(t)) = (pin, w.target) {
                let now = task_facts(conn, t)?.status;
                if now.as_str() != status {
                    return Ok(Eval::Attention(format!(
                        "{target} is {now} now; it was {status} when the start was approved"
                    )));
                }
            }
            if src.status == Status::Done {
                return Ok(Eval::Met(format!("T-{} is done", w.source)));
            }
            Ok(match joined_stack(conn, w.source)? {
                Some((name, n)) => {
                    Eval::Met(format!("T-{} joined stack {name} (assembly {n})", w.source))
                }
                None => Eval::NotMet(format!("T-{} is {}", w.source, src.status)),
            })
        }
        Cond::PrReady => eval_pr_ready(w, pin, &h, &src, lim, conn),
        Cond::Merged => eval_merged(w, pin, &h, &src, lim, conn),
    }
}

fn eval_pr_ready(
    w: &Watch,
    pin: &Pin,
    h: &Home,
    src: &TaskFacts,
    lim: &Limits,
    conn: &Connection,
) -> Result<Eval> {
    let repo = Path::new(&h.repo_path);
    let branch = src.branch.clone().context("the task has no branch")?;
    let tip = tip_of(&h.repo_path, &branch)?;
    let mut list: Vec<(i64, Option<String>)> = Vec::new();
    match pin {
        Pin::Merge {
            branch: pinned_branch,
            tip: pinned_tip,
            prs,
            ..
        } => {
            if &tip != pinned_tip || &branch != pinned_branch {
                return Ok(Eval::Attention(format!(
                    "{branch} moved: approved at {pinned_tip}, now {tip}"
                )));
            }
            list.extend(prs.iter().map(|p| (p.number, Some(p.head.clone()))));
        }
        _ => {
            let gate = shared_gate(conn, h, w.source, &branch, lim.call_deadline())?;
            let prs = gate
                .task_prs(&tip)
                .map_err(|e| anyhow::anyhow!("could not look up PRs: {}", e.why))?;
            let open: Vec<i64> = if prs.has_spr() {
                prs.commits
                    .iter()
                    .filter_map(|c| c.covering().filter(|p| p.state == "OPEN").map(|p| p.number))
                    .collect()
            } else {
                prs.branch
                    .iter()
                    .filter(|p| p.state == "OPEN")
                    .map(|p| p.number)
                    .take(1)
                    .collect()
            };
            if open.is_empty() {
                return Ok(Eval::NotMet("no open PR yet".to_owned()));
            }
            let take = pin_count(pin).map_or(open.len(), |c| c.min(open.len()));
            list.extend(open[..take].iter().map(|n| (*n, None)));
        }
    }
    let gh_repo = done::origin_gh_repo(repo, lim.call_deadline())?;
    let mut reviews = Vec::new();
    for (n, head) in &list {
        let r = done::pr_review(repo, &gh_repo, *n, lim.call_deadline())?;
        if let Some(pinned) = head
            && &r.view.head_oid != pinned
        {
            return Ok(Eval::Attention(format!(
                "head of #{n} moved: approved {pinned}, now {}",
                r.view.head_oid
            )));
        }
        if r.view.state != "OPEN" {
            return Ok(Eval::Attention(format!("PR #{n} is {}", r.view.state)));
        }
        reviews.push(r);
    }
    let mut why = Vec::new();
    for r in &reviews {
        let n = r.view.number;
        if r.view.draft {
            why.push(format!("#{n}: draft"));
        }
        match r.view.review_decision.as_deref() {
            Some("APPROVED") => {}
            Some(d) => why.push(format!("#{n}: review {d}")),
            None => why.push(format!(
                "#{n}: no approval (an empty review decision is not approved)"
            )),
        }
        match &r.checks {
            Checks::Green(_) => {}
            Checks::NoneRequired => why.push(format!("#{n}: no required check is reported")),
            Checks::Pending(k) => why.push(format!("#{n}: {k} required check(s) pending")),
            Checks::Failing(names) => {
                why.push(format!(
                    "#{n}: required check(s) failing: {}",
                    names.join(", ")
                ));
            }
        }
    }
    Ok(if why.is_empty() {
        Eval::Met(format!(
            "{} PR(s) approved with every required check passing",
            reviews.len()
        ))
    } else {
        Eval::NotMet(why.join("; "))
    })
}

fn pin_count(pin: &Pin) -> Option<usize> {
    match pin {
        Pin::Merge { count, .. } | Pin::Notify { count, .. } => *count,
        _ => None,
    }
}

fn eval_merged(
    w: &Watch,
    pin: &Pin,
    h: &Home,
    src: &TaskFacts,
    lim: &Limits,
    conn: &Connection,
) -> Result<Eval> {
    let (branch, tip) = match pin {
        Pin::Rebase {
            parent_branch,
            parent_tip,
            branch: child,
            child_tip,
            ..
        } => {
            let now = tip_of(&h.repo_path, child)?;
            if &now != child_tip {
                return Ok(Eval::Attention(format!(
                    "{child} moved: approved at {child_tip}, now {now}"
                )));
            }
            (parent_branch.clone(), parent_tip.clone())
        }
        _ => {
            let branch = src.branch.clone().context("the task has no branch")?;
            let tip = tip_of(&h.repo_path, &branch)?;
            (branch, tip)
        }
    };
    let gate = shared_gate(conn, h, w.source, &branch, lim.call_deadline())?;
    let found = done::classify(&gate, &tip, &h.trunk, h.has_remote);
    Ok(match (&found, pin) {
        (Found::Failed(why), _) => Eval::Attention(format!("could not look up the PRs: {why}")),
        (Found::Merged { head, spr: 0, .. }, Pin::Rebase { parent_tip, .. })
            if head.as_deref() != Some(parent_tip.as_str()) =>
        {
            Eval::Attention(format!(
                "the merged PR's head is {}, not the approved tip {parent_tip}",
                head.as_deref().unwrap_or("unknown")
            ))
        }
        (Found::Merged { .. } | Found::Landed { .. }, _) => Eval::Met(found.describe()),
        _ => Eval::NotMet(found.describe()),
    })
}

fn record_eval(conn: &Connection, w: &Watch, ev: &Eval) -> Result<()> {
    let (outcome, detail) = match ev {
        Eval::NotMet(d) => ("not_met", d),
        Eval::Met(d) => ("met", d),
        Eval::Attention(d) => ("attention", d),
    };
    let detail = clean(detail, 600);
    let changed =
        w.last_outcome.as_deref() != Some(outcome) || w.last_detail.as_deref() != Some(&detail);
    conn.execute(
        "UPDATE watch SET checked_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                          last_outcome = ?2, last_detail = ?3 WHERE id = ?1",
        params![w.id, outcome, detail],
    )?;
    if changed {
        let text = match ev {
            Eval::NotMet(_) => "not met",
            Eval::Met(_) => "met",
            Eval::Attention(_) => "needs attention",
        };
        event(
            conn,
            w.id,
            "evaluated",
            &format!("evaluated: {text} ({detail})"),
        )?;
    }
    Ok(())
}

// ---- claim and transitions ----------------------------------------------------------------

/// `pending -> firing` as a compare-and-set; only the claimant acts.
fn claim(ctx: &mut Ctx, w: &Watch) -> Result<bool> {
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE watch SET state = 'firing', claimed_pid = ?2,
                          claimed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?1 AND state = 'pending'",
        params![w.id, std::process::id()],
    )?;
    if changed == 1 {
        event(
            &tx,
            w.id,
            "claimed",
            &format!("claimed by pid {}", std::process::id()),
        )?;
    }
    tx.commit()?;
    Ok(changed == 1)
}

/// The task an acting watch changes, which gets the task event.
fn acted_task(w: &Watch) -> i64 {
    w.target.unwrap_or(w.source)
}

fn to_attention(ctx: &mut Ctx, w: &Watch, reason: &str) -> Result<()> {
    let reason = clean(reason, 800);
    let changed = ctx.conn.execute(
        "UPDATE watch SET state = 'needs_attention', reason = ?2, claimed_pid = NULL,
                          claimed_at = NULL
         WHERE id = ?1 AND state IN ('pending', 'firing')",
        params![w.id, reason],
    )?;
    if changed != 1 {
        return Ok(());
    }
    event(&ctx.conn, w.id, "needs_attention", &reason)?;
    if w.act.acts() {
        task_event(
            &ctx.conn,
            acted_task(w),
            "watch_needs_attention",
            &format!("{}: {reason}", w.r()),
        )?;
    }
    // Resending is pointless when the failure is the send itself.
    if !reason.starts_with(SEND_FAILED) {
        tell_coordinator(ctx, w, "needs attention", &reason);
    }
    Ok(())
}

fn finish(ctx: &mut Ctx, w: &Watch, res: Result<String, String>) -> Result<()> {
    match res {
        Err(reason) => to_attention(ctx, w, &reason),
        Ok(detail) => {
            let detail = clean(&detail, 800);
            let changed = ctx.conn.execute(
                "UPDATE watch SET state = 'fired', reason = NULL, claimed_pid = NULL,
                                  claimed_at = NULL
                 WHERE id = ?1 AND state = 'firing'",
                params![w.id],
            )?;
            if changed != 1 {
                return Ok(());
            }
            event(&ctx.conn, w.id, "fired", &detail)?;
            if w.act.acts() {
                task_event(
                    &ctx.conn,
                    acted_task(w),
                    "watch_fired",
                    &format!("{}: {detail}", w.r()),
                )?;
                tell_coordinator(ctx, w, "fired", &detail);
            }
            Ok(())
        }
    }
}

/// Best effort for an acting watch: a failed send is an event, and the watch keeps its state.
fn tell_coordinator(ctx: &Ctx, w: &Watch, headline: &str, detail: &str) {
    if let Err(e) = send_status(ctx, w, headline, detail) {
        let _ = event(
            &ctx.conn,
            w.id,
            "notify_failed",
            &clean(&format!("{e:#}"), 600),
        );
        errln!(
            "sr: warning: could not tell the Director about {}: {e:#}",
            w.r()
        );
    }
}

/// The Orca status message to the run of the source task (bound run, else the workspace's).
fn send_status(ctx: &Ctx, w: &Watch, headline: &str, detail: &str) -> Result<()> {
    let run: Option<String> = ctx.conn.query_row(
        "SELECT coalesce(t.orca_run_id, ws.orca_run_id)
         FROM task t JOIN workspace ws ON ws.id = t.workspace_id WHERE t.id = ?1",
        params![w.source],
        |r| r.get(0),
    )?;
    let run = run.context("the workspace has no Orca run; rerun `sr init`")?;
    let subject = format!("sr {}: {} {headline}", w.r(), w.describe());
    let payload = serde_json::json!({ "sr_watch": w.r() }).to_string();
    let args = [
        "orchestration",
        "send",
        "--to",
        &format!("run:{run}"),
        "--type",
        "status",
        "--subject",
        &subject,
        "--body",
        &clean(detail, 500),
        "--payload",
        &payload,
    ];
    ctx.orca
        .run_by(args, Limits::from_env().call_deadline())
        .map(|_| ())
}

// ---- the clean, idle tree ---------------------------------------------------------------------

/// Why `git spr` and `git rebase` must not run in `worktree` now, if they must not.
fn blockers(
    ctx: &Ctx,
    task: i64,
    h: &Home,
    worktree: &str,
    branch: &str,
) -> Result<Option<String>> {
    let wt = Path::new(worktree);
    let recorded: Option<String> = ctx.conn.query_row(
        "SELECT worktree FROM task WHERE id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    let canon = |p: &str| std::fs::canonicalize(p).unwrap_or_else(|_| p.into());
    if !wt.is_dir() || recorded.as_deref().map(canon) != Some(canon(worktree)) {
        return Ok(Some(format!(
            "{worktree} is not the worktree sr recorded for T-{task}"
        )));
    }
    match git::toplevel(wt) {
        Some(top) if canon(&top) == canon(worktree) => {}
        _ => {
            return Ok(Some(format!(
                "{worktree} is not the root of a git worktree"
            )));
        }
    }
    let head = git::run_status(wt, &["symbolic-ref", "--short", "-q", "HEAD"])?.1;
    // A jj workspace is detached on purpose; it counts as on the branch at the branch's tip.
    let at_tip = head.is_empty()
        && crate::jj::mode_of_task(&ctx.conn, task)? == crate::jj::Mode::Workers
        && git::run_status(wt, &["rev-parse", "HEAD"])?.1
            == git::run_status(
                wt,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{branch}^{{commit}}"),
                ],
            )?
            .1;
    if head != branch && !at_tip {
        return Ok(Some(format!(
            "{worktree} has {} checked out, not {branch}",
            if head.is_empty() {
                "a detached HEAD"
            } else {
                &head
            }
        )));
    }
    let dirty = git::run(
        wt,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--untracked-files=all",
        ],
    )?;
    if !dirty.is_empty() {
        return Ok(Some(format!(
            "{} uncommitted or untracked path(s) in {worktree}",
            dirty.lines().count()
        )));
    }
    for marker in cleanup::IN_PROGRESS {
        let p = git::run(
            wt,
            &["rev-parse", "--path-format=absolute", "--git-path", marker],
        )?;
        if Path::new(&p).exists() {
            return Ok(Some(format!(
                "a git operation is in progress in {worktree} ({marker})"
            )));
        }
    }
    if let Some(hold) =
        cleanup::branch_in_progress(Path::new(&h.repo_path), &format!("refs/heads/{branch}"))?
    {
        return Ok(Some(hold.why().to_owned()));
    }
    if !ctx.ingested {
        return Ok(Some(
            "Orca's worker list was not read in this run, so a live worker cannot be ruled out"
                .to_owned(),
        ));
    }
    if let Some(dispatch) = reclaim::live_worker(&ctx.conn, task)? {
        return Ok(Some(format!(
            "worker {dispatch} of T-{task} may still be running"
        )));
    }
    if let procs::Probe::Found(found) =
        procs::scan(None).probe(None, Some(wt), procs::own_runtime().as_deref())
    {
        let first = found
            .first()
            .map_or_else(String::new, procs::Match::describe);
        return Ok(Some(format!("a process is running in {worktree}: {first}")));
    }
    Ok(None)
}

// ---- actions ----------------------------------------------------------------------------

fn act(ctx: &mut Ctx, w: &Watch, pin: &Pin, met: &str, lim: &Limits) -> Result<String, String> {
    let r = match pin {
        Pin::Notify { .. } => send_status(ctx, w, "fired", met)
            .map(|()| met.to_owned())
            .map_err(|e| format!("{SEND_FAILED}: {e:#}")),
        Pin::Start { .. } => act_start(ctx, w, pin),
        Pin::Merge { .. } => act_merge(ctx, w, pin, lim),
        Pin::Rebase { .. } => act_rebase(ctx, w, pin, lim),
    };
    r.map_err(|e| clean(&e, 1200))
}

fn act_start(ctx: &mut Ctx, w: &Watch, pin: &Pin) -> Result<String, String> {
    let (
        Pin::Start {
            source,
            target,
            status,
            agent,
            model,
            effort,
            ..
        },
        Some(t),
    ) = (pin, w.target)
    else {
        return Err("a start watch has no target".to_owned());
    };
    let now = status::task_status(&ctx.conn, t).map_err(|e| format!("{e:#}"))?;
    if now.as_str() != status {
        return Err(format!(
            "{target} is {now} now; it was {status} when approved"
        ));
    }
    let args = StartArgs {
        agent: agent.clone(),
        base: None,
        base_local: None,
        after: None,
        fresh: false,
        local_bind: false,
        take: false,
        confirm_workspace: None,
        overrides: Overrides {
            model: model.clone(),
            effort: effort.clone(),
        },
    };
    app::task_start_for_watch(ctx, t, args, w.workspace)
        .map_err(|e| format!("`sr task start {target}` failed: {e:#}"))?;
    Ok(format!(
        "started {target} after {source} was recorded done (approval {})",
        w.approval_n
    ))
}

/// `git spr <args>` in `dir`: `$SR_GIT_SPR` when set, else `git spr`.
fn spr_command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = match std::env::var_os("SR_GIT_SPR").filter(|v| !v.is_empty()) {
        Some(p) => Command::new(p),
        None => {
            let mut c = Command::new("git");
            c.arg("spr");
            c
        }
    };
    cmd.args(args)
        .current_dir(dir)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_EDITOR", "true");
    cmd
}

struct Ran {
    ok: bool,
    code: Option<i32>,
    stderr: String,
}

fn run_bounded(cmd: &mut Command, lim: &Limits) -> Result<Ran, String> {
    let out = git::output_by(cmd, lim.action_deadline()).map_err(|e| {
        if e.downcast_ref::<git::TimedOut>().is_some() {
            format!(
                "killed after {} ms (SR_WATCH_ACTION_MS); check the result by hand",
                lim.action.as_millis()
            )
        } else {
            format!("could not run it: {e:#}")
        }
    })?;
    let mut stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    if stderr.len() > STDERR_KEEP {
        let mut cut = STDERR_KEEP;
        while !stderr.is_char_boundary(cut) {
            cut -= 1;
        }
        stderr.truncate(cut);
    }
    Ok(Ran {
        ok: out.status.success(),
        code: out.status.code(),
        stderr,
    })
}

fn record_run(conn: &Connection, w: &Watch, what: &str, r: &Ran) {
    let body = format!(
        "{what}: exit {}{}",
        r.code
            .map_or_else(|| "by signal".to_owned(), |c| c.to_string()),
        if r.stderr.trim().is_empty() {
            String::new()
        } else {
            format!("; stderr: {}", clean(&r.stderr, STDERR_KEEP))
        }
    );
    let _ = event(conn, w.id, "action", &body);
}

fn act_merge(ctx: &mut Ctx, w: &Watch, pin: &Pin, lim: &Limits) -> Result<String, String> {
    let Pin::Merge {
        worktree,
        branch,
        tip,
        prs,
        command,
        count,
        ..
    } = pin
    else {
        return Err("not a merge pin".to_owned());
    };
    let h = home(&ctx.conn, w.workspace).map_err(|e| format!("{e:#}"))?;
    if let Some(why) = blockers(ctx, w.source, &h, worktree, branch)
        .map_err(|e| format!("could not check the tree: {e:#}"))?
    {
        return Err(why);
    }
    let now = tip_of(&h.repo_path, branch).map_err(|e| format!("{e:#}"))?;
    if &now != tip {
        return Err(format!("{branch} moved: approved at {tip}, now {now}"));
    }
    let count_arg = count.map(|c| c.to_string());
    let mut args = vec!["merge"];
    if let Some(c) = &count_arg {
        args.extend(["--count", c]);
    }
    let ran = run_bounded(&mut spr_command(Path::new(worktree), &args), lim)?;
    record_run(&ctx.conn, w, command, &ran);
    if !ran.ok {
        return Err(format!(
            "`{command}` exited {}: {}",
            ran.code
                .map_or_else(|| "by signal".to_owned(), |c| c.to_string()),
            clean(&ran.stderr, 600)
        ));
    }
    let gh_repo = done::origin_gh_repo(Path::new(&h.repo_path), lim.call_deadline())
        .map_err(|e| format!("`{command}` exited 0, but the result could not be checked: {e:#}"))?;
    for p in prs {
        let v = done::pr_view(
            Path::new(&h.repo_path),
            &gh_repo,
            p.number,
            lim.call_deadline(),
        )
        .map_err(|e| {
            format!(
                "`{command}` exited 0, but #{} could not be checked: {e:#}",
                p.number
            )
        })?;
        if v.state != "MERGED" {
            return Err(format!(
                "`{command}` exited 0, but #{} is still {}",
                p.number, v.state
            ));
        }
    }
    Ok(format!(
        "{command} merged {} PR(s): {}",
        prs.len(),
        prs.iter()
            .map(|p| format!("#{}", p.number))
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

fn act_rebase(ctx: &mut Ctx, w: &Watch, pin: &Pin, lim: &Limits) -> Result<String, String> {
    let Pin::Rebase {
        target,
        parent_tip,
        worktree,
        branch,
        child_tip,
        trunk,
        ..
    } = pin
    else {
        return Err("not a rebase pin".to_owned());
    };
    let t = w.target.ok_or("a rebase watch has no target")?;
    let h = home(&ctx.conn, w.workspace).map_err(|e| format!("{e:#}"))?;
    if let Some(why) = blockers(ctx, t, &h, worktree, branch)
        .map_err(|e| format!("could not check the tree: {e:#}"))?
    {
        return Err(why);
    }
    let now = tip_of(&h.repo_path, branch).map_err(|e| format!("{e:#}"))?;
    if &now != child_tip {
        return Err(format!(
            "{branch} moved: approved at {child_tip}, now {now}"
        ));
    }
    let tracking = format!("refs/remotes/origin/{trunk}");
    let spec = format!("+refs/heads/{trunk}:{tracking}");
    match git::fetch_by(
        Path::new(&h.repo_path),
        &["fetch", "--quiet", "--no-tags", "origin", &spec],
        &[&tracking],
        lim.call_deadline(),
    ) {
        Ok((true, _, _)) => {}
        Ok((false, _, e)) => {
            return Err(format!(
                "could not fetch origin/{trunk}: {}",
                clean(&e, 400)
            ));
        }
        Err(e) => return Err(format!("could not fetch origin/{trunk}: {e:#}")),
    }
    let base = tip_of_ref(&h.repo_path, &tracking).map_err(|e| format!("{e:#}"))?;
    let wt = Path::new(worktree);
    let mut rebase = Command::new("git");
    rebase
        .arg("-C")
        .arg(wt)
        .args([
            "-c",
            "rebase.updateRefs=false",
            "rebase",
            "--no-autosquash",
            "--no-autostash",
            "--onto",
            &base,
            parent_tip,
        ])
        .env("GIT_EDITOR", "true")
        .env("GIT_SEQUENCE_EDITOR", "true");
    let ran = run_bounded(&mut rebase, lim)?;
    record_run(
        &ctx.conn,
        w,
        &format!(
            "git rebase --onto {} {}",
            flow::short(&base),
            flow::short(parent_tip)
        ),
        &ran,
    );
    if !ran.ok {
        let _ = Command::new("git")
            .arg("-C")
            .arg(wt)
            .args(["rebase", "--abort"])
            .output();
        let head = git::run(wt, &["rev-parse", "HEAD"]).unwrap_or_default();
        let dirty = git::run(wt, &["status", "--porcelain=v1"])
            .map(|s| !s.is_empty())
            .unwrap_or(true);
        let restored = if &head == child_tip && !dirty {
            format!("the rebase was aborted and {branch} is back at {child_tip}")
        } else {
            format!(
                "the rebase was aborted, but {worktree} is not back at {child_tip} with a clean tree; check it by hand"
            )
        };
        return Err(format!(
            "rebasing {target} onto origin/{trunk} failed ({}); {restored}",
            clean(&ran.stderr, 400)
        ));
    }
    let new_tip = git::run(wt, &["rev-parse", "HEAD"]).map_err(|e| format!("{e:#}"))?;
    let ran = run_bounded(&mut spr_command(wt, &["update", "--no-rebase"]), lim)?;
    record_run(&ctx.conn, w, "git spr update --no-rebase", &ran);
    if !ran.ok {
        return Err(format!(
            "{branch} was rebased ({child_tip} -> {new_tip}), but `git spr update --no-rebase` failed ({}): {}",
            ran.code
                .map_or_else(|| "by signal".to_owned(), |c| c.to_string()),
            clean(&ran.stderr, 400)
        ));
    }
    Ok(format!(
        "rebased {target} onto origin/{trunk} ({}): {child_tip} -> {new_tip}, then git spr update; its pipeline sees head_moved and goes back to review",
        flow::short(&base)
    ))
}

fn tip_of_ref(repo: &str, full: &str) -> Result<String> {
    raw_commit(Path::new(repo), full)
}

// ---- running watches ----------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Idle,
    Fired,
    Attention,
}

fn process(ctx: &mut Ctx, w: &Watch, lim: &Limits) -> Step {
    run_one(ctx, w, lim).unwrap_or_else(|e| {
        let _ = to_attention(ctx, w, &format!("internal error: {e:#}"));
        Step::Attention
    })
}

fn run_one(ctx: &mut Ctx, w: &Watch, lim: &Limits) -> Result<Step> {
    let (pin, _) = approved_pin(&ctx.conn, w)?;
    let ev = evaluate(ctx, w, &pin, lim);
    record_eval(&ctx.conn, w, &ev)?;
    match ev {
        Eval::NotMet(_) => Ok(Step::Idle),
        Eval::Attention(why) => {
            to_attention(ctx, w, &why)?;
            Ok(Step::Attention)
        }
        Eval::Met(met) => {
            if !claim(ctx, w)? {
                return Ok(Step::Idle);
            }
            let res = act(ctx, w, &pin, &met, lim);
            let step = if res.is_ok() {
                Step::Fired
            } else {
                Step::Attention
            };
            finish(ctx, w, res)?;
            Ok(step)
        }
    }
}

/// Fires the pending `done` watches on tasks `ids` that sr has just recorded done. Left to the
/// timer when the command runs as a worker. Never fails the command that closed the tasks.
pub fn on_done(ctx: &mut Ctx, ids: &[i64]) {
    if ids.is_empty() {
        return;
    }
    let coordinator = app::cwd_top()
        .and_then(|top| worker::context_at(&ctx.conn, &top))
        .is_ok_and(|w| w.is_none());
    if !coordinator {
        return;
    }
    let lim = Limits::from_env();
    for id in ids {
        let rows = ctx
            .conn
            .prepare(&format!(
                "SELECT {WATCH_COLS} FROM watch w
                 WHERE w.state = 'pending' AND w.condition = 'done' AND w.source_task_id = ?1
                 ORDER BY w.id"
            ))
            .and_then(|mut s| {
                s.query_map(params![id], watch_of)?
                    .collect::<rusqlite::Result<Vec<_>>>()
            });
        let rows = match rows {
            Ok(r) => r,
            Err(e) => {
                errln!("sr: warning: could not read the watches of T-{id}: {e}");
                continue;
            }
        };
        for w in rows {
            if process(ctx, &w, &lim) == Step::Attention {
                let why = load(&ctx.conn, w.id)
                    .ok()
                    .and_then(|x| x.reason)
                    .unwrap_or_default();
                errln!(
                    "sr: warning: {} needs attention: {why}; `sr watch show {}`",
                    w.r(),
                    w.r()
                );
            }
        }
    }
}

/// `sr watch --once`: every pending watch of every workspace (or `workspace`), then base sync.
pub fn once(ctx: &mut Ctx, workspace: Option<&str>) -> Result<()> {
    refuse_worker(ctx, "watch --once")?;
    ctx.auto_reclaim = false;
    ctx.tell_forgotten = false;
    let ws = workspace
        .map(|w| app::resolve_workspace(&ctx.conn, Some(w)))
        .transpose()?;
    if !ctx.try_ingest() {
        bail!(
            "could not read Orca's worker list, so a running worker cannot be ruled out; nothing \
             was evaluated (if orca is not on PATH, set SR_ORCA or `sr config set orca.bin <path>`)"
        );
    }
    let lim = Limits::from_env();
    let reaped = reap_stale(ctx, ws, &lim)?;
    let pending: Vec<i64> = ctx
        .conn
        .prepare(
            "SELECT id FROM watch WHERE state = 'pending' AND (?1 IS NULL OR workspace_id = ?1)
             ORDER BY id",
        )?
        .query_map(params![ws], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let (mut attention, mut fired) = (reaped, 0);
    for id in pending {
        let w = load(&ctx.conn, id)?;
        if w.state != "pending" {
            continue;
        }
        let step = process(ctx, &w, &lim);
        let now = load(&ctx.conn, id)?;
        let note = now
            .reason
            .clone()
            .or_else(|| now.last_detail.clone())
            .unwrap_or_default();
        outln!(
            "{}  {:<34} {:<16} {}",
            now.r(),
            now.describe(),
            now.state,
            clean(&note, 200)
        );
        match step {
            Step::Attention => attention += 1,
            Step::Fired => fired += 1,
            Step::Idle => {}
        }
    }
    attention += report_rewritten(ctx, ws);
    attention += report_hand_marked(ctx, ws, &lim);
    attention += close_landed_stacks(ctx, ws);
    let synced = crate::basesync::run(ctx, ws, &lim);
    if let Err(e) = &synced {
        errln!("sr: warning: base sync failed: {e:#}");
    }
    let outcome = if attention > 0 { "attention" } else { "ok" };
    let detail = format!("{fired} fired, {attention} need attention");
    ctx.conn.execute(
        "INSERT INTO watch_heartbeat(id, at, outcome, detail)
         VALUES (1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), ?1, ?2)
         ON CONFLICT(id) DO UPDATE SET at = excluded.at, outcome = excluded.outcome,
                                       detail = excluded.detail",
        params![outcome, detail],
    )?;
    if attention > 0 {
        bail!("{attention} watch(es) need attention; `sr watch list`");
    }
    Ok(())
}

/// Reports each open task of a jj `checkout` repo whose branch jj rewrote from another checkout
/// (see [`crate::jj::rewritten`]). Each distinct HEAD and tip pair is recorded once.
fn report_rewritten(ctx: &mut Ctx, ws: Option<i64>) -> usize {
    let tasks: Vec<i64> = ctx
        .conn
        .prepare(
            "SELECT t.id FROM task t JOIN workspace w ON w.id = t.workspace_id
             JOIN repo r ON r.id = w.repo_id
             WHERE r.jj = 'checkout' AND (?1 IS NULL OR t.workspace_id = ?1)
               AND t.worktree IS NOT NULL AND t.branch IS NOT NULL
               AND t.kind NOT IN ('stack', 'check')
               AND NOT EXISTS (SELECT 1 FROM task_event e WHERE e.task_id = t.id
                               AND e.kind IN ('done', 'canceled'))
             ORDER BY t.id",
        )
        .and_then(|mut q| {
            q.query_map(params![ws], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap_or_default();
    let mut attention = 0;
    for id in tasks {
        let rw = match crate::jj::rewritten(&ctx.conn, id) {
            Ok(Some(rw)) => rw,
            Ok(None) => continue,
            Err(e) => {
                errln!("sr: warning: could not check whether T-{id}'s branch was rewritten: {e:#}");
                continue;
            }
        };
        errln!("sr: T-{id}: {}", rw.director_text());
        attention += 1;
        let body = format!(
            "{} HEAD {} but the branch is at {}",
            rw.branch, rw.head, rw.tip
        );
        let seen: bool = ctx
            .conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM task_event
                               WHERE task_id = ?1 AND kind = 'branch_rewritten' AND body = ?2)",
                params![id, body],
                |r| r.get(0),
            )
            .unwrap_or(true);
        if !seen {
            let _ = task_event(&ctx.conn, id, "branch_rewritten", &body);
        }
    }
    attention
}

/// Reports each open pushed design stack whose PRs a person marked ready, or whose turn-back to
/// draft did not finish. Changes nothing on GitHub; a failed read leaves the record as it was.
fn report_hand_marked(ctx: &mut Ctx, ws: Option<i64>, lim: &Limits) -> usize {
    let stacks: Vec<(i64, String)> = ctx
        .conn
        .prepare(
            "SELECT s.carrier_task_id, r.path FROM stack s
             JOIN workspace w ON w.id = s.workspace_id JOIN repo r ON r.id = w.repo_id
             WHERE s.kind = 'design' AND (?1 IS NULL OR s.workspace_id = ?1)
               AND EXISTS (SELECT 1 FROM stack_push p WHERE p.stack_id = s.id
                           AND p.completed_at IS NOT NULL)
               AND NOT EXISTS (SELECT 1 FROM task_event e WHERE e.task_id = s.carrier_task_id
                               AND e.kind IN ('done', 'canceled'))
             ORDER BY s.id",
        )
        .and_then(|mut q| {
            q.query_map(params![ws], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap_or_default();
    let mut attention = 0;
    for (id, path) in stacks {
        let st = match crate::stack::of_carrier(&ctx.conn, id) {
            Ok(Some(st)) => st,
            _ => continue,
        };
        let found = match crate::ready::hand_marked(ctx, Path::new(&path), &st) {
            Ok(f) => f,
            Err(e) => {
                errln!(
                    "sr: warning: could not check stack {} for PRs marked ready by hand: {e:#}",
                    st.name
                );
                continue;
            }
        };
        let fresh = match crate::ready::record_hand_marked(&ctx.conn, &st, found.as_ref()) {
            Ok(fresh) => fresh,
            Err(e) => {
                errln!(
                    "sr: warning: could not record the report on stack {}: {e:#}",
                    st.name
                );
                false
            }
        };
        let Some(found) = found else { continue };
        let text = found.text(&st.name);
        errln!("sr: {text}");
        attention += 1;
        if fresh && let Err(e) = tell_run(ctx, st.carrier, &st.name, &text, lim) {
            errln!(
                "sr: warning: could not tell the Director about stack {}: {e:#}",
                st.name
            );
            let _ = task_event(
                &ctx.conn,
                st.carrier,
                "stack_ready_by_hand_notify_failed",
                &clean(&format!("{e:#}"), 600),
            );
        }
    }
    attention
}

/// One Orca status to the run that owns the stack's task: the feature chat's, else the
/// workspace's.
fn tell_run(ctx: &Ctx, carrier: i64, stack: &str, text: &str, lim: &Limits) -> Result<()> {
    let run = crate::needs::owner_run(&ctx.conn, carrier)?;
    let run = run.context("the workspace has no Orca run; rerun `sr init`")?;
    let subject = format!("sr: stack {stack} has PRs marked ready outside sr");
    let args = [
        "orchestration",
        "send",
        "--to",
        &format!("run:{run}"),
        "--type",
        "status",
        "--subject",
        &subject,
        "--body",
        &clean(text, 500),
    ];
    ctx.orca.run_by(args, lim.call_deadline()).map(|_| ())
}

/// Closes each open pushed design stack whose work has landed and whose PRs are closed (D-43).
/// A PR closed without merging counts as needing attention; a failed GitHub read leaves the
/// stack open.
fn close_landed_stacks(ctx: &mut Ctx, ws: Option<i64>) -> usize {
    let stacks: Vec<(i64, String)> = ctx
        .conn
        .prepare(
            "SELECT s.carrier_task_id, w.path FROM stack s JOIN workspace w ON w.id = s.workspace_id
             WHERE s.kind = 'design' AND (?1 IS NULL OR s.workspace_id = ?1)
               AND EXISTS (SELECT 1 FROM stack_push p WHERE p.stack_id = s.id
                           AND p.completed_at IS NOT NULL)
               AND NOT EXISTS (SELECT 1 FROM task_event e WHERE e.task_id = s.carrier_task_id
                               AND e.kind IN ('done', 'canceled'))
             ORDER BY s.id",
        )
        .and_then(|mut q| {
            q.query_map(params![ws], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .unwrap_or_default();
    let mut attention = 0;
    for (id, path) in stacks {
        let st = match crate::stack::of_carrier(&ctx.conn, id) {
            Ok(Some(st)) => st,
            _ => continue,
        };
        match crate::stack_cleanup::close_if_landed(ctx, Path::new(&path), &st) {
            Ok(crate::stack_cleanup::Closing::NeedsUser(why)) => {
                errln!("sr: stack {} needs you: {why}", st.name);
                attention += 1;
            }
            Ok(crate::stack_cleanup::Closing::Waiting(why)) => {
                errln!("sr: stack {} stays open: {why}", st.name)
            }
            Ok(_) => {}
            Err(e) => errln!(
                "sr: warning: could not check whether stack {} landed: {e:#}",
                st.name
            ),
        }
    }
    attention
}

/// A watch left in `firing` past the action limit means the watcher died mid-action.
fn reap_stale(ctx: &mut Ctx, ws: Option<i64>, lim: &Limits) -> Result<usize> {
    let secs = (lim.action.as_secs() + STALE_GRACE_SECS) as i64;
    let stale: Vec<i64> = ctx
        .conn
        .prepare(
            "SELECT id FROM watch WHERE state = 'firing' AND (?1 IS NULL OR workspace_id = ?1)
               AND (julianday('now') - julianday(claimed_at)) * 86400.0 > ?2",
        )?
        .query_map(params![ws, secs], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let count = stale.len();
    for id in stale {
        let w = load(&ctx.conn, id)?;
        to_attention(
            ctx,
            &w,
            "the watcher stopped during the action; check the result by hand (it is not run again)",
        )?;
    }
    Ok(count)
}

// ---- showing watches -----------------------------------------------------------------------

/// A watch as `sr task list --json` and the status page show it on a task.
#[derive(Debug, Clone, Serialize)]
pub struct WatchRef {
    pub id: String,
    pub condition: String,
    pub action: String,
    /// `source` when the watch reads the task, `target` when it acts on it.
    pub role: &'static str,
    pub state: String,
    pub reason: Option<String>,
}

impl WatchRef {
    /// `watch:W-1(merge,pending)`.
    pub fn short(&self) -> String {
        format!("watch:{}({},{})", self.id, self.action, self.state)
    }
}

/// Watches that are live, or fired in the last 24 hours, by the tasks they read or act on.
pub fn refs_by_task(conn: &Connection, ws: Option<&Scope>) -> Result<HashMap<i64, Vec<WatchRef>>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {WATCH_COLS} FROM watch w
         WHERE (?1 IS NULL OR w.workspace_id IN (SELECT value FROM json_each(?1)))
           AND w.state != 'canceled'
           AND (w.state != 'fired' OR EXISTS (
                 SELECT 1 FROM watch_event e WHERE e.watch_id = w.id AND e.kind = 'fired'
                   AND e.created_at > strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '-1 day')))
         ORDER BY w.id"
    ))?;
    let rows = stmt
        .query_map(params![ws], watch_of)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out: HashMap<i64, Vec<WatchRef>> = HashMap::new();
    for w in rows {
        let make = |role| WatchRef {
            id: w.r(),
            condition: w.cond.cli().to_owned(),
            action: w.act.cli().to_owned(),
            role,
            state: w.state.clone(),
            reason: w.reason.as_deref().map(|r| clean(r, 300)),
        };
        out.entry(w.source).or_default().push(make("source"));
        if let Some(t) = w.target {
            out.entry(t).or_default().push(make("target"));
        }
    }
    Ok(out)
}

/// One line per watch that needs the user, for `sr task list`.
pub fn attention_footers(conn: &Connection, ws: Option<&Scope>) -> Result<Vec<String>> {
    Ok(selected(conn, ws, false)?
        .into_iter()
        .filter(|w| w.state == "needs_attention")
        .map(|w| {
            format!(
                "{} needs you: {}; sr watch show {}",
                w.r(),
                clean(w.reason.as_deref().unwrap_or(""), 200),
                w.r()
            )
        })
        .collect())
}

fn ago(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

/// `watcher last ran 3m ago (ok)`, or `watcher never ran`.
pub fn heartbeat_line(conn: &Connection) -> Result<String> {
    Ok(match heartbeat(conn)? {
        Some((age, outcome)) => format!("watcher last ran {} ago ({outcome})", ago(age)),
        None => "watcher never ran".to_owned(),
    })
}

fn heartbeat(conn: &Connection) -> Result<Option<(f64, String)>> {
    Ok(conn
        .query_row(
            "SELECT (julianday('now') - julianday(at)) * 86400.0, outcome FROM watch_heartbeat
             WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// The line `sr task list` prints when a watch or base sync needs the timer and it is not running.
pub fn stale_timer_line(conn: &Connection, ws: Option<&Scope>) -> Result<Option<String>> {
    let needed: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM watch w WHERE w.state = 'pending'
                          AND w.condition IN ('pr_ready', 'merged')
                          AND (?1 IS NULL OR w.workspace_id IN (SELECT value FROM json_each(?1))))
             OR EXISTS (SELECT 1 FROM stack s
                        WHERE s.kind = 'design'
                          AND (?1 IS NULL OR s.workspace_id IN (SELECT value FROM json_each(?1)))
                          AND EXISTS (SELECT 1 FROM stack_push p WHERE p.stack_id = s.id
                                      AND p.completed_at IS NOT NULL)
                          AND NOT EXISTS (SELECT 1 FROM task_event e
                                          WHERE e.task_id = s.carrier_task_id
                                            AND e.kind IN ('done', 'canceled')))
             OR EXISTS (SELECT 1 FROM repo r WHERE r.sync_base = 1
                          AND (?1 IS NULL OR r.id IN (SELECT repo_id FROM workspace
                                                      WHERE id IN (SELECT value FROM json_each(?1)))))",
        params![ws],
        |r| r.get(0),
    )?;
    if !needed {
        return Ok(None);
    }
    Ok(match heartbeat(conn)? {
        Some((age, _)) if age <= 600.0 => None,
        last => Some(format!(
            "sr: pending pr-ready or merged watches, base sync, and closing a pushed design stack \
             or reporting its PRs marked ready by hand run only from `sr watch --once`, which {}; \
             run it from a timer (README, \"Watches\")",
            last.map_or_else(
                || "never ran".to_owned(),
                |(age, _)| format!("last ran {} ago", ago(age))
            )
        )),
    })
}

/// A row of the status page's Watches section.
#[derive(Debug, Clone)]
pub struct PanelRow {
    pub id: String,
    pub summary: String,
    pub state: String,
    pub reason: String,
    pub workspace: String,
}

/// The status page's Watches section: live watches and those fired in the last 24 hours.
pub fn panel(conn: &Connection) -> Result<(String, Vec<PanelRow>)> {
    let live = refs_by_task(conn, None)?;
    let mut ids: Vec<i64> = live
        .values()
        .flatten()
        .filter_map(|r| r.id.strip_prefix("W-").and_then(|n| n.parse().ok()))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    let mut stmt = conn.prepare(&format!(
        "SELECT {WATCH_COLS}, s.path FROM watch w JOIN workspace s ON s.id = w.workspace_id
         WHERE w.id IN (SELECT value FROM json_each(?1)) ORDER BY w.id"
    ))?;
    let watches = stmt
        .query_map(params![db::id_list(&ids)], |r| {
            Ok((watch_of(r)?, r.get::<_, String>(11)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let rows = watches
        .into_iter()
        .map(|(w, path)| PanelRow {
            id: w.r(),
            summary: w.describe(),
            state: w.state.clone(),
            reason: clean(
                w.reason
                    .as_deref()
                    .or(w.last_detail.as_deref())
                    .unwrap_or(""),
                300,
            ),
            workspace: path,
        })
        .collect();
    Ok((heartbeat_line(conn)?, rows))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_documented_pairs_exist() {
        let all_c = [Cond::PrReady, Cond::Done, Cond::Merged];
        let all_a = [Act::Merge, Act::Start, Act::Rebase, Act::Notify];
        let pairs: Vec<_> = all_c
            .iter()
            .flat_map(|c| all_a.iter().map(move |a| (*c, *a)))
            .filter(|(c, a)| allowed(*c, *a))
            .collect();
        assert_eq!(pairs.len(), 6, "{pairs:?}");
        assert!(allowed(Cond::Merged, Act::Notify) && !allowed(Cond::Done, Act::Merge));
    }

    #[test]
    fn digests_need_twelve_hex_characters_of_the_full_digest() {
        let full = digest_of("{\"a\":1}");
        assert_eq!(full.len(), 64);
        assert!(check_digest(short_digest(&full), &full).is_ok());
        assert!(check_digest(&full, &full).is_ok());
        assert!(check_digest(&full[..11], &full).is_err());
        assert!(check_digest("zzzzzzzzzzzz", &full).is_err());
        assert!(check_digest("000000000000", &full).is_err());
    }

    #[test]
    fn required_checks_are_green_only_when_every_one_passes() {
        let rows = |v: &[(&str, &str)]| {
            v.iter()
                .map(|(n, b)| serde_json::json!({"name": n, "bucket": b}))
                .collect::<Vec<_>>()
        };
        assert_eq!(done::checks_of(&[]), Checks::NoneRequired);
        assert_eq!(
            done::checks_of(&rows(&[("a", "pass"), ("b", "skipping")])),
            Checks::Green(2)
        );
        assert_eq!(
            done::checks_of(&rows(&[("a", "pass"), ("b", "pending")])),
            Checks::Pending(1)
        );
        assert_eq!(
            done::checks_of(&rows(&[("a", "fail"), ("b", "pending")])),
            Checks::Failing(vec!["a".to_owned()])
        );
        assert_eq!(
            done::checks_of(&rows(&[("a", "mystery")])),
            Checks::Pending(1),
            "an unknown bucket is not proof of green"
        );
    }

    #[test]
    fn untrusted_text_is_escaped_and_bounded() {
        assert_eq!(clean("a\u{1b}[31m\nb", 100), "a\\x1b[31m\\nb");
        let long = "é".repeat(500);
        let c = clean(&long, 101);
        assert!(c.ends_with("...") && c.len() <= 104, "{}", c.len());
    }

    #[test]
    fn the_state_machine_is_enforced_by_the_database() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 't', 'misc'), (1, 'u', 'misc');
             INSERT INTO watch(workspace_id, condition, source_task_id, action, target_task_id, approval_n)
               VALUES (1, 'done', 1, 'start', 2, 1);
             INSERT INTO watch_approval(watch_id, n, pin, digest, approved_by) VALUES (1, 1, '{}', 'd', 'c');",
        )
        .unwrap();
        let bad = |sql: &str| conn.execute_batch(sql).is_err();
        assert!(bad(
            "INSERT INTO watch(workspace_id, condition, source_task_id, action) VALUES (1, 'done', 1, 'merge')"
        ));
        assert!(bad(
            "INSERT INTO watch(workspace_id, condition, source_task_id, action) VALUES (1, 'done', 1, 'start')"
        ));
        assert!(bad("DELETE FROM watch"));
        assert!(bad(
            "UPDATE watch SET action = 'notify', target_task_id = NULL"
        ));
        assert!(bad("UPDATE watch_approval SET digest = 'x'"));
        conn.execute_batch("UPDATE watch SET state = 'firing'")
            .unwrap();
        assert!(bad("UPDATE watch SET state = 'pending'"));
        conn.execute_batch("UPDATE watch SET state = 'needs_attention'")
            .unwrap();
        assert!(
            bad("UPDATE watch SET state = 'pending'"),
            "no re-arm without an approval"
        );
        assert!(bad("UPDATE watch SET state = 'pending', approval_n = 2"));
        conn.execute_batch(
            "INSERT INTO watch_approval(watch_id, n, pin, digest, approved_by) VALUES (1, 2, '{}', 'e', 'c');
             UPDATE watch SET state = 'pending', approval_n = 2;
             UPDATE watch SET state = 'firing';
             UPDATE watch SET state = 'fired';",
        )
        .unwrap();
        assert!(bad("UPDATE watch SET state = 'pending'"), "fired is final");
        assert!(
            bad("INSERT INTO watch_event(kind, actor) VALUES ('k', 'a')"),
            "needs one id"
        );
    }
}
