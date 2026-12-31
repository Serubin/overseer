//! Superseded decisions (D-55): the rows a review rates `superseded`, the hold until the
//! Director confirms them, and what a kept decision sends back to the builder.

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::decisions::{SnapDecision, snapshot_for_attempt};
use crate::design::escape;
use crate::pipeline::{
    self, Area, DecisionRow, DecisionStatus, Finding, PipelineFacts, ReviewReport, Severity,
};

/// A `decision_kept` event: the Director kept `key` at the hold.
#[derive(Debug, Clone)]
pub(crate) struct KeptEvent {
    pub event_id: i64,
    pub key: String,
    /// The verdict event of the rating the keep answers.
    pub rating: i64,
}

#[derive(Deserialize)]
struct KeptBody {
    key: String,
    rating: i64,
}

/// The task's `decision_kept` events, oldest first.
pub(crate) fn kept_events(conn: &Connection, task_id: i64) -> Result<Vec<KeptEvent>> {
    let rows: Vec<(i64, Option<String>)> = conn
        .prepare_cached(
            "SELECT id, body FROM task_event
             WHERE task_id = ?1 AND kind = 'decision_kept' ORDER BY id",
        )?
        .query_map(params![task_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(event_id, body)| kept_of(event_id, body.as_deref()))
        .collect())
}

/// The keep a `decision_kept` event records; `None` when its body does not say.
pub(crate) fn kept_of(event_id: i64, body: Option<&str>) -> Option<KeptEvent> {
    let b: KeptBody = serde_json::from_str(body?).ok()?;
    Some(KeptEvent {
        event_id,
        key: b.key,
        rating: b.rating,
    })
}

/// The keys the Director kept on this task.
pub(crate) fn kept_keys(conn: &Connection, task_id: i64) -> Result<Vec<String>> {
    Ok(kept_events(conn, task_id)?
        .into_iter()
        .map(|k| k.key)
        .collect())
}

/// One review's `superseded` row for a key, with the finding that reports it and the entry it
/// was about, read from the review's own decision snapshot.
#[derive(Debug, Clone)]
pub(crate) struct Rated {
    pub attempt_id: i64,
    pub rev: i64,
    pub plan_review: bool,
    pub row: DecisionRow,
    pub finding: Option<Finding>,
    /// The old entry as the review was given it.
    pub old: Option<SnapDecision>,
}

/// The review with verdict event `event_id` and its row for `key`; `None` when it has none.
pub(crate) fn rated(
    conn: &Connection,
    task_id: i64,
    key: &str,
    event_id: i64,
) -> Result<Option<Rated>> {
    let code: Option<(i64, String, i64)> = conn
        .query_row(
            "SELECT v.attempt_id, v.body, p.revision FROM verdict v JOIN plan p ON p.id = v.plan_id
             WHERE v.event_id = ?1 AND v.task_id = ?2 AND v.role = 'reviewer'",
            params![event_id, task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (plan_review, found) = match code {
        Some(c) => (false, Some(c)),
        None => (
            true,
            conn.query_row(
                "SELECT v.attempt_id, v.body, p.revision FROM plan_verdict v
                 JOIN plan p ON p.id = v.plan_id WHERE v.event_id = ?1 AND v.task_id = ?2",
                params![event_id, task_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?,
        ),
    };
    let Some((attempt_id, body, rev)) = found else {
        return Ok(None);
    };
    let report = ReviewReport::from_stored(&body)?;
    let Some(row) = report.decisions.iter().find(|d| d.id == key).cloned() else {
        return Ok(None);
    };
    let finding = report
        .findings
        .iter()
        .find(|f| {
            f.severity == Severity::FollowUp
                && f.area == Area::Brief
                && f.decision.as_deref() == Some(key)
        })
        .cloned();
    let old = snapshot_for_attempt(conn, attempt_id)?
        .and_then(|s| s.entries.into_iter().find(|e| e.key == key));
    Ok(Some(Rated {
        attempt_id,
        rev,
        plan_review,
        row,
        finding,
        old,
    }))
}

/// The newest rating of `key` as `superseded`, confirmed or not.
pub(crate) fn latest_superseded(
    conn: &Connection,
    task_id: i64,
    facts: &PipelineFacts,
    key: &str,
) -> Result<Option<Rated>> {
    let Some(r) = facts.ratings.iter().rfind(|r| r.key == key && r.superseded) else {
        return Ok(None);
    };
    rated(conn, task_id, key, r.event_id)
}

/// Checks a review's decision rows against the log its attempt was given, the task's approved
/// design and the keys the Director kept.
pub(crate) fn check_report(
    conn: &Connection,
    task_id: i64,
    attempt_id: i64,
    report: &ReviewReport,
) -> Result<()> {
    let log = snapshot_for_attempt(conn, attempt_id)?;
    let design = crate::design::approved_pin(conn, task_id)?;
    let kept = kept_keys(conn, task_id)?;
    let ctx = log.as_ref().map(|l| pipeline::DecisionContext {
        entries: &l.entries,
        design: design.as_ref().map(|(t, a)| (t.as_str(), a.as_str())),
        kept: &kept,
    });
    pipeline::check_decision_rows_in(report, ctx.as_ref())
}

fn json(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// The old entry's words as a review was given them.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Old<'a> {
    Found(&'a str),
    Missing,
}

/// A superseded row as it prints, every worker word escaped.
pub(crate) fn row_lines(row: &DecisionRow, old: Old<'_>) -> Vec<String> {
    let mut out = Vec::new();
    let by = row.superseded_by.as_deref().unwrap_or("?");
    out.push(format!("superseded by {}", escape(by)));
    match old {
        Old::Found(q) => out.push(format!("user: {}", escape(&json(q)))),
        Old::Missing => out.push(format!(
            "user: (entry {} not found in the review's decision snapshot)",
            escape(&row.id)
        )),
    }
    if let Some(q) = &row.quote {
        out.push(format!("replacing: {}", escape(&json(q))));
    }
    if let Some(q) = &row.replaced {
        out.push(format!("replaced: {}", escape(&json(q))));
    }
    if let Some(r) = row.rest {
        out.push(format!("rest: {}", r.as_str()));
    }
    out
}

/// A key waiting for the Director, as `sr task show` lists it.
#[derive(Debug, Clone, Serialize)]
pub struct UnconfirmedView {
    pub key: String,
    /// The review that rated it: `code review` or `plan review`, and its dispatch.
    pub rated_by: String,
    pub dispatch: Option<String>,
    pub superseded_by: Option<String>,
    /// The user's words the review was given for the old decision.
    pub user_quote: Option<String>,
    pub quote: Option<String>,
    pub replaced: Option<String>,
    pub rest: Option<String>,
    pub evidence: String,
}

/// The keys the task waits on, with what the reviewer reported for each.
pub fn unconfirmed_view(conn: &Connection, task_id: i64) -> Result<Vec<UnconfirmedView>> {
    let facts = pipeline::load(conn, task_id)?;
    unconfirmed_of(conn, task_id, &facts)
}

pub(crate) fn unconfirmed_of(
    conn: &Connection,
    task_id: i64,
    facts: &PipelineFacts,
) -> Result<Vec<UnconfirmedView>> {
    let mut out = Vec::new();
    for u in facts.unconfirmed() {
        let Some(r) = rated(conn, task_id, &u.key, u.event_id)? else {
            continue;
        };
        let dispatch: Option<String> = conn.query_row(
            "SELECT orca_dispatch_id FROM attempt WHERE id = ?1",
            params![r.attempt_id],
            |row| row.get(0),
        )?;
        out.push(UnconfirmedView {
            key: u.key.clone(),
            rated_by: if r.plan_review {
                "plan review"
            } else {
                "code review"
            }
            .to_owned(),
            dispatch,
            superseded_by: r.row.superseded_by.clone(),
            user_quote: r.old.map(|o| o.quote),
            quote: r.row.quote.clone(),
            replaced: r.row.replaced.clone(),
            rest: r.row.rest.map(|x| x.as_str().to_owned()),
            evidence: r.row.evidence.clone(),
        });
    }
    Ok(out)
}

impl UnconfirmedView {
    /// The lines `sr task show` and `sr task advance` print; nothing here is unescaped.
    pub fn lines(&self) -> Vec<String> {
        let mut out = vec![format!(
            "{} rated superseded by {} ({}{})",
            self.key,
            escape(self.superseded_by.as_deref().unwrap_or("?")),
            self.rated_by,
            self.dispatch
                .as_deref()
                .map_or(String::new(), |d| format!(" {}", escape(d)))
        )];
        let mut line = |label: &str, text: &Option<String>| {
            if let Some(t) = text {
                out.push(format!("    {label}: {}", escape(&json(t))));
            }
        };
        line("user", &self.user_quote);
        line("replacing", &self.quote);
        line("replaced", &self.replaced);
        if let Some(r) = &self.rest {
            out.push(format!("    rest: {r}"));
        }
        out
    }
}

/// The superseded rows of the latest review verdict of plan `plan_id`, for `sr plan show`.
pub fn plan_review_rows(conn: &Connection, task_id: i64, plan_id: i64) -> Result<Vec<DecisionRow>> {
    Ok(plan_review_rows_with_old(conn, task_id, plan_id)?
        .into_iter()
        .map(|(row, _)| row)
        .collect())
}

/// Those rows, each with the old entry's quote from the reviewing attempt's own snapshot.
pub fn plan_review_rows_with_old(
    conn: &Connection,
    task_id: i64,
    plan_id: i64,
) -> Result<Vec<(DecisionRow, Option<String>)>> {
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT attempt_id, body FROM plan_verdict WHERE task_id = ?1 AND plan_id = ?2
             ORDER BY id DESC LIMIT 1",
            params![task_id, plan_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((attempt_id, body)) = found else {
        return Ok(Vec::new());
    };
    let rows: Vec<DecisionRow> = ReviewReport::from_stored(&body)?
        .decisions
        .into_iter()
        .filter(|d| d.status == DecisionStatus::Superseded)
        .collect();
    let snap = snapshot_for_attempt(conn, attempt_id)?;
    Ok(rows
        .into_iter()
        .map(|d| {
            let old = snap
                .as_ref()
                .and_then(|s| s.entries.iter().find(|e| e.key == d.id))
                .map(|e| e.quote.clone());
            (d, old)
        })
        .collect())
}

/// For each superseded key of a code review's report, the old entry's quote from the snapshot
/// of the attempt `attempt_id`; a key the snapshot lacks has no entry.
pub fn old_quotes(
    conn: &Connection,
    attempt_id: i64,
    rows: &[DecisionRow],
) -> Result<std::collections::BTreeMap<String, String>> {
    let Some(snap) = snapshot_for_attempt(conn, attempt_id)? else {
        return Ok(Default::default());
    };
    Ok(rows
        .iter()
        .filter(|d| d.status == DecisionStatus::Superseded)
        .filter_map(|d| {
            let e = snap.entries.iter().find(|e| e.key == d.id)?;
            Some((d.id.clone(), e.quote.clone()))
        })
        .collect())
}

/// One kept row as a failed review's blocker: what the fix round is told, and the words a
/// progress quote is matched against.
pub(crate) struct KeptItem {
    pub show: String,
    pub compare: String,
}

/// The items of the failure whose first keep is event `event`: one per kept key.
pub(crate) fn kept_items(
    conn: &Connection,
    task_id: i64,
    facts: &PipelineFacts,
    event: i64,
) -> Result<Vec<KeptItem>> {
    let mut out = Vec::new();
    for k in facts.keeps_of(event) {
        let Some(r) = kept_events(conn, task_id)?
            .into_iter()
            .find(|e| e.event_id == k.event_id)
            .and_then(|e| rated(conn, task_id, &e.key, e.rating).transpose())
            .transpose()?
        else {
            continue;
        };
        let (location, summary) = match &r.finding {
            Some(f) => (f.location.as_str(), f.summary.as_str()),
            None => (
                "-",
                "the reviewer's report names no finding for this decision",
            ),
        };
        let mut show = format!(
            "[blocker] brief {location} - the user's decision {} still stands: {summary}",
            k.key
        );
        let mut compare = format!("{}\n{summary}", k.key);
        let mut add = |label: &str, text: Option<&str>| {
            if let Some(t) = text {
                show.push_str(&format!("\n    {label}: {}", json(t)));
                compare.push('\n');
                compare.push_str(t);
            }
        };
        add("the user's words", r.old.as_ref().map(|o| o.quote.as_str()));
        add("the reviewer's replacing quote", r.row.quote.as_deref());
        add(
            "the words the reviewer said it replaces",
            r.row.replaced.as_deref(),
        );
        add("the reviewer's evidence", Some(r.row.evidence.as_str()));
        out.push(KeptItem { show, compare });
    }
    Ok(out)
}

/// The kept-decision failures after the last code review, as text for a re-reviewer's list of
/// what the fix must close.
pub(crate) fn kept_text_since(
    conn: &Connection,
    task_id: i64,
    facts: &PipelineFacts,
    after_event: i64,
) -> Result<String> {
    let mut out = String::new();
    for e in facts
        .kept_failures()
        .into_iter()
        .filter(|e| *e > after_event)
    {
        for item in kept_items(conn, task_id, facts, e)? {
            out.push_str(&format!("{}\n", item.show));
        }
    }
    if out.is_empty() {
        return Ok(out);
    }
    Ok(format!(
        "The Director kept these decisions the last review rated superseded; the fix must honor \
         each:\n{out}\n"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::DecisionStatus;

    fn row() -> DecisionRow {
        DecisionRow {
            id: "u-000000000001".to_owned(),
            status: DecisionStatus::Superseded,
            evidence: "e".to_owned(),
            location: "plan".to_owned(),
            superseded_by: Some("a-000000000002".to_owned()),
            quote: Some("load once \u{1b}[2Jat startup".to_owned()),
            replaced: Some("never poll".to_owned()),
            rest: None,
        }
    }

    #[test]
    fn a_missing_old_entry_is_said_so() {
        let lines = row_lines(&row(), Old::Missing);
        assert_eq!(
            lines[1],
            "user: (entry u-000000000001 not found in the review's decision snapshot)"
        );
        assert!(lines[2].starts_with("replacing: "), "{lines:?}");
    }

    #[test]
    fn both_quotes_print_escaped_and_labelled() {
        let lines = row_lines(&row(), Old::Found("never \u{202e}poll"));
        assert_eq!(lines[1], "user: \"never \\u{202e}poll\"");
        assert!(lines[2].contains("\\u001b"), "{lines:?}");
        assert!(lines.iter().all(|l| !l.contains('\u{1b}')), "{lines:?}");
    }
}
