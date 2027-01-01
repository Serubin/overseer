//! Read-only local status page (PLAN.md "Security": 127.0.0.1, Host allowlist, token, CSP).

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::time::{Duration, SystemTime};

use anyhow::{Result, anyhow};
use askama::Template;
use rusqlite::Connection;
use tiny_http::{Header, Method, Response, Server};

use crate::app::Ctx;
use crate::spec::random_hex;
use crate::status::Status;
use crate::ui_refresh::{OrcaState, Refresher};
use crate::view::{self, TaskRow};

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'none'; \
                   base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const CSS: &str = include_str!("../templates/app.css");
const JS: &str = include_str!("../templates/app.js");
const REFRESH_SECS: u64 = 5;
/// Fixed so the page's origin, and the `localStorage` keyed to it, survive restarts.
pub const DEFAULT_PORT: u16 = 7575;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupBy {
    Repo,
    Workspace,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Route {
    Page(GroupBy),
    Css,
    Js,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reject {
    pub code: u16,
    pub msg: &'static str,
}

fn reject(code: u16, msg: &'static str) -> Reject {
    Reject { code, msg }
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Decides a request from its method, `Host` header and URL. Pure, so it is unit-tested directly.
pub fn authorize(
    method: &Method,
    host: Option<&str>,
    url: &str,
    port: u16,
    token: &str,
) -> Result<Route, Reject> {
    if !matches!(method, Method::Get | Method::Head) {
        return Err(reject(405, "method not allowed"));
    }
    let host = host.ok_or_else(|| reject(421, "missing Host"))?;
    let allowed = [format!("127.0.0.1:{port}"), format!("localhost:{port}")];
    if !allowed.iter().any(|a| a.eq_ignore_ascii_case(host)) {
        return Err(reject(421, "unexpected Host"));
    }
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    match path {
        "/app.css" => Ok(Route::Css),
        "/app.js" => Ok(Route::Js),
        "/" => {
            let mut tok = None;
            let mut group = GroupBy::Repo;
            for pair in query.split('&').filter(|p| !p.is_empty()) {
                match pair.split_once('=') {
                    Some(("t", v)) => tok = Some(v),
                    Some(("group", "workspace")) => group = GroupBy::Workspace,
                    _ => {}
                }
            }
            match tok {
                Some(t) if ct_eq(t.as_bytes(), token.as_bytes()) => Ok(Route::Page(group)),
                _ => Err(reject(403, "missing or wrong token")),
            }
        }
        _ => Err(reject(404, "not found")),
    }
}

struct Lane {
    status: &'static str,
    label: &'static str,
    tasks: Vec<TaskRow>,
    /// Cleanup hints for the group, shown in its done lane (D-27).
    hints: Vec<String>,
}

struct Group {
    name: String,
    needs_you: usize,
    show_workspace: bool,
    lanes: Vec<Lane>,
}

#[derive(Template)]
#[template(path = "ui.html")]
struct Page<'a> {
    token: &'a str,
    group_by: &'a str,
    refresh_secs: u64,
    generated_at: String,
    /// How old the worker states are; empty when the page has no Orca state.
    orca_stamp: String,
    orca_warning: Option<String>,
    needs_you: usize,
    groups: Vec<Group>,
    heartbeat: String,
    watches: Vec<crate::watch::PanelRow>,
}

fn label(s: Status) -> &'static str {
    match s {
        Status::NeedsAttention => "Needs attention",
        Status::Waiting => "Waiting",
        Status::InProgress => "In progress",
        Status::Review => "Review",
        Status::Ready => "Ready",
        Status::Todo => "To do",
        Status::Failed => "Failed",
        Status::Done => "Done",
        Status::Canceled => "Canceled",
    }
}

pub fn render(rows: Vec<TaskRow>, group_by: GroupBy, token: &str, now: String) -> Result<String> {
    render_with(rows, group_by, token, now, (String::new(), Vec::new()))
}

/// The status page as of `now`, read in one transaction so a refresh cannot mix rows.
pub fn page(
    conn: &Connection,
    group_by: GroupBy,
    token: &str,
    now: SystemTime,
    orca: &OrcaState,
) -> Result<String> {
    let tx = conn.unchecked_transaction()?;
    let generated_at: String = tx.query_row(
        "SELECT strftime('%Y-%m-%d %H:%M:%S', 'now', 'localtime')",
        [],
        |r| r.get(0),
    )?;
    let mut rows = view::tasks(&tx, None)?;
    // The cache only: a page render never runs git.
    crate::hint::annotate(&tx, &mut rows, None)?;
    let watches = crate::watch::panel(&tx)?;
    let orca = (orca.stamp(), orca.warning(now));
    render_all(rows, group_by, token, generated_at, watches, orca)
}

/// `render`, with the Watches section: the heartbeat line and the watch rows.
pub fn render_with(
    rows: Vec<TaskRow>,
    group_by: GroupBy,
    token: &str,
    now: String,
    watches: (String, Vec<crate::watch::PanelRow>),
) -> Result<String> {
    render_all(rows, group_by, token, now, watches, (String::new(), None))
}

/// `render_with`, with the Orca stamp and warning.
fn render_all(
    rows: Vec<TaskRow>,
    group_by: GroupBy,
    token: &str,
    now: String,
    watches: (String, Vec<crate::watch::PanelRow>),
    (orca_stamp, orca_warning): (String, Option<String>),
) -> Result<String> {
    let needs_you = rows.iter().map(|r| r.needs_you).sum();
    let mut by: BTreeMap<String, Vec<TaskRow>> = BTreeMap::new();
    for r in rows {
        let key = match group_by {
            GroupBy::Repo => r.repo.clone(),
            GroupBy::Workspace => r.workspace.clone(),
        };
        by.entry(key).or_default().push(r);
    }
    let groups = by
        .into_iter()
        .map(|(name, rows)| {
            let needs_you = rows.iter().map(|r| r.needs_you).sum();
            let lanes = Status::ALL
                .iter()
                .map(|s| Lane {
                    status: s.as_str(),
                    label: label(*s),
                    tasks: rows.iter().filter(|r| r.status == *s).cloned().collect(),
                    hints: Vec::new(),
                })
                .filter(|l| {
                    !l.tasks.is_empty() || !matches!(l.status, "done" | "canceled" | "failed")
                })
                .collect::<Vec<Lane>>();
            let mut lanes = lanes;
            let hints = crate::hint::footers(&rows, &[]);
            let at = ["done", "canceled"]
                .iter()
                .find_map(|st| lanes.iter().position(|l| l.status == *st));
            if let (false, Some(i)) = (hints.is_empty(), at) {
                lanes[i].hints = hints;
            }
            Group {
                name,
                needs_you,
                show_workspace: group_by == GroupBy::Repo,
                lanes,
            }
        })
        .collect();
    Ok(Page {
        token,
        group_by: match group_by {
            GroupBy::Repo => "repo",
            GroupBy::Workspace => "workspace",
        },
        refresh_secs: REFRESH_SECS,
        generated_at: now,
        orca_stamp,
        orca_warning,
        needs_you,
        groups,
        heartbeat: watches.0,
        watches: watches.1,
    }
    .render()?)
}

fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).expect("static header is valid")
}

fn respond(body: Vec<u8>, code: u16, content_type: &str) -> Response<std::io::Cursor<Vec<u8>>> {
    Response::from_data(body)
        .with_status_code(code)
        .with_header(header("Content-Type", content_type))
        .with_header(header("Content-Security-Policy", CSP))
        .with_header(header("X-Content-Type-Options", "nosniff"))
        .with_header(header("X-Frame-Options", "DENY"))
        .with_header(header("Referrer-Policy", "no-referrer"))
        .with_header(header("Cache-Control", "no-store"))
        .with_header(header("Cross-Origin-Resource-Policy", "same-origin"))
}

/// Binds 127.0.0.1. `Some(n)` means exactly `n` (0 is random); `None` tries `default` and
/// falls back to a random port when it is in use, returning a warning to print.
pub fn bind(port: Option<u16>, default: u16) -> Result<(TcpListener, Option<String>)> {
    let listen = |p: u16| TcpListener::bind(("127.0.0.1", p));
    match port {
        Some(p) => listen(p)
            .map(|l| (l, None))
            .map_err(|e| anyhow!("binding 127.0.0.1:{p}: {e}")),
        None => {
            let fallback = || -> Result<(TcpListener, Option<String>)> {
                let l = listen(0).map_err(|e| anyhow!("binding 127.0.0.1:0: {e}"))?;
                let warning = format!(
                    "sr ui: warning: default port {default} is in use, so this run uses a random \
                     port.\nThe page's per-browser state (seen closed tasks, the Show closed toggle) \
                     is kept per port and will not carry over.\nPass --port <n> to pick a free \
                     port, and use the same one each time."
                );
                Ok((l, Some(warning)))
            };
            // SO_REUSEADDR lets this bind succeed beside another tool's wildcard listener on macOS.
            let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, default));
            if TcpStream::connect_timeout(&loopback, Duration::from_millis(250)).is_ok() {
                return fallback();
            }
            match listen(default) {
                Ok(l) => Ok((l, None)),
                Err(e) if e.kind() == ErrorKind::AddrInUse => fallback(),
                Err(e) => Err(anyhow!("binding 127.0.0.1:{default}: {e}")),
            }
        }
    }
}

pub fn serve(ctx: &mut Ctx, port: Option<u16>) -> Result<()> {
    let (listener, warning) = bind(port, DEFAULT_PORT)?;
    if let Some(w) = warning {
        errln!("{w}");
    }
    let port = listener.local_addr()?.port();
    let server = Server::from_listener(listener, None)
        .map_err(|e| anyhow!("serving 127.0.0.1:{port}: {e}"))?;
    let token = random_hex(32)?;
    // Orca is read on the thread's own connection, so no page waits for it.
    let refresher = Refresher::start(Ctx::open(ctx.db_path.clone())?)?;
    // The page only reads: a write from a page load is an error.
    ctx.conn.pragma_update(None, "query_only", "ON")?;
    outln!("sr ui: http://127.0.0.1:{port}/?t={token}");
    outln!("(read-only; Ctrl-C to stop)");

    for req in server.incoming_requests() {
        let host = req
            .headers()
            .iter()
            .find(|h| h.field.equiv("Host"))
            .map(|h| h.value.as_str().to_owned());
        let route = authorize(req.method(), host.as_deref(), req.url(), port, &token);
        let resp = match route {
            Err(r) => respond(
                r.msg.as_bytes().to_vec(),
                r.code,
                "text/plain; charset=utf-8",
            ),
            Ok(Route::Css) => respond(CSS.as_bytes().to_vec(), 200, "text/css; charset=utf-8"),
            Ok(Route::Js) => respond(
                JS.as_bytes().to_vec(),
                200,
                "text/javascript; charset=utf-8",
            ),
            Ok(Route::Page(group)) => {
                let orca = refresher.page_asked();
                match page(&ctx.conn, group, &token, SystemTime::now(), &orca) {
                    Ok(html) => respond(html.into_bytes(), 200, "text/html; charset=utf-8"),
                    Err(e) => {
                        errln!("sr ui: {e:#}");
                        respond(b"internal error".to_vec(), 500, "text/plain; charset=utf-8")
                    }
                }
            }
        };
        if let Err(e) = req.respond(resp) {
            errln!("sr ui: response failed: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::Stage;
    use crate::view::WorkerRow;

    const TOK: &str = "abc123";

    fn free_port() -> u16 {
        TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    #[test]
    fn default_port_is_used_when_free() {
        // A parallel test can take the probed port before bind runs, so try a few ports.
        let used = (0..5).any(|_| {
            let p = free_port();
            let (l, warning) = bind(None, p).unwrap();
            l.local_addr().unwrap().port() == p && warning.is_none()
        });
        assert!(used, "bind never used a free default port");
    }

    #[test]
    fn taken_default_port_falls_back_with_a_warning() {
        let held = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let p = held.local_addr().unwrap().port();
        let (l, warning) = bind(None, p).unwrap();
        let got = l.local_addr().unwrap();
        assert!(got.ip().is_loopback());
        assert_ne!(got.port(), p);
        let w = warning.expect("fallback must warn");
        assert!(
            w.contains(&p.to_string()) && w.contains("will not carry over"),
            "{w}"
        );
        assert!(w.contains("--port"), "{w}");
    }

    #[test]
    fn default_port_held_by_a_wildcard_listener_falls_back() {
        let held = TcpListener::bind(("0.0.0.0", 0)).unwrap();
        let p = held.local_addr().unwrap().port();
        let (l, warning) = bind(None, p).unwrap();
        assert_ne!(l.local_addr().unwrap().port(), p);
        assert!(warning.is_some());
    }

    #[test]
    fn explicit_port_that_is_taken_fails() {
        let held = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let p = held.local_addr().unwrap().port();
        let err = bind(Some(p), free_port()).unwrap_err().to_string();
        assert!(err.contains(&format!("127.0.0.1:{p}")), "{err}");
    }

    #[test]
    fn explicit_port_zero_is_random_and_ignores_the_default() {
        let held = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let p = held.local_addr().unwrap().port();
        let (l, warning) = bind(Some(0), p).unwrap();
        assert_ne!(l.local_addr().unwrap().port(), p);
        assert_eq!(warning, None);
    }

    #[test]
    fn host_allowlist_accepts_the_default_port() {
        let h = format!("127.0.0.1:{DEFAULT_PORT}");
        assert_eq!(
            authorize(&Method::Get, Some(&h), "/?t=abc123", DEFAULT_PORT, TOK),
            Ok(Route::Page(GroupBy::Repo))
        );
    }

    fn get(host: Option<&str>, url: &str) -> Result<Route, Reject> {
        authorize(&Method::Get, host, url, 8080, TOK)
    }

    #[test]
    fn accepts_loopback_host_with_token() {
        assert_eq!(
            get(Some("127.0.0.1:8080"), "/?t=abc123"),
            Ok(Route::Page(GroupBy::Repo))
        );
        assert_eq!(
            get(Some("localhost:8080"), "/?group=workspace&t=abc123"),
            Ok(Route::Page(GroupBy::Workspace))
        );
        assert_eq!(get(Some("127.0.0.1:8080"), "/app.css"), Ok(Route::Css));
        assert_eq!(get(Some("127.0.0.1:8080"), "/app.js"), Ok(Route::Js));
    }

    #[test]
    fn rejects_rebinding_hosts() {
        for h in [
            Some("evil.example:8080"),
            Some("127.0.0.1:9999"),
            Some("127.0.0.1"),
            Some("127.0.0.1:8080.evil"),
            None,
        ] {
            assert_eq!(get(h, "/?t=abc123").unwrap_err().code, 421, "{h:?}");
            assert_eq!(get(h, "/app.css").unwrap_err().code, 421, "{h:?}");
            assert_eq!(get(h, "/app.js").unwrap_err().code, 421, "{h:?}");
        }
    }

    #[test]
    fn rejects_bad_or_missing_token() {
        for url in [
            "/",
            "/?t=",
            "/?t=abc12",
            "/?t=abc1234",
            "/?T=abc123",
            "/?t=ABC123",
        ] {
            assert_eq!(
                get(Some("127.0.0.1:8080"), url).unwrap_err().code,
                403,
                "{url}"
            );
        }
    }

    #[test]
    fn rejects_other_methods_and_paths() {
        let r = authorize(
            &Method::Post,
            Some("127.0.0.1:8080"),
            "/?t=abc123",
            8080,
            TOK,
        );
        assert_eq!(r.unwrap_err().code, 405);
        assert_eq!(
            get(Some("127.0.0.1:8080"), "/api?t=abc123")
                .unwrap_err()
                .code,
            404
        );
    }

    fn row(id: &str, status: Status, title: &str, needs: usize) -> TaskRow {
        TaskRow {
            id: id.into(),
            title: title.into(),
            kind: "build".into(),
            suspect_steps: Vec::new(),
            waived_steps: Vec::new(),
            status,
            repo: "/r".into(),
            workspace: "/r".into(),
            run: None,
            worktree: None,
            branch: None,
            pr_url: None,
            waits: if needs > 0 {
                vec!["user_input".into()]
            } else {
                vec![]
            },
            needs_you: needs,
            running_workers: 1,
            last_worker: Some(WorkerRow {
                dispatch_id: "ctx_1".into(),
                agent: Some("claude".into()),
                state: Some("ready".into()),
                liveness: Some("live".into()),
                outcome: None,
                started_at: "now".into(),
            }),
            closed_event_id: None,
            cleanup_eligible: None,
            cleanup_hint: None,
            stack_note: None,
            stage: None,
            stage_label: None,
            stack: None,
            watches: Vec::new(),
            plan_approval: "user".into(),
            design: None,
        }
    }

    fn stack_ref(position: Option<i64>, fixes: Option<&str>, carrier: bool) -> view::StackRef {
        view::StackRef {
            name: "pr-groups".into(),
            id: 3,
            stack_task: "T-1".into(),
            position,
            layers: 4,
            fixes: fixes.map(str::to_owned),
            carrier,
            open: true,
        }
    }

    #[test]
    fn stacked_cards_show_stack_and_position() {
        let mut member = row("T-2", Status::Ready, "<b>layer</b>", 0);
        member.stack = Some(stack_ref(Some(2), None, false));
        member.stage = Some(Stage::AwaitingAssembly);
        member.stage_label = Some(Stage::AwaitingAssembly.label().into());
        let mut fix = row("T-3", Status::InProgress, "a fix", 0);
        fix.stack = Some(stack_ref(None, Some("T-2"), false));
        let mut carrier = row("T-1", Status::Todo, "Stack pr-groups", 0);
        carrier.kind = "stack".into();
        carrier.stack = Some(stack_ref(None, None, true));
        let plain = row("T-9", Status::Todo, "alone", 0);
        let html = render(
            vec![member, fix, carrier, plain],
            GroupBy::Repo,
            TOK,
            "now".into(),
        )
        .unwrap();
        assert!(
            html.contains(r#"<span class="chip chip-stack">stack pr-groups · 2/4</span>"#),
            "{html}"
        );
        assert!(
            html.contains("stack pr-groups · fix of T-2</span>"),
            "{html}"
        );
        assert!(
            html.contains(r#"chip-stack">stack pr-groups</span>"#),
            "{html}"
        );
        assert_eq!(html.matches("chip-stack").count(), 3, "T-9 has none");
        assert!(
            html.contains(r#"chip-stage chip-stage-awaiting_assembly">awaiting assembly</span>"#),
            "{html}"
        );
        assert!(!html.contains("<b>layer</b>"), "titles stay escaped");
    }

    #[test]
    fn eligible_cleanup_shows_a_chip_and_a_line_above_the_done_lane() {
        let mut done = row("T-2", Status::Done, "finished", 0);
        done.cleanup_eligible = Some(true);
        done.running_workers = 0;
        let mut kept = row("T-3", Status::Done, "dirty", 0);
        kept.cleanup_eligible = Some(false);
        kept.running_workers = 0;
        let html = render(vec![done, kept], GroupBy::Repo, TOK, "now".into()).unwrap();
        assert_eq!(html.matches("chip-clean").count(), 1, "{html}");
        assert!(
            html.contains("1 kept worktree can now be cleaned up: run `sr task cleanup --all"),
            "{html}"
        );
    }

    #[test]
    fn ready_lane_and_stage_chips() {
        let mut ready = row("T-5", Status::Ready, "<script>x</script> ready", 1);
        ready.stage = Some(Stage::Ready);
        ready.stage_label = Some(Stage::Ready.label().into());
        let mut reviewing = row("T-6", Status::Review, "in review", 0);
        reviewing.stage = Some(Stage::Reviewing);
        reviewing.stage_label = Some(Stage::Reviewing.label().into());
        let html = render(vec![ready, reviewing], GroupBy::Repo, TOK, "now".into()).unwrap();
        assert!(html.contains("lane lane-ready"), "{html}");
        assert!(html.contains(">Ready <span"), "{html}");
        assert!(
            html.contains(r#"chip-stage chip-stage-ready">ready</span>"#),
            "{html}"
        );
        assert!(
            html.contains(r#"chip-stage-reviewing">reviewing</span>"#),
            "{html}"
        );
        assert!(html.contains("needs you"));
        assert!(!html.contains("<script>x"));
        let ready_at = html.find("lane lane-ready").unwrap();
        let review_at = html.find("lane lane-review").unwrap();
        assert!(review_at < ready_at, "Ready comes after Review");
    }

    #[test]
    fn page_escapes_agent_text_and_shows_needs_you() {
        let rows = vec![
            row("T-1", Status::Waiting, "<script>alert(1)</script>", 1),
            row("T-2", Status::InProgress, "plain", 0),
        ];
        let html = render(rows, GroupBy::Repo, TOK, "now".into()).unwrap();
        assert!(!html.contains("<script>alert"));
        assert!(html.contains("&#60;script&#62;") || html.contains("&lt;script&gt;"));
        assert!(html.contains("1 need you"));
        assert!(html.contains("claude · ctx_1 · ready"));
        assert_eq!(
            html.matches("<script").count(),
            1,
            "the only script is the same-origin /app.js"
        );
        assert!(html.contains(r#"<script src="/app.js"></script>"#));
        assert!(html.contains("lane lane-review"), "review has its own lane");
    }

    #[test]
    fn closed_cards_carry_their_closing_event() {
        let mut done = row("T-3", Status::Done, "shipped", 0);
        done.closed_event_id = Some(42);
        let mut canceled = row("T-4", Status::Canceled, "dropped", 0);
        canceled.closed_event_id = Some(7);
        let rows = vec![row("T-1", Status::InProgress, "open", 0), done, canceled];
        let html = render(rows, GroupBy::Repo, TOK, "now".into()).unwrap();
        assert!(html.contains(r#"data-closed="T-3:42""#), "{html}");
        assert!(html.contains(r#"data-closed="T-4:7""#), "{html}");
        assert_eq!(
            html.matches("data-closed=").count(),
            2,
            "open tasks carry none"
        );
        assert!(html.contains(r#"id="closed-toggle""#));
    }

    #[test]
    fn csp_allows_only_same_origin_scripts() {
        assert!(CSP.contains("script-src 'self';"));
        assert!(!CSP.contains("unsafe-inline") && !CSP.contains("unsafe-eval"));
        assert!(CSP.starts_with("default-src 'none';"));
    }
}
