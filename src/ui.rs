//! Read-only local status page (PLAN.md "Security": 127.0.0.1, Host allowlist, token, CSP).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow};
use askama::Template;
use tiny_http::{Header, Method, Response, Server};

use crate::app::Ctx;
use crate::spec::random_hex;
use crate::status::Status;
use crate::view::{self, TaskRow};

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'none'; \
                   base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const CSS: &str = include_str!("../templates/app.css");
const JS: &str = include_str!("../templates/app.js");
const REFRESH_SECS: u64 = 5;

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
    needs_you: usize,
    groups: Vec<Group>,
}

fn label(s: Status) -> &'static str {
    match s {
        Status::NeedsAttention => "Needs attention",
        Status::Waiting => "Waiting",
        Status::InProgress => "In progress",
        Status::Review => "Review",
        Status::Todo => "To do",
        Status::Failed => "Failed",
        Status::Done => "Done",
        Status::Canceled => "Canceled",
    }
}

pub fn render(rows: Vec<TaskRow>, group_by: GroupBy, token: &str, now: String) -> Result<String> {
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
                })
                .filter(|l| {
                    !l.tasks.is_empty() || !matches!(l.status, "done" | "canceled" | "failed")
                })
                .collect();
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
        needs_you,
        groups,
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

pub fn serve(ctx: &mut Ctx, port: u16) -> Result<()> {
    let server =
        Server::http(("127.0.0.1", port)).map_err(|e| anyhow!("binding 127.0.0.1:{port}: {e}"))?;
    let port = server
        .server_addr()
        .to_ip()
        .ok_or_else(|| anyhow!("server is not on an IP socket"))?
        .port();
    let token = random_hex(32)?;
    println!("sr ui: http://127.0.0.1:{port}/?t={token}");
    println!("(read-only; Ctrl-C to stop)");
    let mut last_ingest: Option<Instant> = None;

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
                if last_ingest.is_none_or(|t| t.elapsed() >= Duration::from_secs(REFRESH_SECS)) {
                    ctx.ingest();
                    last_ingest = Some(Instant::now());
                }
                let now: String = ctx.conn.query_row(
                    "SELECT strftime('%Y-%m-%d %H:%M:%S', 'now', 'localtime')",
                    [],
                    |r| r.get(0),
                )?;
                match view::tasks(&ctx.conn, None).and_then(|rows| render(rows, group, &token, now))
                {
                    Ok(html) => respond(html.into_bytes(), 200, "text/html; charset=utf-8"),
                    Err(e) => {
                        eprintln!("sr ui: {e:#}");
                        respond(b"internal error".to_vec(), 500, "text/plain; charset=utf-8")
                    }
                }
            }
        };
        if let Err(e) = req.respond(resp) {
            eprintln!("sr ui: response failed: {e}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::WorkerRow;

    const TOK: &str = "abc123";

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
            status,
            repo: "/r".into(),
            workspace: "/r".into(),
            worktree: None,
            branch: None,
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
        }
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
