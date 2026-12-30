//! Prompt tests (D-65): one planner change tried on half of new build and debug tasks, split at
//! random in pairs per repo. The Director proposes, the user approves, a worker never sees any
//! of it.

use std::collections::HashMap;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::app::Ctx;
use crate::config::{self, Config, ConfigRole, EFFORTS, Overrides, Setting};
use crate::pipeline::ReviewReport;

/// Hex characters of the proposal digest that `approve` must give at least.
const DIGEST_MIN: usize = 12;
/// Longest text of an `--if-*` answer.
const MAX_TEXT_CHARS: usize = 300;
/// First reviews after the marks went live that the first test compares with the ones before.
pub const SHIFT_REVIEWS: usize = 30;

/// A planner change a test can try.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Change {
    /// The plan proves its key claims about the code.
    ProveClaims,
    /// Each planned test says how it fails.
    TestsCanFail,
    /// The planner runs at effort high.
    EffortHigh,
}

impl Change {
    pub fn as_str(self) -> &'static str {
        match self {
            Change::ProveClaims => "prove-claims",
            Change::TestsCanFail => "tests-can-fail",
            Change::EffortHigh => "effort-high",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        [
            Change::ProveClaims,
            Change::TestsCanFail,
            Change::EffortHigh,
        ]
        .into_iter()
        .find(|c| c.as_str() == s)
        .with_context(|| format!("internal: unknown change {s:?}"))
    }

    fn describe(self) -> &'static str {
        match self {
            Change::ProveClaims => "The planner proves its key claims about the code.",
            Change::TestsCanFail => "The planner says how each planned test fails.",
            Change::EffortHigh => "The planner runs at effort high.",
        }
    }

    /// Whether the change adds words to the planner prompt; effort high does not.
    pub fn has_wording(self) -> bool {
        self != Change::EffortHigh
    }
}

/// What a test measures in the first plan review.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Measure {
    /// Every failing finding.
    AllFindings,
    /// Failing findings marked as a false claim or a test that proves nothing.
    MarkedFindings,
}

impl Measure {
    fn as_str(self) -> &'static str {
        match self {
            Measure::AllFindings => "all-findings",
            Measure::MarkedFindings => "marked-findings",
        }
    }

    fn parse(s: &str) -> Result<Self> {
        [Measure::AllFindings, Measure::MarkedFindings]
            .into_iter()
            .find(|m| m.as_str() == s)
            .with_context(|| format!("internal: unknown measure {s:?}"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arm {
    Today,
    Changed,
}

impl Arm {
    fn as_str(self) -> &'static str {
        match self {
            Arm::Today => "today",
            Arm::Changed => "changed",
        }
    }

    fn other(self) -> Self {
        match self {
            Arm::Today => Arm::Changed,
            Arm::Changed => Arm::Today,
        }
    }
}

/// The pair and group of the task that comes after `n` tasks of one repo in one test. An even
/// `n` opens pair `n / 2` and `coin` picks its group; an odd `n` closes pair `(n - 1) / 2` with
/// the group `earlier` did not get.
pub fn assign(n: i64, earlier: Option<Arm>, coin: bool) -> Result<(i64, Arm)> {
    if n % 2 == 0 {
        return Ok((n / 2, if coin { Arm::Changed } else { Arm::Today }));
    }
    let earlier = earlier.context("internal: an open pair has no first task")?;
    Ok(((n - 1) / 2, earlier.other()))
}

// ---- who may ask ---------------------------------------------------------------------------

/// Every `sr test` command starts here, before it reads or writes anything.
fn refuse_worker(conn: &Connection) -> Result<()> {
    if let Some(why) = crate::flow::worker_context(conn)? {
        bail!("refusing `sr test`: {why}. Only the Director runs prompt tests");
    }
    Ok(())
}

fn parse_id(s: &str) -> Result<i64> {
    let rest = s
        .strip_prefix("PT-")
        .or_else(|| s.strip_prefix("pt-"))
        .filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()));
    rest.and_then(|r| r.parse().ok())
        .with_context(|| format!("not a prompt test id (want PT-n): {s}"))
}

// ---- rows ----------------------------------------------------------------------------------

struct Test {
    id: i64,
    change: Change,
    measure: Measure,
    size: i64,
    if_better: String,
    if_no_difference: String,
    if_worse: String,
    digest: String,
    approved_at: Option<String>,
    started_at: Option<String>,
    stopped_at: Option<String>,
    stop_reason: Option<String>,
}

impl Test {
    fn state(&self) -> &'static str {
        if self.stopped_at.is_some() {
            "stopped"
        } else if self.started_at.is_some() {
            "open"
        } else if self.approved_at.is_some() {
            "approved"
        } else {
            "proposed"
        }
    }
}

const TEST_COLS: &str = "id, change, measure, size, if_better, if_no_difference, if_worse, digest,
                         approved_at, started_at, stopped_at, stop_reason";

fn test_of_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Test, String, String)> {
    let change: String = r.get(1)?;
    let measure: String = r.get(2)?;
    Ok((
        Test {
            id: r.get(0)?,
            change: Change::ProveClaims,
            measure: Measure::AllFindings,
            size: r.get(3)?,
            if_better: r.get(4)?,
            if_no_difference: r.get(5)?,
            if_worse: r.get(6)?,
            digest: r.get(7)?,
            approved_at: r.get(8)?,
            started_at: r.get(9)?,
            stopped_at: r.get(10)?,
            stop_reason: r.get(11)?,
        },
        change,
        measure,
    ))
}

fn finish(row: (Test, String, String)) -> Result<Test> {
    let (mut t, change, measure) = row;
    t.change = Change::parse(&change)?;
    t.measure = Measure::parse(&measure)?;
    Ok(t)
}

fn load(conn: &Connection, id: i64) -> Result<Test> {
    let row = conn
        .query_row(
            &format!("SELECT {TEST_COLS} FROM prompt_test WHERE id = ?1"),
            params![id],
            test_of_row,
        )
        .optional()?
        .with_context(|| format!("no prompt test PT-{id}"))?;
    finish(row)
}

fn open_test(conn: &Connection) -> Result<Option<Test>> {
    conn.query_row(
        &format!(
            "SELECT {TEST_COLS} FROM prompt_test
             WHERE started_at IS NOT NULL AND stopped_at IS NULL"
        ),
        [],
        test_of_row,
    )
    .optional()?
    .map(finish)
    .transpose()
}

fn project_names(conn: &Connection, id: i64) -> Result<Vec<String>> {
    Ok(conn
        .prepare(
            "SELECT p.name FROM prompt_test_project k JOIN project p ON p.id = k.project_id
             WHERE k.test_id = ?1 ORDER BY p.id",
        )?
        .query_map(params![id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn projects_line(conn: &Connection, id: i64) -> Result<String> {
    let names = project_names(conn, id)?;
    Ok(if names.is_empty() {
        "all repos".to_owned()
    } else {
        names.join(", ")
    })
}

fn short(digest: &str) -> &str {
    &digest[..DIGEST_MIN.min(digest.len())]
}

// ---- propose, approve, start, stop, status ------------------------------------------------

pub struct ProposeArgs<'a> {
    pub change: Change,
    pub measure: Measure,
    pub size: i64,
    pub projects: &'a [String],
    pub if_better: &'a str,
    pub if_no_difference: &'a str,
    pub if_worse: &'a str,
}

fn answer(raw: &str, flag: &str) -> Result<String> {
    let t = raw.trim();
    if t.is_empty() {
        bail!("{flag} is empty. Say what this result leads to");
    }
    if t.chars().count() > MAX_TEXT_CHARS {
        bail!("{flag} is longer than {MAX_TEXT_CHARS} characters");
    }
    if t.chars().any(char::is_control) {
        bail!("{flag} has a control character");
    }
    Ok(t.to_owned())
}

pub fn propose(ctx: &mut Ctx, a: ProposeArgs<'_>) -> Result<()> {
    refuse_worker(&ctx.conn)?;
    if !(1..=500).contains(&a.size) {
        bail!(
            "--size is {}. It must be from 1 to 500 tasks per group",
            a.size
        );
    }
    let better = answer(a.if_better, "--if-better")?;
    let none = answer(a.if_no_difference, "--if-no-difference")?;
    let worse = answer(a.if_worse, "--if-worse")?;
    let mut ids = Vec::new();
    for name in a.projects {
        let p = crate::project::by_name(&ctx.conn, name)?
            .with_context(|| format!("no project named {name:?}"))?;
        if !ids.contains(&p.id) {
            ids.push(p.id);
        }
    }
    ids.sort_unstable();
    let digest = digest_of(a.change, a.measure, a.size, &ids, [&better, &none, &worse]);
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO prompt_test(change, measure, size, if_better, if_no_difference, if_worse, digest)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            a.change.as_str(),
            a.measure.as_str(),
            a.size,
            better,
            none,
            worse,
            digest
        ],
    )?;
    let id = tx.last_insert_rowid();
    for p in &ids {
        tx.execute(
            "INSERT INTO prompt_test_project(test_id, project_id) VALUES (?1, ?2)",
            params![id, p],
        )?;
    }
    let shown = projects_line(&tx, id)?;
    tx.commit()?;
    outln!("PT-{id} proposed");
    print_proposal(
        &Test {
            id,
            change: a.change,
            measure: a.measure,
            size: a.size,
            if_better: better,
            if_no_difference: none,
            if_worse: worse,
            digest: digest.clone(),
            approved_at: None,
            started_at: None,
            stopped_at: None,
            stop_reason: None,
        },
        &shown,
    );
    outln!("The user must approve this start. After they do, run:");
    outln!("  sr test approve PT-{id} --digest {}", short(&digest));
    Ok(())
}

/// The digest the user approves: what a test is, its projects (sorted ids) and its three answers.
fn digest_of(
    change: Change,
    measure: Measure,
    size: i64,
    project_ids: &[i64],
    texts: [&str; 3],
) -> String {
    let canonical = serde_json::json!([
        change.as_str(),
        measure.as_str(),
        size,
        project_ids,
        texts[0],
        texts[1],
        texts[2]
    ])
    .to_string();
    crate::sha256::hex(canonical.as_bytes())
}

/// The digest of the test as stored now, to compare with the one fixed at proposal.
fn stored_digest(conn: &Connection, t: &Test) -> Result<String> {
    let ids = conn
        .prepare(
            "SELECT project_id FROM prompt_test_project WHERE test_id = ?1 ORDER BY project_id",
        )?
        .query_map(params![t.id], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(digest_of(
        t.change,
        t.measure,
        t.size,
        &ids,
        [&t.if_better, &t.if_no_difference, &t.if_worse],
    ))
}

fn check_digest(conn: &Connection, t: &Test) -> Result<()> {
    if stored_digest(conn, t)? != t.digest {
        bail!(
            "PT-{} no longer matches what was proposed. Propose a new test.",
            t.id
        );
    }
    Ok(())
}

fn print_proposal(t: &Test, projects: &str) {
    use crate::design::escape_inline as e;
    outln!("change    {}", t.change.as_str());
    outln!("          {}", t.change.describe());
    outln!("measure   {}", t.measure.as_str());
    outln!("size      {} tasks per group", t.size);
    outln!("projects  {}", e(projects));
    outln!("if better         {}", e(&t.if_better));
    outln!("if no difference  {}", e(&t.if_no_difference));
    outln!("if worse          {}", e(&t.if_worse));
    outln!("digest    {}", short(&t.digest));
}

pub fn approve(ctx: &mut Ctx, id: &str, digest: &str) -> Result<()> {
    refuse_worker(&ctx.conn)?;
    let id = parse_id(id)?;
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let t = load(&tx, id)?;
    if t.approved_at.is_some() {
        bail!("PT-{id} is already approved");
    }
    let given = digest.to_ascii_lowercase();
    if given.len() < DIGEST_MIN
        || !given.bytes().all(|b| b.is_ascii_hexdigit())
        || !t.digest.starts_with(&given)
    {
        bail!(
            "that is not the digest of PT-{id}. Give at least {DIGEST_MIN} hex characters of the \
             digest `sr test propose` printed ({})",
            short(&t.digest)
        );
    }
    check_digest(&tx, &t)?;
    let session = std::env::var("CLAUDE_CODE_SESSION_ID")
        .ok()
        .filter(|s| !s.is_empty());
    tx.execute(
        "UPDATE prompt_test SET approved_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                approved_session = ?2 WHERE id = ?1",
        params![id, session],
    )?;
    tx.commit()?;
    outln!("PT-{id} approved by the user");
    outln!("To begin, run: sr test start PT-{id}");
    Ok(())
}

pub fn start(ctx: &mut Ctx, id: &str) -> Result<()> {
    refuse_worker(&ctx.conn)?;
    let id = parse_id(id)?;
    let cfg = config::load()?;
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let t = load(&tx, id)?;
    if t.stopped_at.is_some() {
        bail!("PT-{id} is stopped. Propose a new test");
    }
    if t.started_at.is_some() {
        bail!("PT-{id} is already open");
    }
    if t.approved_at.is_none() {
        bail!(
            "PT-{id} has no approval from the user. Show them `sr test status PT-{id}`, then run \
             `sr test approve PT-{id} --digest {}`",
            short(&t.digest)
        );
    }
    check_digest(&tx, &t)?;
    if let Some(o) = open_test(&tx)? {
        bail!(
            "PT-{0} is open. One prompt test runs at a time. Stop it with `sr test stop PT-{0} \
             --reason <why>` first",
            o.id
        );
    }
    if t.change == Change::EffortHigh {
        check_effort_test(&cfg, id)?;
    }
    let ever: i64 = tx.query_row(
        "SELECT count(*) FROM prompt_test WHERE started_at IS NOT NULL",
        [],
        |r| r.get(0),
    )?;
    if ever == 0 {
        check_shift(&tx, id)?;
    }
    tx.execute(
        "UPDATE prompt_test SET started_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now') WHERE id = ?1",
        params![id],
    )?;
    tx.commit()?;
    outln!("PT-{id} is open");
    outln!("New build and debug tasks now split at random into two groups.");
    outln!("It ends by itself at {} first reviews per group.", t.size);
    Ok(())
}

fn effort_level(e: &str) -> Option<usize> {
    EFFORTS.iter().position(|x| *x == e)
}

fn check_effort_test(cfg: &Config, id: i64) -> Result<()> {
    let planner = cfg.role(ConfigRole::Planner);
    if effort_level(&planner.effort) >= effort_level("high") {
        bail!(
            "PT-{id} raises planner effort to high. It is already {}. Pick another change",
            planner.effort
        );
    }
    if planner.same_as(&cfg.role(ConfigRole::Builder)) {
        bail!(
            "PT-{id} raises planner effort. The planner and builder settings match, so the \
             author also builds, and the build would change too. Give the planner its own \
             setting first"
        );
    }
    Ok(())
}

/// Failing findings (blocker and should_fix) in each first review, with whether it had marks.
fn first_review_counts(conn: &Connection) -> Result<Vec<(i64, bool, usize)>> {
    let mut stmt = conn.prepare(
        "SELECT v.id, v.marked, v.body FROM plan_verdict v JOIN plan p ON p.id = v.plan_id
         WHERE p.revision = 1 AND p.amends IS NULL
           AND v.id = (SELECT min(x.id) FROM plan_verdict x WHERE x.plan_id = p.id)
         ORDER BY v.id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.into_iter()
        .map(|(id, marked, body)| {
            let report = ReviewReport::from_stored(&body)
                .with_context(|| format!("plan review {id} does not parse"))?;
            let n = report
                .findings
                .iter()
                .filter(|f| f.severity.is_blocking())
                .count();
            Ok((id, marked, n))
        })
        .collect()
}

/// The shift check of the first test: failing findings per first review after the marks went
/// live against before. Refuses above a gap of 1 per review.
fn check_shift(conn: &Connection, id: i64) -> Result<()> {
    let rows = first_review_counts(conn)?;
    let before: Vec<usize> = rows.iter().filter(|r| !r.1).map(|r| r.2).collect();
    let after: Vec<usize> = rows
        .iter()
        .filter(|r| r.1)
        .take(SHIFT_REVIEWS)
        .map(|r| r.2)
        .collect();
    if let Err(why) = shift(&before, &after) {
        bail!("PT-{id} cannot start. {why}");
    }
    Ok(())
}

fn average(v: &[usize]) -> f64 {
    v.iter().sum::<usize>() as f64 / v.len() as f64
}

/// `Ok` when the averages of `before` and `after` differ by 1 or less; else why not.
pub fn shift(before: &[usize], after: &[usize]) -> std::result::Result<(), String> {
    if after.len() < SHIFT_REVIEWS {
        return Err(format!(
            "Only {} of {SHIFT_REVIEWS} first reviews have marks so far.",
            after.len()
        ));
    }
    if before.is_empty() {
        return Err("There are no first reviews from before the marks to compare with.".into());
    }
    let (sb, sa) = (before.iter().sum::<usize>(), after.iter().sum::<usize>());
    let (nb, na) = (before.len(), after.len());
    // |sa / na - sb / nb| > 1, in whole numbers so a gap of exactly 1 passes.
    let gap = (sa * nb).abs_diff(sb * na);
    if gap > na * nb {
        return Err(format!(
            "Plan reviews moved since the marks went live.\n\
             Before the marks: {:.1} failing findings per first review ({nb} reviews).\n\
             After the marks: {:.1} failing findings per first review ({na} reviews).\n\
             The limit for the gap is 1.0.",
            average(before),
            average(after)
        ));
    }
    Ok(())
}

pub fn stop(ctx: &mut Ctx, id: &str, reason: &str) -> Result<()> {
    refuse_worker(&ctx.conn)?;
    let id = parse_id(id)?;
    let reason = answer(reason, "--reason")?;
    let tx = ctx
        .conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let t = load(&tx, id)?;
    if t.stopped_at.is_some() {
        bail!("PT-{id} is already stopped");
    }
    if t.started_at.is_none() {
        bail!("PT-{id} has not started, so there is nothing to stop");
    }
    close(&tx, id, &reason)?;
    tx.commit()?;
    outln!("PT-{id} stopped");
    outln!("New tasks get today's prompt.");
    outln!("Tasks already in the changed group keep their wording.");
    Ok(())
}

fn close(conn: &Connection, id: i64, reason: &str) -> Result<()> {
    conn.execute(
        "UPDATE prompt_test SET stopped_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
                stop_reason = ?2 WHERE id = ?1",
        params![id, reason],
    )?;
    Ok(())
}

pub fn status(ctx: &mut Ctx, id: Option<&str>) -> Result<()> {
    refuse_worker(&ctx.conn)?;
    let mut t = match id {
        Some(id) => load(&ctx.conn, parse_id(id)?)?,
        None => {
            let newest: Option<i64> = ctx
                .conn
                .query_row(
                    "SELECT id FROM prompt_test ORDER BY (started_at IS NOT NULL AND stopped_at IS NULL) DESC, id DESC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(newest) = newest else {
                outln!("No prompt tests.");
                return Ok(());
            };
            load(&ctx.conn, newest)?
        }
    };
    if t.state() == "open" {
        t = close_at_size(&mut ctx.conn, t)?;
    }
    outln!("PT-{} {}", t.id, t.state());
    print_proposal(&t, &projects_line(&ctx.conn, t.id)?);
    if let Some(at) = &t.approved_at {
        outln!("approved  {at}");
    }
    if let Some(at) = &t.started_at {
        outln!("started   {at}");
    }
    if let (Some(at), Some(why)) = (&t.stopped_at, &t.stop_reason) {
        outln!("stopped   {at}");
        outln!("reason    {}", crate::design::escape_inline(why));
    }
    if t.started_at.is_none() {
        return Ok(());
    }
    let rows = read_rows(&ctx.conn, &t)?;
    let of = |arm: Arm| of_arm(&rows, arm).count();
    outln!(
        "tasks     today {}, changed {}",
        of(Arm::Today),
        of(Arm::Changed)
    );
    outln!(
        "First reviews: today group {} of {}, changed group {} of {}.",
        reviews_of(&rows, Arm::Today),
        t.size,
        reviews_of(&rows, Arm::Changed),
        t.size
    );
    let skipped: i64 = ctx.conn.query_row(
        "SELECT count(*) FROM prompt_test_skip WHERE test_id = ?1 AND at <= ?2",
        params![t.id, t.stopped_at.as_deref().unwrap_or("9")],
        |r| r.get(0),
    )?;
    if t.stopped_at.is_some() {
        print_report(&t, &rows);
    } else {
        print_counts(&rows);
    }
    outln!("Skipped runs: {skipped}.");
    for w in harm_warnings(&t, &rows) {
        outln!("{w}");
    }
    Ok(())
}

/// Closes an open test whose groups both have `size` first reviews, as `assign_new_task` does,
/// so the report does not wait for the next new task.
fn close_at_size(conn: &mut Connection, t: Test) -> Result<Test> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let now = load(&tx, t.id)?;
    if now.stopped_at.is_none() {
        let (today, changed) = first_reviews_per_arm(&tx, now.id)?;
        if today >= now.size && changed >= now.size {
            close(&tx, now.id, "size reached")?;
        }
    }
    let now = load(&tx, t.id)?;
    tx.commit()?;
    Ok(now)
}

// ---- assigning a group ---------------------------------------------------------------------

/// Puts a new task in a group of the open test, inside the transaction that adds the task. A
/// task outside the test (other kind, other project) gets none.
pub(crate) fn assign_new_task(conn: &Connection, task_id: i64, ws: i64, kind: &str) -> Result<()> {
    if !matches!(kind, "build" | "debug") {
        return Ok(());
    }
    let Some(test) = open_test(conn)? else {
        return Ok(());
    };
    let (repo_id, project_id): (i64, Option<i64>) = conn.query_row(
        "SELECT repo_id, project_id FROM workspace WHERE id = ?1",
        params![ws],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let covered = project_names(conn, test.id)?.is_empty()
        || conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM prompt_test_project WHERE test_id = ?1 AND project_id = ?2)",
            params![test.id, project_id],
            |r| r.get::<_, bool>(0),
        )?;
    if !covered {
        return Ok(());
    }
    let (today, changed) = first_reviews_per_arm(conn, test.id)?;
    if today >= test.size && changed >= test.size {
        close(conn, test.id, "size reached")?;
        return Ok(());
    }
    let n: i64 = conn.query_row(
        "SELECT count(*) FROM prompt_test_task WHERE test_id = ?1 AND repo_id = ?2",
        params![test.id, repo_id],
        |r| r.get(0),
    )?;
    let earlier: Option<Arm> = if n % 2 == 1 {
        let arm: String = conn.query_row(
            "SELECT arm FROM prompt_test_task WHERE test_id = ?1 AND repo_id = ?2 AND pair_no = ?3",
            params![test.id, repo_id, (n - 1) / 2],
            |r| r.get(0),
        )?;
        Some(if arm == "changed" {
            Arm::Changed
        } else {
            Arm::Today
        })
    } else {
        None
    };
    let mut byte = [0u8; 1];
    getrandom::fill(&mut byte).map_err(|e| anyhow::anyhow!("getrandom: {e}"))?;
    let (pair_no, arm) = assign(n, earlier, byte[0] & 1 == 1)?;
    conn.execute(
        "INSERT INTO prompt_test_task(task_id, test_id, repo_id, pair_no, arm)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![task_id, test.id, repo_id, pair_no, arm.as_str()],
    )?;
    Ok(())
}

/// Tasks of the test, per group, with a counted first plan review.
fn first_reviews_per_arm(conn: &Connection, test_id: i64) -> Result<(i64, i64)> {
    let (mut today, mut changed) = (0, 0);
    for (_, arm, _) in counted_first_reviews(conn, test_id, "9")? {
        match arm {
            Arm::Today => today += 1,
            Arm::Changed => changed += 1,
        }
    }
    Ok((today, changed))
}

/// The first review of each task's first plan that counts, as (task, group, verdict id): stored
/// at or before `cut`, and not after the task's first cancel. Closing and the report both use it.
fn counted_first_reviews(
    conn: &Connection,
    test_id: i64,
    cut: &str,
) -> Result<Vec<(i64, Arm, i64)>> {
    let mut stmt = conn.prepare(
        "SELECT k.task_id, k.arm, v.id
         FROM prompt_test_task k
         JOIN plan p ON p.task_id = k.task_id AND p.revision = 1 AND p.amends IS NULL
         JOIN plan_verdict v ON v.id = (SELECT min(x.id) FROM plan_verdict x WHERE x.plan_id = p.id)
         WHERE k.test_id = ?1 AND v.submitted_at <= ?2
           AND NOT EXISTS (SELECT 1 FROM task_event e
                           WHERE e.task_id = k.task_id AND e.kind = 'canceled'
                             AND e.created_at <= ?2 AND e.created_at < v.submitted_at)",
    )?;
    let rows = stmt
        .query_map(params![test_id, cut], |r| {
            let arm: String = r.get(1)?;
            Ok((
                r.get::<_, i64>(0)?,
                if arm == "changed" {
                    Arm::Changed
                } else {
                    Arm::Today
                },
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

// ---- the result ----------------------------------------------------------------------------

/// Chance at or under which a result counts, and the slack that keeps an exact 1/20 in.
const ALPHA: f64 = 0.05;
const HARM_ALPHA: f64 = 0.01;
const EPS: f64 = 1e-9;
/// Changed-group first reviews between two looks at the harm rule on findings.
const HARM_STEP: usize = 10;
/// Extra changed-group dropouts and failed planner runs that raise a harm warning.
const HARM_DROPOUTS: i64 = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Chances {
    /// Chance of a changed-group total this low or lower with no real change.
    pub better: f64,
    /// Chance of a changed-group total this high or higher with no real change.
    pub worse: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Better,
    Worse,
    NoClearDifference,
}

impl Verdict {
    fn text(self) -> &'static str {
        match self {
            Verdict::Better => "better",
            Verdict::Worse => "worse",
            Verdict::NoClearDifference => "no clear difference",
        }
    }
}

/// Chance of each tail of the changed-group total when group labels are shuffled only inside
/// each repo. `values` is (group, repo, measure) per task. Exact: the repos' distributions are
/// worked out by a dynamic program and convolved, so there is no sampling and no seed.
pub fn permutation(values: &[(Arm, i64, u64)]) -> Chances {
    let mut repos: Vec<i64> = values.iter().map(|v| v.1).collect();
    repos.sort_unstable();
    repos.dedup();
    let mut total = vec![1.0_f64];
    let mut observed = 0usize;
    for repo in repos {
        let xs: Vec<usize> = values
            .iter()
            .filter(|v| v.1 == repo)
            .map(|v| v.2 as usize)
            .collect();
        let k = values
            .iter()
            .filter(|v| v.1 == repo && v.0 == Arm::Changed)
            .count();
        observed += values
            .iter()
            .filter(|v| v.1 == repo && v.0 == Arm::Changed)
            .map(|v| v.2 as usize)
            .sum::<usize>();
        total = convolve(&total, &subset_sums(&xs, k));
    }
    let sum = |keep: &dyn Fn(usize) -> bool| -> f64 {
        total
            .iter()
            .enumerate()
            .filter(|(t, _)| keep(*t))
            .map(|(_, p)| p)
            .sum::<f64>()
            .min(1.0)
    };
    Chances {
        better: sum(&|t| t <= observed),
        worse: sum(&|t| t >= observed),
    }
}

/// `out[s]` is the chance that `k` of `xs`, picked at random, add up to `s`:
/// `p[i][k][s] = (k/i) p[i-1][k-1][s-x_i] + ((i-k)/i) p[i-1][k][s]`.
fn subset_sums(xs: &[usize], k: usize) -> Vec<f64> {
    let max: usize = xs.iter().sum();
    let mut p = vec![vec![0.0_f64; max + 1]; k + 1];
    p[0][0] = 1.0;
    for (i, &x) in xs.iter().enumerate() {
        let i = i + 1;
        let mut next = vec![vec![0.0_f64; max + 1]; k + 1];
        for j in 0..=k.min(i) {
            for s in 0..=max {
                let keep = if j < i {
                    p[j][s] * (i - j) as f64 / i as f64
                } else {
                    0.0
                };
                let take = if j > 0 && s >= x {
                    p[j - 1][s - x] * j as f64 / i as f64
                } else {
                    0.0
                };
                next[j][s] = keep + take;
            }
        }
        p = next;
    }
    p.swap_remove(k)
}

fn convolve(a: &[f64], b: &[f64]) -> Vec<f64> {
    let mut out = vec![0.0; a.len() + b.len() - 1];
    for (i, x) in a.iter().enumerate() {
        for (j, y) in b.iter().enumerate() {
            out[i + j] += x * y;
        }
    }
    out
}

pub fn verdict(c: &Chances) -> Verdict {
    if c.better <= ALPHA + EPS {
        Verdict::Better
    } else if c.worse <= ALPHA + EPS {
        Verdict::Worse
    } else {
        Verdict::NoClearDifference
    }
}

/// What the reader finds for one task of a test.
struct TaskRow {
    arm: Arm,
    repo: i64,
    /// First plan review that counts: verdict id, failing findings, marked failing findings.
    review: Option<(i64, u64, u64)>,
    dropout: bool,
    plan_words: Option<u64>,
    /// Output tokens of every planner run; `None` until each of them has usage.
    tokens: Option<u64>,
    /// Output tokens of the planner run that wrote the first plan.
    first_tokens: Option<u64>,
    failed_runs: i64,
}

impl TaskRow {
    fn measure(&self, m: Measure) -> Option<u64> {
        self.review.map(|r| match m {
            Measure::AllFindings => r.1,
            Measure::MarkedFindings => r.2,
        })
    }
}

/// Every task of the test with what counts for it. A stopped test is cut at `stopped_at`: a
/// review, a cancel or a planner run after it is left out. One query per table.
fn read_rows(conn: &Connection, t: &Test) -> Result<Vec<TaskRow>> {
    let cut = t.stopped_at.clone().unwrap_or_else(|| "9".to_owned());
    let mut rows: Vec<(i64, TaskRow)> = Vec::new();
    let mut at: HashMap<i64, usize> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT task_id, arm, repo_id FROM prompt_test_task WHERE test_id = ?1 ORDER BY task_id",
    )?;
    for r in stmt.query_map(params![t.id], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })? {
        let (task, arm, repo) = r?;
        at.insert(task, rows.len());
        rows.push((
            task,
            TaskRow {
                arm: if arm == "changed" {
                    Arm::Changed
                } else {
                    Arm::Today
                },
                repo,
                review: None,
                dropout: false,
                plan_words: None,
                tokens: None,
                first_tokens: None,
                failed_runs: 0,
            },
        ));
    }

    let mut canceled: HashMap<i64, String> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT e.task_id, min(e.created_at) FROM task_event e
         JOIN prompt_test_task k ON k.task_id = e.task_id
         WHERE k.test_id = ?1 AND e.kind = 'canceled' AND e.created_at <= ?2 GROUP BY e.task_id",
    )?;
    for r in stmt.query_map(params![t.id, cut], |r| Ok((r.get(0)?, r.get(1)?)))? {
        let (task, when): (i64, String) = r?;
        canceled.insert(task, when);
    }

    let counted: HashMap<i64, i64> = counted_first_reviews(conn, t.id, &cut)?
        .into_iter()
        .map(|(task, _, vid)| (task, vid))
        .collect();
    let mut first_attempt: HashMap<i64, Option<i64>> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT p.id, p.task_id, p.attempt_id, p.body
         FROM plan p JOIN prompt_test_task k ON k.task_id = p.task_id
         WHERE k.test_id = ?1 AND p.revision = 1 AND p.amends IS NULL",
    )?;
    let plans = stmt
        .query_map(params![t.id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut verdicts: HashMap<i64, String> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT id, body FROM plan_verdict WHERE task_id IN
           (SELECT task_id FROM prompt_test_task WHERE test_id = ?1)",
    )?;
    for r in stmt.query_map(params![t.id], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
    })? {
        let (id, body) = r?;
        verdicts.insert(id, body);
    }
    for (_plan, task, attempt, body) in plans {
        let Some(&i) = at.get(&task) else { continue };
        let row = &mut rows[i].1;
        first_attempt.insert(task, attempt);
        row.plan_words = Some(body.split_whitespace().count() as u64);
        let Some(&vid) = counted.get(&task) else {
            continue;
        };
        let report = ReviewReport::from_stored(&verdicts[&vid])
            .with_context(|| format!("plan review {vid} does not parse"))?;
        let failing = report.findings.iter().filter(|f| f.severity.is_blocking());
        let all = failing.clone().count() as u64;
        let marked = failing
            .filter(|f| f.false_claim == Some(true) || f.test_proves_nothing == Some(true))
            .count() as u64;
        row.review = Some((vid, all, marked));
    }
    for task in canceled.keys() {
        let row = &mut rows[at[task]].1;
        row.dropout = row.review.is_none();
    }

    let mut usage: HashMap<i64, i64> = HashMap::new();
    let mut stmt = conn.prepare(
        "SELECT u.attempt_id, sum(u.output_tokens) FROM attempt_usage u
         JOIN attempt a ON a.id = u.attempt_id JOIN prompt_test_task k ON k.task_id = a.task_id
         WHERE k.test_id = ?1 GROUP BY u.attempt_id",
    )?;
    for r in stmt.query_map(params![t.id], |r| Ok((r.get(0)?, r.get(1)?)))? {
        let (attempt, tokens): (i64, i64) = r?;
        usage.insert(attempt, tokens);
    }
    let mut stmt = conn.prepare(
        "SELECT a.id, a.task_id, a.outcome FROM attempt a
         JOIN prompt_test_task k ON k.task_id = a.task_id
         WHERE k.test_id = ?1 AND a.config_role = 'planner' AND a.started_at <= ?2",
    )?;
    let attempts = stmt
        .query_map(params![t.id, cut], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut sums: HashMap<i64, Option<u64>> = HashMap::new();
    for (attempt, task, outcome) in attempts {
        let row = &mut rows[at[&task]].1;
        if outcome.as_deref() == Some("failed") {
            row.failed_runs += 1;
        }
        let known = usage.get(&attempt).map(|n| *n as u64);
        if first_attempt.get(&task) == Some(&Some(attempt)) {
            row.first_tokens = known;
        }
        let entry = sums.entry(task).or_insert(Some(0));
        *entry = match (*entry, known) {
            (Some(a), Some(b)) => Some(a + b),
            _ => None,
        };
    }
    for (task, sum) in sums {
        rows[at[&task]].1.tokens = sum;
    }
    Ok(rows.into_iter().map(|r| r.1).collect())
}

fn of_arm(rows: &[TaskRow], arm: Arm) -> impl Iterator<Item = &TaskRow> {
    rows.iter().filter(move |r| r.arm == arm)
}

fn reviews_of(rows: &[TaskRow], arm: Arm) -> i64 {
    of_arm(rows, arm).filter(|r| r.review.is_some()).count() as i64
}

fn mean(v: impl Iterator<Item = u64>) -> Option<(f64, usize)> {
    let v: Vec<u64> = v.collect();
    (!v.is_empty()).then(|| (v.iter().sum::<u64>() as f64 / v.len() as f64, v.len()))
}

fn percent(p: f64) -> String {
    format!("{:.2}%", p * 100.0)
}

fn chances_of<'a>(rows: impl Iterator<Item = &'a TaskRow>, m: Measure) -> Chances {
    let values: Vec<(Arm, i64, u64)> = rows
        .filter_map(|r| r.measure(m).map(|v| (r.arm, r.repo, v)))
        .collect();
    permutation(&values)
}

/// One short sentence per harm rule that has fired.
fn harm_warnings(t: &Test, rows: &[TaskRow]) -> Vec<String> {
    let mut out = Vec::new();
    let mut reviews: Vec<&TaskRow> = rows.iter().filter(|r| r.review.is_some()).collect();
    reviews.sort_by_key(|r| r.review.map(|x| x.0));
    let mut changed_seen = 0;
    for (i, r) in reviews.iter().enumerate() {
        changed_seen += usize::from(r.arm == Arm::Changed);
        if r.arm != Arm::Changed || changed_seen % HARM_STEP != 0 {
            continue;
        }
        let worse = chances_of(reviews[..=i].iter().copied(), t.measure).worse;
        if worse <= HARM_ALPHA + EPS {
            let what = match t.measure {
                Measure::AllFindings => "failing findings",
                Measure::MarkedFindings => "marked findings",
            };
            out.push(format!(
                "Harm warning: after {changed_seen} changed reviews, the changed group has more \
                 {what}. With no real change this happens {} of the time.",
                percent(worse)
            ));
            break;
        }
    }
    let lost = |arm: Arm| {
        of_arm(rows, arm)
            .map(|r| i64::from(r.dropout) + r.failed_runs)
            .sum::<i64>()
    };
    let extra = lost(Arm::Changed) - lost(Arm::Today);
    if extra >= HARM_DROPOUTS {
        out.push(format!(
            "Harm warning: the changed group has {extra} more dropouts and failed planner runs \
             than the today group."
        ));
    }
    let tokens = |arm: Arm| -> (u64, u64) {
        of_arm(rows, arm)
            .filter_map(|r| r.tokens)
            .fold((0, 0), |(s, n), t| (s + t, n + 1))
    };
    let ((sc, nc), (st, nt)) = (tokens(Arm::Changed), tokens(Arm::Today));
    if nc > 0 && nt > 0 && sc * nt > 2 * st * nc {
        out.push(
            "Harm warning: the changed group uses more than twice the planner tokens per task of \
             the today group."
                .to_owned(),
        );
    }
    out
}

/// The harm line `sr overview` shows the Director, if the open test has a warning.
pub(crate) fn overview_line(conn: &Connection) -> Result<Option<String>> {
    if crate::flow::worker_context(conn)?.is_some() {
        return Ok(None);
    }
    let Some(t) = open_test(conn)? else {
        return Ok(None);
    };
    let rows = match read_rows(conn, &t) {
        Ok(rows) => rows,
        Err(e) => {
            return Ok(Some(format!(
                "Prompt test PT-{}: the harm check could not run. {e}.",
                t.id
            )));
        }
    };
    if harm_warnings(&t, &rows).is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "Prompt test PT-{0} has a harm warning. Run `sr test status PT-{0}`.",
        t.id
    )))
}

fn print_report(t: &Test, rows: &[TaskRow]) {
    let (rt, rc) = (reviews_of(rows, Arm::Today), reviews_of(rows, Arm::Changed));
    outln!("");
    if rt < t.size || rc < t.size {
        outln!("No verdict. The test stopped before both groups reached the size.");
    }
    let main = chances_of(rows.iter(), t.measure);
    if rt >= t.size && rc >= t.size {
        let v = verdict(&main);
        outln!("Verdict: {}.", v.text());
        let leads = match v {
            Verdict::Better => &t.if_better,
            Verdict::Worse => &t.if_worse,
            Verdict::NoClearDifference => &t.if_no_difference,
        };
        outln!("This leads to: {}", crate::design::escape_inline(leads));
    }
    outln!(
        "Chance of a result this good with no real change: {}.",
        percent(main.better)
    );
    outln!(
        "Chance of a result this bad with no real change: {}.",
        percent(main.worse)
    );
    let line = |name: &str, f: &dyn Fn(&TaskRow) -> Option<u64>| {
        let part = |arm: Arm| match mean(of_arm(rows, arm).filter_map(f)) {
            Some((m, n)) => format!("{m:.1} ({n} tasks)"),
            None => "none yet".to_owned(),
        };
        outln!(
            "{name}: today group {}, changed group {}.",
            part(Arm::Today),
            part(Arm::Changed)
        );
    };
    line("Failing findings per review", &|r| {
        r.measure(Measure::AllFindings)
    });
    line("Marked findings per review", &|r| {
        r.measure(Measure::MarkedFindings)
    });
    line("Plan words per task", &|r| r.review.and(r.plan_words));
    line("Planner tokens per task", &|r| r.tokens);
    line("First plan planner tokens per task", &|r| r.first_tokens);
    outln!("Token counts can still grow after the stop. The verdict cannot move.");
    print_counts(rows);
}

fn print_counts(rows: &[TaskRow]) {
    let both = |f: &dyn Fn(&TaskRow) -> i64| {
        format!(
            "today group {}, changed group {}",
            of_arm(rows, Arm::Today).map(f).sum::<i64>(),
            of_arm(rows, Arm::Changed).map(f).sum::<i64>()
        )
    };
    outln!("Dropouts: {}.", both(&|r| i64::from(r.dropout)));
    outln!("Failed planner runs: {}.", both(&|r| r.failed_runs));
    outln!(
        "Tasks with no review yet: {}.",
        both(&|r| i64::from(r.review.is_none() && !r.dropout))
    );
}

// ---- running a planner ---------------------------------------------------------------------

/// The change a task's planner runs get: `None` for a task outside a test and for the today
/// group. Stays after the test stops.
pub(crate) fn changed_group(conn: &Connection, task_id: i64) -> Result<Option<(i64, Change)>> {
    let row: Option<(i64, String)> = conn
        .query_row(
            "SELECT k.test_id, t.change FROM prompt_test_task k
             JOIN prompt_test t ON t.id = k.test_id WHERE k.task_id = ?1 AND k.arm = 'changed'",
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    row.map(|(id, c)| Ok((id, Change::parse(&c)?))).transpose()
}

pub(crate) fn in_test(conn: &Connection, task_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM prompt_test_task WHERE task_id = ?1)",
        params![task_id],
        |r| r.get(0),
    )?)
}

/// The test a task is in, in either group, open or stopped.
pub(crate) fn test_of(conn: &Connection, task_id: i64) -> Result<Option<i64>> {
    Ok(conn
        .query_row(
            "SELECT test_id FROM prompt_test_task WHERE task_id = ?1",
            params![task_id],
            |r| r.get(0),
        )
        .optional()?)
}

/// A task in a test, in either group, takes no `--model` or `--effort` on its planner runs.
pub(crate) fn refuse_overrides(conn: &Connection, task_id: i64, ov: &Overrides) -> Result<()> {
    if ov.is_empty() || !in_test(conn, task_id)? {
        return Ok(());
    }
    if crate::flow::worker_context(conn)?.is_some() {
        bail!("T-{task_id}'s planner setting is fixed.");
    }
    bail!("T-{task_id} is in a prompt test. Its planner setting is fixed.");
}

/// The setting of a planner run: the configured one, at effort high for a changed-group task in
/// an effort test.
pub(crate) fn planner_setting(
    conn: &Connection,
    task_id: i64,
    cfg: &Config,
    ov: &Overrides,
) -> Result<Setting> {
    refuse_overrides(conn, task_id, ov)?;
    let mut s = ov.apply(cfg.role(ConfigRole::Planner))?;
    if let Some((_, Change::EffortHigh)) = changed_group(conn, task_id)?
        && effort_level(&s.effort) < effort_level("high")
    {
        s.effort = "high".to_owned();
    }
    Ok(s)
}

/// Who writes a plan, and the wording its spec gets.
pub(crate) struct Author {
    pub setting: Setting,
    /// A planner that only plans; else a builder that also builds.
    pub plan_only: bool,
    pub change: Option<Change>,
}

/// Picks the setting and wording of the run that writes a plan: a planner when the planner and
/// builder settings differ, else a builder. The choice is made on the configured planner.
pub(crate) fn author(
    conn: &Connection,
    task_id: i64,
    cfg: &Config,
    ov: &Overrides,
) -> Result<Author> {
    refuse_overrides(conn, task_id, ov)?;
    let group = changed_group(conn, task_id)?;
    let configured = ov.apply(cfg.role(ConfigRole::Planner))?;
    let builder = cfg.role(ConfigRole::Builder);
    if configured.same_as(&builder) {
        let mut change = group.map(|g| g.1);
        if let Some((test_id, Change::EffortHigh)) = group {
            conn.execute(
                "INSERT INTO prompt_test_skip(task_id, test_id, reason) VALUES (?1, ?2, ?3)",
                params![task_id, test_id, "planner and builder settings match"],
            )?;
            if crate::flow::worker_context(conn)?.is_none() {
                outln!(
                    "T-{task_id} ran on today's planner setting. The planner and builder settings match."
                );
            }
            change = None;
        }
        return Ok(Author {
            setting: ov.apply(builder)?,
            plan_only: false,
            change: change.filter(|c| c.has_wording()),
        });
    }
    Ok(Author {
        setting: planner_setting(conn, task_id, cfg, ov)?,
        plan_only: true,
        change: group.map(|g| g.1).filter(|c| c.has_wording()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_test_assign_balances_every_pair() {
        for first in [false, true] {
            for second in [false, true] {
                let (p0, a0) = assign(0, None, first).unwrap();
                let (p1, a1) = assign(1, Some(a0), second).unwrap();
                assert_eq!((p0, p1), (0, 0));
                assert_ne!(a0, a1);
            }
        }
        let (p, _) = assign(6, None, true).unwrap();
        assert_eq!(p, 3);
        let (p, a) = assign(7, Some(Arm::Changed), false).unwrap();
        assert_eq!((p, a), (3, Arm::Today));
        assert!(assign(1, None, true).is_err());
    }

    #[test]
    fn prompt_test_shift_passes_at_one_and_refuses_above() {
        let before = [3usize; 20];
        assert!(shift(&before, &[3; 30]).is_ok());
        // Exactly 1.0 apart: 30 reviews of 4 against 20 of 3.
        assert!(shift(&before, &[4; 30]).is_ok());
        // 1.2 apart.
        let mut after = [4usize; 30];
        for a in after.iter_mut().take(6) {
            *a = 5;
        }
        let why = shift(&before, &after).unwrap_err();
        assert!(why.contains("3.0") && why.contains("4.2"), "{why}");
        // The other way round.
        assert!(shift(&[4; 20], &[3; 30]).is_ok());
        assert!(shift(&[5; 20], &[3; 30]).is_err());
    }

    #[test]
    fn prompt_test_shift_needs_thirty_marked_and_some_earlier() {
        let why = shift(&[3; 5], &[3; 12]).unwrap_err();
        assert!(why.contains("12 of 30"), "{why}");
        assert!(
            shift(&[], &[3; 30])
                .unwrap_err()
                .contains("no first reviews")
        );
    }

    use Arm::{Changed, Today};

    fn chances(rows: &[(Arm, i64, u64)]) -> Chances {
        permutation(rows)
    }

    fn near(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn prompt_test_permutation_hand_worked() {
        // Six ways to pick two of {0, 1, 2, 3}: totals 1, 2, 3, 3, 4, 5. The changed group has 1.
        let c = chances(&[
            (Changed, 1, 0),
            (Changed, 1, 1),
            (Today, 1, 2),
            (Today, 1, 3),
        ]);
        assert!(near(c.better, 1.0 / 6.0), "{c:?}");
        assert!(near(c.worse, 1.0), "{c:?}");
        assert_eq!(verdict(&c), Verdict::NoClearDifference);
    }

    fn three_and_three(changed: u64, today: u64) -> Vec<(Arm, i64, u64)> {
        let mut v = vec![(Changed, 1, changed); 3];
        v.extend(vec![(Today, 1, today); 3]);
        v
    }

    #[test]
    fn prompt_test_permutation_better_at_five_percent() {
        // 20 ways to pick three of six; only one gives a total of 0.
        let c = chances(&three_and_three(0, 5));
        assert!(near(c.better, 1.0 / 20.0), "{c:?}");
        assert_eq!(verdict(&c), Verdict::Better);
    }

    #[test]
    fn prompt_test_permutation_swap_turns_better_into_worse() {
        let c = chances(&three_and_three(5, 0));
        assert!(near(c.worse, 1.0 / 20.0), "{c:?}");
        assert!(near(c.better, 1.0), "{c:?}");
        assert_eq!(verdict(&c), Verdict::Worse);
    }

    #[test]
    fn prompt_test_permutation_one_group_repo_adds_nothing() {
        let base = three_and_three(0, 5);
        let want = chances(&base);
        for (arm, values) in [(Changed, [7, 9]), (Today, [7, 9])] {
            let mut more = base.clone();
            more.extend(values.map(|v| (arm, 2, v)));
            let got = chances(&more);
            assert!(
                near(got.better, want.better) && near(got.worse, want.worse),
                "{got:?}"
            );
        }
    }

    #[test]
    fn prompt_test_permutation_shuffles_within_repo() {
        // Each repo has one changed 0 and one today 1: four arrangements, not the six of a
        // pooled shuffle. Only the observed one gives a total of 0.
        let c = chances(&[
            (Changed, 1, 0),
            (Today, 1, 1),
            (Changed, 2, 0),
            (Today, 2, 1),
        ]);
        assert!(near(c.better, 1.0 / 4.0), "{c:?}");
    }

    #[test]
    fn prompt_test_permutation_ties_and_empty() {
        let all_same = chances(&[
            (Changed, 1, 2),
            (Changed, 1, 2),
            (Today, 1, 2),
            (Today, 1, 2),
        ]);
        assert!(near(all_same.better, 1.0) && near(all_same.worse, 1.0));
        assert_eq!(verdict(&all_same), Verdict::NoClearDifference);
        let no_changed = chances(&[(Today, 1, 4), (Today, 1, 0)]);
        assert!(near(no_changed.better, 1.0) && near(no_changed.worse, 1.0));
        let none = chances(&[]);
        assert!(near(none.better, 1.0) && near(none.worse, 1.0));
    }
}
