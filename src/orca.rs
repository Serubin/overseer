//! Thin wrapper over the `orca` CLI. The binary comes from `$SR_ORCA` so tests can fake it.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Orca {
    bin: PathBuf,
}

impl Orca {
    pub fn from_env() -> Self {
        let bin = std::env::var_os("SR_ORCA").map_or_else(|| PathBuf::from("orca"), PathBuf::from);
        Orca { bin }
    }

    /// Runs `orca <args>` and returns stdout; a non-zero exit is an error carrying stderr.
    pub fn run<I, S>(&self, args: I) -> Result<String>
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
        let out = Command::new(&self.bin)
            .args(&args)
            .output()
            .with_context(|| format!("running {} {label}", self.bin.display()))?;
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!(
                "orca {label} failed ({}): {}{}",
                out.status,
                stderr.trim(),
                failed_stage(&stdout)
                    .map(|s| format!(" [failedStage={s}]"))
                    .unwrap_or_default()
            );
        }
        Ok(stdout)
    }

    /// Runs a `--json` command that prints exactly one envelope and returns its `result`.
    pub fn json<I, S>(&self, args: I) -> Result<Value>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let out = self.run(args)?;
        let docs = json_stream(&out)?;
        let doc = docs.into_iter().next().context("orca printed no JSON")?;
        envelope_result(doc)
    }
}

fn envelope_result(doc: Value) -> Result<Value> {
    if doc.get("ok").and_then(Value::as_bool) == Some(false) {
        bail!("orca reported failure: {}", compact(&doc));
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
    let docs = json_stream(stdout).ok()?;
    docs.iter()
        .find_map(|d| find_key(d, "failedStage")?.as_str().map(str::to_owned))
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerStart {
    pub dispatch_id: String,
    pub task_id: Option<String>,
}

/// Parses `worker-start` output: a stream of JSON documents, or `key=value` text without `--json`.
pub fn parse_worker_start(stdout: &str) -> Result<WorkerStart> {
    if let Ok(docs) = json_stream(stdout)
        && !docs.is_empty()
    {
        if let Some(bad) = docs
            .iter()
            .find(|d| d.get("ok").and_then(Value::as_bool) == Some(false))
        {
            bail!("worker-start reported failure: {}", compact(bad));
        }
        if let Some(dispatch_id) = find_str(&docs, &["dispatchId", "dispatch_id"], "ctx_") {
            let task_id = find_str(&docs, &["taskId", "task_id"], "task_");
            return Ok(WorkerStart {
                dispatch_id,
                task_id,
            });
        }
    }
    let mut dispatch_id = None;
    let mut task_id = None;
    for tok in stdout.split_whitespace() {
        if let Some((k, v)) = tok.split_once('=') {
            match k {
                "dispatchId" | "dispatch_id" | "dispatch" => dispatch_id = Some(v.to_owned()),
                "taskId" | "task_id" | "task" => task_id = Some(v.to_owned()),
                _ => {}
            }
        }
    }
    match dispatch_id {
        Some(d) if d.starts_with("ctx_") => Ok(WorkerStart {
            dispatch_id: d,
            task_id,
        }),
        _ => bail!(
            "could not find a dispatch id in worker-start output: {}",
            stdout.trim()
        ),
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

    #[test]
    fn run_id_shapes() {
        let v: Value = serde_json::json!({"run": {"id": "run_1", "objective": "x"}});
        assert_eq!(parse_run_id(&v).unwrap(), "run_1");
        let v: Value = serde_json::json!({"runId": "run_2"});
        assert_eq!(parse_run_id(&v).unwrap(), "run_2");
        assert!(parse_run_id(&serde_json::json!({"id": "nope"})).is_err());
    }
}
