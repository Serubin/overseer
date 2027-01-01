//! The background refresh of `sr ui`: reads Orca off the page's path and deletes nothing.

use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result};
use rusqlite::{OptionalExtension, params};

use crate::app::Ctx;
use crate::{feature, ingest, overview, role, wake};

/// Between the end of one refresh and the start of the next.
const EVERY: Duration = Duration::from_secs(30);
/// With no page asked for this long, refreshing stops.
const IDLE: Duration = Duration::from_secs(120);
/// The page warns once its Orca state is older than this.
const STALE: Duration = Duration::from_secs(120);

/// `$SR_UI_REFRESH_MS`, else [`EVERY`].
fn every() -> Duration {
    std::env::var("SR_UI_REFRESH_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(EVERY, Duration::from_millis)
}

/// When to refresh, by the wall clock: `Instant` stops while a Mac sleeps.
#[derive(Debug, Default)]
pub struct Schedule {
    asked: Option<SystemTime>,
    ran: Option<SystemTime>,
    /// A page was asked for first, or again after a gap.
    at_once: bool,
}

impl Schedule {
    pub fn asked(&mut self, now: SystemTime) {
        // A clock that went backwards reads as a gap.
        let gap = self
            .asked
            .and_then(|a| now.duration_since(a).ok())
            .is_none_or(|d| d > IDLE);
        self.at_once |= gap;
        self.asked = Some(now);
    }

    /// How long until the next refresh is due; `None` when only another page makes one due.
    pub fn wait(&self, now: SystemTime, every: Duration) -> Option<Duration> {
        let asked = self.asked?;
        if self.at_once {
            return Some(Duration::ZERO);
        }
        if now.duration_since(asked).is_ok_and(|d| d > IDLE) {
            return None;
        }
        let since = self.ran.and_then(|r| now.duration_since(r).ok());
        Some(since.map_or(Duration::ZERO, |d| every.saturating_sub(d)))
    }

    pub fn started(&mut self) {
        self.at_once = false;
    }

    /// The end of a run, so a slow Orca is not asked again back to back.
    pub fn ran(&mut self, now: SystemTime) {
        self.ran = Some(now);
        // A page stamped ahead of a clock moved back would keep refreshing going.
        self.asked = self.asked.map(|a| a.min(now));
    }
}

/// What one refresh found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Orca was read, at this local time of day.
    Read(String),
    /// `sr` knows no run, so Orca was not asked.
    NoRun,
    Failed,
}

/// What the page says about how old its worker states are.
#[derive(Debug, Clone)]
pub struct OrcaState {
    /// Where the wait for a first read counts from: the server's start, or the last refresh
    /// that found no run.
    since: SystemTime,
    read: Option<(SystemTime, String)>,
    no_run: bool,
}

impl OrcaState {
    pub fn new(started: SystemTime) -> Self {
        OrcaState {
            since: started,
            read: None,
            no_run: false,
        }
    }

    /// Orca is about to be asked, so "no run" no longer holds even if the answer never comes.
    pub fn reading(&mut self) {
        self.no_run = false;
    }

    pub fn apply(&mut self, outcome: Outcome, now: SystemTime) {
        match outcome {
            Outcome::Read(clock) => {
                self.read = Some((now, clock));
                self.no_run = false;
            }
            Outcome::NoRun => {
                self.since = now;
                self.read = None;
                self.no_run = true;
            }
            Outcome::Failed => {
                self.no_run = false;
                // A clock moved back must not put off the warning.
                self.since = self.since.min(now);
                if let Some((at, _)) = &mut self.read {
                    *at = (*at).min(now);
                }
            }
        }
    }

    /// The header stamp's words.
    pub fn stamp(&self) -> String {
        match &self.read {
            _ if self.no_run => "no Orca runs yet".to_owned(),
            Some((_, clock)) => format!("Orca read {clock}"),
            None => "Orca not read yet".to_owned(),
        }
    }

    /// The warning line, once the state is more than two minutes old.
    pub fn warning(&self, now: SystemTime) -> Option<String> {
        if self.no_run {
            return None;
        }
        let stale = |t: SystemTime| now.duration_since(t).is_ok_and(|d| d > STALE);
        match &self.read {
            Some((at, clock)) => stale(*at).then(|| {
                format!(
                    "Orca was last read at {clock}, more than 2 minutes ago. Worker states may \
                     be out of date."
                )
            }),
            None => stale(self.since).then(|| {
                "Orca has not been read since this page's server started, more than 2 minutes \
                 ago. Worker states may be out of date."
                    .to_owned()
            }),
        }
    }
}

/// Whether one chat is open, as `sr overview` words it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatState {
    pub title: String,
    pub state: &'static str,
}

/// The Chief of Staff, each Director and each open feature chat, one `holder` read per run.
pub fn read_chats(ctx: &Ctx) -> Result<Vec<ChatState>> {
    let conn = &ctx.conn;
    let mut chats = vec![("Chief of Staff".to_owned(), role::chief_run(conn)?)];
    for scope in overview::scopes(conn)? {
        let run: Option<String> = conn
            .query_row(
                "SELECT orca_run_id FROM workspace WHERE id = ?1",
                params![scope.director_ws],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        chats.push((role::director_title(conn, scope.director_ws)?, run));
    }
    for f in feature::open_features(conn)? {
        chats.push((feature::title(conn, &f)?, f.run));
    }
    let mut seen: HashMap<Option<String>, &'static str> = HashMap::new();
    Ok(chats
        .into_iter()
        .map(|(title, run)| {
            let state = *seen
                .entry(run.clone())
                .or_insert_with(|| wake::chat_word(ctx, run.as_deref()));
            ChatState { title, state }
        })
        .collect())
}

fn refresh(ctx: &mut Ctx) -> Outcome {
    let read = ctx.read_orca().and_then(|asked| {
        if !asked {
            return Ok(Outcome::NoRun);
        }
        let clock =
            ctx.conn
                .query_row("SELECT strftime('%H:%M:%S', 'now', 'localtime')", [], |r| {
                    r.get(0)
                })?;
        Ok(Outcome::Read(clock))
    });
    read.unwrap_or_else(|e| {
        errln!("sr: warning: Orca ingest failed, state may be stale: {e:#}");
        Outcome::Failed
    })
}

struct State {
    schedule: Schedule,
    orca: OrcaState,
    /// Kept for the work map; this page shows no chat.
    chats: Option<(SystemTime, Vec<ChatState>)>,
}

struct Shared {
    state: Mutex<State>,
    asked: Condvar,
}

impl Shared {
    /// The lock is never held while Orca is read.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn run(&self, mut ctx: Ctx, every: Duration) {
        loop {
            let mut state = self.lock();
            loop {
                state = match state.schedule.wait(SystemTime::now(), every) {
                    Some(d) if d.is_zero() => break,
                    Some(d) => {
                        self.asked
                            .wait_timeout(state, d)
                            .unwrap_or_else(PoisonError::into_inner)
                            .0
                    }
                    None => self
                        .asked
                        .wait(state)
                        .unwrap_or_else(PoisonError::into_inner),
                };
            }
            state.schedule.started();
            drop(state);

            if ingest::knows_a_run(&ctx.conn).unwrap_or(false) {
                self.lock().orca.reading();
            }
            let outcome = refresh(&mut ctx);
            self.lock().orca.apply(outcome, SystemTime::now());
            match read_chats(&ctx) {
                Ok(chats) => self.lock().chats = Some((SystemTime::now(), chats)),
                Err(e) => errln!("sr ui: warning: reading the open chats failed: {e:#}"),
            }
            self.lock().schedule.ran(SystemTime::now());
        }
    }
}

/// The refresh thread.
pub struct Refresher {
    shared: Arc<Shared>,
}

impl Refresher {
    /// Starts the thread with its own connection. It waits for the first page.
    pub fn start(mut ctx: Ctx) -> Result<Self> {
        // A new `Ctx` allows deleting parked build output; this one never may.
        ctx.auto_reclaim = false;
        // Nobody reads this thread's stderr, and it must not use up the once-per-run warning.
        ctx.tell_forgotten = false;
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                schedule: Schedule::default(),
                orca: OrcaState::new(SystemTime::now()),
                chats: None,
            }),
            asked: Condvar::new(),
        });
        let thread = Arc::clone(&shared);
        let every = every();
        std::thread::Builder::new()
            .name("orca-refresh".to_owned())
            .spawn(move || thread.run(ctx, every))
            .context("starting the Orca refresh thread")?;
        Ok(Refresher { shared })
    }

    /// Notes a page request and wakes the thread, without waiting for it.
    pub fn page_asked(&self) -> OrcaState {
        let mut state = self.shared.lock();
        state.schedule.asked(SystemTime::now());
        self.shared.asked.notify_one();
        state.orca.clone()
    }

    /// Whether each chat was open, and when that was read.
    pub fn chats(&self) -> Option<(SystemTime, Vec<ChatState>)> {
        self.shared.lock().chats.clone()
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;
    use crate::orca::Orca;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000 + secs)
    }

    fn secs(s: u64) -> Option<Duration> {
        Some(Duration::from_secs(s))
    }

    /// A schedule with a page at 0 and a refresh that ended at 1.
    fn after_first_run() -> Schedule {
        let mut s = Schedule::default();
        s.asked(at(0));
        s.started();
        s.ran(at(1));
        s
    }

    #[test]
    fn the_first_page_is_due_at_once() {
        let mut s = Schedule::default();
        assert_eq!(s.wait(at(0), EVERY), None, "no page yet");
        s.asked(at(0));
        assert_eq!(s.wait(at(0), EVERY), secs(0));
    }

    #[test]
    fn the_next_run_is_due_thirty_seconds_after_the_last_ended() {
        let mut s = after_first_run();
        assert_eq!(s.wait(at(1), EVERY), secs(30));
        s.asked(at(20));
        assert_eq!(s.wait(at(21), EVERY), secs(10), "a page does not hurry it");
        assert_eq!(s.wait(at(31), EVERY), secs(0));
        assert_eq!(s.wait(at(90), EVERY), secs(0));
    }

    #[test]
    fn no_page_for_two_minutes_stops_refreshing() {
        let s = after_first_run();
        assert_eq!(s.wait(at(120), EVERY), secs(0));
        assert_eq!(s.wait(at(121), EVERY), None);
    }

    #[test]
    fn a_page_after_a_gap_is_due_at_once() {
        let mut s = after_first_run();
        s.ran(at(120));
        s.asked(at(121));
        assert_eq!(s.wait(at(121), EVERY), secs(0));
    }

    #[test]
    fn a_clock_moved_back_counts_as_due() {
        let s = after_first_run();
        assert_eq!(s.wait(at(0), EVERY), secs(0));
        let mut s = after_first_run();
        s.asked(SystemTime::UNIX_EPOCH);
        assert_eq!(s.wait(SystemTime::UNIX_EPOCH, EVERY), secs(0));
    }

    #[test]
    fn after_a_clock_moved_back_refreshing_still_stops() {
        let mut s = Schedule::default();
        s.asked(at(3600));
        s.started();
        s.ran(at(0));
        assert_eq!(s.wait(at(119), EVERY), secs(0));
        assert_eq!(s.wait(at(121), EVERY), None);
    }

    const NEVER_READ: &str = "Orca has not been read since this page's server started, more than \
                              2 minutes ago. Worker states may be out of date.";

    #[test]
    fn a_read_older_than_two_minutes_warns() {
        let mut o = OrcaState::new(at(0));
        o.apply(Outcome::Read("14:02:11".into()), at(10));
        assert_eq!(o.stamp(), "Orca read 14:02:11");
        assert_eq!(o.warning(at(10 + 119)), None);
        assert_eq!(
            o.warning(at(10 + 121)).as_deref(),
            Some(
                "Orca was last read at 14:02:11, more than 2 minutes ago. Worker states may be \
                 out of date."
            )
        );
    }

    #[test]
    fn a_failed_read_keeps_the_last_good_time() {
        let mut o = OrcaState::new(at(0));
        o.apply(Outcome::Read("14:02:11".into()), at(10));
        o.apply(Outcome::Failed, at(40));
        assert_eq!(o.stamp(), "Orca read 14:02:11");
        assert!(o.warning(at(131)).is_some());
    }

    #[test]
    fn a_read_that_hangs_after_no_run_still_warns() {
        let mut o = OrcaState::new(at(0));
        o.apply(Outcome::NoRun, at(10));
        o.reading();
        assert_eq!(o.stamp(), "Orca not read yet");
        assert_eq!(o.warning(at(10 + 121)).as_deref(), Some(NEVER_READ));
    }

    #[test]
    fn a_clock_moved_back_does_not_put_off_the_warning() {
        let mut o = OrcaState::new(at(3600));
        o.apply(Outcome::Read("14:02:11".into()), at(3600));
        o.apply(Outcome::Failed, at(0));
        assert!(o.warning(at(121)).is_some());
    }

    #[test]
    fn never_read_warns_two_minutes_after_the_start() {
        let mut o = OrcaState::new(at(0));
        o.apply(Outcome::Failed, at(5));
        assert_eq!(o.stamp(), "Orca not read yet");
        assert_eq!(o.warning(at(119)), None);
        assert_eq!(o.warning(at(121)).as_deref(), Some(NEVER_READ));
    }

    #[test]
    fn no_known_run_sets_no_time_and_never_warns() {
        let mut o = OrcaState::new(at(0));
        o.apply(Outcome::NoRun, at(500));
        assert_eq!(o.stamp(), "no Orca runs yet");
        assert_eq!(o.warning(at(100_000)), None);
        o.apply(Outcome::Failed, at(600));
        assert_eq!(o.stamp(), "Orca not read yet");
        assert_eq!(
            o.warning(at(500 + 119)),
            None,
            "counted from the last no-run"
        );
        assert_eq!(o.warning(at(500 + 121)).as_deref(), Some(NEVER_READ));
    }

    #[test]
    fn chat_states_read_as_open_closed_and_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let stub = dir.path().join("orca");
        std::fs::write(
            &stub,
            r#"#!/bin/sh
case "$*" in
  *term_live*) echo '{"ok":true,"result":{"terminal":{"connected":true}}}' ;;
  *run_open*) echo '{"ok":true,"result":{"run":{"coordinator_handle":"term_live"}}}' ;;
  *run_closed*) echo '{"ok":true,"result":{"run":{"coordinator_handle":null}}}' ;;
  *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut ctx = Ctx::open(dir.path().join("sr.db")).unwrap();
        ctx.orca = Orca::at(stub);
        ctx.conn
            .execute_batch(
                "INSERT INTO repo(path, default_base) VALUES
                   ('/a', 'main'), ('/b', 'main'), ('/c', 'main');
                 INSERT INTO workspace(orca_id, repo_id, path, orca_run_id) VALUES
                   ('a::/a', 1, '/a', 'run_open'), ('b::/b', 2, '/b', 'run_closed'),
                   ('c::/c', 3, '/c', 'run_lost');",
            )
            .unwrap();
        let chats = read_chats(&ctx).unwrap();
        let got: Vec<(&str, &str)> = chats.iter().map(|c| (c.title.as_str(), c.state)).collect();
        assert_eq!(
            got,
            [
                ("Chief of Staff", "closed (no run stored)"),
                ("a Director", "open"),
                ("b Director", "closed"),
                ("c Director", "unknown"),
            ]
        );
    }
}
