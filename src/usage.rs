//! Token usage per attempt, read from the Claude transcripts of the task's worktree.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use serde::Serialize;
use serde_json::Value;

use crate::status::AttemptFacts;

/// How far before or after `attempt.started_at` its session may have started.
const MATCH_BEFORE_MS: i64 = 120_000;
const MATCH_AFTER_MS: i64 = 30_000;
/// A dispatch into a reused terminal reaches the worker shortly before sr records it.
const WINDOW_SLACK_MS: i64 = 30_000;
/// How long a settled attempt waits before its transcript is read, so its last lines are written.
const DEFAULT_GRACE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Tokens {
    pub input_tokens: i64,
    pub cache_write_tokens: i64,
    pub cache_read_tokens: i64,
    pub output_tokens: i64,
}

impl Tokens {
    pub fn add(&mut self, o: &Tokens) {
        self.input_tokens += o.input_tokens;
        self.cache_write_tokens += o.cache_write_tokens;
        self.cache_read_tokens += o.cache_read_tokens;
        self.output_tokens += o.output_tokens;
    }

    /// Input-token equivalents: cache write 1.25×, cache read 0.1×, output 5×. Not dollars.
    pub fn weighted(&self) -> f64 {
        self.input_tokens as f64
            + 1.25 * self.cache_write_tokens as f64
            + 0.1 * self.cache_read_tokens as f64
            + 5.0 * self.output_tokens as f64
    }

    fn is_zero(&self) -> bool {
        *self == Tokens::default()
    }
}

/// `1.2k`, `3.4M`; plain below 1000.
pub fn human(n: f64) -> String {
    let a = n.abs();
    if a >= 1e9 {
        format!("{:.1}G", n / 1e9)
    } else if a >= 1e6 {
        format!("{:.1}M", n / 1e6)
    } else if a >= 1e3 {
        format!("{:.1}k", n / 1e3)
    } else {
        format!("{n:.0}")
    }
}

pub fn tokens_line(t: &Tokens) -> String {
    format!(
        "in {} cw {} cr {} out {} (w {})",
        human(t.input_tokens as f64),
        human(t.cache_write_tokens as f64),
        human(t.cache_read_tokens as f64),
        human(t.output_tokens as f64),
        human(t.weighted())
    )
}

// ---- timestamps ---------------------------------------------------------------------------

/// Milliseconds since the epoch for `YYYY-MM-DDTHH:MM:SS[.fff]Z` (or `+00:00`), as sr and
/// Claude Code write them; `None` for anything else.
pub fn parse_ts(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b' ') {
        return None;
    }
    let num = |r: std::ops::Range<usize>| -> Option<i64> { s.get(r)?.parse().ok() };
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let rest = &s[19..];
    let (frac, tz) = match rest.strip_prefix('.') {
        Some(r) => {
            let digits = r.bytes().take_while(u8::is_ascii_digit).count();
            let ms = format!("{:0<3}", &r[..digits.min(3)]);
            (ms.parse::<i64>().ok()?, &r[digits..])
        }
        None => (0, rest),
    };
    if !matches!(tz, "Z" | "" | "+00:00") {
        return None;
    }
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 24 + h) * 60 + mi) * 60_000 + sec * 1000 + frac)
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

// ---- transcripts --------------------------------------------------------------------------

/// Claude Code's project directory name for `path`: every non-alphanumeric character is `-`.
pub fn project_dir_name(path: &str) -> String {
    path.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// `~/.claude/projects`, `$CLAUDE_CONFIG_DIR/projects` and the `projects` dir beside every
/// registered Claude config, deduplicated (per-account dirs usually symlink to one place).
pub(crate) fn project_roots(conn: &Connection) -> Result<Vec<PathBuf>> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("HOME") {
        dirs.push(Path::new(&home).join(".claude/projects"));
    }
    if let Some(c) = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|c| !c.is_empty()) {
        dirs.push(Path::new(&c).join("projects"));
    }
    let mut stmt = conn.prepare_cached("SELECT DISTINCT path FROM workspace_claude_config")?;
    let cfgs = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for c in cfgs {
        if let Some(parent) = Path::new(&c).parent() {
            dirs.push(parent.join("projects"));
        }
    }
    Ok(dedup_existing(dirs))
}

fn dedup_existing(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut seen = BTreeSet::new();
    dirs.into_iter()
        .filter_map(|d| std::fs::canonicalize(&d).ok())
        .filter(|d| d.is_dir() && seen.insert(d.clone()))
        .collect()
}

#[derive(Debug, Clone)]
struct Session {
    file: PathBuf,
    start_ms: i64,
    /// The dispatch named by the first user message, as Orca's preamble does.
    dispatch: Option<String>,
}

impl Session {
    /// The session's own transcript plus its `<id>/subagents/*.jsonl`.
    fn files(&self) -> Vec<PathBuf> {
        let mut out = vec![self.file.clone()];
        if let Some(stem) = self.file.file_stem() {
            let sub = self.file.with_file_name(stem).join("subagents");
            if let Ok(rd) = std::fs::read_dir(&sub) {
                let mut subs: Vec<PathBuf> = rd
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| p.extension().is_some_and(|x| x == "jsonl"))
                    .collect();
                subs.sort();
                out.extend(subs);
            }
        }
        out
    }
}

/// The session's first timestamp and the dispatch its first user message names.
fn session_start(file: &Path) -> Option<(i64, Option<String>)> {
    let f = std::fs::File::open(file).ok()?;
    let mut start = None;
    let mut user: Option<Option<String>> = None;
    for line in std::io::BufReader::new(f).lines().take(200) {
        let Ok(line) = line else { break };
        let wanted = (start.is_none() && line.contains("\"timestamp\""))
            || (user.is_none() && line.contains("\"user\""));
        if !wanted {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if start.is_none() {
            start = v
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(parse_ts);
        }
        if user.is_none() && v.get("type").and_then(Value::as_str) == Some("user") {
            user = Some(v.pointer("/message/content").and_then(named_dispatch));
        }
        if start.is_some() && user.is_some() {
            break;
        }
    }
    Some((start?, user.flatten()))
}

/// The id after `--dispatch-id ` in a message's content, a string or a list of text blocks.
fn named_dispatch(content: &Value) -> Option<String> {
    let in_text = |t: &str| {
        let (_, rest) = t.split_once("--dispatch-id ")?;
        let id: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
            .collect();
        (!id.is_empty()).then_some(id)
    };
    match content {
        Value::String(t) => in_text(t),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text")?.as_str())
            .find_map(in_text),
        _ => None,
    }
}

/// Sessions under every project dir of `worktree`, oldest first.
fn sessions(roots: &[PathBuf], worktree: &str) -> (Vec<Session>, Vec<PathBuf>) {
    let mut variants = vec![worktree.to_owned()];
    if let Ok(c) = std::fs::canonicalize(worktree) {
        variants.push(c.to_string_lossy().into_owned());
    }
    let dirs: Vec<PathBuf> = roots
        .iter()
        .flat_map(|r| variants.iter().map(|v| r.join(project_dir_name(v))))
        .collect();
    let dirs = dedup_existing(dirs);
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for d in &dirs {
        let Ok(rd) = std::fs::read_dir(d) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "jsonl") || !seen.insert(p.clone()) {
                continue;
            }
            if let Some((start_ms, dispatch)) = session_start(&p) {
                out.push(Session {
                    file: p,
                    start_ms,
                    dispatch,
                });
            }
        }
    }
    out.sort_by_key(|s| (s.start_ms, s.file.clone()));
    (out, dirs)
}

#[derive(Debug, Default)]
struct Collected {
    /// message id → (model, usage); the record with the most output wins.
    messages: HashMap<String, (String, Tokens)>,
    bad_lines: usize,
}

fn as_i64(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// Adds the assistant messages of `file` whose timestamp falls in `[lo, hi)`.
fn collect(file: &Path, lo: i64, hi: i64, into: &mut Collected) -> Result<()> {
    let f = std::fs::File::open(file).with_context(|| format!("opening {}", file.display()))?;
    for line in std::io::BufReader::new(f).lines() {
        let line = line.with_context(|| format!("reading {}", file.display()))?;
        if !line.contains("\"assistant\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            into.bad_lines += 1;
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(ts) = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_ts)
        else {
            into.bad_lines += 1;
            continue;
        };
        if ts < lo || ts >= hi {
            continue;
        }
        let Some(msg) = v.get("message") else {
            continue;
        };
        let model = msg
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let Some(u) = msg.get("usage") else {
            continue;
        };
        if model == "<synthetic>" {
            continue;
        }
        let t = Tokens {
            input_tokens: as_i64(u, "input_tokens"),
            cache_write_tokens: as_i64(u, "cache_creation_input_tokens"),
            cache_read_tokens: as_i64(u, "cache_read_input_tokens"),
            output_tokens: as_i64(u, "output_tokens"),
        };
        if t.is_zero() {
            continue;
        }
        let id = msg
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| v.get("uuid").and_then(Value::as_str))
            .unwrap_or_default()
            .to_owned();
        match into.messages.get(&id) {
            Some((_, old)) if old.output_tokens > t.output_tokens => {}
            _ => {
                into.messages.insert(id, (model.to_owned(), t));
            }
        }
    }
    Ok(())
}

// ---- scanning -----------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct AttemptRow {
    id: i64,
    start_ms: i64,
    terminal: Option<String>,
    dispatch: Option<String>,
}

/// What a scan found for one attempt.
#[derive(Debug, Clone, PartialEq)]
pub struct Scan {
    pub known: bool,
    pub sessions: usize,
    pub detail: String,
    pub per_model: BTreeMap<String, (Tokens, usize)>,
}

impl Scan {
    fn unknown(detail: String) -> Self {
        Scan {
            known: false,
            sessions: 0,
            detail,
            per_model: BTreeMap::new(),
        }
    }
}

/// Scans `wanted` attempts of one task against the transcripts under `roots`.
fn scan_task(
    conn: &Connection,
    roots: &[PathBuf],
    task_id: i64,
    wanted: &[i64],
) -> Result<Vec<(i64, Scan)>> {
    let worktree: Option<String> = conn.query_row(
        "SELECT worktree FROM task WHERE id = ?1",
        params![task_id],
        |r| r.get(0),
    )?;
    let mut stmt = conn.prepare_cached(
        "SELECT id, started_at, terminal, orca_dispatch_id FROM attempt
         WHERE task_id = ?1 ORDER BY started_at, id",
    )?;
    let attempts: Vec<AttemptRow> = stmt
        .query_map(params![task_id], |r| {
            let started: String = r.get(1)?;
            Ok(AttemptRow {
                id: r.get(0)?,
                start_ms: parse_ts(&started).unwrap_or(0),
                terminal: r.get(2)?,
                dispatch: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let Some(worktree) = worktree else {
        return Ok(wanted
            .iter()
            .map(|a| (*a, Scan::unknown("the task has no worktree".into())))
            .collect());
    };
    let (sessions, dirs) = sessions(roots, &worktree);
    Ok(scan_attempts(
        &attempts, &sessions, &dirs, &worktree, wanted,
    ))
}

fn scan_attempts(
    attempts: &[AttemptRow],
    sessions: &[Session],
    dirs: &[PathBuf],
    worktree: &str,
    wanted: &[i64],
) -> Vec<(i64, Scan)> {
    // An attempt that reused a terminal runs in the session of the first attempt with it.
    let head_of = |a: &AttemptRow| -> i64 {
        a.terminal
            .as_ref()
            .and_then(|t| attempts.iter().find(|b| b.terminal.as_ref() == Some(t)))
            .map_or(a.id, |b| b.id)
    };
    let heads: Vec<&AttemptRow> = attempts.iter().filter(|a| head_of(a) == a.id).collect();
    let mut session_of: HashMap<i64, usize> = HashMap::new();
    let nearest = |a: &AttemptRow, fits: &dyn Fn(usize, &Session) -> bool| {
        sessions
            .iter()
            .enumerate()
            .filter(|(i, s)| fits(*i, s))
            .min_by_key(|(_, s)| (s.start_ms - a.start_ms).abs())
            .map(|(i, _)| i)
    };
    for a in heads.iter().filter(|a| a.dispatch.is_some()) {
        if let Some(i) = nearest(a, &|_, s| s.dispatch == a.dispatch) {
            session_of.insert(a.id, i);
        }
    }
    // A session naming one of this task's attempts is never matched to another by time.
    let ours: BTreeSet<&str> = attempts
        .iter()
        .filter_map(|a| a.dispatch.as_deref())
        .collect();
    let mut taken: BTreeSet<usize> = session_of.values().copied().collect();
    for a in &heads {
        if session_of.contains_key(&a.id) {
            continue;
        }
        let best = nearest(a, &|i, s| {
            !taken.contains(&i)
                && !s.dispatch.as_deref().is_some_and(|d| ours.contains(d))
                && s.start_ms >= a.start_ms - MATCH_BEFORE_MS
                && s.start_ms <= a.start_ms + MATCH_AFTER_MS
        });
        if let Some(i) = best {
            taken.insert(i);
            session_of.insert(a.id, i);
        }
    }
    wanted
        .iter()
        .map(|&id| {
            let Some(a) = attempts.iter().find(|a| a.id == id) else {
                return (id, Scan::unknown("attempt not found".into()));
            };
            if dirs.is_empty() {
                return (
                    id,
                    Scan::unknown(format!("no Claude transcript directory for {worktree}")),
                );
            }
            let head = head_of(a);
            let Some(&si) = session_of.get(&head) else {
                return (
                    id,
                    Scan::unknown(format!(
                        "no Claude session in {} started near the attempt",
                        dirs[0].display()
                    )),
                );
            };
            let chain: Vec<&AttemptRow> = attempts.iter().filter(|b| head_of(b) == head).collect();
            let pos = chain.iter().position(|b| b.id == id).unwrap_or(0);
            let lo = if pos == 0 {
                i64::MIN
            } else {
                a.start_ms - WINDOW_SLACK_MS
            };
            let hi = chain
                .get(pos + 1)
                .map_or(i64::MAX, |n| n.start_ms - WINDOW_SLACK_MS);
            let mut got = Collected::default();
            for f in sessions[si].files() {
                if let Err(e) = collect(&f, lo, hi, &mut got) {
                    return (id, Scan::unknown(format!("{e:#}")));
                }
            }
            let mut per_model: BTreeMap<String, (Tokens, usize)> = BTreeMap::new();
            for (model, t) in got.messages.values() {
                let e = per_model.entry(model.clone()).or_default();
                e.0.add(t);
                e.1 += 1;
            }
            let mut detail = format!("{}", sessions[si].file.display());
            if got.bad_lines > 0 {
                detail.push_str(&format!(" ({} unreadable lines skipped)", got.bad_lines));
            }
            (
                id,
                Scan {
                    known: true,
                    sessions: 1,
                    detail,
                    per_model,
                },
            )
        })
        .collect()
}

fn store(conn: &Connection, attempt_id: i64, s: &Scan) -> Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "DELETE FROM attempt_usage WHERE attempt_id = ?1",
        params![attempt_id],
    )?;
    for (model, (t, n)) in &s.per_model {
        tx.execute(
            "INSERT INTO attempt_usage(attempt_id, model, input_tokens, cache_write_tokens,
                                       cache_read_tokens, output_tokens, messages)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                attempt_id,
                model,
                t.input_tokens,
                t.cache_write_tokens,
                t.cache_read_tokens,
                t.output_tokens,
                *n as i64
            ],
        )?;
    }
    tx.execute(
        "INSERT INTO attempt_usage_scan(attempt_id, state, sessions, detail)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(attempt_id) DO UPDATE SET state = excluded.state,
             sessions = excluded.sessions, detail = excluded.detail,
             scanned_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
        params![
            attempt_id,
            if s.known { "known" } else { "unknown" },
            s.sessions as i64,
            s.detail
        ],
    )?;
    tx.commit()?;
    Ok(())
}

fn scan_and_store(conn: &Connection, by_task: BTreeMap<i64, Vec<i64>>) -> Result<(usize, usize)> {
    if by_task.is_empty() {
        return Ok((0, 0));
    }
    let roots = project_roots(conn)?;
    let (mut scanned, mut known) = (0, 0);
    for (task, ids) in by_task {
        for (aid, s) in scan_task(conn, &roots, task, &ids)? {
            store(conn, aid, &s)?;
            scanned += 1;
            known += usize::from(s.known);
        }
    }
    Ok((scanned, known))
}

fn grace() -> Duration {
    std::env::var("SR_USAGE_GRACE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(DEFAULT_GRACE, Duration::from_millis)
}

/// Settled attempts with no usage row yet, settled at least `min_age` ago, grouped by task.
fn settled_unscanned(
    conn: &Connection,
    min_age: Duration,
    workspace: Option<i64>,
) -> Result<BTreeMap<i64, Vec<i64>>> {
    let cutoff = now_ms() - min_age.as_millis() as i64;
    let mut stmt = conn.prepare(
        "SELECT a.id, a.task_id, a.outcome, a.orca_state, a.liveness,
                (SELECT max(e.created_at) FROM task_event e WHERE e.attempt_id = a.id)
         FROM attempt a JOIN task t ON t.id = a.task_id
         WHERE (?1 IS NULL OR t.workspace_id = ?1)
           AND NOT EXISTS (SELECT 1 FROM attempt_usage_scan s WHERE s.attempt_id = a.id)",
    )?;
    let rows = stmt
        .query_map(params![workspace], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                AttemptFacts::from_columns(r, 2)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    for (aid, task, facts, last) in rows {
        let settled_at = last.as_deref().and_then(parse_ts).unwrap_or(0);
        if !facts.is_running() && settled_at <= cutoff {
            out.entry(task).or_default().push(aid);
        }
    }
    Ok(out)
}

/// Records usage for attempts that settled at least the grace period ago; returns how many.
pub fn record_settled(conn: &Connection) -> Result<usize> {
    let todo = settled_unscanned(conn, grace(), None)?;
    Ok(scan_and_store(conn, todo)?.0)
}

/// Rescans settled attempts in `workspace` (all with `None`) whose usage is unknown, not
/// collected or not yet recorded. Returns `(scanned, known)`.
pub fn backfill(conn: &Connection, workspace: Option<i64>) -> Result<(usize, usize)> {
    let mut todo = settled_unscanned(conn, Duration::ZERO, workspace)?;
    let mut stmt = conn.prepare(
        "SELECT a.id, a.task_id FROM attempt_usage_scan s
         JOIN attempt a ON a.id = s.attempt_id JOIN task t ON t.id = a.task_id
         WHERE s.state IN ('unknown', 'not_collected') AND (?1 IS NULL OR t.workspace_id = ?1)",
    )?;
    let rows = stmt
        .query_map(params![workspace], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (aid, task) in rows {
        todo.entry(task).or_default().push(aid);
    }
    scan_and_store(conn, todo)
}

// ---- reading ------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
pub struct ModelUsage {
    pub model: String,
    #[serde(flatten)]
    pub tokens: Tokens,
    pub messages: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AttemptUsage {
    /// `known`, `unknown`, `not_collected`, or `pending` (not scanned yet).
    pub state: String,
    pub detail: Option<String>,
    #[serde(flatten)]
    pub total: Tokens,
    pub weighted: f64,
    pub models: Vec<ModelUsage>,
}

impl AttemptUsage {
    pub fn is_known(&self) -> bool {
        self.state == "known"
    }

    /// The exact models that ran, most messages first, safe to print on one line.
    pub fn ran(&self) -> Option<String> {
        if !self.is_known() {
            return None;
        }
        let mut by_use: Vec<&ModelUsage> = self.models.iter().collect();
        by_use.sort_by(|a, b| b.messages.cmp(&a.messages).then(a.model.cmp(&b.model)));
        let names: Vec<String> = by_use
            .iter()
            .map(|m| crate::design::escape_inline(&m.model))
            .collect();
        (!names.is_empty()).then(|| names.join(", "))
    }

    pub fn describe(&self) -> String {
        match self.state.as_str() {
            "known" => tokens_line(&self.total),
            "pending" => "usage not recorded yet".to_owned(),
            "not_collected" => "usage not collected (sr stats --backfill)".to_owned(),
            _ => format!(
                "usage unknown ({})",
                self.detail.as_deref().unwrap_or("no transcript")
            ),
        }
    }
}

pub fn attempt_usage(conn: &Connection, attempt_id: i64) -> Result<AttemptUsage> {
    let scan: Option<(String, Option<String>)> =
        rusqlite::OptionalExtension::optional(conn.query_row(
            "SELECT state, detail FROM attempt_usage_scan WHERE attempt_id = ?1",
            params![attempt_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ))?;
    let (state, detail) = scan.unwrap_or_else(|| ("pending".into(), None));
    let mut stmt = conn.prepare_cached(
        "SELECT model, input_tokens, cache_write_tokens, cache_read_tokens, output_tokens, messages
         FROM attempt_usage WHERE attempt_id = ?1 ORDER BY model",
    )?;
    let models = stmt
        .query_map(params![attempt_id], |r| {
            Ok(ModelUsage {
                model: r.get(0)?,
                tokens: Tokens {
                    input_tokens: r.get(1)?,
                    cache_write_tokens: r.get(2)?,
                    cache_read_tokens: r.get(3)?,
                    output_tokens: r.get(4)?,
                },
                messages: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut total = Tokens::default();
    for m in &models {
        total.add(&m.tokens);
    }
    Ok(AttemptUsage {
        state,
        detail,
        weighted: total.weighted(),
        total,
        models,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_parse_to_epoch_millis() {
        assert_eq!(parse_ts("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_ts("1970-01-01T00:00:01.5Z"), Some(1500));
        assert_eq!(
            parse_ts("2026-11-23T17:50:26.642Z").unwrap()
                - parse_ts("2026-11-23T17:50:25.146Z").unwrap(),
            1496
        );
        assert_eq!(parse_ts("2000-03-01T00:00:00Z"), Some(951_868_800_000));
        assert_eq!(
            parse_ts("2026-11-23T00:00:00+00:00"),
            parse_ts("2026-11-23T00:00:00Z")
        );
        assert_eq!(parse_ts("2026-11-23"), None);
        assert_eq!(parse_ts("2026-13-01T00:00:00Z"), None);
        assert_eq!(parse_ts("2026-11-23T00:00:00+02:00"), None);
    }

    #[test]
    fn project_dir_names_replace_every_non_alphanumeric() {
        assert_eq!(
            project_dir_name("/Users/me/Devel/tools/coordinator/.claude/worktrees/t-95"),
            "-Users-me-Devel-tools-coordinator--claude-worktrees-t-95"
        );
        assert_eq!(project_dir_name("/a b/c_d.é"), "-a-b-c-d--");
    }

    fn line(id: &str, model: &str, ts: &str, inp: i64, cw: i64, cr: i64, out: i64) -> String {
        serde_json::json!({"type": "assistant", "timestamp": ts, "message": {
            "id": id, "model": model, "usage": {"input_tokens": inp,
            "cache_creation_input_tokens": cw, "cache_read_input_tokens": cr,
            "output_tokens": out}}})
        .to_string()
    }

    fn session(dir: &Path, name: &str, start: &str, lines: &[String]) -> PathBuf {
        let p = dir.join(format!("{name}.jsonl"));
        let mut text = format!(
            "{{\"type\":\"last-prompt\",\"sessionId\":\"{name}\"}}\n{{\"type\":\"user\",\"timestamp\":\"{start}\"}}\n"
        );
        for l in lines {
            text.push_str(l);
            text.push('\n');
        }
        std::fs::write(&p, text).unwrap();
        p
    }

    fn att(id: i64, start: &str, terminal: Option<&str>) -> AttemptRow {
        AttemptRow {
            id,
            start_ms: parse_ts(start).unwrap(),
            terminal: terminal.map(str::to_owned),
            dispatch: None,
        }
    }

    fn named(id: i64, start: &str, terminal: &str, dispatch: &str) -> AttemptRow {
        AttemptRow {
            dispatch: Some(dispatch.to_owned()),
            ..att(id, start, Some(terminal))
        }
    }

    /// A session whose first user message carries `content`, saying `out` output tokens.
    fn says(dir: &Path, name: &str, start: &str, content: Value, out: i64) {
        let text = format!(
            "{}\n{}\n{}\n",
            serde_json::json!({"type": "queue-operation", "timestamp": start}),
            serde_json::json!({"type": "user", "timestamp": start,
                "message": {"role": "user", "content": content}}),
            line(name, "m", start, 1, 1, 1, out),
        );
        std::fs::write(dir.join(format!("{name}.jsonl")), text).unwrap();
    }

    fn preamble(dispatch: &str) -> Value {
        Value::String(format!(
            "send --task-id t --dispatch-id {dispatch} --outcome"
        ))
    }

    fn outputs(root: &Path, wt: &str, attempts: &[AttemptRow]) -> Vec<Option<i64>> {
        let (sessions, dirs) = sessions(&[root.to_owned()], wt);
        let ids: Vec<i64> = attempts.iter().map(|a| a.id).collect();
        scan_attempts(attempts, &sessions, &dirs, wt, &ids)
            .into_iter()
            .map(|(_, s)| {
                s.known
                    .then(|| s.per_model.values().map(|(t, _)| t.output_tokens).sum())
            })
            .collect()
    }

    #[test]
    fn workers_that_start_together_are_told_apart_by_dispatch_id() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let d = root.join(project_dir_name("/w/t-1"));
        std::fs::create_dir_all(&d).unwrap();
        // By start time alone each attempt takes the other's session.
        says(&d, "v", "2026-11-23T10:00:00.900Z", preamble("ctx_v"), 4);
        let blocks = serde_json::json!([{"type": "text", "text": "intro"},
            {"type": "text", "text": "worker_done --dispatch-id ctx_c."}]);
        says(&d, "c", "2026-11-23T10:00:00.100Z", blocks, 9);
        let attempts = [
            named(1, "2026-11-23T10:00:00.000Z", "a", "ctx_v"),
            named(2, "2026-11-23T10:00:01.000Z", "b", "ctx_c"),
        ];
        assert_eq!(outputs(root, "/w/t-1", &attempts), [Some(4), Some(9)]);
    }

    #[test]
    fn a_named_session_goes_to_no_other_attempt_and_others_match_by_time() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let d = root.join(project_dir_name("/w/t-1"));
        std::fs::create_dir_all(&d).unwrap();
        says(&d, "mine", "2026-11-23T10:00:00.000Z", preamble("ctx_1"), 3);
        let plain = Value::String("no preamble".into());
        says(&d, "plain", "2026-11-23T11:00:00.000Z", plain, 5);
        says(
            &d,
            "other",
            "2026-11-23T12:00:00.000Z",
            preamble("ctx_x"),
            6,
        );
        let attempts = [
            named(1, "2026-11-23T10:10:00.000Z", "a", "ctx_1"),
            named(2, "2026-11-23T10:00:00.000Z", "b", "ctx_2"),
            named(3, "2026-11-23T11:00:00.000Z", "c", "ctx_3"),
            named(4, "2026-11-23T12:00:00.000Z", "d", "ctx_4"),
        ];
        assert_eq!(
            outputs(root, "/w/t-1", &attempts),
            [Some(3), None, Some(5), Some(6)]
        );
    }

    #[test]
    fn a_reused_terminal_still_splits_a_named_session() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let d = root.join(project_dir_name("/w/t-1"));
        std::fs::create_dir_all(&d).unwrap();
        says(&d, "s", "2026-11-23T10:00:00.000Z", preamble("ctx_1"), 3);
        let mut text = std::fs::read_to_string(d.join("s.jsonl")).unwrap();
        text.push_str(&line("fix", "m", "2026-11-23T11:00:10Z", 1, 1, 1, 7));
        std::fs::write(d.join("s.jsonl"), text).unwrap();
        let attempts = [
            named(1, "2026-11-23T10:00:00.000Z", "a", "ctx_1"),
            named(2, "2026-11-23T11:00:00.000Z", "a", "ctx_2"),
        ];
        assert_eq!(outputs(root, "/w/t-1", &attempts), [Some(3), Some(7)]);
    }

    #[test]
    fn counts_each_message_once_per_model_with_subagents() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        session(
            d,
            "s1",
            "2026-11-23T10:00:00.000Z",
            &[
                line(
                    "m1",
                    "claude-opus-5-5",
                    "2026-11-23T10:00:05Z",
                    2,
                    100,
                    1000,
                    10,
                ),
                line(
                    "m1",
                    "claude-opus-5-5",
                    "2026-11-23T10:00:06Z",
                    2,
                    100,
                    1000,
                    40,
                ),
                line(
                    "m2",
                    "claude-opus-5-5",
                    "2026-11-23T10:01:00Z",
                    1,
                    0,
                    2000,
                    5,
                ),
                line("syn", "<synthetic>", "2026-11-23T10:01:01Z", 9, 9, 9, 9),
                "{not json \"assistant\"".to_owned(),
            ],
        );
        std::fs::create_dir_all(d.join("s1/subagents")).unwrap();
        std::fs::write(
            d.join("s1/subagents/agent-a.jsonl"),
            line(
                "m3",
                "claude-haiku-5-5",
                "2026-11-23T10:02:00Z",
                3,
                30,
                300,
                7,
            ) + "\n",
        )
        .unwrap();
        let sessions = vec![Session {
            file: d.join("s1.jsonl"),
            start_ms: parse_ts("2026-11-23T10:00:00Z").unwrap(),
            dispatch: None,
        }];
        let attempts = [att(1, "2026-11-23T10:00:02.000Z", Some("term_a"))];
        let got = scan_attempts(&attempts, &sessions, &[d.to_owned()], "/wt", &[1]);
        let s = &got[0].1;
        assert!(s.known, "{s:?}");
        assert!(
            s.detail.contains("1 unreadable lines skipped"),
            "{}",
            s.detail
        );
        let opus = s.per_model["claude-opus-5-5"];
        assert_eq!(
            opus,
            (
                Tokens {
                    input_tokens: 3,
                    cache_write_tokens: 100,
                    cache_read_tokens: 3000,
                    output_tokens: 45
                },
                2
            )
        );
        assert_eq!(s.per_model["claude-haiku-5-5"].0.output_tokens, 7);
        assert!(!s.per_model.contains_key("<synthetic>"));
    }

    #[test]
    fn sessions_match_by_start_and_reused_terminals_split_by_window() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("projects");
        let wt = "/w/t-1";
        let d = root.join(project_dir_name(wt));
        std::fs::create_dir_all(&d).unwrap();
        session(
            &d,
            "builder",
            "2026-11-23T10:00:00.000Z",
            &[
                line(
                    "b1",
                    "claude-sonnet-5-5",
                    "2026-11-23T10:05:00Z",
                    1,
                    1,
                    1,
                    100,
                ),
                line(
                    "f1",
                    "claude-sonnet-5-5",
                    "2026-11-23T11:00:10Z",
                    1,
                    1,
                    1,
                    7,
                ),
            ],
        );
        session(
            &d,
            "reviewer",
            "2026-11-23T10:30:00.000Z",
            &[line(
                "r1",
                "claude-opus-5-5",
                "2026-11-23T10:31:00Z",
                1,
                1,
                1,
                50,
            )],
        );
        session(&d, "stray", "2026-11-23T09:00:00.000Z", &[]);
        let roots = dedup_existing(vec![root.clone(), root.join("../projects")]);
        assert_eq!(roots.len(), 1);
        let (sessions, dirs) = sessions(&roots, wt);
        assert_eq!(sessions.len(), 3);
        let attempts = [
            att(1, "2026-11-23T10:00:02.000Z", Some("term_b")),
            att(2, "2026-11-23T10:30:02.000Z", Some("term_r")),
            att(3, "2026-11-23T11:00:05.000Z", Some("term_b")),
            att(4, "2026-11-23T12:00:00.000Z", None),
        ];
        let got: HashMap<i64, Scan> = scan_attempts(&attempts, &sessions, &dirs, wt, &[1, 2, 3, 4])
            .into_iter()
            .collect();
        let out = |id: i64| -> i64 {
            got[&id]
                .per_model
                .values()
                .map(|(t, _)| t.output_tokens)
                .sum()
        };
        assert_eq!(
            out(1),
            100,
            "the builder's window ends before the fix round"
        );
        assert_eq!(out(2), 50);
        assert_eq!(
            out(3),
            7,
            "the fix round counts its part of the builder session"
        );
        assert!(!got[&4].known);
        assert!(
            got[&4].detail.contains("no Claude session"),
            "{}",
            got[&4].detail
        );

        let none = scan_attempts(&attempts, &[], &[], wt, &[1]);
        assert!(none[0].1.detail.contains("no Claude transcript directory"));
    }

    #[test]
    fn store_replaces_and_reads_back() {
        let conn = crate::db::open_memory().unwrap();
        conn.execute_batch(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
             INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');
             INSERT INTO task(workspace_id, title, kind) VALUES (1, 't', 'misc');
             INSERT INTO attempt(task_id, orca_dispatch_id) VALUES (1, 'd1');",
        )
        .unwrap();
        assert_eq!(attempt_usage(&conn, 1).unwrap().state, "pending");
        let mut per_model = BTreeMap::new();
        per_model.insert(
            "m".to_owned(),
            (
                Tokens {
                    input_tokens: 10,
                    cache_write_tokens: 100,
                    cache_read_tokens: 1000,
                    output_tokens: 2,
                },
                3,
            ),
        );
        let s = Scan {
            known: true,
            sessions: 1,
            detail: "f".into(),
            per_model,
        };
        store(&conn, 1, &s).unwrap();
        store(&conn, 1, &s).unwrap();
        let u = attempt_usage(&conn, 1).unwrap();
        assert!(u.is_known());
        assert_eq!(u.models.len(), 1);
        assert_eq!(u.weighted, 10.0 + 125.0 + 100.0 + 10.0);
        store(&conn, 1, &Scan::unknown("gone".into())).unwrap();
        let u = attempt_usage(&conn, 1).unwrap();
        assert_eq!((u.state.as_str(), u.models.len()), ("unknown", 0));
        assert_eq!(u.describe(), "usage unknown (gone)");
    }
}
