//! Minimal git helpers; nothing here is destructive (cleanup.rs owns the removals).

use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex, mpsc};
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
    let out = Pipe::read(child.stdout.take().map(|p| Box::new(p) as _));
    let err = Pipe::read(child.stderr.take().map(|p| Box::new(p) as _));
    loop {
        if let Some(status) = child.try_wait()? {
            // A grandchild (an ssh ControlPersist master) may hold the pipes open long after exit.
            let until = Instant::now() + DRAIN.min(deadline.saturating_duration_since(Instant::now()));
            return Ok(Output {
                status,
                stdout: out.take_by(until),
                stderr: err.take_by(until),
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

/// How long output may keep draining after the child exits, within the deadline.
const DRAIN: Duration = Duration::from_millis(250);

/// A pipe read on its own thread into a shared buffer, so a reader blocked by a pipe that
/// never closes can be abandoned with what it has read so far.
struct Pipe {
    buf: Arc<Mutex<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}

impl Pipe {
    fn read(r: Option<Box<dyn std::io::Read + Send>>) -> Pipe {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let (tx, done) = mpsc::channel();
        let shared = Arc::clone(&buf);
        std::thread::spawn(move || {
            if let Some(mut r) = r {
                let mut chunk = [0u8; 8192];
                while let Ok(n @ 1..) = r.read(&mut chunk) {
                    shared.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&chunk[..n]);
                }
            }
            let _ = tx.send(());
        });
        Pipe { buf, done }
    }

    fn take_by(&self, until: Instant) -> Vec<u8> {
        let _ = self.done.recv_timeout(until.saturating_duration_since(Instant::now()));
        std::mem::take(&mut *self.buf.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// `git fetch` (`args`) under `deadline`. A fetch killed at the deadline can leave a
/// `<ref>.lock` behind; those for `refs` that did not exist before the fetch are removed.
pub fn fetch_by(
    dir: &Path,
    args: &[&str],
    refs: &[&str],
    deadline: Option<Instant>,
) -> Result<(bool, String, String)> {
    let Some(common) = deadline.and_then(|_| common_dir(dir)) else {
        return run_by(dir, args, deadline);
    };
    without_new_locks(&common, refs, || run_by(dir, args, deadline))
}

fn common_dir(dir: &Path) -> Option<PathBuf> {
    try_run(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .map(PathBuf::from)
}

/// Runs `f`; if it fails, removes each `<ref>.lock` under `git_dir` that appeared while it ran.
fn without_new_locks<T>(git_dir: &Path, refs: &[&str], f: impl FnOnce() -> Result<T>) -> Result<T> {
    let fresh: Vec<PathBuf> = refs
        .iter()
        .map(|r| git_dir.join(format!("{r}.lock")))
        .filter(|p| !p.exists())
        .collect();
    let res = f();
    if res.is_err() {
        for lock in fresh.iter().filter(|p| p.exists()) {
            if let Err(e) = std::fs::remove_file(lock) {
                eprintln!("sr: warning: could not remove {}: {e}", lock.display());
            }
        }
    }
    res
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

    #[test]
    fn output_by_does_not_wait_on_a_grandchild_holding_the_pipes() {
        let t = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo hi; (sleep 5 &); exit 0"]);
        let out = output_by(&mut cmd, Some(t + Duration::from_secs(4))).unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"hi\n");
        assert!(t.elapsed() < Duration::from_secs(2), "{:?}", t.elapsed());
    }

    #[test]
    fn only_locks_that_appeared_during_a_failed_fetch_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let refs = dir.path().join("refs/remotes/origin");
        std::fs::create_dir_all(&refs).unwrap();
        let old = refs.join("main.lock");
        let new = refs.join("sr/t-1.lock");
        std::fs::write(&old, "").unwrap();
        let names = ["refs/remotes/origin/main", "refs/remotes/origin/sr/t-1"];
        let res: Result<()> = without_new_locks(dir.path(), &names, || {
            std::fs::create_dir_all(new.parent().unwrap()).unwrap();
            std::fs::write(&new, "").unwrap();
            bail!("timed out")
        });
        assert!(res.is_err());
        assert!(old.exists(), "a lock held before the fetch is someone else's");
        assert!(!new.exists());

        std::fs::write(&new, "").unwrap();
        std::fs::remove_file(&new).unwrap();
        let ok = without_new_locks(dir.path(), &names[1..], || {
            std::fs::write(&new, "").unwrap();
            Ok(())
        });
        assert!(ok.is_ok());
        assert!(new.exists(), "a successful fetch's files are not touched");
    }
}
