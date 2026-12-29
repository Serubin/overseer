//! Reruns in isolated scratch clones (D-26), for adjudication and the design check.

use std::io::Read;
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::flow::{self, TaskRow};
use crate::{db, git, status, store};

/// Output kept from one rerun: the first and the last part of it.
const EXCERPT_HEAD: usize = 2 * 1024;
const EXCERPT_TAIL: usize = 6 * 1024;
/// Most output of one rerun sr holds in memory; the rest is read and dropped.
const MAX_CAPTURE: usize = 32 * 1024 * 1024;

// ---- scratch checkouts --------------------------------------------------------------------

/// The scratch roots, one per command that reruns things.
pub(crate) const ADJUDICATE: &str = "adjudicate";
pub(crate) const CHECK: &str = "check";
const ROOTS: [&str; 2] = [ADJUDICATE, CHECK];

pub(crate) fn scratch_root(data_dir: &Path, kind: &str) -> PathBuf {
    data_dir.join("scratch").join(kind)
}

/// The data directory of the open database, if it is a file.
fn data_dir_of(conn: &Connection) -> Option<PathBuf> {
    let p = conn.path().filter(|p| !p.is_empty())?;
    Path::new(p).parent().map(Path::to_path_buf)
}

/// Whether every component of `path` below `root` is a real directory, not a symlink.
fn plain_below(root: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(root) else {
        return false;
    };
    let mut cur = root.to_path_buf();
    for c in rest.components() {
        cur.push(c);
        match std::fs::symlink_metadata(&cur) {
            Ok(m) if m.is_dir() && !m.file_type().is_symlink() => {}
            _ => return false,
        }
    }
    true
}

/// The clone for `side` of an attempt, made on first use: a shared clone of the repo's object
/// store at `sha`, under the scratch root and never the task worktree.
pub(crate) fn checkout(
    data_dir: &Path,
    kind: &str,
    t: &TaskRow,
    worktree: &str,
    attempt_id: i64,
    side: &str,
    sha: &str,
) -> Result<PathBuf> {
    let root = scratch_root(data_dir, kind);
    db::create_private_dir(&root)?;
    let root = std::fs::canonicalize(&root)?;
    let parent = root.join(&t.task_ref).join(format!("a{attempt_id}"));
    db::create_private_dir(&parent)?;
    let dest = parent.join(side);
    if !plain_below(&root, &parent) {
        bail!(
            "refusing the scratch path {}: it is not a plain directory under {}",
            parent.display(),
            root.display()
        );
    }
    if std::fs::symlink_metadata(&dest).is_ok() && !plain_below(&root, &dest) {
        bail!(
            "refusing the scratch path {}: it is not a plain directory under {}",
            dest.display(),
            root.display()
        );
    }
    if dest.join(".git").is_dir() {
        let here = git::run(&dest, &["rev-parse", "HEAD"])?;
        if here != sha {
            bail!(
                "the {side} checkout is at {here}, not {sha}; remove {}",
                dest.display()
            );
        }
        return Ok(dest);
    }
    let common = git::run(
        Path::new(worktree),
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let out = Command::new("git")
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "clone",
            "--quiet",
            "--shared",
            "--no-checkout",
        ])
        .arg(&common)
        .arg(&dest)
        .output()
        .context("running git clone")?;
    if !out.status.success() {
        bail!(
            "could not clone the repo for the {side} checkout: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    git::run(
        &dest,
        &[
            "-c",
            "core.hooksPath=/dev/null",
            "checkout",
            "--quiet",
            "--detach",
            sha,
        ],
    )
    .with_context(|| format!("checking out {sha} for the {side} side"))?;
    if !plain_below(&root, &dest) {
        bail!("refusing the scratch path {}", dest.display());
    }
    Ok(dest)
}

/// Removes one attempt's scratch clones. Best effort: a failure is a warning.
pub(crate) fn remove_attempt_scratch(data_dir: &Path, task_ref: &str, attempt_id: i64) {
    for kind in ROOTS {
        remove_attempt_under(&scratch_root(data_dir, kind), task_ref, attempt_id);
    }
}

fn remove_attempt_under(root: &Path, task_ref: &str, attempt_id: i64) {
    let Ok(root) = std::fs::canonicalize(root) else {
        return;
    };
    let dir = root.join(task_ref).join(format!("a{attempt_id}"));
    if std::fs::symlink_metadata(&dir).is_err() {
        return;
    }
    if !plain_below(&root, &dir) {
        errln!(
            "sr: warning: not removing {}: it is not a plain directory under the scratch root",
            dir.display()
        );
        return;
    }
    if let Err(e) = std::fs::remove_dir_all(&dir) {
        errln!("sr: warning: could not remove {}: {e}", dir.display());
    }
}

/// Removes the scratch clones of attempts that ended and of closed tasks.
pub(crate) fn sweep(conn: &Connection) {
    let Some(data_dir) = data_dir_of(conn) else {
        return;
    };
    for kind in ROOTS {
        sweep_under(conn, &scratch_root(&data_dir, kind));
    }
}

fn sweep_under(conn: &Connection, root: &Path) {
    let Ok(root) = std::fs::canonicalize(root) else {
        return;
    };
    let Ok(tasks) = std::fs::read_dir(&root) else {
        return;
    };
    for task in tasks.flatten() {
        let name = task.file_name().to_string_lossy().into_owned();
        let Ok(id) = store::parse_task_id(&name) else {
            continue;
        };
        let closed = status::task_status(conn, id)
            .is_ok_and(|s| matches!(s, status::Status::Done | status::Status::Canceled));
        let Ok(attempts) = std::fs::read_dir(task.path()) else {
            continue;
        };
        for a in attempts.flatten() {
            let n = a.file_name().to_string_lossy().into_owned();
            let Some(aid) = n.strip_prefix('a').and_then(|n| n.parse::<i64>().ok()) else {
                continue;
            };
            let running = conn
                .query_row(
                    "SELECT outcome, orca_state, liveness FROM attempt WHERE id = ?1",
                    params![aid],
                    |r| status::AttemptFacts::from_columns(r, 0),
                )
                .optional()
                .ok()
                .flatten()
                .is_some_and(|f| f.is_running());
            if closed || !running {
                remove_attempt_under(&root, &name, aid);
            }
        }
    }
}

/// Removes every scratch clone of a task, for `sr task done` and `sr task cancel`.
pub(crate) fn remove_task_scratch(conn: &Connection, task_id: i64) {
    let Some(data_dir) = data_dir_of(conn) else {
        return;
    };
    for kind in ROOTS {
        let Ok(root) = std::fs::canonicalize(scratch_root(&data_dir, kind)) else {
            continue;
        };
        let dir = root.join(format!("T-{task_id}"));
        if std::fs::symlink_metadata(&dir).is_ok()
            && plain_below(&root, &dir)
            && let Err(e) = std::fs::remove_dir_all(&dir)
        {
            errln!("sr: warning: could not remove {}: {e}", dir.display());
        }
    }
}

/// The command as one `sh -c` string: a single argument is the string itself, several are
/// quoted into one.
pub(crate) fn command_text(args: &[String]) -> Result<String> {
    let text = match args {
        [] => bail!("give the command after `--`"),
        [one] => one.clone(),
        many => many
            .iter()
            .map(|a| flow::shell_quote(a))
            .collect::<Vec<_>>()
            .join(" "),
    };
    if text.trim().is_empty() {
        bail!("the command is empty");
    }
    Ok(text)
}

pub(crate) struct RunOutput {
    pub(crate) exit: Option<i32>,
    pub(crate) timed_out: bool,
    pub(crate) duration: Duration,
    pub(crate) output: Vec<u8>,
}

/// Starts a watcher in the rerun's group that blocks on fd 3, the read end of sr's lifeline pipe,
/// and kills the group when it reads EOF, which is when sr exits for any reason. The command
/// runs as `sh -c "$1"` in place, so its text, `$0` and exit status are what they were.
const LIFELINE: &str = r#"{ cat <&3 >/dev/null 2>&1 && kill -KILL 0; } </dev/null >/dev/null 2>&1 &
exec 3<&-
exec sh -c "$1""#;

/// Runs `sh -c cmd` in `dir` in its own process group, with stdout and stderr on one pipe. A
/// timeout kills the group; a group left behind when the shell exits is killed too, and so is
/// the group when sr itself dies first.
pub(crate) fn run_command(
    dir: &Path,
    cmd: &str,
    env: &[(String, String)],
    timeout: Duration,
) -> Result<RunOutput> {
    let (mut reader, writer) = std::io::pipe().context("creating a pipe")?;
    // Rust pipes are close-on-exec: only the read end reaches the shell, on fd 3.
    let (lifeline_read, _lifeline) = std::io::pipe().context("creating a pipe")?;
    let lifeline_fd = lifeline_read.as_raw_fd();
    let mut c = Command::new("sh");
    c.arg("-c")
        .arg(LIFELINE)
        .arg("sh")
        .arg(cmd)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .process_group(0);
    // SAFETY: dup2 and fcntl are async-signal-safe and touch no memory.
    unsafe {
        c.pre_exec(move || {
            if lifeline_fd == 3 {
                let flags = libc::fcntl(3, libc::F_GETFD);
                if flags < 0 || libc::fcntl(3, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            } else if libc::dup2(lifeline_fd, 3) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    for (k, v) in env {
        c.env(k, v);
    }
    let started = Instant::now();
    let mut child = c.spawn().context("starting sh")?;
    drop(c);
    drop(lifeline_read);
    let pgid = child.id() as i32;
    let drain = std::thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = [0u8; 16 * 1024];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            if out.len() < MAX_CAPTURE {
                let room = MAX_CAPTURE - out.len();
                out.extend_from_slice(&buf[..n.min(room)]);
            }
        }
        out
    });
    let kill_group = || {
        // SAFETY: killing a process group we created has no memory-safety preconditions.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
    };
    let mut timed_out = false;
    let status = loop {
        match child.try_wait()? {
            Some(s) => break s,
            None if started.elapsed() >= timeout => {
                timed_out = true;
                kill_group();
                break child.wait()?;
            }
            None => std::thread::sleep(Duration::from_millis(25)),
        }
    };
    kill_group();
    let output = drain.join().unwrap_or_default();
    Ok(RunOutput {
        exit: if timed_out { None } else { status.code() },
        timed_out,
        duration: started.elapsed(),
        output,
    })
}

/// `data` with every `from` replaced by `to`.
pub(crate) fn replace_bytes(data: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    if from.is_empty() {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        if data[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(data[i]);
            i += 1;
        }
    }
    out
}

/// The first and last part of `clean`, as text without NUL bytes.
pub(crate) fn excerpt(clean: &[u8]) -> String {
    let text = |b: &[u8]| String::from_utf8_lossy(b).replace('\0', "\u{fffd}");
    if clean.len() <= EXCERPT_HEAD + EXCERPT_TAIL {
        return text(clean);
    }
    let omitted = clean.len() - EXCERPT_HEAD - EXCERPT_TAIL;
    format!(
        "{}\n[... {omitted} bytes omitted ...]\n{}",
        text(&clean[..EXCERPT_HEAD]),
        text(&clean[clean.len() - EXCERPT_TAIL..])
    )
}
