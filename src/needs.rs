//! Needs-you items (D-47): every stop that waits for the user is one item with one asker, fixed
//! when it is filed. An answer given to the Chief of Staff counts only when `sr` can tie it to
//! the item through a dialog answer in that chat's own transcript. No agent decides for the user.

use std::collections::BTreeSet;
use std::io::BufReader;
use std::path::Path;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::app::{self, Ctx};
use crate::bind::{self, Chat};
use crate::decisions::{self, Entry, Kind as EntryKind};
use crate::design::{escape, escape_block, escape_inline};
use crate::pipeline::Stage;
use crate::stack::{self, Stack};
use crate::wake::{self, Wake};
use crate::{flow, handoff, interrupt, ready, role, sha256, status, store};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Kind {
    Plan,
    Doc,
    Gate,
    Interrupt,
    Question,
    StackReady,
    Other,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Plan => "plan",
            Kind::Doc => "doc",
            Kind::Gate => "gate",
            Kind::Interrupt => "interrupt",
            Kind::Question => "question",
            Kind::StackReady => "stack_ready",
            Kind::Other => "other",
        }
    }

    fn parse(s: &str) -> Result<Kind> {
        Ok(match s {
            "plan" => Kind::Plan,
            "doc" => Kind::Doc,
            "gate" => Kind::Gate,
            "interrupt" => Kind::Interrupt,
            "question" => Kind::Question,
            "stack_ready" => Kind::StackReady,
            "other" => Kind::Other,
            other => bail!("unknown item kind {other:?}"),
        })
    }

    /// Two fixed choices; the others take any answer.
    pub fn is_approval(self) -> bool {
        matches!(self, Kind::Plan | Kind::Doc | Kind::Gate | Kind::StackReady)
    }
}

const FAILED_CHECK: &str = " although the design check did not pass";
const SHA_SHORT: usize = 12;
const MAX_OTHER_CHARS: usize = 4_000;
const CHOICE_COUNT: std::ops::RangeInclusive<usize> = 2..=4;
const MAX_CHOICE_CHARS: usize = 200;
/// Where `needs show` starts the question text; later lines of it are indented this far.
const QUESTION_INDENT: &str = "          ";

#[derive(Debug, Clone)]
pub struct Item {
    pub id: i64,
    pub task: i64,
    pub kind: Kind,
    pub ref_id: i64,
    pub pin: String,
    pub asker: String,
    pub user_here: bool,
    pub question: String,
    pub choices: Vec<String>,
    pub voided_at: Option<String>,
    pub void_reason: Option<String>,
    pub decision: Option<String>,
    pub decision_text: Option<String>,
    pub decision_via: Option<String>,
    pub decided_at: Option<String>,
    pub seq: i64,
    pub acted_at: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Voided,
    Open,
    /// The user said `Not yet`: still open, asked about no more.
    Held,
    Decided,
}

impl Item {
    pub fn name(&self) -> String {
        format!("N-{}", self.id)
    }

    pub fn state(&self) -> State {
        match (&self.voided_at, self.decision.as_deref()) {
            (Some(_), _) => State::Voided,
            (None, None) => State::Open,
            (None, Some("not_yet")) => State::Held,
            (None, Some(_)) => State::Decided,
        }
    }

    pub fn is_open(&self) -> bool {
        matches!(self.state(), State::Open | State::Held)
    }

    /// The prefix every question about this item starts with.
    pub fn prefix(&self) -> String {
        prefix(self.id, self.task, self.kind, &self.pin)
    }

    fn describe_decision(&self) -> String {
        format!(
            "{}{} via {} at {}",
            self.decision.as_deref().unwrap_or("none"),
            match (&self.decision_text, self.kind.is_approval()) {
                (Some(t), false) => format!(": {}", escape(t)),
                _ => String::new(),
            },
            self.decision_via.as_deref().unwrap_or("?"),
            self.decided_at.as_deref().unwrap_or("?")
        )
    }
}

pub fn prefix(id: i64, task: i64, kind: Kind, pin: &str) -> String {
    format!("N-{id} T-{task} {} {pin}:", kind.as_str())
}

pub fn parse_id(s: &str) -> Result<i64> {
    s.strip_prefix("N-")
        .or_else(|| s.strip_prefix("n-"))
        .filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|r| r.parse().ok())
        .with_context(|| format!("not an item id (want N-n): {s}"))
}

const COLS: &str = "id, task_id, kind, ref_id, pin, asker, user_here, question, choices, voided_at,
    void_reason, decision, decision_text, decision_via, decided_at, decision_seq, acted_at";

fn item_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<Item> {
    let kind: String = r.get(2)?;
    let choices: String = r.get(8)?;
    Ok(Item {
        id: r.get(0)?,
        task: r.get(1)?,
        kind: Kind::parse(&kind).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, e.into())
        })?,
        ref_id: r.get(3)?,
        pin: r.get(4)?,
        asker: r.get(5)?,
        user_here: r.get(6)?,
        question: r.get(7)?,
        choices: serde_json::from_str(&choices).unwrap_or_default(),
        voided_at: r.get(9)?,
        void_reason: r.get(10)?,
        decision: r.get(11)?,
        decision_text: r.get(12)?,
        decision_via: r.get(13)?,
        decided_at: r.get(14)?,
        seq: r.get(15)?,
        acted_at: r.get(16)?,
    })
}

pub fn load(conn: &Connection, id: i64) -> Result<Item> {
    conn.query_row(
        &format!("SELECT {COLS} FROM needs_you WHERE id = ?1"),
        params![id],
        item_from,
    )
    .optional()?
    .with_context(|| format!("no such item N-{id}"))
}

fn query(conn: &Connection, clause: &str) -> Result<Vec<Item>> {
    Ok(conn
        .prepare(&format!(
            "SELECT {COLS} FROM needs_you WHERE {clause} ORDER BY id"
        ))?
        .query_map([], item_from)?
        .collect::<rusqlite::Result<_>>()?)
}

/// Items still open or held, not voided.
pub fn open_items(conn: &Connection) -> Result<Vec<Item>> {
    query(
        conn,
        "voided_at IS NULL AND (decision IS NULL OR decision = 'not_yet')",
    )
}

/// Chief decisions the owner has not acted on yet (a held `not_yet` needs no action).
pub fn unacted(conn: &Connection) -> Result<Vec<Item>> {
    query(
        conn,
        "voided_at IS NULL AND decision_via = 'chief' AND acted_at IS NULL
         AND decision IN ('approve', 'changes', 'answer')",
    )
}

fn refuse_worker(ctx: &Ctx, what: &str) -> Result<()> {
    if let Some(why) = flow::worker_context(&ctx.conn)? {
        bail!(
            "refusing `{what}`: {why}. What waits for the user is filed and answered by the \
             chats; a worker never files, shows or answers an item"
        );
    }
    Ok(())
}

// ---- the task an item is about ---------------------------------------------------------------

/// The run of the chat that owns `task`: its bound run, else its workspace's.
pub fn owner_run(conn: &Connection, task: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT coalesce(t.orca_run_id, w.orca_run_id) FROM task t
             JOIN workspace w ON w.id = t.workspace_id WHERE t.id = ?1",
            params![task],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

fn owner_title(conn: &Connection, task: i64) -> Result<String> {
    let (bound, ws): (Option<String>, i64) = conn.query_row(
        "SELECT orca_run_id, workspace_id FROM task WHERE id = ?1",
        params![task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if let Some(f) = crate::feature::owner_of(conn, task)?
        && f.run.is_some()
        && f.run == bound
    {
        return crate::feature::title(conn, &f);
    }
    Ok(match bound {
        Some(run) => format!("chat bound to {run}"),
        None => role::director_title(conn, ws)?,
    })
}

fn task_title(conn: &Connection, task: i64) -> Result<String> {
    Ok(
        conn.query_row("SELECT title FROM task WHERE id = ?1", params![task], |r| {
            r.get(0)
        })?,
    )
}

fn task_closed(conn: &Connection, task: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM task_event WHERE task_id = ?1 AND kind IN ('done', 'canceled'))",
        params![task],
        |r| r.get(0),
    )?)
}

fn stage_of(conn: &Connection, task: i64) -> Result<Option<Stage>> {
    Ok(status::load_facts(conn, task)?.stage)
}

fn sha12(sha: &str) -> &str {
    &sha[..sha.len().min(SHA_SHORT)]
}

fn text_sha(text: &str) -> String {
    sha256::hex(text.as_bytes())[..SHA_SHORT].to_owned()
}

fn repo_dir(conn: &Connection, ws: i64) -> Result<std::path::PathBuf> {
    Ok(conn
        .query_row(
            "SELECT r.path FROM workspace w JOIN repo r ON r.id = w.repo_id WHERE w.id = ?1",
            params![ws],
            |r| r.get::<_, String>(0),
        )?
        .into())
}

// ---- pins --------------------------------------------------------------------------------------

/// What an item is about, as far as the database says.
#[derive(Debug)]
enum Base {
    /// The whole pin is known.
    Known { pin: String, ref_id: i64 },
    /// A stack waiting to be marked ready: the pin needs the readiness sha.
    Stack(Stack),
    /// An `other` stop: the stage; the pin adds the sha of the text.
    Stage(String),
}

/// What `task` is waiting on for `kind`, or `None` when it is not waiting on it.
fn base(conn: &Connection, task: i64, kind: Kind, ref_id: i64) -> Result<Option<Base>> {
    if task_closed(conn, task)? {
        return Ok(None);
    }
    let task_kind: String =
        conn.query_row("SELECT kind FROM task WHERE id = ?1", params![task], |r| {
            r.get(0)
        })?;
    let stage = stage_of(conn, task)?;
    Ok(match kind {
        Kind::Plan | Kind::Gate => {
            let want = if kind == Kind::Gate {
                Stage::GateApproval
            } else {
                Stage::PlanApproval
            };
            if stage != Some(want) || (kind == Kind::Gate) != (task_kind == "stack") {
                return Ok(None);
            }
            flow::plan_row(conn, task, None)?
                .filter(|p| p.decision.is_none())
                .map(|p| Base::Known {
                    pin: format!("r{} {}", p.revision, sha12(&p.sha256)),
                    ref_id: 0,
                })
        }
        Kind::Doc => {
            if stage != Some(Stage::DocApproval) {
                return Ok(None);
            }
            crate::doc::doc_row(conn, task, None)?
                .filter(|d| d.decision.is_none())
                .map(|d| Base::Known {
                    pin: format!("r{} {}", d.revision, sha12(&d.sha256)),
                    ref_id: 0,
                })
        }
        Kind::Interrupt => interrupt::open_of(conn, task)?
            .into_iter()
            .find(|i| i.id == ref_id && i.plan_id.is_none())
            .map(|i| Base::Known {
                pin: format!("I-{}", i.id),
                ref_id: i.id,
            }),
        Kind::Question => {
            let open: Option<i64> = conn
                .query_row(
                    &format!(
                        "SELECT id FROM question WHERE id = ?1 AND task_id = ?2 AND {}",
                        crate::store::OPEN_QUESTION
                    ),
                    params![ref_id, task],
                    |r| r.get(0),
                )
                .optional()?;
            open.map(|q| Base::Known {
                pin: format!("Q-{q}"),
                ref_id: q,
            })
        }
        Kind::StackReady => stack::of_carrier(conn, task)?
            .filter(|st| st.is_design())
            .filter(|_| stage == Some(Stage::Pushed))
            .filter(|st| !ready::marked_ready(conn, st).unwrap_or(true))
            .filter(|st| !stack::is_closed(conn, st).unwrap_or(true))
            .map(Base::Stack),
        Kind::Other => Some(Base::Stage(stage.map_or("none", Stage::as_str).to_owned())),
    })
}

/// The full pin for `b`: a stack's reads GitHub for its readiness sha.
fn full_pin(
    conn: &Connection,
    b: &Base,
    about_sha: Option<&str>,
) -> Result<(String, i64, Option<String>)> {
    Ok(match b {
        Base::Known { pin, ref_id } => (pin.clone(), *ref_id, None),
        Base::Stack(st) => {
            let dir = repo_dir(conn, st.workspace_id)?;
            let (sha, check) = ready::readiness(conn, &dir, st)
                .with_context(|| format!("reading the readiness plan of stack {}", st.name))?;
            (format!("{} {}", st.name, sha12(&sha)), 0, check)
        }
        Base::Stage(stage) => (
            format!(
                "{stage} {}",
                about_sha.context("an `other` item needs --about-file")?
            ),
            0,
            None,
        ),
    })
}

// ---- asking ------------------------------------------------------------------------------------

fn approve_label(kind: Kind, pin: &str, check_failed: bool) -> String {
    match kind {
        Kind::StackReady => format!(
            "Mark ready {pin}{}",
            if check_failed { FAILED_CHECK } else { "" }
        ),
        _ => format!("Approve {pin}"),
    }
}

fn choices_for(kind: Kind, pin: &str, check_failed: bool) -> Vec<String> {
    match kind {
        Kind::Plan | Kind::Doc | Kind::Gate => {
            vec![
                approve_label(kind, pin, false),
                "Request changes".to_owned(),
            ]
        }
        Kind::StackReady => vec![approve_label(kind, pin, check_failed), "Not yet".to_owned()],
        _ => Vec::new(),
    }
}

fn clip(s: &str, n: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    one.chars().take(n).collect()
}

/// A question as stored: line breaks kept, ends trimmed.
fn whole(s: &str) -> String {
    s.replace("\r\n", "\n").trim().to_owned()
}

/// The `--choice` values as stored; a bad one is refused, never cut.
fn checked_choices(kind: Kind, raw: &[String]) -> Result<Vec<String>> {
    if raw.is_empty() {
        return Ok(Vec::new());
    }
    if kind.is_approval() {
        bail!(
            "--choice is for `other`, `question` and `interrupt` items; approvals have fixed choices"
        );
    }
    if !CHOICE_COUNT.contains(&raw.len()) {
        bail!(
            "pass --choice {} to {} times, not {}",
            CHOICE_COUNT.start(),
            CHOICE_COUNT.end(),
            raw.len()
        );
    }
    let line_breaks = [
        '\n', '\r', '\u{000b}', '\u{000c}', '\u{0085}', '\u{2028}', '\u{2029}',
    ];
    let mut out: Vec<String> = Vec::new();
    for c in raw.iter().map(|c| c.trim()) {
        if c.is_empty() {
            bail!("a --choice is empty");
        }
        if c.contains(line_breaks) {
            bail!("a --choice must be one line");
        }
        if c.chars().count() > MAX_CHOICE_CHARS {
            bail!("a --choice is over {MAX_CHOICE_CHARS} characters");
        }
        if out.iter().any(|o| o == c) {
            bail!("the same --choice is given twice: {:?}", escape_inline(c));
        }
        out.push(c.to_owned());
    }
    Ok(out)
}

fn question_text(
    conn: &Connection,
    id: i64,
    task: i64,
    kind: Kind,
    pin: &str,
    about: Option<&str>,
) -> Result<String> {
    let title = clip(&task_title(conn, task)?, 60);
    let body = match kind {
        Kind::Plan => format!("Approve the plan of T-{task} \"{title}\" as shown?"),
        Kind::Gate => format!("Approve the gate plan of T-{task} \"{title}\" as shown?"),
        Kind::Doc => format!("Approve the doc of T-{task} \"{title}\" as shown?"),
        Kind::StackReady => format!("Mark the stack of T-{task} \"{title}\" ready for review?"),
        Kind::Interrupt => {
            let i: i64 = pin.trim_start_matches("I-").parse().unwrap_or(0);
            let why: String = conn
                .query_row("SELECT why FROM interrupt WHERE id = ?1", params![i], |r| {
                    r.get(0)
                })
                .unwrap_or_default();
            format!("T-{task} stopped for you: {}", whole(&why))
        }
        Kind::Question => {
            let q: i64 = pin.trim_start_matches("Q-").parse().unwrap_or(0);
            let text: String = conn
                .query_row("SELECT text FROM question WHERE id = ?1", params![q], |r| {
                    r.get(0)
                })
                .unwrap_or_default();
            whole(&text)
        }
        Kind::Other => whole(about.unwrap_or("")),
    };
    Ok(format!("{} {body}", prefix(id, task, kind, pin)))
}

/// The chat that asks the user, by the three rules; `chief_connected` is the Chief of Staff
/// chat's state, read once.
pub fn choose_asker(user_here: bool, chief_connected: bool) -> &'static str {
    if user_here {
        "owner"
    } else if chief_connected {
        "chief"
    } else {
        "owner"
    }
}

fn chief_connected(ctx: &Ctx) -> bool {
    match role::chief_run(&ctx.conn) {
        Ok(Some(run)) => matches!(
            bind::holder_by(ctx, &run, crate::watch::Limits::from_env().call_deadline()),
            Ok(Chat::Connected)
        ),
        _ => false,
    }
}

pub struct FileArgs<'a> {
    pub task: &'a str,
    pub kind: Kind,
    pub interrupt: Option<&'a str>,
    pub question: Option<&'a str>,
    pub about_file: Option<&'a Path>,
    pub choices: &'a [String],
    pub user_here: bool,
}

/// Voids every open item of `task` whose stop is over; DB-only checks.
pub fn refresh_task(conn: &Connection, task: i64) -> Result<()> {
    for it in query(conn, &format!("task_id = {task}"))? {
        if it.is_open() && !db_pin_ok(conn, &it)? {
            void(conn, &it, "no longer waiting on it", None)?;
        }
    }
    Ok(())
}

/// Voids every item that no longer matches its stop: open ones, and chief decisions the owner
/// has not acted on yet.
pub fn refresh_all(conn: &Connection) -> Result<()> {
    for it in open_items(conn)?.into_iter().chain(unacted(conn)?) {
        if !db_pin_ok(conn, &it)? {
            void(conn, &it, "no longer waiting on it", None)?;
        }
    }
    Ok(())
}

/// Whether the stop still exists and, where the database can tell, is the pinned one.
pub fn db_pin_ok(conn: &Connection, it: &Item) -> Result<bool> {
    Ok(match base(conn, it.task, it.kind, it.ref_id)? {
        None => false,
        Some(Base::Known { pin, .. }) => pin == it.pin,
        Some(Base::Stack(st)) => it.pin.starts_with(&format!("{} ", st.name)),
        Some(Base::Stage(stage)) => it.pin.starts_with(&format!("{stage} ")),
    })
}

fn void(conn: &Connection, it: &Item, why: &str, by: Option<i64>) -> Result<()> {
    conn.execute(
        "UPDATE needs_you SET voided_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                void_reason = ?2, voided_by = ?3
         WHERE id = ?1 AND voided_at IS NULL",
        params![it.id, why, by],
    )?;
    Ok(())
}

struct Filing<'a> {
    task: i64,
    kind: Kind,
    ref_id: i64,
    pin: &'a str,
    check_failed: bool,
    about: Option<&'a str>,
    /// The `--choice` values; empty for approval kinds.
    choices: &'a [String],
    user_here: bool,
    asker: &'a str,
}

/// Files an item for the pin, voiding the open item of the same stop, or returns the item
/// already filed for that pin. `true` when a new row was written.
fn insert(ctx: &mut Ctx, f: Filing<'_>) -> Result<(Item, bool)> {
    let Filing {
        task,
        kind,
        ref_id,
        pin,
        check_failed,
        about,
        choices: given,
        user_here,
        asker,
    } = f;
    let session = std::env::var("CLAUDE_CODE_SESSION_ID").ok();
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let same: Option<Item> = tx
        .query_row(
            &format!(
                "SELECT {COLS} FROM needs_you WHERE task_id = ?1 AND kind = ?2 AND ref_id = ?3
                 AND pin = ?4 AND voided_at IS NULL ORDER BY id DESC LIMIT 1"
            ),
            params![task, kind.as_str(), ref_id, pin],
            item_from,
        )
        .optional()?;
    if let Some(it) = same {
        // An open free item is replaced when its text was cut or its choices changed.
        let outdated = it.is_open()
            && !kind.is_approval()
            && (it.question != question_text(&tx, it.id, task, kind, pin, about)?
                || (!given.is_empty() && it.choices != given));
        if !outdated {
            return Ok((it, false));
        }
    }
    let stale: Vec<Item> = {
        let mut stmt = tx.prepare(&format!(
            "SELECT {COLS} FROM needs_you WHERE task_id = ?1 AND kind = ?2 AND ref_id = ?3
             AND voided_at IS NULL AND (decision IS NULL OR decision = 'not_yet')"
        ))?;
        stmt.query_map(params![task, kind.as_str(), ref_id], item_from)?
            .collect::<rusqlite::Result<_>>()?
    };
    for old in &stale {
        let why = if old.pin == pin {
            "filed again with other text or choices"
        } else {
            "its stop changed"
        };
        void(&tx, old, why, None)?;
    }
    let next: i64 = tx.query_row("SELECT coalesce(max(id), 0) + 1 FROM needs_you", [], |r| {
        r.get(0)
    })?;
    let question = question_text(&tx, next, task, kind, pin, about)?;
    let choices = serde_json::to_string(&if kind.is_approval() {
        choices_for(kind, pin_for_choice(kind, pin), check_failed)
    } else {
        given.to_vec()
    })?;
    tx.execute(
        "INSERT INTO needs_you(id, task_id, kind, ref_id, pin, asker, user_here, question, choices,
                               filed_session)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            next,
            task,
            kind.as_str(),
            ref_id,
            pin,
            asker,
            user_here,
            question,
            choices,
            session
        ],
    )?;
    for old in &stale {
        tx.execute(
            "UPDATE needs_you SET voided_by = ?2 WHERE id = ?1",
            params![old.id, next],
        )?;
    }
    store::add_event(
        &tx,
        task,
        None,
        "needs_you_filed",
        "coordinator",
        Some(&format!(
            "N-{next} {} {pin} (asked by the {asker})",
            kind.as_str()
        )),
        None,
    )?;
    tx.commit()?;
    Ok((load(&ctx.conn, next)?, true))
}

/// The pin as a choice shows it: `r3 1a2b…` for a plan, `<stack> <sha>` for a stack.
fn pin_for_choice(_kind: Kind, pin: &str) -> &str {
    pin
}

fn item_wake(conn: &Connection, it: &Item) -> Result<Wake> {
    Ok(Wake {
        kind: "item".to_owned(),
        reference: it.name(),
        run: role::chief_run(conn)?,
        title: "Chief of Staff".to_owned(),
        mail_type: "question",
        subject: format!("sr item {}", it.name()),
        body: format!("Run `sr needs show {}`", it.name()),
    })
}

fn answer_wake(conn: &Connection, it: &Item, seq: i64) -> Result<Wake> {
    Ok(Wake {
        kind: "answer".to_owned(),
        reference: format!("{}:{seq}", it.name()),
        run: owner_run(conn, it.task)?,
        title: owner_title(conn, it.task)?,
        mail_type: "question",
        subject: format!("sr item {} answered", it.name()),
        body: format!("Run `sr needs show {}`", it.name()),
    })
}

/// The wake behind `(kind, reference)`, rebuilt for redelivery.
pub fn wake_for(conn: &Connection, kind: &str, reference: &str) -> Result<Option<Wake>> {
    Ok(match kind {
        "item" => Some(item_wake(conn, &load(conn, parse_id(reference)?)?)?),
        "answer" => {
            let (name, seq) = reference
                .split_once(':')
                .context("malformed wake reference")?;
            Some(answer_wake(
                conn,
                &load(conn, parse_id(name)?)?,
                seq.parse()?,
            )?)
        }
        _ => None,
    })
}

fn report_wake(ctx: &mut Ctx, w: &Wake, what: &str, claim_hint: &str) -> Result<()> {
    handoff::send_and_report(ctx, w, what, claim_hint)
}

fn print_item(ctx: &Ctx, it: &Item) -> Result<()> {
    let title = escape(&task_title(&ctx.conn, it.task)?);
    outln!(
        "{}  T-{} {} {}  \"{title}\"",
        it.name(),
        it.task,
        it.kind.as_str(),
        it.pin
    );
    outln!("state     {}", state_words(it));
    outln!(
        "asker     {}",
        if it.asker == "chief" {
            "the Chief of Staff chat".to_owned()
        } else {
            format!("the owning chat ({})", owner_title(&ctx.conn, it.task)?)
        }
    );
    outln!("question  {}", escape_block(&it.question, QUESTION_INDENT));
    if it.choices.is_empty() {
        outln!("choices   none: the user answers in their own words");
    } else {
        for (i, c) in it.choices.iter().enumerate() {
            outln!("choice {}  {}", i + 1, escape_inline(c));
        }
    }
    Ok(())
}

fn state_words(it: &Item) -> String {
    match it.state() {
        State::Open => "open".to_owned(),
        State::Held => format!(
            "held: the user said not yet ({})",
            it.decided_at.as_deref().unwrap_or("")
        ),
        State::Decided => format!(
            "decided: {}{}",
            it.describe_decision(),
            if it.acted_at.is_some() {
                "; acted on"
            } else {
                "; not acted on yet"
            }
        ),
        State::Voided => format!("void: {}", it.void_reason.as_deref().unwrap_or("replaced")),
    }
}

/// `sr needs file`.
pub fn file(ctx: &mut Ctx, a: FileArgs<'_>) -> Result<()> {
    refuse_worker(ctx, "needs file")?;
    ctx.sync(None);
    let task = store::parse_task_id(a.task)?;
    app::require_task(&ctx.conn, task)?;
    crate::feature::guard_owner(ctx, task, "needs file")?;
    let owner = owner_run(&ctx.conn, task)?;
    if !role::caller_holds(ctx, owner.as_deref())? {
        bail!(
            "only the chat that owns T-{task} files its items; it holds {}",
            owner.as_deref().unwrap_or("no run")
        );
    }
    let ref_id = match (a.kind, a.interrupt, a.question) {
        (Kind::Interrupt, Some(i), None) => interrupt::by_name(&ctx.conn, i)?.id,
        (Kind::Question, None, Some(q)) => store::parse_question_id(q)?,
        (Kind::Interrupt, ..) => bail!("an interrupt item needs --interrupt I-n"),
        (Kind::Question, ..) => bail!("a question item needs --question Q-n"),
        (_, None, None) => 0,
        _ => bail!("--interrupt and --question are for their own kinds"),
    };
    let about = match (a.kind, a.about_file) {
        (Kind::Other, Some(p)) => Some(app::read_brief(None, Some(p.to_path_buf()))?),
        (Kind::Other, None) => bail!("an `other` item needs --about-file: what the user is asked"),
        (_, Some(_)) => bail!("--about-file is for the `other` kind"),
        _ => None,
    };
    if let Some(text) = about.as_deref().map(whole) {
        if text.is_empty() {
            bail!("the --about-file text is empty; its first line is the question");
        }
        if text.chars().count() > MAX_OTHER_CHARS {
            bail!("the --about-file text is over {MAX_OTHER_CHARS} characters; nothing was filed");
        }
    }
    let choices = checked_choices(a.kind, a.choices)?;
    refresh_task(&ctx.conn, task)?;
    let Some(b) = base(&ctx.conn, task, a.kind, ref_id)? else {
        bail!(
            "T-{task} is not waiting on the user for a {} (stage {}); nothing was filed",
            a.kind.as_str(),
            stage_of(&ctx.conn, task)?.map_or("none", Stage::as_str)
        );
    };
    let about_sha = about.as_deref().map(text_sha);
    let (pin, ref_id, check) = full_pin(&ctx.conn, &b, about_sha.as_deref())?;
    let asker = choose_asker(a.user_here, chief_connected(ctx));
    let (it, fresh) = insert(
        ctx,
        Filing {
            task,
            kind: a.kind,
            ref_id,
            pin: &pin,
            check_failed: check.is_some(),
            about: about.as_deref(),
            choices: &choices,
            user_here: a.user_here,
            asker,
        },
    )?;
    if fresh {
        outln!("{} filed", it.name());
    } else {
        outln!("{} already filed for this pin", it.name());
    }
    print_item(ctx, &it)?;
    if it.asker == "owner" {
        owner_ask_lines(&it);
    } else {
        outln!(
            "The Chief of Staff asks the user; nothing is asked here. `sr needs show {}` says when \
             the user has answered.",
            it.name()
        );
        if fresh {
            let w = item_wake(&ctx.conn, &it)?;
            report_wake(ctx, &w, "the item", "`sr role claim chief-of-staff`")?;
        }
    }
    Ok(())
}

fn owner_ask_lines(it: &Item) {
    if it.is_open() {
        outln!(
            "Ask the user here with AskUserQuestion: the question text above, verbatim{}; leave out \
             the indent sr adds to later lines. Then run the command for their answer.",
            if it.choices.is_empty() {
                String::new()
            } else {
                ", and exactly these choices".to_owned()
            }
        );
    }
}

// ---- show --------------------------------------------------------------------------------------

/// The outcome of checking an item against its stop now.
enum Recheck {
    Same(Box<Item>),
    /// The item was voided; a new one replaced it when the task still waits on the kind.
    Replaced {
        old: Box<Item>,
        new: Option<Box<Item>>,
    },
}

fn recheck(ctx: &mut Ctx, it: Item) -> Result<Recheck> {
    let unacted = it.state() == State::Decided
        && it.decision_via.as_deref() == Some("chief")
        && it.acted_at.is_none();
    if !it.is_open() && !unacted {
        return Ok(Recheck::Same(Box::new(it)));
    }
    let b = base(&ctx.conn, it.task, it.kind, it.ref_id)?;
    let Some(b) = b else {
        void(&ctx.conn, &it, "no longer waiting on it", None)?;
        return Ok(Recheck::Replaced {
            old: Box::new(it),
            new: None,
        });
    };
    let current = match &b {
        Base::Stage(stage) => it
            .pin
            .starts_with(&format!("{stage} "))
            .then(|| it.pin.clone()),
        Base::Stack(_) => match full_pin(&ctx.conn, &b, None) {
            Ok((pin, _, _)) => Some(pin),
            Err(e) => {
                errln!("sr: warning: could not recheck the readiness sha: {e:#}");
                Some(it.pin.clone())
            }
        },
        Base::Known { pin, .. } => Some(pin.clone()),
    };
    match current {
        Some(p) if p == it.pin => Ok(Recheck::Same(Box::new(it))),
        Some(p) => {
            let check_failed = matches!(&b, Base::Stack(_))
                && it
                    .choices
                    .first()
                    .is_some_and(|c| c.ends_with(FAILED_CHECK));
            let ref_id = match &b {
                Base::Known { ref_id, .. } => *ref_id,
                _ => 0,
            };
            let asker = choose_asker(it.user_here, chief_connected(ctx));
            let (new, _) = insert(
                ctx,
                Filing {
                    task: it.task,
                    kind: it.kind,
                    ref_id,
                    pin: &p,
                    check_failed,
                    about: None,
                    choices: &[],
                    user_here: it.user_here,
                    asker,
                },
            )?;
            void(&ctx.conn, &it, "its pin changed", Some(new.id))?;
            let old = load(&ctx.conn, it.id)?;
            if new.asker == "chief" {
                let w = item_wake(&ctx.conn, &new)?;
                report_wake(ctx, &w, "the new item", "`sr role claim chief-of-staff`")?;
            }
            Ok(Recheck::Replaced {
                old: Box::new(old),
                new: Some(Box::new(new)),
            })
        }
        None => {
            void(&ctx.conn, &it, "its stage changed", None)?;
            Ok(Recheck::Replaced {
                old: Box::new(load(&ctx.conn, it.id)?),
                new: None,
            })
        }
    }
}

/// `sr needs show N-n`.
pub fn show(ctx: &mut Ctx, name: &str) -> Result<()> {
    refuse_worker(ctx, "needs show")?;
    ctx.sync(None);
    let id = parse_id(name)?;
    handoff::redeliver(ctx)?;
    let it = load(&ctx.conn, id)?;
    let it = match recheck(ctx, it)? {
        Recheck::Same(it) => *it,
        Recheck::Replaced { old, new } => {
            outln!(
                "{} is void: {}. The user's answer to it, if any, counts for nothing.",
                old.name(),
                old.void_reason.as_deref().unwrap_or("its pin changed")
            );
            match new {
                Some(n) => {
                    outln!("{} replaces it:", n.name());
                    *n
                }
                None => {
                    print_item(ctx, &old)?;
                    return Ok(());
                }
            }
        }
    };
    refresh_all(&ctx.conn)?;
    print_item(ctx, &it)?;
    let chief = role::chief_run(&ctx.conn)?;
    let as_chief = role::caller_holds(ctx, chief.as_deref())?;
    let as_owner = role::caller_holds(ctx, owner_run(&ctx.conn, it.task)?.as_deref())?;
    if as_chief && it.asker == "chief" && it.is_open() {
        match decisions::env_session() {
            Some(session) => {
                ctx.conn.execute(
                    "INSERT OR IGNORE INTO needs_you_show(item_id, session) VALUES (?1, ?2)",
                    params![it.id, session],
                )?;
                if it.state() == State::Held {
                    outln!(
                        "Held: the user said not yet. Do not ask them again unless they raise it; \
                         if they do, ask the question above and run `sr needs answer {}`.",
                        it.name()
                    );
                } else {
                    outln!(
                        "Ask the user with AskUserQuestion: the question text above, verbatim{}; \
                         leave out the indent sr adds to later lines. Then run \
                         `sr needs answer {}`; sr reads their answer from this chat. A typed reply \
                         does not count.",
                        if it.choices.is_empty() {
                            String::new()
                        } else {
                            ", and exactly the choices above".to_owned()
                        },
                        it.name()
                    );
                }
            }
            None => errln!(
                "sr: warning: CLAUDE_CODE_SESSION_ID is not set, so sr cannot tie an answer in \
                 this chat to the item"
            ),
        }
    } else if as_chief && it.asker == "owner" && it.is_open() {
        outln!("This one is asked in the owning chat; do not ask the user about it here.");
    }
    if as_owner || !as_chief {
        owner_guidance(&it);
    }
    Ok(())
}

fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn owner_command(it: &Item) -> Option<String> {
    let (rev, sha) = it.pin.split_once(' ').unwrap_or((&it.pin, ""));
    let t = format!("T-{}", it.task);
    let r = rev.trim_start_matches('r');
    Some(match it.kind {
        Kind::Plan | Kind::Gate => format!("sr plan approve {t} --rev {r} --sha {sha}"),
        Kind::Doc => format!("sr doc approve {t} --rev {r} --sha {sha}"),
        Kind::StackReady => {
            let name = &it.pin[..it.pin.len().saturating_sub(SHA_SHORT + 1)];
            let sha = &it.pin[it.pin.len().saturating_sub(SHA_SHORT)..];
            let label = it.choices.first()?;
            if label.ends_with(FAILED_CHECK) {
                format!(
                    "sr stack ready {name} --sha {sha} --despite-design-check {}",
                    q(label)
                )
            } else {
                format!("sr stack ready {name} --sha {sha}")
            }
        }
        Kind::Interrupt => format!("sr interrupt answer {} --needs {}", it.pin, it.name()),
        Kind::Question => format!("sr answer {} --needs {}", it.pin, it.name()),
        Kind::Other => return None,
    })
}

fn owner_guidance(it: &Item) {
    match (
        it.state(),
        it.decision.as_deref(),
        it.decision_via.as_deref(),
    ) {
        (State::Held, ..) => outln!(
            "Nothing to run: the user said not yet. Do not ask them again unless they raise it. \
             If they later say to go ahead, run the ready command for this pin."
        ),
        (State::Decided, Some("approve"), Some("chief")) if it.acted_at.is_none() => {
            if let Some(c) = owner_command(it) {
                outln!(
                    "The user approved, given to the Chief of Staff. Run, without asking again:"
                );
                outln!("  {c}");
            }
        }
        (State::Decided, Some("changes"), Some("chief")) if it.acted_at.is_none() => {
            let t = format!("T-{}", it.task);
            let (rev, sha) = it.pin.split_once(' ').unwrap_or((&it.pin, ""));
            let cmd = match it.kind {
                Kind::Doc => "doc",
                _ => "plan",
            };
            outln!(
                "The user asked for changes, given to the Chief of Staff. Ask them in your own \
                 chat what to change (that asks for the details of a decision already made, not \
                 the decision again), then run:"
            );
            outln!(
                "  sr {cmd} request-changes {t} --rev {} --sha {sha} \"<their words>\"",
                rev.trim_start_matches('r')
            );
        }
        (State::Decided, Some("answer"), Some("chief")) if it.acted_at.is_none() => {
            outln!(
                "The user answered, given to the Chief of Staff: {}",
                escape(it.decision_text.as_deref().unwrap_or(""))
            );
            match owner_command(it) {
                Some(c) => outln!("Run, without asking again:\n  {c}"),
                None => outln!("Act on it, then run `sr needs close {}`.", it.name()),
            }
        }
        (State::Decided, ..) => {}
        (State::Open, ..) if it.asker == "owner" => owner_ask_lines(it),
        _ => {}
    }
}

// ---- the answer check ----------------------------------------------------------------------

/// Why a transcript did not yield an answer to an item.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    NoAnswer,
    BeforeShowing,
    AlreadyUsed,
    /// An answer after the showing to a question that does not carry the prefix; the flag says
    /// whether it names the item at all.
    OtherQuestion {
        names_item: bool,
    },
}

/// `ts` with a three-digit fraction, so timestamps compare as text.
pub fn norm_ts(ts: &str) -> String {
    let Some(body) = ts.strip_suffix('Z') else {
        return ts.to_owned();
    };
    let (secs, frac) = body.split_once('.').unwrap_or((body, ""));
    let frac: String = frac.chars().chain("000".chars()).take(3).collect();
    format!("{secs}.{frac}Z")
}

/// The latest dialog answer after `shown_at` whose question starts with `prefix`.
pub fn pick_answer<'a>(
    entries: &'a [Entry],
    prefix: &str,
    id_name: &str,
    shown_at: &str,
    used: &dyn Fn(&str) -> bool,
) -> std::result::Result<&'a Entry, Refusal> {
    let answers: Vec<&Entry> = entries
        .iter()
        .filter(|e| e.kind == EntryKind::Answer)
        .collect();
    let matches_item = |e: &&Entry| {
        e.context
            .as_deref()
            .is_some_and(|c| c.trim().starts_with(prefix))
    };
    let shown = norm_ts(shown_at);
    let (fresh, old): (Vec<&Entry>, Vec<&Entry>) =
        answers.into_iter().partition(|e| norm_ts(&e.ts) > shown);
    if fresh.is_empty() {
        return Err(if old.iter().any(matches_item) {
            Refusal::BeforeShowing
        } else {
            Refusal::NoAnswer
        });
    }
    let mine: Vec<&Entry> = fresh.iter().copied().filter(matches_item).collect();
    if mine.is_empty() {
        let names_item = fresh.iter().any(|e| {
            e.context
                .as_deref()
                .is_some_and(|c| c.split_whitespace().next() == Some(id_name))
        });
        return Err(Refusal::OtherQuestion { names_item });
    }
    let latest = mine
        .into_iter()
        .max_by(|a, b| (norm_ts(&a.ts), &a.uuid).cmp(&(norm_ts(&b.ts), &b.uuid)))
        .ok_or(Refusal::NoAnswer)?;
    if used(&latest.uuid) {
        return Err(Refusal::AlreadyUsed);
    }
    Ok(latest)
}

/// What an answer text decides for an item.
fn decide_from(it: &Item, text: &str) -> Result<&'static str> {
    let t = text.trim();
    if !it.kind.is_approval() {
        return Ok("answer");
    }
    match (it.choices.first(), it.choices.get(1)) {
        (Some(a), _) if t == a => Ok("approve"),
        (_, Some(b)) if t == b => Ok(if it.kind == Kind::StackReady {
            "not_yet"
        } else {
            "changes"
        }),
        _ => bail!(
            "the user's answer {:?} is not one of the choices ({}); nothing was decided and the \
             answer is not used up. Ask again with exactly those choices",
            escape(t),
            it.choices
                .iter()
                .map(|c| format!("{c:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn refusal_text(r: &Refusal, it: &Item) -> String {
    match r {
        Refusal::NoAnswer => format!(
            "no dialog answer of the user's in this chat for {}: typed words never count. Ask \
             with AskUserQuestion, using the question text from `sr needs show {}`",
            it.name(),
            it.name()
        ),
        Refusal::BeforeShowing => format!(
            "the only answers to {} were given before this chat showed it; they count for nothing. \
             Ask again",
            it.name()
        ),
        Refusal::AlreadyUsed => format!(
            "the user's answer to {} was already used; ask again if they should decide again",
            it.name()
        ),
        Refusal::OtherQuestion { names_item: true } => format!(
            "the answers given since do not answer {}'s question: it must start with `{}` (the id \
             and the pin). Ask with the exact text from `sr needs show {}`",
            it.name(),
            it.prefix(),
            it.name()
        ),
        Refusal::OtherQuestion { names_item: false } => format!(
            "the answers given since are to questions that do not name {} or its pin; the \
             question must start with `{}`",
            it.name(),
            it.prefix()
        ),
    }
}

/// `sr needs answer N-n`: reads the user's answer from this chat's transcript.
pub fn answer(ctx: &mut Ctx, name: &str) -> Result<()> {
    refuse_worker(ctx, "needs answer")?;
    ctx.sync(None);
    let id = parse_id(name)?;
    let chief = role::chief_run(&ctx.conn)?;
    if !role::caller_holds(ctx, chief.as_deref())? {
        bail!(
            "`sr needs answer` is for the Chief of Staff chat, which holds {}; in the owning chat \
             the user's answer goes straight to the command that acts on it",
            chief.as_deref().unwrap_or("no run")
        );
    }
    let session = decisions::env_session()
        .context("CLAUDE_CODE_SESSION_ID is not set, so sr cannot read this chat's answers")?;
    let it = load(&ctx.conn, id)?;
    if it.asker != "chief" {
        bail!(
            "{} is asked in its owning chat, not by the Chief of Staff; the user answers there",
            it.name()
        );
    }
    let it = match recheck(ctx, it)? {
        Recheck::Same(it) => *it,
        Recheck::Replaced { old, new } => {
            outln!(
                "{} is void: {}.",
                old.name(),
                old.void_reason.as_deref().unwrap_or("its pin changed")
            );
            if let Some(n) = new {
                outln!(
                    "{} replaces it; any answer to {} is void.",
                    n.name(),
                    old.name()
                );
            }
            bail!("the item changed under the question; show the new one and ask again");
        }
    };
    match it.state() {
        State::Voided => bail!(
            "{} is void ({}); nothing to answer",
            it.name(),
            it.void_reason.as_deref().unwrap_or("replaced")
        ),
        State::Decided => bail!(
            "{} is already decided: {}",
            it.name(),
            it.describe_decision()
        ),
        State::Open | State::Held => {}
    }
    refresh_all(&ctx.conn)?;
    let shown: Option<String> = ctx
        .conn
        .query_row(
            "SELECT first_shown_at FROM needs_you_show WHERE item_id = ?1 AND session = ?2",
            params![it.id, session],
            |r| r.get(0),
        )
        .optional()?;
    let Some(shown) = shown else {
        bail!(
            "this chat has not shown {} yet: run `sr needs show {}`, ask the user, then answer",
            it.name(),
            it.name()
        );
    };
    let config_dir = std::env::var("CLAUDE_CONFIG_DIR")
        .ok()
        .filter(|d| Path::new(d).is_absolute());
    let path = decisions::find_transcript(&ctx.conn, &session, config_dir.as_deref())
        .context("this chat's transcript was not found, so no answer can be read")?;
    let file = std::fs::File::open(&path).with_context(|| format!("reading {}", path.display()))?;
    let entries = decisions::extract(BufReader::new(file), &session);
    let used: BTreeSet<String> = ctx
        .conn
        .prepare("SELECT entry_uuid FROM needs_you_answer WHERE session = ?1")?
        .query_map(params![session], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let picked = pick_answer(&entries, &it.prefix(), &it.name(), &shown, &|u| {
        used.contains(u)
    })
    .map_err(|r| anyhow::anyhow!("{}", refusal_text(&r, &it)))?;
    let decision = decide_from(&it, &picked.text)?;
    let (uuid, text) = (picked.uuid.clone(), picked.text.trim().to_owned());

    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let cur = load(&tx, id)?;
    match cur.state() {
        State::Decided => bail!(
            "{} was decided meanwhile: {}",
            cur.name(),
            cur.describe_decision()
        ),
        State::Voided => bail!(
            "{} was voided meanwhile ({})",
            cur.name(),
            cur.void_reason.as_deref().unwrap_or("")
        ),
        _ => {}
    }
    if cur.pin != it.pin || !db_pin_ok(&tx, &cur)? {
        bail!(
            "{}'s stop changed meanwhile; the answer is void. Show it again",
            cur.name()
        );
    }
    tx.execute(
        "INSERT INTO needs_you_answer(session, entry_uuid, item_id) VALUES (?1, ?2, ?3)",
        params![session, uuid, id],
    )
    .map_err(|_| anyhow::anyhow!("the user's answer was already used"))?;
    let seq = cur.seq + 1;
    tx.execute(
        "UPDATE needs_you SET decision = ?2, decision_text = ?3, decision_via = 'chief',
                decided_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), decision_seq = ?4
         WHERE id = ?1",
        params![id, decision, text, seq],
    )?;
    store::add_event(
        &tx,
        cur.task,
        None,
        "needs_you_decided",
        "coordinator",
        Some(&format!(
            "{} {decision} via the Chief of Staff chat",
            cur.name()
        )),
        None,
    )?;
    tx.commit()?;
    let it = load(&ctx.conn, id)?;
    outln!("{} decided: {}", it.name(), it.describe_decision());
    if decision == "not_yet" {
        outln!("held: the item stays open; the owner is told nothing is to be run");
    }
    let w = answer_wake(&ctx.conn, &it, seq)?;
    report_wake(ctx, &w, "the user's answer", "`sr role claim director`")
}

/// `sr needs close N-n`: the owner has acted on the user's answer to an `other` item.
pub fn close(ctx: &mut Ctx, name: &str) -> Result<()> {
    refuse_worker(ctx, "needs close")?;
    ctx.sync(None);
    let id = parse_id(name)?;
    let it = load(&ctx.conn, id)?;
    if it.kind != Kind::Other {
        bail!(
            "{} is a {} item; the command that acts on it closes it",
            it.name(),
            it.kind.as_str()
        );
    }
    crate::feature::guard_owner(ctx, it.task, "needs close")?;
    if !role::caller_holds(ctx, owner_run(&ctx.conn, it.task)?.as_deref())? {
        bail!("only the chat that owns T-{} closes {}", it.task, it.name());
    }
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let cur = load(&tx, id)?;
    match (cur.state(), cur.decision_via.as_deref()) {
        (State::Voided, _) => bail!(
            "{} is void ({})",
            cur.name(),
            cur.void_reason.as_deref().unwrap_or("")
        ),
        (State::Decided, Some("chief")) if cur.acted_at.is_none() => {
            tx.execute(
                "UPDATE needs_you SET acted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
                params![id],
            )?;
        }
        (State::Decided, _) => bail!(
            "{} is already closed: {}",
            cur.name(),
            cur.describe_decision()
        ),
        _ => {
            tx.execute(
                "UPDATE needs_you SET decision = 'closed', decision_via = 'owner',
                        decision_seq = decision_seq + 1,
                        decided_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
                params![id],
            )?;
        }
    }
    tx.commit()?;
    outln!("{} closed", name);
    Ok(())
}

// ---- the owner's commands ------------------------------------------------------------------------

fn same_stop(conn: &Connection, task: i64, kind: Kind, ref_id: i64) -> Result<Vec<Item>> {
    query(
        conn,
        &format!(
            "task_id = {task} AND kind = '{}' AND ref_id = {ref_id} AND voided_at IS NULL",
            kind.as_str()
        ),
    )
}

/// Before an owner command: refuses one that contradicts the final decision the user gave the
/// Chief of Staff for the same pin. `approving` is the command's direction.
pub fn guard(
    conn: &Connection,
    task: i64,
    kind: Kind,
    ref_id: i64,
    pin: &str,
    approving: bool,
) -> Result<()> {
    for it in same_stop(conn, task, kind, ref_id)? {
        if it.pin != pin || it.decision_via.as_deref() != Some("chief") {
            continue;
        }
        let contradicts = match it.decision.as_deref() {
            Some("approve") => !approving,
            Some("changes") => approving,
            _ => false,
        };
        if contradicts {
            bail!(
                "{} holds the user's decision for this pin, given to the Chief of Staff: {}. This \
                 command does the opposite; nothing was changed. Ask the user in this chat if they \
                 changed their mind, then answer the item again",
                it.name(),
                it.describe_decision()
            );
        }
    }
    Ok(())
}

/// Before `interrupt answer` or `answer`: refuses text that differs from the answer the user
/// gave the Chief of Staff for the same pin.
pub fn guard_answer(
    conn: &Connection,
    task: i64,
    kind: Kind,
    ref_id: i64,
    pin: &str,
    text: &str,
) -> Result<()> {
    for it in same_stop(conn, task, kind, ref_id)? {
        let recorded = it.decision_text.as_deref().unwrap_or_default();
        if it.pin == pin
            && it.decision_via.as_deref() == Some("chief")
            && it.decision.as_deref() == Some("answer")
            && recorded.trim() != text.trim()
        {
            bail!(
                "{} holds the user's answer for this pin, given to the Chief of Staff: {}. This \
                 answer differs; nothing was changed. Use `--needs {}`, or ask the user in this \
                 chat if they changed their mind",
                it.name(),
                it.describe_decision(),
                it.name()
            );
        }
    }
    Ok(())
}

/// The recorded answer of item `name` for an `answer` command, checked against the stop.
pub fn recorded_answer(
    conn: &Connection,
    name: &str,
    kind: Kind,
    ref_id: i64,
    task: i64,
) -> Result<String> {
    let it = load(conn, parse_id(name)?)?;
    if it.kind != kind || it.ref_id != ref_id || it.task != task {
        bail!("{} is not about this {}", it.name(), kind.as_str());
    }
    match (it.state(), it.decision.as_deref()) {
        (State::Decided, Some("answer")) => Ok(it.decision_text.unwrap_or_default()),
        (State::Voided, _) => bail!(
            "{} is void ({})",
            it.name(),
            it.void_reason.as_deref().unwrap_or("")
        ),
        _ => bail!("{} holds no answer from the user yet", it.name()),
    }
}

/// Inside the owner command's transaction: the decision closes the item for the pin, or marks
/// a chief decision acted. A command that contradicts a chief decision fails here too.
pub fn settle(
    tx: &Connection,
    task: i64,
    kind: Kind,
    ref_id: i64,
    pin: &str,
    decision: &str,
    text: Option<&str>,
) -> Result<()> {
    let approving = decision == "approve" || decision == "answer";
    guard(tx, task, kind, ref_id, pin, approving)?;
    for it in same_stop(tx, task, kind, ref_id)? {
        if it.pin != pin {
            if it.is_open() {
                void(tx, &it, "its pin no longer matches", None)?;
            }
            continue;
        }
        match it.state() {
            State::Open | State::Held => {
                tx.execute(
                    "UPDATE needs_you SET decision = ?2, decision_text = ?3, decision_via = 'owner',
                            decision_seq = decision_seq + 1,
                            decided_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
                    params![it.id, decision, text],
                )?;
            }
            State::Decided
                if it.decision_via.as_deref() == Some("chief") && it.acted_at.is_none() =>
            {
                tx.execute(
                    "UPDATE needs_you SET acted_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
                    params![it.id],
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

/// `settle` for an `answer` decision, rechecking the recorded text in the caller's transaction.
pub fn settle_answer(
    tx: &Connection,
    task: i64,
    kind: Kind,
    ref_id: i64,
    pin: &str,
    text: &str,
) -> Result<()> {
    guard_answer(tx, task, kind, ref_id, pin, text)?;
    settle(tx, task, kind, ref_id, pin, "answer", Some(text))
}

/// Voids the items about question `qid` that still wait: open or held ones, and answers the
/// user gave the Chief of Staff that no one has acted on. Returns those answers.
pub fn void_question(
    conn: &Connection,
    task: i64,
    qid: i64,
    why: &str,
) -> Result<Vec<store::HeldAnswer>> {
    let mut held = Vec::new();
    for it in same_stop(conn, task, Kind::Question, qid)? {
        let unacted_answer = it.state() == State::Decided
            && it.decision_via.as_deref() == Some("chief")
            && it.decision.as_deref() == Some("answer")
            && it.acted_at.is_none();
        if !(it.is_open() || unacted_answer) {
            continue;
        }
        if unacted_answer {
            held.push(store::HeldAnswer {
                item: it.name(),
                text: it.decision_text.clone().unwrap_or_default(),
            });
        }
        void(conn, &it, why, None)?;
    }
    Ok(held)
}

/// Voids the open items of a task that closed.
pub fn void_task(conn: &Connection, task: i64) -> Result<()> {
    refresh_task(conn, task)
}

// ---- what claims and the overview print ---------------------------------------------------------------

/// Open items the Chief of Staff asks.
pub fn chief_open(conn: &Connection) -> Result<Vec<Item>> {
    Ok(open_items(conn)?
        .into_iter()
        .filter(|i| i.asker == "chief" && db_pin_ok(conn, i).unwrap_or(false))
        .collect())
}

/// The one line claims and the overview print for an item.
pub fn line(conn: &Connection, it: &Item) -> Result<String> {
    Ok(format!(
        "{}  T-{} {} {}  {}  \"{}\"",
        it.name(),
        it.task,
        it.kind.as_str(),
        it.pin,
        match it.state() {
            State::Held => "held: the user said not yet".to_owned(),
            State::Decided => format!(
                "decided {}, not acted on",
                it.decision.as_deref().unwrap_or("")
            ),
            _ => format!(
                "asked by the {}",
                if it.asker == "chief" {
                    "Chief of Staff"
                } else {
                    "owning chat"
                }
            ),
        },
        escape(&clip(&task_title(conn, it.task)?, 50))
    ))
}

/// Hands the chief-decided items of the role's scope to the claiming chat, marking their kept
/// wakes `claimed`.
pub fn claim_for_scope(conn: &Connection, scope: &[i64]) -> Result<Vec<Item>> {
    let mut out = Vec::new();
    for it in unacted(conn)? {
        let (ws, bound): (i64, Option<String>) = conn.query_row(
            "SELECT workspace_id, orca_run_id FROM task WHERE id = ?1",
            params![it.task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if !scope.contains(&ws) || bound.is_some() {
            continue;
        }
        wake::mark_claimed(conn, "answer", &format!("{}:{}", it.name(), it.seq))?;
        out.push(it);
    }
    Ok(out)
}

/// Hands the chief-decided items of `tasks` to the chat that now owns them, marking their kept
/// wakes `claimed`. Unlike `claim_for_scope`, a task bound to a run counts.
pub fn claim_for_tasks(conn: &Connection, tasks: &[i64]) -> Result<Vec<Item>> {
    let mut out = Vec::new();
    for it in unacted(conn)? {
        if !tasks.contains(&it.task) {
            continue;
        }
        wake::mark_claimed(conn, "answer", &format!("{}:{}", it.name(), it.seq))?;
        out.push(it);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(uuid: &str, ts: &str, question: &str, text: &str) -> Entry {
        Entry {
            session: "s".into(),
            uuid: uuid.into(),
            ts: ts.into(),
            kind: EntryKind::Answer,
            text: text.into(),
            context: Some(question.into()),
        }
    }

    const SHOWN: &str = "2026-12-22T10:00:00.500Z";

    fn pick<'a>(es: &'a [Entry], pre: &str) -> std::result::Result<&'a Entry, Refusal> {
        pick_answer(es, pre, "N-4", SHOWN, &|u| u == "used")
    }

    #[test]
    fn the_prefix_compares_whole_tokens() {
        let pre = prefix(4, 12, Kind::Plan, "r3 1a2b3c4d5e6f");
        assert_eq!(pre, "N-4 T-12 plan r3 1a2b3c4d5e6f:");
        let ok = [entry(
            "a#0",
            "2026-12-22T10:01:00.000Z",
            "N-4 T-12 plan r3 1a2b3c4d5e6f: ok?",
            "Approve",
        )];
        assert!(pick(&ok, &pre).is_ok());
        for bad in [
            "N-42 T-12 plan r3 1a2b3c4d5e6f: ok?",
            "N-4 T-12 plan r31 1a2b3c4d5e6f: ok?",
            "N-4 T-12 plan r3 1a2b3c4d5e60: ok?",
            "N-4 T-12 plan r3 1a2b3c4d5e6: ok?",
            "N-4 T-12 plan r3 1a2b3c4d5e6f ok?",
            "T-12 plan r3 1a2b3c4d5e6f: ok?",
        ] {
            let es = [entry("b#0", "2026-12-22T10:01:00.000Z", bad, "Approve")];
            assert!(
                matches!(pick(&es, &pre), Err(Refusal::OtherQuestion { .. })),
                "{bad}"
            );
        }
    }

    #[test]
    fn an_answer_before_the_first_show_is_refused() {
        let pre = "N-4 T-12 plan r3 1a2b3c4d5e6f:";
        let q = "N-4 T-12 plan r3 1a2b3c4d5e6f: ok?";
        let early = [entry("a#0", "2026-12-22T10:00:00.100Z", q, "Approve")];
        assert_eq!(pick(&early, pre), Err(Refusal::BeforeShowing));
        let at = [entry("a#0", "2026-12-22T10:00:00.500Z", q, "Approve")];
        assert_eq!(pick(&at, pre), Err(Refusal::BeforeShowing));
        let later = [entry("a#0", "2026-12-22T10:00:01Z", q, "Approve")];
        assert!(
            pick(&later, pre).is_ok(),
            "a timestamp without a fraction compares by value"
        );
    }

    #[test]
    fn a_used_latest_answer_is_refused_and_never_falls_back_to_an_older_one() {
        let pre = "N-4 T-12 plan r3 1a2b3c4d5e6f:";
        let q = "N-4 T-12 plan r3 1a2b3c4d5e6f: ok?";
        let es = [entry("used", "2026-12-22T10:02:00.000Z", q, "Approve")];
        assert_eq!(pick(&es, pre), Err(Refusal::AlreadyUsed));
        let es = [
            entry("used", "2026-12-22T10:03:00.000Z", q, "Approve"),
            entry("x#0", "2026-12-22T10:01:00.000Z", q, "Request changes"),
            entry("y#0", "2026-12-22T10:02:00.000Z", q, "Approve"),
        ];
        assert_eq!(pick(&es, pre), Err(Refusal::AlreadyUsed));
        let es = [
            entry("x#0", "2026-12-22T10:01:00.000Z", q, "Request changes"),
            entry("y#0", "2026-12-22T10:02:00.000Z", q, "Approve"),
        ];
        assert_eq!(pick(&es, pre).unwrap().uuid, "y#0");
    }

    #[test]
    fn no_answers_is_its_own_refusal() {
        assert_eq!(
            pick(&[], "N-4 T-1 plan r1 aaaaaaaaaaaa:"),
            Err(Refusal::NoAnswer)
        );
        let typed = [Entry {
            kind: EntryKind::Message,
            context: None,
            ..entry(
                "m",
                "2026-12-22T10:05:00.000Z",
                "",
                "N-4 T-1 plan r1 aaaaaaaaaaaa: Approve",
            )
        }];
        assert_eq!(
            pick(&typed, "N-4 T-1 plan r1 aaaaaaaaaaaa:"),
            Err(Refusal::NoAnswer)
        );
    }

    #[test]
    fn timestamps_are_padded_to_milliseconds() {
        assert_eq!(norm_ts("2026-12-22T10:00:00Z"), "2026-12-22T10:00:00.000Z");
        assert_eq!(
            norm_ts("2026-12-22T10:00:00.5Z"),
            "2026-12-22T10:00:00.500Z"
        );
        assert_eq!(
            norm_ts("2026-12-22T10:00:00.123456Z"),
            "2026-12-22T10:00:00.123Z"
        );
    }

    #[test]
    fn the_asker_follows_the_three_rules() {
        assert_eq!(choose_asker(true, true), "owner");
        assert_eq!(choose_asker(true, false), "owner");
        assert_eq!(choose_asker(false, true), "chief");
        assert_eq!(choose_asker(false, false), "owner");
    }

    fn item(kind: Kind, choices: &[&str]) -> Item {
        Item {
            id: 4,
            task: 12,
            kind,
            ref_id: 0,
            pin: "r3 1a2b3c4d5e6f".into(),
            asker: "chief".into(),
            user_here: false,
            question: String::new(),
            choices: choices.iter().map(|c| (*c).to_owned()).collect(),
            voided_at: None,
            void_reason: None,
            decision: None,
            decision_text: None,
            decision_via: None,
            decided_at: None,
            seq: 0,
            acted_at: None,
        }
    }

    #[test]
    fn approval_kinds_decide_only_on_an_exact_choice() {
        let it = item(Kind::Plan, &["Approve r3 1a2b3c4d5e6f", "Request changes"]);
        assert_eq!(
            decide_from(&it, " Approve r3 1a2b3c4d5e6f ").unwrap(),
            "approve"
        );
        assert_eq!(decide_from(&it, "Request changes").unwrap(), "changes");
        for bad in [
            "approve r3 1a2b3c4d5e6f",
            "Approve r2 1a2b3c4d5e6f",
            "yes",
            "",
        ] {
            assert!(decide_from(&it, bad).is_err(), "{bad}");
        }
        let held = item(Kind::StackReady, &["Mark ready s 1a2b3c4d5e6f", "Not yet"]);
        assert_eq!(decide_from(&held, "Not yet").unwrap(), "not_yet");
        let free = item(Kind::Interrupt, &[]);
        assert_eq!(decide_from(&free, "anything").unwrap(), "answer");
    }

    #[test]
    fn the_failed_check_label_names_the_pin() {
        let c = choices_for(Kind::StackReady, "mira abcdefabcdef", true);
        assert_eq!(
            c[0],
            "Mark ready mira abcdefabcdef although the design check did not pass"
        );
        assert_eq!(c[1], "Not yet");
        assert_eq!(
            choices_for(Kind::Plan, "r3 1a2b3c4d5e6f", false)[0],
            "Approve r3 1a2b3c4d5e6f"
        );
    }

    #[test]
    fn question_text_keeps_a_4000_character_interrupt() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE task(id INTEGER PRIMARY KEY, title TEXT);
             CREATE TABLE interrupt(id INTEGER PRIMARY KEY, why TEXT);
             INSERT INTO task VALUES (12, 'Build it');",
        )
        .unwrap();
        // 4,000 characters once each CRLF is one line break.
        let why = format!("first line\r\n\r\n{}éé", "x ".repeat(1_993));
        assert_eq!(whole(&why).chars().count(), 4_000);
        conn.execute("INSERT INTO interrupt VALUES (3, ?1)", params![why])
            .unwrap();
        let q = question_text(&conn, 4, 12, Kind::Interrupt, "I-3", None).unwrap();
        assert_eq!(
            q,
            format!(
                "N-4 T-12 interrupt I-3: T-12 stopped for you: {}",
                why.replace("\r\n", "\n")
            )
        );
    }

    #[test]
    fn a_later_line_with_another_items_prefix_never_matches() {
        let asked = prefix(5, 12, Kind::Question, "Q-2");
        let quoted = prefix(4, 12, Kind::Question, "Q-1");
        let es = [entry(
            "a#0",
            "2026-12-22T10:01:00.000Z",
            &format!("{asked} Which one?\n{quoted} drop the table?"),
            "Yes",
        )];
        assert!(matches!(
            pick(&es, &quoted),
            Err(Refusal::OtherQuestion { names_item: false })
        ));
    }

    #[test]
    fn states_come_from_the_columns() {
        let mut it = item(Kind::Plan, &[]);
        assert_eq!(it.state(), State::Open);
        it.decision = Some("not_yet".into());
        assert_eq!(it.state(), State::Held);
        assert!(it.is_open());
        it.decision = Some("approve".into());
        assert_eq!(it.state(), State::Decided);
        it.voided_at = Some("t".into());
        assert_eq!(it.state(), State::Voided);
    }
}
