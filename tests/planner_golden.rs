//! The planner and builder-plan specs are byte for byte what they were before prompt tests, for
//! a task outside any test. `UPDATE_GOLDEN=1` rewrites the files under `tests/golden`.

use sr::spec::{AuthorBlock, PlanFindingsInfo, ReplanInfo, TaskInfo};
use std::path::PathBuf;

fn info<'a>(rules: Option<&'a str>, target: Option<&'a str>) -> TaskInfo<'a> {
    TaskInfo {
        task_ref: "T-7",
        title: "Add the widget",
        kind: "build",
        worktree: "/work/repo/.claude/worktrees/t-7",
        branch: "sr/t-7",
        brief: "Add a widget.\nKeep it small.",
        house_rules: rules,
        target_dir: target,
        local_base: None,
        jj_workers: false,
    }
}

/// Replaces each run of 32 hex digits, the random nonce, with `NONCE`.
fn normalise(text: &str) -> String {
    let bytes = text.as_bytes();
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let mut j = i;
        while j < bytes.len() && hex(bytes[j]) {
            j += 1;
        }
        if j - i == 32 {
            out.push_str("NONCE");
            i = j;
        } else if j > i {
            out.push_str(&text[i..j]);
            i = j;
        } else {
            let c = text[i..].chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

fn golden(name: &str, text: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/golden")
        .join(format!("{name}.md"));
    let got = normalise(text);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&path, &got).unwrap();
    }
    let want = std::fs::read_to_string(&path).unwrap();
    assert!(got == want, "{name} differs from {}", path.display());
}

const FINDINGS: &str = "1. [blocker] a.rs:1 - the plan misses a case\n";
const REPLAN_BLOCK: &str = "Why (the user): the approach was wrong.\n";

#[test]
fn planner_golden_plain_planner() {
    golden(
        "planner_plain",
        &sr::spec::render_planner(&info(None, None), None).unwrap(),
    );
}

#[test]
fn planner_golden_plain_builder_plan() {
    golden(
        "builder_plan_plain",
        &sr::spec::render_builder_plan(&info(None, None), None).unwrap(),
    );
}

#[test]
fn planner_golden_with_findings_planner() {
    let f = PlanFindingsInfo {
        rev: 2,
        sha: "0123456789ab",
        findings: FINDINGS,
    };
    golden(
        "planner_findings",
        &sr::spec::render_planner(&info(None, None), Some(&AuthorBlock::Findings(&f))).unwrap(),
    );
}

#[test]
fn planner_golden_with_findings_builder_plan() {
    let f = PlanFindingsInfo {
        rev: 2,
        sha: "0123456789ab",
        findings: FINDINGS,
    };
    golden(
        "builder_plan_findings",
        &sr::spec::render_builder_plan(&info(None, None), Some(&AuthorBlock::Findings(&f)))
            .unwrap(),
    );
}

#[test]
fn planner_golden_with_replan_planner() {
    let r = ReplanInfo {
        rev: 3,
        sha: "0123456789ab",
        block: REPLAN_BLOCK,
    };
    golden(
        "planner_replan",
        &sr::spec::render_planner(&info(None, None), Some(&AuthorBlock::Replan(&r))).unwrap(),
    );
}

#[test]
fn planner_golden_with_replan_builder_plan() {
    let r = ReplanInfo {
        rev: 3,
        sha: "0123456789ab",
        block: REPLAN_BLOCK,
    };
    golden(
        "builder_plan_replan",
        &sr::spec::render_builder_plan(&info(None, None), Some(&AuthorBlock::Replan(&r))).unwrap(),
    );
}

#[test]
fn planner_golden_with_house_rules_and_target_dir_planner() {
    let t = info(Some("Keep commits small."), Some("/work/target/t-7"));
    golden(
        "planner_rules",
        &sr::spec::render_planner(&t, None).unwrap(),
    );
}

#[test]
fn planner_golden_with_house_rules_and_target_dir_builder_plan() {
    let t = info(Some("Keep commits small."), Some("/work/target/t-7"));
    golden(
        "builder_plan_rules",
        &sr::spec::render_builder_plan(&t, None).unwrap(),
    );
}

#[test]
fn planner_golden_with_jj_workers_planner() {
    let t = TaskInfo {
        jj_workers: true,
        ..info(Some("Keep commits small."), None)
    };
    golden("planner_jj", &sr::spec::render_planner(&t, None).unwrap());
}

#[test]
fn planner_golden_with_jj_workers_builder_plan() {
    let t = TaskInfo {
        jj_workers: true,
        ..info(Some("Keep commits small."), None)
    };
    golden(
        "builder_plan_jj",
        &sr::spec::render_builder_plan(&t, None).unwrap(),
    );
}
