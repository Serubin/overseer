//! Global settings: the model and effort each worker role runs on, the review-round cap and the
//! lean worker launch, from `config.toml`.

use std::fmt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use toml_edit::{DocumentMut, Item, Table};

pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// A worker role with its own model setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum ConfigRole {
    #[serde(rename = "planner")]
    Planner,
    #[serde(rename = "builder")]
    Builder,
    #[serde(rename = "reviewer")]
    Reviewer,
    /// Any review after the first on the same approved plan: it judges only the fix.
    #[serde(rename = "re-review")]
    ReReview,
    #[serde(rename = "validator")]
    Validator,
}

impl ConfigRole {
    pub const ALL: [ConfigRole; 5] = [
        ConfigRole::Planner,
        ConfigRole::Builder,
        ConfigRole::Reviewer,
        ConfigRole::ReReview,
        ConfigRole::Validator,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ConfigRole::Planner => "planner",
            ConfigRole::Builder => "builder",
            ConfigRole::Reviewer => "reviewer",
            ConfigRole::ReReview => "re-review",
            ConfigRole::Validator => "validator",
        }
    }

    pub fn parse(s: &str) -> Option<ConfigRole> {
        Self::ALL.into_iter().find(|r| r.as_str() == s)
    }

    fn defaults(self) -> (&'static str, &'static str) {
        match self {
            ConfigRole::Planner => ("claude-opus-5-5", "medium"),
            ConfigRole::Builder => ("claude-sonnet-5-5", "high"),
            ConfigRole::Reviewer => ("claude-opus-5-5", "high"),
            ConfigRole::ReReview => ("claude-sonnet-5-5", "high"),
            ConfigRole::Validator => ("claude-haiku-5-5", "high"),
        }
    }
}

impl fmt::Display for ConfigRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

const COORDINATOR: &str = "coordinator";
const COORDINATOR_KEYS: [(&str, &str); 2] = [
    ("subagent_model", "claude-sonnet-5-5"),
    ("code_review_model", "claude-opus-5-5"),
];
const ROLE_KEYS: [&str; 2] = ["model", "effort"];
const PIPELINE: &str = "pipeline";
const MAX_ROUNDS_KEY: &str = "max_failed_rounds";
/// Failed review or validation verdicts against one approved plan before the task needs the user.
pub const DEFAULT_FAILED_ROUND_CAP: usize = 2;
const MAX_ROUNDS_CEILING: i64 = 20;
const LEAN: &str = "lean";
const LEAN_SCALARS: [&str; 3] = ["enabled", "claude_md", "worker_rules"];
const LEAN_LISTS: [&str; 4] = ["keep_skills", "hide_skills", "deny_tools", "deny_mcp"];
const CLAUDE_MD_MODES: [&str; 2] = ["keep", "exclude"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Default,
    File,
    Flag,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Default => "default",
            Source::File => "file",
            Source::Flag => "flag",
        }
    }
}

/// The model and effort a role starts with, and where each came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Setting {
    pub role: ConfigRole,
    pub model: String,
    pub effort: String,
    pub model_source: Source,
    pub effort_source: Source,
}

impl Setting {
    /// Applies `--model`/`--effort` given on the command line, validated like the file.
    pub fn with_overrides(mut self, model: Option<&str>, effort: Option<&str>) -> Result<Self> {
        if let Some(m) = model {
            check_model(m).context("--model")?;
            self.model = m.to_owned();
            self.model_source = Source::Flag;
        }
        if let Some(e) = effort {
            check_effort(e).context("--effort")?;
            self.effort = e.to_owned();
            self.effort_source = Source::Flag;
        }
        Ok(self)
    }

    pub fn same_as(&self, other: &Setting) -> bool {
        self.model == other.model && self.effort == other.effort
    }

    /// `default`, `file`, `flag`, or `model from file, effort from default` when they differ.
    pub fn source_label(&self) -> String {
        if self.model_source == self.effort_source {
            self.model_source.as_str().to_owned()
        } else {
            format!(
                "model from {}, effort from {}",
                self.model_source.as_str(),
                self.effort_source.as_str()
            )
        }
    }
}

/// `--model`/`--effort` given to the command that starts a worker.
#[derive(Debug, Clone, Default)]
pub struct Overrides {
    pub model: Option<String>,
    pub effort: Option<String>,
}

impl Overrides {
    pub fn is_empty(&self) -> bool {
        self.model.is_none() && self.effort.is_none()
    }

    pub fn apply(&self, s: Setting) -> Result<Setting> {
        s.with_overrides(self.model.as_deref(), self.effort.as_deref())
    }

    /// Checks the values before anything is recorded.
    pub fn validate(&self) -> Result<()> {
        if let Some(m) = &self.model {
            check_model(m).context("--model")?;
        }
        if let Some(e) = &self.effort {
            check_effort(e).context("--effort")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub key: String,
    /// The text form; a list is comma-joined.
    pub value: String,
    pub source: Source,
    /// The items of a list setting, which `--json` prints as an array.
    pub list: Option<Vec<String>>,
}

impl Entry {
    fn scalar(key: String, value: String, source: Source) -> Self {
        Entry {
            key,
            value,
            source,
            list: None,
        }
    }

    fn list(key: String, items: &[String], source: Source) -> Self {
        let value = if items.is_empty() {
            "(none)".to_owned()
        } else {
            items.join(",")
        };
        Entry {
            key,
            value,
            source,
            list: Some(items.to_vec()),
        }
    }
}

impl Serialize for Entry {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("Entry", 3)?;
        st.serialize_field("key", &self.key)?;
        match &self.list {
            Some(items) => st.serialize_field("value", items)?,
            None => st.serialize_field("value", &self.value)?,
        }
        st.serialize_field("source", &self.source)?;
        st.end()
    }
}

/// How the lean launch treats the user's `CLAUDE.md` for a worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeMd {
    Keep,
    Exclude,
}

/// The `[lean]` section: what sr hides from a worker through the task worktree's project
/// settings. See `crate::lean`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lean {
    pub enabled: bool,
    pub claude_md: ClaudeMd,
    /// Path of a file whose text goes into every worker spec; empty when unset.
    pub worker_rules: String,
    pub keep_skills: Vec<String>,
    pub hide_skills: Vec<String>,
    pub deny_tools: Vec<String>,
    pub deny_mcp: Vec<String>,
}

impl Default for Lean {
    fn default() -> Self {
        let own = |a: &[&str]| a.iter().map(|s| (*s).to_owned()).collect();
        Lean {
            enabled: true,
            claude_md: ClaudeMd::Keep,
            worker_rules: String::new(),
            keep_skills: own(&crate::lean::DEFAULT_KEEP_SKILLS),
            hide_skills: Vec::new(),
            deny_tools: own(&crate::lean::DEFAULT_DENY_TOOLS),
            deny_mcp: own(&crate::lean::DEFAULT_DENY_MCP),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub path: PathBuf,
    pub exists: bool,
    roles: Vec<Setting>,
    coordinator: Vec<Entry>,
    max_failed_rounds: (usize, Source),
    pub lean: Lean,
    lean_entries: Vec<Entry>,
}

impl Config {
    pub fn role(&self, r: ConfigRole) -> Setting {
        self.roles
            .iter()
            .find(|s| s.role == r)
            .cloned()
            .expect("every role has a setting")
    }

    pub fn max_failed_rounds(&self) -> usize {
        self.max_failed_rounds.0
    }

    /// Every key with its effective value, roles first, in file order.
    pub fn entries(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        for s in &self.roles {
            out.push(Entry::scalar(
                format!("{}.model", s.role),
                s.model.clone(),
                s.model_source,
            ));
            out.push(Entry::scalar(
                format!("{}.effort", s.role),
                s.effort.clone(),
                s.effort_source,
            ));
        }
        out.extend(self.coordinator.iter().cloned());
        out.push(Entry::scalar(
            format!("{PIPELINE}.{MAX_ROUNDS_KEY}"),
            self.max_failed_rounds.0.to_string(),
            self.max_failed_rounds.1,
        ));
        out.extend(self.lean_entries.iter().cloned());
        out
    }
}

/// `$SR_CONFIG`, else `$XDG_CONFIG_HOME/sr/config.toml` (absolute only), else
/// `~/.config/sr/config.toml`.
pub fn path() -> Result<PathBuf> {
    path_from(|k| std::env::var(k).ok())
}

fn path_from(env: impl Fn(&str) -> Option<String>) -> Result<PathBuf> {
    let get = |k: &str| env(k).filter(|v| !v.is_empty());
    if let Some(p) = get("SR_CONFIG") {
        return Ok(PathBuf::from(p));
    }
    if let Some(x) = get("XDG_CONFIG_HOME").filter(|x| Path::new(x).is_absolute()) {
        return Ok(Path::new(&x).join("sr/config.toml"));
    }
    let home = get("HOME").context("HOME is not set; set SR_CONFIG")?;
    Ok(Path::new(&home).join(".config/sr/config.toml"))
}

pub fn load() -> Result<Config> {
    load_from(&path()?)
}

pub fn load_from(path: &Path) -> Result<Config> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    let doc = match &text {
        Some(t) => parse(path, t)?,
        None => DocumentMut::new(),
    };
    let roles = ConfigRole::ALL
        .iter()
        .map(|&role| {
            let (model, effort) = role.defaults();
            let get = |key: &str, default: &str| match str_at(&doc, role.as_str(), key) {
                Some(v) => (v.to_owned(), Source::File),
                None => (default.to_owned(), Source::Default),
            };
            let (model, model_source) = get("model", model);
            let (effort, effort_source) = get("effort", effort);
            Setting {
                role,
                model,
                effort,
                model_source,
                effort_source,
            }
        })
        .collect();
    let coordinator = COORDINATOR_KEYS
        .iter()
        .map(|(key, default)| {
            let (value, source) = match str_at(&doc, COORDINATOR, key) {
                Some(v) => (v.to_owned(), Source::File),
                None => ((*default).to_owned(), Source::Default),
            };
            Entry::scalar(format!("{COORDINATOR}.{key}"), value, source)
        })
        .collect();
    let max_failed_rounds = match doc
        .get(PIPELINE)
        .and_then(|i| i.as_table_like())
        .and_then(|t| t.get(MAX_ROUNDS_KEY))
        .and_then(Item::as_integer)
    {
        Some(n) => (n as usize, Source::File),
        None => (DEFAULT_FAILED_ROUND_CAP, Source::Default),
    };
    let (lean, lean_entries) = load_lean(&doc);
    Ok(Config {
        path: path.to_owned(),
        exists: text.is_some(),
        roles,
        coordinator,
        max_failed_rounds,
        lean,
        lean_entries,
    })
}

/// The configured failed-round limit. Re-read only when the file's mtime or size changes, so a
/// status listing does not parse the file per task and `sr ui` still sees edits.
pub fn max_failed_rounds() -> Result<usize> {
    use std::sync::Mutex;
    use std::time::SystemTime;
    type Stamp = (PathBuf, Option<(SystemTime, u64)>);
    static CACHE: Mutex<Option<(Stamp, usize)>> = Mutex::new(None);
    let path = path()?;
    let stamp: Stamp = (
        path.clone(),
        std::fs::metadata(&path)
            .ok()
            .and_then(|m| m.modified().ok().map(|t| (t, m.len()))),
    );
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((s, n)) = cache.as_ref()
        && *s == stamp
    {
        return Ok(*n);
    }
    let n = load_from(&path)?.max_failed_rounds();
    *cache = Some((stamp, n));
    Ok(n)
}

/// The `[lean]` settings and one entry per key; `parse` has already checked the types.
fn load_lean(doc: &DocumentMut) -> (Lean, Vec<Entry>) {
    let table = doc.get(LEAN).and_then(|i| i.as_table_like());
    let get = |key: &str| table.and_then(|t| t.get(key));
    let src = |key: &str| {
        if get(key).is_some() {
            Source::File
        } else {
            Source::Default
        }
    };
    let mut lean = Lean::default();
    if let Some(b) = get("enabled").and_then(Item::as_bool) {
        lean.enabled = b;
    }
    if get("claude_md").and_then(Item::as_str) == Some("exclude") {
        lean.claude_md = ClaudeMd::Exclude;
    }
    if let Some(p) = get("worker_rules").and_then(Item::as_str) {
        lean.worker_rules = p.to_owned();
    }
    let list = |key: &str, into: &mut Vec<String>| {
        if let Some(a) = get(key).and_then(Item::as_array) {
            *into = a
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_owned)
                .collect();
        }
    };
    list("keep_skills", &mut lean.keep_skills);
    list("hide_skills", &mut lean.hide_skills);
    list("deny_tools", &mut lean.deny_tools);
    list("deny_mcp", &mut lean.deny_mcp);

    let key = |k: &str| format!("{LEAN}.{k}");
    let claude_md = match lean.claude_md {
        ClaudeMd::Keep => "keep",
        ClaudeMd::Exclude => "exclude",
    };
    let rules = if lean.worker_rules.is_empty() {
        "(none)".to_owned()
    } else {
        lean.worker_rules.clone()
    };
    let entries = vec![
        Entry::scalar(key("enabled"), lean.enabled.to_string(), src("enabled")),
        Entry::scalar(key("claude_md"), claude_md.to_owned(), src("claude_md")),
        Entry::scalar(key("worker_rules"), rules, src("worker_rules")),
        Entry::list(key("keep_skills"), &lean.keep_skills, src("keep_skills")),
        Entry::list(key("hide_skills"), &lean.hide_skills, src("hide_skills")),
        Entry::list(key("deny_tools"), &lean.deny_tools, src("deny_tools")),
        Entry::list(key("deny_mcp"), &lean.deny_mcp, src("deny_mcp")),
    ];
    (lean, entries)
}

/// `~/…` expanded against `$HOME`; any other path as given.
pub fn expand_home(path: &str) -> Result<PathBuf> {
    match path.strip_prefix("~/") {
        Some(rest) => {
            let home = std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .context("HOME is not set, so `~` cannot be expanded")?;
            Ok(Path::new(&home).join(rest))
        }
        None => Ok(PathBuf::from(path)),
    }
}

fn str_at<'a>(doc: &'a DocumentMut, section: &str, key: &str) -> Option<&'a str> {
    doc.get(section)?.as_table_like()?.get(key)?.as_str()
}

/// Parses and validates the whole file; every error names the file and the key.
fn parse(path: &Path, text: &str) -> Result<DocumentMut> {
    let file = path.display();
    let doc: DocumentMut = text
        .parse()
        .map_err(|e| anyhow::anyhow!("{file}: not valid TOML: {e}"))?;
    for (section, item) in doc.iter() {
        if section == PIPELINE {
            check_pipeline(&file.to_string(), item)?;
            continue;
        }
        if section == LEAN {
            check_lean(&file.to_string(), item)?;
            continue;
        }
        let keys: &[&str] = if section == COORDINATOR {
            &["subagent_model", "code_review_model"]
        } else if ConfigRole::parse(section).is_some() {
            &ROLE_KEYS
        } else {
            bail!(
                "{file}: unknown section `{section}`; known: {}, {COORDINATOR}, {PIPELINE}, {LEAN}",
                ConfigRole::ALL.map(ConfigRole::as_str).join(", ")
            );
        };
        let table = item
            .as_table_like()
            .with_context(|| format!("{file}: `{section}` must be a table"))?;
        for (key, value) in table.iter() {
            if !keys.contains(&key) {
                bail!(
                    "{file}: unknown key `{section}.{key}`; known in [{section}]: {}",
                    keys.join(", ")
                );
            }
            let v = value
                .as_str()
                .with_context(|| format!("{file}: `{section}.{key}` must be a string"))?;
            check_value(key, v).with_context(|| format!("{file}: `{section}.{key}`"))?;
        }
    }
    Ok(doc)
}

fn check_pipeline(file: &str, item: &Item) -> Result<()> {
    let table = item
        .as_table_like()
        .with_context(|| format!("{file}: `{PIPELINE}` must be a table"))?;
    for (key, value) in table.iter() {
        if key != MAX_ROUNDS_KEY {
            bail!(
                "{file}: unknown key `{PIPELINE}.{key}`; known in [{PIPELINE}]: {MAX_ROUNDS_KEY}"
            );
        }
        let n = value
            .as_integer()
            .with_context(|| format!("{file}: `{PIPELINE}.{key}` must be an integer"))?;
        check_rounds(n).with_context(|| format!("{file}: `{PIPELINE}.{key}`"))?;
    }
    Ok(())
}

fn check_lean(file: &str, item: &Item) -> Result<()> {
    let table = item
        .as_table_like()
        .with_context(|| format!("{file}: `{LEAN}` must be a table"))?;
    for (key, value) in table.iter() {
        let at = || format!("{file}: `{LEAN}.{key}`");
        match key {
            "enabled" => {
                value
                    .as_bool()
                    .with_context(|| format!("{} must be true or false", at()))?;
            }
            "claude_md" => {
                let v = value
                    .as_str()
                    .with_context(|| format!("{} must be a string", at()))?;
                check_claude_md(v).with_context(at)?;
            }
            "worker_rules" => {
                let v = value
                    .as_str()
                    .with_context(|| format!("{} must be a string", at()))?;
                check_rules_path(v).with_context(at)?;
            }
            "keep_skills" | "hide_skills" | "deny_tools" | "deny_mcp" => {
                let a = value
                    .as_array()
                    .with_context(|| format!("{} must be an array of strings", at()))?;
                for v in a.iter() {
                    let v = v
                        .as_str()
                        .with_context(|| format!("{} must be an array of strings", at()))?;
                    check_lean_item(key, v).with_context(at)?;
                }
            }
            _ => bail!(
                "{file}: unknown key `{LEAN}.{key}`; known in [{LEAN}]: {}",
                LEAN_SCALARS
                    .iter()
                    .chain(&LEAN_LISTS)
                    .copied()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
    Ok(())
}

fn check_claude_md(v: &str) -> Result<()> {
    if !CLAUDE_MD_MODES.contains(&v) {
        bail!(
            "claude_md must be one of {} (got {v:?})",
            CLAUDE_MD_MODES.join(", ")
        );
    }
    Ok(())
}

/// A rules path is empty (unset), absolute, or `~/`-relative.
fn check_rules_path(v: &str) -> Result<()> {
    if !v.is_empty() && !v.starts_with("~/") && !Path::new(v).is_absolute() {
        bail!("{v:?} must be an absolute path or start with ~/");
    }
    Ok(())
}

fn check_lean_item(key: &str, v: &str) -> Result<()> {
    if v.trim().is_empty() || v.chars().any(char::is_control) {
        bail!("{v:?} is not a name");
    }
    if key == "deny_mcp" && !v.starts_with("mcp__") {
        bail!("{v:?} must start with mcp__; core tools go in lean.deny_tools");
    }
    Ok(())
}

fn check_rounds(n: i64) -> Result<()> {
    if !(1..=MAX_ROUNDS_CEILING).contains(&n) {
        bail!("must be a whole number from 1 to {MAX_ROUNDS_CEILING} (got {n})");
    }
    Ok(())
}

fn check_value(key: &str, v: &str) -> Result<()> {
    if key == "effort" {
        check_effort(v)
    } else {
        check_model(v)
    }
}

/// A model id never starts with `-`, so Orca cannot read it as a flag.
pub fn check_model(m: &str) -> Result<()> {
    let mut chars = m.chars();
    let ok = chars.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && chars.all(|c| c.is_ascii_alphanumeric() || "._:/@[]-".contains(c));
    if !ok {
        bail!(
            "{m:?} is not a model id (letters, digits and . _ : / @ [ ] -, starting with a letter or digit)"
        );
    }
    Ok(())
}

pub fn check_effort(e: &str) -> Result<()> {
    if !EFFORTS.contains(&e) {
        bail!("effort must be one of {} (got {e:?})", EFFORTS.join(", "));
    }
    Ok(())
}

/// Every key `sr config set` accepts.
pub fn known_keys() -> Vec<String> {
    let mut keys: Vec<String> = ConfigRole::ALL
        .iter()
        .flat_map(|r| ROLE_KEYS.map(|k| format!("{r}.{k}")))
        .collect();
    keys.extend(COORDINATOR_KEYS.map(|(k, _)| format!("{COORDINATOR}.{k}")));
    keys.push(format!("{PIPELINE}.{MAX_ROUNDS_KEY}"));
    keys.extend(LEAN_SCALARS.map(|k| format!("{LEAN}.{k}")));
    keys
}

/// Sets `key` to `value` in the file at `path`, keeping its comments and other content.
pub fn set(path: &Path, key: &str, value: &str) -> Result<()> {
    if let Some(list) = key.strip_prefix("lean.").filter(|k| LEAN_LISTS.contains(k)) {
        bail!(
            "`{LEAN}.{list}` is a list; edit it by hand in {}",
            path.display()
        );
    }
    if !known_keys().iter().any(|k| k == key) {
        bail!(
            "unknown key `{key}`; known keys: {}",
            known_keys().join(", ")
        );
    }
    let (section, field) = key.split_once('.').expect("known keys are dotted");
    let item = if section == PIPELINE {
        let n: i64 = value
            .parse()
            .with_context(|| format!("`{key}`: {value:?} is not a whole number"))?;
        check_rounds(n).with_context(|| format!("`{key}`"))?;
        toml_edit::value(n)
    } else if section == LEAN {
        match field {
            "enabled" => toml_edit::value(match value {
                "true" => true,
                "false" => false,
                _ => bail!("`{key}`: must be true or false (got {value:?})"),
            }),
            "claude_md" => {
                check_claude_md(value).with_context(|| format!("`{key}`"))?;
                toml_edit::value(value)
            }
            _ => {
                check_rules_path(value).with_context(|| format!("`{key}`"))?;
                toml_edit::value(value)
            }
        }
    } else {
        check_value(field, value).with_context(|| format!("`{key}`"))?;
        toml_edit::value(value)
    };
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let old = match std::fs::read_to_string(&target) {
        Ok(t) => Some(t),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", target.display())),
    };
    let mut doc = match &old {
        Some(t) => parse(path, t).context("fix the file by hand first")?,
        None => DocumentMut::new(),
    };
    if !doc.contains_key(section) {
        doc.insert(section, Item::Table(Table::new()));
    }
    let table = doc[section]
        .as_table_like_mut()
        .with_context(|| format!("{}: `{section}` must be a table", path.display()))?;
    table.insert(field, item);
    let text = doc.to_string();
    parse(path, &text)?;
    write_atomic(&target, &text)
}

fn write_atomic(path: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let dir = path
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)
        .with_context(|| format!("creating a temp file in {}", dir.display()))?;
    tmp.write_all(text.as_bytes())?;
    if let Ok(meta) = std::fs::metadata(path) {
        std::fs::set_permissions(tmp.path(), meta.permissions())?;
    }
    tmp.persist(path)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &tempfile::TempDir, text: &str) -> PathBuf {
        let p = dir.path().join("config.toml");
        std::fs::write(&p, text).unwrap();
        p
    }

    fn err(text: &str) -> String {
        let dir = tempfile::tempdir().unwrap();
        let p = write(&dir, text);
        format!("{:#}", load_from(&p).unwrap_err())
    }

    #[test]
    fn missing_file_means_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let c = load_from(&dir.path().join("none.toml")).unwrap();
        assert!(!c.exists);
        let want = [
            ("planner", "claude-opus-5-5", "medium"),
            ("builder", "claude-sonnet-5-5", "high"),
            ("reviewer", "claude-opus-5-5", "high"),
            ("re-review", "claude-sonnet-5-5", "high"),
            ("validator", "claude-haiku-5-5", "high"),
        ];
        for (role, model, effort) in want {
            let s = c.role(ConfigRole::parse(role).unwrap());
            assert_eq!((s.model.as_str(), s.effort.as_str()), (model, effort));
            assert_eq!(s.source_label(), "default");
        }
        let e = c.entries();
        assert_eq!(e.len(), 20);
        assert!(e.iter().all(|e| e.source == Source::Default));
        assert_eq!(e[10].key, "coordinator.subagent_model");
        assert_eq!(e[10].value, "claude-sonnet-5-5");
        assert_eq!(e[11].value, "claude-opus-5-5");
        assert_eq!(e[12].key, "pipeline.max_failed_rounds");
        assert_eq!(e[12].value, "2");
        assert_eq!(c.max_failed_rounds(), DEFAULT_FAILED_ROUND_CAP);
    }

    #[test]
    fn max_failed_rounds_comes_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(&dir, "[pipeline]\nmax_failed_rounds = 4\n");
        let c = load_from(&p).unwrap();
        assert_eq!(c.max_failed_rounds(), 4);
        let e = c
            .entries()
            .into_iter()
            .find(|e| e.key == "pipeline.max_failed_rounds")
            .unwrap();
        assert_eq!((e.value.as_str(), e.source), ("4", Source::File));
    }

    #[test]
    fn bad_max_failed_rounds_names_the_file_and_key() {
        for text in [
            "[pipeline]\nmax_failed_rounds = 0\n",
            "[pipeline]\nmax_failed_rounds = 21\n",
            "[pipeline]\nmax_failed_rounds = -1\n",
            "[pipeline]\nmax_failed_rounds = \"3\"\n",
            "[pipeline]\nmax_failed_rounds = 2.5\n",
        ] {
            let e = err(text);
            assert!(
                e.contains("config.toml: ") && e.contains("`pipeline.max_failed_rounds`"),
                "{text:?}: {e}"
            );
        }
        let e = err("[pipeline]\nrounds = 2\n");
        assert!(e.contains("unknown key `pipeline.rounds`"), "{e}");
        let e = err("pipeline = 2\n");
        assert!(e.contains("`pipeline` must be a table"), "{e}");
    }

    #[test]
    fn set_writes_max_failed_rounds_as_an_integer() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(&dir, "# keep me\n[builder]\neffort = \"medium\"\n");
        set(&p, "pipeline.max_failed_rounds", "3").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("# keep me"), "{text}");
        assert!(text.contains("max_failed_rounds = 3"), "{text}");
        assert_eq!(load_from(&p).unwrap().max_failed_rounds(), 3);
        for bad in ["0", "abc", "21", "2.5"] {
            let e = format!(
                "{:#}",
                set(&p, "pipeline.max_failed_rounds", bad).unwrap_err()
            );
            assert!(e.contains("`pipeline.max_failed_rounds`"), "{bad}: {e}");
        }
        assert_eq!(load_from(&p).unwrap().max_failed_rounds(), 3);
    }

    #[test]
    fn partial_file_overrides_only_its_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            &dir,
            "# mine\n[builder]\neffort = \"medium\"\n\n[coordinator]\nsubagent_model = \"claude-haiku-5-5\"\n",
        );
        let c = load_from(&p).unwrap();
        let b = c.role(ConfigRole::Builder);
        assert_eq!(
            (b.model.as_str(), b.effort.as_str()),
            ("claude-sonnet-5-5", "medium")
        );
        assert_eq!(b.source_label(), "model from default, effort from file");
        let sub = c
            .entries()
            .into_iter()
            .find(|e| e.key == "coordinator.subagent_model")
            .unwrap();
        assert_eq!(
            (sub.value.as_str(), sub.source),
            ("claude-haiku-5-5", Source::File)
        );
    }

    #[test]
    fn errors_name_the_file_and_the_key() {
        let cases = [
            ("[planner\n", "not valid TOML"),
            ("[plannr]\nmodel = \"x\"\n", "unknown section `plannr`"),
            ("[planner]\nfoo = 1\n", "unknown key `planner.foo`"),
            ("[planner]\nmodel = 1\n", "`planner.model` must be a string"),
            (
                "[builder]\neffort = \"huge\"\n",
                "`builder.effort`: effort must be one of",
            ),
            (
                "[builder]\nmodel = \"--terminal\"\n",
                "`builder.model`: \"--terminal\" is not a model id",
            ),
            (
                "[coordinator]\nmodel = \"x\"\n",
                "unknown key `coordinator.model`",
            ),
            ("planner = \"x\"\n", "`planner` must be a table"),
        ];
        for (text, want) in cases {
            let e = err(text);
            assert!(e.contains("config.toml: "), "{e}");
            assert!(e.contains(want), "{text:?}: {e}");
        }
    }

    #[test]
    fn dotted_and_inline_tables_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            &dir,
            "validator = { model = \"claude-sonnet-5-5\" }\nplanner.effort = \"high\"\n",
        );
        let c = load_from(&p).unwrap();
        assert_eq!(c.role(ConfigRole::Validator).model, "claude-sonnet-5-5");
        assert_eq!(c.role(ConfigRole::Planner).effort, "high");
    }

    #[test]
    fn path_resolution() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(n, _)| *n == k)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        let p = |pairs| path_from(env(pairs)).unwrap();
        assert_eq!(
            p(&[("SR_CONFIG", "/x/c.toml"), ("HOME", "/h")]),
            PathBuf::from("/x/c.toml")
        );
        assert_eq!(
            p(&[("XDG_CONFIG_HOME", "/xdg"), ("HOME", "/h")]),
            PathBuf::from("/xdg/sr/config.toml")
        );
        assert_eq!(
            p(&[
                ("XDG_CONFIG_HOME", "rel"),
                ("SR_CONFIG", ""),
                ("HOME", "/h")
            ]),
            PathBuf::from("/h/.config/sr/config.toml")
        );
        assert!(path_from(env(&[])).is_err());
    }

    #[test]
    fn set_keeps_other_content_and_refuses_bad_input() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(&dir, "# keep me\n[builder]\neffort = \"medium\" # inline\n");
        set(&p, "validator.model", "claude-sonnet-5-5").unwrap();
        set(&p, "builder.model", "claude-opus-5-5").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("# keep me") && text.contains("# inline"),
            "{text}"
        );
        let c = load_from(&p).unwrap();
        assert_eq!(c.role(ConfigRole::Validator).model, "claude-sonnet-5-5");
        assert_eq!(c.role(ConfigRole::Builder).model, "claude-opus-5-5");
        assert_eq!(c.role(ConfigRole::Builder).effort, "medium");

        let e = format!("{:#}", set(&p, "planner.modle", "x").unwrap_err());
        assert!(e.contains("unknown key `planner.modle`"), "{e}");
        let e = format!("{:#}", set(&p, "builder.effort", "huge").unwrap_err());
        assert!(e.contains("`builder.effort`"), "{e}");

        let fresh = dir.path().join("sub/dir/config.toml");
        set(&fresh, "re-review.effort", "max").unwrap();
        assert_eq!(
            load_from(&fresh).unwrap().role(ConfigRole::ReReview).effort,
            "max"
        );

        let bad = write(&dir, "[planner]\nfoo = 1\n");
        let before = std::fs::read_to_string(&bad).unwrap();
        let e = format!("{:#}", set(&bad, "planner.model", "x").unwrap_err());
        assert!(e.contains("planner.foo") && e.contains("by hand"), "{e}");
        assert_eq!(std::fs::read_to_string(&bad).unwrap(), before);
    }

    #[test]
    fn overrides_are_validated_and_sourced() {
        let dir = tempfile::tempdir().unwrap();
        let c = load_from(&dir.path().join("none.toml")).unwrap();
        let s = c
            .role(ConfigRole::Builder)
            .with_overrides(None, Some("max"))
            .unwrap();
        assert_eq!(
            (s.model.as_str(), s.effort.as_str()),
            ("claude-sonnet-5-5", "max")
        );
        assert_eq!(s.source_label(), "model from default, effort from flag");
        assert!(
            c.role(ConfigRole::Builder)
                .with_overrides(Some("-x"), None)
                .is_err()
        );
        assert!(
            c.role(ConfigRole::Builder)
                .with_overrides(None, Some("hi"))
                .is_err()
        );
    }

    fn lean_entry(c: &Config, key: &str) -> Entry {
        c.entries().into_iter().find(|e| e.key == key).unwrap()
    }

    #[test]
    fn lean_defaults_show_every_key_with_its_source() {
        let dir = tempfile::tempdir().unwrap();
        let c = load_from(&dir.path().join("none.toml")).unwrap();
        assert_eq!(c.lean, Lean::default());
        for (key, value) in [
            ("lean.enabled", "true"),
            ("lean.claude_md", "keep"),
            ("lean.worker_rules", "(none)"),
            ("lean.keep_skills", "commit"),
            ("lean.hide_skills", "(none)"),
            ("lean.deny_mcp", "mcp__claude_ai_*"),
        ] {
            let e = lean_entry(&c, key);
            assert_eq!(
                (e.value.as_str(), e.source),
                (value, Source::Default),
                "{key}"
            );
        }
        let tools = lean_entry(&c, "lean.deny_tools");
        assert!(
            tools.value.starts_with("Artifact,ArtifactComments,"),
            "{}",
            tools.value
        );
        let json = serde_json::to_value(&tools).unwrap();
        assert_eq!(json["value"][0], "Artifact");
        let mcp = serde_json::to_value(lean_entry(&c, "lean.deny_mcp")).unwrap();
        assert_eq!(mcp["value"], serde_json::json!(["mcp__claude_ai_*"]));
        let on = serde_json::to_value(lean_entry(&c, "lean.enabled")).unwrap();
        assert_eq!(on["value"], "true");
    }

    #[test]
    fn lean_section_is_read_from_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            &dir,
            "[lean]\nenabled = false\nclaude_md = \"exclude\"\nworker_rules = \"~/rules.md\"\n\
             keep_skills = [\"commit\", \"simplify\"]\nhide_skills = [\"x\"]\n\
             deny_tools = [\"Workflow\"]\ndeny_mcp = []\n",
        );
        let c = load_from(&p).unwrap();
        assert!(!c.lean.enabled);
        assert_eq!(c.lean.claude_md, ClaudeMd::Exclude);
        assert_eq!(c.lean.worker_rules, "~/rules.md");
        assert_eq!(c.lean.keep_skills, ["commit", "simplify"]);
        assert_eq!(c.lean.hide_skills, ["x"]);
        assert_eq!(c.lean.deny_tools, ["Workflow"]);
        assert!(c.lean.deny_mcp.is_empty());
        let e = lean_entry(&c, "lean.deny_mcp");
        assert_eq!((e.value.as_str(), e.source), ("(none)", Source::File));
        assert_eq!(
            serde_json::to_value(&e).unwrap()["value"],
            serde_json::json!([])
        );
    }

    #[test]
    fn lean_errors_name_the_file_and_the_key() {
        let cases = [
            (
                "[lean]\nenabled = \"yes\"\n",
                "`lean.enabled` must be true or false",
            ),
            (
                "[lean]\nclaude_md = \"drop\"\n",
                "`lean.claude_md`: claude_md must be one of",
            ),
            (
                "[lean]\nclaude_md = 1\n",
                "`lean.claude_md` must be a string",
            ),
            (
                "[lean]\nworker_rules = \"rules.md\"\n",
                "`lean.worker_rules`",
            ),
            (
                "[lean]\nkeep_skills = \"commit\"\n",
                "`lean.keep_skills` must be an array",
            ),
            (
                "[lean]\nhide_skills = [1]\n",
                "`lean.hide_skills` must be an array",
            ),
            ("[lean]\ndeny_tools = [\"\"]\n", "`lean.deny_tools`"),
            ("[lean]\ndeny_mcp = [\"Bash\"]\n", "`lean.deny_mcp`"),
            ("[lean]\nlevel = 1\n", "unknown key `lean.level`"),
            ("lean = true\n", "`lean` must be a table"),
        ];
        for (text, want) in cases {
            let e = err(text);
            assert!(e.contains("config.toml: "), "{e}");
            assert!(e.contains(want), "{text:?}: {e}");
        }
    }

    #[test]
    fn set_writes_lean_scalars_and_refuses_lists() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(&dir, "# keep me\n[builder]\neffort = \"medium\"\n");
        set(&p, "lean.enabled", "false").unwrap();
        set(&p, "lean.claude_md", "exclude").unwrap();
        set(&p, "lean.worker_rules", "/abs/rules.md").unwrap();
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(
            text.contains("# keep me") && text.contains("enabled = false"),
            "{text}"
        );
        let c = load_from(&p).unwrap();
        assert!(!c.lean.enabled);
        assert_eq!(c.lean.claude_md, ClaudeMd::Exclude);
        assert_eq!(c.lean.worker_rules, "/abs/rules.md");
        let before = std::fs::read_to_string(&p).unwrap();
        for (key, bad) in [
            ("lean.enabled", "maybe"),
            ("lean.claude_md", "drop"),
            ("lean.worker_rules", "relative.md"),
        ] {
            let e = format!("{:#}", set(&p, key, bad).unwrap_err());
            assert!(e.contains(&format!("`{key}`")), "{key}: {e}");
        }
        for key in [
            "lean.keep_skills",
            "lean.hide_skills",
            "lean.deny_tools",
            "lean.deny_mcp",
        ] {
            let e = format!("{:#}", set(&p, key, "x").unwrap_err());
            assert!(
                e.contains("is a list") && e.contains("by hand"),
                "{key}: {e}"
            );
        }
        assert_eq!(std::fs::read_to_string(&p).unwrap(), before);
    }

    #[test]
    fn claude_md_exclude_without_worker_rules_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(&dir, "[lean]\nclaude_md = \"exclude\"\n");
        let c = load_from(&p).unwrap();
        let e = format!("{:#}", crate::lean::rules(&c.lean).unwrap_err());
        assert!(
            e.contains("lean.claude_md") && e.contains("lean.worker_rules"),
            "{e}"
        );
        let e = err("[lean]\nclaude_md = \"exclude\"\nworker_rules = 3\n");
        assert!(e.contains("`lean.worker_rules` must be a string"), "{e}");
    }
}
