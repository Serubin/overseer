//! `sr stack push`: one approved plan, one atomic branch push, one PR per layer, one native
//! GitHub stack (T-149, section 8).
//!
//! usage: `sr stack show <name> --push-plan`, then `sr stack push <name> --sha <hex>`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, TransactionBehavior, params};
use serde_json::Value;

use crate::app::Ctx;
use crate::assemble::{self, Complete, LayerRow};
use crate::done::{DoneWhen, Gate, PushedLayer, StackPushed, gh_bin, gh_hosts, origin_gh_repo};
use crate::pipeline::{self, Stage};
use crate::stack::{self, Stack};
use crate::status::{self, Status};
use crate::{cleanup, decisions, flow, gate, git, sha256, store};

const SHA_MIN: usize = 12;
const MAX_TITLE_CHARS: usize = 256;
const MAX_BODY_BYTES: usize = 65_536;
/// The `gh stack` major version this was tested with (v0.1.0).
const TESTED_MAJOR: &str = "0";
const READ_SECS: u64 = 60;
const WRITE_SECS: u64 = 120;
const PUSH_SECS: u64 = 300;

// ---- the plan: pure -------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    First,
    /// An earlier assembly was pushed; its PRs exist and are not touched.
    Update {
        from: i64,
    },
}

/// What the earlier push gave a layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Previous {
    pub sha: String,
    pub pr: i64,
}

#[derive(Debug, Clone)]
pub struct LayerInput {
    pub position: i64,
    pub task: i64,
    pub branch: String,
    pub sha: String,
    pub base: String,
    /// The layer commit's whole message.
    pub message: String,
    pub previous: Option<Previous>,
}

#[derive(Debug, Clone)]
pub struct PlanInput {
    pub stack: String,
    pub stack_id: i64,
    pub assembly: i64,
    /// `host/owner/repo`.
    pub repo: String,
    pub trunk: String,
    pub kind: Kind,
    pub layers: Vec<LayerInput>,
}

#[derive(Debug, Clone)]
pub struct PlanLayer {
    pub position: i64,
    pub task: i64,
    pub branch: String,
    pub sha: String,
    pub base: String,
    /// Empty on an update, which never edits PR text.
    pub title: String,
    pub body: String,
    pub previous: Option<Previous>,
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub stack: String,
    pub assembly: i64,
    pub repo: String,
    pub trunk: String,
    pub kind: Kind,
    pub layers: Vec<PlanLayer>,
    /// The text the sha256 covers.
    pub text: String,
    pub sha256: String,
}

impl Plan {
    /// What `--push-plan` prints: the text, then its sha256.
    pub fn printed(&self) -> String {
        format!("{}sha256 {}\n", self.text, self.sha256)
    }
}

/// `(title, body)` of layer `k` of `n`: the commit's subject, and its body followed by the
/// layer line.
pub fn pr_text(message: &str, k: i64, n: usize, stack: &str) -> (String, String) {
    let msg = message.trim_end();
    let (first, rest) = msg.split_once('\n').unwrap_or((msg, ""));
    let body = rest.trim_start_matches('\n').trim_end();
    let line = format!("Layer {k} of {n} of stack {stack}");
    let body = if body.is_empty() {
        line
    } else {
        format!("{body}\n\n{line}")
    };
    (first.trim().to_owned(), body)
}

/// Characters that render as nothing or change how text reads: the format characters (Unicode
/// category Cf, tag characters included), private use, noncharacters, variation selectors and
/// the blank fillers.
fn invisible(c: char) -> bool {
    let u = c as u32;
    gate::is_hidden(c)
        || matches!(
            u,
            0x00AD
                | 0x034F
                | 0x0600..=0x0605
                | 0x06DD
                | 0x070F
                | 0x0890..=0x0891
                | 0x08E2
                | 0x115F..=0x1160
                | 0x17B4..=0x17B5
                | 0x180B..=0x180F
                | 0x2028..=0x2029
                | 0x2061..=0x2064
                | 0x206A..=0x206F
                | 0x3164
                | 0xE000..=0xF8FF
                | 0xFDD0..=0xFDEF
                | 0xFE00..=0xFE0F
                | 0xFFA0
                | 0xFFF9..=0xFFFB
                | 0x110BD
                | 0x110CD
                | 0x13430..=0x1343F
                | 0x1BCA0..=0x1BCA3
                | 0x1D173..=0x1D17A
                | 0xE0000..=0xE007F
                | 0xE0100..=0xE01EF
                | 0xF0000..=0x10FFFF
        )
        || u & 0xFFFE == 0xFFFE
}

fn forbidden(c: char, newline_ok: bool) -> bool {
    c == '\r' || (c.is_control() && c != '\t' && !(newline_ok && c == '\n')) || invisible(c)
}

/// Why `title` and `body` cannot be shown and posted as they are, if they cannot.
pub fn check_text(title: &str, body: &str) -> std::result::Result<(), String> {
    let chars = title.chars().count();
    if chars == 0 {
        return Err("the PR title (the commit's subject) is empty".to_owned());
    }
    if chars > MAX_TITLE_CHARS {
        return Err(format!(
            "the PR title is {chars} characters; the limit is {MAX_TITLE_CHARS}"
        ));
    }
    if let Some(c) = title.chars().find(|c| forbidden(*c, false)) {
        return Err(format!(
            "the PR title holds the control, carriage-return or invisible character U+{:04X}",
            c as u32
        ));
    }
    if body.len() > MAX_BODY_BYTES {
        return Err(format!(
            "the PR body is {} bytes; the limit is {MAX_BODY_BYTES}",
            body.len()
        ));
    }
    if let Some(c) = body.chars().find(|c| forbidden(*c, true)) {
        return Err(format!(
            "the PR body holds the control, carriage-return or invisible character U+{:04X}",
            c as u32
        ));
    }
    Ok(())
}

fn kind_label(kind: &Kind) -> String {
    match kind {
        Kind::First => "first push".to_owned(),
        Kind::Update { from } => format!("update of assembly {from}"),
    }
}

/// Builds the plan text and its sha256. Fails when a title or body could show differently from
/// what GitHub would get.
pub fn build_plan(input: &PlanInput) -> Result<Plan> {
    let n = input.layers.len();
    let mut layers = Vec::new();
    for l in &input.layers {
        let (title, body) = if input.kind == Kind::First {
            let (t, b) = pr_text(&l.message, l.position, n, &input.stack);
            if let Err(why) = check_text(&t, &b) {
                bail!(
                    "layer {} of {n} (T-{}): {why}, so it cannot be shown or posted as it is; \
                     give it a clean message with `sr stack assemble {} --lead-message \
                     T-{}=PATH` and plan again",
                    l.position,
                    l.task,
                    input.stack,
                    l.task
                );
            }
            (t, b)
        } else {
            (String::new(), String::new())
        };
        layers.push(PlanLayer {
            position: l.position,
            task: l.task,
            branch: l.branch.clone(),
            sha: l.sha.clone(),
            base: l.base.clone(),
            title,
            body,
            previous: l.previous.clone(),
        });
    }
    let mut t = String::new();
    let _ = writeln!(
        t,
        "sr push plan for stack {} (s{}), assembly {}",
        input.stack, input.stack_id, input.assembly
    );
    let _ = writeln!(
        t,
        "repo: {}   trunk: {}   kind: {}",
        input.repo,
        input.trunk,
        kind_label(&input.kind)
    );
    let _ = writeln!(t, "PRs open: ready (not draft)");
    for l in &layers {
        let _ = writeln!(t);
        let _ = writeln!(t, "layer {} of {n}: {}", l.position, l.branch);
        match &l.previous {
            Some(p) => {
                if p.sha == l.sha {
                    let _ = writeln!(t, "  commit: unchanged {}", l.sha);
                } else {
                    let _ = writeln!(t, "  commit: {} -> {}", p.sha, l.sha);
                }
                let _ = writeln!(t, "  PR base: {}", l.base);
                let _ = writeln!(
                    t,
                    "  PR: #{} (existing; title and body are not changed)",
                    p.pr
                );
            }
            None => {
                let _ = writeln!(t, "  commit: {}", l.sha);
                let _ = writeln!(t, "  PR base: {}", l.base);
                let _ = writeln!(t, "  title: {}", l.title);
                let _ = writeln!(t, "  body:");
                for line in l.body.split('\n') {
                    if line.is_empty() {
                        let _ = writeln!(t, "  |");
                    } else {
                        let _ = writeln!(t, "  | {line}");
                    }
                }
            }
        }
    }
    let sha256 = sha256::hex(t.as_bytes());
    Ok(Plan {
        stack: input.stack.clone(),
        assembly: input.assembly,
        repo: input.repo.clone(),
        trunk: input.trunk.clone(),
        kind: input.kind.clone(),
        layers,
        text: t,
        sha256,
    })
}

/// `--sha`, lowercased, when it is at least 12 hex characters of `plan_sha`.
pub fn check_sha(given: &str, plan_sha: &str) -> Result<String> {
    let sha = given.trim().to_ascii_lowercase();
    if sha.len() < SHA_MIN || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("--sha needs at least {SHA_MIN} hex characters of the push plan's sha256");
    }
    if !plan_sha.starts_with(&sha) {
        bail!(
            "--sha {sha} does not match the current push plan (sha256 {plan_sha}); the user has \
             not seen this text. Show `sr stack show <name> --push-plan` again"
        );
    }
    Ok(sha)
}

// ---- the repo and PR URLs: pure ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GhRepo {
    pub host: String,
    pub owner: String,
    pub name: String,
}

impl GhRepo {
    pub fn parse(s: &str) -> Result<GhRepo> {
        let parts: Vec<&str> = s.split('/').collect();
        match parts.as_slice() {
            [h, o, n] if !h.is_empty() && !o.is_empty() && !n.is_empty() => Ok(GhRepo {
                host: h.to_ascii_lowercase(),
                owner: (*o).to_owned(),
                name: (*n).to_owned(),
            }),
            _ => bail!("{s:?} is not host/owner/repo"),
        }
    }

    pub fn pr_url(&self, number: i64) -> String {
        format!(
            "https://{}/{}/{}/pull/{number}",
            self.host, self.owner, self.name
        )
    }

    fn slug(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }

    /// The PR number of `url`, when it is a pull request of this repo.
    pub fn pr_number(&self, url: &str) -> Option<i64> {
        let rest = url.trim().strip_prefix("https://")?;
        let mut it = rest.split('/');
        let (host, owner, name, pull, n) =
            (it.next()?, it.next()?, it.next()?, it.next()?, it.next()?);
        if it.next().is_some()
            || pull != "pull"
            || !host.eq_ignore_ascii_case(&self.host)
            || !owner.eq_ignore_ascii_case(&self.owner)
            || !name.eq_ignore_ascii_case(&self.name)
            || n.is_empty()
            || !n.bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        n.parse().ok().filter(|n| *n > 0)
    }
}

// ---- what origin holds: pure ------------------------------------------------------------------

/// What the push does, decided from what origin holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Case {
    /// Origin already has the approved shas: the git push is skipped.
    Rerun,
    First,
    /// `changes`: `(branch, new sha, previously pushed sha)` for the layers that moved.
    Update {
        changes: Vec<(String, String, String)>,
    },
}

/// The branches of an earlier push, as it recorded them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub shas: BTreeMap<String, String>,
}

fn or_absent(s: Option<&String>) -> &str {
    s.map_or("absent", String::as_str)
}

fn mismatch_lines(want: &[(&str, &str)], remote: &BTreeMap<String, String>) -> Vec<String> {
    want.iter()
        .filter(|(b, sha)| remote.get(*b).map(String::as_str) != Some(*sha))
        .map(|(b, sha)| {
            format!(
                "{b}: expected {sha}, origin has {}",
                or_absent(remote.get(*b))
            )
        })
        .collect()
}

/// Decides the push from `remote` (every branch under the stack's prefix), the approved layers
/// `(branch, sha)` bottom to top, whether this plan's row exists, whether any push of the
/// stack was recorded, and the latest earlier push. `Err` lists what stops it, one line each.
pub fn classify(
    remote: &BTreeMap<String, String>,
    layers: &[(String, String)],
    approved: bool,
    pushed_before: bool,
    previous: Option<&Recorded>,
) -> std::result::Result<Case, Vec<String>> {
    let want: Vec<(&str, &str)> = layers
        .iter()
        .map(|(b, s)| (b.as_str(), s.as_str()))
        .collect();
    if approved && mismatch_lines(&want, remote).is_empty() {
        return Ok(Case::Rerun);
    }
    let Some(prev) = previous else {
        if pushed_before {
            let mut lines = mismatch_lines(&want, remote);
            lines.push(
                "the branches were pushed before and no longer match the approved shas".to_owned(),
            );
            return Err(lines);
        }
        if remote.is_empty() {
            return Ok(Case::First);
        }
        return Err(remote
            .iter()
            .map(|(b, sha)| {
                format!(
                    "{b}: origin already has it at {sha}; someone else owns the name, or it is a \
                     partial state sr did not create"
                )
            })
            .collect());
    };
    let names: BTreeSet<&str> = layers.iter().map(|(b, _)| b.as_str()).collect();
    let before: BTreeSet<&str> = prev.shas.keys().map(String::as_str).collect();
    if names != before {
        return Err(vec![
            "the layer branches differ from the earlier push; layers are fixed after the push"
                .to_owned(),
        ]);
    }
    let old: Vec<(&str, &str)> = prev
        .shas
        .iter()
        .map(|(b, s)| (b.as_str(), s.as_str()))
        .collect();
    let mut lines = mismatch_lines(&old, remote);
    for (b, sha) in remote {
        if !prev.shas.contains_key(b) {
            lines.push(format!("{b}: expected absent, origin has {sha}"));
        }
    }
    if !lines.is_empty() {
        return Err(lines);
    }
    let changes = layers
        .iter()
        .filter(|(b, s)| prev.shas.get(b) != Some(s))
        .map(|(b, s)| (b.clone(), s.clone(), prev.shas[b].clone()))
        .collect();
    Ok(Case::Update { changes })
}

/// The `git push` arguments for `changes` `(branch, new sha, lease)`: a create-only lease when
/// the lease is `None`, else the sha sr pushed before.
pub fn push_args(changes: &[(String, String, Option<String>)]) -> Vec<String> {
    let mut out = Vec::new();
    for (branch, sha, lease) in changes {
        out.push(format!("{sha}:refs/heads/{branch}"));
        out.push(format!(
            "--force-with-lease=refs/heads/{branch}:{}",
            lease.as_deref().unwrap_or("")
        ));
    }
    out
}

// ---- PRs found on GitHub: pure ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingPr {
    pub number: i64,
    pub state: String,
    pub url: String,
    pub base: String,
    pub head_oid: String,
    pub title: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrAction {
    Reuse(ExistingPr),
    Create,
}

fn norm_body(s: &str) -> String {
    s.replace("\r\n", "\n").trim_end().to_owned()
}

/// Reuse an open PR that is exactly what the plan says; create one when there is none; stop on
/// any other PR for the branch, which sr never edits.
pub fn choose_pr(
    existing: &[ExistingPr],
    layer: &PlanLayer,
) -> std::result::Result<PrAction, String> {
    let mut first_bad = None;
    for p in existing {
        let same = p.state == "OPEN"
            && p.base == layer.base
            && p.head_oid.eq_ignore_ascii_case(&layer.sha)
            && p.title == layer.title
            && norm_body(&p.body) == norm_body(&layer.body);
        if same {
            return Ok(PrAction::Reuse(p.clone()));
        }
        first_bad.get_or_insert(p);
    }
    match first_bad {
        None => Ok(PrAction::Create),
        Some(p) => Err(format!(
            "{} ({}) already exists for {} but is not the approved PR (state {}, base {}, head \
             {}, title or body may differ); sr never edits or reopens a PR. Close or fix it by \
             hand, then rerun",
            format_args!("PR #{}", p.number),
            p.url,
            layer.branch,
            p.state,
            p.base,
            p.head_oid
        )),
    }
}

// ---- database -----------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PushRow {
    pub id: i64,
    pub assembly: i64,
    pub plan_sha256: String,
    pub pushed_at: Option<String>,
    pub shas: Option<BTreeMap<String, String>>,
    pub prs: Option<Vec<i64>>,
    pub gh_stack: Option<i64>,
}

impl PushRow {
    fn complete(&self) -> bool {
        self.pushed_at.is_some() && self.prs.is_some() && self.gh_stack.is_some()
    }
}

/// `stack_push` columns as stored: id, assembly, plan sha, pushed at, shas, PRs, stack number.
type RawRow = (
    i64,
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
);

/// Every push row of the stack, oldest assembly first.
pub fn push_rows(conn: &Connection, stack_id: i64) -> Result<Vec<PushRow>> {
    let raw: Vec<RawRow> = conn
        .prepare(
            "SELECT id, assembly, plan_sha256, branches_pushed_at, pushed_shas, pr_numbers,
                    gh_stack_number
             FROM stack_push WHERE stack_id = ?1 ORDER BY assembly, id",
        )?
        .query_map(params![stack_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    raw.into_iter()
        .map(
            |(id, assembly, plan_sha256, pushed_at, shas, prs, gh_stack)| {
                Ok(PushRow {
                    id,
                    assembly,
                    plan_sha256,
                    pushed_at,
                    shas: shas
                        .map(|s| serde_json::from_str(&s).context("reading pushed_shas"))
                        .transpose()?,
                    prs: prs
                        .map(|s| serde_json::from_str(&s).context("reading pr_numbers"))
                        .transpose()?,
                    gh_stack,
                })
            },
        )
        .collect()
}

/// `stack #N, PRs #a, #b` of the latest completed push, if there is one.
pub fn recorded_summary(conn: &Connection, stack: &Stack) -> Result<Option<String>> {
    Ok(push_rows(conn, stack.id)?
        .into_iter()
        .rev()
        .find(|r| r.complete())
        .map(|r| summary(&r)))
}

fn summary(r: &PushRow) -> String {
    let prs = r
        .prs
        .iter()
        .flatten()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "stack #{}, PRs {prs}",
        r.gh_stack.map_or_else(|| "?".to_owned(), |n| n.to_string())
    )
}

/// A layer member's gate once its stack is pushed: `None` for a task outside a stack, a fix
/// member, or a stack with no pushed layers.
pub(crate) fn member_gate(
    conn: &Connection,
    task: i64,
    repo: &Path,
    deadline: Option<Instant>,
) -> Result<Option<Gate>> {
    let Some(m) = stack::membership(conn, task)? else {
        return Ok(None);
    };
    if m.position.is_none() {
        return Ok(None);
    }
    let rows = push_rows(conn, m.stack.id)?;
    let Some(row) = rows.iter().rev().find(|r| r.pushed_at.is_some()) else {
        return Ok(None);
    };
    let Some(layer) = assemble::layers_of(conn, m.stack.id, row.assembly)?
        .into_iter()
        .find(|l| l.task == task)
    else {
        return Ok(None);
    };
    let pushed = row
        .shas
        .as_ref()
        .and_then(|s| s.get(&layer.branch))
        .cloned()
        .unwrap_or_else(|| layer.sha.clone());
    Ok(Some(Gate::stacked_member(repo, layer, &pushed, deadline)))
}

/// What a stack task's gate is built from: the stack's pushed layers, or why it has none.
pub(crate) enum StackGate {
    Ready(Box<Gate>),
    /// Something keeps the work and no gate can be built: done-when is not set.
    Keep(String),
    /// The latest assembly has no complete push; the text says so.
    NotPushed(String),
}

/// The layers of `stack`'s latest complete assembly as its complete push recorded them; `Err`
/// says why the stack has no such push.
pub(crate) fn stack_pushed(
    conn: &Connection,
    stack: &Stack,
) -> Result<std::result::Result<StackPushed, String>> {
    let never = || format!("stack {} was never pushed", stack.name);
    let Some(complete) =
        assemble::latest_complete(conn, stack.id)?.filter(|c| !c.layers.is_empty())
    else {
        return Ok(Err(never()));
    };
    let rows = push_rows(conn, stack.id)?;
    let Some(row) = rows
        .iter()
        .rev()
        .find(|r| r.assembly == complete.n && r.complete())
    else {
        return Ok(Err(if rows.iter().any(|r| r.pushed_at.is_some()) {
            format!(
                "stack {} has no complete push of its latest assembly ({})",
                stack.name, complete.n
            )
        } else {
            never()
        }));
    };
    let prs = row.prs.clone().unwrap_or_default();
    if prs.len() != complete.layers.len() {
        bail!(
            "the push of assembly {} recorded {} PR(s) for {} layer(s)",
            complete.n,
            prs.len(),
            complete.layers.len()
        );
    }
    let layers = complete
        .layers
        .iter()
        .zip(prs)
        .map(|(l, pr)| PushedLayer {
            position: l.position,
            branch: l.branch.clone(),
            sha: row
                .shas
                .as_ref()
                .and_then(|s| s.get(&l.branch))
                .cloned()
                .unwrap_or_else(|| l.sha.clone()),
            pr,
        })
        .collect();
    Ok(Ok(StackPushed {
        name: stack.name.clone(),
        prefix: format!("sr/stack/s{}-{}/", stack.id, stack.name),
        layers,
        gh_stack: row.gh_stack.unwrap_or_default(),
    }))
}

/// A stack task's gate: `None` for a task that is not a stack task.
pub(crate) fn stack_gate(
    conn: &Connection,
    task: i64,
    repo: &Path,
    deadline: Option<Instant>,
) -> Result<Option<StackGate>> {
    let Some(stack) = stack::of_carrier(conn, task)? else {
        return Ok(None);
    };
    let pushed = match stack_pushed(conn, &stack)? {
        Ok(p) => p,
        Err(why) => return Ok(Some(StackGate::NotPushed(why))),
    };
    let (done_when, has_remote): (Option<String>, bool) = conn.query_row(
        "SELECT r.done_when, r.remote IS NOT NULL FROM workspace w JOIN repo r ON r.id = w.repo_id
         WHERE w.id = ?1",
        params![stack.workspace_id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let Some(done_when) = done_when else {
        return Ok(Some(StackGate::Keep(format!(
            "done-when is not set for {}; {}",
            repo.display(),
            crate::done::SET_HINT
        ))));
    };
    Ok(Some(StackGate::Ready(Box::new(Gate::stack_task(
        repo,
        DoneWhen::parse(&done_when)?,
        &stack.trunk,
        has_remote,
        pushed,
        deadline,
    )))))
}

// ---- reading local state ----------------------------------------------------------------------

/// The message of commit `sha`, read without replace refs.
fn commit_message(repo: &Path, sha: &str) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["--no-replace-objects", "cat-file", "commit", sha])
        .output()
        .context("running git cat-file")?;
    if !out.status.success() {
        bail!(
            "git cat-file commit {sha} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    Ok(raw
        .split_once("\n\n")
        .map(|(_, m)| m.to_owned())
        .unwrap_or_default())
}

struct Loaded {
    complete: Complete,
    repo: GhRepo,
    plan: Plan,
    rows: Vec<PushRow>,
    stage: Option<Stage>,
}

/// A design stack's push closes its members and a pushed stack cannot be assembled again yet,
/// so it waits for every task to join and for a second layer.
fn refuse_incomplete_design(conn: &Connection, st: &Stack, complete: &Complete) -> Result<()> {
    if !st.is_design() || stack::is_pushed(conn, st.id)? {
        return Ok(());
    }
    let unjoined = crate::gate::load_facts(conn, st.carrier)?
        .design
        .map(|d| d.unjoined)
        .unwrap_or_default();
    if !unjoined.is_empty() {
        bail!(
            "stack {} is not complete, so it is not pushed: {}. `sr task advance T-{}` takes \
             them in as they finish; a push closes the members and a pushed stack cannot be \
             assembled again yet",
            st.name,
            unjoined
                .iter()
                .map(|(t, why)| format!("T-{t} {why}"))
                .collect::<Vec<_>>()
                .join("; "),
            st.carrier
        );
    }
    if complete.layers.len() < 2 {
        bail!(
            "stack {1} has one layer, which is not a stack yet; it is not pushed until a second \
             task has joined (`sr task advance T-{0}`). To ship the task alone, cancel the stack \
             task (`sr task cancel T-{0}`): the task then finishes as a task outside a stack does",
            st.carrier,
            st.name
        );
    }
    Ok(())
}

/// Resolves a pending assembly, then builds the plan for the latest complete one.
fn load(ctx: &mut Ctx, w: &stack::Where, st: &Stack, strict: bool) -> Result<Loaded> {
    match assemble::resolve_pending(&mut ctx.conn, &w.repo, st) {
        Ok(assemble::Pending::Nothing) => {}
        Ok(assemble::Pending::Adopted(n)) => errln!(
            "sr: assembly {n} of stack {} was interrupted; sr finished it with the shas it had \
             recorded",
            st.name
        ),
        Ok(assemble::Pending::Abandoned(text)) if strict => bail!(text),
        Ok(assemble::Pending::Abandoned(text)) => errln!("sr: warning: {text}"),
        Err(e) if strict => return Err(e),
        Err(e) => errln!(
            "sr: warning: a pending assembly of stack {} could not be resolved: {e:#}",
            st.name
        ),
    }
    let complete = assemble::latest_complete(&ctx.conn, st.id)?.filter(|c| !c.layers.is_empty());
    let Some(complete) = complete else {
        bail!(
            "stack {0} has no complete assembly; run `sr stack assemble {0}`",
            st.name
        );
    };
    refuse_incomplete_design(&ctx.conn, st, &complete)?;
    if git::origin_url(&w.repo).is_none() {
        bail!(
            "the repo has no origin remote; `sr stack push` pushes the layers to origin and opens \
             the PRs there"
        );
    }
    let repo_s = origin_gh_repo(&w.repo, Some(Instant::now() + Duration::from_secs(30)))
        .context("resolving origin for gh")?;
    let repo = GhRepo::parse(&repo_s)?;
    let rows = push_rows(&ctx.conn, st.id)?;
    let before = rows
        .iter()
        .rev()
        .find(|r| r.assembly < complete.n && r.pushed_at.is_some());
    let kind = before.map_or(Kind::First, |r| Kind::Update { from: r.assembly });
    let n = complete.layers.len();
    let mut layers = Vec::new();
    for (i, l) in complete.layers.iter().enumerate() {
        let base = if i == 0 {
            st.trunk.clone()
        } else {
            complete.layers[i - 1].branch.clone()
        };
        let previous = match before {
            None => None,
            Some(r) => {
                let sha = r.shas.as_ref().and_then(|s| s.get(&l.branch)).cloned();
                let pr = r.prs.as_ref().and_then(|p| p.get(i)).copied();
                match (sha, pr) {
                    (Some(sha), Some(pr)) if r.prs.as_ref().is_some_and(|p| p.len() == n) => {
                        Some(Previous { sha, pr })
                    }
                    _ => bail!(
                        "the push of assembly {} did not record layer {} (its branch and PR), so \
                         an update of it cannot be planned; layers are fixed after the push",
                        r.assembly,
                        l.position
                    ),
                }
            }
        };
        let message = if kind == Kind::First {
            commit_message(&w.repo, &l.sha)?
        } else {
            String::new()
        };
        layers.push(LayerInput {
            position: l.position,
            task: l.task,
            branch: l.branch.clone(),
            sha: l.sha.clone(),
            base,
            message,
            previous,
        });
    }
    let plan = build_plan(&PlanInput {
        stack: st.name.clone(),
        stack_id: st.id,
        assembly: complete.n,
        repo: repo_s,
        trunk: st.trunk.clone(),
        kind,
        layers,
    })?;
    let stage = pipeline::derive_stage(&pipeline::load(&ctx.conn, st.carrier)?);
    Ok(Loaded {
        complete,
        repo,
        plan,
        rows,
        stage,
    })
}

/// `sr stack show <name> --push-plan`: prints the plan and its sha256; writes nothing.
pub fn show_plan(ctx: &mut Ctx, name: &str, workspace: Option<&str>) -> Result<()> {
    let w = stack::locate(ctx, workspace)?;
    let st = stack::require_stack(&ctx.conn, w.ws, name)?;
    let loaded = load(ctx, &w, &st, false)?;
    if !matches!(
        loaded.stage,
        Some(Stage::Ready | Stage::Pushing | Stage::Pushed)
    ) {
        errln!(
            "sr: note: the stack task T-{} is at stage {}, so `sr stack push {name}` refuses \
             until the gate passes (`sr task show T-{}`)",
            st.carrier,
            loaded.stage.map_or("-", Stage::as_str),
            st.carrier
        );
    }
    outln!("{}", loaded.plan.printed().trim_end());
    // Outside the plan's sha256: it is for the user to read, not what the push does.
    for line in crate::check::push_lines(&ctx.conn, st.id)? {
        outln!("{line}");
    }
    Ok(())
}

// ---- gh and git calls ---------------------------------------------------------------------------

fn gh_run(dir: &Path, args: &[&str], env: &[(&str, &str)], secs: u64) -> Result<Output> {
    let mut cmd = Command::new(gh_bin());
    cmd.current_dir(dir)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    git::output_by(&mut cmd, Some(Instant::now() + Duration::from_secs(secs))).with_context(|| {
        format!(
            "running gh {}",
            args.iter().take(2).copied().collect::<Vec<_>>().join(" ")
        )
    })
}

fn text_of(out: &Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    if s.is_empty() {
        s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    }
    assemble::escape(&s)
}

fn gh_json(dir: &Path, args: &[&str]) -> Result<Value> {
    let out = gh_run(dir, args, &[], READ_SECS)?;
    if !out.status.success() {
        bail!("gh {} failed: {}", args.join(" "), text_of(&out));
    }
    serde_json::from_slice(&out.stdout)
        .with_context(|| format!("parsing the output of gh {}", args.join(" ")))
}

/// The version `gh extension list` shows for `github/gh-stack`; `None` when it is not installed.
fn gh_stack_version(dir: &Path) -> Result<Option<String>> {
    let out = gh_run(dir, &["extension", "list"], &[], READ_SECS)?;
    if !out.status.success() {
        bail!("gh extension list failed: {}", text_of(&out));
    }
    Ok(String::from_utf8_lossy(&out.stdout).lines().find_map(|l| {
        let toks: Vec<&str> = l.split_whitespace().collect();
        let i = toks.iter().position(|t| *t == "github/gh-stack")?;
        Some(toks.get(i + 1).copied().unwrap_or("").to_owned())
    }))
}

/// Every branch under `prefix` on origin, by name without `refs/heads/`.
fn ls_remote(repo: &Path, prefix: &str) -> Result<BTreeMap<String, String>> {
    ls_remote_by(repo, prefix, None)
}

/// `ls_remote` bounded by `deadline`, else by the usual read time.
pub(crate) fn ls_remote_by(
    repo: &Path,
    prefix: &str,
    deadline: Option<Instant>,
) -> Result<BTreeMap<String, String>> {
    let (ok, out, err) = git::run_by(
        repo,
        &["ls-remote", "origin", &format!("refs/heads/{prefix}*")],
        Some(deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(READ_SECS))),
    )?;
    if !ok {
        bail!("git ls-remote origin failed: {}", assemble::escape(&err));
    }
    Ok(out
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .filter_map(|(sha, r)| {
            let b = r.strip_prefix("refs/heads/")?;
            b.starts_with(prefix)
                .then(|| (b.to_owned(), sha.to_owned()))
        })
        .collect())
}

/// `git push` to origin as sr runs it (hooks off, no prompts, tags or submodules); `atomic`
/// makes the refs land together or not at all.
pub(crate) fn hardened_push(repo: &Path, atomic: bool, args: &[String]) -> Result<Output> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args([
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "push.followTags=false",
        "push",
    ]);
    if atomic {
        cmd.arg("--atomic");
    }
    cmd.args(["--porcelain", "--recurse-submodules=no"]);
    cmd.arg("origin").args(args).env("GIT_TERMINAL_PROMPT", "0");
    if std::env::var_os("GIT_SSH_COMMAND").is_none() {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    git::output_by(
        &mut cmd,
        Some(Instant::now() + Duration::from_secs(PUSH_SECS)),
    )
    .context("running git push")
}

/// The atomic push of the layers.
fn git_push(repo: &Path, args: &[String]) -> Result<()> {
    let out = hardened_push(repo, true, args)?;
    if !out.status.success() {
        bail!(
            "git push --atomic failed, so no layer branch was pushed or recorded: {}",
            assemble::escape(String::from_utf8_lossy(&out.stderr).trim())
        );
    }
    Ok(())
}

fn existing_prs(dir: &Path, repo: &GhRepo, branch: &str) -> Result<Vec<ExistingPr>> {
    let slug = format!("{}/{}", repo.host, repo.slug());
    let v = gh_json(
        dir,
        &[
            "pr",
            "list",
            &format!("--repo={slug}"),
            &format!("--head={branch}"),
            "--state=all",
            "--json=number,state,url,baseRefName,headRefOid,title,body,isCrossRepository",
            "--limit=20",
        ],
    )?;
    let list = v.as_array().context("gh pr list did not print a list")?;
    let s = |p: &Value, k: &str| p.get(k).and_then(Value::as_str).map(str::to_owned);
    Ok(list
        .iter()
        .filter(|p| p.get("isCrossRepository").and_then(Value::as_bool) == Some(false))
        .filter_map(|p| {
            Some(ExistingPr {
                number: p.get("number")?.as_i64()?,
                state: s(p, "state")?,
                url: s(p, "url")?,
                base: s(p, "baseRefName")?,
                head_oid: s(p, "headRefOid").unwrap_or_default(),
                title: s(p, "title").unwrap_or_default(),
                body: s(p, "body").unwrap_or_default(),
            })
        })
        .collect())
}

/// `gh pr create` with the approved text; returns the new PR's number.
fn create_pr(dir: &Path, repo: &GhRepo, l: &PlanLayer) -> Result<i64> {
    let mut file = tempfile::NamedTempFile::new().context("creating the PR body file")?;
    std::io::Write::write_all(&mut file, l.body.as_bytes()).context("writing the PR body file")?;
    let slug = format!("{}/{}", repo.host, repo.slug());
    let out = gh_run(
        dir,
        &[
            "pr",
            "create",
            &format!("--repo={slug}"),
            &format!("--head={}", l.branch),
            &format!("--base={}", l.base),
            &format!("--title={}", l.title),
            &format!("--body-file={}", file.path().display()),
        ],
        &[],
        WRITE_SECS,
    )?;
    if !out.status.success() {
        bail!(
            "gh pr create for layer {} ({}) failed: {}",
            l.position,
            l.branch,
            text_of(&out)
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let url = stdout
        .lines()
        .rev()
        .find(|x| !x.trim().is_empty())
        .unwrap_or("");
    repo.pr_number(url).with_context(|| {
        format!(
            "gh pr create for layer {} printed {:?}, which is not a pull request of {slug}; find \
             the PR with `gh pr list --head {}` and rerun",
            l.position,
            assemble::escape(url),
            l.branch
        )
    })
}

fn link(dir: &Path, repo: &GhRepo, trunk: &str, urls: &[String]) -> Result<()> {
    let slug = format!("{}/{}", repo.host, repo.slug());
    let mut args = vec!["stack", "link", "--remote", "origin", "--base", trunk];
    args.extend(urls.iter().map(String::as_str));
    let out = gh_run(dir, &args, &[("GH_REPO", &slug)], WRITE_SECS)?;
    if !out.status.success() {
        bail!(
            "gh stack link failed: {}; the PRs are open but not linked as one stack. Rerun `sr \
             stack push` with the same --sha",
            text_of(&out)
        );
    }
    Ok(())
}

/// Checks through the API that the PRs form one stack in order at the expected bases and heads;
/// returns the GitHub stack number.
fn verify(dir: &Path, repo: &GhRepo, layers: &[PlanLayer], prs: &[i64]) -> Result<i64> {
    let n = layers.len() as i64;
    let mut problems = Vec::new();
    let mut numbers = BTreeSet::new();
    for (l, pr) in layers.iter().zip(prs) {
        let endpoint = format!("repos/{}/pulls/{pr}", repo.slug());
        let v = gh_json(dir, &["api", "--hostname", &repo.host, &endpoint])?;
        let stack = v.get("stack").filter(|s| !s.is_null());
        let num = stack.and_then(|s| s.get("number")).and_then(Value::as_i64);
        let pos = stack
            .and_then(|s| s.get("position"))
            .and_then(Value::as_i64);
        let size = stack.and_then(|s| s.get("size")).and_then(Value::as_i64);
        let base = v.pointer("/base/ref").and_then(Value::as_str).unwrap_or("");
        let head = v.pointer("/head/sha").and_then(Value::as_str).unwrap_or("");
        let mut bad = Vec::new();
        if num.is_none() {
            bad.push("it is not in a stack".to_owned());
        }
        if pos != Some(l.position) || size != Some(n) {
            bad.push(format!(
                "stack position {}/{} instead of {}/{n}",
                pos.map_or("?".to_owned(), |p| p.to_string()),
                size.map_or("?".to_owned(), |p| p.to_string()),
                l.position
            ));
        }
        if base != l.base {
            bad.push(format!(
                "base {} instead of {}",
                assemble::escape(base),
                l.base
            ));
        }
        if !head.eq_ignore_ascii_case(&l.sha) {
            bad.push(format!(
                "head {} instead of {}",
                assemble::escape(head),
                l.sha
            ));
        }
        if let Some(num) = num {
            numbers.insert(num);
        }
        if !bad.is_empty() {
            problems.push(format!(
                "PR #{pr} (layer {}): {}",
                l.position,
                bad.join("; ")
            ));
        }
    }
    if numbers.len() > 1 {
        problems.push(format!("the PRs report different stacks: {numbers:?}"));
    }
    if !problems.is_empty() {
        bail!(
            "GitHub does not show the PRs as one stack as planned (nothing was undone):\n  - {}\n\
             Rerun `sr stack push` with the same --sha to link and check again",
            problems.join("\n  - ")
        );
    }
    numbers
        .into_iter()
        .next()
        .context("GitHub reported no stack number")
}

// ---- the command ------------------------------------------------------------------------------

/// Whether the member's work is what its layer was assembled from, so the layer may close it.
fn member_validated(conn: &Connection, repo: &Path, l: &LayerRow) -> Result<bool> {
    let t = flow::load_task(conn, l.task)?;
    if t.kind == "misc" {
        let facts = status::load_facts(conn, l.task)?;
        let ok = facts.attempts.last().is_some_and(|a| a.is_succeeded());
        let tip = t
            .branch
            .as_deref()
            .map(|b| stack::branch_tip(repo, b))
            .transpose()?
            .flatten();
        return Ok(ok && tip.as_deref() == Some(l.source_tip.as_str()));
    }
    Ok(flow::validated_head(conn, l.task)?.as_deref() == Some(l.source_tip.as_str()))
}

/// Records the branch push on the row and closes the layer members whose work the layers hold.
/// Returns `(closed, kept open)` member ids.
fn record_branches(
    ctx: &mut Ctx,
    st: &Stack,
    repo: &Path,
    row: &PushRow,
    complete: &Complete,
    close_members: bool,
    pushed: &str,
) -> Result<(Vec<i64>, Vec<i64>)> {
    let shas: BTreeMap<&str, &str> = complete
        .layers
        .iter()
        .map(|l| (l.branch.as_str(), l.sha.as_str()))
        .collect();
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE stack_push SET branches_pushed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                               pushed_shas = ?2
         WHERE id = ?1 AND branches_pushed_at IS NULL",
        params![row.id, serde_json::to_string(&shas)?],
    )?;
    if changed != 1 {
        bail!("the push row {} already records its branches", row.id);
    }
    store::add_event(
        &tx,
        st.carrier,
        None,
        "stack_branches_pushed",
        "sr",
        Some(&format!(
            "assembly {}: {} layer branch(es) on origin ({pushed})",
            complete.n,
            complete.layers.len()
        )),
        None,
    )?;
    let (mut closed, mut kept) = (Vec::new(), Vec::new());
    if close_members {
        for l in &complete.layers {
            if matches!(
                status::task_status(&tx, l.task)?,
                Status::Done | Status::Canceled
            ) {
                continue;
            }
            if member_validated(&tx, repo, l)? {
                store::add_event(
                    &tx,
                    l.task,
                    None,
                    "done",
                    "sr",
                    Some(&format!("stack: pushed in {} at {}", l.branch, l.sha)),
                    None,
                )?;
                closed.push(l.task);
            } else {
                kept.push(l.task);
            }
        }
    }
    tx.commit()?;
    Ok((closed, kept))
}

/// `sr stack push <name> --sha <hex>`.
pub fn push_cmd(
    ctx: &mut Ctx,
    name: &str,
    sha: &str,
    workspace: Option<&str>,
    despite_design_check: Option<&str>,
) -> Result<()> {
    stack::refuse_worker(ctx, "sr stack push")?;
    let w = stack::locate(ctx, workspace)?;
    let st = stack::require_stack(&ctx.conn, w.ws, name)?;
    ctx.ingest();
    let l = load(ctx, &w, &st, true)?;
    if stack::is_closed(&ctx.conn, &st)? {
        bail!(
            "stack {name} is closed (its stack task T-{} is done or canceled)",
            st.carrier
        );
    }
    if !matches!(l.stage, Some(Stage::Ready | Stage::Pushing | Stage::Pushed)) {
        bail!(
            "stack {name} is not ready to push: its stack task T-{c} is at stage {}; `sr task \
             show T-{c}` says what comes next",
            l.stage.map_or("-", Stage::as_str),
            c = st.carrier
        );
    }
    let plan = &l.plan;
    let n = l.complete.n;
    check_sha(sha, &plan.sha256)?;
    if let Some(r) = l
        .rows
        .iter()
        .find(|r| r.assembly == n && r.pushed_at.is_some() && r.plan_sha256 != plan.sha256)
    {
        bail!(
            "assembly {n} of stack {name} was already pushed under another plan (sha256 {}); \
             sr will not push it again under {}",
            r.plan_sha256,
            plan.sha256
        );
    }
    let approved = l
        .rows
        .iter()
        .find(|r| r.assembly == n && r.plan_sha256 == plan.sha256)
        .cloned();
    if let Some(r) = approved.as_ref().filter(|r| r.complete()) {
        let prs = r.prs.clone().unwrap_or_default();
        outln!(
            "already pushed: {} (assembly {n}); nothing to do",
            summary(r)
        );
        for p in prs {
            outln!("  {}", l.repo.pr_url(p));
        }
        return Ok(());
    }

    // The first push of a stack that completes a design waits for that design's check (D-37).
    let holds = if plan.kind == Kind::First && approved.is_none() {
        crate::check::push_holds(&ctx.conn, st.id)?
    } else {
        Vec::new()
    };
    let words = despite_design_check.map(str::trim);
    if words.is_some_and(|w| w.is_empty() || w.chars().count() > 2000) {
        bail!("--despite-design-check takes the user's words, 1 to 2000 characters");
    }
    if let Some((head, state)) = holds.first()
        && words.is_none()
    {
        bail!(
            "this stack completes design T-{head}, whose check is {}: nothing was pushed.\n  {}\n\
             To push anyway, only on the user's word: `--despite-design-check \"<their words>\"`",
            state.label(),
            state.lines(*head).join("\n  ")
        );
    }

    // Local layer refs: the push sends the recorded shas, but a moved ref means a write sr
    // did not make.
    for layer in &l.complete.layers {
        let tip = stack::branch_tip(&w.repo, &layer.branch)?;
        if tip.as_deref() != Some(layer.sha.as_str()) {
            bail!(
                "the layer ref {} is at {}, not the assembled {}; someone moved it. Nothing was \
                 pushed",
                layer.branch,
                tip.as_deref().unwrap_or("absent"),
                layer.sha
            );
        }
    }

    // The place: gh login, the Stacks API and the extension, before anything leaves.
    let host = l.repo.host.clone();
    let hosts = gh_hosts(Some(Instant::now() + Duration::from_secs(READ_SECS)))?;
    if !hosts.contains(&host) {
        bail!(
            "gh is not logged in to {host} (it knows {}); run `gh auth login --hostname {host}`",
            if hosts.is_empty() {
                "no host".to_owned()
            } else {
                hosts.join(", ")
            }
        );
    }
    let slug = l.repo.slug();
    let out = gh_run(
        &w.repo,
        &["api", "--hostname", &host, &format!("repos/{slug}/stacks")],
        &[],
        READ_SECS,
    )?;
    if !out.status.success() {
        let why = text_of(&out);
        if why.contains("404") || why.contains("Not Found") || why.contains("nnavailable") {
            bail!(
                "stacked pull requests are not available for {host}/{slug} ({why}); nothing was pushed"
            );
        }
        bail!(
            "could not ask GitHub whether stacked pull requests are available for {host}/{slug}: {why}"
        );
    }
    match gh_stack_version(&w.repo)? {
        None => bail!(
            "the gh-stack extension is not installed; run `gh extension install github/gh-stack` \
             and rerun. Nothing was pushed"
        ),
        Some(v) => {
            let major = v.trim_start_matches('v').split('.').next().unwrap_or("");
            if major != TESTED_MAJOR {
                errln!(
                    "sr: warning: gh-stack {v} is not a 0.x release, the version `sr stack push` \
                     was tested with; it only runs `gh stack link`"
                );
            }
        }
    }

    let prefix = format!("sr/stack/s{}-{}/", st.id, st.name);
    let remote = ls_remote(&w.repo, &prefix)?;
    let layers: Vec<(String, String)> = l
        .complete
        .layers
        .iter()
        .map(|x| (x.branch.clone(), x.sha.clone()))
        .collect();
    let before = l
        .rows
        .iter()
        .rev()
        .find(|r| r.assembly < n && r.pushed_at.is_some());
    let recorded = before.and_then(|r| r.shas.clone().map(|shas| Recorded { shas }));
    let pushed_before = l.rows.iter().any(|r| r.pushed_at.is_some());
    let case = match classify(
        &remote,
        &layers,
        approved.is_some(),
        pushed_before,
        recorded.as_ref(),
    ) {
        Ok(c) => c,
        Err(lines) => bail!(
            "origin is not in the state this push expects; nothing was written:\n  - {}",
            lines.join("\n  - ")
        ),
    };

    if let Some(words) = words {
        crate::check::record_override(&ctx.conn, st.carrier, &holds, words)?;
    }

    // Step 0: the intent row, before anything is pushed.
    let row = match approved {
        Some(r) => r,
        None => {
            let tx = ctx
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT INTO stack_push(stack_id, assembly, plan_sha256, approved_by)
                 VALUES (?1, ?2, ?3, 'coordinator')",
                params![st.id, n, plan.sha256],
            )?;
            let id = tx.last_insert_rowid();
            decisions::record_chat(&tx, st.carrier, "stack push");
            store::add_event(
                &tx,
                st.carrier,
                None,
                "stack_push_approved",
                "coordinator",
                Some(&format!("plan sha256 {}, assembly {n}", plan.sha256)),
                None,
            )?;
            tx.commit()?;
            PushRow {
                id,
                assembly: n,
                plan_sha256: plan.sha256.clone(),
                pushed_at: None,
                shas: None,
                prs: None,
                gh_stack: None,
            }
        }
    };

    // Step 1: the branches, atomically.
    if row.pushed_at.is_none() {
        let (args, how) = match &case {
            Case::Rerun => (
                Vec::new(),
                "already on origin at the approved shas".to_owned(),
            ),
            Case::First => (
                push_args(
                    &layers
                        .iter()
                        .map(|(b, s)| (b.clone(), s.clone(), None))
                        .collect::<Vec<_>>(),
                ),
                format!("created {} branch(es)", layers.len()),
            ),
            Case::Update { changes } => (
                push_args(
                    &changes
                        .iter()
                        .map(|(b, s, old)| (b.clone(), s.clone(), Some(old.clone())))
                        .collect::<Vec<_>>(),
                ),
                format!("{} of {} branch(es) replaced", changes.len(), layers.len()),
            ),
        };
        if !args.is_empty() {
            outln!("pushing stack {name} (assembly {n}): {how}");
            git_push(&w.repo, &args)?;
        }
        let (closed, kept) = record_branches(
            ctx,
            &st,
            &w.repo,
            &row,
            &l.complete,
            plan.kind == Kind::First,
            &how,
        )?;
        for t in &kept {
            outln!(
                "T-{t} stays open: its validated commit is not the one its layer was assembled \
                 from"
            );
        }
        close_and_clean(ctx, &closed);
        crate::watch::on_done(ctx, &closed);
    }

    // Steps 2 and 3: the PRs, bottom up, then the link (first push only).
    let urls_and_numbers: Vec<i64> = match &plan.kind {
        Kind::First => {
            let mut numbers = Vec::new();
            for layer in &plan.layers {
                let existing = existing_prs(&w.repo, &l.repo, &layer.branch)?;
                match choose_pr(&existing, layer).map_err(|e| anyhow!(e))? {
                    PrAction::Reuse(p) => {
                        outln!(
                            "layer {}: reusing PR #{} ({})",
                            layer.position,
                            p.number,
                            p.url
                        );
                        numbers.push(p.number);
                    }
                    PrAction::Create => {
                        let num = create_pr(&w.repo, &l.repo, layer)?;
                        store::add_event(
                            &ctx.conn,
                            st.carrier,
                            None,
                            "stack_pr_opened",
                            "sr",
                            Some(&format!(
                                "layer {}: PR #{num} {}",
                                layer.position,
                                l.repo.pr_url(num)
                            )),
                            None,
                        )?;
                        outln!(
                            "layer {}: opened PR #{num} ({})",
                            layer.position,
                            l.repo.pr_url(num)
                        );
                        numbers.push(num);
                    }
                }
            }
            let urls: Vec<String> = numbers.iter().map(|n| l.repo.pr_url(*n)).collect();
            link(&w.repo, &l.repo, &plan.trunk, &urls)?;
            numbers
        }
        Kind::Update { .. } => plan
            .layers
            .iter()
            .filter_map(|x| x.previous.as_ref().map(|p| p.pr))
            .collect(),
    };

    // Step 4: GitHub's own answer.
    let stack_number = verify(&w.repo, &l.repo, &plan.layers, &urls_and_numbers)?;

    // Step 5: record.
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE stack_push SET pr_numbers = ?2, gh_stack_number = ?3 WHERE id = ?1",
        params![
            row.id,
            serde_json::to_string(&urls_and_numbers)?,
            stack_number
        ],
    )?;
    for (layer, pr) in plan.layers.iter().zip(&urls_and_numbers) {
        tx.execute(
            "UPDATE task SET pr_url = ?2 WHERE id = ?1 AND pr_url IS NULL",
            params![layer.task, l.repo.pr_url(*pr)],
        )?;
    }
    store::add_event(
        &tx,
        st.carrier,
        None,
        "stack_pushed",
        "sr",
        Some(&format!(
            "assembly {n}: stack #{stack_number}, PRs {}",
            urls_and_numbers
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ")
        )),
        None,
    )?;
    tx.commit()?;
    outln!("stack {name} is pushed as GitHub stack #{stack_number} (assembly {n}):");
    for (layer, pr) in plan.layers.iter().zip(&urls_and_numbers) {
        outln!("  {} {}", layer.position, l.repo.pr_url(*pr));
    }
    Ok(())
}

/// Cleans up the members that the push closed. A failure never fails the push.
fn close_and_clean(ctx: &mut Ctx, closed: &[i64]) {
    if closed.is_empty() {
        return;
    }
    let fresh = ctx.sync(None);
    let scan = cleanup::ScanCell::default();
    for id in closed {
        outln!("T-{id} done (its work is in a pushed layer)");
        crate::rerun::remove_task_scratch(&ctx.conn, *id);
        let report = cleanup::run(
            &ctx.conn,
            &ctx.orca,
            *id,
            &cleanup::Options {
                keep_worktree: false,
                orca_state_fresh: fresh,
                worker_ended: false,
                rerun_workspace: None,
                deadline: None,
                to_stderr: false,
                expect_tip: None,
                scan: scan.clone(),
                remote_layers: false,
                stack_task: false,
            },
        );
        if !report.failed.is_empty() {
            errln!(
                "sr: warning: cleanup of T-{id} failed at {}; {}",
                report.failed.join(", "),
                report.next_step(&format!("sr task cleanup T-{id}"))
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(k: i64, msg: &str, prev: Option<(&str, i64)>) -> LayerInput {
        LayerInput {
            position: k,
            task: 10 + k,
            branch: format!("sr/stack/s1-s/{k}-t-{}", 10 + k),
            sha: format!("{k:0>40}"),
            base: if k == 1 {
                "main".to_owned()
            } else {
                format!("sr/stack/s1-s/{}-t-{}", k - 1, 9 + k)
            },
            message: msg.to_owned(),
            previous: prev.map(|(sha, pr)| Previous {
                sha: sha.to_owned(),
                pr,
            }),
        }
    }

    fn input() -> PlanInput {
        PlanInput {
            stack: "s".into(),
            stack_id: 1,
            assembly: 2,
            repo: "github.example/acme/widgets".into(),
            trunk: "main".into(),
            kind: Kind::First,
            layers: vec![
                layer(1, "Add one\n\nBecause.\n\nsr-task: T-11\n", None),
                layer(2, "Add two\n\nsr-task: T-12\n", None),
            ],
        }
    }

    #[test]
    fn plan_text_shows_every_layer_and_the_sha_covers_it() {
        let p = build_plan(&input()).unwrap();
        assert!(p.text.starts_with(
            "sr push plan for stack s (s1), assembly 2\nrepo: github.example/acme/widgets   trunk: \
             main   kind: first push\nPRs open: ready (not draft)\n\nlayer 1 of 2: sr/stack/s1-s/1-t-11\n"
        ));
        assert!(p.text.contains("  title: Add one\n  body:\n  | Because.\n  |\n  | sr-task: T-11\n  |\n  | Layer 1 of 2 of stack s\n"));
        assert!(p.text.contains("  PR base: sr/stack/s1-s/1-t-11\n"));
        assert_eq!(p.sha256, sha256::hex(p.text.as_bytes()));
        assert!(p.printed().ends_with(&format!("sha256 {}\n", p.sha256)));
        assert_eq!(build_plan(&input()).unwrap().sha256, p.sha256, "stable");
    }

    #[test]
    fn the_sha_changes_with_every_part_of_the_plan() {
        let base = build_plan(&input()).unwrap().sha256;
        let mut changed = Vec::new();
        let mut i = input();
        i.layers[0].message = "Add uno\n\nBecause.\n\nsr-task: T-11\n".into();
        changed.push(i);
        let mut i = input();
        i.layers[1].message = "Add two\n\nsr-task: T-13\n".into();
        changed.push(i);
        let mut i = input();
        i.layers[1].sha = "f".repeat(40);
        changed.push(i);
        let mut i = input();
        i.trunk = "develop".into();
        changed.push(i);
        let mut i = input();
        i.repo = "github.example/acme/other".into();
        changed.push(i);
        let mut i = input();
        i.kind = Kind::Update { from: 1 };
        for (k, l) in i.layers.iter_mut().enumerate() {
            l.previous = Some(Previous {
                sha: "a".repeat(40),
                pr: 100 + k as i64,
            });
        }
        changed.push(i);
        let mut i = input();
        i.assembly = 3;
        changed.push(i);
        for c in changed {
            assert_ne!(build_plan(&c).unwrap().sha256, base);
        }
    }

    #[test]
    fn an_update_plan_names_the_existing_prs_and_has_no_text() {
        let mut i = input();
        i.kind = Kind::Update { from: 1 };
        i.layers[0].previous = Some(Previous {
            sha: "a".repeat(40),
            pr: 101,
        });
        i.layers[1].previous = Some(Previous {
            sha: i.layers[1].sha.clone(),
            pr: 102,
        });
        i.layers[0].message = "bad \u{202e} text".into();
        let p = build_plan(&i).unwrap();
        assert!(p.text.contains("kind: update of assembly 1\n"));
        assert!(p.text.contains(&format!(
            "  commit: {} -> {}\n  PR base: main\n  PR: #101 (existing; title and body are not changed)\n",
            "a".repeat(40),
            "0".repeat(39) + "1"
        )));
        assert!(
            p.text
                .contains(&format!("  commit: unchanged {:0>40}\n", 2))
        );
        assert!(!p.text.contains("title:"));
    }

    #[test]
    fn pr_text_is_the_subject_and_the_body_with_the_layer_line() {
        assert_eq!(
            pr_text(
                "Subject\n\nBody one\n\nBody two\n\nsr-task: T-1\n",
                2,
                3,
                "s"
            ),
            (
                "Subject".to_owned(),
                "Body one\n\nBody two\n\nsr-task: T-1\n\nLayer 2 of 3 of stack s".to_owned()
            )
        );
        assert_eq!(
            pr_text("Only a subject\n", 1, 1, "s"),
            (
                "Only a subject".to_owned(),
                "Layer 1 of 1 of stack s".to_owned()
            )
        );
    }

    #[test]
    fn forbidden_characters_stop_the_plan() {
        for (what, msg) in [
            ("escape", "Title\n\nbody \u{1b}[31m red"),
            ("nul", "Title\n\nbody \u{0}"),
            ("carriage return", "Title\n\nbody\r\nmore"),
            ("bidi", "Title\n\nbody \u{202e}txt"),
            ("zero width", "Title\u{200b}\n\nbody"),
            ("c1", "Title\n\nbody \u{85} more"),
            ("line separator", "Title\n\nbody \u{2028} more"),
            ("tag character", "Title\n\nbody \u{E0041} more"),
            ("tag character in title", "Ti\u{E0041}tle\n\nbody"),
            ("soft hyphen", "Title\n\nbody \u{00AD} more"),
            ("invisible math", "Title\n\nbody \u{2062} more"),
            ("mongolian vowel separator", "Title\n\nbody \u{180E} more"),
            ("variation selector", "Title\n\nbody \u{FE0F} more"),
            (
                "variation selector supplement",
                "Title\n\nbody \u{E0100} more",
            ),
            ("hangul filler", "Title\n\nbody \u{3164} more"),
            ("private use", "Title\n\nbody \u{E000} more"),
            ("noncharacter", "Title\n\nbody \u{FFFF} more"),
            ("empty title", "\n\nbody"),
            ("long title", &format!("{}\n\nbody", "x".repeat(257))),
            ("long body", &format!("Title\n\n{}", "x".repeat(65_537))),
        ] {
            let mut i = input();
            i.layers[1].message = msg.to_owned();
            let e = build_plan(&i).unwrap_err().to_string();
            assert!(
                e.contains("layer 2 of 2 (T-12)") && e.contains("--lead-message T-12=PATH"),
                "{what}: {e}"
            );
        }
        // Tabs and newlines in the body are fine.
        let mut i = input();
        i.layers[1].message = "Title\twith tab\n\nbody\twith tab\nsecond line".to_owned();
        build_plan(&i).unwrap();
    }

    #[test]
    fn sha_must_be_twelve_hex_characters_of_the_plan() {
        let plan = "3f2a9c0b71d4aa".to_owned() + &"0".repeat(50);
        assert_eq!(check_sha("3F2A9C0B71D4", &plan).unwrap(), "3f2a9c0b71d4");
        assert!(check_sha("3f2a9c0b71d", &plan).is_err(), "short");
        assert!(check_sha("3f2a9c0b71dz", &plan).is_err(), "not hex");
        assert!(check_sha("000000000000", &plan).is_err(), "wrong");
    }

    #[test]
    fn pr_urls_must_belong_to_the_resolved_repo() {
        let r = GhRepo::parse("github.example/acme/widgets").unwrap();
        assert_eq!(
            r.pr_number("https://github.example/acme/widgets/pull/101"),
            Some(101)
        );
        assert_eq!(
            r.pr_number("https://GitHub.Example/Acme/Widgets/pull/7\n"),
            Some(7)
        );
        for bad in [
            "https://github.example/acme/other/pull/101",
            "https://evil.example/acme/widgets/pull/101",
            "http://github.example/acme/widgets/pull/101",
            "https://github.example/acme/widgets/issues/101",
            "https://github.example/acme/widgets/pull/101/files",
            "https://github.example/acme/widgets/pull/",
            "https://github.example/acme/widgets/pull/0",
            "https://github.example/acme/widgets/pull/1x",
            "created",
        ] {
            assert_eq!(r.pr_number(bad), None, "{bad}");
        }
        assert!(GhRepo::parse("acme/widgets").is_err());
    }

    fn remote(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(b, s)| ((*b).to_owned(), (*s).to_owned()))
            .collect()
    }

    fn layers2() -> Vec<(String, String)> {
        vec![("p/1".into(), "n1".into()), ("p/2".into(), "n2".into())]
    }

    #[test]
    fn origin_state_decides_first_push_rerun_and_update() {
        // First push: nothing on origin.
        assert_eq!(
            classify(&remote(&[]), &layers2(), false, false, None),
            Ok(Case::First)
        );
        // Rerun: the approved row exists and origin holds every approved sha.
        assert_eq!(
            classify(
                &remote(&[("p/1", "n1"), ("p/2", "n2")]),
                &layers2(),
                true,
                false,
                None
            ),
            Ok(Case::Rerun)
        );
        assert_eq!(
            classify(
                &remote(&[("p/1", "n1"), ("p/2", "n2")]),
                &layers2(),
                true,
                true,
                None
            ),
            Ok(Case::Rerun)
        );
        // The same state without an approved row is someone else's.
        let e = classify(
            &remote(&[("p/1", "n1"), ("p/2", "n2")]),
            &layers2(),
            false,
            false,
            None,
        )
        .unwrap_err();
        assert_eq!(e.len(), 2);
        assert!(e[0].contains("p/1") && e[0].contains("n1"));
        // Any branch under the prefix stops a first push, layer or not.
        let e = classify(&remote(&[("p/9", "zz")]), &layers2(), false, false, None).unwrap_err();
        assert!(e[0].contains("p/9") && e[0].contains("zz"));
        // Approved, but origin holds another sha for a layer: stop naming both.
        let e = classify(
            &remote(&[("p/1", "n1"), ("p/2", "other")]),
            &layers2(),
            true,
            false,
            None,
        )
        .unwrap_err();
        assert!(
            e.iter().any(|l| l.contains("p/2") && l.contains("other")),
            "{e:?}"
        );
        // Pushed before with no earlier push to update from, and origin no longer matches.
        assert!(classify(&remote(&[]), &layers2(), true, true, None).is_err());
    }

    #[test]
    fn an_update_needs_origin_at_the_recorded_shas_and_nothing_else() {
        let prev = Recorded {
            shas: remote(&[("p/1", "o1"), ("p/2", "o2")]),
        };
        let at_old = remote(&[("p/1", "o1"), ("p/2", "o2")]);
        assert_eq!(
            classify(&at_old, &layers2(), false, true, Some(&prev)),
            Ok(Case::Update {
                changes: vec![
                    ("p/1".into(), "n1".into(), "o1".into()),
                    ("p/2".into(), "n2".into(), "o2".into())
                ]
            })
        );
        // Unchanged layers are left out.
        let same2 = vec![
            ("p/1".to_owned(), "n1".to_owned()),
            ("p/2".to_owned(), "o2".to_owned()),
        ];
        assert_eq!(
            classify(&at_old, &same2, false, true, Some(&prev)),
            Ok(Case::Update {
                changes: vec![("p/1".into(), "n1".into(), "o1".into())]
            })
        );
        // Origin moved, a branch is missing, another branch exists, the layers differ.
        let e = classify(
            &remote(&[("p/1", "moved"), ("p/2", "o2")]),
            &layers2(),
            false,
            true,
            Some(&prev),
        )
        .unwrap_err();
        assert!(e[0].contains("p/1: expected o1, origin has moved"));
        let e = classify(
            &remote(&[("p/1", "o1")]),
            &layers2(),
            false,
            true,
            Some(&prev),
        )
        .unwrap_err();
        assert!(e[0].contains("p/2: expected o2, origin has absent"));
        let e = classify(
            &remote(&[("p/1", "o1"), ("p/2", "o2"), ("p/3", "x")]),
            &layers2(),
            false,
            true,
            Some(&prev),
        )
        .unwrap_err();
        assert!(e[0].contains("p/3"));
        let three = vec![
            ("p/1".to_owned(), "n1".to_owned()),
            ("p/2".to_owned(), "n2".to_owned()),
            ("p/3".to_owned(), "n3".to_owned()),
        ];
        assert!(classify(&at_old, &three, false, true, Some(&prev)).is_err());
        // The rerun of an update is checked first.
        assert_eq!(
            classify(
                &remote(&[("p/1", "n1"), ("p/2", "n2")]),
                &layers2(),
                true,
                true,
                Some(&prev)
            ),
            Ok(Case::Rerun)
        );
    }

    #[test]
    fn push_args_create_only_or_lease_at_the_pushed_sha() {
        let first = push_args(&[
            ("b/1".into(), "n1".into(), None),
            ("b/2".into(), "n2".into(), None),
        ]);
        assert_eq!(
            first,
            vec![
                "n1:refs/heads/b/1",
                "--force-with-lease=refs/heads/b/1:",
                "n2:refs/heads/b/2",
                "--force-with-lease=refs/heads/b/2:",
            ]
        );
        let update = push_args(&[("b/1".into(), "n1".into(), Some("o1".into()))]);
        assert_eq!(
            update,
            vec!["n1:refs/heads/b/1", "--force-with-lease=refs/heads/b/1:o1"]
        );
        assert!(
            first
                .iter()
                .chain(&update)
                .all(|a| !a.starts_with('+') && a != "--force")
        );
    }

    #[test]
    fn existing_prs_are_reused_only_when_they_are_the_approved_one() {
        let p = build_plan(&input()).unwrap();
        let l = &p.layers[0];
        let pr = |f: &dyn Fn(&mut ExistingPr)| {
            let mut e = ExistingPr {
                number: 5,
                state: "OPEN".into(),
                url: "https://github.example/acme/widgets/pull/5".into(),
                base: l.base.clone(),
                head_oid: l.sha.clone(),
                title: l.title.clone(),
                body: l.body.replace('\n', "\r\n"),
            };
            f(&mut e);
            e
        };
        assert_eq!(choose_pr(&[], l), Ok(PrAction::Create));
        assert!(matches!(choose_pr(&[pr(&|_| {})], l), Ok(PrAction::Reuse(e)) if e.number == 5));
        for (what, e) in [
            ("base", pr(&|e| e.base = "other".into())),
            ("head", pr(&|e| e.head_oid = "f".repeat(40))),
            ("title", pr(&|e| e.title = "Other".into())),
            ("body", pr(&|e| e.body = "other".into())),
            ("merged", pr(&|e| e.state = "MERGED".into())),
            ("closed", pr(&|e| e.state = "CLOSED".into())),
        ] {
            let err = choose_pr(&[e], l).unwrap_err();
            assert!(
                err.contains("PR #5") && err.contains("never edits"),
                "{what}: {err}"
            );
        }
    }
}
