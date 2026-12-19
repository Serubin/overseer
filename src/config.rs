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
    /// Rules on each failed validation step: real, not real or unsure (D-26).
    #[serde(rename = "adjudicator")]
    Adjudicator,
    /// Reviews a plan before the user sees it, and re-reviews each revision (D-33).
    #[serde(rename = "plan-reviewer")]
    PlanReviewer,
    /// Picks retry, replan or ask the user at the failed-round limit (D-36).
    #[serde(rename = "round-decider")]
    RoundDecider,
    /// Checks a result against its design, per task and for the whole design (D-37).
    #[serde(rename = "design-checker")]
    DesignChecker,
}

impl ConfigRole {
    pub const ALL: [ConfigRole; 9] = [
        ConfigRole::Planner,
        ConfigRole::Builder,
        ConfigRole::Reviewer,
        ConfigRole::ReReview,
        ConfigRole::Validator,
        ConfigRole::Adjudicator,
        ConfigRole::PlanReviewer,
        ConfigRole::RoundDecider,
        ConfigRole::DesignChecker,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ConfigRole::Planner => "planner",
            ConfigRole::Builder => "builder",
            ConfigRole::Reviewer => "reviewer",
            ConfigRole::ReReview => "re-review",
            ConfigRole::Validator => "validator",
            ConfigRole::Adjudicator => "adjudicator",
            ConfigRole::PlanReviewer => "plan-reviewer",
            ConfigRole::RoundDecider => "round-decider",
            ConfigRole::DesignChecker => "design-checker",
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
            ConfigRole::Adjudicator => ("claude-opus-5-5", "high"),
            // Replaced by the effective reviewer value in `load_with_home`.
            ConfigRole::PlanReviewer => ("claude-opus-5-5", "high"),
            ConfigRole::RoundDecider => ("claude-opus-5-5", "high"),
            ConfigRole::DesignChecker => ("claude-opus-5-5", "high"),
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
const CLEANUP: &str = "cleanup";
const DURABLE_KEY: &str = "durable";
/// `cleanup.durable` when the file has no such key.
pub const DEFAULT_DURABLE: [&str; 1] = ["investigations/=~/investigations"];
const BUILD: &str = "build";
const BUILD_BOOLS: [&str; 2] = ["auto_reclaim", "sccache"];
const BUILD_PATHS: [&str; 3] = ["target_root", "sccache_bin", "sccache_dir"];
const SIZE_KEY: &str = "sccache_cache_size";
const HOOKS: &str = "hooks";
const HOOKS_KEYS: [&str; 1] = ["enabled"];
const ORCA: &str = "orca";
const ORCA_KEYS: [&str; 1] = ["bin"];
const ADJUDICATE: &str = "adjudicate";
const ADJUDICATE_KEYS: [&str; 3] = ["enabled", "max_auto_amendments", "rerun_timeout_secs"];
/// Bounds for `adjudicate.max_auto_amendments` and `adjudicate.rerun_timeout_secs`.
const AMENDMENTS_RANGE: std::ops::RangeInclusive<i64> = 0..=10;
const RERUN_TIMEOUT_RANGE: std::ops::RangeInclusive<i64> = 60..=7200;
pub const DEFAULT_MAX_AUTO_AMENDMENTS: usize = 2;
pub const DEFAULT_RERUN_TIMEOUT_SECS: u64 = 1800;
const PLAN_REVIEW: &str = "plan_review";
const PLAN_REVIEW_KEYS: [&str; 2] = ["enabled", "max_rounds"];
/// Bounds for `plan_review.max_rounds`.
const PLAN_REVIEW_ROUNDS_RANGE: std::ops::RangeInclusive<i64> = 1..=20;
pub const DEFAULT_PLAN_REVIEW_ROUNDS: usize = 2;
const DECISIONS: &str = "decisions";
const DECISIONS_KEYS: [&str; 4] = ["enabled", "model", "effort", "timeout_secs"];
/// Bounds for `decisions.timeout_secs`.
const TIMEOUT_RANGE: std::ops::RangeInclusive<i64> = 10..=1800;
pub const DEFAULT_MINER_MODEL: &str = "claude-haiku-5-5";
pub const DEFAULT_MINER_EFFORT: &str = "low";
pub const DEFAULT_MINER_TIMEOUT_SECS: u64 = 180;
/// Cap on sccache's cache when `build.sccache_cache_size` is not set.
pub const DEFAULT_SCCACHE_SIZE: &str = "20G";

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

/// One `cleanup.durable` entry: an ignored worktree directory and where its copy lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Durable {
    /// Worktree-relative, normalised, ending in `/`.
    pub source: String,
    /// Absolute and normalised; `None` when the entry starts with `~` and `$HOME` is unusable,
    /// which makes it declare nothing.
    pub dest: Option<PathBuf>,
    /// The entry as shown by `config show`.
    pub shown: String,
}

/// The `[cleanup]` section: durable copies that let cleanup remove ignored content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleanup {
    pub durable: Vec<Durable>,
}

/// Parses `"<worktree-relative dir>=<absolute dir>"`; `home` expands a leading `~`.
fn parse_durable(item: &str, home: Option<&Path>) -> Result<Durable> {
    let (src, dest) = item
        .split_once('=')
        .with_context(|| format!("{item:?} must look like \"investigations/=~/investigations\""))?;
    if src.contains('\0') || dest.contains('\0') {
        bail!("{item:?} contains a NUL byte");
    }
    if src.starts_with('/') {
        bail!("source {src:?} must be relative to the worktree");
    }
    let bare = src.strip_suffix('/').unwrap_or(src);
    for part in bare.split('/') {
        if part.is_empty() || part == "." || part == ".." {
            bail!("source {src:?} must be normalised (no empty, . or .. components)");
        }
        if part.eq_ignore_ascii_case(".git") {
            bail!("source {src:?} must not contain a .git component");
        }
    }
    let dest_bare = if dest == "/" {
        dest
    } else {
        dest.strip_suffix('/').unwrap_or(dest)
    };
    let (tilde, rest) = if dest_bare == "~" {
        (true, "")
    } else if let Some(r) = dest_bare.strip_prefix("~/") {
        (true, r)
    } else if dest_bare.starts_with('/') {
        (false, dest_bare.trim_start_matches('/'))
    } else {
        bail!("destination {dest:?} must be absolute or start with ~/");
    };
    if dest_bare == "/" {
        bail!("destination {dest:?} must not be the filesystem root");
    }
    if !(tilde && rest.is_empty()) {
        for part in rest.split('/') {
            if part.is_empty() || part == "." || part == ".." {
                bail!("destination {dest:?} must be normalised (no empty, . or .. components)");
            }
        }
    }
    let dest_path = if tilde {
        home.map(|h| {
            if rest.is_empty() {
                h.to_owned()
            } else {
                h.join(rest)
            }
        })
    } else {
        Some(PathBuf::from(dest_bare))
    };
    let source = format!("{bare}/");
    Ok(Durable {
        shown: format!("{source}={dest_bare}"),
        source,
        dest: dest_path,
    })
}

/// A home directory fit for expanding `~`: absolute and free of `.` or `..` components.
fn usable_home(home: Option<std::ffi::OsString>) -> Option<PathBuf> {
    use std::path::Component;
    let h = PathBuf::from(home.filter(|h| !h.is_empty())?);
    let clean = h.is_absolute()
        && h.components()
            .all(|c| !matches!(c, Component::ParentDir | Component::CurDir));
    clean.then_some(h)
}

/// The `[cleanup]` settings and their entry; `parse` has already checked them.
fn load_cleanup(doc: &DocumentMut, home: Option<&Path>) -> (Cleanup, Vec<Entry>) {
    let file = doc
        .get(CLEANUP)
        .and_then(|i| i.as_table_like())
        .and_then(|t| t.get(DURABLE_KEY))
        .and_then(Item::as_array);
    let items: Vec<String> = match file {
        Some(a) => a
            .iter()
            .filter_map(|v| v.as_str())
            .map(str::to_owned)
            .collect(),
        None => DEFAULT_DURABLE.iter().map(|s| (*s).to_owned()).collect(),
    };
    let durable: Vec<Durable> = items
        .iter()
        .filter_map(|i| parse_durable(i, home).ok())
        .collect();
    let shown: Vec<String> = durable.iter().map(|d| d.shown.clone()).collect();
    let source = if file.is_some() {
        Source::File
    } else {
        Source::Default
    };
    let entry = Entry::list(format!("{CLEANUP}.{DURABLE_KEY}"), &shown, source);
    (Cleanup { durable }, vec![entry])
}

fn check_cleanup(file: &str, item: &Item) -> Result<()> {
    let table = item
        .as_table_like()
        .with_context(|| format!("{file}: `{CLEANUP}` must be a table"))?;
    for (key, value) in table.iter() {
        let at = || format!("{file}: `{CLEANUP}.{key}`");
        if key != DURABLE_KEY {
            bail!("{file}: unknown key `{CLEANUP}.{key}`; known in [{CLEANUP}]: {DURABLE_KEY}");
        }
        let a = value
            .as_array()
            .with_context(|| format!("{} must be an array of strings", at()))?;
        let mut seen: Vec<Durable> = Vec::new();
        for v in a.iter() {
            let v = v
                .as_str()
                .with_context(|| format!("{} must be an array of strings", at()))?;
            let d = parse_durable(v, None).with_context(at)?;
            if let Some(o) = seen
                .iter()
                .find(|o| o.source.starts_with(&d.source) || d.source.starts_with(&o.source))
            {
                bail!(
                    "{}: sources {:?} and {:?} overlap or repeat",
                    at(),
                    o.source,
                    d.source
                );
            }
            seen.push(d);
        }
    }
    Ok(())
}

/// The `[hooks]` section: the Claude Code hooks sr registers for its workers. See `crate::hook`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hooks {
    pub enabled: bool,
}

impl Default for Hooks {
    fn default() -> Self {
        Hooks { enabled: true }
    }
}

/// The `[build]` section: automatic reclaim, per-task Rust target directories and sccache. An
/// empty string is an unset path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Build {
    pub auto_reclaim: bool,
    pub target_root: String,
    pub sccache: bool,
    pub sccache_bin: String,
    pub sccache_dir: String,
    pub sccache_cache_size: String,
}

impl Default for Build {
    fn default() -> Self {
        Build {
            auto_reclaim: true,
            target_root: String::new(),
            sccache: true,
            sccache_bin: String::new(),
            sccache_dir: String::new(),
            sccache_cache_size: DEFAULT_SCCACHE_SIZE.to_owned(),
        }
    }
}

/// The `[decisions]` section: mining the user's decisions from the coordinator chat (D-24).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decisions {
    pub enabled: bool,
    pub model: String,
    pub effort: String,
    pub timeout_secs: u64,
}

impl Default for Decisions {
    fn default() -> Self {
        Decisions {
            enabled: true,
            model: DEFAULT_MINER_MODEL.to_owned(),
            effort: DEFAULT_MINER_EFFORT.to_owned(),
            timeout_secs: DEFAULT_MINER_TIMEOUT_SECS,
        }
    }
}

/// The `[adjudicate]` section: a model rules on failed validation steps (D-26).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Adjudicate {
    pub enabled: bool,
    /// Automatic VALIDATION amendments per chain root.
    pub max_auto_amendments: usize,
    /// Ceiling for one rerun by `sr adjudicate exec`.
    pub rerun_timeout_secs: u64,
}

impl Default for Adjudicate {
    fn default() -> Self {
        Adjudicate {
            enabled: true,
            max_auto_amendments: DEFAULT_MAX_AUTO_AMENDMENTS,
            rerun_timeout_secs: DEFAULT_RERUN_TIMEOUT_SECS,
        }
    }
}

/// The `[plan_review]` section: an adversarial review of each plan before the user's approval
/// (D-33).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanReview {
    pub enabled: bool,
    /// Failed plan reviews in one review cycle before the task needs the user.
    pub max_rounds: usize,
}

impl Default for PlanReview {
    fn default() -> Self {
        PlanReview {
            enabled: true,
            max_rounds: DEFAULT_PLAN_REVIEW_ROUNDS,
        }
    }
}

/// Whether workers get their own Rust target directory under a cache root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetRoot {
    On(PathBuf),
    Off(String),
}

/// Whether workers get `RUSTC_WRAPPER=sccache`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sccache {
    On {
        bin: PathBuf,
        dir: Option<PathBuf>,
        size: String,
    },
    Off(String),
}

impl Sccache {
    /// The variables a worker's session gets.
    pub fn env(&self) -> Vec<(String, String)> {
        let Sccache::On { bin, dir, size } = self else {
            return Vec::new();
        };
        let mut env = vec![
            (
                "RUSTC_WRAPPER".to_owned(),
                bin.to_string_lossy().into_owned(),
            ),
            ("SCCACHE_CACHE_SIZE".to_owned(), size.clone()),
        ];
        if let Some(d) = dir {
            env.push(("SCCACHE_DIR".to_owned(), d.to_string_lossy().into_owned()));
        }
        env
    }

    /// The `build sccache:` line of `sr config show`.
    pub fn describe(&self) -> String {
        match self {
            Sccache::On { bin, dir, size } => format!(
                "on ({}, {}, {size})",
                bin.display(),
                dir.as_ref()
                    .map_or_else(|| "default dir".to_owned(), |d| d.display().to_string())
            ),
            Sccache::Off(why) => format!("off ({why})"),
        }
    }

    /// What `sr task start` prints.
    pub fn start_line(&self) -> String {
        match self {
            Sccache::On { bin, size, .. } => format!("sccache on ({}, {size})", bin.display()),
            Sccache::Off(why) => format!("sccache off ({why})"),
        }
    }
}

impl Build {
    /// Where per-task target directories go, once the root passes every check.
    pub fn target_root_state(&self) -> TargetRoot {
        if self.target_root.is_empty() {
            return TargetRoot::Off("build.target_root is not set".to_owned());
        }
        match expand_home(&self.target_root).map_err(|e| format!("{e:#}")) {
            Ok(p) => match check_root_path(&p) {
                Ok(root) => TargetRoot::On(root),
                Err(why) => TargetRoot::Off(why),
            },
            Err(why) => TargetRoot::Off(why),
        }
    }

    /// sccache as a worker would get it, looking `sccache` up on `$PATH`.
    pub fn sccache_state(&self) -> Sccache {
        self.sccache_state_in(std::env::var_os("PATH").as_deref())
    }

    pub fn sccache_state_in(&self, path: Option<&std::ffi::OsStr>) -> Sccache {
        if !self.sccache {
            return Sccache::Off("build.sccache is false".to_owned());
        }
        let bin = if self.sccache_bin.is_empty() {
            match find_on_path("sccache", path) {
                Some(b) => b,
                None => return Sccache::Off("sccache not found on PATH".to_owned()),
            }
        } else {
            match expand_home(&self.sccache_bin) {
                Ok(b) if is_executable(&b) => b,
                Ok(b) => {
                    return Sccache::Off(format!(
                        "build.sccache_bin {} is not an executable file",
                        b.display()
                    ));
                }
                Err(e) => return Sccache::Off(format!("{e:#}")),
            }
        };
        let dir = if self.sccache_dir.is_empty() {
            None
        } else {
            match expand_home(&self.sccache_dir) {
                Ok(d) => Some(d),
                Err(e) => return Sccache::Off(format!("{e:#}")),
            }
        };
        Sccache::On {
            bin,
            dir,
            size: self.sccache_cache_size.clone(),
        }
    }
}

fn is_executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    p.is_absolute()
        && std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn find_on_path(name: &str, path: Option<&std::ffi::OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .filter(|d| d.is_absolute())
        .map(|d| d.join(name))
        .find(|c| is_executable(c))
}

/// The canonical form of a configured target root, or why it cannot be used: it must be a
/// real directory this user owns, that nobody else can write, and that this user can write.
pub fn check_root_path(p: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::MetadataExt as _;
    if !p.is_absolute() {
        return Err(format!("{} is not an absolute path", p.display()));
    }
    let root = std::fs::canonicalize(p).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("{} does not exist; sr never creates it", p.display())
        } else {
            format!("{}: {e}", p.display())
        }
    })?;
    if root == Path::new("/") {
        return Err("/ is not a usable target root".to_owned());
    }
    let meta = std::fs::metadata(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", root.display()));
    }
    // SAFETY: geteuid has no preconditions and cannot fail.
    if meta.uid() != unsafe { libc::geteuid() } {
        return Err(format!("{} is not owned by this user", root.display()));
    }
    if meta.mode() & 0o002 != 0 {
        return Err(format!("{} is world-writable", root.display()));
    }
    if !writable(&root) {
        return Err(format!("{} is not writable", root.display()));
    }
    Ok(root)
}

fn writable(p: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    let Ok(c) = std::ffi::CString::new(p.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c` is a valid NUL-terminated path for the duration of the call.
    unsafe { libc::access(c.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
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
    pub cleanup: Cleanup,
    cleanup_entries: Vec<Entry>,
    pub hooks: Hooks,
    hooks_entries: Vec<Entry>,
    pub build: Build,
    /// `orca.bin`; empty when unset.
    pub orca_bin: String,
    build_entries: Vec<Entry>,
    pub decisions: Decisions,
    decisions_entries: Vec<Entry>,
    pub adjudicate: Adjudicate,
    adjudicate_entries: Vec<Entry>,
    pub plan_review: PlanReview,
    plan_review_entries: Vec<Entry>,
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
        out.extend(self.cleanup_entries.iter().cloned());
        out.extend(self.hooks_entries.iter().cloned());
        out.extend(self.build_entries.iter().cloned());
        out.extend(self.decisions_entries.iter().cloned());
        out.extend(self.adjudicate_entries.iter().cloned());
        out.extend(self.plan_review_entries.iter().cloned());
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
    load_with_home(path, std::env::var_os("HOME"))
}

fn load_with_home(path: &Path, home: Option<std::ffi::OsString>) -> Result<Config> {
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
            // An unset plan-reviewer key follows the reviewer: the file's value, else its default.
            let fallback = if role == ConfigRole::PlanReviewer {
                ConfigRole::Reviewer
            } else {
                role
            };
            let get = |key: &str, default: &str| match str_at(&doc, role.as_str(), key) {
                Some(v) => (v.to_owned(), Source::File),
                None => match str_at(&doc, fallback.as_str(), key) {
                    Some(v) => (v.to_owned(), Source::Default),
                    None => (default.to_owned(), Source::Default),
                },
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
    let (cleanup, cleanup_entries) = load_cleanup(&doc, usable_home(home).as_deref());
    let (hooks, hooks_entries) = load_hooks(&doc);
    let (build, orca_bin, build_entries) = load_build(&doc);
    let (decisions, decisions_entries) = load_decisions(&doc);
    let (adjudicate, adjudicate_entries) = load_adjudicate(&doc);
    let (plan_review, plan_review_entries) = load_plan_review(&doc);
    Ok(Config {
        path: path.to_owned(),
        exists: text.is_some(),
        roles,
        coordinator,
        max_failed_rounds,
        lean,
        lean_entries,
        cleanup,
        cleanup_entries,
        hooks,
        hooks_entries,
        build,
        orca_bin,
        build_entries,
        decisions,
        decisions_entries,
        adjudicate,
        adjudicate_entries,
        plan_review,
        plan_review_entries,
    })
}

/// The pipeline settings every stage derivation reads: the failed-round limit, whether failed
/// validation steps are adjudicated, and the plan-review limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PipelineSettings {
    pub max_failed_rounds: usize,
    pub adjudicate: bool,
    pub plan_review: bool,
    pub plan_review_max_rounds: usize,
}

/// Re-read only when the file's mtime or size changes, so a status listing does not parse the
/// file per task and `sr ui` still sees edits.
pub fn pipeline_settings() -> Result<PipelineSettings> {
    use std::sync::Mutex;
    use std::time::SystemTime;
    type Stamp = (PathBuf, Option<(SystemTime, u64)>);
    static CACHE: Mutex<Option<(Stamp, PipelineSettings)>> = Mutex::new(None);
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
    let c = load_from(&path)?;
    let n = PipelineSettings {
        max_failed_rounds: c.max_failed_rounds(),
        adjudicate: c.adjudicate.enabled,
        plan_review: c.plan_review.enabled,
        plan_review_max_rounds: c.plan_review.max_rounds,
    };
    *cache = Some((stamp, n));
    Ok(n)
}

/// The configured failed-round limit.
pub fn max_failed_rounds() -> Result<usize> {
    Ok(pipeline_settings()?.max_failed_rounds)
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

/// The `[hooks]` settings and one entry per key; `parse` has already checked the types.
fn load_hooks(doc: &DocumentMut) -> (Hooks, Vec<Entry>) {
    let item = doc
        .get(HOOKS)
        .and_then(|i| i.as_table_like())
        .and_then(|t| t.get("enabled"));
    let mut hooks = Hooks::default();
    if let Some(v) = item.and_then(Item::as_bool) {
        hooks.enabled = v;
    }
    let source = if item.is_some() {
        Source::File
    } else {
        Source::Default
    };
    let entries = vec![Entry::scalar(
        format!("{HOOKS}.enabled"),
        hooks.enabled.to_string(),
        source,
    )];
    (hooks, entries)
}

/// The `[build]` and `[orca]` settings and one entry per key; `parse` has already checked them.
fn load_build(doc: &DocumentMut) -> (Build, String, Vec<Entry>) {
    let get = |section: &str, key: &str| {
        doc.get(section)
            .and_then(|i| i.as_table_like())
            .and_then(|t| t.get(key))
    };
    let src = |section: &str, key: &str| {
        if get(section, key).is_some() {
            Source::File
        } else {
            Source::Default
        }
    };
    let text = |key: &str| get(BUILD, key).and_then(Item::as_str).map(str::to_owned);
    let mut b = Build::default();
    if let Some(v) = get(BUILD, "auto_reclaim").and_then(Item::as_bool) {
        b.auto_reclaim = v;
    }
    if let Some(v) = get(BUILD, "sccache").and_then(Item::as_bool) {
        b.sccache = v;
    }
    b.target_root = text("target_root").unwrap_or_default();
    b.sccache_bin = text("sccache_bin").unwrap_or_default();
    b.sccache_dir = text("sccache_dir").unwrap_or_default();
    if let Some(v) = text(SIZE_KEY) {
        b.sccache_cache_size = v;
    }
    let orca_bin = get(ORCA, "bin")
        .and_then(Item::as_str)
        .map(str::to_owned)
        .unwrap_or_default();
    let shown = |v: &str| {
        if v.is_empty() {
            "(none)".to_owned()
        } else {
            v.to_owned()
        }
    };
    let key = |k: &str| format!("{BUILD}.{k}");
    let entries = vec![
        Entry::scalar(
            key("auto_reclaim"),
            b.auto_reclaim.to_string(),
            src(BUILD, "auto_reclaim"),
        ),
        Entry::scalar(
            key("target_root"),
            shown(&b.target_root),
            src(BUILD, "target_root"),
        ),
        Entry::scalar(key("sccache"), b.sccache.to_string(), src(BUILD, "sccache")),
        Entry::scalar(
            key("sccache_bin"),
            shown(&b.sccache_bin),
            src(BUILD, "sccache_bin"),
        ),
        Entry::scalar(
            key("sccache_dir"),
            shown(&b.sccache_dir),
            src(BUILD, "sccache_dir"),
        ),
        Entry::scalar(
            key(SIZE_KEY),
            b.sccache_cache_size.clone(),
            src(BUILD, SIZE_KEY),
        ),
        Entry::scalar(format!("{ORCA}.bin"), shown(&orca_bin), src(ORCA, "bin")),
    ];
    (b, orca_bin, entries)
}

/// The `[decisions]` settings and one entry per key; `parse` has already checked them.
fn load_decisions(doc: &DocumentMut) -> (Decisions, Vec<Entry>) {
    let get = |key: &str| {
        doc.get(DECISIONS)
            .and_then(|i| i.as_table_like())
            .and_then(|t| t.get(key))
    };
    let src = |key: &str| {
        if get(key).is_some() {
            Source::File
        } else {
            Source::Default
        }
    };
    let mut d = Decisions::default();
    if let Some(v) = get("enabled").and_then(Item::as_bool) {
        d.enabled = v;
    }
    if let Some(v) = get("model").and_then(Item::as_str) {
        d.model = v.to_owned();
    }
    if let Some(v) = get("effort").and_then(Item::as_str) {
        d.effort = v.to_owned();
    }
    if let Some(v) = get("timeout_secs").and_then(Item::as_integer) {
        d.timeout_secs = v as u64;
    }
    let key = |k: &str| format!("{DECISIONS}.{k}");
    let entries = vec![
        Entry::scalar(key("enabled"), d.enabled.to_string(), src("enabled")),
        Entry::scalar(key("model"), d.model.clone(), src("model")),
        Entry::scalar(key("effort"), d.effort.clone(), src("effort")),
        Entry::scalar(
            key("timeout_secs"),
            d.timeout_secs.to_string(),
            src("timeout_secs"),
        ),
    ];
    (d, entries)
}

/// The `[adjudicate]` settings and one entry per key; `parse` has already checked them.
fn load_adjudicate(doc: &DocumentMut) -> (Adjudicate, Vec<Entry>) {
    let get = |key: &str| {
        doc.get(ADJUDICATE)
            .and_then(|i| i.as_table_like())
            .and_then(|t| t.get(key))
    };
    let src = |key: &str| {
        if get(key).is_some() {
            Source::File
        } else {
            Source::Default
        }
    };
    let mut a = Adjudicate::default();
    if let Some(v) = get("enabled").and_then(Item::as_bool) {
        a.enabled = v;
    }
    if let Some(v) = get("max_auto_amendments").and_then(Item::as_integer) {
        a.max_auto_amendments = v as usize;
    }
    if let Some(v) = get("rerun_timeout_secs").and_then(Item::as_integer) {
        a.rerun_timeout_secs = v as u64;
    }
    let key = |k: &str| format!("{ADJUDICATE}.{k}");
    let entries = vec![
        Entry::scalar(key("enabled"), a.enabled.to_string(), src("enabled")),
        Entry::scalar(
            key("max_auto_amendments"),
            a.max_auto_amendments.to_string(),
            src("max_auto_amendments"),
        ),
        Entry::scalar(
            key("rerun_timeout_secs"),
            a.rerun_timeout_secs.to_string(),
            src("rerun_timeout_secs"),
        ),
    ];
    (a, entries)
}

/// The `[plan_review]` settings and one entry per key; `parse` has already checked them.
fn load_plan_review(doc: &DocumentMut) -> (PlanReview, Vec<Entry>) {
    let get = |key: &str| {
        doc.get(PLAN_REVIEW)
            .and_then(|i| i.as_table_like())
            .and_then(|t| t.get(key))
    };
    let src = |key: &str| {
        if get(key).is_some() {
            Source::File
        } else {
            Source::Default
        }
    };
    let mut p = PlanReview::default();
    if let Some(v) = get("enabled").and_then(Item::as_bool) {
        p.enabled = v;
    }
    if let Some(v) = get("max_rounds").and_then(Item::as_integer) {
        p.max_rounds = v as usize;
    }
    let key = |k: &str| format!("{PLAN_REVIEW}.{k}");
    let entries = vec![
        Entry::scalar(key("enabled"), p.enabled.to_string(), src("enabled")),
        Entry::scalar(
            key("max_rounds"),
            p.max_rounds.to_string(),
            src("max_rounds"),
        ),
    ];
    (p, entries)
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
        if section == CLEANUP {
            check_cleanup(&file.to_string(), item)?;
            continue;
        }
        if section == HOOKS {
            check_hooks(&file.to_string(), item)?;
            continue;
        }
        if section == BUILD {
            check_build(&file.to_string(), item)?;
            continue;
        }
        if section == ORCA {
            check_orca(&file.to_string(), item)?;
            continue;
        }
        if section == DECISIONS {
            check_decisions(&file.to_string(), item)?;
            continue;
        }
        if section == ADJUDICATE {
            check_adjudicate(&file.to_string(), item)?;
            continue;
        }
        if section == PLAN_REVIEW {
            check_plan_review(&file.to_string(), item)?;
            continue;
        }
        let keys: &[&str] = if section == COORDINATOR {
            &["subagent_model", "code_review_model"]
        } else if ConfigRole::parse(section).is_some() {
            &ROLE_KEYS
        } else {
            bail!(
                "{file}: unknown section `{section}`; known: {}, {COORDINATOR}, {PIPELINE}, {LEAN}, {CLEANUP}, {HOOKS}, {BUILD}, {ORCA}, {DECISIONS}, {ADJUDICATE}, {PLAN_REVIEW}",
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

fn check_hooks(file: &str, item: &Item) -> Result<()> {
    let table = item
        .as_table_like()
        .with_context(|| format!("{file}: `{HOOKS}` must be a table"))?;
    for (key, value) in table.iter() {
        if !HOOKS_KEYS.contains(&key) {
            bail!(
                "{file}: unknown key `{HOOKS}.{key}`; known in [{HOOKS}]: {}",
                HOOKS_KEYS.join(", ")
            );
        }
        value
            .as_bool()
            .with_context(|| format!("{file}: `{HOOKS}.{key}` must be true or false"))?;
    }
    Ok(())
}

fn check_build(file: &str, item: &Item) -> Result<()> {
    let table = item
        .as_table_like()
        .with_context(|| format!("{file}: `{BUILD}` must be a table"))?;
    for (key, value) in table.iter() {
        let at = || format!("{file}: `{BUILD}.{key}`");
        if BUILD_BOOLS.contains(&key) {
            value
                .as_bool()
                .with_context(|| format!("{} must be true or false", at()))?;
        } else if BUILD_PATHS.contains(&key) || key == SIZE_KEY {
            let v = value
                .as_str()
                .with_context(|| format!("{} must be a string", at()))?;
            check_build_value(key, v).with_context(at)?;
        } else {
            let known: Vec<&str> = BUILD_BOOLS
                .iter()
                .chain(&BUILD_PATHS)
                .copied()
                .chain([SIZE_KEY])
                .collect();
            bail!(
                "{file}: unknown key `{BUILD}.{key}`; known in [{BUILD}]: {}",
                known.join(", ")
            );
        }
    }
    Ok(())
}

fn check_decisions(file: &str, item: &Item) -> Result<()> {
    let table = item
        .as_table_like()
        .with_context(|| format!("{file}: `{DECISIONS}` must be a table"))?;
    for (key, value) in table.iter() {
        let at = || format!("{file}: `{DECISIONS}.{key}`");
        match key {
            "enabled" => {
                value
                    .as_bool()
                    .with_context(|| format!("{} must be true or false", at()))?;
            }
            "model" => {
                let v = value
                    .as_str()
                    .with_context(|| format!("{} must be a string", at()))?;
                check_model(v).with_context(at)?;
            }
            "effort" => {
                let v = value
                    .as_str()
                    .with_context(|| format!("{} must be a string", at()))?;
                check_effort(v).with_context(at)?;
            }
            "timeout_secs" => {
                let n = value
                    .as_integer()
                    .with_context(|| format!("{} must be an integer", at()))?;
                check_timeout(n).with_context(at)?;
            }
            _ => bail!(
                "{file}: unknown key `{DECISIONS}.{key}`; known in [{DECISIONS}]: {}",
                DECISIONS_KEYS.join(", ")
            ),
        }
    }
    Ok(())
}

fn check_adjudicate(file: &str, item: &Item) -> Result<()> {
    let table = item
        .as_table_like()
        .with_context(|| format!("{file}: `{ADJUDICATE}` must be a table"))?;
    for (key, value) in table.iter() {
        let at = || format!("{file}: `{ADJUDICATE}.{key}`");
        match key {
            "enabled" => {
                value
                    .as_bool()
                    .with_context(|| format!("{} must be true or false", at()))?;
            }
            "max_auto_amendments" => {
                let n = value
                    .as_integer()
                    .with_context(|| format!("{} must be an integer", at()))?;
                check_amendments(n).with_context(at)?;
            }
            "rerun_timeout_secs" => {
                let n = value
                    .as_integer()
                    .with_context(|| format!("{} must be an integer", at()))?;
                check_rerun_timeout(n).with_context(at)?;
            }
            _ => bail!(
                "{file}: unknown key `{ADJUDICATE}.{key}`; known in [{ADJUDICATE}]: {}",
                ADJUDICATE_KEYS.join(", ")
            ),
        }
    }
    Ok(())
}

fn check_plan_review(file: &str, item: &Item) -> Result<()> {
    let table = item
        .as_table_like()
        .with_context(|| format!("{file}: `{PLAN_REVIEW}` must be a table"))?;
    for (key, value) in table.iter() {
        let at = || format!("{file}: `{PLAN_REVIEW}.{key}`");
        match key {
            "enabled" => {
                value
                    .as_bool()
                    .with_context(|| format!("{} must be true or false", at()))?;
            }
            "max_rounds" => {
                let n = value
                    .as_integer()
                    .with_context(|| format!("{} must be an integer", at()))?;
                check_plan_review_rounds(n).with_context(at)?;
            }
            _ => bail!(
                "{file}: unknown key `{PLAN_REVIEW}.{key}`; known in [{PLAN_REVIEW}]: {}",
                PLAN_REVIEW_KEYS.join(", ")
            ),
        }
    }
    Ok(())
}

fn check_plan_review_rounds(n: i64) -> Result<()> {
    if !PLAN_REVIEW_ROUNDS_RANGE.contains(&n) {
        bail!(
            "must be a whole number from {} to {} (got {n})",
            PLAN_REVIEW_ROUNDS_RANGE.start(),
            PLAN_REVIEW_ROUNDS_RANGE.end()
        );
    }
    Ok(())
}

fn check_amendments(n: i64) -> Result<()> {
    if !AMENDMENTS_RANGE.contains(&n) {
        bail!(
            "must be a whole number from {} to {} (got {n})",
            AMENDMENTS_RANGE.start(),
            AMENDMENTS_RANGE.end()
        );
    }
    Ok(())
}

fn check_rerun_timeout(n: i64) -> Result<()> {
    if !RERUN_TIMEOUT_RANGE.contains(&n) {
        bail!(
            "must be a whole number of seconds from {} to {} (got {n})",
            RERUN_TIMEOUT_RANGE.start(),
            RERUN_TIMEOUT_RANGE.end()
        );
    }
    Ok(())
}

fn check_timeout(n: i64) -> Result<()> {
    if !TIMEOUT_RANGE.contains(&n) {
        bail!(
            "must be a whole number of seconds from {} to {} (got {n})",
            TIMEOUT_RANGE.start(),
            TIMEOUT_RANGE.end()
        );
    }
    Ok(())
}

fn check_orca(file: &str, item: &Item) -> Result<()> {
    let table = item
        .as_table_like()
        .with_context(|| format!("{file}: `{ORCA}` must be a table"))?;
    for (key, value) in table.iter() {
        if !ORCA_KEYS.contains(&key) {
            bail!(
                "{file}: unknown key `{ORCA}.{key}`; known in [{ORCA}]: {}",
                ORCA_KEYS.join(", ")
            );
        }
        let v = value
            .as_str()
            .with_context(|| format!("{file}: `{ORCA}.{key}` must be a string"))?;
        check_abs_path(v).with_context(|| format!("{file}: `{ORCA}.{key}`"))?;
    }
    Ok(())
}

fn check_build_value(key: &str, v: &str) -> Result<()> {
    if key == SIZE_KEY {
        return check_size(v);
    }
    check_abs_path(v)?;
    if key == "target_root" && !v.is_empty() && v.trim_end_matches('/').is_empty() {
        bail!("/ is not a usable target root");
    }
    Ok(())
}

/// A path setting is empty (unset), absolute, or `~/`-relative, with no control characters.
fn check_abs_path(v: &str) -> Result<()> {
    check_rules_path(v)?;
    if v.chars().any(char::is_control) {
        bail!("{v:?} holds a control character");
    }
    Ok(())
}

/// An sccache size: whole digits and an optional `K`, `M`, `G` or `T`, above zero.
fn check_size(v: &str) -> Result<()> {
    let digits = v.strip_suffix(['K', 'M', 'G', 'T']).unwrap_or(v);
    let valid = !digits.is_empty()
        && digits.bytes().all(|c| c.is_ascii_digit())
        && digits.bytes().any(|c| c != b'0');
    if !valid {
        bail!("{v:?} is not a size: digits and an optional K, M, G or T, such as 20G");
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
    keys.extend(HOOKS_KEYS.map(|k| format!("{HOOKS}.{k}")));
    keys.extend(
        BUILD_BOOLS
            .iter()
            .chain(&BUILD_PATHS)
            .chain(&[SIZE_KEY])
            .map(|k| format!("{BUILD}.{k}")),
    );
    keys.extend(ORCA_KEYS.map(|k| format!("{ORCA}.{k}")));
    keys.extend(DECISIONS_KEYS.map(|k| format!("{DECISIONS}.{k}")));
    keys.extend(ADJUDICATE_KEYS.map(|k| format!("{ADJUDICATE}.{k}")));
    keys.extend(PLAN_REVIEW_KEYS.map(|k| format!("{PLAN_REVIEW}.{k}")));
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
    if key == format!("{CLEANUP}.{DURABLE_KEY}") {
        bail!("`{key}` is a list; edit it by hand in {}", path.display());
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
    } else if section == BUILD {
        if BUILD_BOOLS.contains(&field) {
            toml_edit::value(match value {
                "true" => true,
                "false" => false,
                _ => bail!("`{key}`: must be true or false (got {value:?})"),
            })
        } else {
            check_build_value(field, value).with_context(|| format!("`{key}`"))?;
            toml_edit::value(value)
        }
    } else if section == ORCA {
        check_abs_path(value).with_context(|| format!("`{key}`"))?;
        toml_edit::value(value)
    } else if section == ADJUDICATE {
        match field {
            "enabled" => toml_edit::value(match value {
                "true" => true,
                "false" => false,
                _ => bail!("`{key}`: must be true or false (got {value:?})"),
            }),
            _ => {
                let n: i64 = value
                    .parse()
                    .with_context(|| format!("`{key}`: {value:?} is not a whole number"))?;
                if field == "max_auto_amendments" {
                    check_amendments(n)
                } else {
                    check_rerun_timeout(n)
                }
                .with_context(|| format!("`{key}`"))?;
                toml_edit::value(n)
            }
        }
    } else if section == PLAN_REVIEW {
        match field {
            "enabled" => toml_edit::value(match value {
                "true" => true,
                "false" => false,
                _ => bail!("`{key}`: must be true or false (got {value:?})"),
            }),
            _ => {
                let n: i64 = value
                    .parse()
                    .with_context(|| format!("`{key}`: {value:?} is not a whole number"))?;
                check_plan_review_rounds(n).with_context(|| format!("`{key}`"))?;
                toml_edit::value(n)
            }
        }
    } else if section == DECISIONS {
        match field {
            "enabled" => toml_edit::value(match value {
                "true" => true,
                "false" => false,
                _ => bail!("`{key}`: must be true or false (got {value:?})"),
            }),
            "timeout_secs" => {
                let n: i64 = value
                    .parse()
                    .with_context(|| format!("`{key}`: {value:?} is not a whole number"))?;
                check_timeout(n).with_context(|| format!("`{key}`"))?;
                toml_edit::value(n)
            }
            _ => {
                check_value(field, value).with_context(|| format!("`{key}`"))?;
                toml_edit::value(value)
            }
        }
    } else if section == HOOKS {
        toml_edit::value(match value {
            "true" => true,
            "false" => false,
            _ => bail!("`{key}`: must be true or false (got {value:?})"),
        })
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
            ("adjudicator", "claude-opus-5-5", "high"),
            ("plan-reviewer", "claude-opus-5-5", "high"),
            ("round-decider", "claude-opus-5-5", "high"),
            ("design-checker", "claude-opus-5-5", "high"),
        ];
        for (role, model, effort) in want {
            let s = c.role(ConfigRole::parse(role).unwrap());
            assert_eq!((s.model.as_str(), s.effort.as_str()), (model, effort));
            assert_eq!(s.source_label(), "default");
        }
        let e = c.entries();
        assert_eq!(e.len(), 46);
        assert!(e.iter().all(|e| e.source == Source::Default));
        assert_eq!(e[18].key, "coordinator.subagent_model");
        assert_eq!(e[18].value, "claude-sonnet-5-5");
        assert_eq!(e[19].value, "claude-opus-5-5");
        assert_eq!(e[20].key, "pipeline.max_failed_rounds");
        assert_eq!(e[20].value, "2");
        let adj: Vec<_> = e
            .iter()
            .filter(|e| e.key.starts_with("adjudicate."))
            .map(|e| (e.key.as_str(), e.value.as_str()))
            .collect();
        assert_eq!(
            adj,
            [
                ("adjudicate.enabled", "true"),
                ("adjudicate.max_auto_amendments", "2"),
                ("adjudicate.rerun_timeout_secs", "1800"),
            ]
        );
        assert!(c.adjudicate.enabled);
        assert_eq!(c.max_failed_rounds(), DEFAULT_FAILED_ROUND_CAP);
    }

    #[test]
    fn plan_reviewer_defaults_to_the_reviewer_setting() {
        let dir = tempfile::tempdir().unwrap();
        let pr = |c: &Config| {
            let s = c.role(ConfigRole::PlanReviewer);
            let label = s.source_label();
            (s.model, s.effort, label)
        };
        let c = load_from(&dir.path().join("none.toml")).unwrap();
        assert_eq!(
            pr(&c),
            ("claude-opus-5-5".into(), "high".into(), "default".into())
        );

        let p = write(&dir, "[reviewer]\nmodel = \"m1\"\neffort = \"low\"\n");
        let c = load_from(&p).unwrap();
        assert_eq!(pr(&c), ("m1".into(), "low".into(), "default".into()));

        let p = write(
            &dir,
            "[reviewer]\nmodel = \"m1\"\n[plan-reviewer]\neffort = \"max\"\n",
        );
        let c = load_from(&p).unwrap();
        assert_eq!(
            pr(&c),
            (
                "m1".into(),
                "max".into(),
                "model from default, effort from file".into()
            )
        );

        let p = write(
            &dir,
            "[reviewer]\nmodel = \"m1\"\n[plan-reviewer]\nmodel = \"m2\"\neffort = \"low\"\n",
        );
        let c = load_from(&p).unwrap();
        assert_eq!(pr(&c), ("m2".into(), "low".into(), "file".into()));
        let keys = c.entries();
        assert!(
            keys.iter()
                .any(|e| e.key == "plan-reviewer.model" && e.value == "m2")
        );
        assert!(known_keys().contains(&"plan-reviewer.effort".to_owned()));
    }

    #[test]
    fn plan_review_settings_are_checked() {
        let dir = tempfile::tempdir().unwrap();
        let c = load_from(&dir.path().join("none.toml")).unwrap();
        assert_eq!(c.plan_review, PlanReview::default());
        assert!(c.plan_review.enabled);
        assert_eq!(c.plan_review.max_rounds, 2);
        let rows: Vec<_> = c
            .entries()
            .into_iter()
            .filter(|e| e.key.starts_with("plan_review."))
            .map(|e| (e.key, e.value))
            .collect();
        assert_eq!(
            rows,
            [
                ("plan_review.enabled".to_owned(), "true".to_owned()),
                ("plan_review.max_rounds".to_owned(), "2".to_owned()),
            ]
        );

        let p = write(&dir, "[plan_review]\nenabled = false\nmax_rounds = 20\n");
        let c = load_from(&p).unwrap();
        assert_eq!(
            (c.plan_review.enabled, c.plan_review.max_rounds),
            (false, 20)
        );

        for (text, key) in [
            ("[plan_review]\nmax_rounds = 0\n", "plan_review.max_rounds"),
            ("[plan_review]\nmax_rounds = 21\n", "plan_review.max_rounds"),
            (
                "[plan_review]\nmax_rounds = \"2\"\n",
                "plan_review.max_rounds",
            ),
            ("[plan_review]\nenabled = \"yes\"\n", "plan_review.enabled"),
            ("[plan_review]\nenable = true\n", "plan_review.enable"),
        ] {
            let e = err(text);
            assert!(e.contains(key) && e.contains("config.toml"), "{text}: {e}");
        }

        let p = dir.path().join("set.toml");
        set(&p, "plan_review.max_rounds", "3").unwrap();
        set(&p, "plan_review.enabled", "false").unwrap();
        let c = load_from(&p).unwrap();
        assert_eq!(
            (c.plan_review.enabled, c.plan_review.max_rounds),
            (false, 3)
        );
        assert!(set(&p, "plan_review.max_rounds", "0").is_err());
        assert!(set(&p, "plan_review.enabled", "maybe").is_err());
    }

    #[test]
    fn adjudicate_settings_come_from_the_file_and_bad_values_name_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            &dir,
            "[adjudicate]\nenabled = false\nmax_auto_amendments = 0\nrerun_timeout_secs = 60\n",
        );
        let c = load_from(&p).unwrap();
        assert_eq!(
            (
                c.adjudicate.enabled,
                c.adjudicate.max_auto_amendments,
                c.adjudicate.rerun_timeout_secs
            ),
            (false, 0, 60)
        );
        for (text, key) in [
            (
                "[adjudicate]\nmax_auto_amendments = 11\n",
                "adjudicate.max_auto_amendments",
            ),
            (
                "[adjudicate]\nmax_auto_amendments = -1\n",
                "adjudicate.max_auto_amendments",
            ),
            (
                "[adjudicate]\nrerun_timeout_secs = 59\n",
                "adjudicate.rerun_timeout_secs",
            ),
            (
                "[adjudicate]\nrerun_timeout_secs = 7201\n",
                "adjudicate.rerun_timeout_secs",
            ),
            (
                "[adjudicate]\nrerun_timeout_secs = \"60\"\n",
                "adjudicate.rerun_timeout_secs",
            ),
            ("[adjudicate]\nenabled = \"yes\"\n", "adjudicate.enabled"),
            ("[adjudicate]\nenable = true\n", "adjudicate.enable"),
        ] {
            let e = err(text);
            assert!(
                e.contains("config.toml: ") && e.contains(&format!("`{key}`")),
                "{text}: {e}"
            );
        }
        let p = dir.path().join("set.toml");
        set(&p, "adjudicate.max_auto_amendments", "3").unwrap();
        set(&p, "adjudicate.enabled", "false").unwrap();
        let c = load_from(&p).unwrap();
        assert_eq!(
            (c.adjudicate.enabled, c.adjudicate.max_auto_amendments),
            (false, 3)
        );
        assert!(set(&p, "adjudicate.rerun_timeout_secs", "10").is_err());
        assert!(set(&p, "adjudicate.enabled", "maybe").is_err());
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
    fn hooks_enabled_defaults_on_and_is_set_and_shown() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let c = load_from(&p).unwrap();
        assert!(c.hooks.enabled);
        let shown = c
            .entries()
            .into_iter()
            .find(|e| e.key == "hooks.enabled")
            .unwrap();
        assert_eq!(
            (shown.value.as_str(), shown.source),
            ("true", Source::Default)
        );
        assert!(known_keys().contains(&"hooks.enabled".to_owned()));

        set(&p, "hooks.enabled", "false").unwrap();
        let c = load_from(&p).unwrap();
        assert!(!c.hooks.enabled);
        let shown = c
            .entries()
            .into_iter()
            .find(|e| e.key == "hooks.enabled")
            .unwrap();
        assert_eq!(
            (shown.value.as_str(), shown.source),
            ("false", Source::File)
        );
        assert!(
            std::fs::read_to_string(&p)
                .unwrap()
                .contains("enabled = false")
        );
    }

    #[test]
    fn a_bad_hooks_value_or_key_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        let e = format!("{:#}", set(&p, "hooks.enabled", "maybe").unwrap_err());
        assert!(
            e.contains("`hooks.enabled`") && e.contains("true or false"),
            "{e}"
        );
        assert!(!p.exists());
        let e = err("[hooks]\nenabled = \"yes\"\n");
        assert!(e.contains("`hooks.enabled` must be true or false"), "{e}");
        let e = err("[hooks]\nstop = true\n");
        assert!(
            e.contains("unknown key `hooks.stop`") && e.contains("enabled"),
            "{e}"
        );
        let e = err("hooks = 1\n");
        assert!(e.contains("`hooks` must be a table"), "{e}");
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

    #[test]
    fn build_defaults_and_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let c = load_from(&dir.path().join("none.toml")).unwrap();
        assert_eq!(c.build, Build::default());
        assert!(c.build.auto_reclaim && c.build.sccache);
        assert_eq!(c.build.sccache_cache_size, "20G");
        assert!(c.orca_bin.is_empty());
        for ok in ["20G", "512M", "1T", "100", "7K"] {
            assert!(check_size(ok).is_ok(), "{ok}");
        }
        for bad in ["", "G", "0", "0G", "1.5G", "-1G", "20g", "20GB", "1 G"] {
            assert!(check_size(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn build_and_orca_keys_are_validated_with_the_key_named() {
        for (text, key) in [
            ("[build]\nauto_reclaim = \"yes\"\n", "build.auto_reclaim"),
            ("[build]\nsccache_bin = \"sccache\"\n", "build.sccache_bin"),
            ("[build]\ntarget_root = \"/\"\n", "build.target_root"),
            (
                "[build]\nsccache_cache_size = \"lots\"\n",
                "build.sccache_cache_size",
            ),
            ("[build]\nbogus = 1\n", "build.bogus"),
            ("[orca]\nbin = \"orca\"\n", "orca.bin"),
            ("[orca]\nother = \"x\"\n", "orca.other"),
        ] {
            let e = err(text);
            assert!(e.contains(key), "{text}: {e}");
        }
        let dir = tempfile::tempdir().unwrap();
        let p = write(
            &dir,
            "[build]\ntarget_root = \"~/c\"\n[orca]\nbin = \"/o/orca\"\n",
        );
        let c = load_from(&p).unwrap();
        assert_eq!(c.build.target_root, "~/c");
        assert_eq!(c.orca_bin, "/o/orca");
    }

    #[test]
    fn a_target_root_must_be_a_private_writable_directory() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let mut b = Build {
            target_root: root.to_string_lossy().into_owned(),
            ..Build::default()
        };
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(b.target_root_state(), TargetRoot::On(root.clone()));

        // A symlinked root resolves to its target.
        let link = root.join("link");
        std::os::unix::fs::symlink(&root, &link).unwrap();
        b.target_root = link.to_string_lossy().into_owned();
        assert_eq!(b.target_root_state(), TargetRoot::On(root.clone()));

        let off = |b: &Build| match b.target_root_state() {
            TargetRoot::Off(why) => why,
            TargetRoot::On(r) => panic!("on at {r:?}"),
        };
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(off(&b).contains("world-writable"));
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
        b.target_root = root.join("missing").to_string_lossy().into_owned();
        assert!(off(&b).contains("does not exist"));
        b.target_root = "/".to_owned();
        assert!(off(&b).contains("not a usable"));
        b.target_root = String::new();
        assert!(off(&b).contains("not set"));
    }

    #[test]
    fn sccache_is_on_only_when_enabled_and_an_executable_is_found() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("sccache");
        let path = std::env::join_paths([dir.path()]).unwrap();
        let b = Build::default();
        assert_eq!(
            b.sccache_state_in(Some(&path)),
            Sccache::Off("sccache not found on PATH".to_owned())
        );
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            matches!(b.sccache_state_in(Some(&path)), Sccache::Off(_)),
            "not executable"
        );
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let on = b.sccache_state_in(Some(&path));
        assert_eq!(
            on,
            Sccache::On {
                bin: bin.clone(),
                dir: None,
                size: "20G".to_owned()
            }
        );
        let env = on.env();
        let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["RUSTC_WRAPPER", "SCCACHE_CACHE_SIZE"]);

        let set = Build {
            sccache_dir: "/mnt/cache/sccache".to_owned(),
            sccache_cache_size: "5G".to_owned(),
            ..Build::default()
        };
        let keys: Vec<String> = set
            .sccache_state_in(Some(&path))
            .env()
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        assert_eq!(keys, ["RUSTC_WRAPPER", "SCCACHE_CACHE_SIZE", "SCCACHE_DIR"]);

        let off = Build {
            sccache: false,
            ..Build::default()
        };
        assert!(off.sccache_state_in(Some(&path)).env().is_empty());
        let relative = Build {
            sccache_bin: "sccache".to_owned(),
            ..Build::default()
        };
        assert!(matches!(
            relative.sccache_state_in(Some(&path)),
            Sccache::Off(_)
        ));
        assert!(matches!(b.sccache_state_in(None), Sccache::Off(_)));
    }

    #[test]
    fn decisions_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let c = load_from(&dir.path().join("none.toml")).unwrap();
        assert_eq!(c.decisions, Decisions::default());
        assert!(c.decisions.enabled);
        assert_eq!(c.decisions.model, "claude-haiku-5-5");
        assert_eq!(c.decisions.effort, "low");
        assert_eq!(c.decisions.timeout_secs, 180);
        let p = write(&dir, "[decisions]\nmodel = \"claude-sonnet-5-5\"\n");
        let c = load_from(&p).unwrap();
        assert_eq!(c.decisions.model, "claude-sonnet-5-5");
        assert_eq!(c.decisions.effort, "low");
        let shown = c
            .entries()
            .into_iter()
            .find(|e| e.key == "decisions.model")
            .unwrap();
        assert_eq!(shown.source, Source::File);
    }

    #[test]
    fn decisions_keys_are_validated_with_the_key_named() {
        for (text, key) in [
            ("[decisions]\nenabled = \"yes\"\n", "decisions.enabled"),
            ("[decisions]\nmodel = \"--bad\"\n", "decisions.model"),
            ("[decisions]\neffort = \"huge\"\n", "decisions.effort"),
            ("[decisions]\ntimeout_secs = 5\n", "decisions.timeout_secs"),
            (
                "[decisions]\ntimeout_secs = 1801\n",
                "decisions.timeout_secs",
            ),
            (
                "[decisions]\ntimeout_secs = \"x\"\n",
                "decisions.timeout_secs",
            ),
            ("[decisions]\nbogus = 1\n", "decisions.bogus"),
        ] {
            let e = err(text);
            assert!(e.contains(key), "{text}: {e}");
        }
        let dir = tempfile::tempdir().unwrap();
        let p = write(&dir, "[decisions]\ntimeout_secs = 10\nenabled = false\n");
        let c = load_from(&p).unwrap();
        assert_eq!((c.decisions.timeout_secs, c.decisions.enabled), (10, false));
    }

    #[test]
    fn set_writes_decisions_keys() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("c.toml");
        set(&p, "decisions.timeout_secs", "300").unwrap();
        set(&p, "decisions.enabled", "false").unwrap();
        set(&p, "decisions.model", "claude-sonnet-5-5").unwrap();
        let c = load_from(&p).unwrap();
        assert_eq!(c.decisions.timeout_secs, 300);
        assert!(!c.decisions.enabled);
        assert_eq!(c.decisions.model, "claude-sonnet-5-5");
        assert!(set(&p, "decisions.timeout_secs", "5").is_err());
        assert!(set(&p, "decisions.enabled", "maybe").is_err());
    }

    fn durable_of(text: &str, home: Option<&str>) -> Vec<Durable> {
        let dir = tempfile::tempdir().unwrap();
        let p = write(&dir, text);
        load_with_home(&p, home.map(Into::into))
            .unwrap()
            .cleanup
            .durable
    }

    #[test]
    fn durable_setting_rejects_relative_root_dotdot_and_git() {
        let cases = [
            ("investigations/=../x", "must be absolute or start with ~/"),
            (
                "investigations/=relative/x",
                "must be absolute or start with ~/",
            ),
            ("investigations/=/a/../x", "must be normalised"),
            ("investigations/=/a//x", "must be normalised"),
            ("investigations/=/a/./x", "must be normalised"),
            ("investigations/=~/../x", "must be normalised"),
            ("investigations/=/", "filesystem root"),
            ("investigations", "must look like"),
            ("/abs/=/x", "must be relative to the worktree"),
            ("../up/=/x", "must be normalised"),
            ("a/./b/=/x", "must be normalised"),
            ("a//b/=/x", "must be normalised"),
            ("=/x", "must be normalised"),
            ("/=/x", "must be relative to the worktree"),
            ("a/.git/=/x", "must not contain a .git component"),
            (".GIT/=/x", "must not contain a .git component"),
            ("a/.Git=/x", "must not contain a .git component"),
        ];
        for (item, want) in cases {
            let e = err(&format!("[cleanup]\ndurable = [{item:?}]\n"));
            assert!(
                e.contains("config.toml: ") && e.contains("`cleanup.durable`"),
                "{e}"
            );
            assert!(e.contains(want), "{item:?}: {e}");
        }
        for (text, want) in [
            (
                "[cleanup]\ndurable = \"x\"\n",
                "must be an array of strings",
            ),
            ("[cleanup]\ndurable = [1]\n", "must be an array of strings"),
            ("[cleanup]\nother = 1\n", "unknown key `cleanup.other`"),
            ("cleanup = 1\n", "`cleanup` must be a table"),
        ] {
            assert!(err(text).contains(want), "{text:?}");
        }
    }

    #[test]
    fn durable_setting_rejects_overlapping_sources() {
        for items in [
            "\"a/=/x\", \"a/b/=/y\"",
            "\"a/b/=/x\", \"a/=/y\"",
            "\"a/=/x\", \"a=/y\"",
        ] {
            let e = err(&format!("[cleanup]\ndurable = [{items}]\n"));
            assert!(e.contains("overlap or repeat"), "{items}: {e}");
        }
        let ok = durable_of("[cleanup]\ndurable = [\"a/=/x\", \"ab/=/y\"]\n", None);
        assert_eq!(ok.len(), 2);
    }

    #[test]
    fn durable_setting_expands_tilde() {
        let text = "[cleanup]\ndurable = [\"i/=~/inv/\", \"h/=~\", \"abs/=/data/x/\"]\n";
        let d = durable_of(text, Some("/home/u"));
        let dests: Vec<_> = d.iter().map(|d| d.dest.clone()).collect();
        assert_eq!(
            dests,
            [
                Some(PathBuf::from("/home/u/inv")),
                Some(PathBuf::from("/home/u")),
                Some(PathBuf::from("/data/x")),
            ]
        );
        assert_eq!(d[0].source, "i/");
        assert_eq!(d[0].shown, "i/=~/inv");
        for home in [None, Some(""), Some("relative"), Some("/h/../x")] {
            let d = durable_of(text, home);
            assert_eq!(d[0].dest, None, "{home:?}");
            assert_eq!(d[1].dest, None, "{home:?}");
            assert_eq!(d[2].dest, Some(PathBuf::from("/data/x")));
        }
    }

    #[test]
    fn durable_setting_is_shown_and_refused_by_config_set() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(&dir, "[cleanup]\ndurable = [\"a/=/x\", \"b/=/y\"]\n");
        let c = load_from(&p).unwrap();
        let e = lean_entry(&c, "cleanup.durable");
        assert_eq!((e.value.as_str(), e.source), ("a/=/x,b/=/y", Source::File));
        assert_eq!(
            serde_json::to_value(&e).unwrap()["value"],
            serde_json::json!(["a/=/x", "b/=/y"])
        );
        let before = std::fs::read_to_string(&p).unwrap();
        let e = format!("{:#}", set(&p, "cleanup.durable", "a/=/x").unwrap_err());
        assert!(e.contains("is a list") && e.contains("by hand"), "{e}");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), before);
    }

    #[test]
    fn durable_setting_defaults_to_investigations() {
        let dir = tempfile::tempdir().unwrap();
        let c = load_with_home(&dir.path().join("none.toml"), Some("/home/u".into())).unwrap();
        let e = lean_entry(&c, "cleanup.durable");
        assert_eq!(
            (e.value.as_str(), e.source),
            ("investigations/=~/investigations", Source::Default)
        );
        assert_eq!(c.cleanup.durable.len(), 1);
        assert_eq!(c.cleanup.durable[0].source, "investigations/");
        assert_eq!(
            c.cleanup.durable[0].dest,
            Some(PathBuf::from("/home/u/investigations"))
        );
        let p = write(&dir, "[cleanup]\ndurable = [\"a/=/x\"]\n");
        let d = load_from(&p).unwrap().cleanup.durable;
        assert_eq!(d.len(), 1, "a file value replaces the default");
        assert_eq!(d[0].source, "a/");
    }

    #[test]
    fn durable_setting_empty_list_disables_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = write(&dir, "[cleanup]\ndurable = []\n");
        let c = load_from(&p).unwrap();
        assert!(c.cleanup.durable.is_empty());
        let e = lean_entry(&c, "cleanup.durable");
        assert_eq!((e.value.as_str(), e.source), ("(none)", Source::File));
    }
}
