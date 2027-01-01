//! `sr stack push`: one approved plan, one atomic branch push, one PR per layer, one native
//! GitHub stack (T-149, section 8).
//!
//! usage: `sr stack show <name> --push-plan`, then `sr stack push <name> --sha <hex>`.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde_json::Value;

use crate::app::Ctx;
use crate::assemble::{self, Complete, LayerRow};
use crate::done::{
    ApiPr, DoneWhen, Gate, PushedLayer, StackPushed, gh_bin, gh_hosts, origin_gh_repo,
};
use crate::pipeline::{self, Stage};
use crate::stack::{self, Stack};
use crate::status::{self, Status};
use crate::{cleanup, db, decisions, flow, gate, git, sha256, store};

const SHA_MIN: usize = 12;
const MAX_TITLE_CHARS: usize = 256;
const MAX_BODY_BYTES: usize = 65_536;
/// The `gh stack` major version this was tested with (v0.1.0).
const TESTED_MAJOR: &str = "0";
pub(crate) const READ_SECS: u64 = 60;
pub(crate) const WRITE_SECS: u64 = 120;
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

/// What the earlier push gave a layer. `pr` is `None` for a layer pushed as a branch only, in a
/// repo that refuses draft PRs, whose PR `sr stack ready` opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Previous {
    pub sha: String,
    pub pr: Option<i64>,
}

/// What a push does about PRs, as the plan says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opens {
    /// A by-hand stack: ready PRs.
    Ready,
    /// A design stack: draft PRs, no yes needed.
    Draft,
    /// A design stack in a repo that refuses drafts: branches only.
    NoneUntilReady,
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
    pub opens: Opens,
    /// PRs a push leaves ready because the repo refuses drafts: `(PR, branch)`.
    pub stays_ready: Vec<(i64, String)>,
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
    pub opens: Opens,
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
        let (title, body) = if l.previous.is_none() {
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
    let _ = writeln!(
        t,
        "PRs open: {}",
        match input.opens {
            Opens::Ready => "ready (not draft)",
            Opens::Draft => "draft",
            Opens::NoneUntilReady => "none until sr stack ready",
        }
    );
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
                match p.pr {
                    Some(pr) => {
                        let _ =
                            writeln!(t, "  PR: #{pr} (existing; title and body are not changed)");
                    }
                    None => {
                        let _ = writeln!(t, "  PR: none yet (opens at sr stack ready)");
                    }
                }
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
    if !input.stays_ready.is_empty() {
        let _ = writeln!(t);
        let _ = writeln!(
            t,
            "PRs that stay ready, because this repo refuses draft PRs and sr cannot turn them back:"
        );
        for (pr, branch) in &input.stays_ready {
            let _ = writeln!(t, "  #{pr} ({branch})");
        }
        let _ = writeln!(
            t,
            "The whole-design check has not passed on the commits this push sends. It updates \
             those PRs, opens none and marks none ready."
        );
    }
    let sha256 = sha256::hex(t.as_bytes());
    Ok(Plan {
        stack: input.stack.clone(),
        assembly: input.assembly,
        repo: input.repo.clone(),
        trunk: input.trunk.clone(),
        kind: input.kind.clone(),
        opens: input.opens,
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

    pub(crate) fn slug(&self) -> String {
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
    /// `changes`: `(branch, new sha, lease)` for the layers that moved; a layer on a branch
    /// origin does not have yet has no lease and is created.
    Update {
        changes: Vec<(String, String, Option<String>)>,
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
        .map(|(b, s)| (b.clone(), s.clone(), Some(prev.shas[b].clone())))
        .collect();
    Ok(Case::Update { changes })
}

/// [`classify`] for a design stack after its first push (D-43). `layers` are the open layers,
/// `prev` the latest pushed sha of every branch an earlier push recorded, `merged` the branches
/// whose PR is recorded merged and `accepted` the origin heads that are GitHub's rebase of the
/// recorded commit. Origin may hold a merged layer's branch at any sha, or not at all.
pub fn classify_design(
    remote: &BTreeMap<String, String>,
    layers: &[(String, String)],
    approved: bool,
    prev: &BTreeMap<String, String>,
    merged: &BTreeSet<String>,
    accepted: &BTreeMap<String, String>,
) -> std::result::Result<Case, Vec<String>> {
    let want: Vec<(&str, &str)> = layers
        .iter()
        .map(|(b, s)| (b.as_str(), s.as_str()))
        .collect();
    if approved && mismatch_lines(&want, remote).is_empty() {
        return Ok(Case::Rerun);
    }
    let mut lines = Vec::new();
    let mut changes = Vec::new();
    let mut new_below = false;
    for (b, sha) in layers {
        match (remote.get(b), prev.get(b)) {
            (Some(h), Some(rec)) if h == rec || accepted.get(b) == Some(h) => {
                if new_below {
                    lines.push(format!("{b}: an existing layer cannot sit above a new one"));
                }
                if h != sha {
                    changes.push((b.clone(), sha.clone(), Some(h.clone())));
                }
            }
            (Some(h), Some(rec)) => lines.push(format!(
                "{b}: expected {rec}, origin has {h}, which is not GitHub's rebase of it"
            )),
            (None, Some(rec)) => lines.push(format!(
                "{b}: expected {rec}, origin has absent; an open layer's branch is gone"
            )),
            (Some(h), None) => lines.push(format!(
                "{b}: origin already has it at {h}; someone else owns the name, or it is a \
                 partial state sr did not create"
            )),
            (None, None) => {
                new_below = true;
                changes.push((b.clone(), sha.clone(), None));
            }
        }
    }
    let ours: BTreeSet<&str> = layers.iter().map(|(b, _)| b.as_str()).collect();
    for (b, h) in remote {
        if !ours.contains(b.as_str()) && !prev.contains_key(b) {
            lines.push(format!("{b}: expected absent, origin has {h}"));
        }
    }
    for b in prev.keys() {
        if !ours.contains(b.as_str()) && !merged.contains(b) {
            lines.push(format!(
                "{b}: an earlier push made it, it is not in this assembly and its PR is not \
                 recorded merged"
            ));
        }
    }
    if lines.is_empty() {
        Ok(Case::Update { changes })
    } else {
        Err(lines)
    }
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
    /// A missing `isDraft` reads as not a draft.
    pub draft: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrAction {
    Reuse(ExistingPr),
    Create,
}

pub(crate) fn norm_body(s: &str) -> String {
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
    /// One entry per layer, bottom first: its PR, or `None` for a branch with no PR yet.
    pub prs: Option<Vec<Option<i64>>>,
    pub gh_stack: Option<i64>,
    pub completed_at: Option<String>,
    pub pr_mode: Option<String>,
}

impl PushRow {
    /// A push is complete once its row says so: a stack of one PR, or branches without PRs, has
    /// no GitHub stack number to tell by.
    pub(crate) fn complete(&self) -> bool {
        self.completed_at.is_some()
    }
}

/// `stack_push` columns as stored: id, assembly, plan sha, pushed at, shas, PRs, stack number,
/// completed at, PR mode.
type RawRow = (
    i64,
    i64,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<String>,
);

/// Every push row of the stack, oldest assembly first.
pub fn push_rows(conn: &Connection, stack_id: i64) -> Result<Vec<PushRow>> {
    let raw: Vec<RawRow> = conn
        .prepare(
            "SELECT id, assembly, plan_sha256, branches_pushed_at, pushed_shas, pr_numbers,
                    gh_stack_number, completed_at, pr_mode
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
                r.get(7)?,
                r.get(8)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    raw.into_iter()
        .map(
            |(id, assembly, plan_sha256, pushed_at, shas, prs, gh_stack, completed_at, pr_mode)| {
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
                    completed_at,
                    pr_mode,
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
        .flatten()
        .map(|n| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    let prs = if prs.is_empty() {
        "no PR open yet".to_owned()
    } else {
        format!("PRs {prs}")
    };
    match r.gh_stack {
        Some(n) => format!("stack #{n}, {prs}"),
        None => prs,
    }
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
    let landed_on = m.stack.is_design().then_some(m.stack.trunk.as_str());
    let stack_layers = stack_pushed(conn, &m.stack)?
        .map(|p| p.layers)
        .unwrap_or_default();
    Ok(Some(Gate::stacked_member(
        repo,
        layer,
        &pushed,
        stack_layers,
        landed_on,
        deadline,
    )))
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
    let rows = push_rows(conn, stack.id)?;
    // A design stack changes after its push: what it pushed is its latest complete push, not
    // an assembly nobody has pushed yet.
    let latest = if stack.is_design() {
        match rows.iter().rev().find(|r| r.complete()) {
            Some(r) => assemble::complete_n(conn, stack.id, r.assembly)?,
            None => None,
        }
    } else {
        None
    };
    let Some(complete) = latest
        .or(assemble::latest_complete(conn, stack.id)?)
        .filter(|c| !c.layers.is_empty())
    else {
        return Ok(Err(never()));
    };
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
    // A PR `sr stack ready` opened after the push is recorded apart from its row.
    let opened: BTreeMap<String, i64> = ready_opened(conn, stack.id)?.into_iter().collect();
    let merged = stack::merged_tasks(conn, stack.id)?;
    let layers = complete
        .layers
        .iter()
        .zip(prs)
        .map(|(l, pr)| PushedLayer {
            merged: merged.contains(&l.task),
            position: l.position,
            branch: l.branch.clone(),
            sha: row
                .shas
                .as_ref()
                .and_then(|s| s.get(&l.branch))
                .cloned()
                .unwrap_or_else(|| l.sha.clone()),
            pr: pr.or_else(|| opened.get(&l.branch).copied()),
        })
        .collect();
    Ok(Ok(StackPushed {
        name: stack.name.clone(),
        prefix: format!("sr/stack/s{}-{}/", stack.id, stack.name),
        layers,
        gh_stack: gh_stack_of(conn, stack.id)?,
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

// ---- a pushed design stack after its push ------------------------------------------------------

/// One layer as the stack's complete pushes and `sr stack ready` recorded it.
#[derive(Debug, Clone)]
struct RecLayer {
    task: i64,
    sha: String,
    pr: Option<i64>,
}

/// The PRs `sr stack ready` opened, `(branch, PR)`, oldest first.
fn ready_opened(conn: &Connection, stack_id: i64) -> Result<Vec<(String, i64)>> {
    Ok(conn
        .prepare("SELECT branch, pr_number FROM stack_ready_pr WHERE stack_id = ?1 ORDER BY id")?
        .query_map(params![stack_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// The latest pushed sha, task and PR of every layer branch the complete pushes recorded. A PR
/// is the newest one any push row or `sr stack ready` recorded; a later `None` never erases it.
fn recorded_layers(
    conn: &Connection,
    stack: &Stack,
    rows: &[PushRow],
) -> Result<BTreeMap<String, RecLayer>> {
    let mut out: BTreeMap<String, RecLayer> = BTreeMap::new();
    for r in rows.iter().filter(|r| r.complete()) {
        let layers = assemble::layers_of(conn, stack.id, r.assembly)?;
        let prs = r.prs.clone().unwrap_or_default();
        if prs.len() != layers.len() {
            bail!(
                "the push of assembly {} recorded {} PR(s) for {} layer(s)",
                r.assembly,
                prs.len(),
                layers.len()
            );
        }
        for (l, pr) in layers.iter().zip(prs) {
            let sha = r
                .shas
                .as_ref()
                .and_then(|s| s.get(&l.branch))
                .cloned()
                .unwrap_or_else(|| l.sha.clone());
            let pr = pr.or_else(|| out.get(&l.branch).and_then(|p| p.pr));
            out.insert(
                l.branch.clone(),
                RecLayer {
                    task: l.task,
                    sha,
                    pr,
                },
            );
        }
    }
    for (branch, pr) in ready_opened(conn, stack.id)? {
        if let Some(l) = out.get_mut(&branch) {
            l.pr = Some(pr);
        }
    }
    Ok(out)
}

/// The PR of every layer branch that has one: a complete push's or `sr stack ready`'s.
pub(crate) fn recorded_prs_by_branch(
    conn: &Connection,
    stack: &Stack,
    rows: &[PushRow],
) -> Result<BTreeMap<String, i64>> {
    Ok(recorded_layers(conn, stack, rows)?
        .into_iter()
        .filter_map(|(b, l)| l.pr.map(|pr| (b, pr)))
        .collect())
}

/// The latest pushed sha and PR of every layer branch the stack's complete pushes recorded.
fn recorded_by_branch(
    conn: &Connection,
    stack: &Stack,
    rows: &[PushRow],
) -> Result<BTreeMap<String, Previous>> {
    Ok(recorded_layers(conn, stack, rows)?
        .into_iter()
        .map(|(b, l)| {
            (
                b,
                Previous {
                    sha: l.sha,
                    pr: l.pr,
                },
            )
        })
        .collect())
}

/// Every PR a push row or `sr stack ready` recorded, oldest first, once each.
pub(crate) fn all_recorded_prs(conn: &Connection, stack_id: i64) -> Result<Vec<i64>> {
    let mut out: Vec<i64> = Vec::new();
    for row in push_rows(conn, stack_id)? {
        for pr in row.prs.iter().flatten().flatten() {
            if !out.contains(pr) {
                out.push(*pr);
            }
        }
    }
    for (_, pr) in ready_opened(conn, stack_id)? {
        if !out.contains(&pr) {
            out.push(pr);
        }
    }
    Ok(out)
}

/// The newest GitHub stack number a complete push or `sr stack ready` recorded.
pub(crate) fn gh_stack_of(conn: &Connection, stack_id: i64) -> Result<Option<i64>> {
    let pushed: Option<(String, i64)> = conn
        .query_row(
            "SELECT completed_at, gh_stack_number FROM stack_push
             WHERE stack_id = ?1 AND completed_at IS NOT NULL AND gh_stack_number IS NOT NULL
             ORDER BY completed_at DESC, id DESC LIMIT 1",
            params![stack_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let readied: Option<(String, i64)> = conn
        .query_row(
            "SELECT done_at, gh_stack_number FROM stack_ready
             WHERE stack_id = ?1 AND done_at IS NOT NULL AND gh_stack_number IS NOT NULL
             ORDER BY done_at DESC, id DESC LIMIT 1",
            params![stack_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match (pushed, readied) {
        (Some((pt, p)), Some((rt, r))) => Some(if rt >= pt { r } else { p }),
        (Some((_, n)), None) | (None, Some((_, n))) => Some(n),
        (None, None) => None,
    })
}

/// Whether the repo refused a draft PR for this stack: some push recorded no PR mode `none`.
pub(crate) fn drafts_refused(conn: &Connection, stack_id: i64) -> Result<bool> {
    Ok(drafts_refused_many(conn, &[stack_id])?.contains(&stack_id))
}

/// The stacks of `stack_ids` where a push found the repo refuses draft PRs.
pub(crate) fn drafts_refused_many(conn: &Connection, stack_ids: &[i64]) -> Result<HashSet<i64>> {
    let rows = db::by_id(
        conn,
        "SELECT stack_id FROM stack_push
         WHERE stack_id IN (SELECT value FROM json_each(?1)) AND pr_mode = 'none'",
        stack_ids,
        |_| Ok(()),
    )?;
    Ok(rows.into_keys().collect())
}

/// The latest pushed sha of every layer branch the stack's complete pushes recorded.
pub(crate) fn recorded_shas(conn: &Connection, st: &Stack) -> Result<BTreeMap<String, String>> {
    let rows = push_rows(conn, st.id)?;
    Ok(recorded_by_branch(conn, st, &rows)?
        .into_iter()
        .map(|(b, p)| (b, p.sha))
        .collect())
}

/// `(branch, sha)` of the layers of the stack's latest complete push, bottom to top, each at
/// the sha the stack's complete pushes last recorded for it. Empty before a complete push.
pub(crate) fn recorded_stack_layers(
    conn: &Connection,
    st: &Stack,
) -> Result<Vec<(String, String)>> {
    let rows = push_rows(conn, st.id)?;
    let Some(last) = rows.iter().rev().find(|r| r.complete()) else {
        return Ok(Vec::new());
    };
    let shas = recorded_shas(conn, st)?;
    Ok(assemble::layers_of(conn, st.id, last.assembly)?
        .into_iter()
        .map(|l| {
            let sha = shas.get(&l.branch).cloned().unwrap_or(l.sha);
            (l.branch, sha)
        })
        .collect())
}

/// Where GitHub says a merged layer PR landed, judged by its base branch alone.
#[derive(Debug, PartialEq, Eq)]
enum MergedBase {
    Trunk,
    /// The layer branch directly below `branch` in the latest push: what a one-step stack merge
    /// leaves on every PR but the lowest.
    LayerBelow(String),
    Elsewhere,
}

/// Classify the base of the merged PR from `branch`; only the exact name of the layer right
/// below it in `ordered` (bottom first) counts. Neither accepted case proves landing.
fn merged_base(base: &str, trunk: &str, ordered: &[(String, String)], branch: &str) -> MergedBase {
    if base == trunk {
        return MergedBase::Trunk;
    }
    match ordered.iter().position(|(b, _)| b == branch) {
        Some(i) if i >= 1 && ordered[i - 1].0 == base => {
            MergedBase::LayerBelow(ordered[i - 1].0.clone())
        }
        _ => MergedBase::Elsewhere,
    }
}

/// For each layer of `recorded_stack_layers`, whether its task has a `stack_merged` row: sr
/// recorded it merged after a git check of its sha, so it anchors the layers below it (D-51).
pub(crate) fn merged_layer_anchors(conn: &Connection, st: &Stack) -> Result<Vec<bool>> {
    let rows = push_rows(conn, st.id)?;
    let Some(last) = rows.iter().rev().find(|r| r.complete()) else {
        return Ok(Vec::new());
    };
    let merged = stack::merged_tasks(conn, st.id)?;
    Ok(assemble::layers_of(conn, st.id, last.assembly)?
        .iter()
        .map(|l| merged.contains(&l.task))
        .collect())
}

/// The PR of every task a complete push or `sr stack ready` opened one for; a later one wins.
pub(crate) fn recorded_prs_by_task(conn: &Connection, st: &Stack) -> Result<BTreeMap<i64, i64>> {
    let rows = push_rows(conn, st.id)?;
    Ok(recorded_layers(conn, st, &rows)?
        .into_values()
        .filter_map(|l| l.pr.map(|pr| (l.task, pr)))
        .collect())
}

/// What reading a pushed design stack's PRs on GitHub found.
pub(crate) struct Sync {
    /// GitHub's list for the stack, bottom first; each recorded PR when no stack is recorded.
    pub prs: Vec<ApiPr>,
    /// The GitHub stack number the list came from, if one is recorded.
    pub stack_number: Option<i64>,
    /// `(task, PR)` whose merge this read recorded.
    pub recorded: Vec<(i64, i64)>,
    /// Why nothing may be assembled or pushed.
    pub stops: Vec<String>,
    /// PRs closed without merging, which need the user.
    pub closed_unmerged: Vec<i64>,
}

/// Reads the PRs of the latest complete push of design stack `st`, with one Stacks API call when
/// a GitHub stack is recorded and one pulls API call per PR otherwise, and records each merge
/// GitHub reports whose work is on the fetched trunk (D-43). `None` for any other stack, or
/// before a push completed. A failed read is an error: nothing may go on without knowing what
/// merged.
pub(crate) fn sync_merged(conn: &Connection, repo: &Path, st: &Stack) -> Result<Option<Sync>> {
    if !st.is_design() {
        return Ok(None);
    }
    let rows = push_rows(conn, st.id)?;
    if !rows.iter().any(|r| r.complete()) {
        return Ok(None);
    }
    let gh_stack = gh_stack_of(conn, st.id)?;
    let mut task_of: BTreeMap<i64, (i64, String, String)> = BTreeMap::new();
    for (branch, l) in recorded_layers(conn, st, &rows)? {
        if let Some(pr) = l.pr {
            task_of.insert(pr, (l.task, branch, l.sha));
        }
    }
    let repo_s = origin_gh_repo(repo, Some(Instant::now() + Duration::from_secs(30)))
        .context("resolving origin for gh")?;
    let gh = GhRepo::parse(&repo_s)?;
    let prs = match gh_stack {
        Some(n) => match crate::done::read_stack_api(repo, &gh, n, None) {
            Ok(p) => p,
            Err(crate::done::StackApiError::Gone(w)) => bail!(
                "GitHub stack #{n} is gone ({w}), so sr cannot tell which PRs merged; nothing \
                 was changed"
            ),
            Err(crate::done::StackApiError::Failed(w)) => bail!(
                "could not read GitHub stack #{n}: {w}; sr cannot tell which PRs merged, so \
                 nothing was changed. Rerun when GitHub answers"
            ),
        },
        None => {
            let numbers: Vec<i64> = task_of.keys().copied().collect();
            match crate::done::read_each_pr(repo, &gh, &numbers, None) {
                Ok(p) => p,
                Err(
                    crate::done::StackApiError::Gone(w) | crate::done::StackApiError::Failed(w),
                ) => {
                    bail!(
                        "could not read the PRs of stack {}: {w}; sr cannot tell which PRs \
                         merged, so nothing was changed. Rerun when GitHub answers",
                        st.name
                    )
                }
            }
        }
    };
    let where_ = gh_stack.map_or_else(
        || "the PRs read from GitHub".to_owned(),
        |n| format!("GitHub stack #{n}"),
    );
    let mut out = Sync {
        prs,
        stack_number: gh_stack,
        recorded: Vec::new(),
        stops: Vec::new(),
        closed_unmerged: Vec::new(),
    };
    let has_origin = flow::load_task(conn, st.carrier)?.remote.is_some();
    let mut trunk_fetched = false;
    let ordered = recorded_stack_layers(conn, st)?;
    let anchors = merged_layer_anchors(conn, st)?;
    let mut verdicts: Option<Vec<Option<String>>> = None;
    let mut to_record: Vec<(i64, i64, String, String)> = Vec::new();
    for (pr, (task, branch, sha)) in &task_of {
        if stack::merged_pr(conn, st.id, *task)?.is_some() {
            continue;
        }
        let Some(p) = out.prs.iter().find(|p| p.number == *pr).cloned() else {
            out.stops
                .push(format!("PR #{pr} of {branch} is not in {where_}"));
            continue;
        };
        if p.head_ref != *branch {
            out.stops.push(format!(
                "PR #{pr} is from {}, not {branch}",
                assemble::escape(&p.head_ref)
            ));
            continue;
        }
        if p.open {
            continue;
        }
        if !p.merged {
            out.closed_unmerged.push(*pr);
            out.stops.push(format!(
                "PR #{pr} ({branch}) was closed without merging; that needs the user, and sr \
                 never reopens or closes a PR"
            ));
            continue;
        }
        let base = merged_base(&p.base_ref, &st.trunk, &ordered, branch);
        if base == MergedBase::Elsewhere {
            out.stops.push(format!(
                "PR #{pr} ({branch}) merged into {}, not the trunk {}, so its work is not on \
                 the trunk",
                assemble::escape(&p.base_ref),
                st.trunk
            ));
            continue;
        }
        if !trunk_fetched {
            assemble::trunk_commit(repo, st, has_origin)?;
            trunk_fetched = true;
        }
        let tracking = format!("refs/remotes/origin/{}", st.trunk);
        if verdicts.is_none() {
            let shas: Vec<String> = ordered.iter().map(|(_, s)| s.clone()).collect();
            verdicts = Some(crate::cleanup::unlanded_stack(
                repo, &tracking, &shas, &anchors,
            )?);
        }
        let verdict = match (ordered.iter().position(|(b, _)| b == branch), &verdicts) {
            (Some(i), Some(v)) => v[i].clone(),
            _ => crate::cleanup::unlanded(repo, &tracking, sha)?,
        };
        match verdict {
            Some(why) => out.stops.push(match &base {
                MergedBase::LayerBelow(below) => format!(
                    "PR #{pr} ({branch}) merged into {}, the layer below it, and its work \
                     ({}) is not on origin/{}: {why}",
                    assemble::escape(below),
                    assemble::short(sha),
                    st.trunk
                ),
                _ => format!(
                    "PR #{pr} ({branch}) is merged on GitHub, but its work ({}) is not on \
                     origin/{}: {why}",
                    assemble::short(sha),
                    st.trunk
                ),
            }),
            None => to_record.push((
                *task,
                *pr,
                if p.head_sha.len() >= 7 {
                    p.head_sha.clone()
                } else {
                    sha.clone()
                },
                branch.clone(),
            )),
        }
    }
    if !to_record.is_empty() {
        let tx = conn.unchecked_transaction()?;
        for (task, pr, head, _) in &to_record {
            tx.execute(
                "INSERT INTO stack_merged(stack_id, task_id, pr_number, head_sha)
                 VALUES (?1, ?2, ?3, ?4)",
                params![st.id, task, pr, head],
            )?;
            store::add_event(
                &tx,
                st.carrier,
                None,
                "stack_merged",
                "sr",
                Some(&format!(
                    "T-{task}: PR #{pr} merged, its work is on origin/{}",
                    st.trunk
                )),
                None,
            )?;
        }
        tx.commit()?;
        out.recorded
            .extend(to_record.iter().map(|(t, pr, _, _)| (*t, *pr)));
    }
    Ok(Some(out))
}

/// Whether `head` is GitHub's rebase of the recorded commit `recorded`: one parent `P` that is
/// the trunk, an ancestor of it or `below` (the accepted head of the open layer under it), the
/// recorded change applied onto `P` by a clean `merge-tree` giving exactly `head`'s tree, and
/// `recorded`'s message, author name and author email. The tree test is exact, with no
/// whitespace or other normalisation.
fn is_rebase_of(
    s: &cleanup::Scratch,
    head: &str,
    recorded: &str,
    trunk: &str,
    below: Option<&str>,
) -> Result<bool> {
    let parents = |c: &str| -> Result<Vec<String>> {
        let (_, out) = s.git(
            &["rev-list", "--parents", "-n", "1", "--end-of-options", c],
            &[0],
        )?;
        Ok(out.split_whitespace().skip(1).map(str::to_owned).collect())
    };
    let (hp, rp) = (parents(head)?, parents(recorded)?);
    let ([p], [rbase]) = (hp.as_slice(), rp.as_slice()) else {
        return Ok(false);
    };
    let on_trunk = p == trunk || assemble::is_ancestor_in(s, p, trunk)?;
    if !on_trunk && below != Some(p.as_str()) {
        return Ok(false);
    }
    let Some(tree) = s.merge_tree(p, recorded, Some(rbase))? else {
        return Ok(false);
    };
    let (_, head_tree) = s.git(&["rev-parse", &format!("{head}^{{tree}}")], &[0])?;
    if tree != head_tree {
        return Ok(false);
    }
    let (a, b) = (
        assemble::commit_info(s, head)?,
        assemble::commit_info(s, recorded)?,
    );
    Ok(a.message == b.message && a.name == b.name && a.email == b.email)
}

/// The origin heads of open layers that differ from the recorded sha and are GitHub's rebase of
/// it (see [`is_rebase_of`]), by branch. Anything else is left for `classify_design` to stop on.
fn accepted_heads(
    repo: &Path,
    st: &Stack,
    layers: &[(String, String)],
    remote: &BTreeMap<String, String>,
    prev: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    let moved: Vec<&(String, String)> = layers
        .iter()
        .filter(|(b, _)| match (remote.get(b), prev.get(b)) {
            (Some(h), Some(rec)) => h != rec,
            _ => false,
        })
        .collect();
    if moved.is_empty() {
        return Ok(out);
    }
    let trunk = assemble::trunk_commit(repo, st, true)?;
    let scratch = cleanup::Scratch::new(repo)?;
    let mut below: Option<String> = None;
    for (b, _) in layers {
        let head = remote.get(b).cloned();
        if let (Some(h), Some(rec)) = (&head, prev.get(b))
            && h != rec
        {
            fetch_head(repo, st, b, h)?;
            if is_rebase_of(&scratch, h, rec, &trunk, below.as_deref())? {
                out.insert(b.clone(), h.clone());
            }
        }
        below = head;
    }
    Ok(out)
}

/// Brings origin's `branch`, which must be at `head`, into the local object store through a
/// temporary ref.
fn fetch_head(repo: &Path, st: &Stack, branch: &str, head: &str) -> Result<()> {
    let tmp = format!("refs/sr/tmp/s{}/check", st.id);
    let spec = format!("+refs/heads/{branch}:{tmp}");
    let (ok, _, err) = git::fetch_by(
        repo,
        &["fetch", "--quiet", "--no-tags", "origin", &spec],
        &[&tmp],
        Some(Instant::now() + Duration::from_secs(READ_SECS)),
    )?;
    let at = assemble::ref_value(repo, &tmp)?;
    let _ = assemble::git_no_hooks(repo, &["update-ref", "-d", &tmp], "");
    if !ok {
        bail!(
            "could not fetch origin's {branch} to check it: {}",
            assemble::escape(&err)
        );
    }
    if at.as_deref() != Some(head) {
        bail!("origin's {branch} moved while sr was checking it; rerun");
    }
    Ok(())
}

// ---- reading local state ----------------------------------------------------------------------

/// The message of commit `sha`, read without replace refs.
pub(crate) fn commit_message(repo: &Path, sha: &str) -> Result<String> {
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
    /// A design stack in a repo that refused a draft PR: its PRs open at `sr stack ready`.
    refused: bool,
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
    if st.is_design() {
        for l in &complete.layers {
            if let Some((pr, _)) = stack::merged_pr(&ctx.conn, st.id, l.task)? {
                bail!(
                    "T-{}'s PR #{pr} is merged, so assembly {} is out of date; run `sr stack \
                     assemble {}`, which leaves it out",
                    l.task,
                    complete.n,
                    st.name
                );
            }
        }
    }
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
    // A design stack finds a layer's earlier PR by its branch, since merged layers leave it.
    let by_branch = if st.is_design() && before.is_some() {
        recorded_by_branch(&ctx.conn, st, &rows)?
    } else {
        BTreeMap::new()
    };
    let mut layers = Vec::new();
    for (i, l) in complete.layers.iter().enumerate() {
        let base = if i == 0 {
            st.trunk.clone()
        } else {
            complete.layers[i - 1].branch.clone()
        };
        let previous = match before {
            None => None,
            Some(_) if st.is_design() => by_branch.get(&l.branch).cloned(),
            Some(r) => {
                let sha = r.shas.as_ref().and_then(|s| s.get(&l.branch)).cloned();
                let pr = r.prs.as_ref().and_then(|p| p.get(i)).copied().flatten();
                match (sha, pr) {
                    (Some(sha), Some(pr)) if r.prs.as_ref().is_some_and(|p| p.len() == n) => {
                        Some(Previous { sha, pr: Some(pr) })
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
        let message = if previous.is_none() {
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
    let refused = st.is_design() && drafts_refused(&ctx.conn, st.id)?;
    let opens = match (st.is_design(), refused) {
        (false, _) => Opens::Ready,
        (true, false) => Opens::Draft,
        (true, true) => Opens::NoneUntilReady,
    };
    let stays_ready: Vec<(i64, String)> = if refused {
        layers
            .iter()
            .filter_map(|l| Some((l.previous.as_ref()?.pr?, l.branch.clone())))
            .collect()
    } else {
        Vec::new()
    };
    let plan = build_plan(&PlanInput {
        stack: st.name.clone(),
        stack_id: st.id,
        assembly: complete.n,
        repo: repo_s,
        trunk: st.trunk.clone(),
        kind,
        opens,
        stays_ready,
        layers,
    })?;
    let stage = pipeline::derive_stage(&pipeline::load(&ctx.conn, st.carrier)?);
    Ok(Loaded {
        complete,
        repo,
        plan,
        rows,
        stage,
        refused,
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
    outln!(
        "{}",
        crate::design::escape(loaded.plan.printed().trim_end())
    );
    // Outside the plan's sha256: it is for the user to read, not what the push does.
    for line in crate::check::push_lines(&ctx.conn, st.id)? {
        outln!("{line}");
    }
    Ok(())
}

// ---- gh and git calls ---------------------------------------------------------------------------

pub(crate) fn gh_run(dir: &Path, args: &[&str], env: &[(&str, &str)], secs: u64) -> Result<Output> {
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

pub(crate) fn text_of(out: &Output) -> String {
    let mut s = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    if s.is_empty() {
        s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    }
    assemble::escape(&s)
}

pub(crate) fn gh_json(dir: &Path, args: &[&str]) -> Result<Value> {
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

pub(crate) fn existing_prs(dir: &Path, repo: &GhRepo, branch: &str) -> Result<Vec<ExistingPr>> {
    let slug = format!("{}/{}", repo.host, repo.slug());
    let v = gh_json(
        dir,
        &[
            "pr",
            "list",
            &format!("--repo={slug}"),
            &format!("--head={branch}"),
            "--state=all",
            "--json=number,state,url,baseRefName,headRefOid,title,body,isCrossRepository,isDraft",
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
                draft: p.get("isDraft").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect())
}

/// What `gh pr create` came to.
pub(crate) enum Created {
    Opened(i64),
    /// GitHub refuses draft PRs in this repo.
    DraftsRefused,
}

/// Whether `gh pr create --draft` failed because the repo does not allow draft PRs.
fn refuses_drafts(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    t.contains("draft") && t.contains("not supported")
}

/// `gh pr create` with the approved text, as a draft when `draft`.
pub(crate) fn create_pr(dir: &Path, repo: &GhRepo, l: &PlanLayer, draft: bool) -> Result<Created> {
    let mut file = tempfile::NamedTempFile::new().context("creating the PR body file")?;
    std::io::Write::write_all(&mut file, l.body.as_bytes()).context("writing the PR body file")?;
    let slug = format!("{}/{}", repo.host, repo.slug());
    let mut args = vec![
        "pr".to_owned(),
        "create".to_owned(),
        format!("--repo={slug}"),
        format!("--head={}", l.branch),
        format!("--base={}", l.base),
        format!("--title={}", l.title),
        format!("--body-file={}", file.path().display()),
    ];
    if draft {
        args.push("--draft".to_owned());
    }
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = gh_run(dir, &refs, &[], WRITE_SECS)?;
    if !out.status.success() {
        let why = text_of(&out);
        if draft && refuses_drafts(&why) {
            return Ok(Created::DraftsRefused);
        }
        bail!(
            "gh pr create for layer {} ({}) failed: {why}",
            l.position,
            l.branch
        );
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let url = stdout
        .lines()
        .rev()
        .find(|x| !x.trim().is_empty())
        .unwrap_or("");
    repo.pr_number(url).map(Created::Opened).with_context(|| {
        format!(
            "gh pr create for layer {} printed {:?}, which is not a pull request of {slug}; find \
             the PR with `gh pr list --head {}` and rerun",
            l.position,
            assemble::escape(url),
            l.branch
        )
    })
}

pub(crate) fn link(dir: &Path, repo: &GhRepo, trunk: &str, urls: &[String]) -> Result<()> {
    link_with(
        dir,
        repo,
        trunk,
        urls,
        "Rerun `sr stack push` with the same --sha",
    )
}

/// `gh stack link`; `rerun` says what to run when it fails.
pub(crate) fn link_with(
    dir: &Path,
    repo: &GhRepo,
    trunk: &str,
    urls: &[String],
    rerun: &str,
) -> Result<()> {
    let slug = format!("{}/{}", repo.host, repo.slug());
    let mut args = vec!["stack", "link", "--remote", "origin", "--base", trunk];
    args.extend(urls.iter().map(String::as_str));
    let out = gh_run(dir, &args, &[("GH_REPO", &slug)], WRITE_SECS)?;
    if !out.status.success() {
        bail!(
            "gh stack link failed: {}; the PRs are open but not linked as one stack. {rerun}",
            text_of(&out)
        );
    }
    Ok(())
}

/// Each open PR of the plan must target the plan's base, from its own branch; GitHub not
/// retargeting the lowest open PR after a merge shows up here. sr never edits a PR.
fn check_bases(prs: &[ApiPr], layers: &[PlanLayer], trunk: &str) -> Result<()> {
    let mut problems = Vec::new();
    for l in layers {
        let Some(pr) = l.previous.as_ref().and_then(|p| p.pr) else {
            continue;
        };
        let Some(api) = prs.iter().find(|a| a.number == pr) else {
            problems.push(format!("PR #{pr} is not in GitHub's stack"));
            continue;
        };
        if api.base_ref != l.base {
            problems.push(format!(
                "PR #{pr} ({}) targets {}, and the plan expects {}{}",
                l.branch,
                assemble::escape(&api.base_ref),
                l.base,
                if l.base == trunk {
                    " (GitHub has not retargeted it after the merge below)"
                } else {
                    ""
                }
            ));
        }
    }
    if problems.is_empty() {
        return Ok(());
    }
    bail!(
        "a PR does not target what the plan expects, so nothing was pushed:\n  - {}\nsr never \
         edits a PR: retarget it on GitHub, then rerun with the same --sha",
        problems.join("\n  - ")
    )
}

/// Checks through the API that the PRs form one stack in order at the expected bases and heads
/// (one open PR is a plain PR: base and head only); returns the GitHub stack number, or `None`
/// when no stack is involved. `prs` is `(layer, PR)` for each layer that has one, bottom first.
fn verify(
    dir: &Path,
    repo: &GhRepo,
    prs: &[(&PlanLayer, i64)],
    merged_below: bool,
    previous_stack: Option<i64>,
) -> Result<Option<i64>> {
    let n = prs.len() as i64;
    // A design stack's merged PRs stay below its open ones; one open PR is not in a stack.
    let alone = n <= 1;
    let mut problems = Vec::new();
    let mut numbers = BTreeSet::new();
    for (rank, (l, pr)) in prs.iter().enumerate() {
        let rank = rank as i64 + 1;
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
        if !alone {
            if num.is_none() {
                bad.push("it is not in a stack".to_owned());
            }
            let want = if merged_below {
                size.filter(|sz| *sz >= n).map(|sz| sz - n + rank)
            } else {
                Some(rank)
            };
            let size_ok = if merged_below {
                size.is_some_and(|sz| sz >= n)
            } else {
                size == Some(n)
            };
            if pos != want || !size_ok {
                bad.push(format!(
                    "stack position {}/{} instead of {}/{}",
                    pos.map_or("?".to_owned(), |p| p.to_string()),
                    size.map_or("?".to_owned(), |p| p.to_string()),
                    want.unwrap_or(rank),
                    if merged_below {
                        size.unwrap_or(n).to_string()
                    } else {
                        n.to_string()
                    }
                ));
            }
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
    // One open PR left: GitHub keeps it in the stack above its merged PRs; if it reports none,
    // the stack the earlier push recorded is the one to read later.
    if alone {
        return Ok(numbers.into_iter().next().or(previous_stack));
    }
    numbers
        .into_iter()
        .next()
        .map(Some)
        .context("GitHub reported no stack number")
}

/// Every PR GitHub lists in the stack besides the pushed ones must be one of the stack's own PRs
/// recorded merged: nothing of anyone else's sits below.
pub(crate) fn check_below(
    dir: &Path,
    repo: &GhRepo,
    number: i64,
    pushed: &[i64],
    merged: &[i64],
) -> Result<()> {
    let listed = match crate::done::read_stack_api(dir, repo, number, None) {
        Ok(p) => p,
        Err(crate::done::StackApiError::Gone(w) | crate::done::StackApiError::Failed(w)) => {
            bail!("could not read GitHub stack #{number} to check what is below the PRs: {w}")
        }
    };
    let strangers: Vec<String> = listed
        .iter()
        .filter(|p| !pushed.contains(&p.number) && !merged.contains(&p.number))
        .map(|p| format!("#{}", p.number))
        .collect();
    if strangers.is_empty() {
        return Ok(());
    }
    bail!(
        "GitHub stack #{number} holds {} besides the PRs sr pushed and the ones recorded merged \
         (nothing was undone); sr did not record this push",
        strangers.join(", ")
    )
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

/// What `sr stack push` needs the user's plan sha for: a by-hand stack always, and a design
/// stack only when its PRs are open and ready, which a push cannot turn back.
fn needs_sha(st: &Stack, l: &Loaded) -> bool {
    !st.is_design()
        || (l.refused
            && l.plan
                .layers
                .iter()
                .any(|x| x.previous.as_ref().is_some_and(|p| p.pr.is_some())))
}

/// The open PRs `sr` recorded for the design stack: every recorded one not recorded merged.
pub(crate) fn open_recorded_prs(
    conn: &Connection,
    st: &Stack,
    rows: &[PushRow],
) -> Result<Vec<i64>> {
    let merged = stack::merged_prs(conn, st.id)?;
    let mut out: Vec<i64> = recorded_layers(conn, st, rows)?
        .into_values()
        .filter_map(|l| l.pr)
        .filter(|pr| !merged.contains(pr))
        .collect();
    out.sort_unstable();
    Ok(out)
}

/// `sr stack push <name> [--sha <hex>]`.
pub fn push_cmd(
    ctx: &mut Ctx,
    name: &str,
    sha: Option<&str>,
    workspace: Option<&str>,
    despite_design_check: Option<&str>,
) -> Result<()> {
    stack::refuse_worker(ctx, "sr stack push")?;
    let w = stack::locate(ctx, workspace)?;
    crate::jj::refuse_stacks_in_workspace(&ctx.conn, w.ws)?;
    let st = stack::require_stack(&ctx.conn, w.ws, name)?;
    crate::feature::guard_owner(ctx, st.carrier, "sr stack push")?;
    ctx.ingest();
    if st.is_design() && despite_design_check.is_some() {
        bail!(
            "a design stack's push opens draft PRs and needs no design-check override; to mark \
             them ready past the check, on the user's word only: `sr stack ready {name} \
             --despite-design-check \"<their words>\"`"
        );
    }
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
    match sha {
        Some(given) => {
            check_sha(given, &plan.sha256)?;
        }
        None if needs_sha(&st, &l) => {
            if st.is_design() {
                bail!(
                    "stack {name}'s PRs are open and ready, and this repo refuses draft PRs, so sr \
                     cannot turn them back: show the user `sr stack show {name} --push-plan` \
                     verbatim, then `sr stack push {name} --sha <sha shown>` on their yes"
                );
            }
            bail!(
                "`sr stack push {name}` needs --sha: show the user `sr stack show {name} \
                 --push-plan` verbatim, then push with the sha shown, on their yes"
            );
        }
        None => {}
    }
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
        for p in prs.into_iter().flatten() {
            outln!("  {}", l.repo.pr_url(p));
        }
        return Ok(());
    }
    if sha.is_none() {
        outln!("{}", crate::design::escape(plan.printed().trim_end()));
    }

    // A by-hand stack that completes a design waits for that design's check (D-37). A design
    // stack opens drafts, which need no yes; `sr stack ready` holds the check (D-44).
    let holds = if !st.is_design() && plan.kind == Kind::First && approved.is_none() {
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
    // A design stack after its first push: GitHub says what merged and what each PR targets
    // before anything is compared with origin or sent.
    let sync = if plan.kind == Kind::First {
        None
    } else {
        sync_merged(&ctx.conn, &w.repo, &st)?
    };
    if let Some(sync) = &sync {
        if !sync.stops.is_empty() {
            bail!(
                "stack {name} was not pushed; nothing was sent:\n  - {}",
                sync.stops.join("\n  - ")
            );
        }
        if !sync.recorded.is_empty() {
            bail!(
                "{} merged on GitHub, so assembly {n} is out of date; run `sr stack assemble \
                 {name}`, which leaves {} out. Nothing was pushed",
                sync.recorded
                    .iter()
                    .map(|(t, pr)| format!("T-{t} (PR #{pr})"))
                    .collect::<Vec<_>>()
                    .join(", "),
                if sync.recorded.len() == 1 {
                    "it"
                } else {
                    "them"
                }
            );
        }
    }
    let case = if st.is_design() && plan.kind != Kind::First {
        let by_branch = recorded_by_branch(&ctx.conn, &st, &l.rows)?;
        let prev: BTreeMap<String, String> = by_branch
            .iter()
            .map(|(b, p)| (b.clone(), p.sha.clone()))
            .collect();
        let merged_branches: BTreeSet<String> = stack::merged_tasks(&ctx.conn, st.id)?
            .into_iter()
            .flat_map(|t| {
                by_branch
                    .keys()
                    .filter(move |b| b.ends_with(&format!("-t-{t}")))
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .collect();
        let accepted = accepted_heads(&w.repo, &st, &layers, &remote, &prev)?;
        match classify_design(
            &remote,
            &layers,
            approved.is_some(),
            &prev,
            &merged_branches,
            &accepted,
        ) {
            Ok(c) => c,
            Err(lines) => bail!(
                "origin is not in the state this push expects; nothing was written:\n  - {}",
                lines.join("\n  - ")
            ),
        }
    } else {
        match classify(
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
        }
    };
    if let Some(sync) = &sync {
        check_bases(&sync.prs, &plan.layers, &st.trunk)?;
        // Anyone else's PR in GitHub's stack stops the push before it sends anything.
        if sync.stack_number.is_some() {
            let known: Vec<i64> = plan
                .layers
                .iter()
                .filter_map(|x| x.previous.as_ref().and_then(|p| p.pr))
                .chain(stack::merged_prs(&ctx.conn, st.id)?)
                .collect();
            let strangers: Vec<String> = sync
                .prs
                .iter()
                .filter(|p| !known.contains(&p.number))
                .map(|p| format!("#{}", p.number))
                .collect();
            if !strangers.is_empty() {
                bail!(
                    "GitHub stack #{} holds {} besides the PRs sr pushed and the ones recorded \
                     merged; nothing was sent",
                    sync.stack_number.unwrap_or_default(),
                    strangers.join(", ")
                );
            }
        }
    }

    // A design stack's PRs go back to draft before anything is sent, or nothing is sent.
    if st.is_design() && !l.refused {
        crate::ready::turn_back_before_push(ctx, &w.repo, &st, &l.repo, &l.rows)?;
    }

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
                if sha.is_some() { "coordinator" } else { "sr" },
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
                completed_at: None,
                pr_mode: None,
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
                push_args(changes),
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
            plan.kind == Kind::First && !st.is_design(),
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

    // Steps 2 and 3: the PRs, bottom up (an existing layer keeps its own), then the link.
    let draft = st.is_design();
    let mut refused = l.refused;
    let mut numbers: Vec<Option<i64>> = Vec::new();
    let mut opened = false;
    for layer in &plan.layers {
        if let Some(p) = layer.previous.as_ref().and_then(|p| p.pr) {
            numbers.push(Some(p));
            continue;
        }
        if refused {
            numbers.push(None);
            continue;
        }
        if layer.previous.is_some() {
            bail!(
                "the earlier push of layer {} ({}) recorded no PR, and GitHub has not refused draft \
                 PRs here; run `sr stack ready {name}`",
                layer.position,
                layer.branch
            );
        }
        let existing = existing_prs(&w.repo, &l.repo, &layer.branch)?;
        match choose_pr(&existing, layer).map_err(|e| anyhow!(e))? {
            PrAction::Reuse(p) => {
                if draft && !p.draft {
                    bail!(
                        "PR #{} ({}) is ready, and a design stack's PRs stay drafts until `sr \
                         stack ready`; turn it back with `gh pr ready --undo {}` and rerun",
                        p.number,
                        p.url,
                        p.number
                    );
                }
                outln!(
                    "layer {}: reusing PR #{} ({})",
                    layer.position,
                    p.number,
                    crate::design::escape(&p.url)
                );
                numbers.push(Some(p.number));
            }
            PrAction::Create => match create_pr(&w.repo, &l.repo, layer, draft)? {
                Created::Opened(num) => {
                    store::add_event(
                        &ctx.conn,
                        st.carrier,
                        None,
                        "stack_pr_opened",
                        "sr",
                        Some(&format!(
                            "layer {}: {}PR #{num} {}",
                            layer.position,
                            if draft { "draft " } else { "" },
                            l.repo.pr_url(num)
                        )),
                        None,
                    )?;
                    outln!(
                        "layer {}: opened {}PR #{num} ({})",
                        layer.position,
                        if draft { "draft " } else { "" },
                        l.repo.pr_url(num)
                    );
                    numbers.push(Some(num));
                }
                Created::DraftsRefused => {
                    if numbers.iter().any(Option::is_some) {
                        bail!(
                            "GitHub refused a draft PR for layer {} ({}) after it accepted one for \
                             a layer below; that needs the user. Nothing more was sent",
                            layer.position,
                            layer.branch
                        );
                    }
                    refused = true;
                    numbers.push(None);
                    continue;
                }
            },
        }
        opened = true;
    }
    if refused && !l.refused {
        outln!(
            "this repo refuses draft PRs, so the branches are pushed and no PR is open until `sr \
             stack ready {name}`"
        );
    }
    // GitHub links two or more PRs; one left open is a plain PR.
    let open: Vec<(&PlanLayer, i64)> = plan
        .layers
        .iter()
        .zip(&numbers)
        .filter_map(|(layer, n)| n.map(|n| (layer, n)))
        .collect();
    if opened && open.len() > 1 {
        let urls: Vec<String> = open.iter().map(|(_, n)| l.repo.pr_url(*n)).collect();
        link(&w.repo, &l.repo, &plan.trunk, &urls)?;
    }

    // Step 4: GitHub's own answer.
    let later_push = st.is_design() && plan.kind != Kind::First;
    let previous_stack = gh_stack_of(&ctx.conn, st.id)?;
    let stack_number = verify(&w.repo, &l.repo, &open, later_push, previous_stack)?;
    if later_push && let Some(number) = stack_number {
        check_below(
            &w.repo,
            &l.repo,
            number,
            &open.iter().map(|(_, n)| *n).collect::<Vec<_>>(),
            &stack::merged_prs(&ctx.conn, st.id)?,
        )?;
    }

    // Step 5: record.
    let mode = match (st.is_design(), refused) {
        (false, _) => "ready",
        (true, false) => "draft",
        (true, true) => "none",
    };
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "UPDATE stack_push SET pr_numbers = ?2, gh_stack_number = ?3, pr_mode = ?4,
                               completed_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
         WHERE id = ?1",
        params![row.id, serde_json::to_string(&numbers)?, stack_number, mode],
    )?;
    for (layer, pr) in &open {
        tx.execute(
            "UPDATE task SET pr_url = ?2 WHERE id = ?1 AND pr_url IS NULL",
            params![layer.task, l.repo.pr_url(*pr)],
        )?;
    }
    let prs_text = open
        .iter()
        .map(|(_, n)| format!("#{n}"))
        .collect::<Vec<_>>()
        .join(", ");
    store::add_event(
        &tx,
        st.carrier,
        None,
        "stack_pushed",
        "sr",
        Some(&match (stack_number, open.is_empty()) {
            (Some(s), _) => format!("assembly {n}: stack #{s}, PRs {prs_text}"),
            (None, false) => format!("assembly {n}: no GitHub stack, PRs {prs_text}"),
            (None, true) => format!("assembly {n}: branches only, no PR open"),
        }),
        None,
    )?;
    tx.commit()?;
    match stack_number {
        Some(s) => outln!("stack {name} is pushed as GitHub stack #{s} (assembly {n}):"),
        None if open.is_empty() => outln!("stack {name} is pushed as branches only (assembly {n})"),
        None => outln!("stack {name} is pushed (assembly {n}); one PR is not a GitHub stack:"),
    }
    for (layer, pr) in &open {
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
                pr: Some(pr),
            }),
        }
    }

    fn merged_base_layers() -> Vec<(String, String)> {
        (1..=3)
            .map(|k| {
                (
                    format!("sr/stack/s1-s/{k}-t-{}", 10 + k),
                    format!("{k:0>40}"),
                )
            })
            .collect()
    }

    #[test]
    fn merged_base_accepts_the_trunk_and_only_the_layer_directly_below() {
        let o = merged_base_layers();
        let at = |i: usize| o[i].0.as_str();
        assert_eq!(merged_base("main", "main", &o, at(0)), MergedBase::Trunk);
        assert_eq!(merged_base("main", "main", &o, at(2)), MergedBase::Trunk);
        assert_eq!(
            merged_base(at(0), "main", &o, at(1)),
            MergedBase::LayerBelow(at(0).to_owned())
        );
        assert_eq!(
            merged_base(at(1), "main", &o, at(2)),
            MergedBase::LayerBelow(at(1).to_owned())
        );
    }

    #[test]
    fn merged_base_refuses_every_other_base() {
        let o = merged_base_layers();
        let at = |i: usize| o[i].0.as_str();
        // Two layers below, the layer itself, and the layer above.
        assert_eq!(merged_base(at(0), "main", &o, at(2)), MergedBase::Elsewhere);
        assert_eq!(merged_base(at(1), "main", &o, at(1)), MergedBase::Elsewhere);
        assert_eq!(merged_base(at(2), "main", &o, at(1)), MergedBase::Elsewhere);
        // The lowest layer has nothing below it, so a layer base is never right for it.
        assert_eq!(merged_base(at(1), "main", &o, at(0)), MergedBase::Elsewhere);
        // An unrelated branch.
        assert_eq!(
            merged_base("release", "main", &o, at(1)),
            MergedBase::Elsewhere
        );
        // A branch that is not in the latest push.
        assert_eq!(
            merged_base(at(0), "main", &o, "sr/stack/s1-s/9-t-99"),
            MergedBase::Elsewhere
        );
        assert_eq!(
            merged_base(at(0), "main", &[], at(1)),
            MergedBase::Elsewhere
        );
        // Prefix and case look-alikes of the layer below.
        let prefix = &at(0)[..at(0).len() - 1];
        assert_eq!(
            merged_base(prefix, "main", &o, at(1)),
            MergedBase::Elsewhere
        );
        let upper = at(0).to_uppercase();
        assert_eq!(
            merged_base(&upper, "main", &o, at(1)),
            MergedBase::Elsewhere
        );
        assert_eq!(
            merged_base("MAIN", "main", &o, at(1)),
            MergedBase::Elsewhere
        );
    }

    fn input() -> PlanInput {
        PlanInput {
            stack: "s".into(),
            stack_id: 1,
            assembly: 2,
            repo: "github.example/acme/widgets".into(),
            trunk: "main".into(),
            kind: Kind::First,
            opens: Opens::Ready,
            stays_ready: Vec::new(),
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
                pr: Some(100 + k as i64),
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
            pr: Some(101),
        });
        i.layers[1].previous = Some(Previous {
            sha: i.layers[1].sha.clone(),
            pr: Some(102),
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
                    ("p/1".into(), "n1".into(), Some("o1".into())),
                    ("p/2".into(), "n2".into(), Some("o2".into()))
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
                changes: vec![("p/1".into(), "n1".into(), Some("o1".into()))]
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
                draft: false,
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

    #[test]
    fn classify_design_takes_new_branches_only_above_and_merged_ones_at_any_sha() {
        let m = |v: &[(&str, &str)]| -> BTreeMap<String, String> {
            v.iter().map(|(a, b)| ((*a).into(), (*b).into())).collect()
        };
        let layers = |v: &[(&str, &str)]| -> Vec<(String, String)> {
            v.iter().map(|(a, b)| ((*a).into(), (*b).into())).collect()
        };
        let none = BTreeSet::new();
        let prev = m(&[("a", "a1"), ("b", "b1")]);
        // A merged layer's branch may be absent or anywhere; the open one is at its record.
        let merged: BTreeSet<String> = ["a".to_owned()].into();
        let ok = classify_design(
            &m(&[("b", "b1")]),
            &layers(&[("b", "b2"), ("c", "c1")]),
            false,
            &prev,
            &merged,
            &BTreeMap::new(),
        );
        assert_eq!(
            ok,
            Ok(Case::Update {
                changes: vec![
                    ("b".into(), "b2".into(), Some("b1".into())),
                    ("c".into(), "c1".into(), None)
                ]
            })
        );
        // A new branch below an existing one, an unknown head and a vanished open branch stop.
        for (remote, want) in [
            (
                m(&[("a", "a1"), ("b", "b1")]),
                layers(&[("n", "n1"), ("a", "a1")]),
            ),
            (
                m(&[("a", "a1"), ("b", "zz")]),
                layers(&[("a", "a1"), ("b", "b1")]),
            ),
            (m(&[("a", "a1")]), layers(&[("a", "a1"), ("b", "b1")])),
        ] {
            assert!(
                classify_design(&remote, &want, false, &prev, &none, &BTreeMap::new()).is_err(),
                "{remote:?} {want:?}"
            );
        }
        // An accepted rebase of an open layer's head becomes the lease.
        let accepted = m(&[("b", "b9")]);
        assert_eq!(
            classify_design(
                &m(&[("a", "a1"), ("b", "b9")]),
                &layers(&[("a", "a1"), ("b", "b2")]),
                false,
                &prev,
                &none,
                &accepted
            ),
            Ok(Case::Update {
                changes: vec![("b".into(), "b2".into(), Some("b9".into()))]
            })
        );
    }

    #[test]
    fn a_design_plan_says_drafts_and_names_prs_that_stay_ready() {
        let mut i = input();
        i.opens = Opens::Draft;
        assert!(
            build_plan(&i)
                .unwrap()
                .text
                .contains("kind: first push\nPRs open: draft\n")
        );
        i.opens = Opens::NoneUntilReady;
        i.kind = Kind::Update { from: 1 };
        i.layers[0].previous = Some(Previous {
            sha: "a".repeat(40),
            pr: Some(101),
        });
        i.layers[1].previous = Some(Previous {
            sha: "b".repeat(40),
            pr: None,
        });
        i.stays_ready = vec![(101, "sr/stack/s1-s/1-t-11".into())];
        let p = build_plan(&i).unwrap();
        assert!(p.text.contains("PRs open: none until sr stack ready\n"));
        assert!(
            p.text
                .contains("  PR: none yet (opens at sr stack ready)\n")
        );
        assert!(p.text.contains("PRs that stay ready"));
        assert!(p.text.contains("  #101 (sr/stack/s1-s/1-t-11)\n"));
        assert!(p.text.contains("whole-design check has not passed"));
        let mut other = i.clone();
        other.stays_ready.clear();
        assert_ne!(build_plan(&other).unwrap().sha256, p.sha256);
    }

    #[test]
    fn only_a_refused_draft_is_told_by_githubs_own_words() {
        assert!(refuses_drafts(
            "GraphQL: Draft pull requests are not supported in this repository."
        ));
        assert!(!refuses_drafts("gh: HTTP 500"));
        assert!(!refuses_drafts("draft already exists"));
    }
}
