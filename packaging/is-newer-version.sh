#!/usr/bin/env bash
# Exit 0 if <candidate> is strictly newer than <current>, 1 if not, 2 on malformed input.
# usage: packaging/is-newer-version.sh <current> <candidate>
set -euo pipefail

version='^[0-9]+\.[0-9]+\.[0-9]+$'
if [[ $# -ne 2 || ! $1 =~ $version || ! $2 =~ $version ]]; then
  echo "usage: $0 <current> <candidate>, both X.Y.Z" >&2
  exit 2
fi
[[ $1 != "$2" ]] || exit 1

# sort -V compares the dot-separated fields as integers, so 2026.9.x sorts before 2026.10.x.
oldest=$(printf '%s\n%s\n' "$1" "$2" | sort -V | head -n 1)
[[ $oldest == "$1" ]]
