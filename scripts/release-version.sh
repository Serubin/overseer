#!/usr/bin/env bash
# Print the CalVer YYYY.M.RUN of a release run.
# usage: scripts/release-version.sh <created_at> <run_number>
set -euo pipefail

if [[ $# -ne 2 ]]; then
  echo "usage: $0 <created_at> <run_number>" >&2
  exit 2
fi

stamp='^([1-9][0-9]{3})-(0[1-9]|1[0-2])-(0[1-9]|[12][0-9]|3[01])T([01][0-9]|2[0-3]):[0-5][0-9]:[0-5][0-9]Z$'
run='^[1-9][0-9]*$'
[[ $2 =~ $run ]] || { echo "invalid run number" >&2; exit 1; }
[[ $1 =~ $stamp ]] || { echo "invalid created_at" >&2; exit 1; }
printf '%s.%d.%s\n' "${BASH_REMATCH[1]}" "$((10#${BASH_REMATCH[2]}))" "$2"
