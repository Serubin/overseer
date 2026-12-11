//! `sr stack assemble`: one squashed layer branch per stack member, chained on the trunk
//! (T-149, section 7). Merges and commits run in a hardened scratch repo that writes into the
//! real object directory; layer refs move only by compare-and-swap.

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;

use crate::app::{self, Ctx};
use crate::cleanup::{Merged, Scratch, raw_commit, supports_isolated_merge};
use crate::pipeline::{self, Stage};
use crate::stack::{self, Stack};
use crate::status::{self, Status};
use crate::{flow, git, store};

/// How long the trunk fetch may take.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// Conflicting paths and foreign commits listed in a report before "and N more".
const MAX_PATHS: usize = 50;
const MAX_COMMITS: usize = 5;
/// Subjects that mark a commit as noise rather than a layer's lead message.
const SKIPPED: [&str; 5] = ["fixup!", "squash!", "fixup:", "review-response:", "Merge "];

const STOPPED: &str = "stack_assembly_stopped";

// ---- types ---------------------------------------------------------------------------------

/// One layer of an assembly: a `stack_layer` row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayerRow {
    pub assembly: i64,
    pub position: i64,
    pub task: i64,
    pub branch: String,
    pub sha: String,
    pub tree: String,
    pub source_tip: String,
    pub merge_base: String,
}

impl LayerRow {
    fn refname(&self) -> String {
        format!("refs/heads/{}", self.branch)
    }
}

/// A layer member, validated: `tip` is the commit its layer is built from.
#[derive(Debug, Clone)]
pub struct Input {
    pub task: i64,
    pub position: i64,
    pub tip: String,
    /// The member's own branch, named in reports.
    pub branch: String,
}

/// Another task of the repo whose commits must not ride into a layer.
#[derive(Debug, Clone)]
pub struct Foreign {
    pub task: i64,
    pub canceled: bool,
    pub start_sha: String,
    pub tip: String,
}

/// Who commits the layers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ident {
    pub name: String,
    pub email: String,
    /// `<unix seconds> <+hhmm>`.
    pub date: String,
}

/// Everything assembly needs, all of it checked.
pub struct Prepared {
    pub stack: Stack,
    pub members: Vec<Input>,
    pub trunk_sha: String,
    /// `--lead-message`: the message to use for a task's layer.
    pub leads: HashMap<i64, String>,
    pub foreign: Vec<Foreign>,
    pub ident: Ident,
    /// Sign layer commits with the user's own git config.
    pub sign: bool,
}

/// Assembly stopped at a member; nothing was written to a ref.
#[derive(Debug, Clone)]
pub struct Stop {
    pub task: i64,
    pub report: String,
}

pub enum Built {
    Layers(Vec<LayerRow>),
    Stop(Stop),
}

/// A complete assembly.
#[derive(Debug, Clone)]
pub struct Complete {
    pub n: i64,
    pub trunk_sha: String,
    pub layers: Vec<LayerRow>,
}

impl Complete {
    pub fn top(&self) -> &str {
        self.layers.last().map_or("", |l| l.sha.as_str())
    }
}

pub enum Outcome {
    UpToDate(Complete),
    Assembled(Complete),
    Stopped(Stop),
}

pub enum Pending {
    Nothing,
    Adopted(i64),
    /// The text names the ref and the three shas.
    Abandoned(String),
}

/// A layer ref that is at a value sr did not write.
#[derive(Debug)]
pub struct Moved {
    branch: String,
    now: String,
    wanted: String,
    previous: Option<String>,
}

impl Moved {
    fn text(&self, n: Option<i64>) -> String {
        let of = n.map_or_else(String::new, |n| format!("assembly {n} wanted "));
        format!(
            "the layer ref refs/heads/{} is at {}, which sr did not write ({of}{}, previous {})",
            self.branch,
            self.now,
            self.wanted,
            self.previous.as_deref().unwrap_or("absent")
        )
    }
}

pub fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

/// `s` with control and bidirectional-format characters written out, for text a worker wrote.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        let hidden = c.is_control()
            || matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
        match c {
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if hidden && (c as u32) < 0x100 => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if hidden => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

// ---- reading what is recorded --------------------------------------------------------------

pub(crate) fn layers_of(conn: &Connection, stack_id: i64, n: i64) -> Result<Vec<LayerRow>> {
    Ok(conn
        .prepare(
            "SELECT assembly, position, task_id, branch, sha, tree, source_tip, merge_base
             FROM stack_layer WHERE stack_id = ?1 AND assembly = ?2 ORDER BY position",
        )?
        .query_map(params![stack_id, n], |r| {
            Ok(LayerRow {
                assembly: r.get(0)?,
                position: r.get(1)?,
                task: r.get(2)?,
                branch: r.get(3)?,
                sha: r.get(4)?,
                tree: r.get(5)?,
                source_tip: r.get(6)?,
                merge_base: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// The latest `complete` assembly of the stack.
pub fn latest_complete(conn: &Connection, stack_id: i64) -> Result<Option<Complete>> {
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT n, trunk_sha FROM stack_assembly WHERE stack_id = ?1 AND state = 'complete'
             ORDER BY n DESC LIMIT 1",
            params![stack_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(n, trunk_sha)| {
        Ok(Complete {
            n,
            trunk_sha,
            layers: layers_of(conn, stack_id, n)?,
        })
    })
    .transpose()
}

fn pending_of(conn: &Connection, stack_id: i64) -> Result<Option<(i64, String)>> {
    Ok(conn
        .query_row(
            "SELECT n, trunk_sha FROM stack_assembly WHERE stack_id = ?1 AND state = 'pending'
             ORDER BY n DESC LIMIT 1",
            params![stack_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// The sha the latest complete assembly gave `branch`.
fn previous_sha(conn: &Connection, stack_id: i64, branch: &str) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT l.sha FROM stack_layer l
             JOIN stack_assembly a ON a.stack_id = l.stack_id AND a.n = l.assembly
             WHERE l.stack_id = ?1 AND l.branch = ?2 AND a.state = 'complete'
             ORDER BY l.assembly DESC LIMIT 1",
            params![stack_id, branch],
            |r| r.get(0),
        )
        .optional()?)
}

// ---- git helpers ---------------------------------------------------------------------------

fn ref_value(repo: &Path, refname: &str) -> Result<Option<String>> {
    let (ok, out) = git::run_status(
        repo,
        &[
            "--no-replace-objects",
            "rev-parse",
            "--verify",
            "--quiet",
            "--end-of-options",
            refname,
        ],
    )?;
    Ok(ok.then_some(out).filter(|s| !s.is_empty()))
}

/// `git <args>` in `repo` with hooks off, `stdin` fed; an error carries git's stderr.
fn git_no_hooks(repo: &Path, args: &[&str], stdin: &str) -> Result<()> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    let mut pipe = child.stdin.take().expect("piped stdin");
    let bytes = stdin.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = pipe.write_all(&bytes);
    });
    let out = child.wait_with_output()?;
    let _ = writer.join();
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn trunk_shas(repo: &Path, trunk: &str) -> Result<Vec<String>> {
    stack::trunk_refs(repo, trunk)
        .iter()
        .map(|r| raw_commit(repo, r))
        .collect()
}

/// The committer from the user's git, run in the real repo.
pub fn committer_ident(repo: &Path) -> Result<Ident> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["var", "GIT_COMMITTER_IDENT"])
        .output()
        .context("running git var GIT_COMMITTER_IDENT")?;
    if !out.status.success() {
        bail!(
            "git has no committer identity, so sr cannot commit the layers as you: set \
             `user.name` and `user.email` ({})",
            String::from_utf8_lossy(&out.stderr)
                .lines()
                .last()
                .unwrap_or_default()
        );
    }
    parse_ident(String::from_utf8_lossy(&out.stdout).trim())
}

fn parse_ident(line: &str) -> Result<Ident> {
    let parsed = line.rfind('>').and_then(|gt| {
        let lt = line[..gt].rfind('<')?;
        Some(Ident {
            name: line[..lt].trim_end().to_owned(),
            email: line[lt + 1..gt].to_owned(),
            date: line[gt + 1..].trim().to_owned(),
        })
    });
    match parsed {
        Some(i) if !i.name.is_empty() && !i.email.is_empty() && !i.date.is_empty() => Ok(i),
        _ => bail!(
            "git has no usable committer identity ({line:?}): set `user.name` and `user.email`"
        ),
    }
}

/// Whether the user's git signs commits (`commit.gpgsign`).
pub fn wants_signing(repo: &Path) -> Result<bool> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["config", "--type=bool", "--get", "commit.gpgsign"])
        .output()
        .context("running git config commit.gpgsign")?;
    match out.status.code() {
        Some(0) => Ok(String::from_utf8_lossy(&out.stdout).trim() == "true"),
        Some(1) => Ok(false),
        _ => bail!(
            "commit.gpgsign is not a boolean: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
    }
}

fn require_git_version(repo: &Path) -> Result<()> {
    let version = git::run(repo, &["--version"])?;
    if !supports_isolated_merge(&version) {
        bail!(
            "{version} is older than 2.40; sr stack assemble needs `merge-tree --merge-base` and \
             `--attr-source`, which git 2.40 added"
        );
    }
    Ok(())
}

fn merge_bases(s: &Scratch, a: &str, b: &str) -> Result<Vec<String>> {
    let (_, out) = s.git(&["merge-base", "--all", "--end-of-options", a, b], &[0, 1])?;
    Ok(out
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect())
}

fn tree_of(s: &Scratch, commit: &str) -> Result<String> {
    Ok(s.git(&["rev-parse", &format!("{commit}^{{tree}}")], &[0])?
        .1)
}

/// `rev-list` of `tip` minus `base` and the trunk, oldest last unless `reverse`.
fn own_commits(
    s: &Scratch,
    base: &str,
    tip: &str,
    trunk: &[String],
    first_parent_oldest_first: bool,
) -> Result<Vec<String>> {
    let mut args = vec!["rev-list"];
    if first_parent_oldest_first {
        args.extend(["--first-parent", "--reverse"]);
    }
    let excluded: Vec<String> = std::iter::once(base)
        .chain(trunk.iter().map(String::as_str))
        .map(|r| format!("^{r}"))
        .collect();
    args.push("--end-of-options");
    args.push(tip);
    args.extend(excluded.iter().map(String::as_str));
    let (_, out) = s.git(&args, &[0])?;
    Ok(out
        .lines()
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect())
}

struct CommitInfo {
    name: String,
    email: String,
    date: String,
    message: String,
}

fn commit_info(s: &Scratch, sha: &str) -> Result<CommitInfo> {
    let (_, out) = s.git_raw(
        &[
            "log",
            "-1",
            "--no-show-signature",
            "--date=raw",
            "--format=%an%x00%ae%x00%ad%x00%B",
            "--end-of-options",
            sha,
        ],
        &[],
        None,
        &[0],
    )?;
    let mut parts = out.splitn(4, '\0');
    let mut next = || parts.next().unwrap_or_default().to_owned();
    Ok(CommitInfo {
        name: next(),
        email: next(),
        date: next(),
        message: next(),
    })
}

/// Lines that look like an `sr-task` trailer, anywhere in the message.
fn sr_task_lines(message: &str) -> usize {
    message
        .lines()
        .filter(|l| {
            let t = l.trim_start();
            t.get(..7)
                .is_some_and(|k| k.eq_ignore_ascii_case("sr-task"))
                && t[7..].trim_start().starts_with(':')
        })
        .count()
}

/// `message` with exactly one `sr-task: T-<task>` trailer, or `None` when other `sr-task` lines
/// survive outside the trailer block (a forged one in the body).
fn with_trailer(s: &Scratch, message: &str, task: i64) -> Result<Option<String>> {
    let (_, out) = s.git_raw(
        &[
            "interpret-trailers",
            "--if-exists",
            "replace",
            "--no-divider",
            "--trailer",
            &format!("sr-task: T-{task}"),
        ],
        &[],
        Some(message.as_bytes()),
        &[0],
    )?;
    Ok((sr_task_lines(&out) == 1).then_some(out))
}

fn is_noise(message: &str) -> bool {
    let subject = message.lines().next().unwrap_or_default();
    message.trim().is_empty() || SKIPPED.iter().any(|p| subject.starts_with(p))
}

// ---- the algorithm (step 1: objects only) ---------------------------------------------------

fn stop_header(p: &Prepared, m: &Input, why: &str) -> String {
    format!(
        "assembly of stack {} stopped at T-{} (position {} of {}): {why}",
        p.stack.name,
        m.task,
        m.position,
        p.members.len()
    )
}

/// What `T_k` is compared with for the merge base: the member below, or the trunk.
fn below(p: &Prepared, i: usize) -> (&str, String) {
    match i.checked_sub(1) {
        None => (
            p.trunk_sha.as_str(),
            format!("the trunk ({})", short(&p.trunk_sha)),
        ),
        Some(j) => (
            p.members[j].tip.as_str(),
            format!(
                "T-{} (position {})",
                p.members[j].task, p.members[j].position
            ),
        ),
    }
}

/// `P_k` for every member, or the member that has none or several.
fn bases(s: &Scratch, p: &Prepared) -> Result<std::result::Result<Vec<String>, Stop>> {
    let mut out = Vec::new();
    for (i, m) in p.members.iter().enumerate() {
        let (other, label) = below(p, i);
        let found = merge_bases(s, &m.tip, other)?;
        match found.as_slice() {
            [one] => out.push(one.clone()),
            [] => {
                let report = stop_header(
                    p,
                    m,
                    &format!(
                        "its history shares no commit with {label}, so there is no base to \
                         apply its changes from. Rebuild it from {label}'s branch or the trunk"
                    ),
                );
                return Ok(Err(Stop {
                    task: m.task,
                    report,
                }));
            }
            many => {
                let list = many.iter().map(|b| short(b)).collect::<Vec<_>>().join(", ");
                let report = stop_header(
                    p,
                    m,
                    &format!(
                        "its history and {label}'s have {} merge bases ({list}), so its own \
                         changes cannot be told apart. Have the builder merge one into the other \
                         first (`sr stack send-back {} T-{} --file note.md`)",
                        many.len(),
                        p.stack.name,
                        m.task
                    ),
                );
                return Ok(Err(Stop {
                    task: m.task,
                    report,
                }));
            }
        }
    }
    Ok(Ok(out))
}

fn describe_commit(s: &Scratch, sha: &str) -> String {
    let subject = s
        .git(&["log", "-1", "--format=%s", "--end-of-options", sha], &[0])
        .map(|(_, o)| o)
        .unwrap_or_default();
    let subject: String = subject.chars().take(60).collect();
    format!("{} {}", short(sha), escape(&subject))
}

/// A foreign task's own commits (its range minus the trunk).
type ForeignSet = (i64, bool, HashSet<String>);

fn foreign_sets(s: &Scratch, trunk: &[String], foreign: &[Foreign]) -> Result<Vec<ForeignSet>> {
    foreign
        .iter()
        .map(|f| {
            let theirs = own_commits(s, &f.start_sha, &f.tip, trunk, false)?;
            Ok((f.task, f.canceled, theirs.into_iter().collect()))
        })
        .collect()
}

/// The first foreign task with a commit in `own`, and the shared commits.
fn foreign_hit(own: &[String], sets: &[ForeignSet]) -> Option<(i64, bool, Vec<String>)> {
    sets.iter().find_map(|(task, canceled, theirs)| {
        let hits: Vec<String> = own
            .iter()
            .filter(|c| theirs.contains(*c))
            .cloned()
            .collect();
        (!hits.is_empty()).then_some((*task, *canceled, hits))
    })
}

/// Builds every layer commit (objects only) from the bases `bases` of [`bases`].
fn build_with(s: &Scratch, repo: &Path, p: &Prepared, bases: &[String]) -> Result<Built> {
    let trunk = trunk_shas(repo, &p.stack.trunk)?;
    let foreign = foreign_sets(s, &trunk, &p.foreign)?;
    let mut parent = p.trunk_sha.clone();
    let mut parent_tree = tree_of(s, &parent)?;
    let mut layers = Vec::new();
    for (i, (m, base)) in p.members.iter().zip(bases).enumerate() {
        let stop = |why: String| {
            Ok(Built::Stop(Stop {
                task: m.task,
                report: stop_header(p, m, &why),
            }))
        };
        let own = own_commits(s, base, &m.tip, &trunk, false)?;

        // The foreign-commit backstop runs before any merge.
        if let Some((task, canceled, hits)) = foreign_hit(&own, &foreign) {
            let shown: Vec<String> = hits
                .iter()
                .take(MAX_COMMITS)
                .map(|c| describe_commit(s, c))
                .collect();
            let more = hits.len().saturating_sub(MAX_COMMITS);
            let more = if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            };
            return stop(format!(
                "its commits include work of T-{task}, which is {} and not a layer of this \
                 stack: {}{more}. Rebuild T-{} without them, or put T-{task} in the stack \
                 below it",
                if canceled { "canceled" } else { "open" },
                shown.join("; "),
                m.task
            ));
        }

        let merged = s.merge_tree_report(&parent, &m.tip, Some(base))?;
        let tree = match merged {
            Merged::Clean(t) => t,
            Merged::Conflict(paths) => {
                let mut listed: Vec<String> = paths
                    .iter()
                    .take(MAX_PATHS)
                    .map(|x| format!("  {}", escape(x)))
                    .collect();
                if paths.len() > MAX_PATHS {
                    listed.push(format!("  and {} more", paths.len() - MAX_PATHS));
                }
                let pred = match i.checked_sub(1) {
                    Some(j) => format!("`{}`", p.members[j].branch),
                    None => format!("the trunk `{}`", p.stack.trunk),
                };
                return stop(format!(
                    "its own changes conflict with layer {i}.\nconflicting paths ({}):\n{}\n\
                     sides: layer {i} vs T-{} since {}\n\
                     Send it back to resolve: `sr stack send-back {} T-{} --file note.md`, with a \
                     note to merge {pred} (or the trunk) and resolve the conflicts.",
                    paths.len(),
                    listed.join("\n"),
                    m.task,
                    short(base),
                    p.stack.name,
                    m.task
                ));
            }
        };
        if tree == parent_tree {
            return stop(format!(
                "it adds nothing on top of layer {i}: the merged tree is that layer's own. An \
                 empty layer makes an empty pull request; take it out with `sr stack remove {} \
                 T-{}` or give it work",
                p.stack.name, m.task
            ));
        }

        // The lead message, author and date of the first commit that is not noise.
        let (lead_message, author) = match p.leads.get(&m.task) {
            Some(text) => (
                text.clone(),
                (
                    p.ident.name.clone(),
                    p.ident.email.clone(),
                    p.ident.date.clone(),
                ),
            ),
            None => {
                let mut chosen = None;
                for c in own_commits(s, base, &m.tip, &trunk, true)? {
                    let info = commit_info(s, &c)?;
                    if !is_noise(&info.message) {
                        chosen = Some(info);
                        break;
                    }
                }
                match chosen {
                    Some(c) => (c.message, (c.name, c.email, c.date)),
                    None => {
                        return stop(format!(
                            "every commit of its own is a fixup, squash, review-response or \
                             merge commit, so there is no message for its layer. Pass \
                             `--lead-message T-{}=PATH` (a UTF-8 file) to `sr stack assemble {}`",
                            m.task, p.stack.name
                        ));
                    }
                }
            }
        };
        let Some(message) = with_trailer(s, &lead_message, m.task)? else {
            return stop(format!(
                "its lead commit message holds an `sr-task:` line of its own, which sr's trailer \
                 must be the only one of. Pass `--lead-message T-{}=PATH` to `sr stack assemble \
                 {}` with a message without it",
                m.task, p.stack.name
            ));
        };

        let sha = commit_layer(s, repo, &tree, &parent, &message, &author, &p.ident, p.sign)?;
        layers.push(LayerRow {
            assembly: 0,
            position: m.position,
            task: m.task,
            branch: stack::layer_branch(p.stack.id, &p.stack.name, m.position, m.task),
            sha: sha.clone(),
            tree: tree.clone(),
            source_tip: m.tip.clone(),
            merge_base: base.clone(),
        });
        parent = sha;
        parent_tree = tree;
    }
    Ok(Built::Layers(layers))
}

/// Commits `tree` on `parent`. Unsigned in the scratch repo; with signing, in the real repo so
/// the user's own signing setup applies.
#[allow(clippy::too_many_arguments)]
fn commit_layer(
    s: &Scratch,
    repo: &Path,
    tree: &str,
    parent: &str,
    message: &str,
    author: &(String, String, String),
    committer: &Ident,
    sign: bool,
) -> Result<String> {
    let env = [
        ("GIT_AUTHOR_NAME", author.0.as_str()),
        ("GIT_AUTHOR_EMAIL", author.1.as_str()),
        ("GIT_AUTHOR_DATE", author.2.as_str()),
        ("GIT_COMMITTER_NAME", committer.name.as_str()),
        ("GIT_COMMITTER_EMAIL", committer.email.as_str()),
        ("GIT_COMMITTER_DATE", committer.date.as_str()),
    ];
    if !sign {
        let (_, sha) = s.git_raw(
            &["commit-tree", tree, "-p", parent],
            &env,
            Some(message.as_bytes()),
            &[0],
        )?;
        return Ok(sha.trim().to_owned());
    }
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "--no-replace-objects",
            "commit-tree",
            "-S",
            tree,
            "-p",
            parent,
        ])
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git commit-tree -S")?;
    let mut pipe = child.stdin.take().expect("piped stdin");
    let bytes = message.as_bytes().to_vec();
    let writer = std::thread::spawn(move || {
        let _ = pipe.write_all(&bytes);
    });
    let out = child.wait_with_output()?;
    let _ = writer.join();
    if !out.status.success() {
        bail!(
            "signing the layer commit failed (commit.gpgsign is on): {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Step 1: every layer commit as an object. A crash after it leaves unreachable objects only.
pub fn build_layers(repo: &Path, p: &Prepared) -> Result<Built> {
    require_git_version(repo)?;
    let s = Scratch::writing(repo)?;
    match bases(&s, p)? {
        Ok(b) => build_with(&s, repo, p, &b),
        Err(stop) => Ok(Built::Stop(stop)),
    }
}

// ---- steps 2 to 4 ---------------------------------------------------------------------------

/// Step 2: the intent. Re-checks, in one IMMEDIATE transaction, that the stack is unpushed, has
/// no pending assembly and the same layer members; returns the new assembly's number.
pub fn record_intent(conn: &mut Connection, p: &Prepared, layers: &mut [LayerRow]) -> Result<i64> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let seen: Vec<i64> = p.members.iter().map(|m| m.task).collect();
    if stack::is_pushed(&tx, p.stack.id)?
        || pending_of(&tx, p.stack.id)?.is_some()
        || stack::layer_members(&tx, p.stack.id)? != seen
    {
        bail!(
            "stack {} changed while sr was assembling it; nothing was recorded. Rerun \
             `sr stack assemble {}`",
            p.stack.name,
            p.stack.name
        );
    }
    let n: i64 = tx.query_row(
        "SELECT coalesce(max(n), 0) + 1 FROM stack_assembly WHERE stack_id = ?1",
        params![p.stack.id],
        |r| r.get(0),
    )?;
    tx.execute(
        "INSERT INTO stack_assembly(stack_id, n, state, trunk_sha) VALUES (?1, ?2, 'pending', ?3)",
        params![p.stack.id, n, p.trunk_sha],
    )?;
    for l in layers.iter_mut() {
        l.assembly = n;
        tx.execute(
            "INSERT INTO stack_layer(stack_id, assembly, position, task_id, branch, sha, tree,
                                     source_tip, merge_base)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                p.stack.id,
                n,
                l.position,
                l.task,
                l.branch,
                l.sha,
                l.tree,
                l.source_tip,
                l.merge_base
            ],
        )?;
    }
    tx.commit()?;
    Ok(n)
}

/// A layer ref name and its current value.
type RefNow = (String, Option<String>);

/// Reads each layer ref and says which one is at a value that is neither the layer's sha, the
/// previous complete assembly's sha for that name, nor absent.
fn check_refs(
    repo: &Path,
    conn: &Connection,
    stack_id: i64,
    layers: &[LayerRow],
) -> Result<std::result::Result<Vec<RefNow>, Moved>> {
    let mut now = Vec::new();
    for l in layers {
        let cur = ref_value(repo, &l.refname())?;
        let previous = previous_sha(conn, stack_id, &l.branch)?;
        if let Some(c) = &cur
            && *c != l.sha
            && Some(c) != previous.as_ref()
        {
            return Ok(Err(Moved {
                branch: l.branch.clone(),
                now: c.clone(),
                wanted: l.sha.clone(),
                previous,
            }));
        }
        now.push((l.refname(), cur));
    }
    Ok(Ok(now))
}

/// Step 3: every layer ref to its sha in one `update-ref` transaction, each compared with the
/// value just read. Any mismatch aborts them all.
pub fn write_refs(
    repo: &Path,
    conn: &Connection,
    stack_id: i64,
    layers: &[LayerRow],
) -> Result<std::result::Result<(), Moved>> {
    let current = match check_refs(repo, conn, stack_id, layers)? {
        Ok(c) => c,
        Err(moved) => return Ok(Err(moved)),
    };
    let mut script = String::new();
    for (l, (refname, cur)) in layers.iter().zip(&current) {
        match cur {
            Some(c) if *c == l.sha => script.push_str(&format!("verify {refname} {}\n", l.sha)),
            Some(c) => script.push_str(&format!("update {refname} {} {c}\n", l.sha)),
            None => script.push_str(&format!(
                "update {refname} {} {}\n",
                l.sha,
                "0".repeat(l.sha.len())
            )),
        }
    }
    git_no_hooks(
        repo,
        &["update-ref", "-m", "sr stack assemble", "--stdin"],
        &script,
    )
    .context("moving the layer refs; none was changed")?;
    Ok(Ok(()))
}

/// Step 4: marks assembly `n` complete and records `stack_assembled` on the stack task.
pub fn confirm(
    conn: &mut Connection,
    stack: &Stack,
    n: i64,
    trunk_sha: &str,
    layers: &[LayerRow],
    how: Option<&str>,
) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let changed = tx.execute(
        "UPDATE stack_assembly SET state = 'complete'
         WHERE stack_id = ?1 AND n = ?2 AND state = 'pending'",
        params![stack.id, n],
    )?;
    if changed != 1 {
        bail!("assembly {n} of stack {} is no longer pending", stack.name);
    }
    let top = layers.last().map_or("", |l| l.sha.as_str());
    let mut body = format!(
        "assembly {n}, trunk {trunk_sha}, {} layers, top {top}",
        layers.len()
    );
    if let Some(how) = how {
        body.push_str(&format!("; {how}"));
    }
    store::add_event(
        &tx,
        stack.carrier,
        None,
        "stack_assembled",
        "sr",
        Some(&body),
        None,
    )?;
    tx.commit()?;
    Ok(())
}

/// Deletes the layer refs earlier assemblies made and assembly `n` does not name, each by CAS
/// against the sha its latest naming row recorded. A ref that moved is kept and reported.
pub fn sweep_stale(conn: &Connection, repo: &Path, stack: &Stack, n: i64) -> Result<()> {
    let keep: HashSet<String> = layers_of(conn, stack.id, n)?
        .into_iter()
        .map(|l| l.branch)
        .collect();
    let stale: Vec<(String, String)> = conn
        .prepare(
            "SELECT l.branch,
                    (SELECT l2.sha FROM stack_layer l2
                     JOIN stack_assembly a2 ON a2.stack_id = l2.stack_id AND a2.n = l2.assembly
                     WHERE l2.stack_id = l.stack_id AND l2.branch = l.branch
                       AND a2.state IN ('complete', 'abandoned')
                     ORDER BY l2.assembly DESC LIMIT 1)
             FROM stack_layer l JOIN stack_assembly a ON a.stack_id = l.stack_id AND a.n = l.assembly
             WHERE l.stack_id = ?1 AND l.assembly <> ?2 AND a.state IN ('complete', 'abandoned')
             GROUP BY l.branch",
        )?
        .query_map(params![stack.id, n], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (branch, recorded) in stale.into_iter().filter(|(b, _)| !keep.contains(b)) {
        let refname = format!("refs/heads/{branch}");
        let Some(now) = ref_value(repo, &refname)? else {
            continue;
        };
        if now == recorded {
            match git_no_hooks(repo, &["update-ref", "-d", &refname, &recorded], "") {
                Ok(()) => continue,
                Err(e) => {
                    errln!("sr: warning: could not delete the stale layer ref {branch}: {e:#}")
                }
            }
        }
        let body = format!("kept {refname}: it is at {now}, not the {recorded} sr recorded for it");
        let seen: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM task_event
                            WHERE task_id = ?1 AND kind = 'stack_layer_kept' AND body = ?2)",
            params![stack.carrier, body],
            |r| r.get(0),
        )?;
        if !seen {
            store::add_event(
                conn,
                stack.carrier,
                None,
                "stack_layer_kept",
                "sr",
                Some(&body),
                None,
            )?;
        }
    }
    Ok(())
}

/// Resolves a `pending` assembly: adopts it (refs, confirm, sweep) when no ref has been moved
/// by someone else, else marks it `abandoned` and changes no ref.
pub fn resolve_pending(conn: &mut Connection, repo: &Path, stack: &Stack) -> Result<Pending> {
    let Some((n, trunk_sha)) = pending_of(conn, stack.id)? else {
        return Ok(Pending::Nothing);
    };
    let layers = layers_of(conn, stack.id, n)?;
    match write_refs(repo, conn, stack.id, &layers)? {
        Ok(()) => {
            confirm(
                conn,
                stack,
                n,
                &trunk_sha,
                &layers,
                Some("adopted after an interrupted assembly"),
            )?;
            sweep_stale(conn, repo, stack, n)?;
            Ok(Pending::Adopted(n))
        }
        Err(moved) => {
            let text = format!(
                "assembly {n} of stack {} was abandoned: {}. No ref was changed; move or delete \
                 that ref, then run `sr stack assemble {}` again",
                stack.name,
                moved.text(Some(n)),
                stack.name
            );
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE stack_assembly SET state = 'abandoned'
                 WHERE stack_id = ?1 AND n = ?2 AND state = 'pending'",
                params![stack.id, n],
            )?;
            store::add_event(
                &tx,
                stack.carrier,
                None,
                "stack_assembly_abandoned",
                "sr",
                Some(&text),
                None,
            )?;
            tx.commit()?;
            Ok(Pending::Abandoned(text))
        }
    }
}

fn record_stop(conn: &Connection, stack: &Stack, stop: &Stop) -> Result<()> {
    let limit = crate::pipeline::MAX_REPORT_BYTES;
    let mut body = stop.report.clone();
    if body.len() > limit {
        let mut end = limit;
        while !body.is_char_boundary(end) {
            end -= 1;
        }
        body.truncate(end);
    }
    store::add_event(conn, stack.carrier, None, STOPPED, "sr", Some(&body), None)?;
    Ok(())
}

/// The assembly itself: pending first, then the up-to-date test, the build and the four write
/// steps, then the stale-ref sweep. The caller has checked every precondition.
pub fn run_assembly(conn: &mut Connection, repo: &Path, p: &Prepared) -> Result<Outcome> {
    if let Pending::Abandoned(text) = resolve_pending(conn, repo, &p.stack)? {
        bail!(text);
    }
    require_git_version(repo)?;
    let s = Scratch::writing(repo)?;
    let found = match bases(&s, p)? {
        Ok(b) => b,
        Err(stop) => {
            record_stop(conn, &p.stack, &stop)?;
            return Ok(Outcome::Stopped(stop));
        }
    };
    if let Some(done) = latest_complete(conn, p.stack.id)?
        && p.leads.is_empty()
        && done.trunk_sha == p.trunk_sha
        && done.layers.len() == p.members.len()
        && done
            .layers
            .iter()
            .zip(p.members.iter().zip(&found))
            .all(|(l, (m, base))| {
                l.task == m.task && l.source_tip == m.tip && l.merge_base == *base
            })
    {
        for l in &done.layers {
            let now = ref_value(repo, &l.refname())?;
            if now.as_deref() != Some(l.sha.as_str()) {
                bail!(
                    "stack {} is assembled (assembly {}), but {} is at {} instead of {}; \
                     reset or delete the ref and rerun, or change a member so sr assembles again",
                    p.stack.name,
                    done.n,
                    l.refname(),
                    now.as_deref().unwrap_or("nothing"),
                    l.sha
                );
            }
        }
        return Ok(Outcome::UpToDate(done));
    }
    let mut layers = match build_with(&s, repo, p, &found)? {
        Built::Layers(l) => l,
        Built::Stop(stop) => {
            record_stop(conn, &p.stack, &stop)?;
            return Ok(Outcome::Stopped(stop));
        }
    };
    if let Err(moved) = check_refs(repo, conn, p.stack.id, &layers)? {
        bail!(
            "{}; sr will not overwrite it. Move or delete that ref, then rerun \
             `sr stack assemble {}`",
            moved.text(None),
            p.stack.name
        );
    }
    let n = record_intent(conn, p, &mut layers)?;
    if let Err(e) = write_refs(repo, conn, p.stack.id, &layers).and_then(|r| match r {
        Ok(()) => Ok(()),
        Err(m) => bail!("{}", m.text(Some(n))),
    }) {
        // The recovery rule decides: adopt if no ref is at a third value, else abandon.
        return match resolve_pending(conn, repo, &p.stack) {
            Ok(Pending::Abandoned(text)) => bail!(text),
            Ok(Pending::Adopted(n)) => {
                let done = latest_complete(conn, p.stack.id)?.context("adopted assembly")?;
                debug_assert_eq!(done.n, n);
                Ok(Outcome::Assembled(done))
            }
            Ok(Pending::Nothing) => Err(e),
            Err(again) => Err(again.context(format!("{e:#}"))),
        };
    }
    confirm(conn, &p.stack, n, &p.trunk_sha, &layers, None)?;
    sweep_stale(conn, repo, &p.stack, n)?;
    Ok(Outcome::Assembled(Complete {
        n,
        trunk_sha: p.trunk_sha.clone(),
        layers,
    }))
}

// ---- member cleanup test (wired in by a later change) ---------------------------------------

/// Whether the layer still holds `member_tip`: replaying the member's own changes on the layer
/// from the recorded merge base is clean and yields the layer's recorded tree. False when the
/// member branch moved after assembly.
pub fn layer_holds(repo: &Path, layer: &LayerRow, member_tip: &str) -> Result<bool> {
    require_git_version(repo)?;
    let s = Scratch::new(repo)?;
    let merged = s.merge_tree(&layer.sha, member_tip, Some(&layer.merge_base))?;
    Ok(merged.as_deref() == Some(layer.tree.as_str()))
}

// ---- send-back report -----------------------------------------------------------------------

/// The latest stop report that names `task`, unless an assembly completed since it.
pub fn stop_report_for(conn: &Connection, stack: &Stack, task: i64) -> Result<Option<String>> {
    let marker = format!(" stopped at T-{task} (");
    let reports: Vec<(i64, String)> = conn
        .prepare(
            "SELECT id, body FROM task_event WHERE task_id = ?1 AND kind = ?2 ORDER BY id DESC",
        )?
        .query_map(params![stack.carrier, STOPPED], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let Some((id, body)) = reports.into_iter().find(|(_, b)| {
        b.lines()
            .next()
            .is_some_and(|first| first.contains(&marker))
    }) else {
        return Ok(None);
    };
    let completed_since: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM task_event
                        WHERE task_id = ?1 AND kind = 'stack_assembled' AND id > ?2)",
        params![stack.carrier, id],
        |r| r.get(0),
    )?;
    Ok((!completed_since).then_some(body))
}

// ---- the command ----------------------------------------------------------------------------

fn parse_leads(members: &[i64], specs: &[String]) -> Result<HashMap<i64, String>> {
    let mut out = HashMap::new();
    for spec in specs {
        let (task, path) = spec
            .split_once('=')
            .with_context(|| format!("--lead-message {spec:?}: want T-n=PATH"))?;
        let id = store::parse_task_id(task)?;
        if !members.contains(&id) {
            bail!("--lead-message {spec:?}: T-{id} is not a layer member of this stack");
        }
        if out.contains_key(&id) {
            bail!("--lead-message names T-{id} twice");
        }
        let text = stack::read_text(Path::new(path), "lead message")
            .with_context(|| format!("--lead-message for T-{id}"))?;
        out.insert(id, text);
    }
    Ok(out)
}

/// Checks one member and returns its validated tip, or what is wrong with it.
pub(crate) fn check_member(
    ctx: &Ctx,
    repo: &Path,
    id: i64,
    k: usize,
    n: usize,
) -> Result<std::result::Result<Input, Vec<String>>> {
    let conn = &ctx.conn;
    let at = format!("T-{id} (position {k} of {n})");
    let t = flow::load_task(conn, id)?;
    let mut bad = Vec::new();
    let (Some(branch), Some(_)) = (t.branch.clone(), t.start_sha.as_deref()) else {
        return Ok(Err(vec![format!(
            "{at} has not started; start it with `sr task start T-{id}`"
        )]));
    };
    let facts = status::load_facts(conn, id)?;
    if facts.attempts.iter().any(|a| a.is_running()) {
        bad.push(format!(
            "{at} has a worker running; wait for it to finish (`sr task show T-{id}`)"
        ));
    }
    let tip = stack::branch_tip(repo, &branch)?;
    let mut tip_ok = None;
    if t.kind == "misc" {
        match facts.attempts.last() {
            Some(a) if a.is_succeeded() => {}
            Some(_) => bad.push(format!(
                "{at} is a misc task whose latest attempt did not succeed; rerun it or take it \
                 out with `sr stack remove`"
            )),
            None => bad.push(format!("{at} is a misc task with no attempt yet")),
        }
        match (&tip, t.worktree()) {
            (Some(tp), Ok(wt)) => {
                let head = flow::head(wt)?;
                if head != *tp {
                    bad.push(format!(
                        "{at}: its worktree HEAD {head} is not its branch tip {tp}; commit or \
                         reset it"
                    ));
                } else {
                    tip_ok = Some(tp.clone());
                }
            }
            (None, _) => bad.push(format!("{at}: its branch {branch} no longer exists")),
            (_, Err(e)) => bad.push(format!("{at}: {e:#}")),
        }
    } else {
        let stage = pipeline::derive_stage(&pipeline::load(conn, id)?);
        let st = status::derive(&facts);
        if stage != Some(Stage::AwaitingAssembly) || st != Status::Ready {
            if !bad.iter().any(|b| b.contains("worker running")) {
                bad.push(format!(
                    "{at} is at stage {} (status {st}), not awaiting_assembly; run `sr task \
                     advance T-{id}` to move it along, or wait for its worker",
                    stage.map_or("-", |s| s.as_str())
                ));
            }
        } else if let Some(moved) = flow::check_ready_head(conn, id)? {
            bad.push(format!("{at}: {moved}; run `sr task advance T-{id}`"));
        } else if let Some(validated) = flow::validated_head(conn, id)? {
            match &tip {
                Some(tp) if *tp == validated => tip_ok = Some(validated),
                Some(tp) => {
                    let msg = flow::record_head_moved(conn, id, &validated, tp, "branch tip")?;
                    bad.push(format!(
                        "{at}: {}; run `sr task advance T-{id}`",
                        msg.unwrap_or_default()
                    ));
                }
                None => bad.push(format!("{at}: its branch {branch} no longer exists")),
            }
        } else {
            bad.push(format!("{at} has no validated commit"));
        }
    }
    match t.worktree() {
        Ok(wt) => {
            let (tracked, untracked) = flow::changes(wt)?;
            if !tracked.is_empty() || !untracked.is_empty() {
                let first = tracked
                    .iter()
                    .chain(&untracked)
                    .next()
                    .map_or(String::new(), |l| escape(l));
                bad.push(format!(
                    "{at} has uncommitted work in its worktree ({} tracked, {} untracked; e.g. \
                     {first}); commit or clean it first",
                    tracked.len(),
                    untracked.len()
                ));
            }
        }
        Err(e) => bad.push(format!("{at}: {e:#}")),
    }
    match (bad.is_empty(), tip_ok) {
        (true, Some(tip)) => Ok(Ok(Input {
            task: id,
            position: k as i64,
            tip,
            branch,
        })),
        _ => Ok(Err(bad)),
    }
}

/// Tasks of the stack's repo that are canceled, or open and not layer members of this stack,
/// with a branch to check.
fn foreign_tasks(
    conn: &Connection,
    repo: &Path,
    stack: &Stack,
    members: &[i64],
) -> Result<Vec<Foreign>> {
    let rows: Vec<(i64, String, String)> = conn
        .prepare(
            "SELECT t.id, t.branch, t.start_sha FROM task t
             JOIN workspace w ON w.id = t.workspace_id
             WHERE w.repo_id = (SELECT repo_id FROM workspace WHERE id = ?1)
               AND t.kind IN ('build', 'debug', 'misc')
               AND t.branch IS NOT NULL AND t.start_sha IS NOT NULL
             ORDER BY t.id",
        )?
        .query_map(params![stack.workspace_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (id, branch, start_sha) in rows {
        if members.contains(&id) {
            continue;
        }
        let canceled = match status::task_status(conn, id)? {
            Status::Done => continue,
            Status::Canceled => true,
            _ => false,
        };
        // A branch that is gone cannot be checked; the membership rules stop that case earlier.
        let Some(tip) = stack::branch_tip(repo, &branch)? else {
            continue;
        };
        out.push(Foreign {
            task: id,
            canceled,
            start_sha,
            tip,
        });
    }
    Ok(out)
}

/// The trunk commit assembly builds on: fetched, with an origin, else the local branch.
fn trunk_commit(repo: &Path, stack: &Stack, has_origin: bool) -> Result<String> {
    crate::flow::check_base_name(repo, &stack.trunk)?;
    let trunk = &stack.trunk;
    if !has_origin {
        return raw_commit(repo, &format!("refs/heads/{trunk}")).with_context(|| {
            format!("the trunk {trunk} does not exist and the repo has no origin")
        });
    }
    let tracking = format!("refs/remotes/origin/{trunk}");
    let refspec = format!("+refs/heads/{trunk}:{tracking}");
    let fetched = git::fetch_by(
        repo,
        &["fetch", "--quiet", "--no-tags", "origin", &refspec],
        &[&tracking],
        Some(Instant::now() + FETCH_TIMEOUT),
    );
    match fetched {
        Ok((true, _, _)) => {}
        Ok((false, _, stderr)) => bail!(
            "could not fetch origin/{trunk}: {}; assembly never uses a stale trunk. Fix the \
             remote and rerun",
            if stderr.is_empty() {
                "git fetch failed"
            } else {
                &stderr
            }
        ),
        Err(e) => bail!(
            "could not fetch origin/{trunk}: {e:#}; assembly never uses a stale trunk. Fix the \
             remote and rerun"
        ),
    }
    raw_commit(repo, &tracking).with_context(|| format!("reading origin/{trunk} after the fetch"))
}

/// `sr stack assemble`.
pub fn assemble_cmd(
    ctx: &mut Ctx,
    name: &str,
    leads: &[String],
    gate_file: Option<&Path>,
    workspace: Option<&str>,
) -> Result<()> {
    stack::refuse_worker(ctx, "sr stack assemble")?;
    let w = stack::locate(ctx, workspace)?;
    let st = stack::require_stack(&ctx.conn, w.ws, name)?;
    ctx.ingest();
    refuse_while_gating(&ctx.conn, &st)?;
    // The gate text is resolved before anything is written, so none or a bad one writes nothing.
    let gate = crate::gate::resolve(&ctx.conn, &st, gate_file)?;

    let mut adopted = None;
    match resolve_pending(&mut ctx.conn, &w.repo, &st)? {
        Pending::Nothing => {}
        Pending::Adopted(n) => adopted = Some(n),
        Pending::Abandoned(text) => bail!(text),
    }
    if stack::is_closed(&ctx.conn, &st)? {
        bail!(
            "stack {name} is closed (its stack task T-{} is done or canceled)",
            st.carrier
        );
    }
    if stack::is_pushed(&ctx.conn, st.id)? {
        bail!(
            "stack {name} is pushed; re-assembly after a push is a later change (T-149 section \
             10), so `sr stack assemble` is refused"
        );
    }
    let fixes: i64 = ctx.conn.query_row(
        "SELECT count(*) FROM stack_member WHERE stack_id = ?1 AND fixes_task_id IS NOT NULL",
        params![st.id],
        |r| r.get(0),
    )?;
    if fixes > 0 {
        bail!("stack {name} has fix members, which exist only after a push; assembly is refused");
    }
    let members = stack::layer_members(&ctx.conn, st.id)?;
    if members.is_empty() {
        bail!("stack {name} has no layer members; add some with `sr stack add {name} T-n...`");
    }
    let lead_texts = parse_leads(&members, leads)?;

    let mut inputs = Vec::new();
    let mut problems = Vec::new();
    for (i, id) in members.iter().enumerate() {
        match check_member(ctx, &w.repo, *id, i + 1, members.len())? {
            Ok(input) => inputs.push(input),
            Err(mut bad) => problems.append(&mut bad),
        }
    }
    if !problems.is_empty() {
        bail!(
            "stack {name} was not assembled; nothing was written:\n  - {}",
            problems.join("\n  - ")
        );
    }

    let has_origin = flow::load_task(&ctx.conn, st.carrier)?.remote.is_some();
    let trunk_sha = trunk_commit(&w.repo, &st, has_origin)?;
    let prepared = Prepared {
        foreign: foreign_tasks(&ctx.conn, &w.repo, &st, &members)?,
        ident: committer_ident(&w.repo)?,
        sign: wants_signing(&w.repo)?,
        stack: st.clone(),
        members: inputs,
        trunk_sha,
        leads: lead_texts,
    };
    let outcome = run_assembly(&mut ctx.conn, &w.repo, &prepared)?;
    if let Some(n) = adopted {
        outln!("adopted assembly {n} after an interrupted assembly");
    }
    let done = match outcome {
        Outcome::Stopped(stop) => bail!("{}", stop.report),
        Outcome::UpToDate(done) => {
            outln!(
                "stack {name} is already assembled at assembly {} (top {}); nothing was recomputed",
                done.n,
                short(done.top())
            );
            done
        }
        Outcome::Assembled(done) => {
            outln!(
                "assembled stack {name}: assembly {}, trunk {}, {} layers",
                done.n,
                short(&done.trunk_sha),
                done.layers.len()
            );
            for l in &done.layers {
                outln!(
                    "{:>2} T-{:<5} {}  {}",
                    l.position,
                    l.task,
                    short(&l.sha),
                    l.branch
                );
            }
            outln!("top {}; nothing was pushed", short(done.top()));
            done
        }
    };
    let plan = crate::gate::ensure_plan(&mut ctx.conn, &st, &gate).with_context(|| {
        format!(
            "assembly {} is complete, but the gate plan was not written; rerun `sr stack \
             assemble {name}` to retry",
            done.n
        )
    })?;
    let stage = pipeline::derive_stage(&pipeline::load(&ctx.conn, st.carrier)?);
    outln!("{}", crate::gate::plan_lines(&st, &plan, stage));
    if plan.file_unrecorded {
        outln!(
            "note: the gate file's text equals the current gate, so no revision was written and \
             the stack still follows the repo setting; change the file's text to make it the \
             stack's own gate"
        );
    }
    ensure_stack_worktree(ctx, &w.repo, &st, &done).with_context(|| {
        format!(
            "assembly {} is complete, but the stack task's worktree is not set up; rerun \
             `sr stack assemble {name}` to retry",
            done.n
        )
    })
}

/// Refuses while a validator or adjudicator of the stack task runs: assembly would move the
/// worktree under it.
fn refuse_while_gating(conn: &Connection, stack: &Stack) -> Result<()> {
    let facts = pipeline::load(conn, stack.carrier)?;
    let Some(running) = facts.attempts.iter().rev().find(|a| a.facts.is_running()) else {
        return Ok(());
    };
    let dispatch: String = conn
        .query_row(
            "SELECT coalesce(orca_dispatch_id, '') FROM attempt WHERE id = ?1",
            params![running.id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_default();
    bail!(
        "stack {}'s {} is running ({dispatch}); assembling now would move its worktree under it. \
         Wait for it to finish, then rerun `sr stack assemble {}`; nothing was written",
        stack.name,
        if running.role == pipeline::Role::Adjudicator {
            "adjudicator"
        } else {
            "gate validator"
        },
        stack.name
    );
}

// ---- the stack task's detached worktree -----------------------------------------------------

/// Makes sure `<repo>/.claude/worktrees/t-<carrier>` exists, detached at the top layer, trusted
/// and attached in Orca. A worktree that is dirty, on a branch or at an unknown commit is left
/// alone with a warning.
pub fn ensure_stack_worktree(ctx: &Ctx, repo: &Path, stack: &Stack, done: &Complete) -> Result<()> {
    let top = done.top();
    let carrier = stack.carrier;
    let recorded: Option<String> = ctx.conn.query_row(
        "SELECT worktree FROM task WHERE id = ?1",
        params![carrier],
        |r| r.get(0),
    )?;
    let path = match recorded {
        None => {
            let path = repo.join(".claude/worktrees").join(format!("t-{carrier}"));
            if path.exists() {
                bail!(
                    "{} already exists; sr will not reuse a path it did not record",
                    path.display()
                );
            }
            let wt = path.to_string_lossy().into_owned();
            git::run(repo, &["worktree", "add", "--detach", &wt, top])?;
            let tx = ctx.conn.unchecked_transaction()?;
            tx.execute(
                "UPDATE task SET worktree = ?2 WHERE id = ?1",
                params![carrier, wt],
            )?;
            store::add_event(
                &tx,
                carrier,
                None,
                "worktree_created",
                "sr",
                Some(&format!("{wt} (detached at {top}, assembly {})", done.n)),
                None,
            )?;
            tx.commit()?;
            wt
        }
        Some(wt) => {
            if !Path::new(&wt).is_dir() {
                errln!(
                    "sr: warning: the stack task's worktree {wt} is missing; sr will not \
                     recreate it over existing state"
                );
                return Ok(());
            }
            move_worktree(ctx, stack, &wt, done)?;
            wt
        }
    };
    let (ws_id, ws_path, repo_root): (i64, String, String) = ctx.conn.query_row(
        "SELECT w.id, w.path, r.path FROM task t JOIN workspace w ON w.id = t.workspace_id
         JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
        params![carrier],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let mut step = "trust";
    app::attach_worktree(
        ctx,
        &app::Attach {
            id: carrier,
            ws_id,
            repo_root: &repo_root,
            worktree: &path,
            ws_path: &ws_path,
            display: &format!("T-{carrier}: Stack {}", stack.name),
            rerun: &format!("sr stack assemble {}", stack.name),
        },
        &mut step,
    )
    .map_err(|e| {
        let _ = store::add_event(
            &ctx.conn,
            carrier,
            None,
            "stack_worktree_failed",
            "sr",
            Some(&format!("{step}: {e:#}")),
            None,
        );
        e.context(format!("step {step}"))
    })
}

/// Moves a recorded worktree to the new top when it is detached, clean and at an earlier
/// assembly's top; warns and leaves it alone otherwise.
fn move_worktree(ctx: &Ctx, stack: &Stack, wt: &str, done: &Complete) -> Result<()> {
    if let Err(why) = try_move_worktree(ctx, stack, wt, done)? {
        errln!(
            "sr: warning: the stack task's worktree {wt} stays at {} (the top is {}): {why}",
            short(&flow::head(wt)?),
            short(done.top())
        );
    }
    Ok(())
}

/// As [`move_worktree`], returning why it stayed instead of warning.
pub(crate) fn try_move_worktree(
    ctx: &Ctx,
    stack: &Stack,
    wt: &str,
    done: &Complete,
) -> Result<std::result::Result<(), String>> {
    let top = done.top();
    let head = flow::head(wt)?;
    if head == top {
        return Ok(Ok(()));
    }
    let detached = !git::run_status(Path::new(wt), &["symbolic-ref", "--quiet", "HEAD"])?.0;
    if !detached {
        return Ok(Err("it is on a branch".to_owned()));
    }
    let (tracked, untracked) = flow::changes(wt)?;
    if !tracked.is_empty() || !untracked.is_empty() {
        return Ok(Err("it has uncommitted changes".to_owned()));
    }
    let earlier: bool = ctx.conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM stack_layer l
             WHERE l.stack_id = ?1 AND l.sha = ?2 AND l.position =
                   (SELECT max(position) FROM stack_layer
                    WHERE stack_id = l.stack_id AND assembly = l.assembly))",
        params![stack.id, head],
        |r| r.get(0),
    )?;
    if !earlier {
        return Ok(Err(
            "it is at a commit that is not the top of an assembly of this stack".to_owned(),
        ));
    }
    git::run(Path::new(wt), &["checkout", "--quiet", "--detach", top])?;
    store::add_event(
        &ctx.conn,
        stack.carrier,
        None,
        "worktree_moved",
        "sr",
        Some(&format!(
            "{wt} moved from {head} to {top} (assembly {})",
            done.n
        )),
        None,
    )?;
    Ok(Ok(()))
}

// ---- stack show -----------------------------------------------------------------------------

#[derive(Serialize)]
pub struct LayerJson {
    pub position: i64,
    pub task: String,
    pub branch: String,
    pub sha: String,
    pub source_tip: String,
    pub merge_base: String,
}

#[derive(Serialize)]
pub struct AssemblyJson {
    pub n: i64,
    pub state: &'static str,
    pub trunk_sha: String,
    pub layers: Vec<LayerJson>,
}

impl From<&Complete> for AssemblyJson {
    fn from(c: &Complete) -> Self {
        AssemblyJson {
            n: c.n,
            state: "complete",
            trunk_sha: c.trunk_sha.clone(),
            layers: c
                .layers
                .iter()
                .map(|l| LayerJson {
                    position: l.position,
                    task: format!("T-{}", l.task),
                    branch: l.branch.clone(),
                    sha: l.sha.clone(),
                    source_tip: l.source_tip.clone(),
                    merge_base: l.merge_base.clone(),
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    fn git_env(dir: &Path, args: &[&str], env: &[(&str, &str)]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Dev")
            .env("GIT_AUTHOR_EMAIL", "dev@example.invalid")
            .env("GIT_COMMITTER_NAME", "Dev")
            .env("GIT_COMMITTER_EMAIL", "dev@example.invalid")
            .envs(env.iter().copied())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        git_env(dir, args, &[])
    }

    fn user() -> Ident {
        Ident {
            name: "Sr User".into(),
            email: "user@example.invalid".into(),
            date: "1700000000 +0000".into(),
        }
    }

    /// A repo on `main` with a stack `s` (id 1, stack task T-100) in an in-memory database.
    struct Fx {
        dir: tempfile::TempDir,
        conn: Connection,
        stack: Stack,
    }

    impl Fx {
        fn new() -> Fx {
            let dir = tempfile::tempdir().unwrap();
            let d = dir.path();
            git(d, &["init", "-q", "-b", "main"]);
            fs::write(d.join("base.txt"), "base\n").unwrap();
            let lines: String = (1..=12).map(|i| format!("line {i}\n")).collect();
            fs::write(d.join("shared.txt"), lines).unwrap();
            git(d, &["add", "-A"]);
            git(d, &["commit", "-q", "-m", "base"]);
            let conn = crate::db::open_memory().unwrap();
            conn.execute(
                "INSERT INTO repo(id, path, default_base) VALUES (1, ?1, 'main')",
                params![d.to_str().unwrap()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO workspace(id, orca_id, repo_id, path) VALUES (1, 'ws', 1, ?1)",
                params![d.to_str().unwrap()],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO task(id, workspace_id, title, kind) VALUES (100, 1, 'Stack s', 'stack')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO stack(id, workspace_id, name, trunk, carrier_task_id)
                 VALUES (1, 1, 's', 'main', 100)",
                [],
            )
            .unwrap();
            Fx {
                stack: Stack {
                    id: 1,
                    workspace_id: 1,
                    name: "s".into(),
                    trunk: "main".into(),
                    carrier: 100,
                },
                dir,
                conn,
            }
        }

        fn repo(&self) -> &Path {
            self.dir.path()
        }

        fn rev(&self, r: &str) -> String {
            git(self.repo(), &["rev-parse", r])
        }

        fn write(&self, file: &str, text: &str) {
            fs::write(self.repo().join(file), text).unwrap();
        }

        fn commit(&self, msg: &str) -> String {
            git(self.repo(), &["add", "-A"]);
            git(self.repo(), &["commit", "-q", "-m", msg]);
            self.rev("HEAD")
        }

        /// Checks out `name`, created or reset at `from`.
        fn branch(&self, name: &str, from: &str) {
            git(self.repo(), &["checkout", "-q", "-B", name, from]);
        }

        fn add_member(&self, task: i64, branch: &str) {
            let position: i64 = self
                .conn
                .query_row(
                    "SELECT coalesce(max(position), 0) + 1 FROM stack_member WHERE stack_id = 1",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            self.conn
                .execute(
                    "INSERT INTO task(id, workspace_id, title, kind, branch, start_sha)
                     VALUES (?1, 1, 'member', 'build', ?2, ?3)",
                    params![task, branch, self.rev("main")],
                )
                .unwrap();
            self.conn
                .execute(
                    "INSERT INTO stack_member(stack_id, task_id, position) VALUES (1, ?1, ?2)",
                    params![task, position],
                )
                .unwrap();
        }

        fn prepared(&self) -> Prepared {
            let members = stack::layer_members(&self.conn, 1)
                .unwrap()
                .into_iter()
                .zip(1..)
                .map(|(task, position)| {
                    let branch: String = self
                        .conn
                        .query_row(
                            "SELECT branch FROM task WHERE id = ?1",
                            params![task],
                            |r| r.get(0),
                        )
                        .unwrap();
                    Input {
                        task,
                        position,
                        tip: self.rev(&branch),
                        branch,
                    }
                })
                .collect();
            Prepared {
                stack: self.stack.clone(),
                members,
                trunk_sha: self.rev("main"),
                leads: HashMap::new(),
                foreign: Vec::new(),
                ident: user(),
                sign: false,
            }
        }

        fn run_with(&mut self, p: &Prepared) -> Result<Outcome> {
            run_assembly(&mut self.conn, self.dir.path(), p)
        }

        fn run(&mut self) -> Outcome {
            let p = self.prepared();
            run_assembly(&mut self.conn, self.dir.path(), &p).unwrap()
        }

        fn assembled(&mut self) -> Complete {
            match self.run() {
                Outcome::Assembled(c) => c,
                Outcome::UpToDate(_) => panic!("up to date, not assembled"),
                Outcome::Stopped(s) => panic!("stopped: {}", s.report),
            }
        }

        fn stopped(&mut self) -> Stop {
            match self.run() {
                Outcome::Stopped(s) => s,
                _ => panic!("expected a stop"),
            }
        }

        fn layer_refs(&self) -> Vec<String> {
            let out = git(
                self.repo(),
                &[
                    "for-each-ref",
                    "--format=%(refname:short)",
                    "refs/heads/sr/stack",
                ],
            );
            out.lines().map(str::to_owned).collect()
        }

        fn count(&self, sql: &str) -> i64 {
            self.conn.query_row(sql, [], |r| r.get(0)).unwrap()
        }

        fn events(&self, kind: &str) -> Vec<String> {
            self.conn
                .prepare("SELECT coalesce(body, '') FROM task_event WHERE task_id = 100 AND kind = ?1 ORDER BY id")
                .unwrap()
                .query_map(params![kind], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        }

        fn names(&self, a: &str, b: &str) -> String {
            git(self.repo(), &["diff", "--name-only", a, b])
        }
    }

    /// T-1 adds `a.txt`; T-2 branches from it and adds `b.txt`.
    fn two_layers(fx: &Fx) {
        fx.branch("sr/t-1", "main");
        fx.write("a.txt", "a1\n");
        fx.commit("feat(a): Add a");
        fx.branch("sr/t-2", "sr/t-1");
        fx.write("b.txt", "b\n");
        fx.commit("feat(b): Add b");
        fx.add_member(1, "sr/t-1");
        fx.add_member(2, "sr/t-2");
    }

    #[test]
    fn member_that_merged_its_predecessor_carries_only_its_own_work() {
        let mut fx = Fx::new();
        two_layers(&fx);
        fx.branch("sr/t-1", "sr/t-1");
        fx.write("a.txt", "a2\n");
        fx.commit("fix(a): Handle review");
        fx.branch("sr/t-2", "sr/t-2");
        git(fx.repo(), &["merge", "-q", "--no-edit", "sr/t-1"]);
        let t1 = fx.rev("sr/t-1");

        let done = fx.assembled();
        let (l1, l2) = (&done.layers[0], &done.layers[1]);
        assert_eq!(
            l2.merge_base, t1,
            "the merged predecessor commit is the base"
        );
        assert_eq!(
            git(fx.repo(), &["rev-parse", &format!("{}^", l1.sha)]),
            fx.rev("main")
        );
        assert_eq!(
            git(fx.repo(), &["rev-parse", &format!("{}^", l2.sha)]),
            l1.sha
        );
        assert_eq!(fx.names(&l1.sha, &l2.sha), "b.txt");
        assert_eq!(
            git(fx.repo(), &["show", &format!("{}:a.txt", l2.sha)]),
            "a2"
        );
        let msg = git(fx.repo(), &["log", "-1", "--format=%B", &l2.sha]);
        assert!(msg.starts_with("feat(b): Add b"), "{msg}");
        assert!(msg.ends_with("sr-task: T-2"), "{msg}");
        assert_eq!(fx.count("SELECT count(*) FROM stack_layer"), 2);
    }

    #[test]
    fn predecessor_review_fixes_after_branching_stay_in_the_lower_layer() {
        let mut fx = Fx::new();
        two_layers(&fx);
        // T-2 touches shared.txt far from the line T-1's later fix changes.
        fx.branch("sr/t-2", "sr/t-2");
        let shared = fs::read_to_string(fx.repo().join("shared.txt")).unwrap();
        fx.write("shared.txt", &shared.replace("line 11", "line eleven"));
        fx.commit("feat(b): Touch shared");
        fx.branch("sr/t-1", "sr/t-1");
        fx.write("shared.txt", &shared.replace("line 2\n", "line two\n"));
        fx.commit("fix(a): Review fix after T-2 branched");

        let done = fx.assembled();
        let shared_l2 = git(
            fx.repo(),
            &["show", &format!("{}:shared.txt", done.layers[1].sha)],
        );
        assert!(
            shared_l2.contains("line two") && shared_l2.contains("line eleven"),
            "{shared_l2}"
        );
        let l1_files = git(
            fx.repo(),
            &["diff", "--name-only", "main", &done.layers[0].sha],
        );
        assert_eq!(l1_files, "a.txt\nshared.txt");
        assert_eq!(
            fx.names(&done.layers[0].sha, &done.layers[1].sha),
            "b.txt\nshared.txt"
        );
    }

    #[test]
    fn member_that_merged_the_trunk_assembles_cleanly() {
        let mut fx = Fx::new();
        two_layers(&fx);
        fx.branch("main", "main");
        fx.write("trunk.txt", "t\n");
        fx.commit("feat(trunk): Land trunk work");
        // T-1 merges the trunk, then T-2 merges T-1; the trunk merge is T-1's work to carry.
        fx.branch("sr/t-1", "sr/t-1");
        git(fx.repo(), &["merge", "-q", "--no-edit", "main"]);
        fx.branch("sr/t-2", "sr/t-2");
        git(fx.repo(), &["merge", "-q", "--no-edit", "sr/t-1"]);
        let done = fx.assembled();
        assert_eq!(done.trunk_sha, fx.rev("main"));
        let (l1, l2) = (&done.layers[0], &done.layers[1]);
        assert_eq!(fx.names("main", &l1.sha), "a.txt");
        assert_eq!(fx.names(&l1.sha, &l2.sha), "b.txt");
        assert_eq!(l1.merge_base, fx.rev("main"));
        let msg = git(fx.repo(), &["log", "-1", "--format=%s", &l1.sha]);
        assert_eq!(msg, "feat(a): Add a", "the trunk merge is not the lead");

        // A member that alone merged the trunk, with its predecessor not having done so.
        let mut fx = Fx::new();
        two_layers(&fx);
        fx.branch("main", "main");
        fx.write("trunk.txt", "t\n");
        fx.commit("feat(trunk): Land trunk work");
        fx.branch("sr/t-2", "sr/t-2");
        git(fx.repo(), &["merge", "-q", "--no-edit", "main"]);
        let done = fx.assembled();
        assert_eq!(fx.names("main", &done.layers[0].sha), "a.txt");
        assert_eq!(fx.names(&done.layers[0].sha, &done.layers[1].sha), "b.txt");
    }

    #[test]
    fn three_way_conflict_stops_before_any_write() {
        let mut fx = Fx::new();
        let shared = fs::read_to_string(fx.repo().join("shared.txt")).unwrap();
        fx.branch("sr/t-1", "main");
        fx.write("shared.txt", &shared.replace("line 3", "from one"));
        fx.commit("feat(a): One");
        fx.branch("sr/t-2", "main");
        fx.write("shared.txt", &shared.replace("line 3", "from two"));
        fx.commit("feat(b): Two");
        fx.add_member(1, "sr/t-1");
        fx.add_member(2, "sr/t-2");

        let stop = fx.stopped();
        assert_eq!(stop.task, 2);
        let r = &stop.report;
        assert!(
            r.starts_with("assembly of stack s stopped at T-2 (position 2 of 2)"),
            "{r}"
        );
        assert!(
            r.contains("shared.txt") && r.contains("layer 1 vs T-2 since"),
            "{r}"
        );
        assert!(r.contains("sr stack send-back s T-2 --file note.md"), "{r}");
        assert!(r.contains("`sr/t-1`") && r.contains("or the trunk"), "{r}");
        assert!(fx.layer_refs().is_empty());
        assert_eq!(fx.count("SELECT count(*) FROM stack_assembly"), 0);
        assert_eq!(fx.count("SELECT count(*) FROM stack_layer"), 0);
        assert_eq!(fx.events(STOPPED), std::slice::from_ref(r));
        // The report goes to T-2's builder, and to nobody else.
        assert_eq!(
            stop_report_for(&fx.conn, &fx.stack, 2).unwrap().as_deref(),
            Some(r.as_str())
        );
        assert_eq!(stop_report_for(&fx.conn, &fx.stack, 1).unwrap(), None);
        // Once an assembly completes, the report is stale.
        fx.conn
            .execute(
                "INSERT INTO task_event(task_id, kind, actor, body) VALUES (100, 'stack_assembled', 'sr', 'x')",
                [],
            )
            .unwrap();
        assert_eq!(stop_report_for(&fx.conn, &fx.stack, 2).unwrap(), None);
    }

    #[test]
    fn conflict_report_escapes_paths_and_caps_the_list() {
        let mut fx = Fx::new();
        fx.branch("sr/t-1", "main");
        let names: Vec<String> = (0..53).map(|i| format!("f{i:02}\u{1b}[31m")).collect();
        for n in &names {
            fx.write(n, "one\n");
        }
        fx.commit("feat(a): One");
        fx.branch("sr/t-2", "main");
        for n in &names {
            fx.write(n, "two\n");
        }
        fx.commit("feat(b): Two");
        fx.add_member(1, "sr/t-1");
        fx.add_member(2, "sr/t-2");
        let r = fx.stopped().report;
        assert!(r.contains("conflicting paths (53):"), "{r}");
        assert!(r.contains("f00\\x1b[31m") && !r.contains('\u{1b}'), "{r}");
        assert!(r.contains("and 3 more"), "{r}");
        assert_eq!(r.matches("\n  f").count(), 50, "{r}");
    }

    #[test]
    fn empty_member_stops_assembly() {
        let mut fx = Fx::new();
        two_layers(&fx);
        fx.branch("sr/t-2", "sr/t-1");
        let r = fx.stopped().report;
        assert!(
            r.contains("stopped at T-2 (position 2 of 2)") && r.contains("adds nothing"),
            "{r}"
        );
        assert!(fx.layer_refs().is_empty());
        assert_eq!(fx.count("SELECT count(*) FROM stack_assembly"), 0);
    }

    #[test]
    fn lead_message_skips_fixups_and_merges_and_keeps_the_author() {
        let mut fx = Fx::new();
        fx.branch("sr/t-1", "main");
        fx.write("a.txt", "1\n");
        git_env(fx.repo(), &["add", "-A"], &[]);
        let bob = [
            ("GIT_AUTHOR_NAME", "Bob"),
            ("GIT_AUTHOR_EMAIL", "bob@example.invalid"),
        ];
        git_env(fx.repo(), &["commit", "-q", "-m", "fixup! earlier"], &bob);
        fx.write("a.txt", "2\n");
        git_env(fx.repo(), &["add", "-A"], &[]);
        let alice = [
            ("GIT_AUTHOR_NAME", "Alice"),
            ("GIT_AUTHOR_EMAIL", "alice@example.invalid"),
            ("GIT_AUTHOR_DATE", "1600000000 +0200"),
        ];
        git_env(
            fx.repo(),
            &[
                "commit",
                "-q",
                "-m",
                "feat(a): Add the thing",
                "-m",
                "Body paragraph.",
            ],
            &alice,
        );
        fx.write("a.txt", "3\n");
        fx.commit("review-response: tweak");
        fx.add_member(1, "sr/t-1");

        let done = fx.assembled();
        let sha = &done.layers[0].sha;
        let fmt = |f: &str| {
            git(
                fx.repo(),
                &["log", "-1", &format!("--format={f}"), "--date=raw", sha],
            )
        };
        assert_eq!(
            fmt("%an|%ae|%ad"),
            "Alice|alice@example.invalid|1600000000 +0200"
        );
        assert_eq!(
            fmt("%cn|%ce|%cd"),
            "Sr User|user@example.invalid|1700000000 +0000"
        );
        let msg = fmt("%B");
        assert!(
            msg.starts_with("feat(a): Add the thing\n\nBody paragraph.")
                && msg.ends_with("sr-task: T-1"),
            "{msg}"
        );
        assert_eq!(fmt("%P"), fx.rev("main"));
    }

    #[test]
    fn only_fixup_commits_need_a_lead_message() {
        let mut fx = Fx::new();
        fx.branch("sr/t-1", "main");
        fx.write("a.txt", "1\n");
        fx.commit("fixup! something");
        fx.write("a.txt", "2\n");
        fx.commit("Merge branch 'x'");
        fx.add_member(1, "sr/t-1");
        let r = fx.stopped().report;
        assert!(r.contains("--lead-message T-1=PATH"), "{r}");
        assert!(fx.layer_refs().is_empty());

        let mut p = fx.prepared();
        p.leads.insert(1, "feat(a): Chosen by the user\n".into());
        let Outcome::Assembled(done) = fx.run_with(&p).unwrap() else {
            panic!("expected an assembly");
        };
        let sha = &done.layers[0].sha;
        assert_eq!(
            git(fx.repo(), &["log", "-1", "--format=%an", sha]),
            "Sr User"
        );
        let msg = git(fx.repo(), &["log", "-1", "--format=%B", sha]);
        assert_eq!(msg, "feat(a): Chosen by the user\n\nsr-task: T-1");
    }

    #[test]
    fn sr_task_trailer_replaces_a_forged_one() {
        let mut fx = Fx::new();
        fx.branch("sr/t-1", "main");
        fx.write("a.txt", "1\n");
        git(fx.repo(), &["add", "-A"]);
        git(
            fx.repo(),
            &[
                "commit",
                "-q",
                "-m",
                "feat(a): Add a",
                "-m",
                "Why.\n\nSr-Task: T-99\nReviewed-by: x",
            ],
        );
        fx.add_member(1, "sr/t-1");
        let done = fx.assembled();
        let msg = git(
            fx.repo(),
            &["log", "-1", "--format=%B", &done.layers[0].sha],
        );
        assert_eq!(msg.matches("T-99").count(), 0, "{msg}");
        assert_eq!(msg.to_lowercase().matches("sr-task:").count(), 1, "{msg}");
        assert!(
            msg.contains("Reviewed-by: x") && msg.ends_with("sr-task: T-1"),
            "{msg}"
        );

        // A forged line outside the trailer block, below a `---` divider, is not replaced; sr
        // refuses rather than pass it on.
        let mut fx = Fx::new();
        fx.branch("sr/t-1", "main");
        fx.write("a.txt", "1\n");
        git(fx.repo(), &["add", "-A"]);
        git(
            fx.repo(),
            &[
                "commit",
                "-q",
                "-m",
                "feat(a): Add a",
                "-m",
                "Body\n---\nsr-task: T-99\n\nmore",
            ],
        );
        fx.add_member(1, "sr/t-1");
        let r = fx.stopped().report;
        assert!(
            r.contains("`sr-task:` line of its own") && r.contains("--lead-message T-1=PATH"),
            "{r}"
        );
        assert!(fx.layer_refs().is_empty());
    }

    /// `x` is a task not in the stack that branched from `main`; `T-1` is built on it.
    fn built_on_a_foreign_task(fx: &Fx) -> Foreign {
        fx.branch("sr/t-9", "main");
        fx.write("x.txt", "x\n");
        fx.commit("feat(x): Foreign work");
        fx.branch("sr/t-1", "sr/t-9");
        fx.write("a.txt", "a\n");
        fx.commit("feat(a): Add a");
        fx.add_member(1, "sr/t-1");
        Foreign {
            task: 9,
            canceled: true,
            start_sha: fx.rev("main"),
            tip: fx.rev("sr/t-9"),
        }
    }

    #[test]
    fn foreign_commit_of_a_canceled_task_is_refused() {
        let mut fx = Fx::new();
        let mut foreign = built_on_a_foreign_task(&fx);
        let mut p = fx.prepared();
        p.foreign = vec![foreign.clone()];
        let Outcome::Stopped(stop) = fx.run_with(&p).unwrap() else {
            panic!("expected a stop");
        };
        let foreign_commit = fx.rev("sr/t-9");
        assert!(
            stop.report.contains("T-9, which is canceled")
                && stop.report.contains(short(&foreign_commit)),
            "{}",
            stop.report
        );
        assert!(fx.layer_refs().is_empty());

        // The same work from an open task outside the stack is refused as well.
        foreign.canceled = false;
        p.foreign = vec![foreign];
        let Outcome::Stopped(stop) = fx.run_with(&p).unwrap() else {
            panic!("expected a stop");
        };
        assert!(
            stop.report.contains("T-9, which is open"),
            "{}",
            stop.report
        );

        // Once that work is on the trunk it is not foreign to anyone.
        git(fx.repo(), &["branch", "-f", "main", "sr/t-9"]);
        let mut p = fx.prepared();
        p.foreign = vec![Foreign {
            task: 9,
            canceled: true,
            start_sha: p.members[0].tip.clone(),
            tip: p.members[0].tip.clone(),
        }];
        let Outcome::Assembled(done) = fx.run_with(&p).unwrap() else {
            panic!("expected an assembly");
        };
        assert_eq!(fx.names("main", &done.layers[0].sha), "a.txt");
    }

    #[test]
    fn criss_cross_merge_base_is_refused() {
        let mut fx = Fx::new();
        let o = fx.rev("main");
        fx.branch("a", &o);
        fx.write("a1.txt", "1\n");
        let a1 = fx.commit("feat: A1");
        fx.branch("b", &o);
        fx.write("b1.txt", "1\n");
        let b1 = fx.commit("feat: B1");
        fx.branch("sr/t-1", "a");
        git(fx.repo(), &["merge", "-q", "--no-edit", &b1]);
        fx.branch("sr/t-2", "b");
        git(fx.repo(), &["merge", "-q", "--no-edit", &a1]);
        fx.add_member(1, "sr/t-1");
        fx.add_member(2, "sr/t-2");
        let r = fx.stopped().report;
        assert!(
            r.contains("stopped at T-2") && r.contains("2 merge bases"),
            "{r}"
        );
        assert!(r.contains(short(&a1)) && r.contains(short(&b1)), "{r}");
        assert!(fx.layer_refs().is_empty());

        // Unrelated histories have no base at all.
        let mut fx = Fx::new();
        git(fx.repo(), &["checkout", "-q", "--orphan", "sr/t-1"]);
        git(fx.repo(), &["rm", "-rfq", "."]);
        fx.write("z.txt", "z\n");
        fx.commit("feat: Orphan");
        fx.add_member(1, "sr/t-1");
        let r = fx.stopped().report;
        assert!(r.contains("shares no commit with the trunk"), "{r}");
    }

    fn three_layers(fx: &Fx) {
        two_layers(fx);
        fx.branch("sr/t-3", "sr/t-2");
        fx.write("c.txt", "c\n");
        fx.commit("feat(c): Add c");
        fx.add_member(3, "sr/t-3");
    }

    fn ref_sha(fx: &Fx, branch: &str) -> Option<String> {
        ref_value(fx.repo(), &format!("refs/heads/{branch}")).unwrap()
    }

    #[test]
    fn crash_after_objects_leaves_no_ref_and_no_row() {
        let mut fx = Fx::new();
        three_layers(&fx);
        let p = fx.prepared();
        let Built::Layers(layers) = build_layers(fx.repo(), &p).unwrap() else {
            panic!("expected layers");
        };
        assert_eq!(layers.len(), 3);
        for l in &layers {
            assert_eq!(git(fx.repo(), &["cat-file", "-t", &l.sha]), "commit");
        }
        assert!(fx.layer_refs().is_empty());
        assert_eq!(fx.count("SELECT count(*) FROM stack_assembly"), 0);
        assert_eq!(fx.count("SELECT count(*) FROM stack_layer"), 0);
        let done = fx.assembled();
        assert_eq!(done.n, 1);
        assert_eq!(fx.layer_refs().len(), 3);
    }

    /// The first three write steps, stopping before `through`.
    fn write_steps(fx: &mut Fx, steps: usize) -> (Prepared, Vec<LayerRow>, i64) {
        let p = fx.prepared();
        let Built::Layers(mut layers) = build_layers(fx.repo(), &p).unwrap() else {
            panic!("expected layers");
        };
        let n = record_intent(&mut fx.conn, &p, &mut layers).unwrap();
        if steps >= 2 {
            write_refs(fx.repo(), &fx.conn, 1, &layers)
                .unwrap()
                .unwrap();
        }
        if steps >= 3 {
            confirm(&mut fx.conn, &p.stack, n, &p.trunk_sha, &layers, None).unwrap();
        }
        (p, layers, n)
    }

    fn state(fx: &Fx, n: i64) -> String {
        fx.conn
            .query_row(
                "SELECT state FROM stack_assembly WHERE stack_id = 1 AND n = ?1",
                params![n],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn adopt_and_check(fx: &mut Fx, layers: &[LayerRow], n: i64) {
        let p = fx.prepared();
        let Outcome::UpToDate(done) = fx.run_with(&p).unwrap() else {
            panic!("the adopted assembly should satisfy the unchanged stack");
        };
        assert_eq!(done.n, n);
        assert_eq!(state(fx, n), "complete");
        assert_eq!(fx.count("SELECT count(*) FROM stack_assembly"), 1);
        assert_eq!(fx.count("SELECT count(*) FROM stack_layer"), 3);
        for l in layers {
            assert_eq!(ref_sha(fx, &l.branch).as_deref(), Some(l.sha.as_str()));
        }
        assert_eq!(
            done.layers, layers,
            "the recorded shas, not recomputed ones"
        );
    }

    #[test]
    fn crash_after_intent_is_adopted() {
        let mut fx = Fx::new();
        three_layers(&fx);
        let (_, layers, n) = write_steps(&mut fx, 1);
        assert_eq!(state(&fx, n), "pending");
        assert!(fx.layer_refs().is_empty());
        adopt_and_check(&mut fx, &layers, n);
        let ev = fx.events("stack_assembled");
        assert_eq!(ev.len(), 1);
        assert!(
            ev[0].contains("adopted after an interrupted assembly"),
            "{ev:?}"
        );
    }

    #[test]
    fn crash_after_refs_is_adopted() {
        let mut fx = Fx::new();
        three_layers(&fx);
        let (_, layers, n) = write_steps(&mut fx, 2);
        assert_eq!(state(&fx, n), "pending");
        assert_eq!(fx.layer_refs().len(), 3);
        adopt_and_check(&mut fx, &layers, n);
    }

    #[test]
    fn crash_after_confirm_is_complete_and_up_to_date() {
        let mut fx = Fx::new();
        three_layers(&fx);
        let (_, layers, n) = write_steps(&mut fx, 3);
        assert_eq!(state(&fx, n), "complete");
        adopt_and_check(&mut fx, &layers, n);
        let ev = fx.events("stack_assembled");
        assert_eq!(ev.len(), 1);
        assert!(!ev[0].contains("adopted"), "{ev:?}");
        // A moved member makes a new assembly.
        fx.branch("sr/t-3", "sr/t-3");
        fx.write("c.txt", "c2\n");
        fx.commit("fix(c): More");
        assert_eq!(fx.assembled().n, 2);
    }

    #[test]
    fn moved_layer_ref_abandons_the_pending_assembly() {
        let mut fx = Fx::new();
        three_layers(&fx);
        let (_, layers, n) = write_steps(&mut fx, 1);
        let elsewhere = fx.rev("main");
        git(
            fx.repo(),
            &[
                "update-ref",
                &format!("refs/heads/{}", layers[1].branch),
                &elsewhere,
            ],
        );
        let p = fx.prepared();
        let err = fx.run_with(&p).err().unwrap().to_string();
        assert!(
            err.contains("was abandoned")
                && err.contains(&layers[1].branch)
                && err.contains(&elsewhere)
                && err.contains(&layers[1].sha),
            "{err}"
        );
        assert_eq!(state(&fx, n), "abandoned");
        assert_eq!(fx.events("stack_assembly_abandoned").len(), 1);
        assert_eq!(
            ref_sha(&fx, &layers[1].branch).as_deref(),
            Some(elsewhere.as_str())
        );
        assert!(
            ref_sha(&fx, &layers[0].branch).is_none(),
            "no other ref was changed"
        );

        // The next assembly will not overwrite a ref it did not write.
        let err = fx.run_with(&p).err().unwrap().to_string();
        assert!(err.contains("will not overwrite"), "{err}");
        git(
            fx.repo(),
            &[
                "update-ref",
                "-d",
                &format!("refs/heads/{}", layers[1].branch),
            ],
        );
        let done = fx.assembled();
        assert_eq!(done.n, 2);
        assert_eq!(state(&fx, 2), "complete");
        assert_eq!(fx.layer_refs().len(), 3);
    }

    #[test]
    fn stale_layer_refs_are_deleted_by_cas_only() {
        let mut fx = Fx::new();
        three_layers(&fx);
        let first = fx.assembled();
        let old: Vec<String> = first.layers.iter().map(|l| l.branch.clone()).collect();
        assert!(old[1].ends_with("2-t-2") && old[2].ends_with("3-t-3"));

        // T-2 leaves the stack: T-3 moves down, so `2-t-2` and `3-t-3` are no longer named.
        fx.conn
            .execute("DELETE FROM stack_member WHERE task_id = 2", [])
            .unwrap();
        fx.conn
            .execute("UPDATE stack_member SET position = 2 WHERE task_id = 3", [])
            .unwrap();
        // T-3 branched from T-2, so it now carries T-2's commit; rebuild it from T-1.
        fx.branch("sr/t-3", "sr/t-1");
        fx.write("c.txt", "c\n");
        fx.commit("feat(c): Add c");
        // Someone committed on the old third layer before the sweep.
        git(
            fx.repo(),
            &["checkout", "-q", "-B", "tmp", &first.layers[2].sha],
        );
        fx.write("extra.txt", "x\n");
        let moved = fx.commit("chore: Someone else's commit");
        git(
            fx.repo(),
            &["update-ref", &format!("refs/heads/{}", old[2]), &moved],
        );
        let second = fx.assembled();
        assert_eq!(second.n, 2);
        assert!(
            ref_sha(&fx, &old[1]).is_none(),
            "stale, still at its recorded sha: deleted"
        );
        assert_eq!(
            ref_sha(&fx, &old[2]).as_deref(),
            Some(moved.as_str()),
            "moved: kept"
        );
        let kept = fx.events("stack_layer_kept");
        assert_eq!(kept.len(), 1, "{kept:?}");
        assert!(
            kept[0].contains(&old[2])
                && kept[0].contains(&moved)
                && kept[0].contains(&first.layers[2].sha),
            "{kept:?}"
        );
        // Another assembly does not repeat the event, and the layer named again later is
        // created even though its earlier ref was deleted.
        fx.conn
            .execute("DELETE FROM stack_member WHERE task_id = 3", [])
            .unwrap();
        fx.conn
            .execute(
                "INSERT INTO stack_member(stack_id, task_id, position) VALUES (1, 2, 2)",
                [],
            )
            .unwrap();
        fx.branch("sr/t-2", "sr/t-1");
        fx.write("b.txt", "b\n");
        fx.commit("feat(b): Add b again");
        let third = fx.assembled();
        assert_eq!(third.layers[1].branch, old[1]);
        assert!(ref_sha(&fx, &old[1]).is_some());
        assert_eq!(fx.events("stack_layer_kept").len(), 1, "reported once");
        assert_eq!(ref_sha(&fx, &old[2]).as_deref(), Some(moved.as_str()));
    }

    #[test]
    fn layer_holds_passes_for_the_assembled_tip_and_fails_after_a_move() {
        let mut fx = Fx::new();
        two_layers(&fx);
        // A review fix on T-1 after T-2 branched makes the merge base non-trivial.
        fx.branch("sr/t-1", "sr/t-1");
        fx.write("a.txt", "a2\n");
        fx.commit("fix(a): Fix");
        let done = fx.assembled();
        for (l, member) in done.layers.iter().zip(["sr/t-1", "sr/t-2"]) {
            assert!(
                layer_holds(fx.repo(), l, &fx.rev(member)).unwrap(),
                "{member}"
            );
        }
        fx.branch("sr/t-2", "sr/t-2");
        fx.write("b.txt", "b changed after assembly\n");
        fx.commit("fix(b): Late change");
        assert!(!layer_holds(fx.repo(), &done.layers[1], &fx.rev("sr/t-2")).unwrap());
        assert!(layer_holds(fx.repo(), &done.layers[0], &fx.rev("sr/t-1")).unwrap());
    }

    #[test]
    fn repo_merge_driver_and_hooks_do_not_run_during_assembly() {
        let mut fx = Fx::new();
        let d = fx.repo().to_path_buf();
        let shared = fs::read_to_string(d.join("shared.txt")).unwrap();
        // Two members edit different lines of one file, so git must merge its content.
        fx.branch("sr/t-1", "main");
        fx.write("shared.txt", &shared.replace("line 2\n", "one\n"));
        fx.commit("feat(a): One");
        fx.branch("sr/t-2", "main");
        fx.write("shared.txt", &shared.replace("line 11\n", "two\n"));
        fx.commit("feat(b): Two");
        fx.add_member(1, "sr/t-1");
        fx.add_member(2, "sr/t-2");

        let driver = d.join("DRIVER_RAN");
        let hook = d.join("HOOK_RAN");
        git(
            &d,
            &[
                "config",
                "merge.evil.driver",
                &format!("touch {} && false", driver.display()),
            ],
        );
        fs::write(d.join(".git/info/attributes"), "* merge=evil\n").unwrap();
        fs::write(d.join(".gitattributes"), "* merge=evil\n").unwrap();
        for h in [
            "reference-transaction",
            "post-commit",
            "post-merge",
            "pre-commit",
        ] {
            let path = d.join(".git/hooks").join(h);
            fs::write(&path, format!("#!/bin/sh\ntouch {}\n", hook.display())).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        // The setup is live: plain git in this repo does run both.
        git(&d, &["update-ref", "refs/heads/probe", "main"]);
        assert!(hook.exists(), "the hook would have run");
        fs::remove_file(&hook).unwrap();
        let _ = Command::new("git")
            .arg("-C")
            .arg(&d)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args([
                "merge-tree",
                "--write-tree",
                "--merge-base=main",
                "sr/t-1",
                "sr/t-2",
            ])
            .output()
            .unwrap();
        assert!(driver.exists(), "the driver would have run");
        fs::remove_file(&driver).unwrap();
        git(&d, &["update-ref", "-d", "refs/heads/probe"]);
        fs::remove_file(&hook).unwrap_or(());

        let done = fx.assembled();
        assert!(!driver.exists(), "the merge driver ran");
        assert!(!hook.exists(), "a hook ran");
        let merged = git(&d, &["show", &format!("{}:shared.txt", done.layers[1].sha)]);
        assert!(merged.contains("one") && merged.contains("two"), "{merged}");
    }

    #[test]
    fn gpgsign_commits_in_the_real_repo() {
        let mut fx = Fx::new();
        two_layers(&fx);
        let d = fx.repo().to_path_buf();
        let marker = d.join("SIGNED");
        let gpg = d.join("fake-gpg");
        fs::write(
            &gpg,
            format!(
                "#!/bin/sh\ncat >/dev/null\necho signed >> {}\n\
                 echo '[GNUPG:] SIG_CREATED D 1 8 00 1700000000 FAKEFPR' >&2\n\
                 printf -- '-----BEGIN PGP SIGNATURE-----\\n\\nfake\\n-----END PGP SIGNATURE-----\\n'\n",
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&gpg, fs::Permissions::from_mode(0o755)).unwrap();
        git(&d, &["config", "gpg.format", "openpgp"]);
        git(&d, &["config", "gpg.program", gpg.to_str().unwrap()]);
        git(&d, &["config", "user.signingkey", "FAKEKEY"]);
        git(&d, &["config", "commit.gpgsign", "true"]);
        assert!(wants_signing(&d).unwrap());

        let mut p = fx.prepared();
        p.sign = true;
        let Outcome::Assembled(done) = fx.run_with(&p).unwrap() else {
            panic!("expected an assembly");
        };
        assert_eq!(
            fs::read_to_string(&marker).unwrap().lines().count(),
            2,
            "one per layer"
        );
        for l in &done.layers {
            let raw = git(&d, &["cat-file", "commit", &l.sha]);
            assert!(raw.contains("gpgsig "), "{raw}");
            assert!(
                raw.contains("committer Sr User <user@example.invalid> 1700000000 +0000"),
                "{raw}"
            );
        }
        // Layer 2's parent is layer 1: signing did not change the chain.
        assert_eq!(
            git(&d, &["rev-parse", &format!("{}^", done.layers[1].sha)]),
            done.layers[0].sha
        );

        // Unsigned by default.
        let mut fx = Fx::new();
        two_layers(&fx);
        let done = fx.assembled();
        let raw = git(fx.repo(), &["cat-file", "commit", &done.layers[0].sha]);
        assert!(!raw.contains("gpgsig"), "{raw}");
    }

    #[test]
    fn identity_is_read_from_git_var_output() {
        let i = parse_ident("Ada L <ada@example.invalid> 1700000000 -0500").unwrap();
        assert_eq!(
            (i.name.as_str(), i.email.as_str(), i.date.as_str()),
            ("Ada L", "ada@example.invalid", "1700000000 -0500")
        );
        for bad in ["", "Ada", "<a@b> 1 +0000", "Ada <> 1 +0000", "Ada <a@b>"] {
            assert!(parse_ident(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn escape_writes_out_control_and_bidi_characters() {
        assert_eq!(escape("a\nb\t\u{1b}[0m"), "a\\nb\\t\\x1b[0m");
        assert_eq!(escape("x\u{202e}y"), "x\\u{202e}y");
        assert_eq!(escape("plain ünïcode"), "plain ünïcode");
    }
}
