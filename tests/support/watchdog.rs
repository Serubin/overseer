//! Ends a test run's own processes when the process that started it is gone. Shared by the
//! integration tests and the unit tests, which both include this file.

use std::process::{Command, Stdio};

/// The parent of `pid`, read without starting a process.
fn parent_of(pid: i32) -> Option<i32> {
    #[cfg(target_os = "macos")]
    {
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let n = unsafe {
            libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size)
        };
        (n == size).then_some(info.pbi_ppid as i32)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // The command name in parentheses may hold spaces; the state and ppid follow its last `)`.
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }
}

/// Every `(pid, ppid)` now, from `ps`, less the `ps` itself.
fn process_table() -> Vec<(i32, i32)> {
    let Ok(child) = Command::new("ps")
        .args(["-A", "-o", "pid=,ppid="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return Vec::new();
    };
    let ps = child.id() as i32;
    let Ok(out) = child.wait_with_output() else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace().map(|n| n.parse::<i32>());
            Some((f.next()?.ok()?, f.next()?.ok()?))
        })
        .filter(|&(pid, _)| pid != ps)
        .collect()
}

/// Pids in `table` that descend from `root`, parents first.
fn descendants(table: &[(i32, i32)], root: i32) -> Vec<i32> {
    let mut found = vec![root];
    let mut i = 0;
    while i < found.len() {
        let parent = found[i];
        found.extend(table.iter().filter(|e| e.1 == parent).map(|e| e.0));
        i += 1;
    }
    found.split_off(1)
}

/// Ends this process and everything it started, signalling only pids that descend from it:
/// freeze each new descendant first, so none can exit or start more, then kill what the final
/// look at the table still shows below this process.
fn kill_own_tree() -> ! {
    let me = std::process::id() as i32;
    let mut frozen = std::collections::HashSet::new();
    loop {
        let fresh: Vec<i32> = descendants(&process_table(), me)
            .into_iter()
            .filter(|p| frozen.insert(*p))
            .collect();
        if fresh.is_empty() {
            break;
        }
        for pid in fresh {
            unsafe { libc::kill(pid, libc::SIGSTOP) };
        }
    }
    for pid in descendants(&process_table(), me) {
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }
    unsafe { libc::_exit(101) }
}

/// Ends this test run's own processes when what started it is gone, so a run stopped by its
/// caller leaves nothing running. Fires when cargo (this process's parent) dies, or when the
/// shell above cargo dies and cargo does not; `SR_TEST_KEEP_ORPHANED=1` allows the second, for a
/// run deliberately left running after its shell exits.
pub fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let me = std::process::id() as i32;
        let Some(parent) = parent_of(me) else {
            return;
        };
        let above = parent_of(parent).filter(|g| *g > 1);
        let keep = std::env::var("SR_TEST_KEEP_ORPHANED").is_ok_and(|v| v == "1");
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(std::time::Duration::from_millis(100));
                let why = if parent_of(me) != Some(parent) {
                    "the process that started this test run (cargo) is gone"
                } else if !keep && above.is_some() && parent_of(parent) != above {
                    "the shell that started cargo is gone; set SR_TEST_KEEP_ORPHANED=1 for a \
                     run meant to outlive its shell"
                } else {
                    continue;
                };
                // A write to fd 2 itself: libtest swallows `eprintln!` from a test's threads.
                let msg = format!("test run stopped, ending its processes: {why}\n");
                unsafe { libc::write(2, msg.as_ptr().cast(), msg.len()) };
                kill_own_tree();
            }
        });
    });
}
