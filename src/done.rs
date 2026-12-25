//! When a task's work counts as done (D-13): the repo's `done_when` rule and the gate that tests it.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use serde_json::Value;

use crate::cleanup::{Scratch, raw_commit, short_ref, unlanded};
use crate::git;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoneWhen {
    Pushed,
    Pr,
    Merged,
}

/// How to set the rule, for messages that find it unset.
pub const SET_HINT: &str = "set it with `sr repo set --done-when pushed|pr|merged`";

impl DoneWhen {
    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s {
            "pushed" => DoneWhen::Pushed,
            "pr" => DoneWhen::Pr,
            "merged" => DoneWhen::Merged,
            _ => bail!("unknown done-when {s:?}; want pushed, pr or merged"),
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DoneWhen::Pushed => "pushed",
            DoneWhen::Pr => "pr",
            DoneWhen::Merged => "merged",
        }
    }

    pub fn needs_remote(self) -> bool {
        self != DoneWhen::Merged
    }
}

/// Fails for `pushed` and `pr` on a repo with no origin: nothing would hold the work.
pub fn check_remote(dw: DoneWhen, repo: &str, remote: Option<&str>) -> Result<()> {
    if dw.needs_remote() && remote.is_none() {
        bail!(
            "{repo} has no origin remote, so done-when {} cannot be checked; use --done-when merged",
            dw.as_str()
        );
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Met(String),
    Unmet(String),
    Unknown(String),
}

impl Verdict {
    pub fn outcome(&self) -> &'static str {
        match self {
            Verdict::Met(_) => "met",
            Verdict::Unmet(_) => "unmet",
            Verdict::Unknown(_) => "unknown",
        }
    }

    pub fn detail(&self) -> &str {
        match self {
            Verdict::Met(d) | Verdict::Unmet(d) | Verdict::Unknown(d) => d,
        }
    }
}

/// Tests tips of one task branch against the repo's rule. Each network lookup (trunk fetch,
/// remote branch fetch, PR list) runs at most once per gate, and only when a check needs it.
pub struct Gate {
    repo: PathBuf,
    done_when: DoneWhen,
    trunk: String,
    has_remote: bool,
    branch: String,
    shared: Vec<String>,
    deadline: Option<Instant>,
    /// A doc task's gate (D-18): met only at this commit, whatever the repo's rule; the text says
    /// what the commit is.
    unchanged: Option<(String, &'static str)>,
    /// A stacked member's gate: met while its pushed layer still holds the tip.
    stacked: Option<Stacked>,
    /// A design stack's member also meets its gate once its work is on the trunk.
    stacked_landed: bool,
    /// A pushed stack's gate (D-28): the stack task is done when its layers meet the rule.
    stack_task: Option<StackPushed>,
    /// Offline (list hint): read refs as last fetched, never fetch or ask gh; `Some` holds the
    /// PR recorded for the task, which is all the `pr` rule may go by.
    offline: Option<Option<String>>,
    trunk_ref: OnceCell<Result<String, String>>,
    remote_ref: OnceCell<Result<Option<(String, String)>, String>>,
    gh_repo: OnceCell<Result<String, PrError>>,
    /// Same-repo PRs from the task's remote branch.
    pr: OnceCell<Result<Vec<Pr>, PrError>>,
    /// Same-repo PRs from each spr head looked up, by head.
    spr: RefCell<HashMap<String, Result<Vec<Pr>, PrError>>>,
    /// The commits of a tip and their spr PRs, by tip.
    prs: RefCell<HashMap<String, CommitLookup>>,
    /// The stack's layer branches on origin (`ls-remote`, or the tracking refs offline).
    layer_origin: OnceCell<Result<BTreeMap<String, String>, String>>,
    /// The GitHub stack's PRs: one Stacks API read per gate.
    stack_prs: OnceCell<Result<Vec<ApiPr>, StackApiError>>,
    /// `unlanded_stack` over the stack's layers (D-50), judged once per gate.
    layer_verdicts: OnceCell<Result<Vec<Option<String>>, String>>,
}

/// A pushed stack as the database records it, which a stack task's gate tests (D-28).
#[derive(Debug, Clone)]
pub struct StackPushed {
    pub name: String,
    /// `sr/stack/s<id>-<name>/`: every layer branch starts with it.
    pub prefix: String,
    /// Bottom to top.
    pub layers: Vec<PushedLayer>,
    /// The GitHub stack the PRs are linked in; `None` for a stack of one PR, or none yet.
    pub gh_stack: Option<i64>,
}

/// One layer of a pushed stack: its branch, the sha sr pushed and its recorded PR.
#[derive(Debug, Clone)]
pub struct PushedLayer {
    pub position: i64,
    pub branch: String,
    pub sha: String,
    /// `None` for a layer pushed as a branch only, whose PR `sr stack ready` opens.
    pub pr: Option<i64>,
    /// sr recorded the layer's task merged, which lets it carry the layers below (D-51).
    pub merged: bool,
}

impl StackPushed {
    /// The pushed sha of the top layer, which contains every layer below it.
    pub fn top(&self) -> &str {
        self.layers.last().map_or("", |l| l.sha.as_str())
    }
}

/// A PR of the GitHub stack as the Stacks API lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiPr {
    pub number: i64,
    pub open: bool,
    pub merged: bool,
    pub head_ref: String,
    /// The commit the PR's head is at on GitHub.
    pub head_sha: String,
    /// The branch the PR targets.
    pub base_ref: String,
    /// Whether the PR is a draft. A missing field reads as not a draft, so a caller that needs
    /// drafts fails closed.
    pub draft: bool,
}

/// A PR as `GET repos/{o}/{r}/pulls/{n}` returns it, with the text a person sees.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PullFull {
    pub pr: ApiPr,
    pub title: String,
    pub body: String,
}

/// Why the Stacks API could not be read: the stack is gone (404), or the call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StackApiError {
    Gone(String),
    Failed(String),
}

/// The PRs of `GET repos/{o}/{r}/stacks/{n}`, bottom first.
pub fn parse_stack_api(v: &Value) -> Result<Vec<ApiPr>, String> {
    let list = v
        .get("pull_requests")
        .and_then(Value::as_array)
        .ok_or("the Stacks API answer has no pull_requests list")?;
    list.iter()
        .map(|p| {
            let number = p
                .get("number")
                .and_then(Value::as_i64)
                .ok_or("a PR of the Stacks API answer has no number")?;
            let state = p
                .get("state")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("PR #{number} has no state in the Stacks API answer"))?;
            let merged = p
                .get("merged_at")
                .and_then(Value::as_str)
                .is_some_and(|m| !m.is_empty());
            let head_ref = p
                .pointer("/head/ref")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let head_sha = p
                .pointer("/head/sha")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let base_ref = p
                .pointer("/base/ref")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            Ok(ApiPr {
                number,
                open: state == "open" && !merged,
                merged,
                head_ref,
                head_sha,
                base_ref,
                draft: p.get("draft").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

/// The answer of `GET repos/{o}/{r}/pulls/{n}`.
pub fn parse_pull_api(v: &Value) -> Result<PullFull, String> {
    let wrapped = serde_json::json!({ "pull_requests": [v] });
    let pr = parse_stack_api(&wrapped)?
        .pop()
        .ok_or("the pulls API answer holds no PR")?;
    let text = |k: &str| {
        v.get(k)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    Ok(PullFull {
        pr,
        title: text("title"),
        body: text("body"),
    })
}

/// Whether `prs` are exactly the stack's recorded PRs, in order, each from its layer branch and
/// open or merged; else why not.
pub fn judge_prs(prs: &[ApiPr], s: &StackPushed) -> Result<(), String> {
    let list = |n: &mut dyn Iterator<Item = i64>| {
        n.map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ")
    };
    let have: Vec<i64> = prs.iter().map(|p| p.number).collect();
    let want: Vec<i64> = s.layers.iter().filter_map(|l| l.pr).collect();
    if have != want {
        return Err(format!(
            "{} has PRs {} where sr pushed {}",
            s.gh_stack
                .map_or_else(|| "GitHub".to_owned(), |n| format!("GitHub stack #{n}")),
            list(&mut have.iter().copied()),
            list(&mut want.iter().copied())
        ));
    }
    let mut problems = Vec::new();
    for (p, l) in prs.iter().zip(s.layers.iter().filter(|l| l.pr.is_some())) {
        if p.head_ref != l.branch {
            problems.push(format!(
                "PR #{} is from {}, not {}",
                p.number,
                crate::assemble::escape(&p.head_ref),
                l.branch
            ));
        } else if !p.open && !p.merged {
            problems.push(format!("PR #{} was closed without merging", p.number));
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; "))
    }
}

/// A layer member's pushed layer: what its gate tests against.
struct Stacked {
    layer: crate::assemble::LayerRow,
    pushed_sha: String,
    /// Every pushed layer of the stack, bottom to top, at its recorded sha.
    stack_layers: Vec<PushedLayer>,
}

/// The sha `refs/heads/<branch>` is at on origin (`git ls-remote`), or `None` when it is absent.
pub(crate) fn origin_branch_sha(
    repo: &Path,
    branch: &str,
    deadline: Option<Instant>,
) -> Result<Option<String>> {
    let deadline = deadline.unwrap_or_else(|| Instant::now() + std::time::Duration::from_secs(60));
    let (ok, out, err) = git::run_by(
        repo,
        &["ls-remote", "origin", &format!("refs/heads/{branch}")],
        Some(deadline),
    )?;
    if !ok {
        bail!("git ls-remote origin failed: {err}");
    }
    Ok(out
        .lines()
        .find_map(|l| l.split_once('\t'))
        .filter(|(_, r)| *r == format!("refs/heads/{branch}"))
        .map(|(sha, _)| sha.to_owned()))
}

/// The commits of a tip with their spr PRs, or why they could not be looked up.
type CommitLookup = Result<Rc<Vec<CommitPrs>>, PrError>;

/// Why the `pr` rule could not look up a PR; `instead` is set when the cause is the repo's
/// configuration, so retrying cannot help.
#[derive(Debug, Clone)]
pub struct PrError {
    pub why: String,
    pub instead: Option<DoneWhen>,
}

/// A same-repo PR as `gh pr list` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pr {
    pub number: i64,
    /// `OPEN`, `MERGED` or `CLOSED`.
    pub state: String,
    pub url: String,
    /// The commit the PR's head branch is at.
    pub head_oid: Option<String>,
    /// The branch it merges into.
    pub base: Option<String>,
}

impl Pr {
    pub fn merged(&self) -> bool {
        self.state == "MERGED"
    }

    /// Open or merged: the work is on GitHub or in the trunk.
    pub fn live(&self) -> bool {
        matches!(self.state.as_str(), "OPEN" | "MERGED")
    }
}

/// One commit of a task and the spr PRs from its `spr/<branch>/<commit-id>` head.
#[derive(Debug, Clone)]
pub struct CommitPrs {
    pub sha: String,
    pub commit_id: Option<String>,
    pub prs: Vec<Pr>,
}

impl CommitPrs {
    /// An open or merged PR whose head is exactly this commit, merged first.
    pub fn covering(&self) -> Option<&Pr> {
        let at = |p: &&Pr| p.live() && p.head_oid.as_deref() == Some(self.sha.as_str());
        self.prs
            .iter()
            .filter(at)
            .find(|p| p.merged())
            .or_else(|| self.prs.iter().find(at))
    }

    /// Whether a PR for exactly this commit was closed without merging.
    pub fn closed(&self) -> bool {
        self.prs
            .iter()
            .any(|p| p.state == "CLOSED" && p.head_oid.as_deref() == Some(self.sha.as_str()))
    }
}

/// A task's PRs: from its own branch, and one per commit from spr's heads.
#[derive(Debug, Clone)]
pub struct TaskPrs {
    pub branch: Vec<Pr>,
    pub commits: Vec<CommitPrs>,
}

impl TaskPrs {
    /// Whether any commit carries a `commit-id` trailer, so spr matching applies.
    pub fn has_spr(&self) -> bool {
        self.commits.iter().any(|c| c.commit_id.is_some())
    }

    /// The commits no open or merged spr PR covers.
    pub fn uncovered(&self) -> Vec<&CommitPrs> {
        self.commits
            .iter()
            .filter(|c| c.covering().is_none())
            .collect()
    }
}

/// What a sweep found out about one open task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// The branch's PR, or every spr PR, merged. `head` is the merged branch PR's head commit;
    /// spr PRs pin each commit already.
    Merged {
        url: String,
        head: Option<String>,
        spr: usize,
    },
    /// The work is on the trunk, whatever GitHub says.
    Landed {
        trunk: String,
    },
    /// Some spr PRs merged.
    Partly {
        merged: usize,
        of: usize,
    },
    Closed {
        url: String,
    },
    Open {
        url: String,
    },
    NoPr,
    Failed(String),
    /// A member of an open stack: it closes when the stack is pushed, so it is not looked up.
    Stacked {
        name: String,
    },
}

impl Found {
    pub fn describe(&self) -> String {
        match self {
            Found::Merged { url, head, spr: 0 } => format!(
                "merged       PR {url}{}",
                head.as_deref()
                    .map_or_else(String::new, |h| format!(" (head {})", short(h)))
            ),
            Found::Merged { url, spr, .. } => {
                format!("merged       {spr} spr PR(s), the first {url}")
            }
            Found::Landed { trunk } => format!("landed       its work is on {trunk}"),
            Found::Partly { merged, of } => {
                format!("partly merged ({merged} of {of} spr PRs)")
            }
            Found::Closed { url } => format!("closed (not merged)  {url}"),
            Found::Open { url } => format!("open         {url}"),
            Found::NoPr => "no PR".to_owned(),
            Found::Failed(why) => format!("lookup failed: {why}"),
            Found::Stacked { name } => format!("stacked      closes with stack {name}"),
        }
    }
}

pub fn short(sha: &str) -> &str {
    &sha[..sha.len().min(7)]
}

/// Classifies one task from its PRs and whether its work is on the trunk.
pub fn classify(gate: &Gate, tip: &str, trunk: &str, lookup: bool) -> Found {
    let prs = if lookup {
        gate.task_prs(tip)
    } else {
        Ok(TaskPrs {
            branch: Vec::new(),
            commits: Vec::new(),
        })
    };
    let landed = |gate: &Gate| match gate.landed(tip) {
        Ok(Verdict::Met(_)) => Some(Found::Landed {
            trunk: format!("origin/{trunk}"),
        }),
        _ => None,
    };
    let prs = match prs {
        Ok(p) => p,
        Err(e) => {
            // A failed per-commit lookup must not hide the branch's own merged PR.
            let branch = TaskPrs {
                branch: gate.branch_pr_list().unwrap_or_default(),
                commits: Vec::new(),
            };
            return merged(&branch)
                .or_else(|| landed(gate))
                .unwrap_or(Found::Failed(e.why));
        }
    };
    if let Some(m) = merged(&prs) {
        return m;
    }
    if let Some(l) = landed(gate) {
        return l;
    }
    if prs.has_spr() {
        let total = prs.commits.len();
        let merged = prs
            .commits
            .iter()
            .filter(|c| c.covering().is_some_and(|p| p.merged()))
            .count();
        if merged > 0 {
            return Found::Partly { merged, of: total };
        }
        if let Some(p) = prs.commits.iter().find_map(|c| c.covering()) {
            return Found::Open { url: p.url.clone() };
        }
        if prs.commits.iter().any(|c| c.closed()) && prs.branch.iter().all(|p| !p.live()) {
            let url = prs
                .commits
                .iter()
                .flat_map(|c| &c.prs)
                .find(|p| p.state == "CLOSED")
                .map(|p| p.url.clone())
                .unwrap_or_default();
            return Found::Closed { url };
        }
    }
    if let Some(p) = prs.branch.iter().find(|p| p.live()) {
        return Found::Open { url: p.url.clone() };
    }
    match prs.branch.iter().find(|p| p.state == "CLOSED") {
        Some(p) => Found::Closed { url: p.url.clone() },
        None => Found::NoPr,
    }
}

/// `Merged` when the branch's PR merged, or every commit of an spr stack is in a merged PR.
pub fn merged(prs: &TaskPrs) -> Option<Found> {
    if let Some(p) = prs.branch.iter().find(|p| p.merged()) {
        return Some(Found::Merged {
            url: p.url.clone(),
            head: p.head_oid.clone(),
            spr: 0,
        });
    }
    if !prs.has_spr()
        || !prs
            .commits
            .iter()
            .all(|c| c.covering().is_some_and(|p| p.merged()))
    {
        return None;
    }
    let first = prs.commits.iter().find_map(|c| c.covering())?;
    Some(Found::Merged {
        url: first.url.clone(),
        head: None,
        spr: prs.commits.len(),
    })
}

/// Commits spr matching looks at per task; a longer stack is not judged.
const SPR_MAX_COMMITS: usize = 20;

/// An error that retrying cannot fix: the repo's configuration rules out a check, so
/// done-when should be `instead`.
#[derive(Debug)]
struct Unusable {
    why: String,
    instead: DoneWhen,
}

impl std::fmt::Display for Unusable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.why)
    }
}

impl std::error::Error for Unusable {}

fn unusable(instead: DoneWhen, why: impl Into<String>) -> anyhow::Error {
    Unusable {
        why: why.into(),
        instead,
    }
    .into()
}

/// The repo's rule cannot be checked for this repo until its configuration changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Uncheckable {
    pub rule: DoneWhen,
    /// The rule that can be checked instead.
    pub instead: DoneWhen,
}

impl Gate {
    /// `shared` names branches that are never a task's own remote branch (the trunk is always
    /// one), so an upstream on one of them is ignored.
    pub fn new(
        repo: &Path,
        done_when: DoneWhen,
        trunk: &str,
        has_remote: bool,
        branch: &str,
        shared: Vec<String>,
        deadline: Option<Instant>,
    ) -> Self {
        Gate {
            repo: repo.to_owned(),
            done_when,
            trunk: trunk.to_owned(),
            has_remote,
            branch: branch.to_owned(),
            shared,
            deadline,
            unchanged: None,
            stacked: None,
            stacked_landed: false,
            stack_task: None,
            offline: None,
            trunk_ref: OnceCell::new(),
            remote_ref: OnceCell::new(),
            gh_repo: OnceCell::new(),
            pr: OnceCell::new(),
            spr: RefCell::new(HashMap::new()),
            prs: RefCell::new(HashMap::new()),
            layer_origin: OnceCell::new(),
            stack_prs: OnceCell::new(),
            layer_verdicts: OnceCell::new(),
        }
    }

    /// A gate met only while the tip is `start`, for a task whose worktree must carry no work.
    pub fn unchanged(repo: &Path, branch: &str, start: &str) -> Self {
        Gate::at_commit(repo, branch, start, "its start commit")
    }

    /// A gate met only while the tip is `commit`, which `what` names in messages.
    pub fn at_commit(repo: &Path, branch: &str, commit: &str, what: &'static str) -> Self {
        let mut g = Gate::new(repo, DoneWhen::Merged, "", false, branch, Vec::new(), None);
        g.unchanged = Some((commit.to_owned(), what));
        g
    }

    /// The gate of a pushed stack's stack task (D-28): `pushed` is the layers of the latest
    /// complete push, `trunk` the stack's trunk.
    pub fn stack_task(
        repo: &Path,
        done_when: DoneWhen,
        trunk: &str,
        has_remote: bool,
        pushed: StackPushed,
        deadline: Option<Instant>,
    ) -> Self {
        let mut g = Gate::new(repo, done_when, trunk, has_remote, "", Vec::new(), deadline);
        g.stack_task = Some(pushed);
        g
    }

    /// The pushed stack this gate tests, for a stack task's gate.
    pub fn pushed_stack(&self) -> Option<&StackPushed> {
        self.stack_task.as_ref()
    }

    /// The gate of a layer member of a pushed stack (T-149, section 6): its work is in `layer`
    /// (replaying assembly's merge from the recorded merge base) and `layer.branch` is on origin
    /// at `pushed_sha`. `stack_layers` is every pushed layer of the stack, bottom to top.
    pub fn stacked_member(
        repo: &Path,
        layer: crate::assemble::LayerRow,
        pushed_sha: &str,
        stack_layers: Vec<PushedLayer>,
        landed_on: Option<&str>,
        deadline: Option<Instant>,
    ) -> Self {
        let branch = layer.branch.clone();
        let mut g = Gate::new(
            repo,
            DoneWhen::Merged,
            landed_on.unwrap_or(""),
            true,
            &branch,
            Vec::new(),
            deadline,
        );
        g.stacked_landed = landed_on.is_some();
        g.stacked = Some(Stacked {
            layer,
            pushed_sha: pushed_sha.to_owned(),
            stack_layers,
        });
        g
    }

    /// This gate without network: refs as last fetched, and the `pr` rule met only by the PR
    /// recorded for the task (`pr_url`) on a pushed tip.
    pub fn offline(mut self, pr_url: Option<String>) -> Self {
        self.offline = Some(pr_url);
        self
    }

    pub fn done_when(&self) -> DoneWhen {
        self.done_when
    }

    /// The rule's name in messages: the done-when value, or `unchanged`.
    pub fn rule_name(&self) -> &'static str {
        if self.unchanged.is_some() {
            "unchanged"
        } else if self.stacked.is_some() {
            "stacked"
        } else if self.stack_task.is_some() {
            match self.done_when {
                DoneWhen::Pushed => "stack pushed",
                DoneWhen::Pr => "stack pr",
                DoneWhen::Merged => "stack merged",
            }
        } else {
            self.done_when.as_str()
        }
    }

    /// The PR URL the `pr` rule found, if it looked one up and found one: the branch's PR,
    /// else the first spr PR.
    pub fn pr_url(&self) -> Option<String> {
        let branch = self.pr.get().and_then(|r| {
            r.as_ref()
                .ok()?
                .iter()
                .find(|p| p.live())
                .map(|p| p.url.clone())
        });
        branch.or_else(|| {
            self.prs.borrow().values().find_map(|r| {
                r.as_ref()
                    .ok()?
                    .iter()
                    .find_map(|c| c.covering().map(|p| p.url.clone()))
            })
        })
    }

    /// Set when an `Unknown` verdict comes from the repo's configuration rather than a failure
    /// that may pass: no origin, or an origin `gh` cannot be asked about.
    pub fn uncheckable(&self) -> Option<Uncheckable> {
        let rule = self.done_when;
        let instead = if rule.needs_remote() && !self.has_remote {
            DoneWhen::Merged
        } else if rule == DoneWhen::Pr && self.stack_task.is_some() {
            self.gh_repo.get()?.as_ref().err()?.instead?
        } else if rule == DoneWhen::Pr {
            self.pr.get()?.as_ref().err()?.instead?
        } else {
            return None;
        };
        Some(Uncheckable { rule, instead })
    }

    /// Whether `tip` meets the rule. Landing on the trunk always counts; for `pushed` and
    /// `pr` it is only a fallback, so its errors cannot turn a remote verdict into a failure.
    pub fn check(&self, tip: &str) -> Result<Verdict> {
        if let Some((start, what)) = &self.unchanged {
            return self.at_start(tip, start, what);
        }
        if let Some(s) = &self.stacked {
            let v = self.in_pushed_layer(tip, s)?;
            if self.stacked_landed && !matches!(v, Verdict::Met(_)) {
                if let Ok(landed @ Verdict::Met(_)) = self.landed(tip) {
                    return Ok(landed);
                }
                if let Ok(carried @ Verdict::Met(_)) = self.member_carried(tip, s) {
                    return Ok(carried);
                }
            }
            return Ok(v);
        }
        if let Some(s) = &self.stack_task {
            return self.check_stack(tip, s);
        }
        let primary = match self.done_when {
            DoneWhen::Merged => return self.landed(tip),
            DoneWhen::Pushed => self.on_remote(tip)?,
            DoneWhen::Pr => {
                let branch = match self.on_remote(tip)? {
                    Verdict::Met(d) => self.with_pr(d),
                    v => v,
                };
                if matches!(branch, Verdict::Unmet(_)) {
                    match self.spr_verdict(tip) {
                        Spr::Met(d) => return Ok(Verdict::Met(d)),
                        Spr::Unmet(d) => Verdict::Unmet(format!("{} and {d}", branch.detail())),
                        Spr::Unknown(d) => {
                            Verdict::Unknown(format!("{}; spr matching: {d}", branch.detail()))
                        }
                        Spr::NotApplicable => branch,
                    }
                } else {
                    branch
                }
            }
        };
        if matches!(primary, Verdict::Met(_)) {
            return Ok(primary);
        }
        match (self.landed(tip), primary) {
            (Ok(v @ Verdict::Met(_)), _) => Ok(v),
            (Ok(Verdict::Unmet(l)), Verdict::Unmet(p)) => Ok(Verdict::Unmet(format!("{p}; {l}"))),
            (_, primary) => Ok(primary),
        }
    }

    /// A member whose layer holds `tip` and counts as landed through the stack rule (D-50), as a
    /// squash-merged intermediate layer does.
    fn member_carried(&self, tip: &str, s: &Stacked) -> Result<Verdict> {
        let tip = raw_commit(&self.repo, tip)?;
        if !crate::assemble::layer_holds(&self.repo, &s.layer, &tip)? {
            return Ok(Verdict::Unmet("the layer does not hold its tip".to_owned()));
        }
        let Some(l) = s
            .stack_layers
            .iter()
            .find(|l| l.branch == s.layer.branch && l.sha == s.pushed_sha)
        else {
            return Ok(Verdict::Unmet(
                "the layer is not in the pushed stack".to_owned(),
            ));
        };
        self.layer_landed_in(&s.stack_layers, l)
    }

    /// Whether the layer holds `tip` and origin has the layer at the sha sr pushed.
    fn in_pushed_layer(&self, tip: &str, s: &Stacked) -> Result<Verdict> {
        let tip = raw_commit(&self.repo, tip)?;
        let short = |sha: &str| sha[..sha.len().min(10)].to_owned();
        if !crate::assemble::layer_holds(&self.repo, &s.layer, &tip)? {
            return Ok(Verdict::Unmet(format!(
                "{} is not what layer {} was assembled from (the member moved after assembly)",
                short(&tip),
                s.layer.branch
            )));
        }
        let on_origin = match self.offline {
            Some(_) => {
                let tracking = format!("refs/remotes/origin/{}", s.layer.branch);
                git::run(
                    &self.repo,
                    &[
                        "--no-replace-objects",
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &tracking,
                    ],
                )
                .ok()
            }
            None => match origin_branch_sha(&self.repo, &s.layer.branch, self.deadline) {
                Ok(sha) => sha,
                Err(e) => return Ok(Verdict::Unknown(format!("{e:#}"))),
            },
        };
        Ok(match on_origin {
            Some(sha) if sha == s.pushed_sha => Verdict::Met(format!(
                "its work is in {}, which origin has at {}",
                s.layer.branch,
                short(&sha)
            )),
            Some(sha) => Verdict::Unmet(format!(
                "origin has {} at {}, not the pushed {}",
                s.layer.branch,
                short(&sha),
                short(&s.pushed_sha)
            )),
            None => Verdict::Unmet(format!("origin has no branch {}", s.layer.branch)),
        })
    }

    fn at_start(&self, tip: &str, start: &str, what: &str) -> Result<Verdict> {
        let tip = raw_commit(&self.repo, tip)?;
        let start = raw_commit(&self.repo, start)?;
        let short = |s: &str| s[..s.len().min(12)].to_owned();
        Ok(if tip == start {
            Verdict::Met(format!("it is at {what} {}", short(&start)))
        } else {
            Verdict::Unmet(format!("{} is not {what} {}", short(&tip), short(&start)))
        })
    }

    /// A pushed stack's stack task (D-28): `tip` must be the pushed top, then the repo's rule
    /// applies to the layers. The top having landed always counts, as for any task.
    fn check_stack(&self, tip: &str, s: &StackPushed) -> Result<Verdict> {
        let tip = raw_commit(&self.repo, tip)?;
        let short = |sha: &str| sha[..sha.len().min(10)].to_owned();
        if tip != s.top() {
            return Ok(Verdict::Unmet(format!(
                "{} is not the pushed top {}",
                short(&tip),
                short(s.top())
            )));
        }
        if self.done_when.needs_remote() && !self.has_remote {
            return Ok(Verdict::Unknown(format!(
                "the repo has no origin remote, so done-when {} cannot be checked",
                self.done_when.as_str()
            )));
        }
        let primary = match self.done_when {
            DoneWhen::Merged => return self.top_landed(s),
            DoneWhen::Pushed => self.layers_pushed(s)?,
            DoneWhen::Pr => match self.layers_pushed(s)? {
                Verdict::Met(d) => self.stack_prs_verdict(s, d),
                v => v,
            },
        };
        if matches!(primary, Verdict::Met(_)) {
            return Ok(primary);
        }
        match (self.top_landed(s), primary) {
            (Ok(v @ Verdict::Met(_)), _) => Ok(v),
            (Ok(Verdict::Unmet(l)), Verdict::Unmet(p)) => Ok(Verdict::Unmet(format!("{p}; {l}"))),
            (_, primary) => Ok(primary),
        }
    }

    /// Whether the top layer has landed: a top sr recorded merged counts (D-51).
    fn top_landed(&self, s: &StackPushed) -> Result<Verdict> {
        match s.layers.last() {
            Some(top) => self.layer_landed(s, top),
            None => self.landed(s.top()),
        }
    }

    /// Every layer is on origin at its pushed sha, or has landed.
    fn layers_pushed(&self, s: &StackPushed) -> Result<Verdict> {
        for l in &s.layers {
            match self.layer_met(s, l)? {
                Verdict::Met(_) => {}
                v => return Ok(v),
            }
        }
        Ok(Verdict::Met(format!(
            "all {} layers of stack {} are on origin",
            s.layers.len(),
            s.name
        )))
    }

    /// Whether one layer meets the rule: for `merged` it has landed; otherwise origin has it at
    /// the pushed sha, or it has landed.
    pub fn layer_met(&self, s: &StackPushed, l: &PushedLayer) -> Result<Verdict> {
        let short = |sha: &str| sha[..sha.len().min(10)].to_owned();
        if self.done_when == DoneWhen::Merged {
            return self.layer_landed(s, l);
        }
        let at = match self.layer_origin(s) {
            Ok(m) => m.get(&l.branch).cloned(),
            Err(e) => return Ok(Verdict::Unknown(e.clone())),
        };
        if at.as_deref() == Some(l.sha.as_str()) {
            return Ok(Verdict::Met(format!(
                "{} is on origin at {}",
                l.branch,
                short(&l.sha)
            )));
        }
        Ok(match self.layer_landed(s, l)? {
            Verdict::Met(d) => Verdict::Met(format!("{}: {d}", l.branch)),
            Verdict::Unknown(d) => Verdict::Unknown(d),
            Verdict::Unmet(_) => Verdict::Unmet(match at {
                Some(x) => format!(
                    "origin has {} at {}, not the pushed {}",
                    l.branch,
                    short(&x),
                    short(&l.sha)
                ),
                None => format!("origin has no branch {}", l.branch),
            }),
        })
    }

    /// Whether the layer has landed on the trunk, directly or through a higher layer of the same
    /// push that descends from it and has (D-50).
    pub fn layer_landed(&self, s: &StackPushed, l: &PushedLayer) -> Result<Verdict> {
        self.layer_landed_in(&s.layers, l)
    }

    fn layer_landed_in(&self, layers: &[PushedLayer], l: &PushedLayer) -> Result<Verdict> {
        let base = match self.trunk_ref() {
            Ok(b) => b,
            Err(why) => return Ok(Verdict::Unknown(why.clone())),
        };
        let Some(i) = layers
            .iter()
            .position(|x| x.branch == l.branch && x.sha == l.sha)
        else {
            return self.landed(&l.sha);
        };
        let verdicts = self.layer_verdicts.get_or_init(|| {
            let shas: Vec<String> = layers.iter().map(|x| x.sha.clone()).collect();
            let anchors: Vec<bool> = layers.iter().map(|x| x.merged).collect();
            crate::cleanup::unlanded_stack(&self.repo, base, &shas, &anchors)
                .map_err(|e| format!("{e:#}"))
        });
        match verdicts {
            Ok(v) => Ok(match &v[i] {
                None => Verdict::Met(format!("its work is on {}", short_ref(base))),
                Some(why) => Verdict::Unmet(why.clone()),
            }),
            Err(e) => Err(anyhow::anyhow!("{e}")),
        }
    }

    /// The `pr` rule for a stack: one Stacks API read shows exactly the recorded PRs.
    fn stack_prs_verdict(&self, s: &StackPushed, pushed: String) -> Verdict {
        if s.layers.iter().any(|l| l.pr.is_none()) {
            return Verdict::Unmet(format!(
                "{pushed}, but a layer has no PR yet; `sr stack ready {}` opens it",
                s.name
            ));
        }
        if self.offline.is_some() {
            return Verdict::Met(format!("{pushed} and a complete push is recorded"));
        }
        let whose = s
            .gh_stack
            .map_or_else(|| "its PRs".to_owned(), |n| format!("GitHub stack #{n}"));
        match self.stack_prs() {
            Ok(prs) => match judge_prs(prs, s) {
                Ok(()) => Verdict::Met(format!(
                    "{pushed} and {whose} holds its PRs, each open or merged"
                )),
                Err(why) => Verdict::Unmet(why),
            },
            Err(StackApiError::Gone(w)) => Verdict::Unmet(format!("{whose} is gone: {w}")),
            Err(StackApiError::Failed(w)) => Verdict::Unknown(w.clone()),
        }
    }

    /// The layer branches on origin under the stack's prefix, read once.
    fn layer_origin(&self, s: &StackPushed) -> &Result<BTreeMap<String, String>, String> {
        self.layer_origin.get_or_init(|| {
            if self.offline.is_some() {
                let pat = format!("refs/remotes/origin/{}", s.prefix);
                let out = git::run(
                    &self.repo,
                    &["for-each-ref", "--format=%(refname) %(objectname)", &pat],
                )
                .map_err(|e| format!("{e:#}"))?;
                return Ok(out
                    .lines()
                    .filter_map(|l| l.split_once(' '))
                    .filter_map(|(r, sha)| {
                        Some((
                            r.strip_prefix("refs/remotes/origin/")?.to_owned(),
                            sha.to_owned(),
                        ))
                    })
                    .collect());
            }
            crate::push::ls_remote_by(&self.repo, &s.prefix, self.deadline)
                .map_err(|e| format!("{e:#}"))
        })
    }

    /// The PRs of the stack's GitHub stack, one `gh api` call per gate.
    pub fn stack_prs(&self) -> &Result<Vec<ApiPr>, StackApiError> {
        self.stack_prs.get_or_init(|| {
            let s = self
                .stack_task
                .as_ref()
                .ok_or_else(|| StackApiError::Failed("not a stack task's gate".to_owned()))?;
            let repo = match self.gh_repo() {
                Ok(r) => crate::push::GhRepo::parse(r)
                    .map_err(|e| StackApiError::Failed(format!("{e:#}")))?,
                Err(e) => return Err(StackApiError::Failed(e.why.clone())),
            };
            read_pushed_prs(&self.repo, &repo, s, self.deadline)
        })
    }

    /// Whether everything `tip` changes is on the trunk (D-12).
    pub fn landed(&self, tip: &str) -> Result<Verdict> {
        let base = match self.trunk_ref() {
            Ok(b) => b,
            Err(why) => return Ok(Verdict::Unknown(why.clone())),
        };
        Ok(match unlanded(&self.repo, base, tip)? {
            None => Verdict::Met(format!("its work is on {}", short_ref(base))),
            Some(why) => Verdict::Unmet(why),
        })
    }

    fn on_remote(&self, tip: &str) -> Result<Verdict> {
        let rule = self.done_when.as_str();
        if !self.has_remote {
            return Ok(Verdict::Unknown(format!(
                "the repo has no origin remote, so done-when {rule} cannot be checked"
            )));
        }
        let (rb, full) = match self.remote_ref() {
            Err(why) => return Ok(Verdict::Unknown(why.clone())),
            Ok(None) => {
                return Ok(Verdict::Unmet(format!(
                    "origin has no branch {}, so it is not pushed",
                    self.remote_branch_name()
                        .unwrap_or_else(|_| self.branch.clone())
                )));
            }
            Ok(Some(r)) => r,
        };
        let tip_sha = raw_commit(&self.repo, tip)?;
        let remote_sha = raw_commit(&self.repo, full)?;
        let scratch = Scratch::new(&self.repo)?;
        let (code, _) = scratch.git(
            &["merge-base", "--is-ancestor", &tip_sha, &remote_sha],
            &[0, 1],
        )?;
        let short = &tip_sha[..tip_sha.len().min(10)];
        Ok(if code == 0 {
            Verdict::Met(format!("its work is on origin/{rb}"))
        } else {
            Verdict::Unmet(format!("{short} is not on origin/{rb}"))
        })
    }

    fn with_pr(&self, pushed: String) -> Verdict {
        let rb = self.pr_head();
        if let Some(recorded) = &self.offline {
            return match recorded {
                Some(url) => Verdict::Met(format!("{pushed} and PR {url} was recorded")),
                None => {
                    Verdict::Unmet(format!("no PR is recorded for {rb}, and checking needs gh"))
                }
            };
        }
        match self.branch_prs() {
            Ok(prs) => match prs.iter().find(|p| p.live()) {
                Some(p) => Verdict::Met(format!("{pushed} and PR {} is open or merged", p.url)),
                None => Verdict::Unmet(format!("no open or merged PR from {rb}")),
            },
            Err(e) => Verdict::Unknown(e.why.clone()),
        }
    }

    /// The branch the task's PRs come from on origin.
    fn pr_head(&self) -> String {
        self.remote_branch_name()
            .unwrap_or_else(|_| self.branch.clone())
    }

    pub(crate) fn gh_repo(&self) -> &Result<String, PrError> {
        self.gh_repo.get_or_init(|| {
            origin_gh_repo(&self.repo, self.deadline).map_err(|e| pr_error("look up PRs", &e))
        })
    }

    /// The merged PR that put the work at `tip` on `trunk`: the branch's, or one of an spr set
    /// merged there whole. `Err` names a PR that merged elsewhere.
    pub fn merged_into(&self, tip: &str, trunk: &str) -> Result<Option<String>, String> {
        // A failed per-commit lookup must not hide the branch's own merged PR.
        let prs = self.task_prs(tip).unwrap_or_else(|_| TaskPrs {
            branch: self.branch_pr_list().unwrap_or_default(),
            commits: Vec::new(),
        });
        let into = |p: &Pr| p.merged() && p.base.as_deref() == Some(trunk);
        if let Some(p) = prs.branch.iter().find(|p| into(p)) {
            return Ok(Some(p.url.clone()));
        }
        if prs.has_spr()
            && prs.commits.iter().all(|c| {
                c.prs
                    .iter()
                    .any(|p| into(p) && p.head_oid.as_deref() == Some(c.sha.as_str()))
            })
            && let Some(p) = prs.commits.iter().find_map(|c| c.covering())
        {
            return Ok(Some(p.url.clone()));
        }
        let merged = prs
            .branch
            .iter()
            .chain(prs.commits.iter().filter_map(|c| c.covering()))
            .find(|p| p.merged() && !into(p));
        match merged {
            Some(p) => Err(format!(
                "PR {} merged into {}, not into {trunk}",
                p.url,
                p.base.as_deref().unwrap_or("an unknown branch")
            )),
            None => Ok(None),
        }
    }

    /// Same-repo PRs from the task's remote branch.
    pub fn branch_pr_list(&self) -> Result<Vec<Pr>, PrError> {
        self.branch_prs().clone()
    }

    /// Why `gh` cannot be pointed at origin, when it cannot.
    pub fn gh_error(&self) -> Option<String> {
        self.gh_repo().as_ref().err().map(|e| e.why.clone())
    }

    fn branch_prs(&self) -> &Result<Vec<Pr>, PrError> {
        self.pr.get_or_init(|| {
            let gh = self.gh_repo().as_ref().map_err(Clone::clone)?;
            list_prs(&self.repo, gh, &self.pr_head(), self.deadline)
                .map_err(|e| pr_error("look up PRs", &e))
        })
    }

    fn spr_prs(&self, gh: &str, head: &str) -> Result<Vec<Pr>, PrError> {
        if let Some(r) = self.spr.borrow().get(head) {
            return r.clone();
        }
        let r =
            list_prs(&self.repo, gh, head, self.deadline).map_err(|e| pr_error("look up PRs", &e));
        self.spr.borrow_mut().insert(head.to_owned(), r.clone());
        r
    }

    /// The task's PRs at `tip`: the branch's, and for each commit with a `commit-id` trailer the
    /// one from its spr head.
    pub fn task_prs(&self, tip: &str) -> Result<TaskPrs, PrError> {
        let branch = self.branch_prs().as_ref().map_err(Clone::clone)?.clone();
        let commits = self.commit_prs(tip)?;
        Ok(TaskPrs {
            branch,
            commits: commits.as_ref().clone(),
        })
    }

    /// The commits of `trunk..tip`, each with its spr PRs.
    fn commit_prs(&self, tip: &str) -> Result<Rc<Vec<CommitPrs>>, PrError> {
        if let Some(r) = self.prs.borrow().get(tip) {
            return r.clone();
        }
        let r = self.commit_prs_uncached(tip);
        self.prs.borrow_mut().insert(tip.to_owned(), r.clone());
        r
    }

    fn commit_prs_uncached(&self, tip: &str) -> Result<Rc<Vec<CommitPrs>>, PrError> {
        let fail = |why: String| PrError { why, instead: None };
        let gh = self.gh_repo().as_ref().map_err(Clone::clone)?;
        let trunk = self.trunk_ref().as_ref().map_err(|e| fail(e.clone()))?;
        let commits = commit_ids(&self.repo, trunk, tip).map_err(|e| fail(format!("{e:#}")))?;
        let spr_branch = spr_branch(&self.repo, &self.trunk);
        let mut out = Vec::new();
        for (sha, commit_id) in commits {
            let prs = match &commit_id {
                Some(id) => self.spr_prs(gh, &format!("spr/{spr_branch}/{id}"))?,
                None => Vec::new(),
            };
            out.push(CommitPrs {
                sha,
                commit_id,
                prs,
            });
        }
        Ok(Rc::new(out))
    }

    /// Whether spr PRs cover every commit of `tip`.
    fn spr_verdict(&self, tip: &str) -> Spr {
        if !self.has_remote || self.offline.is_some() {
            return Spr::NotApplicable;
        }
        let commits = match self.commit_prs(tip) {
            Ok(c) => c,
            Err(e) if e.why.contains(SPR_TOO_LONG) => return Spr::Unknown(e.why),
            Err(_) => return Spr::NotApplicable,
        };
        if commits.iter().all(|c| c.commit_id.is_none()) {
            return Spr::NotApplicable;
        }
        let missing: Vec<&CommitPrs> = commits.iter().filter(|c| c.covering().is_none()).collect();
        if missing.is_empty() {
            let urls: Vec<&str> = commits
                .iter()
                .filter_map(|c| c.covering().map(|p| p.url.as_str()))
                .collect();
            return Spr::Met(format!(
                "each of its {} commit(s) is in an open or merged spr PR ({})",
                commits.len(),
                urls.join(", ")
            ));
        }
        let shorts: Vec<&str> = missing
            .iter()
            .map(|c| &c.sha[..c.sha.len().min(7)])
            .collect();
        Spr::Unmet(format!(
            "{} of {} commits has no matching spr PR ({})",
            missing.len(),
            commits.len(),
            shorts.join(", ")
        ))
    }

    /// Reuses a trunk fetch another gate already made.
    pub fn seed_trunk(&self, r: Result<String, String>) {
        let _ = self.trunk_ref.set(r);
    }

    /// The trunk this gate has resolved, if a check needed it.
    pub fn trunk_if_fetched(&self) -> Option<Result<String, String>> {
        self.trunk_ref.get().cloned()
    }

    /// The repo's trunk: `origin/<trunk>` freshly fetched with a remote, else the local branch.
    fn trunk_ref(&self) -> &Result<String, String> {
        self.trunk_ref.get_or_init(|| {
            if !self.has_remote {
                return Ok(format!("refs/heads/{}", self.trunk));
            }
            let tracking = format!("refs/remotes/origin/{}", self.trunk);
            if self.offline.is_some() {
                return if git::ref_exists(&self.repo, &tracking) {
                    Ok(tracking)
                } else {
                    Err(format!("origin/{} has not been fetched", self.trunk))
                };
            }
            match git::fetch_by(
                &self.repo,
                &["fetch", "--quiet", "origin", &self.trunk],
                &[&tracking],
                self.deadline,
            ) {
                Ok((true, _, _)) => Ok(format!("refs/remotes/origin/{}", self.trunk)),
                Ok((false, _, e)) => Err(format!(
                    "could not fetch origin/{}, so landed cannot be judged: {e}",
                    self.trunk
                )),
                Err(e) => Err(format!(
                    "could not fetch origin/{}, so landed cannot be judged: {e:#}",
                    self.trunk
                )),
            }
        })
    }

    /// The task branch's upstream on origin, else `sr/t-<n>`; must be a valid branch name.
    /// Tasks started before D-13 track `origin/<base>`, so an upstream on the trunk, origin's
    /// HEAD or any other shared branch is not the task's and is ignored.
    fn remote_branch_name(&self) -> Result<String, String> {
        let get = |k: &str| {
            git::run(
                &self.repo,
                &["config", "--get", &format!("branch.{}.{k}", self.branch)],
            )
            .ok()
            .filter(|s| !s.is_empty())
        };
        let rb = match (get("remote").as_deref(), get("merge")) {
            (Some("origin"), Some(m)) => m
                .strip_prefix("refs/heads/")
                .map(str::to_owned)
                .filter(|rb| !self.is_shared(rb))
                .unwrap_or_else(|| self.branch.clone()),
            _ => self.branch.clone(),
        };
        match git::run_status(
            &self.repo,
            &["check-ref-format", &format!("refs/heads/{rb}")],
        ) {
            Ok((true, _)) => Ok(rb),
            _ => Err(format!("{rb:?} is not a valid branch name")),
        }
    }

    fn is_shared(&self, rb: &str) -> bool {
        if rb == self.trunk || self.shared.iter().any(|s| s == rb) {
            return true;
        }
        git::run(
            &self.repo,
            &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
        )
        .is_ok_and(|h| h.strip_prefix("refs/remotes/origin/") == Some(rb))
    }

    /// Fetches the remote branch; `Ok(None)` when origin does not have it.
    fn remote_ref(&self) -> &Result<Option<(String, String)>, String> {
        self.remote_ref.get_or_init(|| {
            let rb = self.remote_branch_name()?;
            let full = format!("refs/remotes/origin/{rb}");
            if self.offline.is_some() {
                return Ok(git::ref_exists(&self.repo, &full).then_some((rb, full)));
            }
            let spec = format!("+refs/heads/{rb}:{full}");
            match git::fetch_by(
                &self.repo,
                &["fetch", "--quiet", "--no-tags", "origin", &spec],
                &[&full],
                self.deadline,
            ) {
                Ok((true, _, _)) => Ok(Some((rb, full))),
                Ok((false, _, e)) if e.contains("couldn't find remote ref") => Ok(None),
                Ok((false, _, e)) => Err(format!(
                    "could not fetch origin/{rb}, so pushed cannot be judged: {e}"
                )),
                Err(e) => Err(format!(
                    "could not fetch origin/{rb}, so pushed cannot be judged: {e:#}"
                )),
            }
        })
    }
}

enum Spr {
    Met(String),
    Unmet(String),
    Unknown(String),
    /// No commit carries a `commit-id`, there is no origin, or the lookup failed in a way the
    /// branch rule already reports.
    NotApplicable,
}

const SPR_TOO_LONG: &str = "more than 20 commits; spr matching is bounded";

fn pr_error(what: &str, e: &anyhow::Error) -> PrError {
    PrError {
        why: format!("could not {what} with gh: {e:#}"),
        instead: e
            .chain()
            .find_map(|c| c.downcast_ref::<Unusable>())
            .map(|u| u.instead),
    }
}

/// Same-repo PRs, in any state, whose head branch is `head`, via `gh` (`$SR_GH`).
fn list_prs(repo: &Path, gh_repo: &str, head: &str, deadline: Option<Instant>) -> Result<Vec<Pr>> {
    let mut cmd = Command::new(gh_bin());
    cmd.current_dir(repo).env("GH_PROMPT_DISABLED", "1").args([
        "pr",
        "list",
        &format!("--repo={gh_repo}"),
        "--head",
        head,
        "--state",
        "all",
        "--json",
        "number,state,url,isCrossRepository,headRefOid,baseRefName",
        "--limit",
        "20",
    ]);
    let out = git::output_by(&mut cmd, deadline).context("running gh pr list")?;
    if !out.status.success() {
        bail!(
            "gh pr list failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let prs: Value = serde_json::from_slice(&out.stdout).context("parsing gh pr list output")?;
    let prs = prs.as_array().context("gh pr list did not print a list")?;
    Ok(prs
        .iter()
        .filter(|p| p.get("isCrossRepository").and_then(Value::as_bool) == Some(false))
        .filter_map(|p| {
            Some(Pr {
                number: p.get("number")?.as_i64()?,
                state: p.get("state")?.as_str()?.to_owned(),
                url: p.get("url")?.as_str()?.to_owned(),
                head_oid: p
                    .get("headRefOid")
                    .and_then(Value::as_str)
                    .map(str::to_ascii_lowercase),
                base: p
                    .get("baseRefName")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        })
        .collect())
}

/// What the required checks of a PR say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checks {
    /// gh reports no required check, so nothing proves the PR is green.
    NoneRequired,
    /// At least one required check is still running; the count of those pending.
    Pending(usize),
    /// Names of required checks that failed or were canceled.
    Failing(Vec<String>),
    /// Every required check passed or was skipped; how many were reported.
    Green(usize),
}

/// A PR's state, head and review decision, without its checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrView {
    pub number: i64,
    /// `OPEN`, `MERGED` or `CLOSED`.
    pub state: String,
    pub url: String,
    pub head_oid: String,
    /// `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED`; `None` when the repo requires no review.
    pub review_decision: Option<String>,
    /// Whether the PR is a draft. A missing `isDraft` reads as a draft: this guards a condition
    /// that merges, so it fails closed (the push code reads a missing field as not a draft).
    pub draft: bool,
}

fn gh_pr(
    repo: &Path,
    gh_repo: &str,
    sub: &str,
    number: i64,
    rest: &[&str],
    deadline: Option<Instant>,
) -> Result<std::process::Output> {
    let mut cmd = Command::new(gh_bin());
    cmd.current_dir(repo)
        .env("GH_PROMPT_DISABLED", "1")
        .args(["pr", sub, &number.to_string(), &format!("--repo={gh_repo}")])
        .args(rest);
    git::output_by(&mut cmd, deadline).with_context(|| format!("running gh pr {sub}"))
}

/// `gh pr view` of PR `number` under `deadline`. A PR from a fork is refused.
pub fn pr_view(
    repo: &Path,
    gh_repo: &str,
    number: i64,
    deadline: Option<Instant>,
) -> Result<PrView> {
    let out = gh_pr(
        repo,
        gh_repo,
        "view",
        number,
        &[
            "--json",
            "state,reviewDecision,headRefOid,isCrossRepository,url,isDraft",
        ],
        deadline,
    )?;
    if !out.status.success() {
        bail!(
            "gh pr view {number} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let v: Value = serde_json::from_slice(&out.stdout).context("parsing gh pr view output")?;
    if v.get("isCrossRepository").and_then(Value::as_bool) != Some(false) {
        bail!(
            "PR #{number} is from a fork or its origin is unknown; sr acts only on same-repo PRs"
        );
    }
    let text = |k: &str| v.get(k).and_then(Value::as_str);
    Ok(PrView {
        number,
        state: text("state")
            .context("gh pr view printed no state")?
            .to_owned(),
        url: text("url").context("gh pr view printed no url")?.to_owned(),
        head_oid: text("headRefOid")
            .context("gh pr view printed no headRefOid")?
            .to_ascii_lowercase(),
        review_decision: text("reviewDecision")
            .filter(|d| !d.is_empty())
            .map(str::to_owned),
        draft: v.get("isDraft").and_then(Value::as_bool) != Some(false),
    })
}

/// A PR with the verdict of its required checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrReview {
    pub view: PrView,
    pub checks: Checks,
}

/// `pr_view` plus `gh pr checks --required`, whose exit status 8 (pending) is a result and
/// whose "no required checks reported" reads as none.
pub fn pr_review(
    repo: &Path,
    gh_repo: &str,
    number: i64,
    deadline: Option<Instant>,
) -> Result<PrReview> {
    let view = pr_view(repo, gh_repo, number, deadline)?;
    let out = gh_pr(
        repo,
        gh_repo,
        "checks",
        number,
        &["--required", "--json", "name,state,bucket"],
        deadline,
    )?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let checks = match serde_json::from_slice::<Value>(&out.stdout) {
        Ok(Value::Array(rows)) => checks_of(&rows),
        _ if stderr.contains("no required checks reported") => Checks::NoneRequired,
        _ => bail!(
            "gh pr checks {number} failed ({}): {}",
            out.status,
            stderr.trim()
        ),
    };
    Ok(PrReview { view, checks })
}

pub(crate) fn checks_of(rows: &[Value]) -> Checks {
    if rows.is_empty() {
        return Checks::NoneRequired;
    }
    let (mut pending, mut failing) = (0, Vec::new());
    for r in rows {
        let name = r.get("name").and_then(Value::as_str).unwrap_or("?");
        match r.get("bucket").and_then(Value::as_str) {
            Some("pass" | "skipping") => {}
            Some("fail" | "cancel") => failing.push(name.to_owned()),
            // An unknown bucket is not proof of green.
            _ => pending += 1,
        }
    }
    if !failing.is_empty() {
        Checks::Failing(failing)
    } else if pending > 0 {
        Checks::Pending(pending)
    } else {
        Checks::Green(rows.len())
    }
}

/// `GET repos/{o}/{r}/stacks/{n}` through `gh api`: a 404 means the stack is gone.
pub(crate) fn read_stack_api(
    dir: &Path,
    repo: &crate::push::GhRepo,
    number: i64,
    deadline: Option<Instant>,
) -> Result<Vec<ApiPr>, StackApiError> {
    let endpoint = format!("repos/{}/{}/stacks/{number}", repo.owner, repo.name);
    let mut cmd = Command::new(gh_bin());
    cmd.current_dir(dir)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .args(["api", "--hostname", &repo.host, &endpoint]);
    let deadline = deadline.unwrap_or_else(|| Instant::now() + std::time::Duration::from_secs(60));
    let out = git::output_by(&mut cmd, Some(deadline))
        .map_err(|e| StackApiError::Failed(format!("could not run gh api: {e:#}")))?;
    if !out.status.success() {
        let text = crate::assemble::escape(String::from_utf8_lossy(&out.stderr).trim());
        return Err(if text.contains("404") || text.contains("Not Found") {
            StackApiError::Gone(text)
        } else {
            StackApiError::Failed(format!("gh api {endpoint} failed: {text}"))
        });
    }
    let v: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| StackApiError::Failed(format!("parsing gh api {endpoint}: {e}")))?;
    parse_stack_api(&v).map_err(StackApiError::Failed)
}

/// `GET repos/{o}/{r}/pulls/{n}` through `gh api`; a 404 means the PR is gone.
pub(crate) fn read_pull_api(
    dir: &Path,
    repo: &crate::push::GhRepo,
    number: i64,
    deadline: Option<Instant>,
) -> Result<PullFull, StackApiError> {
    let endpoint = format!("repos/{}/{}/pulls/{number}", repo.owner, repo.name);
    let mut cmd = Command::new(gh_bin());
    cmd.current_dir(dir)
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .args(["api", "--hostname", &repo.host, &endpoint]);
    let deadline = deadline.unwrap_or_else(|| Instant::now() + std::time::Duration::from_secs(60));
    let out = git::output_by(&mut cmd, Some(deadline))
        .map_err(|e| StackApiError::Failed(format!("could not run gh api: {e:#}")))?;
    if !out.status.success() {
        let text = crate::assemble::escape(String::from_utf8_lossy(&out.stderr).trim());
        return Err(if text.contains("404") || text.contains("Not Found") {
            StackApiError::Gone(text)
        } else {
            StackApiError::Failed(format!("gh api {endpoint} failed: {text}"))
        });
    }
    let v: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| StackApiError::Failed(format!("parsing gh api {endpoint}: {e}")))?;
    parse_pull_api(&v).map_err(StackApiError::Failed)
}

/// Each PR of `numbers`, in that order, read one by one.
pub(crate) fn read_each_pr(
    dir: &Path,
    repo: &crate::push::GhRepo,
    numbers: &[i64],
    deadline: Option<Instant>,
) -> Result<Vec<ApiPr>, StackApiError> {
    numbers
        .iter()
        .map(|n| read_pull_api(dir, repo, *n, deadline).map(|p| p.pr))
        .collect()
}

/// The PRs of a pushed stack: the Stacks API list when a GitHub stack is recorded, else each
/// recorded PR read through the pulls API (a stack of one is not a GitHub stack).
pub(crate) fn read_pushed_prs(
    dir: &Path,
    repo: &crate::push::GhRepo,
    s: &StackPushed,
    deadline: Option<Instant>,
) -> Result<Vec<ApiPr>, StackApiError> {
    match s.gh_stack {
        Some(n) => read_stack_api(dir, repo, n, deadline),
        None => {
            let numbers: Vec<i64> = s.layers.iter().filter_map(|l| l.pr).collect();
            read_each_pr(dir, repo, &numbers, deadline)
        }
    }
}

/// The commits of `trunk..tip`, oldest first, each with its `commit-id` trailer.
fn commit_ids(repo: &Path, trunk: &str, tip: &str) -> Result<Vec<(String, Option<String>)>> {
    let trunk_sha = raw_commit(repo, trunk)?;
    let tip_sha = raw_commit(repo, tip)?;
    let scratch = Scratch::new(repo)?;
    let max = format!("--max-count={}", SPR_MAX_COMMITS + 1);
    let (_, list) = scratch.git(
        &[
            "rev-list",
            "--reverse",
            &max,
            &format!("{trunk_sha}..{tip_sha}"),
        ],
        &[0],
    )?;
    let shas: Vec<&str> = list.lines().collect();
    let msg = tempfile::NamedTempFile::new().context("creating a scratch file")?;
    let mut out = Vec::new();
    for sha in shas {
        let (_, body) = scratch.git(&["log", "-1", "--format=%B", sha], &[0])?;
        std::fs::write(msg.path(), format!("{body}\n"))?;
        let path = msg.path().to_string_lossy().into_owned();
        let (_, trailers) = scratch.git(&["interpret-trailers", "--parse", &path], &[0])?;
        out.push((sha.to_owned(), commit_id_of(&trailers)));
    }
    // Only an spr stack is bounded; a long branch with no `commit-id` is not one.
    if out.len() > SPR_MAX_COMMITS && out.iter().any(|(_, id)| id.is_some()) {
        bail!("{SPR_TOO_LONG}");
    }
    Ok(out)
}

/// The `commit-id` of `git interpret-trailers --parse` output: the last such trailer, key
/// matched case-blind, value 8 to 40 hex digits, lowercased.
fn commit_id_of(trailers: &str) -> Option<String> {
    trailers.lines().rev().find_map(|l| {
        let (key, value) = l.split_once(':')?;
        let value = value.trim();
        (key.trim().eq_ignore_ascii_case("commit-id")
            && (8..=40).contains(&value.len())
            && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| value.to_ascii_lowercase())
    })
}

/// The branch spr pushes under: `githubBranch` of `<repo>/.spr.yml`, else the trunk.
pub(crate) fn spr_branch(repo: &Path, trunk: &str) -> String {
    let named = || -> Option<String> {
        let mut text = String::new();
        std::fs::File::open(repo.join(".spr.yml"))
            .ok()?
            .take(64 * 1024 + 1)
            .read_to_string(&mut text)
            .ok()?;
        if text.len() > 64 * 1024 {
            return None;
        }
        let value = text.lines().find_map(|l| l.strip_prefix("githubBranch:"))?;
        let value = value.split(" #").next()?.trim().trim_matches(['"', '\'']);
        let plain = |c: char| c.is_ascii_alphanumeric() || "._-/".contains(c);
        let valid = !value.is_empty()
            && value.chars().all(plain)
            && !value.contains("..")
            && !value.contains("//")
            && !value.starts_with(['-', '.', '/'])
            && !value.ends_with(['.', '/'])
            && !value.ends_with(".lock");
        valid.then(|| value.to_owned())
    };
    named().unwrap_or_else(|| trunk.to_owned())
}

pub(crate) fn gh_bin() -> std::ffi::OsString {
    std::env::var_os("SR_GH").unwrap_or_else(|| "gh".into())
}

/// Origin as `host/owner/repo` for `gh --repo`, so gh never picks another remote such as a
/// fork's `upstream`. A single candidate (see [`gh_candidates`]) is used as is; when they
/// disagree, see [`first_known`].
pub(crate) fn origin_gh_repo(repo: &Path, deadline: Option<Instant>) -> Result<String> {
    let raw = git::run(repo, &["config", "--get", "remote.origin.url"]).ok();
    let cands = gh_candidates([git::origin_url(repo), raw], |h| ssh_hostname(h, deadline))?;
    match cands.as_slice() {
        [] => {
            return Err(unusable(
                DoneWhen::Pushed,
                "origin's URL does not name a host/owner/repo, so gh cannot be pointed at it",
            ));
        }
        [only] => return Ok(only.to_string()),
        _ => {}
    }
    let known = gh_hosts(deadline)?;
    first_known(cands, &known)
}

/// Distinct repos origin's URLs name, the host git fetches from first: for each URL in order
/// (the `insteadOf` rewrite, then the configured one), the `HostName` an ssh host resolves to
/// via `resolve`, then the literal host. An error unless the first URL names a repo.
fn gh_candidates(
    urls: impl IntoIterator<Item = Option<String>>,
    mut resolve: impl FnMut(&str) -> Result<Option<String>>,
) -> Result<Vec<GhRepo>> {
    let mut urls = urls.into_iter();
    let Some(fetch) = urls.next().flatten() else {
        return Err(unusable(
            DoneWhen::Merged,
            "git cannot tell origin's fetch URL, so gh cannot be pointed at it",
        ));
    };
    if parse_gh_repo(&fetch).is_none() {
        return Err(unusable(
            DoneWhen::Pushed,
            format!(
                "origin's fetch URL ({}) does not name a host/owner/repo, so gh cannot be \
                 pointed at it",
                url_kind(&fetch)
            ),
        ));
    }
    let mut cands: Vec<GhRepo> = Vec::new();
    for url in std::iter::once(fetch).chain(urls.flatten()) {
        let Some(r) = parse_gh_repo(&url) else {
            continue;
        };
        if cands.iter().any(|c| c.same_repo(&r)) {
            continue;
        }
        if r.ssh
            && let Some(host) = resolve(&r.host)?
        {
            let resolved = GhRepo { host, ..r.clone() };
            if !cands.iter().any(|c| c.same_repo(&resolved)) {
                cands.push(resolved);
            }
        }
        cands.push(r);
    }
    Ok(cands)
}

/// Host pairs that serve the same repos, so gh may be asked about one in place of the other.
const SAME_REPOS: &[(&str, &str)] = &[("ssh.github.com", "github.com")];

/// The repo git fetches from (the first candidate), on its own host or a [`SAME_REPOS`] twin
/// gh is logged in to. Another candidate's host may be a different server, so it is never used.
fn first_known(cands: Vec<GhRepo>, known: &[String]) -> Result<String> {
    let Some((fetch, rest)) = cands.split_first() else {
        return Err(unusable(
            DoneWhen::Pushed,
            "origin's URL does not name a host/owner/repo, so gh cannot be pointed at it",
        ));
    };
    let twins = SAME_REPOS
        .iter()
        .filter_map(|&(a, b)| match fetch.host.as_str() {
            h if h == a => Some(b),
            h if h == b => Some(a),
            _ => None,
        });
    if let Some(host) = std::iter::once(fetch.host.as_str())
        .chain(twins)
        .find(|h| known.iter().any(|k| k == h))
    {
        return Ok(GhRepo {
            host: host.to_owned(),
            ..fetch.clone()
        }
        .to_string());
    }
    let others = rest
        .iter()
        .map(GhRepo::to_string)
        .collect::<Vec<_>>()
        .join(", ");
    Err(unusable(
        DoneWhen::Pushed,
        format!(
            "gh is not logged in to {}, the host git fetches origin from ({fetch}); origin's \
             URL also names {others}, which may be a different repo, so gh is not asked about it",
            fetch.host
        ),
    ))
}

/// The `HostName` ssh would connect to for `host`, when it differs (`ssh -G`, `$SR_SSH`).
/// Only a timeout is an error; any other failure leaves the host unresolved.
fn ssh_hostname(host: &str, deadline: Option<Instant>) -> Result<Option<String>> {
    let bin = std::env::var_os("SR_SSH").unwrap_or_else(|| "ssh".into());
    let mut cmd = Command::new(bin);
    cmd.args(["-G", host]);
    let out = match git::output_by(&mut cmd, deadline) {
        Ok(out) if out.status.success() => out,
        Err(e) if e.is::<git::TimedOut>() => {
            return Err(e.context(format!("resolving ssh host {host} with ssh -G")));
        }
        _ => return Ok(None),
    };
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("hostname "))
        .map(|h| h.trim().to_ascii_lowercase())
        .filter(|h| h != &host.to_ascii_lowercase() && is_word(h)))
}

/// The hosts gh is logged in to (`gh auth status --json hosts`).
pub(crate) fn gh_hosts(deadline: Option<Instant>) -> Result<Vec<String>> {
    let mut cmd = Command::new(gh_bin());
    cmd.env("GH_PROMPT_DISABLED", "1")
        .args(["auth", "status", "--json", "hosts", "--no-refresh"]);
    let out = git::output_by(&mut cmd, deadline).context("running gh auth status")?;
    if !out.status.success() {
        bail!(
            "gh auth status failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let v: Value = serde_json::from_slice(&out.stdout).context("parsing gh auth status output")?;
    let hosts = v
        .get("hosts")
        .and_then(Value::as_object)
        .context("gh auth status printed no hosts")?;
    Ok(hosts.keys().map(|h| h.to_ascii_lowercase()).collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct GhRepo {
    host: String,
    owner: String,
    name: String,
    ssh: bool,
}

impl GhRepo {
    fn same_repo(&self, other: &GhRepo) -> bool {
        (&self.host, &self.owner, &self.name) == (&other.host, &other.owner, &other.name)
    }
}

impl std::fmt::Display for GhRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}/{}", self.host, self.owner, self.name)
    }
}

fn is_word(w: &str) -> bool {
    !w.is_empty()
        && !w.starts_with(['-', '.'])
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

/// What kind of URL `url` is, without its credentials or path, for a message.
fn url_kind(url: &str) -> String {
    let word = |w: &str| {
        !w.is_empty()
            && w.chars()
                .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    };
    if let Some((scheme, _)) = url.split_once("://").filter(|(s, _)| word(s)) {
        return format!("{}:// URL", scheme.to_ascii_lowercase());
    }
    if let Some((helper, _)) = url.split_once("::").filter(|(h, _)| word(h)) {
        return format!("{}:: URL", helper.to_ascii_lowercase());
    }
    // git reads a URL as scp-style only when a ':' comes before any '/'.
    match (url.find(':'), url.find('/')) {
        (Some(c), s) if s.is_none_or(|s| c < s) => "scp-style URL".to_owned(),
        _ => "local path".to_owned(),
    }
}

/// Host, owner and repo from an https, ssh or scp-style URL; `None` for anything else.
fn parse_gh_repo(url: &str) -> Option<GhRepo> {
    let (authority, path, ssh) = match url.split_once("://") {
        Some((scheme @ ("https" | "http" | "ssh" | "git+ssh" | "ssh+git" | "git"), rest)) => {
            let (a, p) = rest.split_once('/')?;
            (a, p, scheme.contains("ssh"))
        }
        Some(_) => return None,
        None => {
            let (a, p) = url.split_once(':')?;
            (a, p, true)
        }
    };
    let host = authority.rsplit('@').next()?;
    let host = if url.contains("://") {
        host.split(':').next()?
    } else {
        host
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, name) = path.split_once('/')?;
    (is_word(host) && is_word(owner) && is_word(name)).then(|| GhRepo {
        host: host.to_ascii_lowercase(),
        owner: owner.to_owned(),
        name: name.to_owned(),
        ssh,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    /// A repo with a bare origin and branch `sr/t-1` one commit ahead of main, unpushed.
    fn with_origin() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-q", "-b", "main"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let origin = root.join("origin.git");
        git_in(root, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git_in(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git_in(&repo, &["push", "-q", "origin", "main"]);
        git_in(&repo, &["checkout", "-q", "-b", "sr/t-1"]);
        std::fs::write(repo.join("f"), "x\n").unwrap();
        git_in(&repo, &["add", "f"]);
        git_in(&repo, &["commit", "-q", "-m", "work"]);
        git_in(&repo, &["checkout", "-q", "main"]);
        (dir, repo)
    }

    fn gate(repo: &Path) -> Gate {
        Gate::new(
            repo,
            DoneWhen::Pushed,
            "main",
            true,
            "sr/t-1",
            Vec::new(),
            None,
        )
    }

    #[test]
    fn commit_id_trailer_is_parsed_case_blind_without_a_space() {
        assert_eq!(
            commit_id_of("commit-id:b6454656").as_deref(),
            Some("b6454656")
        );
        assert_eq!(
            commit_id_of("Signed-off-by: x\nCommit-Id: ABCDEF12").as_deref(),
            Some("abcdef12")
        );
        for bad in [
            "commit-id: zzzzzzzz",
            "commit-id: abc123",
            "commit-id:",
            "other: abcdef12",
            &format!("commit-id: {}", "a".repeat(41)),
        ] {
            assert_eq!(commit_id_of(bad), None, "{bad}");
        }
        // The real pipeline: git normalises `commit-id:b6454656`, and the parse reads it.
        let dir = tempfile::tempdir().unwrap();
        let msg = dir.path().join("m");
        std::fs::write(&msg, "subject\n\nbody\n\ncommit-id:b6454656\n").unwrap();
        let parsed = git_in(
            dir.path(),
            &["interpret-trailers", "--parse", msg.to_str().unwrap()],
        );
        assert_eq!(commit_id_of(&parsed).as_deref(), Some("b6454656"));
    }

    #[test]
    fn spr_yml_falls_back_to_the_trunk() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        assert_eq!(spr_branch(repo, "main"), "main", "missing file");
        let write = |t: &str| std::fs::write(repo.join(".spr.yml"), t).unwrap();
        write("githubRepoOwner: a\ngithubRepoName: b\n");
        assert_eq!(spr_branch(repo, "main"), "main", "no key");
        write("githubBranch: develop\n");
        assert_eq!(spr_branch(repo, "main"), "develop");
        write("githubRepoName: b\ngithubBranch: \"release/1.0\" # note\n");
        assert_eq!(spr_branch(repo, "main"), "release/1.0");
        for bad in ["a..b", "-x", "a b", "a//b", "x.lock", "", "a;b"] {
            write(&format!("githubBranch: {bad}\n"));
            assert_eq!(spr_branch(repo, "main"), "main", "{bad:?}");
        }
        write(&format!(
            "# {}\ngithubBranch: develop\n",
            "x".repeat(70 * 1024)
        ));
        assert_eq!(spr_branch(repo, "main"), "main", "oversized file");
    }

    #[test]
    fn pushed_needs_the_tip_on_the_remote_branch() {
        let (_d, repo) = with_origin();
        let tip = git_in(&repo, &["rev-parse", "sr/t-1"]);
        let v = gate(&repo).check(&tip).unwrap();
        assert!(
            matches!(&v, Verdict::Unmet(d) if d.contains("origin has no branch sr/t-1")),
            "{v:?}"
        );

        git_in(&repo, &["push", "-q", "origin", "sr/t-1"]);
        let v = gate(&repo).check(&tip).unwrap();
        assert_eq!(v, Verdict::Met("its work is on origin/sr/t-1".into()));

        let parent = git_in(&repo, &["rev-parse", "sr/t-1~1"]);
        assert!(
            matches!(gate(&repo).check(&parent).unwrap(), Verdict::Met(_)),
            "ancestor counts"
        );

        git_in(&repo, &["checkout", "-q", "sr/t-1"]);
        git_in(&repo, &["commit", "-q", "--allow-empty", "-m", "ahead"]);
        git_in(&repo, &["checkout", "-q", "main"]);
        let ahead = git_in(&repo, &["rev-parse", "sr/t-1"]);
        let v = gate(&repo).check(&ahead).unwrap();
        assert!(
            matches!(&v, Verdict::Unmet(d) if d.contains("is not on origin/sr/t-1")),
            "{v:?}"
        );
    }

    fn pushed_stack(branches: &[(&str, &str)]) -> StackPushed {
        StackPushed {
            name: "s".to_owned(),
            prefix: "sr/stack/s1-s/".to_owned(),
            layers: branches
                .iter()
                .enumerate()
                .map(|(i, (b, sha))| PushedLayer {
                    position: i as i64 + 1,
                    branch: (*b).to_owned(),
                    sha: (*sha).to_owned(),
                    pr: Some(101 + i as i64),
                    merged: false,
                })
                .collect(),
            gh_stack: Some(7),
        }
    }

    fn api(prs: &[(i64, &str, Option<&str>, &str)]) -> Vec<ApiPr> {
        let list: Vec<Value> = prs
            .iter()
            .map(|(n, state, merged, head)| {
                serde_json::json!({"number": n, "state": state, "merged_at": merged,
                                    "head": {"ref": head, "sha": "x"}})
            })
            .collect();
        parse_stack_api(&serde_json::json!({"number": 7, "pull_requests": list})).unwrap()
    }

    const L1: &str = "sr/stack/s1-s/1-t-1";
    const L2: &str = "sr/stack/s1-s/2-t-2";

    #[test]
    fn stacks_api_json_in_order_open_or_merged_meets_the_pr_rule() {
        let s = pushed_stack(&[(L1, "a"), (L2, "b")]);
        let ok = api(&[(101, "open", None, L1), (102, "open", None, L2)]);
        assert_eq!(judge_prs(&ok, &s), Ok(()));
        // `merged_at` set with state closed is merged; a merged PR stays listed.
        let merged = api(&[
            (101, "closed", Some("2026-12-11T00:00:00Z"), L1),
            (102, "open", None, L2),
        ]);
        assert!(merged[0].merged && !merged[0].open);
        assert_eq!(judge_prs(&merged, &s), Ok(()));
    }

    #[test]
    fn stacks_api_json_that_is_not_the_recorded_stack_is_unmet() {
        let s = pushed_stack(&[(L1, "a"), (L2, "b")]);
        let reordered = api(&[(102, "open", None, L2), (101, "open", None, L1)]);
        assert!(
            judge_prs(&reordered, &s)
                .unwrap_err()
                .contains("#102, #101 where sr pushed #101, #102")
        );
        let extra = api(&[
            (101, "open", None, L1),
            (102, "open", None, L2),
            (103, "open", None, "x"),
        ]);
        assert!(
            judge_prs(&extra, &s)
                .unwrap_err()
                .contains("#101, #102, #103")
        );
        let short = api(&[(101, "open", None, L1)]);
        assert!(judge_prs(&short, &s).is_err());
        let closed = api(&[(101, "open", None, L1), (102, "closed", None, L2)]);
        assert_eq!(
            judge_prs(&closed, &s),
            Err("PR #102 was closed without merging".to_owned())
        );
        let wrong = api(&[(101, "open", None, L1), (102, "open", None, "main")]);
        assert!(
            judge_prs(&wrong, &s)
                .unwrap_err()
                .contains("PR #102 is from main, not")
        );
    }

    #[test]
    fn stacks_api_json_without_a_list_is_an_error() {
        assert!(parse_stack_api(&serde_json::json!({"number": 7})).is_err());
        assert!(
            parse_stack_api(&serde_json::json!({"pull_requests": [{"state": "open"}]})).is_err()
        );
    }

    #[test]
    fn the_stack_gate_refuses_a_tip_that_is_not_the_pushed_top() {
        let (_d, repo) = with_origin();
        let top = git_in(&repo, &["rev-parse", "sr/t-1"]);
        let below = git_in(&repo, &["rev-parse", "sr/t-1~1"]);
        let stack = pushed_stack(&[("sr/stack/s1-s/1-t-1", &top)]);
        for dw in [DoneWhen::Pushed, DoneWhen::Pr, DoneWhen::Merged] {
            let g = Gate::stack_task(&repo, dw, "main", true, stack.clone(), None);
            let v = g.check(&below).unwrap();
            assert!(
                matches!(&v, Verdict::Unmet(d) if d.contains("is not the pushed top")),
                "{dw:?}: {v:?}"
            );
        }
        // At the top, and not yet on origin: unmet, naming the branch.
        let g = Gate::stack_task(&repo, DoneWhen::Pushed, "main", true, stack.clone(), None);
        let v = g.check(&top).unwrap();
        assert!(
            matches!(&v, Verdict::Unmet(d) if d.contains("origin has no branch sr/stack/s1-s/1-t-1")),
            "{v:?}"
        );
        assert_eq!(g.rule_name(), "stack pushed");
    }

    #[test]
    fn the_stack_gate_offline_reads_tracking_refs_and_the_recorded_push() {
        let (_d, repo) = with_origin();
        let top = git_in(&repo, &["rev-parse", "sr/t-1"]);
        let layer = "sr/stack/s1-s/1-t-1";
        let stack = pushed_stack(&[(layer, &top)]);
        let offline =
            |dw| Gate::stack_task(&repo, dw, "main", true, stack.clone(), None).offline(None);
        assert!(matches!(
            offline(DoneWhen::Pr).check(&top).unwrap(),
            Verdict::Unmet(_)
        ));
        git_in(
            &repo,
            &["push", "-q", "origin", &format!("{top}:refs/heads/{layer}")],
        );
        // `git push` updated the tracking ref, so no network is needed now.
        assert!(matches!(
            offline(DoneWhen::Pushed).check(&top).unwrap(),
            Verdict::Met(_)
        ));
        // `pr` offline is the recorded push, which a stack gate only exists for.
        assert!(matches!(
            offline(DoneWhen::Pr).check(&top).unwrap(),
            Verdict::Met(_)
        ));
        // `merged` reads origin/main as last fetched: the layer is not on it.
        assert!(matches!(
            offline(DoneWhen::Merged).check(&top).unwrap(),
            Verdict::Unmet(_)
        ));
    }

    #[test]
    fn a_pushed_layer_that_landed_counts_even_when_origin_dropped_the_branch() {
        let (_d, repo) = with_origin();
        let top = git_in(&repo, &["rev-parse", "sr/t-1"]);
        git_in(
            &repo,
            &["push", "-q", "origin", &format!("{top}:refs/heads/main")],
        );
        let stack = pushed_stack(&[("sr/stack/s1-s/1-t-1", &top)]);
        let g = Gate::stack_task(&repo, DoneWhen::Pushed, "main", true, stack, None);
        let v = g.check(&top).unwrap();
        assert!(matches!(v, Verdict::Met(_)), "{v:?}");
    }

    /// The design-t317 case with origin's layer branches deleted: four stacked layers, each
    /// squash-merged onto origin's `main` in order. `(repo, layers, pushed stack)`.
    fn squash_merged_stack() -> (tempfile::TempDir, PathBuf, Vec<String>, StackPushed) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let repo = root.join("repo");
        std::fs::create_dir(&repo).unwrap();
        git_in(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("f"), "base\n").unwrap();
        git_in(&repo, &["add", "f"]);
        git_in(&repo, &["commit", "-q", "-m", "base"]);
        let origin = root.join("origin.git");
        git_in(root, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        git_in(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        let base = git_in(&repo, &["rev-parse", "main"]);
        git_in(&repo, &["checkout", "-q", "-b", "stack"]);
        let mut layers = Vec::new();
        for n in 1..=4 {
            std::fs::write(repo.join("f"), format!("v{n}\n")).unwrap();
            git_in(&repo, &["commit", "-q", "-am", &format!("layer {n}")]);
            layers.push(git_in(&repo, &["rev-parse", "HEAD"]));
        }
        git_in(&repo, &["checkout", "-q", "main"]);
        let mut parent = base;
        for (n, layer) in layers.iter().enumerate() {
            let tree = git_in(&repo, &["rev-parse", &format!("{layer}^{{tree}}")]);
            parent = git_in(
                &repo,
                &[
                    "commit-tree",
                    &tree,
                    "-p",
                    &parent,
                    "-m",
                    &format!("squash {}", n + 1),
                ],
            );
        }
        git_in(&repo, &["reset", "-q", "--hard", &parent]);
        git_in(&repo, &["push", "-q", "origin", "main"]);
        let branches: Vec<(String, String)> = layers
            .iter()
            .enumerate()
            .map(|(i, sha)| (format!("sr/stack/s1-s/{}-t-{}", i + 1, i + 1), sha.clone()))
            .collect();
        let refs: Vec<(&str, &str)> = branches
            .iter()
            .map(|(b, s)| (b.as_str(), s.as_str()))
            .collect();
        let stack = pushed_stack(&refs);
        (dir, repo, layers, stack)
    }

    #[test]
    fn squash_merged_layers_are_met_under_every_rule_with_origin_branches_gone() {
        let (_d, repo, layers, stack) = squash_merged_stack();
        let plain = Gate::new(&repo, DoneWhen::Merged, "main", true, "", vec![], None);
        assert!(
            matches!(plain.landed(&layers[0]).unwrap(), Verdict::Unmet(_)),
            "the single-tip test misses layer 1"
        );
        for dw in [DoneWhen::Merged, DoneWhen::Pushed, DoneWhen::Pr] {
            let g = Gate::stack_task(&repo, dw, "main", true, stack.clone(), None);
            for l in &stack.layers {
                let v = g.layer_met(&stack, l).unwrap();
                assert!(matches!(v, Verdict::Met(_)), "{dw:?} {}: {v:?}", l.branch);
            }
            let v = g.layers_pushed(&stack).unwrap();
            assert!(matches!(v, Verdict::Met(_)), "{dw:?}: {v:?}");
        }
    }

    #[test]
    fn a_stacked_member_is_met_through_the_carry_and_directly() {
        let (_d, repo, layers, stack) = squash_merged_stack();
        let tree_of = |c: &str| git_in(&repo, &["rev-parse", &format!("{c}^{{tree}}")]);
        let member = |i: usize| {
            let l = &stack.layers[i];
            let row = crate::assemble::LayerRow {
                assembly: 1,
                position: l.position,
                task: l.position,
                branch: l.branch.clone(),
                sha: l.sha.clone(),
                tree: tree_of(&l.sha),
                source_tip: l.sha.clone(),
                merge_base: l.sha.clone(),
            };
            Gate::stacked_member(&repo, row, &l.sha, stack.layers.clone(), Some("main"), None)
        };
        // Layer 2's own tip conflicts with the trunk, but the stack carries it.
        let v = member(1).check(&layers[1]).unwrap();
        assert!(matches!(v, Verdict::Met(_)), "{v:?}");
        // The top landed directly.
        let v = member(3).check(&layers[3]).unwrap();
        assert!(matches!(v, Verdict::Met(_)), "{v:?}");
        // A tip the layer does not hold is not carried.
        let v = member(1).check(&layers[2]).unwrap();
        assert!(matches!(v, Verdict::Unmet(_)), "{v:?}");
        // Without the stack's layers there is nothing to carry it.
        let l = &stack.layers[1];
        let row = crate::assemble::LayerRow {
            assembly: 1,
            position: 2,
            task: 2,
            branch: l.branch.clone(),
            sha: l.sha.clone(),
            tree: tree_of(&l.sha),
            source_tip: l.sha.clone(),
            merge_base: l.sha.clone(),
        };
        let alone = Gate::stacked_member(&repo, row, &l.sha, Vec::new(), Some("main"), None);
        assert!(matches!(
            alone.check(&layers[1]).unwrap(),
            Verdict::Unmet(_)
        ));
    }

    #[test]
    fn upstream_on_origin_names_the_remote_branch() {
        let (_d, repo) = with_origin();
        git_in(
            &repo,
            &["push", "-q", "-u", "origin", "sr/t-1:spr/main/abc"],
        );
        let tip = git_in(&repo, &["rev-parse", "sr/t-1"]);
        let v = gate(&repo).check(&tip).unwrap();
        assert_eq!(v, Verdict::Met("its work is on origin/spr/main/abc".into()));
    }

    #[test]
    fn upstream_on_the_trunk_or_a_shared_branch_is_not_the_remote_branch() {
        let (_d, repo) = with_origin();
        git_in(&repo, &["push", "-q", "origin", "main:release"]);
        let tip = git_in(&repo, &["rev-parse", "sr/t-1~1"]);
        git_in(&repo, &["branch", "-q", "-f", "sr/t-1", &tip]);
        for up in ["origin/main", "origin/release"] {
            git_in(&repo, &["branch", "-q", "--set-upstream-to", up, "sr/t-1"]);
            let shared = vec!["release".to_owned()];
            let g = Gate::new(
                &repo,
                DoneWhen::Pushed,
                "main",
                true,
                "sr/t-1",
                shared,
                None,
            );
            let v = g.check(&tip).unwrap();
            assert!(
                matches!(&v, Verdict::Met(d) if d == "its work is on origin/main"),
                "{up}: only the landed fallback may pass an untouched branch: {v:?}"
            );
            let g = Gate::new(
                &repo,
                DoneWhen::Pushed,
                "main",
                true,
                "sr/t-1",
                vec![],
                None,
            );
            let v = g.on_remote(&tip).unwrap();
            if up == "origin/main" {
                assert!(
                    matches!(&v, Verdict::Unmet(d) if d.contains("origin has no branch sr/t-1")),
                    "the trunk is always shared: {v:?}"
                );
            } else {
                assert_eq!(
                    v,
                    Verdict::Met("its work is on origin/release".into()),
                    "unlisted"
                );
            }
        }
        git_in(&repo, &["push", "-q", "origin", "sr/t-1"]);
        git_in(
            &repo,
            &["branch", "-q", "--set-upstream-to", "origin/main", "sr/t-1"],
        );
        let v = gate(&repo).on_remote(&tip).unwrap();
        assert_eq!(v, Verdict::Met("its work is on origin/sr/t-1".into()));
    }

    #[test]
    fn gh_repo_comes_from_origins_url() {
        for (url, want) in [
            (
                "git@github.com:acme/widgets.git",
                Some("github.com/acme/widgets"),
            ),
            (
                "https://github.com/acme/widgets",
                Some("github.com/acme/widgets"),
            ),
            (
                "https://u@ghe.example:8443/acme/widgets.git/",
                Some("ghe.example/acme/widgets"),
            ),
            (
                "ssh://git@github.com:22/acme/widgets.git",
                Some("github.com/acme/widgets"),
            ),
            ("/srv/git/widgets.git", None),
            ("file:///srv/acme/widgets.git", None),
            ("https://github.com/acme/widgets/extra", None),
            ("git@github.com:-x/widgets", None),
        ] {
            assert_eq!(
                parse_gh_repo(url).map(|r| r.to_string()).as_deref(),
                want,
                "{url}"
            );
        }
    }

    #[test]
    fn gh_candidates_put_the_host_git_fetches_from_first() {
        let resolve = |h: &str| Ok((h == "github.example").then(|| "ghe.example".to_owned()));
        let cands = |urls: [&str; 2]| {
            gh_candidates(urls.map(|u| Some(u.to_owned())), resolve)
                .unwrap()
                .iter()
                .map(GhRepo::to_string)
                .collect::<Vec<_>>()
        };
        let both = ["github.example".to_owned(), "ghe.example".to_owned()];
        let ssh = "git@github.example:acme/w.git";
        assert_eq!(
            cands([ssh, ssh]),
            ["ghe.example/acme/w", "github.example/acme/w"]
        );
        let https = [
            "https://ghe.corp/acme/w.git",
            "https://github.example/acme/w.git",
        ];
        assert_eq!(cands(https), ["ghe.corp/acme/w", "github.example/acme/w"]);
        let pick = |c: [&str; 2]| {
            let c = gh_candidates(c.map(|u| Some(u.to_owned())), resolve).unwrap();
            first_known(c, &both).unwrap()
        };
        assert_eq!(pick([ssh, ssh]), "ghe.example/acme/w");
        let only_literal = gh_candidates([Some(ssh.to_owned())], resolve).unwrap();
        let known = ["github.example".to_owned()];
        assert!(
            first_known(only_literal, &known).is_err(),
            "never the literal host"
        );
        let e = gh_candidates([Some(ssh.to_owned())], |_| {
            Err(anyhow::anyhow!("timed out"))
        });
        assert!(e.is_err(), "a failed resolve is not swallowed");
    }

    #[test]
    fn gh_falls_back_only_to_a_host_known_to_serve_the_same_repos() {
        let ghe = |h: &str| Ok((h == "github.com").then(|| "ghe.corp.com".to_owned()));
        let c = gh_candidates([Some("git@github.com:acme/w.git".to_owned())], ghe).unwrap();
        let e = first_known(c, &["github.com".to_owned()])
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("ghe.corp.com") && e.contains("github.com/acme/w"),
            "{e}"
        );

        let ssh443 = |h: &str| Ok((h == "github.com").then(|| "ssh.github.com".to_owned()));
        let c = gh_candidates([Some("git@github.com:acme/w.git".to_owned())], ssh443).unwrap();
        assert_eq!(
            first_known(c, &["github.com".to_owned()]).unwrap(),
            "github.com/acme/w"
        );
        let c = gh_candidates([Some("git@gh-443:acme/w.git".to_owned())], |_| {
            Ok(Some("ssh.github.com".to_owned()))
        })
        .unwrap();
        assert_eq!(
            first_known(c, &["github.com".to_owned()]).unwrap(),
            "github.com/acme/w"
        );
    }

    #[test]
    fn an_unparseable_fetch_url_never_falls_back_to_the_configured_one() {
        let configured = Some("git@github.com:acme/w.git".to_owned());
        let github = ["github.com".to_owned()];
        for scheme in ["git+ssh", "ssh+git"] {
            let fetch = Some(format!("{scheme}://git@ghe.corp/acme/w.git"));
            let c = gh_candidates([fetch, configured.clone()], |_| Ok(None)).unwrap();
            assert_eq!(c[0].to_string(), "ghe.corp/acme/w", "{scheme}");
            assert!(c[0].ssh, "{scheme}");
            assert!(first_known(c, &github).is_err(), "{scheme}");
        }
        for (fetch, kind) in [
            ("file:///srv/acme/w.git", "(file:// URL)"),
            ("/srv/acme/w.git", "(local path)"),
            ("../w.git", "(local path)"),
            ("ext::ssh -i key ghe.corp %S acme/w", "(ext:: URL)"),
            ("https://tok:secret@ghe.corp/w", "(https:// URL)"),
        ] {
            let e = gh_candidates([Some(fetch.to_owned()), configured.clone()], |_| Ok(None))
                .unwrap_err()
                .to_string();
            assert!(
                e.contains(kind) && e.contains("does not name a host/owner/repo"),
                "{e}"
            );
            assert!(!e.contains("secret") && !e.contains("github.com"), "{e}");
        }
        let e = gh_candidates([None, configured], |_| Ok(None))
            .unwrap_err()
            .to_string();
        assert!(e.contains("fetch URL"), "{e}");
    }

    #[test]
    fn only_configuration_makes_the_pr_rule_uncheckable() {
        let instead = |e: anyhow::Error| e.downcast_ref::<Unusable>().map(|u| u.instead);
        let e = gh_candidates([Some("/srv/acme/w.git".to_owned())], |_| Ok(None)).unwrap_err();
        assert_eq!(instead(e), Some(DoneWhen::Pushed));
        let e = gh_candidates([None], |_| Ok(None)).unwrap_err();
        assert_eq!(instead(e), Some(DoneWhen::Merged));
        let c = gh_candidates([Some("git@ghe.corp:acme/w.git".to_owned())], |_| {
            Ok(Some("other.corp".to_owned()))
        })
        .unwrap();
        let e = first_known(c, &["github.com".to_owned()]).unwrap_err();
        assert_eq!(instead(e), Some(DoneWhen::Pushed));
        let e = gh_candidates([Some("git@gh:acme/w.git".to_owned())], |_| {
            bail!("timed out")
        })
        .unwrap_err();
        assert_eq!(instead(e), None);

        let (_d, repo) = with_origin();
        let tip = git_in(&repo, &["rev-parse", "sr/t-1"]);
        let g = Gate::new(
            &repo,
            DoneWhen::Pr,
            "main",
            false,
            "sr/t-1",
            Vec::new(),
            None,
        );
        assert!(matches!(g.check(&tip).unwrap(), Verdict::Unknown(_)));
        let want = Uncheckable {
            rule: DoneWhen::Pr,
            instead: DoneWhen::Merged,
        };
        assert_eq!(g.uncheckable(), Some(want));
        git_in(
            &repo,
            &["remote", "set-url", "origin", "/nonexistent/origin.git"],
        );
        let g = Gate::new(
            &repo,
            DoneWhen::Pr,
            "main",
            true,
            "sr/t-1",
            Vec::new(),
            None,
        );
        assert!(matches!(g.check(&tip).unwrap(), Verdict::Unknown(_)));
        assert_eq!(g.uncheckable(), None, "a failed fetch may pass");
    }

    #[test]
    fn gh_candidates_ignore_the_url_scheme_when_deduping() {
        let urls = ["git@github.com:acme/w.git", "https://github.com/acme/w.git"];
        let c = gh_candidates(urls.map(|u| Some(u.to_owned())), |_| Ok(None)).unwrap();
        assert_eq!(c.len(), 1, "{c:?}");
    }

    #[test]
    fn unreachable_origin_is_unknown() {
        let (_d, repo) = with_origin();
        git_in(
            &repo,
            &["remote", "set-url", "origin", "/nonexistent/origin.git"],
        );
        let tip = git_in(&repo, &["rev-parse", "sr/t-1"]);
        let v = gate(&repo).check(&tip).unwrap();
        assert!(
            matches!(&v, Verdict::Unknown(d) if d.contains("could not fetch")),
            "{v:?}"
        );
    }

    #[test]
    fn replace_refs_and_grafts_do_not_make_the_tip_pushed() {
        let (_d, repo) = with_origin();
        let main = git_in(&repo, &["rev-parse", "main"]);
        git_in(&repo, &["push", "-q", "origin", "main:sr/t-1"]);
        let tip = git_in(&repo, &["rev-parse", "sr/t-1"]);
        let tree = git_in(&repo, &["rev-parse", "main^{tree}"]);
        let fake = git_in(&repo, &["commit-tree", &tree, "-p", &tip, "-m", "fake"]);
        git_in(&repo, &["replace", &main, &fake]);
        let v = gate(&repo).check(&tip).unwrap();
        assert!(matches!(v, Verdict::Unmet(_)), "replace ref: {v:?}");
        git_in(&repo, &["replace", "-d", &main]);
        std::fs::write(repo.join(".git/info/grafts"), format!("{main} {tip}\n")).unwrap();
        let v = gate(&repo).check(&tip).unwrap();
        assert!(matches!(v, Verdict::Unmet(_)), "graft: {v:?}");
    }

    #[test]
    fn landed_work_counts_when_the_remote_branch_is_gone() {
        let (_d, repo) = with_origin();
        git_in(&repo, &["merge", "-q", "--squash", "sr/t-1"]);
        git_in(&repo, &["commit", "-q", "-m", "squashed"]);
        git_in(&repo, &["push", "-q", "origin", "main"]);
        let tip = git_in(&repo, &["rev-parse", "sr/t-1"]);
        let v = gate(&repo).check(&tip).unwrap();
        assert_eq!(v, Verdict::Met("its work is on origin/main".into()));
    }

    #[test]
    fn done_when_parses_and_needs_a_remote_for_pushed_and_pr() {
        for s in ["pushed", "pr", "merged"] {
            assert_eq!(DoneWhen::parse(s).unwrap().as_str(), s);
        }
        assert!(DoneWhen::parse("landed").is_err());
        assert!(check_remote(DoneWhen::Merged, "/r", None).is_ok());
        for dw in [DoneWhen::Pushed, DoneWhen::Pr] {
            let e = check_remote(dw, "/r", None).unwrap_err().to_string();
            assert!(e.contains("no origin remote"), "{e}");
            assert!(check_remote(dw, "/r", Some("git@x:y")).is_ok());
        }
    }

    #[test]
    fn a_missing_draft_field_reads_as_not_a_draft() {
        let v = serde_json::json!({"pull_requests": [
            {"number": 1, "state": "open", "draft": true, "head": {"ref": "a", "sha": "s"},
             "base": {"ref": "main"}},
            {"number": 2, "state": "open", "head": {"ref": "b", "sha": "s"},
             "base": {"ref": "a"}},
        ]});
        let prs = parse_stack_api(&v).unwrap();
        assert!(prs[0].draft && !prs[1].draft);
        let one = serde_json::json!({"number": 3, "state": "open", "title": "T", "body": "B",
            "head": {"ref": "c", "sha": "s"}, "base": {"ref": "main"}});
        let full = parse_pull_api(&one).unwrap();
        assert!(!full.pr.draft && full.pr.open);
        assert_eq!((full.title.as_str(), full.body.as_str()), ("T", "B"));
        let merged = serde_json::json!({"number": 4, "state": "closed",
            "merged_at": "2026-01-01T00:00:00Z", "head": {"ref": "c", "sha": "s"},
            "base": {"ref": "main"}});
        assert!(parse_pull_api(&merged).unwrap().pr.merged);
    }
}
