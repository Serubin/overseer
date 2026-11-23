//! Global settings: the model and effort each worker role runs on, from `config.toml`.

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

#[derive(Debug, Clone, Serialize)]
pub struct Entry {
    pub key: String,
    pub value: String,
    pub source: Source,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub path: PathBuf,
    pub exists: bool,
    roles: Vec<Setting>,
    coordinator: Vec<Entry>,
    max_failed_rounds: (usize, Source),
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
            out.push(Entry {
                key: format!("{}.model", s.role),
                value: s.model.clone(),
                source: s.model_source,
            });
            out.push(Entry {
                key: format!("{}.effort", s.role),
                value: s.effort.clone(),
                source: s.effort_source,
            });
        }
        out.extend(self.coordinator.iter().cloned());
        out.push(Entry {
            key: format!("{PIPELINE}.{MAX_ROUNDS_KEY}"),
            value: self.max_failed_rounds.0.to_string(),
            source: self.max_failed_rounds.1,
        });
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
            Entry {
                key: format!("{COORDINATOR}.{key}"),
                value,
                source,
            }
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
    Ok(Config {
        path: path.to_owned(),
        exists: text.is_some(),
        roles,
        coordinator,
        max_failed_rounds,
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
        let keys: &[&str] = if section == COORDINATOR {
            &["subagent_model", "code_review_model"]
        } else if ConfigRole::parse(section).is_some() {
            &ROLE_KEYS
        } else {
            bail!(
                "{file}: unknown section `{section}`; known: {}, {COORDINATOR}, {PIPELINE}",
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
    keys
}

/// Sets `key` to `value` in the file at `path`, keeping its comments and other content.
pub fn set(path: &Path, key: &str, value: &str) -> Result<()> {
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
        assert_eq!(e.len(), 13);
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
}
