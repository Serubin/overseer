# Tasks in other workspaces

Task and question ids are global: every workspace shares one `T-n` and `Q-n` sequence. To
stop a mistyped id from reaching into another repo, `sr task start|done|cancel|cleanup`,
`sr answer` and `sr note` refuse a task (or a question's task) whose workspace is neither the
current one nor in the same project (`sr init --project`; see the README, "Projects and roles").
The error names the task, its title, its workspace and yours. The current workspace is
`SR_WORKSPACE` if set, else the workspace or task worktree enclosing the current directory.

- If you really mean that task, rerun with `--confirm-workspace <path or Orca id>` naming
  **the task's** workspace. A value naming any other workspace is refused, so the flag only
  works when you know where the task lives. Each confirmed action is recorded on the task as
  a `cross_workspace` event naming the workspace you acted from.
- Outside every registered workspace, a typed id always needs `--confirm-workspace`. A
  worker's own task from `SR_TASK` or its worktree needs nothing.
- `sr task show` works for any task. When the task is elsewhere it starts with a `!!` line
  naming its workspace; `--json` carries `workspace`, `current_workspace` and
  `other_workspace`.
