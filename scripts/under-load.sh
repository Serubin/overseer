#!/bin/sh
# under-load.sh: runs a command beside one busy loop per core, for at most SECS seconds.
# usage: under-load.sh SECS CMD [ARG...]
# Exits with CMD's status, or 124 after stopping CMD's process tree when SECS passes first.
# Signals only pids it started: the loops, its timer, and CMD with the processes below it.

if [ $# -lt 2 ]; then
  echo "usage: under-load.sh SECS CMD [ARG...]" >&2
  exit 2
fi
secs=$1
shift

loops=""
timer=""
cmd=""
timedout=0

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

# Freezes each new member of the tree first so none can exit or start more, then kills it.
kill_tree() {
  frozen=" "
  while :; do
    fresh=""
    for p in $(tree_of "$1"); do
      case "$frozen" in *" $p "*) ;; *) fresh="$fresh $p" ;; esac
    done
    [ -z "$fresh" ] && break
    for p in $fresh; do
      kill -STOP "$p" 2>/dev/null
      frozen="$frozen$p "
    done
  done
  for p in $(tree_of "$1"); do kill -KILL "$p" 2>/dev/null; done
}

cleanup() {
  trap - EXIT
  [ -n "$timer" ] && kill "$timer" 2>/dev/null
  for p in $loops; do kill "$p" 2>/dev/null; done
}
trap cleanup EXIT
trap '[ -n "$cmd" ] && kill_tree "$cmd"; exit 143' INT TERM
trap 'timedout=1; kill_tree "$cmd"' USR1

cores=$(getconf _NPROCESSORS_ONLN)
i=0
while [ "$i" -lt "$cores" ]; do
  (while :; do :; done) &
  loops="$loops $!"
  i=$((i + 1))
done

"$@" &
cmd=$!

parent=$$
(
  trap 'kill "$nap" 2>/dev/null' TERM
  sleep "$secs" &
  nap=$!
  wait "$nap" && kill -USR1 "$parent"
) &
timer=$!

wait "$cmd"
rc=$?
if [ "$timedout" = 1 ]; then
  wait "$cmd" 2>/dev/null
  echo "under-load.sh: stopped the command after ${secs}s" >&2
  rc=124
fi
exit "$rc"
