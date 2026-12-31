//! `sr overview` (D-47): where every project and ungrouped repo stands, what needs the user
//! first. It changes nothing but a retry of a failed wake from the chat that sent it.

use std::collections::HashMap;

use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;

use crate::app::Ctx;
use crate::check;
use crate::design::escape;
use crate::needs::{self, Item, State as ItemState};
use crate::status::Status;
use crate::{handoff, ready, role, stack, view, wake};

#[derive(Serialize)]
struct Chat {
    title: String,
    state: String,
}

#[derive(Serialize)]
struct FeatureChat {
    title: String,
    design: String,
    state: String,
}

#[derive(Serialize)]
struct Group {
    name: String,
    /// The workspace of a repo in no project: what `sr handoff add --workspace` takes.
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
    director: Chat,
    feature_chats: Vec<FeatureChat>,
    needs_you: Vec<String>,
    not_filed: Vec<String>,
    handoffs: Vec<String>,
    work_in_progress: Vec<String>,
    stale: Vec<String>,
}

#[derive(Serialize)]
struct Report {
    chief_of_staff: Chat,
    /// Set while the open prompt test has a harm warning; never shown to a worker.
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt_test: Option<String>,
    groups: Vec<Group>,
}

/// One `holder` read per distinct run for the whole command.
struct Chats<'a> {
    ctx: &'a Ctx,
    seen: HashMap<Option<String>, String>,
}

impl Chats<'_> {
    fn word(&mut self, run: Option<&str>) -> String {
        let key = run.map(str::to_owned);
        if let Some(w) = self.seen.get(&key) {
            return w.clone();
        }
        let w = wake::chat_word(self.ctx, run).to_owned();
        self.seen.insert(key, w.clone());
        w
    }
}

pub(crate) struct Scope {
    name: String,
    path: Option<String>,
    /// The workspace whose stored run is the Director's.
    pub(crate) director_ws: i64,
    members: Vec<i64>,
}

/// Every project, and every repo in no project: one Director each.
pub(crate) fn scopes(conn: &Connection) -> Result<Vec<Scope>> {
    let mut out = Vec::new();
    for name in crate::project::names(conn)? {
        if let Some(p) = crate::project::by_name(conn, &name)? {
            out.push(Scope {
                name: format!("project {}", p.name),
                path: None,
                director_ws: p.director_workspace,
                members: crate::project::members(conn, p.id)?,
            });
        }
    }
    let mut lone: Vec<(String, i64, String)> = Vec::new();
    for (id, repo_path, ws_path) in conn
        .prepare(
            "SELECT w.id, r.path, w.path FROM workspace w JOIN repo r ON r.id = w.repo_id
             WHERE w.project_id IS NULL ORDER BY w.id",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    {
        let name = std::path::Path::new(&repo_path)
            .file_name()
            .map_or(repo_path.clone(), |n| n.to_string_lossy().into_owned());
        lone.push((name, id, ws_path));
    }
    lone.sort();
    for (name, id, path) in lone {
        out.push(Scope {
            name: format!("repo {name}"),
            path: Some(path),
            director_ws: id,
            members: vec![id],
        });
    }
    Ok(out)
}

fn ws_of_task(conn: &Connection, task: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT workspace_id FROM task WHERE id = ?1",
        params![task],
        |r| r.get(0),
    )?)
}

/// Stages where the task waits on the user and no item has to exist for it to be listed.
const WAITING_STAGES: [&str; 8] = [
    "plan_approval",
    "doc_approval",
    "gate_approval",
    "interrupted",
    "step_invalid",
    "adjudication_incomplete",
    "stuck_round_limit",
    "stuck_plan_review_limit",
];

fn one_line(s: &str, n: usize) -> String {
    let t: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    escape(&t.chars().take(n).collect::<String>())
}

fn build(ctx: &Ctx) -> Result<Report> {
    let conn = &ctx.conn;
    let mut chats = Chats {
        ctx,
        seen: HashMap::new(),
    };
    let chief_run = role::chief_run(conn)?;
    let chief = Chat {
        title: "Chief of Staff".to_owned(),
        state: if chief_run.is_some() {
            chats.word(chief_run.as_deref())
        } else {
            "not claimed".to_owned()
        },
    };
    let tasks = view::tasks(conn, None)?;
    let open_items = needs::open_items(conn)?;
    let unacted = needs::unacted(conn)?;
    let failed_wakes = wake::pending(conn)?;
    let mut groups = Vec::new();
    for sc in scopes(conn)? {
        let run: Option<String> = conn
            .query_row(
                "SELECT orca_run_id FROM workspace WHERE id = ?1",
                params![sc.director_ws],
                |r| r.get(0),
            )
            .ok()
            .flatten();
        let director = Chat {
            title: role::director_title(conn, sc.director_ws)?,
            state: chats.word(run.as_deref()),
        };
        let in_scope = |task: i64| ws_of_task(conn, task).is_ok_and(|w| sc.members.contains(&w));
        let mut feature_chats = Vec::new();
        for f in crate::feature::open_features(conn)? {
            if sc.members.contains(&f.ws) {
                feature_chats.push(FeatureChat {
                    title: crate::feature::title(conn, &f)?,
                    design: format!("T-{}", f.design),
                    state: match &f.run {
                        Some(r) => match chats.word(Some(r)).as_str() {
                            "open" => "connected".to_owned(),
                            w => w.to_owned(),
                        },
                        None => "not claimed".to_owned(),
                    },
                });
            }
        }
        let mut g = Group {
            name: sc.name.clone(),
            path: sc.path.clone(),
            director,
            feature_chats,
            needs_you: Vec::new(),
            not_filed: Vec::new(),
            handoffs: Vec::new(),
            work_in_progress: Vec::new(),
            stale: Vec::new(),
        };
        let mut filed: Vec<i64> = Vec::new();
        for it in open_items.iter().filter(|i| in_scope(i.task)) {
            if !needs::db_pin_ok(conn, it)? {
                g.stale.push(format!(
                    "{} (stale: its stop is over)",
                    needs::line(conn, it)?
                ));
                continue;
            }
            filed.push(it.task);
            g.needs_you
                .push(item_line(conn, &mut chats, &chief_run, it)?);
        }
        for it in unacted.iter().filter(|i| in_scope(i.task)) {
            filed.push(it.task);
            let owner = needs::owner_run(conn, it.task)?;
            g.needs_you.push(format!(
                "{}  [owning chat: {}]",
                needs::line(conn, it)?,
                chats.word(owner.as_deref())
            ));
        }
        for (kind, reference) in &failed_wakes {
            let task = match kind.as_str() {
                "item" | "answer" => reference
                    .split(':')
                    .next()
                    .and_then(|n| needs::parse_id(n).ok())
                    .and_then(|id| needs::load(conn, id).ok())
                    .map(|i| ws_of_task(conn, i.task)),
                _ => handoff::parse_id(reference)
                    .ok()
                    .and_then(|id| handoff::load(conn, id).ok())
                    .map(|h| Ok(h.workspace_id)),
            };
            if let Some(Ok(ws)) = task
                && sc.members.contains(&ws)
            {
                g.needs_you.push(format!(
                    "wake {kind} {reference} not delivered: {}",
                    wake::state(conn, kind, reference)?
                ));
            }
        }
        for t in tasks
            .iter()
            .filter(|t| !matches!(t.status, Status::Done | Status::Canceled))
        {
            let id: i64 = t.id.trim_start_matches("T-").parse().unwrap_or_default();
            if !in_scope(id) {
                continue;
            }
            let stage = t.stage.map_or("-", |s| s.as_str());
            let unready_pushed = stage == "pushed"
                && stack::of_carrier(conn, id)?.is_some_and(|st| {
                    st.is_design() && !ready::marked_ready(conn, &st).unwrap_or(true)
                });
            if !filed.contains(&id)
                && (t.needs_you > 0 || WAITING_STAGES.contains(&stage) || unready_pushed)
            {
                g.not_filed.push(format!(
                    "{}  {} {stage}  \"{}\"  (no item filed)",
                    t.id,
                    t.status.as_str(),
                    one_line(&t.title, 60)
                ));
            }
            g.work_in_progress.push(format!(
                "{}  {} {stage}  {} worker(s)  \"{}\"",
                t.id,
                t.status.as_str(),
                t.running_workers,
                one_line(&t.title, 60)
            ));
        }
        for head in unmet_designs(conn, &sc.members)? {
            g.not_filed.push(head);
        }
        for id in handoff_ids(conn)? {
            let h = handoff::load(conn, id)?;
            if !sc.members.contains(&h.workspace_id) {
                continue;
            }
            let st = handoff::state_of(conn, &h)?;
            if matches!(st, handoff::State::Finished | handoff::State::Canceled) {
                continue;
            }
            g.handoffs.push(handoff::line(conn, &h)?);
        }
        groups.push(g);
    }
    Ok(Report {
        chief_of_staff: chief,
        prompt_test: crate::prompt_test::overview_line(conn)?,
        groups,
    })
}

fn handoff_ids(conn: &Connection) -> Result<Vec<i64>> {
    Ok(conn
        .prepare("SELECT id FROM handoff ORDER BY id")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn item_line(
    conn: &Connection,
    chats: &mut Chats<'_>,
    chief_run: &Option<String>,
    it: &Item,
) -> Result<String> {
    let (who, word) = if it.asker == "chief" {
        ("Chief of Staff", chats.word(chief_run.as_deref()))
    } else {
        let run = needs::owner_run(conn, it.task)?;
        ("owning chat", chats.word(run.as_deref()))
    };
    let held = if it.state() == ItemState::Held {
        "  held: the user said not yet"
    } else {
        ""
    };
    let mut line = format!(
        "{}  [asked by the {who}: {word}]{held}",
        needs::line(conn, it)?
    );
    if word.starts_with("closed") {
        line.push_str("  (that chat is closed: reopen it, or the user answers in the owning chat)");
    }
    Ok(line)
}

/// Designs of the scope whose latest whole-design check is not met.
fn unmet_designs(conn: &Connection, members: &[i64]) -> Result<Vec<String>> {
    let mut heads: Vec<i64> = Vec::new();
    for id in conn
        .prepare(
            "SELECT id FROM task WHERE design_doc = 1
               AND workspace_id IN (SELECT value FROM json_each(?1)) ORDER BY id",
        )?
        .query_map(params![crate::project::Scope::ids_json(members)], |r| {
            r.get::<_, i64>(0)
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    {
        let head = check::head_of(conn, id)?;
        if !heads.contains(&head) {
            heads.push(head);
        }
    }
    let mut out = Vec::new();
    for h in heads {
        if let Some(check::State::Open(items)) = check::state(conn, h)? {
            out.push(format!(
                "design T-{h}: the whole-design check is unmet ({})",
                items
                    .iter()
                    .map(|i| one_line(i, 40))
                    .collect::<Vec<_>>()
                    .join("; ")
            ));
        }
    }
    Ok(out)
}

fn print_text(r: &Report) {
    outln!("Chief of Staff: {}", escape(&r.chief_of_staff.state));
    if let Some(line) = &r.prompt_test {
        outln!("{}", escape(line));
    }
    if r.groups.is_empty() {
        outln!("no registered workspaces");
    }
    for g in &r.groups {
        outln!("");
        let path = g
            .path
            .as_ref()
            .map_or(String::new(), |p| format!(" ({})", escape(p)));
        outln!(
            "== {}{path} (Director: {}) ==",
            escape(&g.name),
            escape(&g.director.state)
        );
        let sections = [
            ("needs you", &g.needs_you),
            (
                "not filed (waits on the user, no chat has filed it)",
                &g.not_filed,
            ),
            ("handoffs", &g.handoffs),
            ("work in progress", &g.work_in_progress),
            ("stale", &g.stale),
        ];
        for (title, lines) in sections {
            if lines.is_empty() {
                continue;
            }
            outln!("{title}");
            for l in lines {
                outln!("  {}", escape(l));
            }
        }
    }
    outln!("");
    outln!("chats");
    outln!("  Chief of Staff  {}", escape(&r.chief_of_staff.state));
    for g in &r.groups {
        outln!(
            "  {}  {}",
            escape(&g.director.title),
            escape(&g.director.state)
        );
        for f in &g.feature_chats {
            outln!(
                "  {}  {} (design {})",
                escape(&f.title),
                escape(&f.state),
                f.design
            );
        }
    }
}

/// `sr overview [--json]`.
pub fn run(ctx: &mut Ctx, json: bool) -> Result<()> {
    ctx.try_ingest();
    crate::feature::refresh(&ctx.conn)?;
    handoff::redeliver(ctx)?;
    let report = build(ctx)?;
    if json {
        outln!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print_text(&report);
    }
    Ok(())
}
