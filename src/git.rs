//! Minimal git helpers; nothing here is destructive (cleanup.rs owns the removals).

use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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

/// Runs `cmd` to completion, or kills its process group at `deadline` and fails. Without a
/// deadline it is `Command::output`. Stdin is closed either way, so nothing waits on a prompt.
pub fn output_by(cmd: &mut Command, deadline: Option<Instant>) -> Result<Output> {
    cmd.stdin(Stdio::null());
    let Some(deadline) = deadline else {
        return Ok(cmd.output()?);
    };
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let pipe = |r: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut r) = r {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        })
    };
    let out = pipe(child.stdout.take().map(|p| Box::new(p) as _));
    let err = pipe(child.stderr.take().map(|p| Box::new(p) as _));
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Output {
                status,
                stdout: out.join().unwrap_or_default(),
                stderr: err.join().unwrap_or_default(),
            });
        }
        if Instant::now() >= deadline {
            // Children such as ssh share the group and would otherwise keep the pipes open.
            let _ = Command::new("kill")
                .args(["-KILL", &format!("-{}", child.id())])
                .stderr(Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();
            bail!("timed out (sr gives network checks a fixed time budget)");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// `git <args>` in `dir` under `deadline`; with one, prompts are disabled (`GIT_TERMINAL_PROMPT=0`,
/// and ssh in batch mode unless the user set `GIT_SSH_COMMAND`). Returns success, stdout, stderr.
pub fn run_by(dir: &Path, args: &[&str], deadline: Option<Instant>) -> Result<(bool, String, String)> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    if deadline.is_some() {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        if std::env::var_os("GIT_SSH_COMMAND").is_none() {
            cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
        }
    }
    let out = output_by(&mut cmd, deadline)
        .with_context(|| format!("running git {}", args.join(" ")))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).trim().to_owned(),
        String::from_utf8_lossy(&out.stderr).trim().to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_by_kills_at_the_deadline() {
        let t = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 5 & sleep 5"]);
        let err = output_by(&mut cmd, Some(t + Duration::from_millis(200))).unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo hi; echo oops >&2; exit 3"]);
        let out = output_by(&mut cmd, Some(Instant::now() + Duration::from_secs(5))).unwrap();
        assert_eq!(out.status.code(), Some(3));
        assert_eq!(out.stdout, b"hi\n");
        assert_eq!(out.stderr, b"oops\n");
    }
}
