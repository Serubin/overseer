//! Prompt tests (D-65): one planner change tried on half of new build and debug tasks, split at
//! random in pairs per repo. The Director proposes, the user approves, a worker never sees any
//! of it.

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
    let canonical = serde_json::json!([
        a.change.as_str(),
        a.measure.as_str(),
        a.size,
        ids,
        better,
        none,
        worse
    ])
    .to_string();
    let digest = crate::sha256::hex(canonical.as_bytes());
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
    let t = match id {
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
    let counts = |arm: Arm| -> Result<i64> {
        Ok(ctx.conn.query_row(
            "SELECT count(*) FROM prompt_test_task WHERE test_id = ?1 AND arm = ?2",
            params![t.id, arm.as_str()],
            |r| r.get(0),
        )?)
    };
    outln!(
        "tasks     today {}, changed {}",
        counts(Arm::Today)?,
        counts(Arm::Changed)?
    );
    Ok(())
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

/// Tasks of the test, per group, that have a first plan review.
fn first_reviews_per_arm(conn: &Connection, test_id: i64) -> Result<(i64, i64)> {
    let count = |arm: Arm| -> Result<i64> {
        Ok(conn.query_row(
            "SELECT count(*) FROM prompt_test_task k
             JOIN plan p ON p.task_id = k.task_id AND p.revision = 1 AND p.amends IS NULL
             WHERE k.test_id = ?1 AND k.arm = ?2
               AND EXISTS (SELECT 1 FROM plan_verdict v WHERE v.plan_id = p.id)",
            params![test_id, arm.as_str()],
            |r| r.get(0),
        )?)
    };
    Ok((count(Arm::Today)?, count(Arm::Changed)?))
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

fn in_test(conn: &Connection, task_id: i64) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM prompt_test_task WHERE task_id = ?1)",
        params![task_id],
        |r| r.get(0),
    )?)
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
}
