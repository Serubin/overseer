//! The tool hooks that record the git worktrees a worker makes (D-61): `PreToolUse` snapshots the
//! repo's worktrees before a Bash call that runs `git worktree add`, `PostToolUse` and
//! `PostToolUseFailure` compare, and `PreToolUse` on `Agent` refuses subagent worktree isolation.
//! Everything in the command text is untrusted; it is read lexically and never run.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::{Deps, Env, Kind, MAX_STDIN, session_attempt, session_worktrees};
use crate::design::escape_inline;
use crate::extras::{self, OrcaPaths, Owned, Owners};
use crate::orca::Orca;
use crate::{config, db, git, ingest, store};

/// Probe rows older than this are dropped on the next probe.
const PROBE_TTL_SECS: i64 = 24 * 60 * 60;
const ORCA_BUDGET: Duration = Duration::from_secs(10);

/// What the tool hooks touch beyond the stop hook's dependencies.
pub struct ToolDeps<'a> {
    pub base: &'a Deps<'a>,
    /// Orca's worktree paths, read only when a new worktree needs ruling on.
    pub orca: &'a dyn Fn() -> OrcaPaths,
    pub home: Option<PathBuf>,
    /// Unix seconds.
    pub now: &'a dyn Fn() -> i64,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// `sr worker-hook pre-tool`: prints a deny decision for a subagent that asks for worktree
/// isolation, and otherwise nothing. It always exits 0; every failure lets the tool run.
pub fn pre_main() {
    let res = read_stdin()
        .and_then(|raw| with_process_deps(|d| pre_with(&raw, &super::Env::from_process(), d)));
    match res {
        Ok(Some(json)) => outln!("{json}"),
        Ok(None) => {}
        Err(e) => {
            crate::out::stderr_raw_line(format_args!("sr worker-hook: {e:#}; letting the tool run"))
        }
    }
}

/// `sr worker-hook post-tool`: records the worktrees a finished Bash call added. It prints
/// nothing and always exits 0.
pub fn post_main() {
    let res = read_stdin()
        .and_then(|raw| with_process_deps(|d| post_with(&raw, &super::Env::from_process(), d)));
    if let Err(e) = res {
        crate::out::stderr_raw_line(format_args!("sr worker-hook: {e:#}; nothing recorded"));
    }
}

fn read_stdin() -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    std::io::stdin()
        .take(MAX_STDIN + 1)
        .read_to_end(&mut raw)
        .context("reading hook input")?;
    Ok(raw)
}

fn with_process_deps<T>(f: impl FnOnce(&ToolDeps<'_>) -> Result<T>) -> Result<T> {
    let base = Deps {
        hooks_enabled: &|| Ok(config::load()?.hooks.enabled),
        open: &|| {
            let path = db::default_path()?;
            path.exists().then(|| db::open(&path)).transpose()
        },
        refresh: &|conn| ingest::ingest(conn, &Orca::from_env()).map(drop),
        toplevel: &|dir| git::toplevel(Path::new(dir)),
    };
    f(&ToolDeps {
        base: &base,
        orca: &|| extras::read_orca(&Orca::from_env(), Some(Instant::now() + ORCA_BUDGET)).0,
        home: std::env::var_os("HOME").map(PathBuf::from),
        now: &unix_now,
    })
}

// ---- the hook input -------------------------------------------------------------------------

struct ToolInput {
    tool: String,
    cwd: Option<String>,
    tool_use_id: Option<String>,
    command: Option<String>,
    isolation: Option<String>,
}

fn parse(raw: &[u8]) -> Result<ToolInput> {
    if raw.len() as u64 > MAX_STDIN {
        bail!("hook input is larger than {MAX_STDIN} bytes");
    }
    let v: Value = serde_json::from_slice(raw).context("hook input is not JSON")?;
    let text = |p: &str| v.pointer(p).and_then(Value::as_str).map(str::to_owned);
    Ok(ToolInput {
        tool: text("/tool_name").unwrap_or_default(),
        cwd: text("/cwd"),
        tool_use_id: text("/tool_use_id"),
        command: text("/tool_input/command"),
        isolation: text("/tool_input/isolation"),
    })
}

const ISOLATION_DENIED: &str = "sr does not allow subagent worktree isolation in a task. \
Make the worktree yourself with `git worktree add <path>` from a Bash call, and remove it with \
`git worktree remove <path>` once you no longer need it.";

/// The JSON a `PreToolUse` hook prints to deny the call.
fn deny(reason: &str) -> String {
    json!({"hookSpecificOutput": {
        "hookEventName": "PreToolUse",
        "permissionDecision": "deny",
        "permissionDecisionReason": reason,
    }})
    .to_string()
}

// ---- the two hooks --------------------------------------------------------------------------

/// The JSON a `PreToolUse` hook prints to deny the call, or `None` to let it run. Takes a
/// snapshot first when the call is a Bash command that runs `git worktree add`.
pub fn pre_with(raw: &[u8], env: &Env, deps: &ToolDeps<'_>) -> Result<Option<String>> {
    let input = parse(raw)?;
    if matches!(input.tool.as_str(), "Agent" | "Task") {
        if input.isolation.as_deref() == Some("worktree") && (deps.base.hooks_enabled)()? {
            return Ok(Some(deny(ISOLATION_DENIED)));
        }
        return Ok(None);
    }
    if let Some(reason) = forbidden_jj_call(&input, env, deps)? {
        return Ok(Some(deny(&reason)));
    }
    if let Some(reason) = rewritten_worker_done(&input, env, deps)? {
        return Ok(Some(deny(&reason)));
    }
    let Some(session) = session_for_adds(&input, env, deps, true)? else {
        return Ok(None);
    };
    let Some(id) = &input.tool_use_id else {
        return Ok(None);
    };
    let list = git::worktree_list(Path::new(&session.repo_path))?;
    let snapshot = json!({
        "cwd": input.cwd,
        "worktrees": list.iter().filter_map(|w| w.admin.clone()).collect::<Vec<_>>(),
        "branches": git::branch_tips(Path::new(&session.repo_path))?,
    });
    let now = (deps.now)();
    let conn = &session.conn;
    conn.execute(
        "DELETE FROM worktree_probe WHERE taken_at < ?1",
        params![now - PROBE_TTL_SECS],
    )?;
    conn.execute(
        "INSERT OR REPLACE INTO worktree_probe(attempt_id, tool_use_id, taken_at, snapshot)
         VALUES (?1, ?2, ?3, ?4)",
        params![session.attempt_id, id, now, snapshot.to_string()],
    )?;
    Ok(None)
}

/// Records what a Bash call that ran `git worktree add` added, if it passes every rule.
pub fn post_with(raw: &[u8], env: &Env, deps: &ToolDeps<'_>) -> Result<()> {
    let input = parse(raw)?;
    let Some(session) = session_for_adds(&input, env, deps, false)? else {
        return Ok(());
    };
    let Some(id) = &input.tool_use_id else {
        return Ok(());
    };
    let conn = &session.conn;
    let probe: Option<(i64, String)> = conn
        .query_row(
            "SELECT taken_at, snapshot FROM worktree_probe WHERE attempt_id = ?1 AND tool_use_id = ?2",
            params![session.attempt_id, id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((started, snapshot)) = probe else {
        return Ok(());
    };
    conn.execute(
        "DELETE FROM worktree_probe WHERE attempt_id = ?1 AND tool_use_id = ?2",
        params![session.attempt_id, id],
    )?;
    let snapshot: Value = serde_json::from_str(&snapshot).context("reading the snapshot")?;
    let before: BTreeSet<String> = snapshot["worktrees"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let branches_before: BTreeMap<String, String> =
        serde_json::from_value(snapshot["branches"].clone()).unwrap_or_default();
    let now = (deps.now)();
    let repo = Path::new(&session.repo_path);
    let common = git::git_common_dir(repo)?;
    let new: Vec<git::Worktree> = git::worktree_list(repo)?
        .into_iter()
        .filter(|w| w.admin.as_ref().is_some_and(|a| !before.contains(a)))
        .collect();
    if new.is_empty() {
        return Ok(());
    }
    let mut candidates = Vec::new();
    for w in new {
        let admin = w.admin.clone().unwrap_or_default();
        let Some(stamp) = git::creation_stamp(&common, &admin) else {
            continue;
        };
        if stamp.time < started || stamp.time > now {
            continue;
        }
        candidates.push((w, admin, stamp));
    }
    if candidates.is_empty() {
        return Ok(());
    }
    // The call's own timing is no proof: other actors' worktrees can appear in the same window.
    let owners = Owners::load(
        conn,
        &session.repo_path,
        (deps.orca)(),
        deps.home.as_deref(),
    )?;
    candidates.retain(|(w, ..)| !matches!(owners.owner(&w.path), Some(Owned::Theirs(_))));
    if candidates.is_empty() {
        return Ok(());
    }
    // The shell may have moved since the call began; its paths were relative to where it started.
    let started_in = snapshot["cwd"].as_str().or(input.cwd.as_deref());
    let adds = counted_adds(
        input.command.as_deref().unwrap_or_default(),
        started_in.map(Path::new),
        deps.home.as_deref(),
    );
    let literals: Vec<PathBuf> = adds
        .iter()
        .filter_map(|a| a.literal.as_deref().map(lenient))
        .collect();
    let slots = adds.len() - literals.len().min(adds.len());
    let paths = |list: &[(git::Worktree, String, git::Stamp)]| -> String {
        list.iter()
            .map(|(w, ..)| escape_inline(&w.path))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let event = |kind: &str, body: String| {
        let _ = store::add_event(
            conn,
            session.task_id,
            Some(session.attempt_id),
            kind,
            "sr",
            Some(&body),
            None,
        );
    };
    if candidates.len() > adds.len() {
        event(
            "extra_worktree_unattributed",
            format!(
                "{} new worktrees for {} `git worktree add` command(s), so none was recorded: {}",
                candidates.len(),
                adds.len(),
                paths(&candidates)
            ),
        );
        return Ok(());
    }
    let (matched, rest): (Vec<_>, Vec<_>) = candidates
        .into_iter()
        .partition(|(w, ..)| literals.contains(&lenient(Path::new(&w.path))));
    let (record, left) = if rest.len() <= slots {
        (matched.into_iter().chain(rest).collect(), Vec::new())
    } else {
        (matched, rest)
    };
    if !left.is_empty() {
        event(
            "extra_worktree_unattributed",
            format!(
                "not recorded, since none of the command's paths names it: {}",
                paths(&left)
            ),
        );
    }
    for (w, admin, stamp) in record {
        let branch_created = w
            .branch
            .as_ref()
            .is_some_and(|b| !branches_before.contains_key(b));
        let fresh = extras::insert(
            conn,
            &extras::New {
                task_id: session.task_id,
                attempt_id: session.attempt_id,
                repo_id: session.repo_id,
                path: &w.path,
                admin_id: &admin,
                stamp: &stamp.line,
                branch: w.branch.as_deref(),
                branch_created,
                head: w.head.as_deref(),
            },
        )?;
        if fresh {
            event(
                "extra_worktree_recorded",
                format!(
                    "{}{}",
                    escape_inline(&w.path),
                    w.branch
                        .as_deref()
                        .map(|b| format!(" on {}", escape_inline(b)))
                        .unwrap_or_default()
                ),
            );
        }
    }
    Ok(())
}

/// Why a Bash call may not run: it is a jj command that can change other tasks' work, and the
/// session's task is in jj mode `workers`. Every other call, and every other mode, passes.
fn forbidden_jj_call(input: &ToolInput, env: &Env, deps: &ToolDeps<'_>) -> Result<Option<String>> {
    let Some(command) = input.command.as_deref() else {
        return Ok(None);
    };
    if input.tool != "Bash" {
        return Ok(None);
    }
    let Some(named) = forbidden_jj(command) else {
        return Ok(None);
    };
    if !(deps.base.hooks_enabled)()? {
        return Ok(None);
    }
    let Some(handle) = env.handle.as_deref() else {
        return Ok(None);
    };
    let Some(conn) = (deps.base.open)()? else {
        return Ok(None);
    };
    let any_workers: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM repo WHERE jj = 'workers')",
        [],
        |r| r.get(0),
    )?;
    if !any_workers {
        return Ok(None);
    }
    let worktrees = session_worktrees(input.cwd.as_deref(), env, deps.base);
    let Some(tied) = session_attempt(&conn, handle, &worktrees)? else {
        return Ok(None);
    };
    if crate::jj::mode_of_task(&conn, tied.a.task_id)? != crate::jj::Mode::Workers {
        return Ok(None);
    }
    Ok(Some(format!(
        "sr denies `{named}`. In jj worker mode sr forbids this command. It can change other \
         tasks' work."
    )))
}

/// Why a builder or planner may not send `worker_done`: its branch was rewritten from another
/// checkout (jj mode `checkout`), or, for a builder in jj mode `workers`, sr could not pin its
/// work. A reviewer or validator is never held back here.
fn rewritten_worker_done(
    input: &ToolInput,
    env: &Env,
    deps: &ToolDeps<'_>,
) -> Result<Option<String>> {
    let Some(command) = input.command.as_deref() else {
        return Ok(None);
    };
    if input.tool != "Bash" || !runs_worker_done(command) || !(deps.base.hooks_enabled)()? {
        return Ok(None);
    }
    let Some(handle) = env.handle.as_deref() else {
        return Ok(None);
    };
    let Some(mut conn) = (deps.base.open)()? else {
        return Ok(None);
    };
    let any_jj: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM repo WHERE jj IN ('checkout', 'workers'))",
        [],
        |r| r.get(0),
    )?;
    if !any_jj {
        return Ok(None);
    }
    (deps.base.refresh)(&mut conn)?;
    let worktrees = session_worktrees(input.cwd.as_deref(), env, deps.base);
    let Some(tied) = session_attempt(&conn, handle, &worktrees)? else {
        return Ok(None);
    };
    if !matches!(tied.kind, Kind::Builder | Kind::Planner) {
        return Ok(None);
    }
    let task = tied.a.task_id;
    if crate::jj::mode_of_task(&conn, task)? == crate::jj::Mode::Workers {
        if tied.kind != Kind::Builder {
            return Ok(None);
        }
        return Ok(crate::jj::pin(&conn, task).err().map(|e| format!("{e:#}")));
    }
    Ok(crate::jj::rewritten(&conn, task)?.map(|rw| rw.worker_text()))
}

struct Session {
    conn: Connection,
    task_id: i64,
    attempt_id: i64,
    repo_id: i64,
    repo_path: String,
}

/// The attempt a Bash call that runs `git worktree add` belongs to. `None` for anything else,
/// and without opening the database for a command that adds nothing. `strict` demands that the
/// session run in the attempt's task worktree; the result event does not, because the shell may
/// have moved into the new worktree and the call's snapshot already proved the session.
fn session_for_adds(
    input: &ToolInput,
    env: &Env,
    deps: &ToolDeps<'_>,
    strict: bool,
) -> Result<Option<Session>> {
    if input.tool != "Bash" {
        return Ok(None);
    }
    let cwd = input.cwd.as_deref().map(Path::new);
    let Some(command) = input.command.as_deref() else {
        return Ok(None);
    };
    if counted_adds(command, cwd, deps.home.as_deref()).is_empty() || !(deps.base.hooks_enabled)()?
    {
        return Ok(None);
    }
    let Some(handle) = env.handle.as_deref() else {
        return Ok(None);
    };
    let Some(conn) = (deps.base.open)()? else {
        return Ok(None);
    };
    let (attempt_id, task_id) = if strict {
        let worktrees = session_worktrees(input.cwd.as_deref(), env, deps.base);
        let Some(tied) = session_attempt(&conn, handle, &worktrees)? else {
            return Ok(None);
        };
        (tied.a.id, tied.a.task_id)
    } else {
        let found: Option<(i64, i64)> = conn
            .query_row(
                "SELECT id, task_id FROM attempt WHERE terminal = ?1 ORDER BY id DESC LIMIT 1",
                params![handle],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some(found) = found else {
            return Ok(None);
        };
        found
    };
    let (repo_id, repo_path): (i64, String) = conn.query_row(
        "SELECT r.id, r.path FROM task t JOIN workspace w ON w.id = t.workspace_id
         JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
        params![task_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(Some(Session {
        task_id,
        attempt_id,
        conn,
        repo_id,
        repo_path,
    }))
}

// ---- reading a command ------------------------------------------------------------------------

/// A `git worktree add` a command runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Add {
    /// Where the command puts the worktree, when its text and the working directory say so.
    pub literal: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Word {
    text: String,
    /// No expansion can change it: no `$`, backtick, glob, brace or `~user`.
    literal: bool,
    /// It began with an unquoted `~`, which expands to `$HOME` alone or before a `/`.
    tilde: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sep {
    /// `;` or a newline.
    Seq,
    And,
    Or,
    Pipe,
    Background,
    Open,
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Word(Word),
    Sep(Sep),
}

#[derive(Default)]
struct Builder {
    text: String,
    literal: bool,
    started: bool,
    tilde: bool,
}

impl Builder {
    fn new() -> Self {
        Builder {
            literal: true,
            ..Builder::default()
        }
    }

    fn push(&mut self, c: char) {
        self.started = true;
        self.text.push(c);
    }

    fn finish(&mut self, out: &mut Vec<Tok>) {
        if self.started {
            let mut literal = self.literal;
            if self.tilde && !(self.text == "~" || self.text.starts_with("~/")) {
                literal = false;
            }
            out.push(Tok::Word(Word {
                text: std::mem::take(&mut self.text),
                literal,
                tilde: self.tilde,
            }));
        }
        *self = Builder::new();
    }
}

/// The index just past the `)` that closes the `(` at `open`, or the end of `cs`. Quotes inside
/// are skipped, so a `)` in one does not close it.
fn skip_parens(cs: &[char], open: usize) -> usize {
    let (mut depth, mut i) = (0usize, open);
    while i < cs.len() {
        match cs[i] {
            '\\' => i += 1,
            '\'' => {
                i += 1;
                while i < cs.len() && cs[i] != '\'' {
                    i += 1;
                }
            }
            '"' => {
                i += 1;
                while i < cs.len() && cs[i] != '"' {
                    if cs[i] == '\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    cs.len()
}

/// Splits shell text into words and separators. `None` when a quote is never closed. Command
/// substitutions, heredoc bodies and comments are folded into a word or dropped.
fn tokenize(src: &str) -> Option<Vec<Tok>> {
    let cs: Vec<char> = src.chars().collect();
    let n = cs.len();
    let mut out = Vec::new();
    let mut b = Builder::new();
    let mut heredocs: Vec<(String, bool)> = Vec::new();
    let mut i = 0;
    while i < n {
        let c = cs[i];
        let next = cs.get(i + 1).copied();
        match c {
            '\\' => match next {
                Some('\n') => i += 1,
                Some(x) => {
                    b.push(x);
                    i += 1;
                }
                None => {}
            },
            '\'' => {
                b.started = true;
                i += 1;
                while i < n && cs[i] != '\'' {
                    b.push(cs[i]);
                    i += 1;
                }
                if i >= n {
                    return None;
                }
            }
            '"' => {
                b.started = true;
                i += 1;
                loop {
                    let &d = cs.get(i)?;
                    match d {
                        '"' => break,
                        '\\' if matches!(cs.get(i + 1), Some('$' | '`' | '"' | '\\' | '\n')) => {
                            if cs[i + 1] != '\n' {
                                b.push(cs[i + 1]);
                            }
                            i += 1;
                        }
                        '$' if cs.get(i + 1) == Some(&'(') => {
                            let end = skip_parens(&cs, i + 1);
                            b.literal = false;
                            cs[i..end].iter().for_each(|&x| b.push(x));
                            i = end - 1;
                        }
                        '$' | '`' => {
                            b.literal = false;
                            b.push(d);
                        }
                        _ => b.push(d),
                    }
                    i += 1;
                }
            }
            '$' => {
                b.literal = false;
                b.push('$');
                match next {
                    Some('(') => {
                        let end = skip_parens(&cs, i + 1);
                        cs[i + 1..end].iter().for_each(|&x| b.push(x));
                        i = end - 1;
                    }
                    Some('{') => {
                        while i + 1 < n && cs[i + 1] != '}' {
                            i += 1;
                            b.push(cs[i]);
                        }
                        i += 1;
                    }
                    Some('\'') => {
                        i += 1;
                        while i + 1 < n && cs[i + 1] != '\'' {
                            i += 1;
                            if cs[i] == '\\' {
                                i += 1;
                            }
                        }
                        i += 1;
                    }
                    _ => {}
                }
            }
            '`' => {
                b.literal = false;
                b.push('`');
                i += 1;
                while i < n && cs[i] != '`' {
                    if cs[i] == '\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            ' ' | '\t' => b.finish(&mut out),
            '\n' => {
                b.finish(&mut out);
                out.push(Tok::Sep(Sep::Seq));
                for (delim, strip) in heredocs.drain(..) {
                    // The body runs to a line that is the delimiter; it never holds a command.
                    loop {
                        i += 1;
                        let start = i;
                        while i < n && cs[i] != '\n' {
                            i += 1;
                        }
                        let line: String = cs[start..i.min(n)].iter().collect();
                        let line = if strip {
                            line.trim_start_matches('\t')
                        } else {
                            &line
                        };
                        if line == delim || i >= n {
                            break;
                        }
                    }
                }
            }
            ';' => {
                b.finish(&mut out);
                out.push(Tok::Sep(Sep::Seq));
            }
            '&' => {
                let redirect = b.started && (b.text.ends_with('>') || b.text.ends_with('<'));
                if redirect || next == Some('>') {
                    b.push('&');
                } else if next == Some('&') {
                    b.finish(&mut out);
                    out.push(Tok::Sep(Sep::And));
                    i += 1;
                } else {
                    b.finish(&mut out);
                    out.push(Tok::Sep(Sep::Background));
                }
            }
            '|' => {
                b.finish(&mut out);
                match next {
                    Some('|') => {
                        out.push(Tok::Sep(Sep::Or));
                        i += 1;
                    }
                    Some('&') => {
                        out.push(Tok::Sep(Sep::Pipe));
                        i += 1;
                    }
                    _ => out.push(Tok::Sep(Sep::Pipe)),
                }
            }
            '(' => {
                b.finish(&mut out);
                out.push(Tok::Sep(Sep::Open));
            }
            ')' => {
                b.finish(&mut out);
                out.push(Tok::Sep(Sep::Close));
            }
            '<' if next == Some('(') => {
                let end = skip_parens(&cs, i + 1);
                b.literal = false;
                cs[i..end].iter().for_each(|&x| b.push(x));
                i = end - 1;
            }
            '<' if next == Some('<') && cs.get(i + 2) != Some(&'<') && !b.text.ends_with('<') => {
                b.finish(&mut out);
                i += 2;
                let strip = cs.get(i) == Some(&'-');
                if strip {
                    i += 1;
                }
                while matches!(cs.get(i), Some(' ' | '\t')) {
                    i += 1;
                }
                let mut delim = String::new();
                while let Some(&d) = cs.get(i) {
                    match d {
                        '\'' | '"' | '\\' => {}
                        ' ' | '\t' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>' => break,
                        _ => delim.push(d),
                    }
                    i += 1;
                }
                heredocs.push((delim, strip));
                continue;
            }
            '#' if !b.started => {
                while i < n && cs[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '*' | '?' | '[' | '{' => {
                b.literal = false;
                b.push(c);
            }
            '~' => {
                if !b.started {
                    b.tilde = true;
                }
                b.push(c);
            }
            _ => b.push(c),
        }
        i += 1;
    }
    b.finish(&mut out);
    Some(out)
}

/// `p` with `.` and `..` resolved lexically.
fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// `p` with its deepest existing ancestor made canonical, so a path that does not exist yet
/// still compares equal to the same path once it does.
fn lenient(p: &Path) -> PathBuf {
    let p = normalize(p);
    let mut tail = Vec::new();
    let mut cur = p.as_path();
    loop {
        if let Ok(c) = std::fs::canonicalize(cur) {
            return tail.iter().rev().fold(c, |acc, t| acc.join(t));
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name.to_owned());
                cur = parent;
            }
            _ => return p,
        }
    }
}

/// Where a literal word names, relative to `base`.
fn resolve(base: Option<&Path>, w: &Word, home: Option<&Path>) -> Option<PathBuf> {
    if !w.literal {
        return None;
    }
    let text = w.text.as_str();
    let joined = if w.tilde {
        let rest = text.strip_prefix('~')?.trim_start_matches('/');
        home?.join(rest)
    } else if Path::new(text).is_absolute() {
        PathBuf::from(text)
    } else {
        base?.join(text)
    };
    Some(normalize(&joined))
}

fn is_assignment(w: &Word) -> bool {
    let Some((name, _)) = w.text.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Whether `word` is a redirection (`>f`, `2>&1`, `>`), and if it needs the next word as its
/// target (it is the bare operator).
fn redirect(word: &str) -> Option<bool> {
    let rest = word.trim_start_matches(|c: char| c.is_ascii_digit() || c == '&');
    let rest = rest.strip_prefix(['<', '>'])?;
    Some(rest.trim_start_matches(['<', '>', '&', '|']).is_empty())
}

/// The `git worktree add` a simple command runs, with the directory it runs in. `None` for
/// anything else: only `git`, git's global options, then `worktree add` counts.
fn parse_add(words: &[Word], cwd: Option<&Path>, home: Option<&Path>) -> Option<Add> {
    let mut i = 0;
    while words
        .get(i)
        .is_some_and(|w| matches!(w.text.as_str(), "then" | "do" | "else" | "{" | "!"))
    {
        i += 1;
    }
    while words.get(i).is_some_and(is_assignment) {
        i += 1;
    }
    if words.get(i)?.text != "git" {
        return None;
    }
    i += 1;
    let mut dir: Option<PathBuf> = cwd.map(Path::to_owned);
    loop {
        let w = words.get(i)?;
        match w.text.as_str() {
            "-C" => {
                let d = words.get(i + 1)?;
                dir = dir
                    .as_deref()
                    .and_then(|b| resolve(Some(b), d, home))
                    .or_else(|| resolve(None, d, home));
                i += 2;
            }
            "-c" => i += 2,
            "--no-pager" | "--no-optional-locks" => i += 1,
            t if t.starts_with("--git-dir=") || t.starts_with("--work-tree=") => i += 1,
            _ => break,
        }
    }
    if words.get(i)?.text != "worktree" || words.get(i + 1)?.text != "add" {
        return None;
    }
    i += 2;
    let mut path = None;
    while let Some(w) = words.get(i) {
        let t = w.text.as_str();
        if t == "--" {
            path = words.get(i + 1);
            break;
        }
        if let Some(takes_target) = redirect(t) {
            i += if takes_target { 2 } else { 1 };
            continue;
        }
        match t {
            "-b" | "-B" | "--reason" => i += 2,
            _ if t.starts_with('-') && t.len() > 1 => i += 1,
            _ => {
                path = Some(w);
                break;
            }
        }
    }
    let path = path?;
    Some(Add {
        literal: resolve(dir.as_deref(), path, home),
    })
}

/// Whether `command` runs `orca orchestration send --type worker_done`. Read lexically, never run.
fn runs_worker_done(command: &str) -> bool {
    if !command.contains("worker_done") {
        return false;
    }
    let Some(toks) = tokenize(command) else {
        return false;
    };
    let sends = |words: &[&Word]| {
        let skip = words
            .iter()
            .take_while(|w| {
                matches!(w.text.as_str(), "then" | "do" | "else" | "{" | "!") || is_assignment(w)
            })
            .count();
        let words = &words[skip..];
        let Some(first) = words.first() else {
            return false;
        };
        // `orca`, a path to it, or a variable that holds it; `echo orchestration ...` is not.
        let base = first.text.rsplit('/').next().unwrap_or_default();
        if first.literal && !base.starts_with("orca") {
            return false;
        }
        let text: Vec<&str> = words.iter().map(|w| w.text.as_str()).collect();
        text.windows(2).any(|p| p == ["orchestration", "send"])
            && (text.windows(2).any(|p| p == ["--type", "worker_done"])
                || text.contains(&"--type=worker_done"))
    };
    let mut words: Vec<&Word> = Vec::new();
    for t in &toks {
        match t {
            Tok::Word(w) => words.push(w),
            Tok::Sep(_) => {
                if sends(&words) {
                    return true;
                }
                words.clear();
            }
        }
    }
    sends(&words)
}

/// jj's global options that take a value as the next word.
const JJ_VALUE_OPTIONS: [&str; 7] = [
    "-R",
    "--repository",
    "--at-op",
    "--at-operation",
    "--config",
    "--config-file",
    "--color",
];

/// The first two words of a jj command that sr forbids in `workers` mode, and what to call it.
const JJ_FORBIDDEN: [(&str, &str, &str); 8] = [
    ("op", "revert", "jj op revert"),
    ("op", "restore", "jj op restore"),
    ("op", "abandon", "jj op abandon"),
    ("workspace", "add", "jj workspace add"),
    ("workspace", "remove", "jj workspace remove"),
    ("workspace", "forget", "jj workspace forget"),
    ("workspace", "rename", "jj workspace rename"),
    ("git", "push", "jj git push"),
];

/// The forbidden jj command `command` runs, if any. Read lexically, never run. The first word of
/// a simple command must be `jj` (or a path to it, or a word that expands, such as `$JJ`).
fn forbidden_jj(command: &str) -> Option<&'static str> {
    if !command.contains("jj") && !command.contains(['$', '`']) {
        return None;
    }
    let toks = tokenize(command)?;
    let found = |words: &[&Word]| -> Option<&'static str> {
        let skip = words
            .iter()
            .take_while(|w| {
                matches!(w.text.as_str(), "then" | "do" | "else" | "{" | "!") || is_assignment(w)
            })
            .count();
        let (first, rest) = words[skip..].split_first()?;
        let base = first.text.rsplit('/').next().unwrap_or_default();
        if first.literal && base != "jj" {
            return None;
        }
        let mut positional: Vec<&str> = Vec::new();
        let mut cross_workspace = false;
        let mut args = rest.iter();
        while let Some(w) = args.next() {
            let t = w.text.as_str();
            if let Some(takes_target) = redirect(t) {
                if takes_target {
                    args.next();
                }
            } else if JJ_VALUE_OPTIONS.contains(&t) {
                args.next();
            } else if t == "--allow-cross-workspace" {
                cross_workspace = true;
            } else if !t.starts_with('-') || t == "-" {
                positional.push(t);
            }
        }
        if cross_workspace && positional.first() == Some(&"undo") {
            return Some("jj undo --allow-cross-workspace");
        }
        let a = match *positional.first()? {
            "operation" => "op",
            other => other,
        };
        let b = positional.get(1).copied().unwrap_or("");
        JJ_FORBIDDEN
            .iter()
            .find(|(x, y, _)| *x == a && *y == b)
            .map(|(.., name)| *name)
    };
    let mut words: Vec<&Word> = Vec::new();
    for t in &toks {
        match t {
            Tok::Word(w) => words.push(w),
            Tok::Sep(_) => {
                if let Some(name) = found(&words) {
                    return Some(name);
                }
                words.clear();
            }
        }
    }
    found(&words)
}

/// The directory a `cd` command moves to, `None` when it cannot be known.
fn cd_target(words: &[Word], cwd: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    let args: Vec<&Word> = words[1..]
        .iter()
        .skip_while(|w| w.text.starts_with('-') && w.text != "-" && w.text != "--")
        .filter(|w| w.text != "--")
        .collect();
    match args.as_slice() {
        [] => home.map(Path::to_owned),
        [w] if w.text != "-" => resolve(cwd, w, home),
        _ => None,
    }
}

/// The `git worktree add` commands in `command`, in order. `cwd` is the shell's directory when
/// the command starts. A `cd` that precedes an add in the same sequence moves it; a `cd` in a
/// pipeline, in the background or behind `||` leaves the directory unknown.
pub fn counted_adds(command: &str, cwd: Option<&Path>, home: Option<&Path>) -> Vec<Add> {
    let Some(toks) = tokenize(command) else {
        return Vec::new();
    };
    let mut adds = Vec::new();
    let mut dir: Option<PathBuf> = cwd.map(Path::to_owned);
    let mut stack: Vec<Option<PathBuf>> = Vec::new();
    let (mut words, mut before): (Vec<Word>, Sep) = (Vec::new(), Sep::Seq);
    let toks = toks.into_iter().map(Some).chain(std::iter::once(None));
    for t in toks {
        match t {
            Some(Tok::Word(w)) => words.push(w),
            other => {
                let after = match &other {
                    Some(Tok::Sep(s)) => *s,
                    _ => Sep::Seq,
                };
                if !words.is_empty() {
                    let skip = words
                        .iter()
                        .take_while(|w| {
                            matches!(w.text.as_str(), "then" | "do" | "else" | "{" | "!")
                        })
                        .count();
                    let cmd = &words[skip..];
                    if cmd.first().is_some_and(|w| w.text == "cd") {
                        let clean = !matches!(before, Sep::Or | Sep::Pipe | Sep::Background)
                            && !matches!(after, Sep::Pipe | Sep::Background);
                        dir = if clean {
                            cd_target(cmd, dir.as_deref(), home)
                        } else {
                            None
                        };
                    } else if cmd
                        .first()
                        .is_some_and(|w| matches!(w.text.as_str(), "pushd" | "popd"))
                    {
                        dir = None;
                    } else if let Some(a) = parse_add(&words, dir.as_deref(), home) {
                        adds.push(a);
                    }
                    words.clear();
                }
                match other {
                    Some(Tok::Sep(Sep::Open)) => stack.push(dir.clone()),
                    Some(Tok::Sep(Sep::Close)) => {
                        if let Some(saved) = stack.pop() {
                            dir = saved;
                        }
                    }
                    _ => {}
                }
                before = after;
            }
        }
    }
    adds
}

#[cfg(test)]
mod tests;
