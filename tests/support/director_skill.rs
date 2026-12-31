//! The Director skill is SKILL.md plus the files it links under `references/`. Shared by
//! `tests/docs.rs` and `tests/cli.rs`, so every check that reads the skill reads all of it.

#![allow(dead_code)]

pub const SKILL: &str = include_str!("../../skills/overseer-coordinator/SKILL.md");

/// Every file under `skills/overseer-coordinator/references/`, by file name.
pub const REFERENCES: [(&str, &str); 19] = [
    (
        "chats.md",
        include_str!("../../skills/overseer-coordinator/references/chats.md"),
    ),
    (
        "checks.md",
        include_str!("../../skills/overseer-coordinator/references/checks.md"),
    ),
    (
        "closing-questions.md",
        include_str!("../../skills/overseer-coordinator/references/closing-questions.md"),
    ),
    (
        "decisions.md",
        include_str!("../../skills/overseer-coordinator/references/decisions.md"),
    ),
    (
        "disk-space.md",
        include_str!("../../skills/overseer-coordinator/references/disk-space.md"),
    ),
    (
        "doc-tasks.md",
        include_str!("../../skills/overseer-coordinator/references/doc-tasks.md"),
    ),
    (
        "goals.md",
        include_str!("../../skills/overseer-coordinator/references/goals.md"),
    ),
    (
        "models.md",
        include_str!("../../skills/overseer-coordinator/references/models.md"),
    ),
    (
        "other-items.md",
        include_str!("../../skills/overseer-coordinator/references/other-items.md"),
    ),
    (
        "other-workspaces.md",
        include_str!("../../skills/overseer-coordinator/references/other-workspaces.md"),
    ),
    (
        "plan-approval.md",
        include_str!("../../skills/overseer-coordinator/references/plan-approval.md"),
    ),
    (
        "prompt-tests.md",
        include_str!("../../skills/overseer-coordinator/references/prompt-tests.md"),
    ),
    (
        "round-limits.md",
        include_str!("../../skills/overseer-coordinator/references/round-limits.md"),
    ),
    (
        "setup.md",
        include_str!("../../skills/overseer-coordinator/references/setup.md"),
    ),
    (
        "stacks.md",
        include_str!("../../skills/overseer-coordinator/references/stacks.md"),
    ),
    (
        "stops.md",
        include_str!("../../skills/overseer-coordinator/references/stops.md"),
    ),
    (
        "task-worktrees.md",
        include_str!("../../skills/overseer-coordinator/references/task-worktrees.md"),
    ),
    (
        "validation-gate.md",
        include_str!("../../skills/overseer-coordinator/references/validation-gate.md"),
    ),
    (
        "watches.md",
        include_str!("../../skills/overseer-coordinator/references/watches.md"),
    ),
];

/// SKILL.md followed by each reference file.
pub fn director_skill() -> String {
    let mut all = SKILL.to_owned();
    for (_, text) in REFERENCES {
        all.push('\n');
        all.push_str(text);
    }
    all
}
