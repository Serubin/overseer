//! Lean worker launch (D-17): project settings written into each task worktree so a worker's
//! first call does not carry tools, skills and connectors it never uses.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use crate::config::{self, ClaudeMd, Lean};
use crate::{git, hook, sha256};

/// Denies every claude.ai connector and nothing else, so user and repo MCP servers survive.
pub const DEFAULT_DENY_MCP: [&str; 1] = ["mcp__claude_ai_*"];
pub const DEFAULT_KEEP_SKILLS: [&str; 1] = ["commit"];
/// Interactive-only and orchestration tools a dispatched worker has no use for.
pub const DEFAULT_DENY_TOOLS: [&str; 21] = [
    "Artifact",
    "ArtifactComments",
    "ArtifactData",
    "AskUserQuestion",
    "EnterPlanMode",
    "ExitPlanMode",
    "EnterWorktree",
    "ExitWorktree",
    "CronCreate",
    "CronDelete",
    "CronList",
    "RemoteTrigger",
    "ScheduleWakeup",
    "PushNotification",
    "DesignSync",
    "SendFeedback",
    "SendToProject",
    "SendToProjectContext",
    "Workflow",
    "NotebookEdit",
    "ListAgents",
];

/// Bundled and synced skill names Claude Code 2.1.330 lists; an override for a name that does
/// not exist is ignored, so drift in this list is harmless.
const BUILTIN_SKILLS: &[&str] = &[
    "code-review",
    "simplify",
    "ship-local",
    "ship",
    "steward",
    "fewer-permission-prompts",
    "loop",
    "schedule",
    "claude-api",
    "workflow-authoring",
    "run",
    "plugin-authoring",
    "init",
    "security-review",
    "update-config",
    "keybindings-help",
    "dataviz",
    "artifact-design",
    "artifact-diagramming",
    "artifact-capabilities",
    "anthropic-skills:artifact-emulator",
    "anthropic-skills:built-in-browser",
    "anthropic-skills:chrome-browser",
    "anthropic-skills:computer-use",
    "anthropic-skills:deep-research",
    "anthropic-skills:docs",
    "anthropic-skills:docx",
    "anthropic-skills:google-workspace",
    "anthropic-skills:import-memory",
    "anthropic-skills:morning",
    "anthropic-skills:pdf",
    "anthropic-skills:pptx",
    "anthropic-skills:skill-creator",
    "anthropic-skills:xlsx",
];

const SETTINGS_FILE: &str = ".claude/settings.local.json";
const EXCLUDE_LINE: &str = "/.claude/settings.local.json";
const MAX_RULES_BYTES: u64 = 32 * 1024;

/// What the lean step did for one dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Off,
    Written,
    Skipped(String),
}

impl Outcome {
    /// The value stored in `attempt.lean`.
    pub fn label(&self) -> &'static str {
        match self {
            Outcome::Off => "off",
            Outcome::Written => "on",
            Outcome::Skipped(_) => "skipped",
        }
    }

    /// What `sr task start` prints after `lean`.
    pub fn line(&self) -> String {
        match self {
            Outcome::Skipped(why) => format!("skipped: {why}"),
            o => o.label().to_owned(),
        }
    }
}

/// The project settings for a worker.
pub fn settings(cfg: &Lean, accounts: &[PathBuf]) -> Value {
    let deny: Vec<&String> = cfg.deny_tools.iter().chain(&cfg.deny_mcp).collect();
    let overrides: serde_json::Map<String, Value> = hidden_skills(cfg, accounts)
        .into_iter()
        .map(|n| (n, json!("off")))
        .collect();
    let mut out = json!({
        "permissions": { "deny": deny },
        "enableWorkflows": false,
        "autoMemoryEnabled": false,
        "includeGitInstructions": false,
        "skillOverrides": overrides,
    });
    if cfg.claude_md == ClaudeMd::Exclude {
        out["claudeMdExcludes"] = json!(claude_md_paths(accounts));
    }
    out
}

/// Every skill name to switch off: the skills found under the accounts, the built-in ones and
/// `hide_skills`, less `keep_skills`.
pub fn hidden_skills(cfg: &Lean, accounts: &[PathBuf]) -> BTreeSet<String> {
    let mut hidden: BTreeSet<String> = accounts.iter().flat_map(|a| discover_skills(a)).collect();
    hidden.extend(BUILTIN_SKILLS.iter().map(|s| (*s).to_owned()));
    hidden.extend(cfg.hide_skills.iter().cloned());
    for keep in &cfg.keep_skills {
        hidden.remove(keep);
    }
    hidden
}

/// Skill names under `<account>/skills/*/SKILL.md`: the frontmatter `name:`, else the directory.
pub fn discover_skills(account: &Path) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(account.join("skills")) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for entry in dir.flatten() {
        let path = entry.path();
        let Ok(text) = std::fs::read_to_string(path.join("SKILL.md")) else {
            continue;
        };
        let dir_name = entry.file_name().to_string_lossy().into_owned();
        names.push(frontmatter_name(&text).unwrap_or(dir_name));
    }
    names.sort();
    names
}

fn frontmatter_name(text: &str) -> Option<String> {
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for line in lines {
        if line.trim() == "---" {
            return None;
        }
        if let Some(v) = line.strip_prefix("name:") {
            let v = v.trim().trim_matches(['"', '\'']);
            return (!v.is_empty()).then(|| v.to_owned());
        }
    }
    None
}

/// `<account>/CLAUDE.md` for each account, as written and with symlinks resolved.
fn claude_md_paths(accounts: &[PathBuf]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |p: PathBuf| {
        let s = p.to_string_lossy().into_owned();
        if !out.contains(&s) {
            out.push(s);
        }
    };
    for dir in accounts {
        let file = dir.join("CLAUDE.md");
        add(file.clone());
        if let Ok(real) = std::fs::canonicalize(&file) {
            add(real);
        }
        if let Ok(real) = std::fs::canonicalize(dir) {
            add(real.join("CLAUDE.md"));
        }
    }
    out
}

/// The Claude config dirs sr knows: `~/.claude`, `$CLAUDE_CONFIG_DIR` and each `~/.claude-*`.
pub fn accounts(home: &Path, config_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut out = vec![home.join(".claude")];
    if let Some(d) = config_dir.filter(|d| d.is_absolute()) {
        out.push(d.to_owned());
    }
    if let Ok(dir) = std::fs::read_dir(home) {
        let mut found: Vec<PathBuf> = dir
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".claude-"))
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        found.sort();
        out.extend(found);
    }
    let mut seen = Vec::new();
    out.retain(|p| {
        let fresh = !seen.contains(p);
        seen.push(p.clone());
        fresh && p.is_dir()
    });
    out
}

pub fn accounts_from_env() -> Vec<PathBuf> {
    let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) else {
        return Vec::new();
    };
    let cfg = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from);
    accounts(Path::new(&home), cfg.as_deref())
}

/// The text of `lean.worker_rules` for a spec. `None` when lean is off or no rules are set;
/// an error when the file cannot be used, or when `claude_md = "exclude"` leaves workers
/// without rules.
pub fn rules(cfg: &Lean) -> Result<Option<String>> {
    if !cfg.enabled {
        return Ok(None);
    }
    let exclude = cfg.claude_md == ClaudeMd::Exclude;
    let missing = || {
        anyhow::anyhow!(
            "lean.claude_md = \"exclude\" hides your CLAUDE.md from workers, so lean.worker_rules \
             must name a readable, non-empty rules file (or run `sr config set lean.claude_md keep`)"
        )
    };
    if cfg.worker_rules.is_empty() {
        return if exclude { Err(missing()) } else { Ok(None) };
    }
    let path = config::expand_home(&cfg.worker_rules).context("lean.worker_rules")?;
    let meta = std::fs::metadata(&path)
        .with_context(|| format!("lean.worker_rules: reading {}", path.display()))?;
    if meta.len() > MAX_RULES_BYTES {
        bail!(
            "lean.worker_rules: {} is {} bytes; keep it under {MAX_RULES_BYTES}",
            path.display(),
            meta.len()
        );
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("lean.worker_rules: reading {}", path.display()))?;
    let text = text.trim();
    if text.is_empty() {
        return if exclude { Err(missing()) } else { Ok(None) };
    }
    Ok(Some(text.to_owned()))
}

/// sr's own settings file in a worktree, as recorded.
#[derive(Debug, Clone)]
pub struct Claim {
    sha256: String,
    created_dir: bool,
}

pub fn claim(conn: &Connection, task_id: i64, worktree: &str) -> Result<Option<Claim>> {
    Ok(conn
        .query_row(
            "SELECT sha256, created_dir FROM lean_file WHERE task_id = ?1 AND worktree = ?2",
            params![task_id, worktree],
            |r| {
                Ok(Claim {
                    sha256: r.get(0)?,
                    created_dir: r.get::<_, i64>(1)? != 0,
                })
            },
        )
        .optional()?)
}

pub fn forget(conn: &Connection, task_id: i64, worktree: &str) -> Result<()> {
    conn.execute(
        "DELETE FROM lean_file WHERE task_id = ?1 AND worktree = ?2",
        params![task_id, worktree],
    )?;
    Ok(())
}

impl Claim {
    /// Whether the ignored `entry` of `git status` is sr's unchanged settings file, or the
    /// `.claude/` that sr created for it and that holds nothing else.
    pub fn owns(&self, wt: &Path, entry: &str) -> bool {
        match entry {
            SETTINGS_FILE => self.unchanged(wt),
            ".claude/" => {
                self.created_dir
                    && self.unchanged(wt)
                    && std::fs::read_dir(wt.join(".claude")).is_ok_and(|d| {
                        let names: Vec<_> = d.flatten().map(|e| e.file_name()).collect();
                        names.len() == 1 && names[0] == "settings.local.json"
                    })
            }
            _ => false,
        }
    }

    fn unchanged(&self, wt: &Path) -> bool {
        let path = wt.join(SETTINGS_FILE);
        std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_file())
            && std::fs::read(&path).is_ok_and(|b| sha256::hex(&b) == self.sha256)
    }
}

/// What the build environment (`CARGO_TARGET_DIR`, the sccache variables) did for one dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvOutcome {
    /// There was nothing to deliver.
    Nothing,
    Written,
    Skipped(String),
}

/// Writes the lean settings into `worktree`, or says why it did not. It never fails a start:
/// a file that is not sr's, or one git tracks, is left exactly as it is.
pub fn prepare(
    worktree: &Path,
    cfg: &Lean,
    accounts: &[PathBuf],
    conn: &Connection,
    task_id: i64,
) -> Outcome {
    prepare_with_env(worktree, cfg, accounts, conn, task_id, &[], None).0
}

/// [`prepare`], also delivering `env` through the settings file's `env` object and the worker
/// hooks (`hooks` is the quoted sr path, see [`hook::sr_path`]) through its `hooks` object.
/// With lean off, the file holds only `env` and `hooks`; the lean outcome stays `Off`. With
/// lean off, no `env` and no hooks, a file sr wrote earlier is emptied so it cannot keep stale
/// variables or a gate that is now off.
pub fn prepare_with_env(
    worktree: &Path,
    cfg: &Lean,
    accounts: &[PathBuf],
    conn: &Connection,
    task_id: i64,
    env: &[(String, String)],
    hooks: Option<&str>,
) -> (Outcome, EnvOutcome, hook::Outcome) {
    if !cfg.enabled
        && env.is_empty()
        && hooks.is_none()
        && !matches!(
            claim(conn, task_id, &worktree.to_string_lossy()),
            Ok(Some(_))
        )
    {
        return (Outcome::Off, EnvOutcome::Nothing, hook::Outcome::Off);
    }
    let mut value = if cfg.enabled {
        settings(cfg, accounts)
    } else {
        json!({})
    };
    if !env.is_empty() {
        let vars: serde_json::Map<String, Value> =
            env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
        value["env"] = Value::Object(vars);
    }
    if let Some(cmd) = hooks {
        value["hooks"] = hook::settings(cmd);
    }
    let skipped = |why: String| {
        let lean = if cfg.enabled {
            Outcome::Skipped(why.clone())
        } else {
            Outcome::Off
        };
        let env_out = if env.is_empty() {
            EnvOutcome::Nothing
        } else {
            EnvOutcome::Skipped(why.clone())
        };
        let hooks_out = if hooks.is_some() {
            hook::Outcome::Skipped(why)
        } else {
            hook::Outcome::Off
        };
        (lean, env_out, hooks_out)
    };
    match write(worktree, &value, conn, task_id) {
        Ok(Some(why)) => skipped(why),
        Ok(None) => (
            if cfg.enabled {
                Outcome::Written
            } else {
                Outcome::Off
            },
            if env.is_empty() {
                EnvOutcome::Nothing
            } else {
                EnvOutcome::Written
            },
            if hooks.is_some() {
                hook::Outcome::Written
            } else {
                hook::Outcome::Off
            },
        ),
        Err(e) => skipped(format!("{e:#}")),
    }
}

/// Writes `value` as the settings file. `Ok(Some(why))` for a deliberate skip.
fn write(wt: &Path, value: &Value, conn: &Connection, task_id: i64) -> Result<Option<String>> {
    let key = wt.to_string_lossy().into_owned();
    if !git::run(wt, &["ls-files", "--", SETTINGS_FILE])?.is_empty() {
        return Ok(Some(format!("{SETTINGS_FILE} is tracked in the repo")));
    }
    let dir = wt.join(".claude");
    let file = wt.join(SETTINGS_FILE);
    let recorded = claim(conn, task_id, &key)?;
    let had_dir = match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => true,
        Ok(_) => return Ok(Some(".claude is not a plain directory".to_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).context("checking .claude"),
    };
    match std::fs::symlink_metadata(&file) {
        Ok(m) => {
            let ours = m.is_file()
                && recorded
                    .as_ref()
                    .zip(std::fs::read(&file).ok())
                    .is_some_and(|(c, b)| sha256::hex(&b) == c.sha256);
            if !ours {
                return Ok(Some(format!(
                    "{SETTINGS_FILE} exists and is not the file sr wrote"
                )));
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).context("checking the settings file"),
    }

    ensure_ignored(wt)?;

    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    let created_dir = if had_dir {
        recorded.as_ref().is_some_and(|c| c.created_dir)
    } else {
        std::fs::create_dir(&dir).with_context(|| format!("creating {}", dir.display()))?;
        true
    };
    write_atomic(&file, &text)?;
    conn.execute(
        "INSERT INTO lean_file(task_id, worktree, path, sha256, created_dir)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(task_id, worktree) DO UPDATE SET
             path = excluded.path, sha256 = excluded.sha256,
             created_dir = excluded.created_dir,
             written_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
        params![
            task_id,
            key,
            file.to_string_lossy(),
            sha256::hex(text.as_bytes()),
            created_dir as i64
        ],
    )?;
    Ok(None)
}

/// Makes git ignore the settings file, appending to the repo's `info/exclude` when nothing
/// else does. Repo-local metadata only; never global config.
fn ensure_ignored(wt: &Path) -> Result<()> {
    let (ignored, _) = git::run_status(wt, &["check-ignore", "-q", "--", SETTINGS_FILE])?;
    if ignored {
        return Ok(());
    }
    let common = git::run(
        wt,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let exclude = Path::new(&common).join("info/exclude");
    let old = match std::fs::read_to_string(&exclude) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", exclude.display())),
    };
    if old.lines().any(|l| l.trim() == EXCLUDE_LINE) {
        return Ok(());
    }
    if let Some(dir) = exclude.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let sep = if old.is_empty() || old.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    std::fs::write(&exclude, format!("{old}{sep}{EXCLUDE_LINE}\n"))
        .with_context(|| format!("writing {}", exclude.display()))
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().context("settings path has no parent")?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("creating a temp file in {}", dir.display()))?;
    tmp.write_all(text.as_bytes())?;
    tmp.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git_in(dir: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        git_in(dir.path(), &["init", "-q", "-b", "main"]);
        // The user's own global ignore must not decide what these tests see.
        git_in(dir.path(), &["config", "core.excludesFile", "/dev/null"]);
        std::fs::write(dir.path().join("a"), "x").unwrap();
        git_in(dir.path(), &["add", "a"]);
        git_in(dir.path(), &["commit", "-q", "-m", "one"]);
        dir
    }

    fn conn() -> Connection {
        let conn = crate::db::open_memory().unwrap();
        conn.execute(
            "INSERT INTO repo(path, default_base) VALUES ('/r', 'main')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO task(workspace_id, title, kind) VALUES (1, 't', 'misc')",
            [],
        )
        .unwrap();
        conn
    }

    fn deny(v: &Value) -> Vec<String> {
        v["permissions"]["deny"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap().to_owned())
            .collect()
    }

    #[test]
    fn default_denies_only_the_claude_ai_connectors() {
        let d = deny(&settings(&Lean::default(), &[]));
        let mcp: Vec<_> = d.iter().filter(|s| s.starts_with("mcp__")).collect();
        assert_eq!(mcp, ["mcp__claude_ai_*"]);
        assert!(!d.contains(&"mcp__*".to_owned()));
        for t in ["AskUserQuestion", "Artifact", "Workflow", "ListAgents"] {
            assert!(d.contains(&t.to_owned()), "{t}");
        }
        for t in ["Bash", "Read", "Edit", "Skill", "Agent", "ToolSearch"] {
            assert!(!d.contains(&t.to_owned()), "{t} must stay");
        }
    }

    #[test]
    fn an_empty_deny_mcp_denies_no_mcp() {
        let cfg = Lean {
            deny_mcp: vec![],
            ..Lean::default()
        };
        let d = deny(&settings(&cfg, &[]));
        assert!(d.iter().all(|s| !s.starts_with("mcp__")), "{d:?}");
    }

    #[test]
    fn deny_mcp_entries_need_the_mcp_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.toml");
        std::fs::write(&p, "[lean]\ndeny_mcp = [\"Bash\"]\n").unwrap();
        let e = format!("{:#}", config::load_from(&p).unwrap_err());
        assert!(e.contains("`lean.deny_mcp`") && e.contains("mcp__"), "{e}");
        std::fs::write(&p, "[lean]\ndeny_mcp = [\"mcp__whole-foods__*\"]\n").unwrap();
        let c = config::load_from(&p).unwrap();
        assert_eq!(c.lean.deny_mcp, ["mcp__whole-foods__*"]);
    }

    #[test]
    fn deny_tools_replaces_the_default() {
        let cfg = Lean {
            deny_tools: vec!["Workflow".into()],
            ..Lean::default()
        };
        assert_eq!(deny(&settings(&cfg, &[])), ["Workflow", "mcp__claude_ai_*"]);
    }

    #[test]
    fn json_shape_for_the_default_config() {
        let v = settings(&Lean::default(), &[]);
        assert_eq!(v["enableWorkflows"], false);
        assert_eq!(v["autoMemoryEnabled"], false);
        assert_eq!(v["includeGitInstructions"], false);
        assert!(v.get("claudeMdExcludes").is_none());
        let skills = v["skillOverrides"].as_object().unwrap();
        assert_eq!(skills["code-review"], "off");
        assert!(!skills.contains_key("commit"));
    }

    #[test]
    fn keep_and_hide_skills_adjust_the_list() {
        let cfg = Lean {
            keep_skills: vec!["commit".into(), "simplify".into()],
            hide_skills: vec!["my-extra".into(), "commit".into()],
            ..Lean::default()
        };
        let hidden = hidden_skills(&cfg, &[]);
        assert!(hidden.contains("my-extra"));
        assert!(!hidden.contains("simplify"));
        assert!(!hidden.contains("commit"), "keep wins over hide");
        assert!(hidden.contains("code-review"));
    }

    #[test]
    fn skills_are_discovered_by_frontmatter_name_then_directory() {
        let dir = tempfile::tempdir().unwrap();
        let skills = dir.path().join("skills");
        for (d, body) in [
            ("one", "---\nname: renamed\ndescription: x\n---\nbody"),
            ("two", "no frontmatter"),
            ("three", "---\ndescription: x\n---\n"),
            ("four", "---\nname: \"quoted\"\n---\n"),
        ] {
            std::fs::create_dir_all(skills.join(d)).unwrap();
            std::fs::write(skills.join(d).join("SKILL.md"), body).unwrap();
        }
        std::fs::create_dir_all(skills.join("not-a-skill")).unwrap();
        let mut got = discover_skills(dir.path());
        got.sort();
        assert_eq!(got, ["quoted", "renamed", "three", "two"]);
        assert!(discover_skills(&dir.path().join("none")).is_empty());
        let cfg = Lean::default();
        let hidden = hidden_skills(&cfg, &[dir.path().to_owned()]);
        assert!(hidden.contains("renamed") && hidden.contains("two"));
    }

    #[test]
    fn exclude_lists_both_spellings_of_a_symlinked_account() {
        let dir = tempfile::tempdir().unwrap();
        let real = std::fs::canonicalize(dir.path()).unwrap();
        let shared = real.join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(shared.join("CLAUDE.md"), "rules").unwrap();
        let personal = real.join(".claude-personal");
        std::os::unix::fs::symlink(&shared, &personal).unwrap();
        let cfg = Lean {
            claude_md: ClaudeMd::Exclude,
            worker_rules: "/x".into(),
            ..Lean::default()
        };
        let v = settings(&cfg, &[personal.clone(), shared.clone()]);
        let got: Vec<&str> = v["claudeMdExcludes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect();
        assert_eq!(
            got,
            [
                personal.join("CLAUDE.md").to_str().unwrap(),
                shared.join("CLAUDE.md").to_str().unwrap(),
            ]
        );
    }

    #[test]
    fn accounts_are_the_home_dirs_sr_knows() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        for d in [".claude", ".claude-work", ".claude-personal", ".other"] {
            std::fs::create_dir(home.join(d)).unwrap();
        }
        std::fs::write(home.join(".claude-file"), "x").unwrap();
        let got = accounts(home, Some(&home.join(".claude-work")));
        assert_eq!(
            got,
            [
                home.join(".claude"),
                home.join(".claude-work"),
                home.join(".claude-personal")
            ]
        );
    }

    #[test]
    fn rules_need_a_readable_file_only_when_claude_md_is_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rules.md");
        let mut cfg = Lean::default();
        assert_eq!(rules(&cfg).unwrap(), None);
        cfg.claude_md = ClaudeMd::Exclude;
        let e = format!("{:#}", rules(&cfg).unwrap_err());
        assert!(
            e.contains("lean.claude_md") && e.contains("lean.worker_rules"),
            "{e}"
        );
        cfg.worker_rules = file.to_string_lossy().into_owned();
        let e = format!("{:#}", rules(&cfg).unwrap_err());
        assert!(e.contains("lean.worker_rules"), "{e}");
        std::fs::write(&file, "  \n").unwrap();
        assert!(rules(&cfg).is_err(), "an empty file is no rules");
        std::fs::write(&file, "no trailers\n").unwrap();
        assert_eq!(rules(&cfg).unwrap().as_deref(), Some("no trailers"));
        cfg.enabled = false;
        assert_eq!(rules(&cfg).unwrap(), None);
    }

    #[test]
    fn prepare_writes_its_file_and_rewrites_it() {
        let repo = repo();
        let c = conn();
        let cfg = Lean::default();
        let wt = repo.path();
        assert_eq!(prepare(wt, &cfg, &[], &c, 1), Outcome::Written);
        let file = wt.join(SETTINGS_FILE);
        let first = std::fs::read(&file).unwrap();
        let v: Value = serde_json::from_slice(&first).unwrap();
        assert_eq!(v["enableWorkflows"], false);
        let claim = claim(&c, 1, &wt.to_string_lossy()).unwrap().unwrap();
        assert_eq!(claim.sha256, sha256::hex(&first));
        assert!(claim.created_dir);

        let cfg2 = Lean {
            deny_tools: vec!["Workflow".into()],
            ..Lean::default()
        };
        assert_eq!(prepare(wt, &cfg2, &[], &c, 1), Outcome::Written);
        let second = std::fs::read(&file).unwrap();
        assert_ne!(first, second);
        let claim = super::claim(&c, 1, &wt.to_string_lossy()).unwrap().unwrap();
        assert_eq!(claim.sha256, sha256::hex(&second));
        assert!(claim.created_dir, "the row keeps who made the directory");
        assert!(git_in(wt, &["status", "--porcelain"]).is_empty());
    }

    #[test]
    fn prepare_off_writes_nothing() {
        let repo = repo();
        let c = conn();
        let cfg = Lean {
            enabled: false,
            ..Lean::default()
        };
        assert_eq!(prepare(repo.path(), &cfg, &[], &c, 1), Outcome::Off);
        assert!(!repo.path().join(".claude").exists());
        assert!(
            claim(&c, 1, &repo.path().to_string_lossy())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn prepare_leaves_foreign_edited_and_tracked_files_alone() {
        let c = conn();
        let cfg = Lean::default();

        let foreign = repo();
        let f = foreign.path().join(SETTINGS_FILE);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "{\"mine\": true}\n").unwrap();
        let out = prepare(foreign.path(), &cfg, &[], &c, 1);
        assert!(
            matches!(&out, Outcome::Skipped(w) if w.contains("not the file sr wrote")),
            "{out:?}"
        );
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "{\"mine\": true}\n");

        let edited = repo();
        assert_eq!(prepare(edited.path(), &cfg, &[], &c, 1), Outcome::Written);
        let f = edited.path().join(SETTINGS_FILE);
        std::fs::write(&f, "{\"edited\": 1}\n").unwrap();
        let out = prepare(edited.path(), &cfg, &[], &c, 1);
        assert!(matches!(out, Outcome::Skipped(_)), "{out:?}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "{\"edited\": 1}\n");

        let tracked = repo();
        let f = tracked.path().join(SETTINGS_FILE);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "{}\n").unwrap();
        git_in(tracked.path(), &["add", "-f", SETTINGS_FILE]);
        git_in(tracked.path(), &["commit", "-q", "-m", "track"]);
        let out = prepare(tracked.path(), &cfg, &[], &c, 1);
        assert!(
            matches!(&out, Outcome::Skipped(w) if w.contains("tracked")),
            "{out:?}"
        );
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "{}\n");
    }

    const SR: &str = "'/opt/sr'";

    fn with_hooks(wt: &Path, cfg: &Lean, c: &Connection) -> (Outcome, hook::Outcome) {
        let (lean, _, hooks) = prepare_with_env(wt, cfg, &[], c, 1, &[], Some(SR));
        (lean, hooks)
    }

    #[test]
    fn hooks_register_commands_that_cannot_block_by_exit_code() {
        let repo = repo();
        let c = conn();
        let (lean, hooks) = with_hooks(repo.path(), &Lean::default(), &c);
        assert_eq!((lean, hooks), (Outcome::Written, hook::Outcome::Written));
        let v: Value =
            serde_json::from_slice(&std::fs::read(repo.path().join(SETTINGS_FILE)).unwrap())
                .unwrap();
        let stop = &v["hooks"]["Stop"];
        assert_eq!(stop.as_array().unwrap().len(), 1);
        let h = &stop[0]["hooks"][0];
        assert_eq!(h["type"], "command");
        assert_eq!(h["command"], format!("{SR} worker-hook stop || true"));
        assert_eq!(h["timeout"], 30);
        let start = &v["hooks"]["SessionStart"][0];
        assert_eq!(start["matcher"], "compact");
        assert_eq!(
            start["hooks"][0]["command"],
            format!("{SR} worker-hook session-start || true")
        );
        assert_eq!(v["enableWorkflows"], false, "lean content stays");
    }

    #[test]
    fn an_old_stop_only_file_is_rewritten_with_both_hooks() {
        let repo = repo();
        let c = conn();
        let old = json!({ "hooks": { "Stop": [{ "hooks": [{
            "type": "command",
            "command": format!("{SR} worker-hook stop || true"),
            "timeout": 30,
        }] }] } });
        assert_eq!(write(repo.path(), &old, &c, 1).unwrap(), None);
        let (_, hooks) = with_hooks(repo.path(), &Lean::default(), &c);
        assert_eq!(hooks, hook::Outcome::Written);
        let v: Value =
            serde_json::from_slice(&std::fs::read(repo.path().join(SETTINGS_FILE)).unwrap())
                .unwrap();
        assert_eq!(v["hooks"]["SessionStart"][0]["matcher"], "compact");
        assert!(v["hooks"]["Stop"][0]["hooks"][0]["command"].is_string());
        assert_eq!(v["hooks"]["PreToolUse"][0]["matcher"], "Bash");
        assert_eq!(
            v["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
            format!("{SR} worker-hook pre-tool || true")
        );
        for event in ["PostToolUse", "PostToolUseFailure"] {
            assert_eq!(
                v["hooks"][event][0]["hooks"][0]["command"],
                format!("{SR} worker-hook post-tool || true"),
                "{event}"
            );
        }
    }

    #[test]
    fn lean_off_with_hooks_on_writes_only_the_hooks() {
        let repo = repo();
        let c = conn();
        let cfg = Lean {
            enabled: false,
            ..Lean::default()
        };
        let (lean, hooks) = with_hooks(repo.path(), &cfg, &c);
        assert_eq!((lean, hooks), (Outcome::Off, hook::Outcome::Written));
        let v: Value =
            serde_json::from_slice(&std::fs::read(repo.path().join(SETTINGS_FILE)).unwrap())
                .unwrap();
        assert_eq!(v.as_object().unwrap().keys().collect::<Vec<_>>(), ["hooks"]);
    }

    #[test]
    fn hooks_off_writes_no_hooks_key_and_empties_an_old_one() {
        let repo = repo();
        let c = conn();
        let cfg = Lean::default();
        with_hooks(repo.path(), &cfg, &c);
        let (_, _, hooks) = prepare_with_env(repo.path(), &cfg, &[], &c, 1, &[], None);
        assert_eq!(hooks, hook::Outcome::Off);
        let v: Value =
            serde_json::from_slice(&std::fs::read(repo.path().join(SETTINGS_FILE)).unwrap())
                .unwrap();
        assert!(v.get("hooks").is_none(), "{v}");

        let off = Lean {
            enabled: false,
            ..Lean::default()
        };
        with_hooks(repo.path(), &off, &c);
        let (lean, _, hooks) = prepare_with_env(repo.path(), &off, &[], &c, 1, &[], None);
        assert_eq!((lean, hooks), (Outcome::Off, hook::Outcome::Off));
        let v: Value =
            serde_json::from_slice(&std::fs::read(repo.path().join(SETTINGS_FILE)).unwrap())
                .unwrap();
        assert_eq!(v, json!({}), "a gate that is now off leaves nothing behind");
    }

    #[test]
    fn hooks_with_nothing_else_on_leave_no_file_when_off() {
        let repo = repo();
        let off = Lean {
            enabled: false,
            ..Lean::default()
        };
        let (lean, env, hooks) = prepare_with_env(repo.path(), &off, &[], &conn(), 1, &[], None);
        assert_eq!(
            (lean, env, hooks),
            (Outcome::Off, EnvOutcome::Nothing, hook::Outcome::Off)
        );
        assert!(!repo.path().join(".claude").exists());
    }

    #[test]
    fn hooks_are_skipped_for_tracked_foreign_and_symlinked_files() {
        let c = conn();
        let cfg = Lean::default();

        let tracked = repo();
        let f = tracked.path().join(SETTINGS_FILE);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "{}\n").unwrap();
        git_in(tracked.path(), &["add", "-f", SETTINGS_FILE]);
        git_in(tracked.path(), &["commit", "-q", "-m", "track"]);
        let (_, hooks) = with_hooks(tracked.path(), &cfg, &c);
        assert!(
            matches!(&hooks, hook::Outcome::Skipped(w) if w.contains("tracked")),
            "{hooks:?}"
        );

        let foreign = repo();
        let f = foreign.path().join(SETTINGS_FILE);
        std::fs::create_dir_all(f.parent().unwrap()).unwrap();
        std::fs::write(&f, "{\"mine\": true}\n").unwrap();
        let off = Lean {
            enabled: false,
            ..Lean::default()
        };
        let (lean, hooks) = with_hooks(foreign.path(), &off, &c);
        assert_eq!(
            lean,
            Outcome::Off,
            "lean was never on, so it has nothing to skip"
        );
        assert!(
            matches!(&hooks, hook::Outcome::Skipped(w) if w.contains("not the file sr wrote")),
            "{hooks:?}"
        );
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "{\"mine\": true}\n");

        let linked = repo();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), linked.path().join(".claude")).unwrap();
        let (_, hooks) = with_hooks(linked.path(), &cfg, &c);
        assert!(matches!(hooks, hook::Outcome::Skipped(_)), "{hooks:?}");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn prepare_does_not_follow_a_claude_symlink() {
        let repo = repo();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), repo.path().join(".claude")).unwrap();
        let out = prepare(repo.path(), &Lean::default(), &[], &conn(), 1);
        assert!(matches!(out, Outcome::Skipped(_)), "{out:?}");
        assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    }

    #[test]
    fn info_exclude_is_appended_once_and_only_when_needed() {
        let repo = repo();
        let c = conn();
        let exclude = repo.path().join(".git/info/exclude");
        let cfg = Lean::default();

        assert_eq!(prepare(repo.path(), &cfg, &[], &c, 1), Outcome::Written);
        assert_eq!(prepare(repo.path(), &cfg, &[], &c, 1), Outcome::Written);
        let text = std::fs::read_to_string(&exclude).unwrap();
        assert_eq!(text.matches(EXCLUDE_LINE).count(), 1, "{text}");

        let ignoring = repo_ignoring_claude();
        assert_eq!(prepare(ignoring.path(), &cfg, &[], &c, 1), Outcome::Written);
        let text =
            std::fs::read_to_string(ignoring.path().join(".git/info/exclude")).unwrap_or_default();
        assert!(!text.contains(EXCLUDE_LINE), "already ignored: {text}");
    }

    fn repo_ignoring_claude() -> tempfile::TempDir {
        let dir = repo();
        std::fs::write(dir.path().join(".gitignore"), ".claude/\n").unwrap();
        git_in(dir.path(), &["add", ".gitignore"]);
        git_in(dir.path(), &["commit", "-q", "-m", "ignore"]);
        dir
    }

    #[test]
    fn a_linked_worktree_ignores_the_file() {
        let repo = repo();
        let linked = repo.path().join("linked");
        git_in(
            repo.path(),
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "sr/t-1",
                linked.to_str().unwrap(),
            ],
        );
        let c = conn();
        assert_eq!(
            prepare(&linked, &Lean::default(), &[], &c, 1),
            Outcome::Written
        );
        assert!(linked.join(SETTINGS_FILE).is_file());
        assert!(git_in(&linked, &["status", "--porcelain"]).is_empty());
        let (ignored, _) =
            git::run_status(&linked, &["check-ignore", "-q", SETTINGS_FILE]).unwrap();
        assert!(ignored);
    }

    #[test]
    fn a_claim_owns_only_its_unchanged_file() {
        let repo = repo();
        let c = conn();
        let wt = repo.path();
        assert_eq!(prepare(wt, &Lean::default(), &[], &c, 1), Outcome::Written);
        let claim = claim(&c, 1, &wt.to_string_lossy()).unwrap().unwrap();
        assert!(claim.owns(wt, SETTINGS_FILE));
        assert!(claim.owns(wt, ".claude/"));
        assert!(!claim.owns(wt, ".claude/other"));
        std::fs::write(wt.join(".claude/other"), "x").unwrap();
        assert!(!claim.owns(wt, ".claude/"), "another file in the dir");
        std::fs::write(wt.join(SETTINGS_FILE), "{}").unwrap();
        assert!(!claim.owns(wt, SETTINGS_FILE), "edited");
    }
}
