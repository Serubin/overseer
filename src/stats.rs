//! `sr stats`: token usage totals by task, role, model and lean launch.

use std::collections::BTreeMap;

use anyhow::{Result, bail};
use rusqlite::params;
use serde::Serialize;

use crate::app::{Ctx, resolve_workspace};
use crate::pipeline::Role;
use crate::usage::{self, Tokens, human};

pub struct StatsArgs<'a> {
    pub workspace: Option<&'a str>,
    pub all: bool,
    pub since: Option<&'a str>,
    pub json: bool,
    pub backfill: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Row {
    pub key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub attempts: usize,
    /// Attempts whose usage is unknown, not collected or not recorded yet.
    pub without_usage: usize,
    #[serde(flatten)]
    pub tokens: Tokens,
    pub weighted: f64,
}

impl Row {
    fn add(&mut self, t: &Tokens) {
        self.tokens.add(t);
        self.weighted = self.tokens.weighted();
    }
}

#[derive(Debug, Serialize)]
pub struct Stats {
    pub workspace: Option<String>,
    pub since: Option<String>,
    pub by_task: Vec<Row>,
    pub by_role: Vec<Row>,
    pub by_model: Vec<Row>,
    /// By `attempt.lean`: `on`, `off`, `skipped`, or `before` for attempts that predate it.
    pub by_lean: Vec<Row>,
    pub total: Row,
}

fn check_date(d: &str) -> Result<()> {
    if d.len() != 10 || usage::parse_ts(&format!("{d}T00:00:00Z")).is_none() {
        bail!("--since takes a date as YYYY-MM-DD (got {d:?})");
    }
    Ok(())
}

pub fn run(ctx: &mut Ctx, args: StatsArgs<'_>) -> Result<()> {
    if let Some(d) = args.since {
        check_date(d)?;
    }
    ctx.ingest();
    let ws = if args.all {
        None
    } else {
        Some(resolve_workspace(&ctx.conn, args.workspace)?)
    };
    if args.backfill {
        let (scanned, known) = usage::backfill(&ctx.conn, ws)?;
        let line = format!("backfill: read {scanned} attempt(s), {known} with usage found");
        if args.json {
            errln!("{line}");
        } else {
            outln!("{line}\n");
        }
    }
    let stats = collect(ctx, ws, args.since)?;
    if args.json {
        outln!("{}", serde_json::to_string_pretty(&stats)?);
        return Ok(());
    }
    print(&stats);
    Ok(())
}

fn collect(ctx: &Ctx, ws: Option<i64>, since: Option<&str>) -> Result<Stats> {
    let conn = &ctx.conn;
    let workspace = match ws {
        Some(id) => Some(conn.query_row(
            "SELECT path FROM workspace WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )?),
        None => None,
    };
    let mut stmt = conn.prepare(
        "SELECT a.id, a.task_id, t.title, a.config_role, a.role,
                coalesce(s.state, 'pending'), coalesce(a.lean, 'before')
         FROM attempt a JOIN task t ON t.id = a.task_id
         LEFT JOIN attempt_usage_scan s ON s.attempt_id = a.id
         WHERE (?1 IS NULL OR t.workspace_id = ?1) AND (?2 IS NULL OR a.started_at >= ?2)
         ORDER BY a.task_id, a.id",
    )?;
    let attempts = stmt
        .query_map(params![ws, since], |r| {
            let config_role: Option<String> = r.get(3)?;
            let role: Option<String> = r.get(4)?;
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                config_role.unwrap_or_else(|| Role::parse(role.as_deref()).as_str().to_owned()),
                r.get::<_, String>(5)? == "known",
                r.get::<_, String>(6)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut by_task: BTreeMap<i64, Row> = BTreeMap::new();
    let mut by_role: BTreeMap<String, Row> = BTreeMap::new();
    let mut by_model: BTreeMap<String, Row> = BTreeMap::new();
    let mut by_lean: BTreeMap<String, Row> = BTreeMap::new();
    let mut total = Row {
        key: "total".into(),
        ..Row::default()
    };
    let mut models = conn.prepare(
        "SELECT model, input_tokens, cache_write_tokens, cache_read_tokens, output_tokens
         FROM attempt_usage WHERE attempt_id = ?1",
    )?;
    for (aid, task, title, role, known, lean) in attempts {
        let rows: Vec<(String, Tokens)> = models
            .query_map(params![aid], |r| {
                Ok((
                    r.get(0)?,
                    Tokens {
                        input_tokens: r.get(1)?,
                        cache_write_tokens: r.get(2)?,
                        cache_read_tokens: r.get(3)?,
                        output_tokens: r.get(4)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let t_row = by_task.entry(task).or_insert_with(|| Row {
            key: format!("T-{task}"),
            title: Some(title),
            ..Row::default()
        });
        let r_row = by_role.entry(role.clone()).or_insert_with(|| Row {
            key: role,
            ..Row::default()
        });
        let l_row = by_lean.entry(lean.clone()).or_insert_with(|| Row {
            key: lean,
            ..Row::default()
        });
        for row in [&mut *t_row, &mut *r_row, &mut *l_row, &mut total] {
            row.attempts += 1;
            row.without_usage += usize::from(!known);
        }
        for (model, t) in &rows {
            t_row.add(t);
            r_row.add(t);
            l_row.add(t);
            total.add(t);
            let m = by_model.entry(model.clone()).or_insert_with(|| Row {
                key: model.clone(),
                ..Row::default()
            });
            m.attempts += 1;
            m.add(t);
        }
    }
    let mut by_role: Vec<Row> = by_role.into_values().collect();
    let order = [
        "planner",
        "builder",
        "reviewer",
        "re-review",
        "validator",
        "adjudicator",
    ];
    by_role.sort_by_key(|r| {
        order
            .iter()
            .position(|o| *o == r.key)
            .unwrap_or(order.len())
    });
    let mut by_model: Vec<Row> = by_model.into_values().collect();
    by_model.sort_by(|a, b| b.weighted.total_cmp(&a.weighted));
    Ok(Stats {
        workspace,
        since: since.map(str::to_owned),
        by_task: by_task.into_values().collect(),
        by_role,
        by_model,
        by_lean: by_lean.into_values().collect(),
        total,
    })
}

fn print(s: &Stats) {
    match &s.workspace {
        Some(w) => outln!("workspace {w}"),
        None => outln!("all workspaces"),
    }
    if let Some(d) = &s.since {
        outln!("since     {d}");
    }
    outln!(
        "weighted = input + 1.25 cache write + 0.1 cache read + 5 output; relative to the input price, not dollars"
    );
    table("TASK", &s.by_task);
    table("ROLE", &s.by_role);
    table("MODEL", &s.by_model);
    table("LEAN", &s.by_lean);
    outln!();
    line(&s.total);
    if s.total.without_usage > 0 {
        outln!(
            "\n* {} attempt(s) have no usage (unknown, not collected or not recorded yet); \
             `sr stats --backfill` reads what it can find",
            s.total.without_usage
        );
    }
}

fn table(head: &str, rows: &[Row]) {
    outln!(
        "\n{:<18} {:>5} {:>9} {:>9} {:>9} {:>9} {:>9}  {}",
        head,
        "N",
        "INPUT",
        "C.WRITE",
        "C.READ",
        "OUTPUT",
        "WEIGHTED",
        if head == "TASK" { "TITLE" } else { "" }
    );
    for r in rows {
        line(r);
    }
}

fn line(r: &Row) {
    let n = if r.without_usage > 0 {
        format!("{}*", r.attempts)
    } else {
        r.attempts.to_string()
    };
    outln!(
        "{:<18} {:>5} {:>9} {:>9} {:>9} {:>9} {:>9}  {}",
        crate::design::escape_inline(&r.key),
        n,
        human(r.tokens.input_tokens as f64),
        human(r.tokens.cache_write_tokens as f64),
        human(r.tokens.cache_read_tokens as f64),
        human(r.tokens.output_tokens as f64),
        human(r.weighted),
        crate::design::escape(r.title.as_deref().unwrap_or(""))
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_takes_a_plain_date() {
        assert!(check_date("2026-11-23").is_ok());
        for bad in [
            "2026-11",
            "23-11-2026",
            "2026-13-01",
            "2026-11-23T00:00:00Z",
        ] {
            assert!(check_date(bad).is_err(), "{bad}");
        }
    }
}
