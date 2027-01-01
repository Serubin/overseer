#!/bin/sh
# compare-task-list.sh: checks that `sr task list` and the `sr ui` page match an older commit.
# usage: compare-task-list.sh BASE_SHA DB
set -eu

[ $# -eq 2 ] || { echo "usage: compare-task-list.sh BASE_SHA DB" >&2; exit 2; }
base_sha=$1
db=$(cd "$(dirname "$2")" && pwd)/$(basename "$2")
[ -f "$db" ] || { echo "no database at $db" >&2; exit 2; }
repo=$(cd "$(dirname "$0")/.." && pwd)

work=$(mktemp -d)
ui_pid=""
cleanup() {
  trap - EXIT INT TERM
  [ -n "$ui_pid" ] && kill "$ui_pid" 2>/dev/null || true
  [ -d "$work/base" ] && git -C "$repo" worktree remove --force "$work/base" || true
  rm -rf "$work"
}
trap cleanup EXIT
trap 'exit 1' INT TERM

git -C "$repo" worktree add --quiet --detach "$work/base" "$base_sha"
(cd "$work/base" && CARGO_TARGET_DIR="$work/target" cargo build --locked --quiet)
(cd "$repo" && cargo build --locked --quiet)
base_bin="$work/target/debug/sr"
head_bin="${CARGO_TARGET_DIR:-$repo/target}/debug/sr"

# A closed WAL database has no -wal and will not open read-only, so it is read as immutable.
snapshot() {
  uri="file:$(printf '%s' "$db" | sed -e 's/%/%25/g' -e 's/?/%3f/g' -e 's/#/%23/g')?immutable=1"
  for _ in 1 2 3 4 5; do
    if [ -e "$db-wal" ]; then
      sqlite3 -readonly "$db" ".backup '$1'" && return 0
    else
      # An immutable read takes no locks, so a file that changed meanwhile is read again.
      before=$(cksum <"$db")
      sqlite3 -readonly "$uri" ".backup '$1'" && [ "$(cksum <"$db")" = "$before" ] && return 0
    fi
    sleep 1
  done
  echo "could not copy $db" >&2
  return 1
}
snapshot "$work/base.db"
# Copied from the first backup, so a live database cannot move between the two.
sqlite3 "$work/base.db" ".backup '$work/head.db'"
# Without these the base takes half a minute a page; other names, so no migration meets them.
sqlite3 "$work/base.db" "CREATE INDEX IF NOT EXISTS cmp_attempt_task ON attempt(task_id);
  CREATE INDEX IF NOT EXISTS cmp_task_event_attempt ON task_event(attempt_id, kind);"

export SR_CONFIG="$work/config.toml" SR_ORCA=/usr/bin/false SR_HINT_BUDGET_MS=0

# Drops what differs between two runs of one binary, and the Orca line the base does not have.
normalize() {
  sed -E -e 's/ \(checked [0-9]+ ?(s|min|h) ago\)//g' \
    -e '/<span class="stamp">/d' -e '/<p class="heartbeat">/d' -e '/<p class="orca-warning">/d' \
    -e '/^[[:space:]]*$/d'
}

# outputs NAME BIN: writes NAME.list, NAME.repo and NAME.workspace.
outputs() {
  export SR_DB="$work/$1.db"
  (cd "$work" && "$2" task list --all --json) >"$work/$1.raw" 2>"$work/$1.err" ||
    { cat "$work/$1.err" >&2; exit 1; }
  normalize <"$work/$1.raw" >"$work/$1.list"
  : >"$work/$1.ui"
  (cd "$work" && exec "$2" ui --port 0) >"$work/$1.ui" 2>"$work/$1.ui.err" &
  ui_pid=$!
  url=""
  tries=0
  while [ -z "$url" ]; do
    url=$(sed -n 's/^sr ui: \(http:.*\)$/\1/p' "$work/$1.ui")
    [ -n "$url" ] && break
    tries=$((tries + 1))
    if [ "$tries" -gt 300 ] || ! kill -0 "$ui_pid" 2>/dev/null; then
      cat "$work/$1.ui.err" >&2
      exit 1
    fi
    sleep 0.1
  done
  token=${url##*t=}
  for group in repo workspace; do
    curl --silent --show-error --fail "$url&group=$group" >"$work/$1.page"
    sed "s/$token/TOKEN/g" "$work/$1.page" | normalize >"$work/$1.$group"
  done
  kill "$ui_pid"
  wait "$ui_pid" 2>/dev/null || true
  ui_pid=""
}

outputs base "$base_bin"
outputs head "$head_bin"

status=0
for part in list repo workspace; do
  if cmp -s "$work/base.$part" "$work/head.$part"; then
    echo "same: $part ($(wc -l <"$work/head.$part" | tr -d ' ') lines)"
  else
    echo "DIFFERENT: $part" >&2
    diff "$work/base.$part" "$work/head.$part" | head -60 >&2
    status=1
  fi
done
exit $status
