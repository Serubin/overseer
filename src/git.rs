//! Minimal git helpers; nothing here is destructive (cleanup.rs owns the removals).

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};

pub fn run(dir: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    if !out.status.success() {
        bail!(
            "git {} failed in {}: {}",
            args.join(" "),
            dir.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Runs git and returns whether it exited 0, with stdout; errors only if git cannot run.
pub fn run_status(dir: &Path, args: &[&str]) -> Result<(bool, String)> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .with_context(|| format!("running git {}", args.join(" ")))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_owned(),
    ))
}

fn try_run(dir: &Path, args: &[&str]) -> Option<String> {
    run(dir, args).ok().filter(|s| !s.is_empty())
}

/// The main checkout of the repo containing `dir`.
pub fn repo_root(dir: &Path) -> Result<String> {
    let common = run(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let common = Path::new(&common);
    let root = if common.file_name().is_some_and(|n| n == ".git") {
        common.parent().context("git dir has no parent")?
    } else {
        common
    };
    Ok(root.to_string_lossy().into_owned())
}

pub fn toplevel(dir: &Path) -> Option<String> {
    try_run(dir, &["rev-parse", "--show-toplevel"])
}

pub fn origin_url(dir: &Path) -> Option<String> {
    try_run(dir, &["remote", "get-url", "origin"])
}

/// origin's HEAD branch, else the first of main/master that exists locally.
pub fn default_base(dir: &Path) -> Option<String> {
    if let Some(h) = try_run(
        dir,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) {
        return Some(h.strip_prefix("origin/").unwrap_or(&h).to_owned());
    }
    ["main", "master"]
        .into_iter()
        .find(|b| ref_exists(dir, &format!("refs/heads/{b}")))
        .map(str::to_owned)
}

pub fn ref_exists(dir: &Path, r: &str) -> bool {
    run(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{r}^{{commit}}"),
        ],
    )
    .is_ok()
}
