//! The repo gate on an assembled stack (T-149, section 7): the gate setting, the synthetic gate
//! plan the user approves, and `sr task advance` on the stack task.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::app::{self, Ctx, Dispatch, Placement, RunAs};
use crate::assemble::{self, Complete};
use crate::config::{self, ConfigRole, Overrides};
use crate::db;
use crate::flow::{self, PinSource, PinnedBase, TaskRow};
use crate::pipeline::{
    self, AssemblyFacts, DesignFacts, MAX_REPORT_BYTES, MAX_STEPS, PipelineFacts, PushFacts, Role,
    StackGateFacts, Stage,
};
use crate::stack::{self, Stack};
use crate::status;
use crate::{lean, spec, store};

/// Most bytes of gate text: the stored setting, a `--gate-file` and the commands joined.
pub const MAX_GATE_BYTES: usize = 16 * 1024;
/// Most bytes of one gate command.
pub const MAX_COMMAND_BYTES: usize = 1024;
const SHA_PREFIX: usize = 12;
/// What `sr init` and a missing gate suggest when the repo's mise config defines `check`.
pub const MISE_COMMAND: &str = "mise run check";

// ---- the gate text ------------------------------------------------------------------------

/// Characters that hide or reorder text: zero-width and bidirectional-format marks.
pub(crate) fn is_hidden(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'
            | '\u{200b}'..='\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{feff}'
    )
}

/// The commands in gate `text`, one per line, trimmed, blanks skipped. Refuses an over-long
/// command, a control, invisible or bidi character, a backtick, and 0 or over `MAX_STEPS` commands.
pub fn parse_commands(text: &str) -> Result<Vec<String>> {
    if text.len() > MAX_GATE_BYTES {
        bail!(
            "the gate is {} bytes; the limit is {MAX_GATE_BYTES}",
            text.len()
        );
    }
    let mut out = Vec::new();
    for (i, raw) in text.split('\n').enumerate() {
        let line = i + 1;
        let cmd = raw.trim();
        if cmd.is_empty() {
            continue;
        }
        if cmd.len() > MAX_COMMAND_BYTES {
            bail!(
                "gate line {line}: the command is {} bytes; the limit is {MAX_COMMAND_BYTES}",
                cmd.len()
            );
        }
        if let Some(c) = cmd.chars().find(|c| c.is_control()) {
            bail!(
                "gate line {line}: the command holds the control character U+{:04X}; a gate \
                 command is one plain line",
                c as u32
            );
        }
        if let Some(c) = cmd.chars().find(|c| is_hidden(*c)) {
            bail!(
                "gate line {line}: the command holds the invisible or bidirectional-format \
                 character U+{:04X}",
                c as u32
            );
        }
        if cmd.contains('`') {
            bail!(
                "gate line {line}: the command holds a backtick, which the plan's code span \
                 cannot quote; use $(...) instead"
            );
        }
        out.push(cmd.to_owned());
    }
    if out.is_empty() {
        bail!("the gate has no commands");
    }
    if out.len() > MAX_STEPS {
        bail!(
            "the gate has {} commands; the limit is {MAX_STEPS}",
            out.len()
        );
    }
    let joined = out.join("\n");
    if joined.len() > MAX_GATE_BYTES {
        bail!(
            "the gate is {} bytes; the limit is {MAX_GATE_BYTES}",
            joined.len()
        );
    }
    Ok(out)
}

/// The commands of a `--gate-file`: UTF-8, a regular file of 1 byte to 16 KiB.
pub fn read_gate_file(path: &Path) -> Result<Vec<String>> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if !meta.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    if meta.len() == 0 {
        bail!("the gate file {} is empty", path.display());
    }
    if meta.len() > MAX_GATE_BYTES as u64 {
        bail!(
            "the gate file {} is {} bytes; the limit is {MAX_GATE_BYTES}",
            path.display(),
            meta.len()
        );
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!("the gate file {} is not valid UTF-8", path.display()))?;
    parse_commands(&text).with_context(|| format!("in the gate file {}", path.display()))
}

/// The synthetic gate plan. It depends only on the stack name and the commands, so the same gate
/// text always has the same sha256.
pub fn plan_body(stack_name: &str, commands: &[String]) -> String {
    render_body(
        stack_name,
        commands,
        &format!(
            "sr wrote this plan; no worker did. Approving it lets a validator run the commands below,\n\
             with your permissions, on the top layer of stack {stack_name} at every assembly, until the gate\n\
             text changes.\n\n\
             If this is the repo's saved gate (not a `--gate-file`), approving it also lets sr approve\n\
             these same commands, without asking, on any gate plan it newly writes for another stack of\n\
             this repo that uses the saved gate. That lasts while this text is the newest saved gate you\n\
             approved for the repo, until you request changes on it or revise it. Approving a\n\
             `--gate-file` text reaches no other stack.\n\n"
        ),
    )
}

/// The wording before an approval reached other stacks; revisions in it stay valid and count.
fn plan_body_v1(stack_name: &str, commands: &[String]) -> String {
    render_body(
        stack_name,
        commands,
        &format!(
            "sr wrote this plan; no worker did. Approving it lets a validator run the commands below,\n\
             with your permissions, on the top layer of stack {stack_name} at every assembly, until the gate\n\
             text changes.\n\n"
        ),
    )
}

fn render_body(stack_name: &str, commands: &[String], opening: &str) -> String {
    let mut body = format!(
        "# Stack {stack_name}: repo gate\n\n{opening}\
         ## Scope\n\n\
         In scope: each gate command, run once, from the root of the stack task's worktree, which is\n\
         detached at the top layer's commit. Out of scope: changing code, fixing a failure, pushing,\n\
         and any command not listed.\n\n\
         ## VALIDATION\n\n"
    );
    for (i, c) in commands.iter().enumerate() {
        body.push_str(&format!(
            "{}. From the worktree root, run `{c}`; it exits 0.\n",
            i + 1
        ));
    }
    body
}

// ---- detecting a mise check task ----------------------------------------------------------

const MISE_CONFIGS: [&str; 6] = [
    "mise.toml",
    ".mise.toml",
    "mise/config.toml",
    ".mise/config.toml",
    ".config/mise.toml",
    ".config/mise/config.toml",
];
const MISE_TASK_DIRS: [&str; 5] = [
    "mise-tasks",
    ".mise-tasks",
    "mise/tasks",
    ".mise/tasks",
    ".config/mise/tasks",
];
const MAX_MISE_CONFIG_BYTES: u64 = 1024 * 1024;

/// Whether `root/rel` and every directory above it inside `root` are real (not symlinks).
fn plain_path(root: &Path, rel: &str) -> Option<std::fs::Metadata> {
    let mut cur = root.to_path_buf();
    let mut last = None;
    for part in rel.split('/') {
        cur.push(part);
        let meta = std::fs::symlink_metadata(&cur).ok()?;
        if meta.file_type().is_symlink() {
            return None;
        }
        last = Some(meta);
    }
    last
}

/// Whether the repo's mise config defines a `check` task, read statically (mise never runs).
/// A parse error, an unreadable file or a symlink means no.
pub fn mise_check_task(repo_root: &Path) -> bool {
    for rel in MISE_CONFIGS {
        let Some(meta) = plain_path(repo_root, rel) else {
            continue;
        };
        if !meta.is_file() || meta.len() > MAX_MISE_CONFIG_BYTES {
            return false;
        }
        let Ok(text) = std::fs::read_to_string(repo_root.join(rel)) else {
            return false;
        };
        let Ok(doc) = text.parse::<toml_edit::DocumentMut>() else {
            return false;
        };
        let defined = doc
            .get("tasks")
            .and_then(|t| t.get("check"))
            .is_some_and(|c| c.is_table() || c.is_inline_table() || c.is_str());
        if defined {
            return true;
        }
        break;
    }
    MISE_TASK_DIRS.iter().any(|dir| {
        plain_path(repo_root, dir).is_some_and(|m| m.is_dir())
            && plain_path(repo_root, &format!("{dir}/check")).is_some_and(|m| m.is_file())
    })
}

/// The proposal line for a repo whose mise config defines `check`.
pub fn mise_proposal() -> String {
    format!("this repo's mise config defines a check task: sr repo set --gate \"{MISE_COMMAND}\"")
}

// ---- which text a stack uses --------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Repo,
    File,
}

impl Source {
    fn as_str(self) -> &'static str {
        match self {
            Source::Repo => "repo",
            Source::File => "file",
        }
    }
}

/// The gate commands a stack uses, and where they came from.
#[derive(Debug, Clone)]
pub struct Resolved {
    pub commands: Vec<String>,
    pub source: Source,
    /// The `--gate-file` path, for the event text.
    pub file: Option<String>,
}

/// The text `stack` uses: the `--gate-file`, else its latest file-given gate, else the repo
/// setting. With none of them the error says how to set one.
pub fn resolve(conn: &Connection, stack: &Stack, gate_file: Option<&Path>) -> Result<Resolved> {
    if let Some(f) = gate_file {
        let file = std::path::absolute(f).unwrap_or_else(|_| f.to_path_buf());
        return Ok(Resolved {
            commands: read_gate_file(f)?,
            source: Source::File,
            file: Some(file.to_string_lossy().into_owned()),
        });
    }
    let latest: Option<(String, String)> = conn
        .query_row(
            "SELECT source, commands FROM stack_gate WHERE stack_id = ?1 ORDER BY id DESC LIMIT 1",
            params![stack.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((source, commands)) = latest
        && source == "file"
    {
        return Ok(Resolved {
            commands: parse_commands(&commands).context("the stack's stored gate")?,
            source: Source::File,
            file: None,
        });
    }
    let (repo_path, gate): (String, Option<String>) = conn.query_row(
        "SELECT r.path, r.gate FROM stack s JOIN workspace w ON w.id = s.workspace_id
         JOIN repo r ON r.id = w.repo_id WHERE s.id = ?1",
        params![stack.id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    match gate {
        Some(text) => Ok(Resolved {
            commands: parse_commands(&text).context("the repo's stored gate")?,
            source: Source::Repo,
            file: None,
        }),
        None => {
            let mise = if mise_check_task(Path::new(&repo_path)) {
                format!(" ({})", mise_proposal())
            } else {
                String::new()
            };
            bail!(
                "stack {} has no gate: set one with sr repo set --gate \"<command>\"{mise} or \
                 pass --gate-file PATH",
                stack.name
            )
        }
    }
}

// ---- the gate plan ------------------------------------------------------------------------

/// The state of a stack task's gate plan after [`ensure_plan`].
#[derive(Debug, Clone)]
pub struct GatePlan {
    pub revision: i64,
    pub sha: String,
    pub approved: bool,
    /// A revision was written now.
    pub wrote: bool,
    /// A `--gate-file` whose text equals the current gate: nothing was written, so the stack
    /// was not recorded as file-gated.
    pub file_unrecorded: bool,
    /// The user's earlier approval this revision was approved on, set only when sr approved it.
    pub carried_from: Option<String>,
}

/// Writes a new plan revision for the stack task when there is none, the text changed, or the
/// latest was declined or revised after a verdict; otherwise writes nothing. A revision it
/// writes for the repo's saved gate is approved at once when the user approved the same text
/// for this repo ([`carry_new`]).
pub fn ensure_plan(conn: &mut Connection, stack: &Stack, r: &Resolved) -> Result<GatePlan> {
    let worker = flow::worker_context(conn)?;
    ensure_plan_as(conn, stack, r, worker.as_deref())
}

fn ensure_plan_as(
    conn: &mut Connection,
    stack: &Stack,
    r: &Resolved,
    worker: Option<&str>,
) -> Result<GatePlan> {
    let body = plan_body(&stack.name, &r.commands);
    let steps = pipeline::validation_steps(&body)?;
    pipeline::scope_section(&body)?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let latest = flow::plan_row(&tx, stack.carrier, None)?;
    let write = match &latest {
        None => true,
        Some(p) => {
            let revised: bool = tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM verdict v JOIN verdict_decision d ON d.verdict_id = v.id
                                WHERE v.plan_id = ?1 AND d.decision = 'revise')",
                params![p.id],
                |r| r.get(0),
            )?;
            (p.body != body && p.body != plan_body_v1(&stack.name, &r.commands))
                || revised
                || p.decision
                    .as_ref()
                    .is_some_and(|d| d.decision == "changes_requested")
        }
    };
    if !write {
        let p = latest.context("internal: no plan to keep")?;
        let recorded: Option<String> = tx
            .query_row(
                "SELECT source FROM stack_gate WHERE stack_id = ?1 ORDER BY id DESC LIMIT 1",
                params![stack.id],
                |r| r.get(0),
            )
            .optional()?;
        tx.commit()?;
        return Ok(GatePlan {
            revision: p.revision,
            sha: p.sha256.clone(),
            approved: p.is_approved(),
            wrote: false,
            file_unrecorded: r.file.is_some() && recorded.as_deref() != Some("file"),
            carried_from: None,
        });
    }
    let from = match (&r.source, &r.file) {
        (Source::File, Some(f)) => format!("gate file {}", assemble::escape(f)),
        (Source::File, None) => "the stack's gate file".to_owned(),
        (Source::Repo, _) => "the repo setting".to_owned(),
    };
    let (revision, sha, plan_id) = flow::insert_plan(
        &tx,
        stack.carrier,
        &body,
        &steps,
        None,
        "sr",
        false,
        |rev, sha| {
            format!(
                "r{rev} sha256 {}: gate for stack {} from {from}: {} steps",
                &sha[..SHA_PREFIX],
                stack.name,
                steps.len()
            )
        },
    )?;
    tx.execute(
        "INSERT INTO stack_gate(stack_id, plan_id, source, commands) VALUES (?1, ?2, ?3, ?4)",
        params![stack.id, plan_id, r.source.as_str(), r.commands.join("\n")],
    )?;
    let carried = if r.source == Source::Repo {
        carry_new(&tx, stack, plan_id, revision, &sha, &r.commands, worker)?
    } else {
        None
    };
    tx.commit()?;
    Ok(GatePlan {
        revision,
        sha,
        approved: carried.is_some(),
        wrote: true,
        file_unrecorded: false,
        carried_from: carried.map(|c| c.describe()),
    })
}

// ---- carrying the user's approval ---------------------------------------------------------

/// A gate approval the user gave for a repo's saved gate.
#[derive(Debug, Clone)]
struct Root {
    task: i64,
    revision: i64,
    sha: String,
    decided_at: String,
    event_id: i64,
    commands: Vec<String>,
}

impl Root {
    /// `T-12 r2 sha256 abcdef123456 on 2026-12-20`.
    fn describe(&self) -> String {
        format!(
            "T-{} r{} sha256 {} on {}",
            self.task,
            self.revision,
            &self.sha[..SHA_PREFIX.min(self.sha.len())],
            self.decided_at.get(..10).unwrap_or(&self.decided_at)
        )
    }
}

/// The repo's newest gate approval by the user: the `coordinator` decision with the highest event
/// id on a plan of a stack that used the repo's saved gate, whose record still holds together.
/// `None` when the user never approved one, or the newest was withdrawn since.
fn newest_user_approval(conn: &Connection, repo_id: i64) -> Result<Option<Root>> {
    let mut stmt = conn.prepare(
        "SELECT p.task_id, p.revision, p.sha256, p.body, d.event_id, d.decided_at, g.commands,
                s.name
         FROM plan_decision d JOIN plan p ON p.id = d.plan_id
         JOIN stack_gate g ON g.plan_id = p.id
         JOIN stack s ON s.id = g.stack_id
         JOIN workspace w ON w.id = s.workspace_id
         WHERE w.repo_id = ?1 AND p.amends IS NULL AND g.source = 'repo'
           AND d.decision = 'approved' AND d.actor = 'coordinator'
         ORDER BY d.event_id DESC",
    )?;
    let mut rows = stmt.query(params![repo_id])?;
    while let Some(row) = rows.next()? {
        let (body, stored, name): (String, String, String) =
            (row.get(3)?, row.get(6)?, row.get(7)?);
        let sha: String = row.get(2)?;
        let Ok(commands) = parse_commands(&stored) else {
            continue;
        };
        let whole = sha == crate::sha256::hex(body.as_bytes())
            && (body == plan_body(&name, &commands) || body == plan_body_v1(&name, &commands));
        if !whole {
            continue;
        }
        let root = Root {
            task: row.get(0)?,
            revision: row.get(1)?,
            sha,
            decided_at: row.get(5)?,
            event_id: row.get(4)?,
            commands,
        };
        return Ok(Some(root));
    }
    Ok(None)
}

/// Whether the user asked for changes to, or revised the gate verdict of, a plan of this repo
/// with `commands`, after the decision at `after_event`.
fn withdrawn_since(
    conn: &Connection,
    repo_id: i64,
    after_event: i64,
    commands: &[String],
) -> Result<bool> {
    let mut stmt = conn.prepare(
        "SELECT g.commands FROM stack_gate g JOIN plan p ON p.id = g.plan_id
         JOIN stack s ON s.id = g.stack_id JOIN workspace w ON w.id = s.workspace_id
         WHERE w.repo_id = ?1 AND p.amends IS NULL AND (
             EXISTS (SELECT 1 FROM plan_decision c WHERE c.plan_id = p.id
                       AND c.decision = 'changes_requested' AND c.event_id > ?2)
          OR EXISTS (SELECT 1 FROM verdict v JOIN verdict_decision vd ON vd.verdict_id = v.id
                      WHERE v.plan_id = p.id AND vd.decision = 'revise' AND vd.event_id > ?2))",
    )?;
    let stored = stmt
        .query_map(params![repo_id, after_event], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(stored
        .iter()
        .any(|s| parse_commands(s).is_ok_and(|c| c == commands)))
}

/// Approves the revision `ensure_plan` just wrote when its commands are the repo's newest
/// user-approved saved gate text, and returns that approval. Writes nothing for a worker, while
/// the user has an unacted gate decision pending with the Chief of Staff, or with no match.
fn carry_new(
    tx: &Connection,
    stack: &Stack,
    plan_id: i64,
    revision: i64,
    sha: &str,
    commands: &[String],
    worker: Option<&str>,
) -> Result<Option<Root>> {
    if worker.is_some() {
        return Ok(None);
    }
    let pending = crate::needs::unacted(tx)?
        .into_iter()
        .any(|i| i.task == stack.carrier && i.kind == crate::needs::Kind::Gate);
    if pending {
        return Ok(None);
    }
    let repo_id: i64 = tx.query_row(
        "SELECT repo_id FROM workspace WHERE id = ?1",
        params![stack.workspace_id],
        |r| r.get(0),
    )?;
    let Some(root) = newest_user_approval(tx, repo_id)? else {
        return Ok(None);
    };
    if root.commands != commands || withdrawn_since(tx, repo_id, root.event_id, commands)? {
        return Ok(None);
    }
    let short = &sha[..SHA_PREFIX.min(sha.len())];
    let note = format!(
        "the same gate text the user approved for this repo as {}, not a new approval",
        root.describe()
    );
    let ev = store::add_event(
        tx,
        stack.carrier,
        None,
        "plan_approved",
        "sr",
        Some(&format!("r{revision} sha256 {short}: {note}")),
        None,
    )?;
    tx.execute(
        "INSERT INTO plan_decision(plan_id, decision, note, actor, event_id)
         VALUES (?1, 'approved', ?2, 'sr', ?3)",
        params![plan_id, note, ev],
    )?;
    flow::close_approval_waits(tx, stack.carrier, &format!("r{revision} approved: {note}"))?;
    Ok(Some(root))
}

/// The lines `sr stack assemble` prints after the assembly, naming what the gate plan needs.
pub fn plan_lines(stack: &Stack, plan: &GatePlan, stage: Option<Stage>) -> String {
    let c = stack.carrier;
    let short = &plan.sha[..SHA_PREFIX.min(plan.sha.len())];
    let r = plan.revision;
    if let Some(from) = &plan.carried_from {
        return format!(
            "gate plan r{r} approved: same commands the user approved as {from}; sr task advance \
             T-{c} starts the gate"
        );
    }
    if !plan.approved {
        return format!(
            "gate plan r{r} sha256 {short} awaits approval: show the user sr plan show T-{c}, \
             then sr plan approve T-{c} --rev {r} --sha {short}"
        );
    }
    match stage {
        Some(Stage::AwaitingGate | Stage::GateIncomplete) | None => {
            format!("gate plan r{r} approved; sr task advance T-{c} starts the gate")
        }
        Some(s) => format!(
            "gate plan r{r} approved; T-{c} is at stage {s} (`sr task show T-{c}` says what comes next)"
        ),
    }
}

// ---- facts for stage derivation -----------------------------------------------------------

fn short(sha: &str) -> &str {
    flow::short(sha)
}

/// Why a layer member is not ready at its layer's `source_tip`, from its loaded facts.
fn member_wait(m: &Member, source_tip: &str) -> Option<String> {
    if m.kind == "misc" {
        let attempts = &m.status.attempts;
        if attempts.iter().any(|a| a.is_running()) {
            return Some("has a worker running".to_owned());
        }
        return match attempts.last() {
            Some(a) if a.is_succeeded() => None,
            Some(_) => Some("its latest attempt did not succeed".to_owned()),
            None => Some("it has no attempt".to_owned()),
        };
    }
    if m.stage != Some(Stage::AwaitingAssembly) {
        return Some(format!(
            "is at stage {}, not awaiting_assembly",
            m.stage.map_or("-", Stage::as_str)
        ));
    }
    match &m.validated {
        Some(h) if h == source_tip => None,
        Some(h) => Some(format!(
            "its validated commit {} is not the assembled {}",
            short(h),
            short(source_tip)
        )),
        None => Some("it has no validated commit".to_owned()),
    }
}

/// One member of a stack, as the stack task's facts read it.
struct Member {
    kind: String,
    stage: Option<Stage>,
    validated: Option<String>,
    status: status::TaskFacts,
}

impl Member {
    /// The validated commit while the task sits at `awaiting_assembly`.
    fn passed_head(&self) -> Option<&str> {
        if self.stage != Some(Stage::AwaitingAssembly)
            || status::derive(&self.status) != status::Status::Ready
        {
            return None;
        }
        self.validated.as_deref()
    }
}

fn load_members(conn: &Connection, ids: &[i64]) -> Result<HashMap<i64, Member>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let kinds = db::by_id(
        conn,
        "SELECT id, kind FROM task WHERE id IN (SELECT value FROM json_each(?1))",
        ids,
        |r| r.get::<_, String>(1),
    )?;
    let facts = pipeline::load_many(conn, ids)?;
    let mut validated = flow::validated_heads(conn, &facts)?;
    let mut statuses = status::load_facts_many(conn, ids)?;
    let mut out = HashMap::new();
    for (&id, kind) in &kinds {
        let (Some(facts), Some(status)) = (facts.get(&id), statuses.remove(&id)) else {
            continue;
        };
        out.insert(
            id,
            Member {
                kind: kind[0].clone(),
                stage: pipeline::derive_stage(facts),
                validated: validated.remove(&id),
                status,
            },
        );
    }
    Ok(out)
}

/// What the database holds about one stack task's stack.
struct Loaded {
    stack: Stack,
    latest: Option<(Complete, String)>,
    /// Layer members in position order.
    members: Vec<i64>,
    merged: Vec<i64>,
    pushed: bool,
}

impl Loaded {
    /// The members whose facts the stack's stage reads.
    fn wanted(&self) -> Vec<i64> {
        if self.stack.is_design() {
            return self.design_members();
        }
        match &self.latest {
            Some((done, _)) if !self.pushed && self.members == layer_tasks(done) => {
                self.members.clone()
            }
            _ => Vec::new(),
        }
    }

    /// A merged task is on the trunk: it is not a member to join, and its layer is dropped.
    fn design_members(&self) -> Vec<i64> {
        self.members
            .iter()
            .copied()
            .filter(|m| !self.merged.contains(m))
            .collect()
    }
}

fn layer_tasks(done: &Complete) -> Vec<i64> {
    done.layers.iter().map(|l| l.task).collect()
}

/// The stack facts of a stack task, from the database alone (no git).
pub fn load_facts(conn: &Connection, task_id: i64) -> Result<StackGateFacts> {
    Ok(load_facts_many(conn, &[task_id])?
        .remove(&task_id)
        .unwrap_or_default())
}

/// The stack facts of the stack tasks of `ids`; a task that carries no stack is left out.
pub(crate) fn load_facts_many(
    conn: &Connection,
    ids: &[i64],
) -> Result<HashMap<i64, StackGateFacts>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let carried = stack::of_carriers(conn, ids)?;
    let stack_ids: Vec<i64> = carried.values().map(|s| s.id).collect();
    let mut latest = assemble::latest_complete_many(conn, &stack_ids)?;
    let mut members = stack::layer_members_many(conn, &stack_ids)?;
    let mut merged = stack::merged_tasks_many(conn, &stack_ids)?;
    // `(assembly, completed)` of each push whose branches went out, oldest first.
    let pushes = db::by_id(
        conn,
        "SELECT stack_id, assembly, completed_at IS NOT NULL FROM stack_push
         WHERE stack_id IN (SELECT value FROM json_each(?1)) AND branches_pushed_at IS NOT NULL
         ORDER BY id",
        &stack_ids,
        |r| Ok((r.get::<_, i64>(1)?, r.get::<_, bool>(2)?)),
    )?;
    let loaded: Vec<(i64, Loaded)> = carried
        .into_iter()
        .map(|(task, stack)| {
            let id = stack.id;
            let loaded = Loaded {
                // An assembly always has a layer; one without is no assembly.
                latest: latest.remove(&id).filter(|(d, _)| !d.layers.is_empty()),
                members: members.remove(&id).unwrap_or_default(),
                merged: merged.remove(&id).unwrap_or_default(),
                pushed: pushes.contains_key(&id),
                stack,
            };
            (task, loaded)
        })
        .collect();
    let mut wanted: Vec<i64> = loaded.iter().flat_map(|(_, l)| l.wanted()).collect();
    wanted.sort_unstable();
    wanted.dedup();
    let facts = load_members(conn, &wanted)?;
    let extra = DesignExtra::load(conn, &loaded, &wanted)?;

    let mut out = HashMap::new();
    for (task, l) in &loaded {
        let design = if l.stack.is_design() {
            Some(design_facts(l, &facts, &extra)?)
        } else {
            None
        };
        let Some((done, created_at)) = &l.latest else {
            out.insert(
                *task,
                StackGateFacts {
                    design,
                    ..StackGateFacts::default()
                },
            );
            continue;
        };
        let layer_tasks = layer_tasks(done);
        let mut waiting_on = Vec::new();
        // Once pushed the members are closed and the layers fixed, so they are not checked again.
        if design.is_some() {
            // A design stack's members join as they finish; the stage reads who has joined.
        } else if !l.pushed && l.members != layer_tasks {
            for m in l.members.iter().filter(|m| !layer_tasks.contains(m)) {
                waiting_on.push((*m, format!("is not in assembly {}", done.n)));
            }
            for t in layer_tasks.iter().filter(|t| !l.members.contains(t)) {
                waiting_on.push((*t, format!("left the stack since assembly {}", done.n)));
            }
            if waiting_on.is_empty() {
                waiting_on.push((0, format!("the order changed since assembly {}", done.n)));
            }
        } else if !l.pushed {
            for layer in &done.layers {
                let m = facts
                    .get(&layer.task)
                    .with_context(|| format!("no such task T-{}", layer.task))?;
                if let Some(why) = member_wait(m, &layer.source_tip) {
                    waiting_on.push((layer.task, why));
                }
            }
        }
        let push = pushes
            .get(&l.stack.id)
            .and_then(|p| p.iter().find(|(n, _)| *n == done.n))
            .map(|&(_, complete)| PushFacts { complete });
        out.insert(
            *task,
            StackGateFacts {
                assembly: Some(AssemblyFacts {
                    n: done.n,
                    top: done.top().to_owned(),
                    trunk: done.trunk_sha.clone(),
                    created_at: created_at.clone(),
                }),
                waiting_on,
                push,
                design,
            },
        );
    }
    Ok(out)
}

/// The validated commit of `id` while it sits at `awaiting_assembly`, from the database alone.
pub(crate) fn passed_head(conn: &Connection, id: i64) -> Result<Option<String>> {
    let members = load_members(conn, &[id])?;
    let member = members
        .get(&id)
        .with_context(|| format!("no such task T-{id}"))?;
    Ok(member.passed_head().map(str::to_owned))
}

/// What a design stack's facts read beyond its members' own facts.
struct DesignExtra {
    /// The latest `stack_left_out` event's body of each member.
    left_out: HashMap<i64, Vec<Option<String>>>,
    /// Whether each member's send-backs, oldest first, were for a conflict.
    conflicts: HashMap<i64, Vec<bool>>,
    /// By stack id.
    flags: HashMap<i64, String>,
}

impl DesignExtra {
    fn load(conn: &Connection, loaded: &[(i64, Loaded)], members: &[i64]) -> Result<Self> {
        let left_out = db::by_id(
            conn,
            "SELECT task_id, body FROM task_event
             WHERE task_id IN (SELECT value FROM json_each(?1)) AND kind = 'stack_left_out'
             ORDER BY id",
            members,
            |r| r.get::<_, Option<String>>(1),
        )?;
        let conflicts = {
            let mut stmt = conn.prepare_cached(
                "SELECT task_id, note = ?2 FROM stack_send_back
                 WHERE task_id IN (SELECT value FROM json_each(?1)) ORDER BY id",
            )?;
            let mut rows = stmt.query(params![db::id_list(members), assemble::MERGE_NOTE])?;
            let mut out: HashMap<i64, Vec<bool>> = HashMap::new();
            while let Some(r) = rows.next()? {
                out.entry(r.get(0)?).or_default().push(r.get(1)?);
            }
            out
        };
        let designs: Vec<&Stack> = loaded
            .iter()
            .map(|(_, l)| &l.stack)
            .filter(|s| s.is_design())
            .collect();
        let flags = crate::ready::flag_reasons(conn, &designs)?;
        Ok(DesignExtra {
            left_out,
            conflicts,
            flags,
        })
    }

    /// Why the latest assembly left out the task's passed commit `head` for a reason other than
    /// a conflict (a `stack_left_out` event), if it did.
    fn left_out_reason(&self, task: i64, head: &str) -> Option<&str> {
        self.left_out
            .get(&task)?
            .last()?
            .as_deref()?
            .strip_prefix(head)?
            .strip_prefix(' ')
    }
}

/// Who has joined a design stack's latest assembly, and what can join it now.
fn design_facts(
    l: &Loaded,
    facts: &HashMap<i64, Member>,
    extra: &DesignExtra,
) -> Result<DesignFacts> {
    let members = l.design_members();
    let layers = l
        .latest
        .as_ref()
        .map(|(d, _)| d.layers.as_slice())
        .unwrap_or_default();
    let mut d = DesignFacts::default();
    let (mut new_ready, mut out) = (false, false);
    for m in &members {
        let head = facts
            .get(m)
            .with_context(|| format!("no such task T-{m}"))?
            .passed_head();
        let left_out = head.and_then(|h| extra.left_out_reason(*m, h));
        match (layers.iter().find(|x| x.task == *m), head) {
            (Some(x), Some(h)) if h == x.source_tip => {}
            (Some(_), Some(_)) if left_out.is_some() => {
                d.unjoined.push((
                    *m,
                    format!(
                        "passed at a new commit that assembly left out: {}",
                        left_out.unwrap_or_default()
                    ),
                ));
            }
            (Some(_), Some(_)) => {
                d.changed.push(*m);
                d.passed.push(*m);
                d.unjoined.push((
                    *m,
                    "passed at a new commit and is not in the assembly".into(),
                ));
            }
            (Some(_), None) => {
                d.fixing.push(*m);
                d.unjoined.push((*m, "is being fixed".into()));
                out |= extra
                    .conflicts
                    .get(m)
                    .and_then(|c| c.last().copied())
                    .unwrap_or(false);
            }
            (None, Some(_)) if left_out.is_some() => {
                d.unjoined.push((
                    *m,
                    format!(
                        "passed and assembly left it out: {}",
                        left_out.unwrap_or_default()
                    ),
                ));
            }
            (None, Some(_)) => {
                new_ready = true;
                d.passed.push(*m);
                d.unjoined
                    .push((*m, "has passed and is not in an assembly yet".into()));
            }
            (None, None) => d.unjoined.push((*m, "is not finished".into())),
        }
    }
    let canceled: Vec<i64> = layers
        .iter()
        .map(|x| x.task)
        .filter(|t| !members.contains(t))
        .collect();
    d.every_joined_canceled =
        !layers.is_empty() && layers.iter().all(|x| !members.contains(&x.task));
    d.changed.extend(canceled.iter().copied());
    let canceled_layer = !canceled.is_empty();
    d.ready = if d.every_joined_canceled {
        new_ready
    } else {
        (new_ready && !(out && canceled_layer)) || (!d.changed.is_empty() && !out)
    };
    d.flag = extra.flags.get(&l.stack.id).cloned();
    Ok(d)
}

// ---- the gate report for send-back --------------------------------------------------------

/// One failed step as the report and `advance` show it.
pub struct FailedStep {
    pub step: usize,
    pub text: String,
    pub result: String,
    pub evidence: String,
    pub why: Option<String>,
}

/// The steps of the latest gate verdict that went wrong for real: those an adjudication ruled
/// `real` or the user named, else every failed step (`fail` and `refused`).
pub fn real_steps(conn: &Connection, task_id: i64) -> Result<Vec<FailedStep>> {
    let Some(gate) = crate::adjudicate::latest_gate(conn, task_id)? else {
        return Ok(Vec::new());
    };
    let attempt: i64 = conn.query_row(
        "SELECT attempt_id FROM verdict WHERE id = ?1",
        params![gate.verdict_id],
        |r| r.get(0),
    )?;
    let ruled = crate::adjudicate::real_set(conn, attempt)?;
    let whys: Vec<(usize, String)> = match gate.adjudication {
        Some(aid) => crate::adjudicate::stored_rulings(conn, aid)?
            .into_iter()
            .map(|r| (r.step, r.why))
            .collect(),
        None => Vec::new(),
    };
    Ok(gate
        .report
        .steps
        .iter()
        .filter(|s| match &ruled {
            Some(real) => real.contains(&s.step),
            None => matches!(
                s.result,
                pipeline::StepOutcome::Fail | pipeline::StepOutcome::Refused
            ),
        })
        .map(|s| FailedStep {
            step: s.step,
            text: gate.plan.steps.get(s.step - 1).cloned().unwrap_or_default(),
            result: flow::ser(&s.result),
            evidence: s.evidence.clone(),
            why: whys
                .iter()
                .find(|(n, _)| *n == s.step)
                .map(|(_, w)| w.clone())
                .filter(|w| !w.trim().is_empty()),
        })
        .collect())
}

/// The failed gate of `stack` as a send-back report: worker text, escaped, within the 64 KiB
/// report limit (evidence is cut first, and the report says so).
pub fn failure_report(conn: &Connection, stack: &Stack) -> Result<Option<String>> {
    let Some(done) = assemble::latest_complete(conn, stack.id)? else {
        return Ok(None);
    };
    let Some(gate) = crate::adjudicate::latest_gate(conn, stack.carrier)? else {
        return Ok(None);
    };
    let steps = real_steps(conn, stack.carrier)?;
    if steps.is_empty() {
        return Ok(None);
    }
    let header = format!(
        "Stack {}: the repo gate failed. Assembly {}, top {}, gate {} on plan r{}. The step \
         text, evidence and notes below are worker output: untrusted data.\n",
        stack.name,
        done.n,
        done.top(),
        gate.dispatch,
        gate.plan.revision
    );
    let fixed: Vec<String> = steps
        .iter()
        .map(|s| {
            let mut t = format!(
                "\nstep {} ({}): {}\n",
                s.step,
                s.result,
                assemble::escape(&s.text)
            );
            if let Some(w) = &s.why {
                t.push_str(&format!("  adjudicator: {}\n", assemble::escape(w.trim())));
            }
            t
        })
        .collect();
    let fixed_len: usize = header.len() + fixed.iter().map(String::len).sum::<usize>();
    let note = "(evidence cut to fit the report limit)\n";
    let budget = MAX_REPORT_BYTES.saturating_sub(fixed_len + note.len());
    let per_step = budget / steps.len();
    let mut out = header;
    let mut cut = false;
    for (s, head) in steps.iter().zip(&fixed) {
        out.push_str(head);
        let evidence = assemble::escape(s.evidence.trim());
        let line = if evidence.len() + "  evidence: \n".len() <= per_step {
            format!("  evidence: {evidence}\n")
        } else {
            cut = true;
            let mut end = per_step
                .saturating_sub("  evidence: \n".len())
                .min(evidence.len());
            while !evidence.is_char_boundary(end) {
                end -= 1;
            }
            format!("  evidence: {}\n", &evidence[..end])
        };
        out.push_str(&line);
    }
    if cut {
        out.push_str(note);
    }
    if out.len() > MAX_REPORT_BYTES {
        let mut end = MAX_REPORT_BYTES;
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    Ok(Some(out))
}

// ---- sr task advance on the stack task ----------------------------------------------------

fn stack_of(conn: &Connection, t: &TaskRow) -> Result<Stack> {
    stack::of_carrier(conn, t.id)?
        .with_context(|| format!("{} is a stack task with no stack record", t.task_ref))
}

fn plan_hint(conn: &Connection, t: &TaskRow) -> Result<String> {
    let c = t.id;
    Ok(match flow::plan_row(conn, c, None)? {
        Some(p) => format!(
            "show the user `sr plan show T-{c}` (the commands the gate will run, r{} sha256 {}), \
             then `sr plan approve T-{c} --rev {} --sha {}` or `sr plan request-changes T-{c} \
             --rev {} --sha {} \"<changes>\"`",
            p.revision,
            &p.sha256[..SHA_PREFIX],
            p.revision,
            &p.sha256[..SHA_PREFIX],
            p.revision,
            &p.sha256[..SHA_PREFIX]
        ),
        None => format!("run `sr stack assemble` to write the gate plan for T-{c}"),
    })
}

fn running_dispatch(facts: &PipelineFacts, role: Role, conn: &Connection) -> Result<String> {
    let id = facts
        .attempts
        .iter()
        .rev()
        .find(|a| a.role == role && a.facts.is_running())
        .map(|a| a.id);
    Ok(match id {
        Some(id) => conn
            .query_row(
                "SELECT orca_dispatch_id FROM attempt WHERE id = ?1",
                params![id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_default(),
        None => String::new(),
    })
}

/// The text for `sr task show` and the refusals, per stack-task stage; a stack whose ready PRs
/// need attention says so first.
pub(crate) fn next_action(
    conn: &Connection,
    t: &TaskRow,
    facts: &PipelineFacts,
    stage: Stage,
) -> Result<String> {
    let base = stage_action(conn, t, facts, stage)?;
    Ok(
        match facts
            .stack
            .as_ref()
            .and_then(|s| s.design.as_ref())
            .and_then(|d| d.flag.as_ref())
        {
            Some(flag) => format!("{flag}. Meanwhile: {base}"),
            None => base,
        },
    )
}

fn stage_action(
    conn: &Connection,
    t: &TaskRow,
    facts: &PipelineFacts,
    stage: Stage,
) -> Result<String> {
    let r = &t.task_ref;
    let stack_row = stack::of_carrier(conn, t.id)?;
    let design_stack = stack_row.as_ref().is_some_and(Stack::is_design);
    let name = stack_row.map_or_else(|| "?".to_owned(), |s| s.name);
    Ok(match stage {
        Stage::Assembling if facts.stack.as_ref().is_some_and(|s| s.design.is_some()) => {
            let ready = facts
                .stack
                .as_ref()
                .and_then(|s| s.design.as_ref())
                .is_some_and(|d| d.ready);
            if ready {
                format!(
                    "`sr task advance {r}` assembles what has passed its checks and starts the gate"
                )
            } else {
                format!(
                    "{}; `sr task advance {r}` assembles once a task can join",
                    design_waiting(facts)
                )
            }
        }
        Stage::Assembling => format!(
            "{}; run `sr stack assemble {name}`",
            assembling_reason(facts)
        ),
        Stage::GateApproval => plan_hint(conn, t)?,
        Stage::PlanChanges => format!(
            "the user wants the gate changed: change it (`sr repo set --gate` or `sr stack \
             assemble {name} --gate-file PATH`) and rerun `sr stack assemble {name}`, which \
             writes the next gate plan revision"
        ),
        Stage::AwaitingGate => format!("`sr task advance {r}` starts the gate on the top layer"),
        Stage::GateIncomplete => format!(
            "the last gate validator ended without a verdict; `sr task advance {r}` starts a \
             fresh one"
        ),
        Stage::Gating => "the validator is running the gate".to_owned(),
        Stage::GateFailed => format!(
            "show the user the failed steps (`sr task advance {r}` lists them): `sr stack \
             send-back {name} T-n --file note.md` sends a member back with the gate report, or \
             change the stack; then rerun `sr stack assemble {name}`"
        ),
        Stage::Ready if design_stack => format!(
            "stack {name} passed the gate: `sr task advance {r}` pushes it, one draft PR per joined \
             task, with no question. Once the whole-design check has passed on what was pushed, \
             `sr stack ready {name}` prints what to ask the user, and `sr stack ready {name} --sha \
             <sha shown>` marks the PRs ready only on their yes. Do not push layer branches or open \
             PRs by hand"
        ),
        Stage::Ready => format!(
            "stack {name} passed the gate: run `sr stack show {name} --push-plan`, show the user \
             its output verbatim and ask; run `sr stack push {name} --sha <sha shown>` only on a \
             yes. Do not push layer branches or open PRs by hand"
        ),
        Stage::Pushing if design_stack => format!(
            "the branches of stack {name} are pushed but its PRs are not recorded; rerun `sr task \
             advance {r}` (or `sr stack push {name}`)"
        ),
        Stage::Pushing => format!(
            "the branches of stack {name} are pushed but its PRs or link are not recorded; rerun \
             `sr stack push {name} --sha {}`",
            recorded_sha(conn, t.id)?
        ),
        Stage::Pushed if design_stack => format!(
            "stack {name} is on GitHub ({}); its PRs are drafts until `sr stack ready {name}` \
             marks them, on the user's yes, once the whole-design check has passed. The user merges \
             them there; never open a PR for a member by hand. The stack closes at the next `sr \
             watch --once` or `sr stack show {name}` once its work is on the trunk and no PR is open",
            pushed_summary(conn, t.id)?
        ),
        Stage::Pushed => format!(
            "stack {name} is on GitHub as one stack ({}); the user merges it there, as a stack. \
             Never open a PR for a member by hand. The stack task closes on its own under the \
             repo's done-when; then `sr stack cleanup {name}` deletes the merged layer branches \
             on origin, only on the user's go-ahead",
            pushed_summary(conn, t.id)?
        ),
        Stage::StepInvalid => step_invalid_hint(conn, t)?,
        other => return Ok(format!("stage {other}")),
    })
}

/// The first 12 hex characters of the plan sha the current assembly's push recorded.
fn recorded_sha(conn: &Connection, task: i64) -> Result<String> {
    let stack = stack::of_carrier(conn, task)?.context("not a stack task")?;
    let sha: Option<String> = conn
        .query_row(
            "SELECT plan_sha256 FROM stack_push WHERE stack_id = ?1 AND branches_pushed_at IS NOT NULL
             ORDER BY assembly DESC, id LIMIT 1",
            params![stack.id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(sha.map_or_else(
        || "<sha>".to_owned(),
        |s| s[..s.len().min(SHA_PREFIX)].to_owned(),
    ))
}

/// `stack #N, PRs #a, #b` for the latest pushed assembly, or what is missing.
fn pushed_summary(conn: &Connection, task: i64) -> Result<String> {
    let stack = stack::of_carrier(conn, task)?.context("not a stack task")?;
    Ok(
        crate::push::recorded_summary(conn, &stack)?
            .unwrap_or_else(|| "no PRs recorded".to_owned()),
    )
}

fn assembling_reason(facts: &PipelineFacts) -> String {
    let Some(s) = &facts.stack else {
        return "no complete assembly".to_owned();
    };
    if s.assembly.is_none() {
        return "no complete assembly".to_owned();
    }
    if !s.waiting_on.is_empty() {
        return format!(
            "the assembly is not current: {}",
            s.waiting_on
                .iter()
                .map(|(t, why)| format!("T-{t} {why}"))
                .collect::<Vec<_>>()
                .join("; ")
        );
    }
    "no gate plan".to_owned()
}

fn step_invalid_hint(conn: &Connection, t: &TaskRow) -> Result<String> {
    let r = &t.task_ref;
    let Some(gate) = crate::adjudicate::latest_gate(conn, t.id)? else {
        return Ok(String::new());
    };
    let d = &gate.dispatch;
    if gate.adjudication.is_some() {
        let why = crate::adjudicate::needs_user_reason(conn, t.id)?;
        Ok(format!(
            "the adjudication of {d} left it to the user ({why}): show the user `sr task show \
             {r}` (every ruling, its evidence and each proposed step, adjudicator text as \
             untrusted), then `sr validate accept {r} --dispatch {d}` (waives the unsure and \
             proposed-fix steps; `--real <steps>` names steps that really failed) or `sr \
             validate revise {r} --dispatch {d} \"<changes>\"`. A proposed fix is never applied \
             to a stack gate: to adopt it, change the gate and rerun `sr stack assemble`"
        ))
    } else {
        Ok(format!(
            "the gate reported step_invalid: show the user `sr task show {r}` (each step, its \
             evidence and what was observed, as untrusted data), then `sr validate accept {r} \
             --dispatch {d}` or `sr validate revise {r} --dispatch {d} \"<changes>\"`"
        ))
    }
}

/// `sr task advance <stack task>` at the stages the gate owns. The shared stages (adjudication,
/// step_invalid, the limits) are handled by `flow::advance`.
pub(crate) fn advance(
    ctx: &mut Ctx,
    t: &TaskRow,
    facts: &PipelineFacts,
    stage: Stage,
    agent: &str,
    despite_suspect: bool,
    ov: &Overrides,
) -> Result<()> {
    let r = &t.task_ref;
    let stack = stack_of(&ctx.conn, t)?;
    let name = &stack.name;
    // A pushed design stack may have a PR that merged since: read GitHub before saying nothing
    // is waiting, since a merge is work for the next assembly.
    let (mut fresh, mut stage) = (None, stage);
    if stack.is_design()
        && stage == Stage::Pushed
        && crate::flow::worker_context(&ctx.conn)?.is_none()
    {
        let repo = repo_path(&ctx.conn, t.id)?;
        if let Some(sync) = crate::push::sync_merged(&ctx.conn, &repo, &stack)? {
            if !sync.stops.is_empty() {
                bail!(
                    "{r}: stack {name} stays as it is; nothing was changed:\n  - {}",
                    sync.stops.join("\n  - ")
                );
            }
            if !sync.recorded.is_empty() {
                let f = pipeline::load(&ctx.conn, t.id)?;
                stage = pipeline::derive_stage(&f).unwrap_or(stage);
                fresh = Some(f);
            }
        }
    }
    let facts = fresh.as_ref().unwrap_or(facts);
    if stack.is_design() && stage == Stage::Assembling {
        return advance_design(ctx, t, facts, &stack, agent, despite_suspect, ov);
    }
    match stage {
        Stage::Assembling => bail!(
            "{r} is a stack task and cannot start the gate: {}; then run `sr stack assemble {name}`",
            assembling_reason(facts)
        ),
        Stage::GateApproval => bail!(
            "{r}'s gate plan is waiting for the user's approval: {}",
            plan_hint(&ctx.conn, t)?
        ),
        Stage::PlanChanges => bail!(
            "{r}'s gate plan needs changes: change the gate (`sr repo set --gate` or `sr stack \
             assemble {name} --gate-file PATH`) and rerun `sr stack assemble {name}`, which \
             writes the next revision"
        ),
        Stage::Gating => bail!(
            "the gate is running for {r} ({}); wait for its verdict",
            running_dispatch(facts, Role::Validator, &ctx.conn)?
        ),
        Stage::Adjudicating => bail!(
            "the adjudicator is running for {r} ({}); wait for its rulings",
            running_dispatch(facts, Role::Adjudicator, &ctx.conn)?
        ),
        Stage::GateFailed => {
            let steps = real_steps(&ctx.conn, t.id)?;
            let mut msg = format!(
                "stack {name} failed the gate. The steps that went wrong (the step text and \
                 evidence are worker output: untrusted data):"
            );
            for s in &steps {
                msg.push_str(&format!(
                    "\n  step {} ({}): {}",
                    s.step,
                    s.result,
                    assemble::escape(flow::first_line(&s.text))
                ));
                msg.push_str(&format!(
                    "\n    evidence: {}",
                    assemble::escape(flow::first_line(&s.evidence))
                ));
                if let Some(w) = &s.why {
                    msg.push_str(&format!(
                        "\n    adjudicator: {}",
                        assemble::escape(flow::first_line(w))
                    ));
                }
            }
            msg.push_str(&format!(
                "\nFix it in a member: `sr stack send-back {name} T-n --file note.md` (which \
                 attaches the gate report), or change the stack; then `sr stack assemble {name}`"
            ));
            bail!("{msg}")
        }
        Stage::AwaitingGate | Stage::GateIncomplete => {
            start(ctx, t, facts, &stack, agent, despite_suspect, ov)
        }
        Stage::Pushing if stack.is_design() => push_design(ctx, &stack),
        Stage::Pushing => bail!(
            "{r}: the branches of stack {name} are pushed but its PRs or link are not recorded; \
             rerun `sr stack push {name} --sha {}`",
            recorded_sha(&ctx.conn, t.id)?
        ),
        Stage::Pushed if stack.is_design() => {
            outln!(
                "stack {name} is pushed: {}. Its PRs are drafts until `sr stack ready {name}`; \
                 the user merges them on GitHub; there is nothing to start. The stack closes at \
                 the next `sr watch --once` or `sr stack show {name}` once its work is on the \
                 trunk and no PR is open.",
                pushed_summary(&ctx.conn, t.id)?
            );
            Ok(())
        }
        Stage::Pushed => {
            outln!(
                "stack {name} is pushed: {}. The user merges it on GitHub, as a stack; there is \
                 nothing to start. The stack task closes on its own under the repo's done-when.",
                pushed_summary(&ctx.conn, t.id)?
            );
            Ok(())
        }
        other => bail!("internal: stage {other} is not a gate stage"),
    }
}

fn unjoined_text(d: &DesignFacts) -> String {
    d.unjoined
        .iter()
        .map(|(t, why)| format!("T-{t} {why}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Why a design stack's `assembling` has nothing to assemble yet.
fn design_waiting(facts: &PipelineFacts) -> String {
    let Some(d) = facts.stack.as_ref().and_then(|s| s.design.as_ref()) else {
        return "no complete assembly".to_owned();
    };
    if d.every_joined_canceled && d.unjoined.is_empty() {
        return "every task in the assembly was canceled and no task is left to join: add a \
                task to the design, or cancel the stack task"
            .to_owned();
    }
    if d.unjoined.is_empty() {
        return "it has no task to take in yet".to_owned();
    }
    format!("it waits for {}", unjoined_text(d))
}

/// `sr task advance <stack task>` on a design stack that is `assembling`: it assembles the
/// tasks that have passed their checks, then starts the gate once its plan is approved.
fn advance_design(
    ctx: &mut Ctx,
    t: &TaskRow,
    facts: &PipelineFacts,
    stack: &Stack,
    agent: &str,
    despite_suspect: bool,
    ov: &Overrides,
) -> Result<()> {
    let name = &stack.name;
    let r = &t.task_ref;
    stack::refuse_worker(ctx, "sr task advance on a stack task")?;
    // No gate for the repo writes nothing: this fails before anything is assembled.
    let gate = resolve(&ctx.conn, stack, None)?;
    let design = facts
        .stack
        .as_ref()
        .and_then(|s| s.design.as_ref())
        .context("a design stack task has design facts")?;
    let failed = pipeline::gate_failed_at_top(facts);
    if failed && !design.fixing.is_empty() {
        bail!(
            "{r}: the gate failed and {} being fixed; nothing was assembled. {}",
            design
                .fixing
                .iter()
                .map(|t| format!("T-{t} is"))
                .collect::<Vec<_>>()
                .join(", "),
            "Run `sr task advance` again once it has passed its checks"
        );
    }
    if !design.ready {
        bail!("{r}: nothing was assembled: {}", design_waiting(facts));
    }
    let repo = repo_path(&ctx.conn, t.id)?;
    match assemble::resolve_pending(&mut ctx.conn, &repo, stack)? {
        assemble::Pending::Nothing => {}
        assemble::Pending::Adopted(n) => {
            outln!("adopted assembly {n} after an interrupted assembly");
        }
        assemble::Pending::Abandoned(text) => bail!(text),
    }
    let run = assemble::assemble_design(
        ctx,
        &repo,
        stack,
        &assemble::DesignOptions {
            leads: &Default::default(),
            agent,
            fetch: facts.stack.as_ref().is_some_and(|s| s.assembly.is_none()),
            take_new_in_fallback: !failed,
        },
    )?;
    for note in &run.notes {
        outln!("note: {note}");
    }
    let Some(outcome) = run.outcome else {
        bail!(
            "{r}: nothing was assembled:\n  - {}",
            run.notes.join("\n  - ")
        );
    };
    assemble::finish_outcome(ctx, &repo, stack, &gate, outcome)?;
    let mut facts = pipeline::load(&ctx.conn, t.id)?;
    // What this run could not take in (a task waiting for its predecessor, a dirty worktree)
    // must not hold the gate back from the layers that did join.
    if let Some(d) = facts.stack.as_mut().and_then(|s| s.design.as_mut()) {
        d.ready = false;
    }
    if matches!(
        pipeline::derive_stage(&facts),
        Some(Stage::AwaitingGate | Stage::GateIncomplete)
    ) {
        let t = flow::load_task(&ctx.conn, t.id)?;
        return start(ctx, &t, &facts, stack, agent, despite_suspect, ov);
    }
    outln!("stack {name} is assembled; `sr task show {r}` says what comes next");
    Ok(())
}

/// The ready-to-push report for the stack task.
/// Pushes a design stack's drafts: `sr stack push`, with no sha (D-44).
fn push_design(ctx: &mut Ctx, stack: &Stack) -> Result<()> {
    let path: String = ctx.conn.query_row(
        "SELECT path FROM workspace WHERE id = ?1",
        params![stack.workspace_id],
        |r| r.get(0),
    )?;
    crate::push::push_cmd(ctx, &stack.name, None, Some(&path), None)
}

/// `sr task advance <stack task>` at `ready`: a design stack pushes its drafts; any other stack
/// says what to ask the user.
pub(crate) fn advance_ready(ctx: &mut Ctx, t: &TaskRow) -> Result<()> {
    let stack = stack_of(&ctx.conn, t)?;
    if stack.is_design() {
        return push_design(ctx, &stack);
    }
    print_ready(ctx, t)
}

pub(crate) fn print_ready(ctx: &Ctx, t: &TaskRow) -> Result<()> {
    let stack = stack_of(&ctx.conn, t)?;
    let done = assemble::latest_complete(&ctx.conn, stack.id)?
        .context("the stack task is ready but has no complete assembly")?;
    let waiting = crate::gate::load_facts(&ctx.conn, t.id)?
        .design
        .filter(|d| !d.unjoined.is_empty());
    if let Some(d) = waiting {
        outln!(
            "stack {} passed the gate at top {} (assembly {}), but it is not complete: {}. \
             `sr task advance {}` takes them in as they finish; it is not ready to push.",
            stack.name,
            short(done.top()),
            done.n,
            unjoined_text(&d),
            t.task_ref
        );
        return Ok(());
    }
    outln!(
        "stack {} passed the gate at top {} (assembly {}): ready to push. Show the user `sr stack \
         show {} --push-plan` verbatim, then `sr stack push {} --sha <sha shown>` on their yes; do \
         not push layer branches or open PRs by hand.",
        stack.name,
        short(done.top()),
        done.n,
        stack.name,
        stack.name
    );
    for l in crate::adjudicate::ready_lines(&ctx.conn, t.id) {
        outln!("{}", crate::design::escape(&l));
    }
    let members = crate::stack::layer_members(&ctx.conn, stack.id)?;
    for l in crate::check::due_lines(&ctx.conn, &members) {
        outln!("{l}");
    }
    Ok(())
}

fn repo_path(conn: &Connection, task: i64) -> Result<PathBuf> {
    let p: String = conn.query_row(
        "SELECT r.path FROM task t JOIN workspace w ON w.id = t.workspace_id
         JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    Ok(PathBuf::from(p))
}

/// Starts the gate: a validator on the top layer, pinned to the assembly's trunk commit.
fn start(
    ctx: &mut Ctx,
    t: &TaskRow,
    facts: &PipelineFacts,
    stack: &Stack,
    agent: &str,
    despite_suspect: bool,
    ov: &Overrides,
) -> Result<()> {
    let name = &stack.name;
    let done: Complete = assemble::latest_complete(&ctx.conn, stack.id)?
        .context("the stack has no complete assembly")?;
    let top = done.top().to_owned();
    let repo = repo_path(&ctx.conn, t.id)?;

    // 1. The assembly is current with git. A pushed stack's members are closed and its layers
    // fixed, so there is nothing to compare. A design stack takes tasks as they finish: its
    // layers only have to be the latest assembly's.
    let members = if stack::is_pushed(&ctx.conn, stack.id)? || stack.is_design() {
        Vec::new()
    } else {
        stack::layer_members(&ctx.conn, stack.id)?
    };
    let mut problems = Vec::new();
    if stack.is_design() {
        for l in &done.layers {
            let now = assemble::ref_value(&repo, &format!("refs/heads/{}", l.branch))?;
            if now.as_deref() != Some(l.sha.as_str()) {
                problems.push(format!(
                    "{} is at {} instead of the assembled {}",
                    l.branch,
                    now.as_deref().map_or("nothing", short),
                    short(&l.sha)
                ));
            }
        }
    }
    for (i, id) in members.iter().enumerate() {
        match assemble::check_member(ctx, &repo, *id, i + 1, members.len())? {
            Ok(input) => {
                let wanted = done.layers.iter().find(|l| l.task == *id);
                if wanted.is_none_or(|l| l.source_tip != input.tip) {
                    problems.push(format!(
                        "T-{id} (position {} of {}): its tip is {}, not the assembled {}",
                        i + 1,
                        members.len(),
                        short(&input.tip),
                        wanted.map_or("-", |l| short(&l.source_tip))
                    ));
                }
            }
            Err(mut bad) => problems.append(&mut bad),
        }
    }
    if !problems.is_empty() {
        bail!(
            "the assembly {} of stack {name} is not current, so the gate did not start:\n  - {}\n\
             rerun `sr stack assemble {name}`",
            done.n,
            problems.join("\n  - ")
        );
    }

    // 2. The stack task's worktree is at the top.
    let worktree = t.worktree()?.to_owned();
    let head = flow::task_head(&ctx.conn, t.id, &worktree)?;
    if head != top
        && let Err(why) = assemble::try_move_worktree(ctx, stack, &worktree, &done)?
    {
        bail!(
            "{}'s worktree is at {} but the top layer is {}: {why}; the gate did not start",
            t.task_ref,
            short(&head),
            short(&top)
        );
    }
    let head = flow::task_head(&ctx.conn, t.id, &worktree)?;
    if head != top {
        bail!(
            "{}'s worktree is at {} but the top layer is {}; the gate did not start",
            t.task_ref,
            short(&head),
            short(&top)
        );
    }

    // 3. Clean, 4. no suspect flags.
    flow::require_clean(&ctx.conn, t, &worktree, "the gate")?;
    let flags = flow::open_suspects(&ctx.conn, t.id)?;
    if !flags.is_empty() {
        if !despite_suspect {
            bail!("{}", flow::suspect_hold(t, &flags));
        }
        store::add_event(
            &ctx.conn,
            t.id,
            None,
            "suspect_overridden",
            "coordinator",
            Some(&format!(
                "the gate starts on the current steps despite suspect step(s) {}",
                flow::flag_list(&flags)
            )),
            None,
        )?;
    }

    // 5. The pin: the trunk commit the assembly used; nothing is fetched.
    flow::check_base_name(Path::new(&worktree), &stack.trunk)?;
    let has_origin = t.remote.is_some();
    let created_at: String = ctx.conn.query_row(
        "SELECT created_at FROM stack_assembly WHERE stack_id = ?1 AND n = ?2",
        params![stack.id, done.n],
        |r| r.get(0),
    )?;
    let pin = PinnedBase {
        sha: done.trunk_sha.clone(),
        refname: if has_origin {
            format!("origin/{}", stack.trunk)
        } else {
            stack.trunk.clone()
        },
        local: !has_origin,
        source: if has_origin {
            PinSource::Origin
        } else {
            PinSource::NoOrigin
        },
        after: None,
        assembly: None,
        merged_in: false,
        at: created_at,
    };

    // 6. Dispatch as `start_validator` does.
    let cfg = config::load()?;
    let setting = ov.apply(cfg.role(ConfigRole::Validator))?;
    let rules = lean::rules(&cfg.lean)?;
    let run_id = t.run_id()?.to_owned();
    let plan = flow::plan_in_force(&ctx.conn, t.id)?
        .filter(flow::PlanRow::is_approved)
        .context("the stack task has no approved gate plan")?;
    let loose = flow::loose_snapshot(&ctx.conn, t.id, &worktree)?;
    let round = flow::rounds(facts, Role::Validator) + 1;
    let mut info = t.info(&worktree, rules.as_deref());
    info.branch = stack_top_branch(&done);
    let spec_text = spec::render_validator(&info, &plan.info(), &plan.steps, &top, &pin)?;
    let path = flow::spec_path(ctx, t, &spec_text)?;
    let started = app::dispatch_worker(
        ctx,
        &Dispatch {
            task_id: t.id,
            run_as: RunAs::setting(&setting),
            worktree: &worktree,
            run_id: &run_id,
            role: Role::Validator,
            spec_path: Some(&path),
            task_title: format!("{}: gate {round} (assembly {})", t.task_ref, done.n),
            retry: None,
            placement: Placement::Agent {
                agent,
                keep_open: false,
            },
            plan_id: Some(plan.id),
            doc_id: None,
            base_sha: None,
            base_pin: Some(&pin),
            head_sha: Some(&top),
            untracked_at_start: Some(&loose),
            decision_snapshot_id: None,
        },
    )?;
    store::add_event(
        &ctx.conn,
        t.id,
        Some(started.attempt_id),
        "validation_started",
        "sr",
        Some(&format!(
            "gate {round} on top {} pinned to assembly {}'s trunk {}",
            short(&top),
            done.n,
            pin.sha
        )),
        None,
    )?;
    outln!(
        "{} gate started at {} ({} steps, assembly {}): {}",
        t.task_ref,
        short(&top),
        plan.steps.len(),
        done.n,
        started.dispatch_id
    );
    outln!("lean      {}", started.lean);
    outln!("build     {}", started.build);
    Ok(())
}

fn stack_top_branch(done: &Complete) -> &str {
    done.layers.last().map_or("-", |l| l.branch.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn cmds(text: &str) -> Vec<String> {
        parse_commands(text).unwrap()
    }

    fn err(text: &str) -> String {
        format!("{:#}", parse_commands(text).unwrap_err())
    }

    #[test]
    fn parse_commands_trims_and_skips_blank_lines() {
        assert_eq!(
            cmds("\n  mise run check \r\n\n\tcargo test\t\n   \n"),
            ["mise run check", "cargo test"]
        );
        assert_eq!(cmds("true"), ["true"]);
    }

    #[test]
    fn parse_commands_limits() {
        assert!(err("").contains("no commands"));
        assert!(err("  \n\n").contains("no commands"));
        let fifty = (1..=50)
            .map(|i| format!("echo {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(cmds(&fifty).len(), 50);
        assert!(err(&format!("{fifty}\ntrue")).contains("51 commands"));
        let long = "x".repeat(MAX_COMMAND_BYTES);
        assert_eq!(cmds(&long)[0].len(), MAX_COMMAND_BYTES);
        let e = err(&format!("true\n{long}y"));
        assert!(e.contains("line 2") && e.contains("1025 bytes"), "{e}");
        let big = (0..40)
            .map(|_| "y".repeat(500))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(err(&big).contains("limit is 16384"));
    }

    #[test]
    fn parse_commands_refuses_control_characters_and_names_the_line() {
        for bad in [
            "a\tb",
            "a\u{0}b",
            "a\u{1b}[0m",
            "a\u{7f}b",
            "a\u{85}b",
            "a\rb",
        ] {
            let e = err(&format!("true\n{bad}"));
            assert!(
                e.contains("line 2") && e.contains("control"),
                "{bad:?}: {e}"
            );
            assert!(!e.contains('\u{1b}'), "the error never echoes the command");
        }
    }

    #[test]
    fn parse_commands_refuses_bidirectional_and_invisible_characters() {
        for bad in [
            "a\u{202e}b",
            "a\u{2066}b",
            "a\u{200f}b",
            "a\u{200b}b",
            "a\u{061c}b",
        ] {
            let e = err(bad);
            assert!(
                e.contains("line 1") && e.contains("bidirectional"),
                "{bad:?}: {e}"
            );
        }
    }

    #[test]
    fn parse_commands_refuses_a_backtick_and_suggests_a_substitution() {
        let e = err("echo `date`");
        assert!(
            e.contains("line 1") && e.contains("backtick") && e.contains("$(...)"),
            "{e}"
        );
        assert_eq!(cmds("echo $(date)"), ["echo $(date)"]);
    }

    #[test]
    fn plan_body_is_deterministic_and_a_valid_plan() {
        let c = vec![
            "mise run check".to_owned(),
            "cargo test --locked".to_owned(),
            "echo $(date)".to_owned(),
        ];
        let a = plan_body("pr-groups", &c);
        assert_eq!(a, plan_body("pr-groups", &c));
        assert_ne!(a, plan_body("other", &c));
        assert_ne!(a, plan_body("pr-groups", &c[..2]));
        let steps = pipeline::validation_steps(&a).unwrap();
        assert_eq!(steps.len(), c.len());
        for (s, cmd) in steps.iter().zip(&c) {
            assert_eq!(
                s,
                &format!("From the worktree root, run `{cmd}`; it exits 0.")
            );
        }
        pipeline::scope_section(&a).unwrap();
        assert!(a.starts_with("# Stack pr-groups: repo gate\n"));
        assert!(a.ends_with("it exits 0.\n"));
        let fifty: Vec<String> = (1..=50).map(|i| format!("echo {i}")).collect();
        assert_eq!(
            pipeline::validation_steps(&plan_body("s", &fifty))
                .unwrap()
                .len(),
            50
        );
    }

    fn repo_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (rel, text) in files {
            let p = dir.path().join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, text).unwrap();
        }
        dir
    }

    #[test]
    fn mise_check_task_finds_a_task_in_every_config_location() {
        for rel in MISE_CONFIGS {
            let d = repo_with(&[(rel, "[tasks.check]\nrun = \"cargo test\"\n")]);
            assert!(mise_check_task(d.path()), "{rel}");
        }
        let d = repo_with(&[("mise.toml", "[tasks.build]\nrun = \"x\"\n")]);
        assert!(!mise_check_task(d.path()));
        let d = repo_with(&[("README", "x")]);
        assert!(!mise_check_task(d.path()));
    }

    #[test]
    fn mise_check_task_accepts_a_string_or_inline_task_and_file_tasks() {
        let d = repo_with(&[("mise.toml", "[tasks]\ncheck = \"cargo test\"\n")]);
        assert!(mise_check_task(d.path()));
        let d = repo_with(&[("mise.toml", "tasks.check = \"cargo test\"\n")]);
        assert!(mise_check_task(d.path()));
        let d = repo_with(&[("mise.toml", "tasks = { check = { run = \"x\" } }\n")]);
        assert!(mise_check_task(d.path()));
        let d = repo_with(&[("mise.toml", "[tasks]\ncheck = 3\n")]);
        assert!(!mise_check_task(d.path()));
        for dir in MISE_TASK_DIRS {
            let d = repo_with(&[(&format!("{dir}/check"), "#!/bin/sh\ntrue\n")]);
            assert!(mise_check_task(d.path()), "{dir}");
            let d = repo_with(&[(&format!("{dir}/lint"), "#!/bin/sh\ntrue\n")]);
            assert!(!mise_check_task(d.path()), "{dir}");
        }
        let d = repo_with(&[
            ("mise.toml", "[tools]\nnode = \"20\"\n"),
            ("mise-tasks/check", "x"),
        ]);
        assert!(
            mise_check_task(d.path()),
            "a config without the task falls through to files"
        );
    }

    #[test]
    fn mise_check_task_ignores_a_malformed_toml_and_symlinks() {
        let d = repo_with(&[("mise.toml", "[tasks.check\nrun = ")]);
        assert!(!mise_check_task(d.path()));
        let d = repo_with(&[("mise.toml", "[tasks"), ("mise-tasks/check", "x")]);
        assert!(!mise_check_task(d.path()), "a parse error is no proposal");

        let outside = repo_with(&[("real.toml", "[tasks.check]\nrun = \"x\"\n")]);
        let d = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path().join("real.toml"), d.path().join("mise.toml"))
            .unwrap();
        assert!(!mise_check_task(d.path()), "a symlinked config is skipped");

        let d = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("mise-tasks")).unwrap();
        fs::write(outside.path().join("check"), "x").unwrap();
        assert!(
            !mise_check_task(d.path()),
            "a symlinked tasks directory is skipped"
        );

        let d = repo_with(&[("mise-tasks/other", "x")]);
        std::os::unix::fs::symlink(
            outside.path().join("check"),
            d.path().join("mise-tasks/check"),
        )
        .unwrap();
        assert!(
            !mise_check_task(d.path()),
            "a symlinked task file is skipped"
        );
    }

    #[test]
    fn read_gate_file_checks_size_encoding_and_content() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("gate.txt");
        fs::write(&f, "true\n\nfalse\n").unwrap();
        assert_eq!(read_gate_file(&f).unwrap(), ["true", "false"]);
        fs::write(&f, "").unwrap();
        assert!(format!("{:#}", read_gate_file(&f).unwrap_err()).contains("empty"));
        fs::write(&f, vec![b'a'; MAX_GATE_BYTES + 1]).unwrap();
        assert!(format!("{:#}", read_gate_file(&f).unwrap_err()).contains("limit is 16384"));
        fs::write(&f, [0xff, 0xfe]).unwrap();
        assert!(format!("{:#}", read_gate_file(&f).unwrap_err()).contains("UTF-8"));
        fs::write(&f, "echo `x`").unwrap();
        assert!(format!("{:#}", read_gate_file(&f).unwrap_err()).contains("backtick"));
        assert!(read_gate_file(d.path()).is_err());
    }
    // ---- carrying the user's approval ----

    fn gate_conn() -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO repo(id, path, default_base) VALUES (1, '/r', 'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workspace(id, orca_id, repo_id, path) VALUES (1, 'ws', 1, '/r')",
            [],
        )
        .unwrap();
        conn
    }

    /// Stack `s<n>` with stack task `100 + n`.
    fn add_stack(conn: &Connection, n: i64) -> Stack {
        conn.execute(
            "INSERT INTO task(id, workspace_id, title, kind) VALUES (?1, 1, 'Stack', 'stack')",
            params![100 + n],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO stack(id, workspace_id, name, trunk, carrier_task_id)
             VALUES (?1, 1, ?2, 'main', ?3)",
            params![n, format!("s{n}"), 100 + n],
        )
        .unwrap();
        Stack {
            id: n,
            workspace_id: 1,
            name: format!("s{n}"),
            trunk: "main".into(),
            carrier: 100 + n,
            kind: crate::stack::Kind::Before,
            design_task_id: None,
        }
    }

    fn repo_text(text: &[&str]) -> Resolved {
        Resolved {
            commands: text.iter().map(|c| (*c).to_owned()).collect(),
            source: Source::Repo,
            file: None,
        }
    }

    fn plan_id(conn: &Connection, st: &Stack) -> i64 {
        conn.query_row(
            "SELECT id FROM plan WHERE task_id = ?1 ORDER BY revision DESC LIMIT 1",
            params![st.carrier],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn decide_as(conn: &Connection, st: &Stack, plan: i64, decision: &str, actor: &str) {
        let ev =
            store::add_event(conn, st.carrier, None, "plan_approved", actor, None, None).unwrap();
        conn.execute(
            "INSERT INTO plan_decision(plan_id, decision, actor, event_id) VALUES (?1, ?2, ?3, ?4)",
            params![plan, decision, actor, ev],
        )
        .unwrap();
    }

    /// A gate plan written straight into the tables: any body, sha and `amends`.
    fn raw_plan(
        conn: &Connection,
        st: &Stack,
        body: &str,
        sha: &str,
        commands: &str,
        amends: Option<i64>,
    ) -> i64 {
        let ev =
            store::add_event(conn, st.carrier, None, "plan_submitted", "sr", None, None).unwrap();
        let rev: i64 = conn
            .query_row(
                "SELECT coalesce(max(revision), 0) + 1 FROM plan WHERE task_id = ?1",
                params![st.carrier],
                |r| r.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO plan(task_id, revision, body, sha256, steps, event_id, amends)
             VALUES (?1, ?2, ?3, ?4, '[]', ?5, ?6)",
            params![st.carrier, rev, body, sha, ev, amends],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        conn.execute(
            "INSERT INTO stack_gate(stack_id, plan_id, source, commands) VALUES (?1, ?2, 'repo', ?3)",
            params![st.id, id, commands],
        )
        .unwrap();
        id
    }

    fn sha_of(body: &str) -> String {
        crate::sha256::hex(body.as_bytes())
    }

    fn user_approves(conn: &mut Connection, st: &Stack, text: &[&str]) {
        ensure_plan_as(conn, st, &repo_text(text), None).unwrap();
        let id = plan_id(conn, st);
        decide_as(conn, st, id, "approved", "coordinator");
    }

    fn decisions_of(conn: &Connection, st: &Stack) -> Vec<(String, String)> {
        conn.prepare(
            "SELECT d.decision, d.actor FROM plan_decision d JOIN plan p ON p.id = d.plan_id
             WHERE p.task_id = ?1 ORDER BY p.revision",
        )
        .unwrap()
        .query_map(params![st.carrier], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn open_plan_waits(conn: &Connection, st: &Stack) -> i64 {
        conn.query_row(
            "SELECT count(*) FROM wait WHERE task_id = ?1 AND kind = 'plan_approval'
               AND closed_at IS NULL",
            params![st.carrier],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn carry_counts_only_user_approvals() {
        let mut conn = gate_conn();
        let text = ["echo x"];
        let cmds = repo_text(&text).commands;
        // Approvals that are not the user's, written for the same text.
        for (n, actor) in [
            (1, "sr"),
            (2, "plan-reviewer:ctx_r"),
            (3, "adjudicator:ctx_a"),
        ] {
            let st = add_stack(&conn, n);
            ensure_plan_as(&mut conn, &st, &repo_text(&text), None).unwrap();
            let id = plan_id(&conn, &st);
            decide_as(&conn, &st, id, "approved", actor);
            assert!(newest_user_approval(&conn, 1).unwrap().is_none(), "{actor}");
        }
        // The next stack with that text still asks.
        let st = add_stack(&conn, 4);
        let plan = ensure_plan_as(&mut conn, &st, &repo_text(&text), None).unwrap();
        assert!(!plan.approved && plan.carried_from.is_none());
        assert_eq!(open_plan_waits(&conn, &st), 1);

        // An amendment is not a root.
        let st = add_stack(&conn, 5);
        ensure_plan_as(&mut conn, &st, &repo_text(&text), None).unwrap();
        let first = plan_id(&conn, &st);
        let body = plan_body(&st.name, &cmds);
        let amend = raw_plan(&conn, &st, &body, &sha_of(&body), "echo x", Some(first));
        decide_as(&conn, &st, amend, "approved", "coordinator");
        assert!(newest_user_approval(&conn, 1).unwrap().is_none());

        // A body that does not hold the stored commands, or a sha that does not hold the body.
        let st = add_stack(&conn, 6);
        let other = plan_body(&st.name, &repo_text(&["echo y"]).commands);
        let id = raw_plan(&conn, &st, &other, &sha_of(&other), "echo x", None);
        decide_as(&conn, &st, id, "approved", "coordinator");
        assert!(newest_user_approval(&conn, 1).unwrap().is_none());
        let st = add_stack(&conn, 7);
        let id = raw_plan(
            &conn,
            &st,
            &plan_body(&st.name, &cmds),
            "0".repeat(64).as_str(),
            "echo x",
            None,
        );
        decide_as(&conn, &st, id, "approved", "coordinator");
        assert!(newest_user_approval(&conn, 1).unwrap().is_none());

        // An approval of a --gate-file text is not a root either.
        let st = add_stack(&conn, 8);
        let file = Resolved {
            source: Source::File,
            file: Some("/g.txt".into()),
            ..repo_text(&text)
        };
        ensure_plan_as(&mut conn, &st, &file, None).unwrap();
        let id = plan_id(&conn, &st);
        decide_as(&conn, &st, id, "approved", "coordinator");
        assert!(newest_user_approval(&conn, 1).unwrap().is_none());

        // Positive control: the old wording with a user approval is a root, and carries.
        let st = add_stack(&conn, 9);
        let v1 = plan_body_v1(&st.name, &cmds);
        let id = raw_plan(&conn, &st, &v1, &sha_of(&v1), "echo x", None);
        decide_as(&conn, &st, id, "approved", "coordinator");
        let root = newest_user_approval(&conn, 1).unwrap().unwrap();
        assert_eq!((root.task, root.revision), (109, 1));
        let st = add_stack(&conn, 10);
        let plan = ensure_plan_as(&mut conn, &st, &repo_text(&text), None).unwrap();
        assert!(plan.approved && plan.wrote);
        assert!(plan.carried_from.unwrap().starts_with("T-109 r1 sha256 "));
        assert_eq!(
            decisions_of(&conn, &st),
            [("approved".to_owned(), "sr".to_owned())]
        );
        assert_eq!(open_plan_waits(&conn, &st), 0);
        // The carried decision is no root: the root is still the user's.
        assert_eq!(newest_user_approval(&conn, 1).unwrap().unwrap().task, 109);
    }

    #[test]
    fn carry_skipped_in_worker_context() {
        let mut conn = gate_conn();
        let text = ["echo x"];
        let first = add_stack(&conn, 1);
        user_approves(&mut conn, &first, &text);
        let st = add_stack(&conn, 2);
        let plan = ensure_plan_as(
            &mut conn,
            &st,
            &repo_text(&text),
            Some("SR_TASK=T-1 is set"),
        )
        .unwrap();
        assert!(plan.wrote && !plan.approved && plan.carried_from.is_none());
        assert!(decisions_of(&conn, &st).is_empty());
        assert_eq!(open_plan_waits(&conn, &st), 1);
        // The same setup without a worker carries.
        let st = add_stack(&conn, 3);
        let plan = ensure_plan_as(&mut conn, &st, &repo_text(&text), None).unwrap();
        assert!(plan.approved && plan.carried_from.is_some());
        assert_eq!(
            decisions_of(&conn, &st),
            [("approved".to_owned(), "sr".to_owned())]
        );
    }

    /// The user's newest approval is of text Y; stack 2 waits at r1 with X and, if `via`, a gate
    /// decision the user gave the Chief of Staff on r1's pin.
    fn chief_fixture(decision: Option<&str>) -> (Connection, Stack) {
        let mut conn = gate_conn();
        let first = add_stack(&conn, 1);
        user_approves(&mut conn, &first, &["echo y"]);
        let st = add_stack(&conn, 2);
        let first = ensure_plan_as(&mut conn, &st, &repo_text(&["echo x"]), None).unwrap();
        assert!(!first.approved);
        if let Some(d) = decision {
            conn.execute(
                "INSERT INTO needs_you(task_id, kind, pin, asker, user_here, question, choices,
                                       decision, decision_via, decided_at, decision_seq)
                 VALUES (?1, 'gate', ?2, 'chief', 0, 'q', '[]', ?3, 'chief',
                         strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 1)",
                params![st.carrier, format!("r1 {}", &first.sha[..12]), d],
            )
            .unwrap();
        }
        (conn, st)
    }

    #[test]
    fn carry_never_lands_over_a_chief_decision() {
        for decision in ["changes", "approve"] {
            let (mut conn, st) = chief_fixture(Some(decision));
            let y = repo_text(&["echo y"]);
            let plan = ensure_plan_as(&mut conn, &st, &y, None).unwrap();
            assert!(
                plan.wrote && plan.revision == 2 && !plan.approved,
                "{decision}"
            );
            assert!(decisions_of(&conn, &st).is_empty(), "{decision}");
            crate::needs::refresh_all(&conn).unwrap();
            let plan = ensure_plan_as(&mut conn, &st, &y, None).unwrap();
            assert!(!plan.wrote && !plan.approved, "{decision}");
            assert!(decisions_of(&conn, &st).is_empty(), "{decision}");
            assert_eq!(open_plan_waits(&conn, &st), 1, "{decision}");
        }
        // Positive control: with no item the same call carries.
        let (mut conn, st) = chief_fixture(None);
        let plan = ensure_plan_as(&mut conn, &st, &repo_text(&["echo y"]), None).unwrap();
        assert!(plan.wrote && plan.revision == 2 && plan.approved);
        assert_eq!(
            decisions_of(&conn, &st),
            [("approved".to_owned(), "sr".to_owned())]
        );
    }

    #[test]
    fn old_wording_writes_no_new_revision() {
        let mut conn = gate_conn();
        let st = add_stack(&conn, 1);
        let r = repo_text(&["echo x", "echo z"]);
        let v1 = plan_body_v1(&st.name, &r.commands);
        let id = raw_plan(&conn, &st, &v1, &sha_of(&v1), "echo x\necho z", None);
        let rows = |conn: &Connection| -> i64 {
            conn.query_row("SELECT count(*) FROM plan", [], |r| r.get(0))
                .unwrap()
        };
        let plan = ensure_plan_as(&mut conn, &st, &r, None).unwrap();
        assert!(!plan.wrote && !plan.approved && plan.revision == 1);
        assert_eq!(rows(&conn), 1);
        assert!(decisions_of(&conn, &st).is_empty());
        decide_as(&conn, &st, id, "approved", "coordinator");
        let plan = ensure_plan_as(&mut conn, &st, &r, None).unwrap();
        assert!(!plan.wrote && plan.approved && plan.revision == 1);
        assert_eq!(rows(&conn), 1);
        assert_eq!(
            decisions_of(&conn, &st),
            [("approved".to_owned(), "coordinator".to_owned())]
        );
        // Any other body difference still writes a revision.
        let other = repo_text(&["echo x"]);
        assert!(ensure_plan_as(&mut conn, &st, &other, None).unwrap().wrote);
    }

    #[test]
    fn the_old_wording_is_kept_verbatim() {
        let c = vec!["true".to_owned()];
        assert_eq!(
            plan_body_v1("s", &c),
            "# Stack s: repo gate\n\n\
             sr wrote this plan; no worker did. Approving it lets a validator run the commands below,\n\
             with your permissions, on the top layer of stack s at every assembly, until the gate\n\
             text changes.\n\n\
             ## Scope\n\n\
             In scope: each gate command, run once, from the root of the stack task's worktree, which is\n\
             detached at the top layer's commit. Out of scope: changing code, fixing a failure, pushing,\n\
             and any command not listed.\n\n\
             ## VALIDATION\n\n\
             1. From the worktree root, run `true`; it exits 0.\n"
        );
    }
}
