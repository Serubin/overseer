//! Optional jj mode (experimental): the per-repo setting, its checks and the checkout guard.

use std::ffi::OsString;
use std::path::Path;

use anyhow::{Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::{cleanup, git};

/// The oldest jj that the checks accept, as (major, minor).
const MIN_VERSION: (u64, u64) = (0, 48);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    /// The user works in jj; sr notices when jj rewrites a task's branch.
    Checkout,
    /// Reserved: jj workspaces for workers. Not built yet.
    Workers,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Checkout => "checkout",
            Mode::Workers => "workers",
        }
    }

    pub fn parse(s: &str) -> Option<Mode> {
        Some(match s {
            "off" => Mode::Off,
            "checkout" => Mode::Checkout,
            "workers" => Mode::Workers,
            _ => return None,
        })
    }
}

pub fn mode_of_repo(conn: &Connection, repo: i64) -> Result<Mode> {
    let s: String = conn.query_row("SELECT jj FROM repo WHERE id = ?1", params![repo], |r| {
        r.get(0)
    })?;
    Mode::parse(&s).ok_or_else(|| anyhow::anyhow!("repo {repo} stores jj mode {s:?}"))
}

pub fn mode_of_task(conn: &Connection, task: i64) -> Result<Mode> {
    let s: String = conn.query_row(
        "SELECT r.jj FROM task t JOIN workspace w ON w.id = t.workspace_id
         JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    Mode::parse(&s).ok_or_else(|| anyhow::anyhow!("task {task} has a repo with jj mode {s:?}"))
}

/// The jj binary: `$SR_JJ`, else `jj` on the PATH.
pub fn bin() -> OsString {
    std::env::var_os("SR_JJ").unwrap_or_else(|| "jj".into())
}

/// The major and minor version in `jj --version` output such as `jj 0.48.0-abc123`.
fn parse_version(out: &str) -> Option<(u64, u64)> {
    let v = out.split_whitespace().nth(1)?;
    let mut parts = v.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts
        .next()?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((major, minor))
}

/// What `--jj checkout` and `--jj workers` need: jj on the PATH, version 0.48 or newer, and a
/// colocated repo. Each failure names its check. This is the only place sr runs jj.
pub fn check(repo_path: &str) -> Result<()> {
    let out = match std::process::Command::new(bin()).arg("--version").output() {
        Ok(o) => o,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
            "jj check failed: jj is not on the PATH. Install jj {}.{} or newer, or use --jj off.",
            MIN_VERSION.0,
            MIN_VERSION.1
        ),
        Err(e) => bail!("jj check failed: could not run jj: {e}. Or use --jj off."),
    };
    let text = String::from_utf8_lossy(&out.stdout);
    let text = text.trim();
    let found = out.status.success().then(|| parse_version(text)).flatten();
    match found {
        None => bail!(
            "jj check failed: could not read the jj version. It said: {}",
            crate::design::escape(text)
        ),
        Some(v) if v < MIN_VERSION => bail!(
            "jj check failed: jj is too old. Found {}. Need {}.{} or newer.",
            crate::design::escape(text),
            MIN_VERSION.0,
            MIN_VERSION.1
        ),
        Some(_) => {}
    }
    let root = Path::new(repo_path);
    if !root.join(".jj").is_dir() || !root.join(".git").exists() {
        bail!(
            "jj check failed: this repo is not colocated. Expected a .jj folder next to .git in \
             {repo_path}. Run `jj git init --colocate` there, or use --jj off."
        );
    }
    Ok(())
}

/// A task worktree whose branch jj rewrote from another checkout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rewrite {
    pub branch: String,
    pub worktree: String,
    pub head: String,
    pub tip: String,
}

/// `Some` when the repo is in `checkout` mode and the task's worktree sits on a detached HEAD
/// that nothing in git explains. Every other case returns `None` and runs no git: other modes,
/// no worktree or branch, a stack or check task (detached by design), a rebase or bisect in
/// progress, or an attached HEAD.
pub fn rewritten(conn: &Connection, task: i64) -> Result<Option<Rewrite>> {
    let row: Option<(String, String, Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT r.jj, t.kind, t.worktree, t.branch
             FROM task t JOIN workspace w ON w.id = t.workspace_id
             JOIN repo r ON r.id = w.repo_id WHERE t.id = ?1",
            params![task],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((jj, kind, Some(worktree), Some(branch))) = row else {
        return Ok(None);
    };
    if jj != Mode::Checkout.as_str() || matches!(kind.as_str(), "stack" | "check") {
        return Ok(None);
    }
    let wt = Path::new(&worktree);
    if !wt.is_dir() {
        return Ok(None);
    }
    let (attached, _) = git::run_status(wt, &["symbolic-ref", "--quiet", "HEAD"])?;
    if attached {
        return Ok(None);
    }
    let git_dir = git::run(wt, &["rev-parse", "--absolute-git-dir"])?;
    if cleanup::IN_PROGRESS
        .iter()
        .any(|m| Path::new(&git_dir).join(m).exists())
    {
        return Ok(None);
    }
    let (found, tip) = git::run_status(
        wt,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    )?;
    if !found {
        return Ok(None);
    }
    let head = git::run(wt, &["rev-parse", "HEAD"])?;
    Ok(Some(Rewrite {
        branch,
        worktree,
        head,
        tip,
    }))
}

/// `path` quoted for a shell, only when it needs it.
fn quoted(path: &str) -> String {
    let plain = !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | '+'));
    if plain {
        path.to_owned()
    } else {
        format!("'{}'", path.replace('\'', "'\\''"))
    }
}

impl Rewrite {
    /// For the worker, who runs in the task worktree.
    pub fn worker_text(&self) -> String {
        format!(
            "Your branch was rewritten from another checkout. Check `git log`, then run `git \
             checkout {}`.",
            self.branch
        )
    }

    /// For the Director, whose own checkout must not move onto the task branch.
    pub fn director_text(&self) -> String {
        let wt = quoted(&self.worktree);
        format!(
            "{} was rewritten from another checkout. Its worktree is at {} but the branch is at \
             {}. Check `git -C {wt} log`, then run `git -C {wt} checkout {}`.",
            self.branch,
            crate::done::short(&self.head),
            crate::done::short(&self.tip),
            self.branch
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_version() {
        assert_eq!(parse_version("jj 0.48.0"), Some((0, 48)));
        assert_eq!(parse_version("jj 0.48.0-abc123"), Some((0, 48)));
        assert_eq!(parse_version("jj 1.2.3"), Some((1, 2)));
        assert_eq!(parse_version("jj 0.9"), Some((0, 9)));
        assert_eq!(parse_version("jj"), None);
        assert_eq!(parse_version("jj x.y"), None);
    }

    #[test]
    fn versions_order_by_minor() {
        assert!(parse_version("jj 0.47.9").unwrap() < MIN_VERSION);
        assert!(parse_version("jj 0.100.0").unwrap() > MIN_VERSION);
    }

    #[test]
    fn quotes_only_what_needs_it() {
        assert_eq!(quoted("/a/b-c_d.e"), "/a/b-c_d.e");
        assert_eq!(quoted("/a b"), "'/a b'");
        assert_eq!(quoted("/a'b"), "'/a'\\''b'");
    }
}
