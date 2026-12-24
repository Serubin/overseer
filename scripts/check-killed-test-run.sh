#!/bin/sh
# check-killed-test-run.sh: kills a running `cargo test` and checks that nothing it started survives.
# usage: check-killed-test-run.sh
# Signals only pids it started or recorded as descendants of its own cargo; a bystander `sleep`
# it also starts must survive.

cd "$(dirname "$0")/.." || exit 1

cargo test --locked --no-run || exit 1

bystander=""
cargo_pid=""
recorded=""

# Every pid at or below $1, parents first.
tree_of() {
  ps -A -o pid=,ppid= | awk -v root="$1" '
    { kid[$2] = kid[$2] " " $1 }
    END {
      q[1] = root; n = 1
      for (i = 1; i <= n; i++) {
        m = split(kid[q[i]], c, " ")
        for (j = 1; j <= m; j++) q[++n] = c[j]
      }
      for (i = 1; i <= n; i++) print q[i]
    }'
}

alive() { kill -0 "$1" 2>/dev/null; }

cleanup() {
  trap - EXIT
  [ -n "$bystander" ] && kill "$bystander" 2>/dev/null
  if [ "$failed" = 1 ]; then
    for p in $recorded $cargo_pid; do alive "$p" && kill -KILL "$p" 2>/dev/null; done
  fi
}
failed=0
trap cleanup EXIT
trap 'failed=1; exit 1' INT TERM

fail() {
  echo "FAIL: $*" >&2
  failed=1
  exit 1
}

sleep 300 &
bystander=$!

cargo test --locked --test cli >/dev/null 2>&1 &
cargo_pid=$!

# The test binary is cargo's child; wait for it to start something of its own.
bin=""
deadline=$(($(date +%s) + 180))
while [ "$(date +%s)" -lt "$deadline" ]; do
  alive "$cargo_pid" || fail "cargo exited before the test binary started a process"
  for p in $(tree_of "$cargo_pid"); do
    [ "$p" = "$cargo_pid" ] && continue
    case "$(ps -o command= -p "$p" 2>/dev/null)" in
      */cli-*) bin=$p; break ;;
    esac
  done
  if [ -n "$bin" ] && [ "$(tree_of "$bin" | wc -l)" -gt 1 ]; then
    break
  fi
  sleep 0.2
done
[ -n "$bin" ] || fail "no test binary under cargo (pid $cargo_pid)"
[ "$(tree_of "$bin" | wc -l)" -gt 1 ] || fail "the test binary $bin never started a process"

recorded=$(tree_of "$bin" | tr '\n' ' ')
echo "killing cargo $cargo_pid; test binary $bin and its processes: $recorded"
kill -KILL "$cargo_pid"
wait "$cargo_pid" 2>/dev/null

deadline=$(($(date +%s) + 15))
while :; do
  left=""
  for p in $recorded; do alive "$p" && left="$left $p"; done
  [ -z "$left" ] && break
  [ "$(date +%s)" -lt "$deadline" ] || fail "still running 15s after cargo was killed:$left"
  sleep 0.2
done
alive "$bystander" || fail "the bystander sleep $bystander was killed"
echo "ok: nothing left running, the bystander survived"
