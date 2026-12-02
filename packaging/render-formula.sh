#!/usr/bin/env bash
# Render packaging/overseer.rb.in to stdout for one release.
# usage: packaging/render-formula.sh <version> <arm64_sha256> <x86_64_sha256>
set -euo pipefail

if [[ $# -ne 3 ]]; then
  echo "usage: $0 <version> <arm64_sha256> <x86_64_sha256>" >&2
  exit 2
fi
version=$1
arm_sha=$2
intel_sha=$3

semver='^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
sha='^[0-9a-f]{64}$'
[[ $version =~ $semver ]] || { echo "invalid version" >&2; exit 1; }
[[ $arm_sha =~ $sha ]] || { echo "invalid arm64 sha256" >&2; exit 1; }
[[ $intel_sha =~ $sha ]] || { echo "invalid x86_64 sha256" >&2; exit 1; }

template="$(dirname "${BASH_SOURCE[0]}")/overseer.rb.in"
out=$(sed \
  -e "s/@VERSION@/$version/g" \
  -e "s/@ARM_SHA256@/$arm_sha/g" \
  -e "s/@INTEL_SHA256@/$intel_sha/g" \
  "$template")

if grep -qE '@[A-Z0-9_]+@' <<<"$out"; then
  echo "unreplaced placeholder in rendered formula" >&2
  exit 1
fi
printf '%s\n' "$out"
