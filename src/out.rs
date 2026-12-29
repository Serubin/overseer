//! Terminal output that never panics: a closed pipe is ignored, so it cannot stop a cleanup.

use std::fmt::Arguments;
use std::io::{self, ErrorKind, Write};
use std::sync::Mutex;

/// A stdout failure other than `EPIPE`, so `main` can still fail a truncated redirect.
static STDOUT_ERROR: Mutex<Option<String>> = Mutex::new(None);

#[doc(hidden)]
pub fn stdout_line(args: Arguments) {
    let mut w = io::stdout().lock();
    if let Err(e) = w.write_fmt(args).and_then(|()| w.write_all(b"\n")) {
        note_stdout_error(&e);
    }
}

/// Writes the line with control and invisible characters escaped, so worker, git, gh or Orca
/// text in an error or warning cannot move the cursor or hide what the user reads.
#[doc(hidden)]
pub fn stderr_line(args: Arguments) {
    stderr_raw_line(format_args!("{}", crate::design::escape(&args.to_string())));
}

/// Writes the line as formatted. Only for text a worker's own tool reads, such as hook feedback.
#[doc(hidden)]
pub fn stderr_raw_line(args: Arguments) {
    let mut w = io::stderr().lock();
    let _ = w.write_fmt(args).and_then(|()| w.write_all(b"\n"));
}

/// With `SR_PANIC_LOG` set, appends each panic message to that file too, since stderr may be
/// closed.
pub fn log_panics() {
    let Some(path) = std::env::var_os("SR_PANIC_LOG") else {
        return;
    };
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(f, "{info}");
        }
        default(info);
    }));
}

/// Flushes stdout and returns the first stdout write error other than a closed pipe.
pub fn finish() -> Option<String> {
    if let Err(e) = io::stdout().lock().flush() {
        note_stdout_error(&e);
    }
    STDOUT_ERROR.lock().ok().and_then(|mut g| g.take())
}

fn note_stdout_error(e: &io::Error) {
    if e.kind() == ErrorKind::BrokenPipe {
        return;
    }
    if let Ok(mut g) = STDOUT_ERROR.lock() {
        g.get_or_insert_with(|| e.to_string());
    }
}

/// `println!` that never panics.
#[macro_export]
macro_rules! outln {
    () => {
        $crate::out::stdout_line(format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::out::stdout_line(format_args!($($arg)*))
    };
}

/// `eprintln!` that never panics; every stderr write error is dropped, not just `EPIPE`.
#[macro_export]
macro_rules! errln {
    () => {
        $crate::out::stderr_line(format_args!(""))
    };
    ($($arg:tt)*) => {
        $crate::out::stderr_line(format_args!($($arg)*))
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_line_escapes_and_raw_line_does_not() {
        let hostile = "a\u{1b}[2Jb\u{202e}c\u{2028}d\nline\ttab";
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "out::tests::stderr_child", "--nocapture"])
            .env("SR_OUT_CHILD", hostile);
        let output = cmd.output().unwrap();
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(
            err.contains("E:a\\u{001b}[2Jb\\u{202e}c\\u{2028}d\nline\ttab\n"),
            "{err:?}"
        );
        assert!(err.contains(&format!("R:{hostile}\n")), "{err:?}");
    }

    #[test]
    fn stderr_child() {
        let Ok(text) = std::env::var("SR_OUT_CHILD") else {
            return;
        };
        stderr_line(format_args!("E:{text}"));
        stderr_raw_line(format_args!("R:{text}"));
    }

    #[test]
    fn only_a_closed_pipe_is_forgotten() {
        note_stdout_error(&io::Error::from(ErrorKind::BrokenPipe));
        assert_eq!(finish(), None);
        note_stdout_error(&io::Error::other("disk full"));
        note_stdout_error(&io::Error::other("second"));
        assert_eq!(finish().as_deref(), Some("disk full"));
        assert_eq!(finish(), None);
    }
}
