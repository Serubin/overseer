//! Marks task worktrees trusted, and untrusted on cleanup, in per-account Claude configs (D-6).

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value};

const TRUST_KEY: &str = "hasTrustDialogAccepted";
const MAX_TRIES: usize = 5;
const PROJECTS: &str = "projects";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trusted {
    Added,
    AlreadyTrusted,
}

#[derive(Debug)]
pub struct RootUntrusted {
    pub config: PathBuf,
    pub root: String,
}

impl std::fmt::Display for RootUntrusted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} does not trust the repo root {}; trust it in Claude first",
            self.config.display(),
            self.root
        )
    }
}

impl std::error::Error for RootUntrusted {}

/// Default configs: every `~/.claude-*/.claude.json` that exists.
pub fn default_configs() -> Result<Vec<PathBuf>> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let mut found = Vec::new();
    for entry in fs::read_dir(&home).with_context(|| format!("reading {}", home.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(".claude-") {
            let cfg = entry.path().join(".claude.json");
            if cfg.is_file() {
                found.push(cfg);
            }
        }
    }
    found.sort();
    Ok(found)
}

fn is_trusted(projects: &Map<String, Value>, path: &str) -> bool {
    projects
        .get(path)
        .and_then(|p| p.get(TRUST_KEY))
        .and_then(Value::as_bool)
        == Some(true)
}

/// Adds `worktree` to `config`'s trusted projects, only if `repo_root` is already trusted there.
///
/// The write is a same-directory atomic rename guarded against concurrent rewrites (`rewrite`).
/// Returns `RootUntrusted` (downcastable) when the root is not trusted.
pub fn trust_worktree(config: &Path, repo_root: &str, worktree: &str) -> Result<Trusted> {
    mark_trusted(config, worktree, Some(repo_root))
}

/// Trusts `repo_root` itself in `config` (D-8), with the same atomic write as `trust_worktree`.
pub fn trust_root(config: &Path, repo_root: &str) -> Result<Trusted> {
    mark_trusted(config, repo_root, None)
}

fn mark_trusted(config: &Path, path: &str, require_root: Option<&str>) -> Result<Trusted> {
    rewrite(
        config,
        |doc| {
            let projects = doc
                .get(PROJECTS)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(root) = require_root
                && !is_trusted(&projects, root)
            {
                return Err(RootUntrusted {
                    config: config.to_owned(),
                    root: root.to_owned(),
                }
                .into());
            }
            if is_trusted(&projects, path) {
                return Ok(Edit::Keep(Trusted::AlreadyTrusted));
            }
            let entry = doc
                .entry(PROJECTS)
                .or_insert_with(|| Value::Object(Map::new()))
                .as_object_mut()
                .context("projects is not an object")?
                .entry(path.to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            entry
                .as_object_mut()
                .context("existing project entry is not an object")?
                .insert(TRUST_KEY.into(), Value::Bool(true));
            Ok(Edit::Write(Trusted::Added))
        },
        |doc| {
            doc.get(PROJECTS)
                .and_then(Value::as_object)
                .is_some_and(|p| is_trusted(p, path))
        },
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Untrusted {
    Removed,
    NotPresent,
}

/// Removes the trust flag `trust_worktree` set for `worktree`, under any spelling of the path
/// (symlinks, trailing `/`), and each such entry if nothing else is left in it. Never touches
/// `repo_root` or an ancestor of it; same atomic write as trust.
pub fn untrust_worktree(config: &Path, repo_root: &str, worktree: &str) -> Result<Untrusted> {
    let target = resolve(Path::new(worktree))
        .with_context(|| format!("{worktree} is not an absolute path"))?;
    let root = resolve(Path::new(repo_root))
        .with_context(|| format!("{repo_root} is not an absolute path"))?;
    if root.starts_with(&target) {
        bail!("refusing to untrust {worktree}: it is or contains the repo root {repo_root}");
    }
    rewrite(
        config,
        |doc| {
            let Some(projects) = doc.get_mut(PROJECTS).and_then(Value::as_object_mut) else {
                return Ok(Edit::Keep(Untrusted::NotPresent));
            };
            let mut removed = false;
            for key in spellings_of(projects, &target) {
                let Some(entry) = projects.get_mut(&key).and_then(Value::as_object_mut) else {
                    continue;
                };
                if entry.shift_remove(TRUST_KEY).is_some() {
                    removed = true;
                    if entry.is_empty() {
                        projects.shift_remove(&key);
                    }
                }
            }
            Ok(if removed {
                Edit::Write(Untrusted::Removed)
            } else {
                Edit::Keep(Untrusted::NotPresent)
            })
        },
        |doc| {
            doc.get(PROJECTS)
                .and_then(Value::as_object)
                .is_none_or(|p| {
                    spellings_of(p, &target)
                        .iter()
                        .all(|k| p.get(k).and_then(|e| e.get(TRUST_KEY)).is_none())
                })
        },
    )
}

/// Keys of `projects` that name `target` (already `resolve`d).
fn spellings_of(projects: &Map<String, Value>, target: &Path) -> Vec<String> {
    projects
        .keys()
        .filter(|k| {
            let p = Path::new(k.as_str());
            p.file_name() == target.file_name() && resolve(p).as_deref() == Some(target)
        })
        .cloned()
        .collect()
}

/// `path` with symlinks resolved as far as it exists, for paths that may already be gone.
/// `None` for relative paths and paths with `..`, which never match.
fn resolve(path: &Path) -> Option<PathBuf> {
    use std::path::Component;
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return None;
    }
    let mut rest = Vec::new();
    let mut cur = path.to_owned();
    loop {
        if let Ok(real) = fs::canonicalize(&cur) {
            return Some(rest.iter().rev().fold(real, |acc, c| acc.join(c)));
        }
        rest.push(cur.file_name()?.to_owned());
        cur = cur.parent()?.to_owned();
    }
}

enum Edit<R> {
    Keep(R),
    Write(R),
}

/// Applies `edit` to `config` and replaces it atomically, then re-reads it and checks `confirm`.
///
/// Claude sessions rewrite the file concurrently, so the rename is guarded by a compare of the
/// file's identity and bytes just before it, and the file is re-read after it; any change
/// reruns the edit. A write landing within the rename itself can still be lost (D-12).
fn rewrite<R>(
    config: &Path,
    mut edit: impl FnMut(&mut Map<String, Value>) -> Result<Edit<R>>,
    confirm: impl Fn(&Map<String, Value>) -> bool,
) -> Result<R> {
    let target =
        fs::canonicalize(config).with_context(|| format!("resolving {}", config.display()))?;
    let dir = target.parent().context("config has no parent directory")?;
    let mut written: Option<R> = None;
    for _ in 0..MAX_TRIES {
        let meta = fs::metadata(&target)?;
        let before = fs::read(&target).with_context(|| format!("reading {}", target.display()))?;
        let mode = meta.permissions().mode() & 0o7777;
        let mut doc: Value = serde_json::from_slice(&before)
            .with_context(|| format!("parsing {}", target.display()))?;
        let obj = doc
            .as_object_mut()
            .context("Claude config is not a JSON object")?;
        let result = match edit(obj)? {
            Edit::Keep(r) => return Ok(written.unwrap_or(r)),
            Edit::Write(r) => r,
        };

        let mut tmp = tempfile::Builder::new()
            .prefix(".claude.json.sr-")
            .tempfile_in(dir)?;
        let mut body = serde_json::to_vec_pretty(&doc)?;
        if before.last() == Some(&b'\n') {
            body.push(b'\n');
        }
        tmp.write_all(&body)?;
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(mode))?;
        tmp.as_file().sync_all()?;

        if !same_file(&meta, &fs::metadata(&target)?) || fs::read(&target)? != before {
            continue;
        }
        tmp.persist(&target)
            .with_context(|| format!("replacing {}", target.display()))?;
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }

        let after = fs::read(&target)?;
        if after == body {
            return Ok(result);
        }
        let parsed: Value = serde_json::from_slice(&after)?;
        if !parsed.as_object().is_some_and(&confirm) {
            continue;
        }
        written = Some(result);
    }
    if let Some(r) = written {
        return Ok(r);
    }
    bail!(
        "could not confirm the change to {} after {MAX_TRIES} tries (file kept changing)",
        config.display()
    )
}

fn same_file(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    (a.dev(), a.ino(), a.len(), a.mtime(), a.mtime_nsec())
        == (b.dev(), b.ino(), b.len(), b.mtime(), b.mtime_nsec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_cfg(dir: &Path, v: &Value) -> PathBuf {
        let p = dir.join(".claude.json");
        fs::write(&p, serde_json::to_vec_pretty(v).unwrap()).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
        p
    }

    #[test]
    fn adds_trust_and_preserves_everything_else() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = write_cfg(
            dir.path(),
            &serde_json::json!({
                "zFirst": 1,
                "projects": {
                    "/r": {"hasTrustDialogAccepted": true, "allowedTools": ["x"]},
                    "/r/.claude/worktrees/t-1": {"history": [1]}
                },
                "aLast": {"k": "v"}
            }),
        );
        let got = trust_worktree(&cfg, "/r", "/r/.claude/worktrees/t-1").unwrap();
        assert_eq!(got, Trusted::Added);
        let v: Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
        let keys: Vec<_> = v.as_object().unwrap().keys().cloned().collect();
        assert_eq!(keys, ["zFirst", "projects", "aLast"]);
        assert_eq!(v["projects"]["/r"]["allowedTools"][0], "x");
        let wt = &v["projects"]["/r/.claude/worktrees/t-1"];
        assert_eq!(wt["hasTrustDialogAccepted"], true);
        assert_eq!(wt["history"][0], 1);
        let mode = fs::metadata(&cfg).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let leftovers: Vec<_> = fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(leftovers.len(), 1, "temp file left behind");
    }

    #[test]
    fn second_call_is_a_no_op() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = write_cfg(
            dir.path(),
            &serde_json::json!({"projects": {"/r": {"hasTrustDialogAccepted": true}}}),
        );
        trust_worktree(&cfg, "/r", "/r/w").unwrap();
        let before = fs::read(&cfg).unwrap();
        assert_eq!(
            trust_worktree(&cfg, "/r", "/r/w").unwrap(),
            Trusted::AlreadyTrusted
        );
        assert_eq!(fs::read(&cfg).unwrap(), before);
    }

    #[test]
    fn refuses_when_root_untrusted() {
        let dir = tempfile::tempdir().unwrap();
        let original = serde_json::json!({
            "projects": {
                "/r": {"hasTrustDialogAccepted": false},
                "/parent": {"hasTrustDialogAccepted": true}
            }
        });
        let cfg = write_cfg(dir.path(), &original);
        let before = fs::read(&cfg).unwrap();
        let err = trust_worktree(&cfg, "/r", "/r/w").unwrap_err();
        assert!(err.downcast_ref::<RootUntrusted>().is_some(), "{err}");
        assert_eq!(fs::read(&cfg).unwrap(), before, "file must be untouched");

        let dir2 = tempfile::tempdir().unwrap();
        let cfg2 = write_cfg(dir2.path(), &serde_json::json!({}));
        assert!(
            trust_worktree(&cfg2, "/r", "/r/w")
                .unwrap_err()
                .downcast_ref::<RootUntrusted>()
                .is_some()
        );
    }

    #[test]
    fn trust_root_adds_root_without_a_prior_projects_map() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = write_cfg(dir.path(), &serde_json::json!({"numStartups": 1}));
        assert_eq!(trust_root(&cfg, "/r").unwrap(), Trusted::Added);
        assert_eq!(trust_root(&cfg, "/r").unwrap(), Trusted::AlreadyTrusted);
        let v: Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
        assert_eq!(v["projects"]["/r"]["hasTrustDialogAccepted"], true);
        assert_eq!(v["numStartups"], 1);
        assert_eq!(trust_worktree(&cfg, "/r", "/r/w").unwrap(), Trusted::Added);
    }

    #[test]
    fn writes_through_a_symlinked_config() {
        let dir = tempfile::tempdir().unwrap();
        let real = write_cfg(
            dir.path(),
            &serde_json::json!({"projects": {"/r": {"hasTrustDialogAccepted": true}}}),
        );
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        trust_worktree(&link, "/r", "/r/w").unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        let v: Value = serde_json::from_slice(&fs::read(&real).unwrap()).unwrap();
        assert_eq!(v["projects"]["/r/w"]["hasTrustDialogAccepted"], true);
    }

    #[test]
    fn rejects_non_json_without_writing() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join(".claude.json");
        fs::write(&p, b"not json").unwrap();
        assert!(trust_worktree(&p, "/r", "/r/w").is_err());
        assert_eq!(fs::read(&p).unwrap(), b"not json");
    }

    #[test]
    fn untrust_restores_the_file_byte_for_byte() {
        for newline in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path().join(".claude.json");
            let mut body = serde_json::to_vec_pretty(&serde_json::json!({
                "zFirst": 1,
                "projects": {
                    "/r": {"hasTrustDialogAccepted": true, "allowedTools": ["x"]},
                    "/other": {"hasTrustDialogAccepted": true}
                },
                "aLast": {"k": "v"}
            }))
            .unwrap();
            if newline {
                body.push(b'\n');
            }
            fs::write(&p, &body).unwrap();
            trust_worktree(&p, "/r", "/r/w").unwrap();
            assert_ne!(fs::read(&p).unwrap(), body);
            assert_eq!(
                untrust_worktree(&p, "/r", "/r/w").unwrap(),
                Untrusted::Removed
            );
            assert_eq!(fs::read(&p).unwrap(), body, "newline={newline}");
            assert_eq!(
                untrust_worktree(&p, "/r", "/r/w").unwrap(),
                Untrusted::NotPresent
            );
            assert_eq!(fs::read(&p).unwrap(), body);
        }
    }

    #[test]
    fn untrust_keeps_other_keys_of_the_worktree_entry() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = write_cfg(
            dir.path(),
            &serde_json::json!({"projects": {
                "/r": {"hasTrustDialogAccepted": true},
                "/r/w": {"hasTrustDialogAccepted": true, "history": [1]}
            }}),
        );
        assert_eq!(
            untrust_worktree(&cfg, "/r", "/r/w").unwrap(),
            Untrusted::Removed
        );
        let v: Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
        assert_eq!(v["projects"]["/r/w"], serde_json::json!({"history": [1]}));
        assert_eq!(v["projects"]["/r"]["hasTrustDialogAccepted"], true);
        let mode = fs::metadata(&cfg).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn untrust_refuses_the_repo_root() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = write_cfg(
            dir.path(),
            &serde_json::json!({"projects": {"/r": {"hasTrustDialogAccepted": true}}}),
        );
        let before = fs::read(&cfg).unwrap();
        assert!(untrust_worktree(&cfg, "/r", "/r/").is_err());
        assert_eq!(fs::read(&cfg).unwrap(), before);
    }

    #[test]
    fn untrust_matches_other_spellings_of_a_removed_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let real = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(real.join("r/.claude/worktrees")).unwrap();
        std::os::unix::fs::symlink(&real, real.join("link")).unwrap();
        let root = real.join("r");
        let wt = root.join(".claude/worktrees/t-1");
        let via_link = real.join("link/r/.claude/worktrees/t-1");
        let s = |p: &Path| p.to_str().unwrap().to_owned();
        let cfg = write_cfg(
            &real,
            &serde_json::json!({"projects": {
                s(&root): {"hasTrustDialogAccepted": true},
                s(&wt): {"hasTrustDialogAccepted": true},
                format!("{}/", s(&wt)): {"hasTrustDialogAccepted": true},
                s(&via_link): {"hasTrustDialogAccepted": true, "history": [1]},
                s(&real.join("link/r/.claude/worktrees/t-10")): {"hasTrustDialogAccepted": true}
            }}),
        );
        assert_eq!(
            untrust_worktree(&cfg, &s(&root), &s(&wt)).unwrap(),
            Untrusted::Removed
        );
        let v: Value = serde_json::from_slice(&fs::read(&cfg).unwrap()).unwrap();
        let p = v["projects"].as_object().unwrap();
        assert!(!p.contains_key(&s(&wt)));
        assert!(!p.contains_key(&format!("{}/", s(&wt))));
        assert_eq!(p[&s(&via_link)], serde_json::json!({"history": [1]}));
        assert_eq!(p[&s(&root)]["hasTrustDialogAccepted"], true);
        assert_eq!(
            p[&s(&real.join("link/r/.claude/worktrees/t-10"))]["hasTrustDialogAccepted"],
            true
        );

        let before = fs::read(&cfg).unwrap();
        assert!(untrust_worktree(&cfg, &s(&root), &s(&real.join("link/r"))).is_err());
        assert!(untrust_worktree(&cfg, &s(&root), &s(&real.join("link"))).is_err());
        assert_eq!(fs::read(&cfg).unwrap(), before);
    }
}
