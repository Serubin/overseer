## jj workspace

This worktree is a jj workspace. Its git HEAD is detached on purpose. Do not attach it.

- Commit only through `/commit`, and name the paths. Run `jj st` first.
- Never create or move bookmarks. sr moves `{{ branch }}` for you.
- Never run `jj undo --allow-cross-workspace`, `jj op revert`, `jj op restore`, `jj op abandon`,
  `jj workspace add`, `jj workspace remove`, `jj workspace forget`, `jj workspace rename` or
  `jj git push`.
- Never touch another task's commits or bookmarks.
- When sr says this workspace is stale, run `jj workspace update-stale`.
