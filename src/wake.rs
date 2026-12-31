//! Wakes (D-47): the four Orca mails that wake a chat. A wake is one (kind, ref); its state is
//! the latest row of the append-only `wake_attempt` table, and a wake that was sent, kept for a
//! closed chat or claimed is never sent again. A record is never mailed, only kept in `sr`.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::time::Instant;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::app::Ctx;
use crate::bind::{self, Chat};
use crate::orca;
use crate::watch::Limits;

/// A `sending` row whose wall-clock deadline passed this long ago was left by a dead attempt.
const STALE_GRACE_SECS: u32 = 5;

/// One wake to deliver.
pub struct Wake {
    pub kind: String,
    pub reference: String,
    /// The run of the chat to wake; `None` when sr has stored none.
    pub run: Option<String>,
    /// How the chat is named to the user: `Mira Director`.
    pub title: String,
    /// `handoff` or `question`: the types Orca treats as asking an agent to act.
    pub mail_type: &'static str,
    pub subject: String,
    pub body: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    Sent,
    /// The chat is closed, or sr has no run for it: the record waits for the next claim.
    KeptClosed {
        why: String,
    },
    Failed(String),
    /// Nothing was sent: it was sent or kept before, or another command is sending it now.
    Skipped,
}

fn is_final(result: &str) -> bool {
    matches!(result, "sent" | "kept_closed" | "claimed")
}

/// The latest row of a wake: its result and stored deadline.
pub fn latest(
    conn: &Connection,
    kind: &str,
    reference: &str,
) -> Result<Option<(String, Option<String>)>> {
    Ok(conn
        .query_row(
            "SELECT result, deadline_at FROM wake_attempt WHERE kind = ?1 AND ref = ?2
             ORDER BY id DESC LIMIT 1",
            params![kind, reference],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// The state of a wake: `none` before any attempt.
pub fn state(conn: &Connection, kind: &str, reference: &str) -> Result<String> {
    Ok(latest(conn, kind, reference)?.map_or_else(|| "none".to_owned(), |l| l.0))
}

pub fn append(
    conn: &Connection,
    kind: &str,
    reference: &str,
    run: Option<&str>,
    result: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO wake_attempt(kind, ref, run, result) VALUES (?1, ?2, ?3, ?4)",
        params![kind, reference, run, result],
    )?;
    Ok(())
}

/// True for the one caller that first records (kind, ref); a `told` row is never delivered.
pub fn first_told(conn: &Connection, kind: &str, reference: &str) -> Result<bool> {
    let added = conn.execute(
        "INSERT INTO wake_attempt(kind, ref, result) SELECT ?1, ?2, 'told'
         WHERE NOT EXISTS (SELECT 1 FROM wake_attempt WHERE kind = ?1 AND ref = ?2)",
        params![kind, reference],
    )?;
    Ok(added == 1)
}

/// Every wake whose latest row is a failure or a `sending` that may be left over from a dead
/// attempt, oldest first; `deliver` decides whether any of them is sent again.
pub fn pending(conn: &Connection) -> Result<Vec<(String, String)>> {
    Ok(conn
        .prepare(
            "SELECT kind, ref FROM wake_attempt w
             WHERE (result LIKE 'failed%' OR result = 'sending')
               AND id = (SELECT max(id) FROM wake_attempt x WHERE x.kind = w.kind AND x.ref = w.ref)
             ORDER BY id",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Marks a kept or failed wake as given to a claiming chat; anything else stays.
pub fn mark_claimed(conn: &Connection, kind: &str, reference: &str) -> Result<()> {
    if let Some((result, _)) = latest(conn, kind, reference)?
        && (result == "kept_closed" || result.starts_with("failed"))
    {
        append(conn, kind, reference, None, "claimed")?;
    }
    Ok(())
}

/// A record lock on one byte of `<db>.wake.lock`, held while an attempt is in flight. The
/// kernel drops it when the process dies, so a live attempt is told from a dead one without
/// reading any clock.
struct Lock {
    _file: File,
}

fn key_of(kind: &str, reference: &str) -> i64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in kind.bytes().chain(*b":").chain(reference.bytes()) {
        h = (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3);
    }
    (h & 0x7fff_ffff) as i64
}

impl Lock {
    /// `None` when another process holds the wake's lock.
    fn try_take(ctx: &Ctx, kind: &str, reference: &str) -> Result<Option<Lock>> {
        let mut path = ctx.db_path.clone().into_os_string();
        path.push(".wake.lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        // SAFETY: an all-zero `flock` is a valid value; the fields set below describe one byte.
        let mut fl: libc::flock = unsafe { std::mem::zeroed() };
        fl.l_type = libc::F_WRLCK as _;
        fl.l_whence = libc::SEEK_SET as _;
        fl.l_start = key_of(kind, reference) as _;
        fl.l_len = 1;
        // SAFETY: `fl` is initialised and the descriptor is open.
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &fl) };
        Ok((rc == 0).then_some(Lock { _file: file }))
    }
}

/// Appends `sending` when the wake may be sent now. The wall-clock deadline and the stale
/// check are both SQLite's clock; no monotonic time is stored or compared.
fn begin(ctx: &mut Ctx, w: &Wake, budget_ms: u64) -> Result<bool> {
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let go = match latest(&tx, &w.kind, &w.reference)? {
        None => true,
        Some((r, _)) if r.starts_with("failed") => true,
        Some((r, _)) if is_final(&r) => false,
        // `sending`: stale only once its deadline passed by the grace.
        Some((_, Some(d))) => tx.query_row(
            "SELECT ?1 < strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?2)",
            params![d, format!("-{STALE_GRACE_SECS} seconds")],
            |r| r.get(0),
        )?,
        Some((_, None)) => true,
    };
    if go {
        let modifier = format!("+{}.{:03} seconds", budget_ms / 1000, budget_ms % 1000);
        tx.execute(
            "INSERT INTO wake_attempt(kind, ref, run, deadline_at, result)
             VALUES (?1, ?2, ?3, strftime('%Y-%m-%dT%H:%M:%fZ', 'now', ?4), 'sending')",
            params![w.kind, w.reference, w.run, modifier],
        )?;
    }
    tx.commit()?;
    Ok(go)
}

/// Delivers one wake at most once. Every Orca call of the attempt shares one deadline.
pub fn deliver(ctx: &mut Ctx, w: &Wake) -> Result<Delivery> {
    if latest(&ctx.conn, &w.kind, &w.reference)?.is_some_and(|l| is_final(&l.0)) {
        return Ok(Delivery::Skipped);
    }
    let Some(_lock) = Lock::try_take(ctx, &w.kind, &w.reference)? else {
        return Ok(Delivery::Skipped);
    };
    let limits = Limits::from_env();
    let budget_ms = u64::try_from(limits.call.as_millis()).unwrap_or(30_000);
    if !begin(ctx, w, budget_ms)? {
        return Ok(Delivery::Skipped);
    }
    let deadline = limits.call_deadline();
    let finish = |ctx: &Ctx, result: &str| {
        append(&ctx.conn, &w.kind, &w.reference, w.run.as_deref(), result)
    };
    let Some(run) = w.run.as_deref() else {
        finish(ctx, "kept_closed")?;
        return Ok(Delivery::KeptClosed {
            why: format!("sr has no run stored for the {} chat", w.title),
        });
    };
    match holder_state(ctx, run, deadline) {
        Holder::Closed(why) => {
            finish(ctx, "kept_closed")?;
            return Ok(Delivery::KeptClosed { why });
        }
        Holder::Error(e) => {
            finish(ctx, &failed_text(&e))?;
            return Ok(Delivery::Failed(e));
        }
        Holder::Open => {}
    }
    let payload = serde_json::json!({ "sr_wake": format!("{}:{}", w.kind, w.reference) });
    let to = format!("run:{run}");
    let sent = ctx.orca.run_by(
        [
            "orchestration",
            "send",
            "--to",
            to.as_str(),
            "--type",
            w.mail_type,
            "--subject",
            w.subject.as_str(),
            "--body",
            w.body.as_str(),
            "--payload",
            payload.to_string().as_str(),
        ],
        deadline,
    );
    match sent {
        Ok(_) => {
            finish(ctx, "sent")?;
            Ok(Delivery::Sent)
        }
        Err(e) => {
            let msg = format!("{e:#}");
            finish(ctx, &failed_text(&msg))?;
            Ok(Delivery::Failed(msg))
        }
    }
}

fn failed_text(msg: &str) -> String {
    let one_line: String = msg.chars().take(300).collect::<String>().replace('\n', " ");
    format!("failed: {one_line}")
}

enum Holder {
    Open,
    Closed(String),
    Error(String),
}

fn holder_state(ctx: &Ctx, run: &str, deadline: Option<Instant>) -> Holder {
    match bind::holder_by(ctx, run, deadline) {
        Ok(Chat::Closed) => Holder::Closed("its terminal is closed".to_owned()),
        Ok(Chat::Connected | Chat::Unknown) => Holder::Open,
        Err(e) if orca::failure_code(&e) == Some("run_not_found") => {
            Holder::Closed(format!("Orca has forgotten its run {run}"))
        }
        Err(e) => Holder::Error(format!("{e:#}")),
    }
}

/// The chat of `run` as the overview words it, from one `holder` read.
pub fn chat_word(ctx: &Ctx, run: Option<&str>) -> &'static str {
    let Some(run) = run else {
        return "closed (no run stored)";
    };
    match bind::holder(ctx, run) {
        Ok(Chat::Connected) => "open",
        Ok(Chat::Closed) => "closed",
        Ok(Chat::Unknown) => "unknown",
        Err(e) if orca::failure_code(&e) == Some("run_not_found") => "closed (run forgotten)",
        Err(_) => "unknown",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_keys_differ_per_wake_and_fit_a_byte_offset() {
        assert_ne!(key_of("item", "N-1"), key_of("item", "N-2"));
        assert_ne!(key_of("answer", "N-1:1"), key_of("answer", "N-1:2"));
        assert!(key_of("handoff", "H-1") >= 0);
    }

    #[test]
    fn a_wake_state_is_its_latest_row() {
        let conn = crate::db::open_memory().unwrap();
        assert_eq!(state(&conn, "item", "N-1").unwrap(), "none");
        append(&conn, "item", "N-1", Some("run_a"), "failed: x").unwrap();
        append(&conn, "item", "N-2", Some("run_a"), "sent").unwrap();
        assert_eq!(pending(&conn).unwrap(), [("item".into(), "N-1".into())]);
        append(&conn, "item", "N-1", Some("run_a"), "sent").unwrap();
        assert!(pending(&conn).unwrap().is_empty());
        assert!(
            conn.execute("UPDATE wake_attempt SET result = 'x'", [])
                .is_err()
        );
        assert!(conn.execute("DELETE FROM wake_attempt", []).is_err());
    }
}
