//! What a person reads says "Director"; what is typed or stored keeps the old name (D-49).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn sr_help(path: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_sr"))
        .args(path)
        .arg("--help")
        .output()
        .unwrap();
    assert!(out.status.success(), "sr {} --help", path.join(" "));
    String::from_utf8(out.stdout).unwrap()
}

fn walk_help(path: &[&str], out: &mut Vec<(String, String)>) {
    let help = sr_help(path);
    let commands = help.split_once("Commands:\n").map_or("", |(_, c)| c);
    let names: Vec<String> = commands
        .lines()
        .take_while(|l| l.starts_with("  "))
        .filter(|l| !l.starts_with("   "))
        .filter_map(|l| l.split_whitespace().next())
        .filter(|n| *n != "help")
        .map(str::to_owned)
        .collect();
    out.push((format!("sr {}", path.join(" ")), help));
    for name in names {
        walk_help(&[path, &[name.as_str()]].concat(), out);
    }
}

/// Every occurrence of "coordinator" (any case) in `text` once the `allowed` substrings are blanked.
fn leftovers(text: &str, allowed: &[&str]) -> Vec<String> {
    let mut blanked = text.to_owned();
    for a in allowed {
        blanked = blanked.replace(a, &" ".repeat(a.len()));
    }
    let lower = blanked.to_lowercase();
    lower
        .match_indices("coordinator")
        .map(|(i, _)| {
            let from = i.saturating_sub(40);
            let to = (i + 50).min(blanked.len());
            blanked
                .get(from..to)
                .unwrap_or(&blanked[i..i + 11])
                .replace('\n', " ")
        })
        .collect()
}

/// `coordinator.<key>` is a settings name; it is typed, so it stays.
fn without_setting_names(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("coordinator.") {
        let after = &rest[i + "coordinator.".len()..];
        if after.starts_with(|c: char| c.is_ascii_lowercase()) {
            out.push_str(&rest[..i]);
            let end = after
                .find(|c: char| !(c.is_ascii_lowercase() || c == '_'))
                .unwrap_or(after.len());
            out.push_str(&" ".repeat("coordinator.".len() + end));
            rest = &after[end..];
        } else {
            out.push_str(&rest[..i + "coordinator.".len()]);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[test]
fn help_text_says_director() {
    let mut all = Vec::new();
    walk_help(&[], &mut all);
    assert!(all.len() > 100, "only {} help pages", all.len());
    let mut bad = Vec::new();
    for (name, help) in &all {
        let text = without_setting_names(help);
        for l in leftovers(&text, &["overseer-coordinator"]) {
            bad.push(format!("{name}: ...{l}..."));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The string literals of Rust source outside comments and char literals.
fn string_literals(src: &str) -> Vec<String> {
    let b: Vec<char> = src.chars().collect();
    let (mut i, mut out) = (0, Vec::new());
    while i < b.len() {
        match b[i] {
            '/' if b.get(i + 1) == Some(&'/') => {
                while i < b.len() && b[i] != '\n' {
                    i += 1;
                }
            }
            '/' if b.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == '*' && b[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
            }
            'r' if matches!(b.get(i + 1), Some('"' | '#'))
                && (i == 0 || !(b[i - 1].is_alphanumeric() || b[i - 1] == '_')) =>
            {
                let mut j = i + 1;
                while b.get(j) == Some(&'#') {
                    j += 1;
                }
                if b.get(j) != Some(&'"') {
                    i += 1;
                    continue;
                }
                let hashes = j - i - 1;
                let close: String = std::iter::once('"')
                    .chain(std::iter::repeat_n('#', hashes))
                    .collect();
                let start = j + 1;
                let mut k = start;
                while k < b.len() && !b[k..].starts_with(&close.chars().collect::<Vec<_>>()) {
                    k += 1;
                }
                out.push(b[start..k].iter().collect());
                i = k + close.len();
            }
            '"' => {
                let mut s = String::new();
                i += 1;
                while i < b.len() && b[i] != '"' {
                    if b[i] == '\\' {
                        if b.get(i + 1) == Some(&'\n') {
                            i += 2;
                            while b.get(i).is_some_and(|c| c.is_whitespace()) {
                                i += 1;
                            }
                            continue;
                        }
                        s.push(b[i]);
                        i += 1;
                    }
                    s.push(b[i]);
                    i += 1;
                }
                out.push(s);
                i += 1;
            }
            '\'' => {
                // A char literal ('"', '\'', 'x') or a lifetime; either way no string starts here.
                if b.get(i + 1) == Some(&'\\') {
                    i += 3;
                    while i < b.len() && b[i] != '\'' {
                        i += 1;
                    }
                } else if b.get(i + 2) == Some(&'\'') {
                    i += 2;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    out
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

/// The typed or stored uses of the old name: actor values, settings, and the handle Orca returns.
const TYPED: [&str; 7] = [
    "\"coordinator\"",
    "'coordinator'",
    "coordinator_handle",
    "COORDINATOR",
    "overseer-coordinator",
    "[coordinator]",
    "coordinator.",
];

/// Lines sr sends to a worker keep the name, as Orca's own worker preamble does.
const FOR_WORKERS: [(&str, &str); 7] = [
    (
        "flow.rs",
        "Ask the coordinator with `orca orchestration ask`",
    ),
    (
        "flow.rs",
        "ask the coordinator for approval with `orca orchestration ask`",
    ),
    ("flow.rs", "The coordinator sees it before the gate"),
    ("doc.rs", "the coordinator runs it before the user sees"),
    (
        "doc.rs",
        "Ask the coordinator with `orca orchestration ask`",
    ),
    (
        "doc.rs",
        "ask the coordinator for approval with `orca orchestration ask`",
    ),
    ("spec.rs", "no coordinator chat is recorded for this task"),
];

/// The heading under which a brief carries the Director's own notes.
const BRIEF_HEADING: &str = "## Coordinator's notes";

#[test]
fn source_messages_say_director() {
    let mut files = Vec::new();
    rust_files(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src").as_path(),
        &mut files,
    );
    assert!(files.len() > 50);
    let mut bad = Vec::new();
    for f in files {
        let src = fs::read_to_string(&f).unwrap();
        let live = src.split("\n#[cfg(test)]").next().unwrap();
        let name = f.file_name().unwrap().to_str().unwrap();
        let mut allowed: Vec<&str> = TYPED.to_vec();
        allowed.push(BRIEF_HEADING);
        allowed.extend(
            FOR_WORKERS
                .iter()
                .filter(|(n, _)| *n == name)
                .map(|(_, s)| *s),
        );
        for lit in string_literals(live) {
            // The actor value: `store::add_event(.., "coordinator", ..)`.
            if lit == "coordinator" {
                continue;
            }
            for l in leftovers(&lit, &allowed) {
                bad.push(format!("{name}: ...{l}..."));
            }
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// The frontmatter value of `key` in a skill file.
fn frontmatter<'a>(skill: &'a str, key: &str) -> &'a str {
    let head = skill
        .strip_prefix("---\n")
        .unwrap()
        .split("\n---")
        .next()
        .unwrap();
    head.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}: ")))
        .unwrap_or_else(|| panic!("no {key} in the frontmatter"))
}

/// The `sr` commands the Chief of Staff may name: it reads, routes and asks, and does no more.
const CHIEF_COMMANDS: [&str; 8] = [
    "",
    "role claim",
    "overview",
    "handoff add",
    "handoff show",
    "handoff list",
    "needs show",
    "needs answer",
];

#[test]
fn chief_skill_stands_alone() {
    let skill = include_str!("../skills/overseer-chief-of-staff/SKILL.md");
    assert!(skill.len() < 12 * 1024, "{} bytes", skill.len());
    assert!(!skill.contains("skills/overseer-coordinator"));
    assert!(
        !skill.contains("```"),
        "code spans only: every command is checked"
    );
    let mut named = 0;
    for span in skill.split('`').skip(1).step_by(2) {
        let words: Vec<&str> = span.split_whitespace().collect();
        if words.first() != Some(&"sr") {
            continue;
        }
        let path = words[1..]
            .iter()
            .take_while(|w| w.starts_with(|c: char| c.is_ascii_lowercase()))
            .copied()
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            CHIEF_COMMANDS
                .iter()
                .any(|c| path == *c || (!c.is_empty() && path.starts_with(&format!("{c} ")))),
            "the Chief of Staff skill names `{span}`"
        );
        named += 1;
    }
    assert!(named >= 8, "only {named} commands");
}

#[test]
fn skill_descriptions_split_the_chats() {
    let director = include_str!("../skills/overseer-coordinator/SKILL.md");
    assert_eq!(frontmatter(director, "name"), "overseer-coordinator");
    let d = frontmatter(director, "description").to_lowercase();
    assert!(d.contains("\"coordinate\""), "{d}");
    let d = d.replace("not for the chief of staff chat", "");
    for chief_only in ["what needs me", "where are we", "chief of staff"] {
        assert!(!d.contains(chief_only), "{chief_only}: {d}");
    }
    let chief = include_str!("../skills/overseer-chief-of-staff/SKILL.md");
    assert_eq!(frontmatter(chief, "name"), "overseer-chief-of-staff");
    let c = frontmatter(chief, "description").to_lowercase();
    assert!(c.contains("\"chief of staff\""), "{c}");
    assert!(!c.contains("\"coordinate\""), "{c}");
}

#[test]
fn docs_say_director() {
    let docs = [
        ("README.md", include_str!("../README.md")),
        (
            "the Director skill",
            include_str!("../skills/overseer-coordinator/SKILL.md"),
        ),
    ];
    for (name, text) in docs {
        let text = without_setting_names(text);
        let left = leftovers(
            &text,
            &[
                "overseer-coordinator",
                "[coordinator]",
                "coordinator_handle",
                BRIEF_HEADING.trim_start_matches("## "),
            ],
        );
        assert!(
            left.is_empty(),
            "{name} says coordinator:\n{}",
            left.join("\n")
        );
    }
}
