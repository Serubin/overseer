//! Thin wrapper over the `orca` CLI. The binary is `$SR_ORCA`, else `orca.bin` from the config,
//! else `orca` on `PATH`.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde_json::Value;

#[derive(Debug)]
pub struct RawOutput {
    pub label: String,
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
}

impl RawOutput {
    pub fn failure_message(&self) -> String {
        let detail = match self.stderr.trim() {
            "" => stdout_error(&self.stdout),
            e => e.to_owned(),
        };
        format!(
            "orca {} failed ({}): {}{}",
            self.label,
            self.status,
            detail,
            failed_stage(&self.stdout)
                .map(|s| format!(" [failedStage={s}]"))
                .unwrap_or_default()
        )
    }
}

#[derive(Debug, Clone)]
pub struct Orca {
    bin: PathBuf,
}

impl Orca {
    /// The `orca` at `bin`, for a test's stub.
    #[cfg(test)]
    pub(crate) fn at(bin: PathBuf) -> Self {
        Orca { bin }
    }

    pub fn from_env() -> Self {
        let from_config = || {
            let cfg = crate::config::load().ok()?;
            let bin = crate::config::expand_home(&cfg.orca_bin).ok()?;
            (!cfg.orca_bin.is_empty()).then_some(bin)
        };
        let bin = std::env::var_os("SR_ORCA")
            .filter(|b| !b.is_empty())
            .map(PathBuf::from)
            .or_else(from_config)
            .unwrap_or_else(|| PathBuf::from("orca"));
        Orca { bin }
    }

    /// Runs `orca <args>` and returns its exit status and output; errors only if it cannot run.
    pub fn run_raw<I, S>(&self, args: I) -> Result<RawOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.run_raw_by(args, None)
    }

    /// `run_raw`, killed at `deadline` when one is given.
    pub fn run_raw_by<I, S>(&self, args: I, deadline: Option<Instant>) -> Result<RawOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<_> = args.into_iter().map(|a| a.as_ref().to_owned()).collect();
        let label = args
            .iter()
            .take(2)
            .map(|a| a.to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join(" ");
        let mut cmd = Command::new(&self.bin);
        cmd.args(&args);
        let out = match deadline {
            None => cmd.output().map_err(anyhow::Error::from),
            Some(_) => crate::git::output_by(&mut cmd, deadline),
        }
        .map_err(|e| self.run_error(e, &label))?;
        Ok(RawOutput {
            label,
            status: out.status,
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    /// The error for a run that could not start; a missing binary says how to point sr at it.
    fn run_error(&self, e: anyhow::Error, label: &str) -> anyhow::Error {
        let missing = e
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound);
        let ctx = format!("running {} {label}", self.bin.display());
        if missing {
            e.context(format!(
                "{ctx}: orca not found; put it on PATH, set SR_ORCA, or run \
                 `sr config set orca.bin <absolute path>`"
            ))
        } else {
            e.context(ctx)
        }
    }

    /// Runs `orca <args>` and returns stdout; a non-zero exit is an error carrying stderr.
    pub fn run<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.run_by(args, None)
    }

    /// `run`, killed at `deadline` when one is given.
    pub fn run_by<I, S>(&self, args: I, deadline: Option<Instant>) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let out = self.run_raw_by(args, deadline)?;
        if !out.status.success() {
            return Err(OrcaFailure {
                code: error_code(&out.stdout),
                runtime_id: json_stream(&out.stdout)
                    .ok()
                    .and_then(|d| d.iter().find_map(doc_runtime_id)),
                message: out.failure_message(),
            }
            .into());
        }
        Ok(out.stdout)
    }

    /// Runs a `--json` command that prints exactly one envelope and returns its `result`.
    pub fn json<I, S>(&self, args: I) -> Result<Value>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.json_by(args, None)
    }

    /// `json`, killed at `deadline` when one is given.
    pub fn json_by<I, S>(&self, args: I, deadline: Option<Instant>) -> Result<Value>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(self.json_with_runtime_by(args, deadline)?.0)
    }

    /// `json_by`, with the `_meta.runtimeId` of the answer's envelope.
    pub fn json_with_runtime_by<I, S>(
        &self,
        args: I,
        deadline: Option<Instant>,
    ) -> Result<(Value, Option<String>)>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let out = self.run_by(args, deadline)?;
        let docs = json_stream(&out)?;
        let doc = docs.into_iter().next().context("orca printed no JSON")?;
        let runtime = doc_runtime_id(&doc);
        Ok((envelope_result(doc)?, runtime))
    }
}

/// A command Orca ran and reported as failed, with its machine-readable error code if any.
#[derive(Debug)]
pub struct OrcaFailure {
    pub code: Option<String>,
    /// The `_meta.runtimeId` of the failure's envelope, when it carried one.
    pub runtime_id: Option<String>,
    message: String,
}

impl std::fmt::Display for OrcaFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for OrcaFailure {}

/// The machine-readable code of an error Orca itself reported, if it gave one.
pub fn failure_code(e: &anyhow::Error) -> Option<&str> {
    e.downcast_ref::<OrcaFailure>()?.code.as_deref()
}

/// The `_meta.runtimeId` of an error Orca itself reported, if it gave one.
pub fn failure_runtime_id(e: &anyhow::Error) -> Option<&str> {
    e.downcast_ref::<OrcaFailure>()?.runtime_id.as_deref()
}

/// True when Orca itself answered that the worktree selector matched nothing.
pub fn is_selector_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<OrcaFailure>()
        .is_some_and(|f| f.code.as_deref() == Some("selector_not_found"))
}

fn envelope_result(doc: Value) -> Result<Value> {
    if doc.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(OrcaFailure {
            code: doc_error_code(&doc),
            runtime_id: doc_runtime_id(&doc),
            message: format!("orca reported failure: {}", compact(&doc)),
        }
        .into());
    }
    Ok(match doc {
        Value::Object(mut m) if m.contains_key("result") => {
            m.remove("result").unwrap_or(Value::Null)
        }
        other => other,
    })
}

/// Parses stdout holding zero or more concatenated JSON documents.
pub fn json_stream(s: &str) -> Result<Vec<Value>> {
    serde_json::Deserializer::from_str(s)
        .into_iter::<Value>()
        .collect::<Result<Vec<_>, _>>()
        .context("orca output is not a JSON stream")
}

fn failed_stage(stdout: &str) -> Option<String> {
    if let Ok(docs) = json_stream(stdout)
        && let Some(s) = docs
            .iter()
            .find_map(|d| find_key(d, "failedStage")?.as_str().map(str::to_owned))
    {
        return Some(s);
    }
    receipt_pairs(stdout)
        .into_iter()
        .find_map(|(k, v)| (k == "failedStage").then_some(v))
}

fn json_error(d: &Value) -> Option<&Value> {
    d.get("error").or_else(|| d.get("result")?.get("error"))
}

fn doc_error_code(d: &Value) -> Option<String> {
    json_error(d)?.get("code")?.as_str().map(str::to_owned)
}

fn doc_runtime_id(d: &Value) -> Option<String> {
    let id = d.get("_meta")?.get("runtimeId")?.as_str()?;
    (!id.is_empty()).then(|| id.to_owned())
}

fn error_code(stdout: &str) -> Option<String> {
    json_stream(stdout).ok()?.iter().find_map(doc_error_code)
}

/// Orca reports failures on stdout: the JSON error message if there is one, else the raw text.
fn stdout_error(stdout: &str) -> String {
    let docs = json_stream(stdout).unwrap_or_default();
    let from_json = docs.iter().find_map(|d| {
        let err = json_error(d)?;
        match err {
            Value::String(s) => Some(s.clone()),
            Value::Object(m) => m
                .get("message")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| Some(compact(err))),
            Value::Null => None,
            other => Some(compact(other)),
        }
    });
    if let Some(e) = from_json {
        return e;
    }
    let t = stdout.trim();
    if t.is_empty() {
        "no error output".to_owned()
    } else if t.len() > 500 {
        format!("{}…", &t[..t.floor_char_boundary(500)])
    } else {
        t.to_owned()
    }
}

/// How long to wait for Orca to catch up with a new git worktree; `$SR_ORCA_WAIT_MS` overrides.
pub fn wait_budget() -> Duration {
    let ms = std::env::var("SR_ORCA_WAIT_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(15_000);
    Duration::from_millis(ms)
}

/// Retries `f` with doubling backoff (250ms up to 2s) while it fails with an error `retry`
/// accepts and `budget` is not spent; any other error returns at once.
pub fn retry_until<T>(
    budget: Duration,
    retry: impl Fn(&anyhow::Error) -> bool,
    mut f: impl FnMut() -> Result<T>,
) -> Result<T> {
    let start = Instant::now();
    let mut delay = Duration::from_millis(250);
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(e) => {
                let left = budget.saturating_sub(start.elapsed());
                if left.is_zero() || !retry(&e) {
                    return Err(e);
                }
                std::thread::sleep(delay.min(left));
                delay = (delay * 2).min(Duration::from_secs(2));
            }
        }
    }
}

fn compact(v: &Value) -> String {
    let s = v.to_string();
    if s.len() > 500 {
        format!("{}…", &s[..s.floor_char_boundary(500)])
    } else {
        s
    }
}

/// Depth-first search for the first value under `key` anywhere in `v`.
pub fn find_key<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m
            .get(key)
            .or_else(|| m.values().find_map(|c| find_key(c, key))),
        Value::Array(a) => a.iter().find_map(|c| find_key(c, key)),
        _ => None,
    }
}

fn find_str(docs: &[Value], keys: &[&str], prefix: &str) -> Option<String> {
    docs.iter().find_map(|d| {
        keys.iter().find_map(|k| {
            find_key(d, k)
                .and_then(Value::as_str)
                .filter(|s| s.starts_with(prefix))
                .map(str::to_owned)
        })
    })
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkerStart {
    pub dispatch_id: String,
    pub task_id: Option<String>,
    pub state: Option<String>,
    pub failed_stage: Option<String>,
    pub last_error: Option<String>,
    /// Set when the receipt asks for `worker-release` of this same dispatch.
    pub release_dispatch: Option<String>,
}

impl WorkerStart {
    /// A failed or unknown start per the receipt, independent of the exit status.
    pub fn reported_failure(&self) -> bool {
        self.failed_stage.is_some()
            || matches!(self.state.as_deref(), Some("failed" | "outcome_unknown"))
    }
}

/// Splits `key=value` tokens from receipt text; values may be double-quoted with `\` escapes.
pub fn receipt_pairs(text: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for line in text.lines() {
        let mut chars = line.chars().peekable();
        loop {
            while chars.next_if(|c| c.is_whitespace()).is_some() {}
            let mut key = String::new();
            while let Some(c) = chars.next_if(|c| !c.is_whitespace() && *c != '=') {
                key.push(c);
            }
            if chars.peek().is_none() && key.is_empty() {
                break;
            }
            if chars.next_if_eq(&'=').is_none() {
                if chars.peek().is_none() {
                    break;
                }
                continue;
            }
            let mut value = String::new();
            if chars.next_if_eq(&'"').is_some() {
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => value.extend(chars.next()),
                        c => value.push(c),
                    }
                }
            } else {
                while let Some(c) = chars.next_if(|c| !c.is_whitespace()) {
                    value.push(c);
                }
            }
            if !key.is_empty() {
                pairs.push((key, value));
            }
        }
    }
    pairs
}

fn is_dispatch_id(s: &str) -> bool {
    s.strip_prefix("ctx_")
        .is_some_and(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

/// The dispatch named by a `worker-release --dispatch <id>` recovery hint anywhere in `text`.
fn release_hint(text: &str) -> Option<String> {
    let at = text.find("worker-release")?;
    let mut words = text[at..].split_whitespace();
    while let Some(w) = words.next() {
        if w == "--dispatch" {
            return words.next().map(|d| {
                d.chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect()
            });
        }
        if let Some(d) = w.strip_prefix("--dispatch=") {
            return Some(
                d.chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect(),
            );
        }
    }
    None
}

/// Parses `worker-start` output: a stream of JSON documents, or `key=value` text without `--json`.
/// Succeeds whenever a dispatch id is present, including for failed starts.
pub fn parse_worker_start(stdout: &str) -> Result<WorkerStart> {
    let mut ws = WorkerStart::default();
    if let Ok(docs) = json_stream(stdout)
        && !docs.is_empty()
    {
        let get = |keys: &[&str], prefix: &str| find_str(&docs, keys, prefix);
        ws.dispatch_id = get(&["dispatchId", "dispatch_id"], "ctx_").unwrap_or_default();
        ws.task_id = get(&["taskId", "task_id"], "task_");
        ws.state = get(&["state"], "");
        ws.failed_stage = get(&["failedStage"], "");
        ws.last_error = get(&["lastError", "error"], "");
        if ws.failed_stage.is_none()
            && let Some(bad) = docs
                .iter()
                .find(|d| d.get("ok").and_then(Value::as_bool) == Some(false))
        {
            ws.failed_stage = Some("unknown".into());
            ws.last_error.get_or_insert_with(|| compact(bad));
        }
    } else {
        for (k, v) in receipt_pairs(stdout) {
            match k.as_str() {
                "dispatchId" | "dispatch_id" => ws.dispatch_id = v,
                "taskId" | "task_id" => ws.task_id = Some(v),
                "state" => ws.state = Some(v),
                "failedStage" => ws.failed_stage = Some(v),
                "lastError" => ws.last_error = Some(v),
                _ => {}
            }
        }
    }
    if !is_dispatch_id(&ws.dispatch_id) {
        bail!(
            "could not find a dispatch id in worker-start output: {}",
            stdout.trim()
        );
    }
    ws.release_dispatch = release_hint(stdout).filter(|d| *d == ws.dispatch_id);
    Ok(ws)
}

/// The Orca run the calling terminal coordinates, per `orchestration run-current`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Caller {
    Bound(String),
    /// An Orca terminal that coordinates no run.
    Unbound,
    /// Not an Orca terminal: Orca has no sender to resolve.
    OutsideOrca,
}

/// Resolves the calling chat's run. Any failure other than "no Orca terminal" propagates.
pub fn current_run(orca: &Orca) -> Result<Caller> {
    match orca.json(["orchestration", "run-current", "--json"]) {
        Ok(v) => Ok(match v.get("runId").and_then(Value::as_str) {
            Some(r) if r.starts_with("run_") => Caller::Bound(r.to_owned()),
            _ => Caller::Unbound,
        }),
        Err(e) if failure_code(&e) == Some("no_active_sender_terminal") => Ok(Caller::OutsideOrca),
        Err(e) => Err(e.context("resolving this chat's Orca run")),
    }
}

/// Extracts the run id from `run-create --json` output.
pub fn parse_run_id(result: &Value) -> Result<String> {
    find_key(result, "runId")
        .or_else(|| find_key(result, "run_id"))
        .or_else(|| result.get("run").and_then(|r| r.get("id")))
        .or_else(|| result.get("id"))
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("run_"))
        .map(str::to_owned)
        .with_context(|| format!("no run id in run-create output: {}", compact(result)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_start_multi_document_stream() {
        let out = r#"{"ok":true,"result":{"phase":"creating"}}
{"ok":true,"result":{"dispatch":{"dispatchId":"ctx_abc","taskId":"task_def"}}}
{"ok":true,"result":{"next":"end your turn"}}"#;
        let ws = parse_worker_start(out).unwrap();
        assert_eq!(ws.dispatch_id, "ctx_abc");
        assert_eq!(ws.task_id.as_deref(), Some("task_def"));
    }

    #[test]
    fn worker_start_pretty_printed_documents() {
        let out =
            "{\n  \"ok\": true\n}\n{\n  \"result\": {\n    \"dispatch_id\": \"ctx_9\"\n  }\n}\n";
        assert_eq!(parse_worker_start(out).unwrap().dispatch_id, "ctx_9");
    }

    #[test]
    fn worker_start_key_value_line() {
        let ws = parse_worker_start("started taskId=task_1 dispatchId=ctx_2 run=run_3\n").unwrap();
        assert_eq!(ws.dispatch_id, "ctx_2");
        assert_eq!(ws.task_id.as_deref(), Some("task_1"));
    }

    #[test]
    fn worker_start_failure_document() {
        let out = r#"{"ok":false,"error":{"failedStage":"terminal"}}"#;
        assert!(parse_worker_start(out).is_err());
        assert!(parse_worker_start("nothing useful").is_err());
    }

    pub(crate) const FAILED_START: &str = "dispatchId=ctx_6d267b89331f taskId=task_0b8419111f7f runId=run_2db018d85a8e state=failed agent=claude mode=terminal terminal=term_375b... workspace=... failedStage=agent_readiness lastError=\"Agent startup blocked: agent-trust-workspace\" residualResources=\"terminal term_375b...\"\nNext: This start created a terminal that never ran the Task. Close it with: orca orchestration worker-release --dispatch ctx_6d267b89331f\n";

    #[test]
    fn failed_start_receipt_keeps_dispatch_and_quoted_error() {
        let ws = parse_worker_start(FAILED_START).unwrap();
        assert_eq!(ws.dispatch_id, "ctx_6d267b89331f");
        assert_eq!(ws.task_id.as_deref(), Some("task_0b8419111f7f"));
        assert_eq!(ws.state.as_deref(), Some("failed"));
        assert_eq!(ws.failed_stage.as_deref(), Some("agent_readiness"));
        assert_eq!(
            ws.last_error.as_deref(),
            Some("Agent startup blocked: agent-trust-workspace")
        );
        assert_eq!(ws.release_dispatch.as_deref(), Some("ctx_6d267b89331f"));
        assert!(ws.reported_failure());
    }

    #[test]
    fn release_hint_for_another_dispatch_is_ignored() {
        let out = "dispatchId=ctx_a state=failed\nNext: orca orchestration worker-release --dispatch ctx_b\n";
        assert_eq!(parse_worker_start(out).unwrap().release_dispatch, None);
    }

    #[test]
    fn receipt_pairs_handle_quotes_and_escapes() {
        let got = receipt_pairs(r#"a=1 b="two words" c="say \"hi\"" bare d= e"#);
        let want = [
            ("a", "1"),
            ("b", "two words"),
            ("c", "say \"hi\""),
            ("d", ""),
        ];
        assert_eq!(
            got,
            want.map(|(k, v)| (k.to_owned(), v.to_owned())).to_vec()
        );
    }

    #[test]
    fn json_failed_start_keeps_dispatch() {
        let out = r#"{"ok":false,"result":{"dispatchId":"ctx_9","taskId":"task_9","state":"failed","failedStage":"agent_readiness","lastError":"blocked","recovery":["orca orchestration worker-release --dispatch ctx_9"]}}"#;
        let ws = parse_worker_start(out).unwrap();
        assert_eq!(ws.dispatch_id, "ctx_9");
        assert_eq!(ws.release_dispatch.as_deref(), Some("ctx_9"));
        assert!(ws.reported_failure());
    }

    fn raw(stdout: &str, stderr: &str) -> RawOutput {
        use std::os::unix::process::ExitStatusExt;
        RawOutput {
            label: "worktree set".into(),
            status: ExitStatus::from_raw(1 << 8),
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    #[test]
    fn failure_message_falls_back_to_stdout() {
        let m = raw(
            r#"{"ok":false,"error":{"code":"not_found","message":"worktree not found"}}"#,
            "",
        )
        .failure_message();
        assert!(m.ends_with(": worktree not found"), "{m}");
        let m = raw(r#"{"ok":false,"error":"bad selector"}"#, "  ").failure_message();
        assert!(m.ends_with(": bad selector"), "{m}");
        let m = raw("plain text failure\n", "").failure_message();
        assert!(m.ends_with(": plain text failure"), "{m}");
        let m = raw("{}", "stderr wins").failure_message();
        assert!(m.ends_with(": stderr wins"), "{m}");
        assert!(raw("", "").failure_message().ends_with(": no error output"));
    }

    #[test]
    fn error_code_reads_orca_error_envelopes() {
        let real = "{\n  \"ok\": false,\n  \"error\": {\n    \"code\": \"selector_not_found\",\n    \"message\": \"selector_not_found\"\n  }\n}\n";
        assert_eq!(error_code(real).as_deref(), Some("selector_not_found"));
        let nested = r#"{"ok":false,"result":{"error":{"code":"runtime_unavailable"}}}"#;
        assert_eq!(error_code(nested).as_deref(), Some("runtime_unavailable"));
        assert_eq!(error_code(r#"{"ok":false,"error":"bad selector"}"#), None);
        assert_eq!(error_code("plain text"), None);

        let e =
            envelope_result(serde_json::json!({"ok":false,"error":{"code":"selector_not_found"}}))
                .unwrap_err();
        assert!(is_selector_not_found(&e));
        assert!(is_selector_not_found(&e.context("outer")));
        assert!(!is_selector_not_found(&anyhow::anyhow!(
            "selector_not_found"
        )));
    }

    #[test]
    fn retry_until_stops_on_success_or_budget() {
        let mut n = 0;
        let v = retry_until(
            Duration::from_secs(5),
            |_| true,
            || {
                n += 1;
                if n < 3 { bail!("not yet") } else { Ok(n) }
            },
        )
        .unwrap();
        assert_eq!(v, 3);
        let t = Instant::now();
        let e =
            retry_until::<()>(Duration::from_millis(300), |_| true, || bail!("never")).unwrap_err();
        assert_eq!(e.to_string(), "never");
        assert!(t.elapsed() < Duration::from_secs(2));

        let mut n = 0;
        let t = Instant::now();
        let e = retry_until::<()>(
            Duration::from_secs(5),
            |_| false,
            || {
                n += 1;
                bail!("fatal")
            },
        )
        .unwrap_err();
        assert_eq!((n, e.to_string().as_str()), (1, "fatal"));
        assert!(t.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn outside_orca_is_the_no_sender_error() {
        let e = envelope_result(serde_json::json!(
            {"ok":false,"error":{"code":"no_active_sender_terminal","message":"x"}}
        ))
        .unwrap_err();
        assert_eq!(failure_code(&e), Some("no_active_sender_terminal"));
    }

    #[test]
    fn run_id_shapes() {
        let v: Value = serde_json::json!({"run": {"id": "run_1", "objective": "x"}});
        assert_eq!(parse_run_id(&v).unwrap(), "run_1");
        let v: Value = serde_json::json!({"runId": "run_2"});
        assert_eq!(parse_run_id(&v).unwrap(), "run_2");
        assert!(parse_run_id(&serde_json::json!({"id": "nope"})).is_err());
    }
}
