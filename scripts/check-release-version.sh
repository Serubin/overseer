#!/usr/bin/env bash
# Fail unless the vX.Y.Z tag in $1 matches the sr package version in Cargo.toml.
# usage: scripts/check-release-version.sh <tag>
set -euo pipefail

if [[ $# -ne 1 ]]; then
  echo "usage: $0 <tag>" >&2
  exit 2
fi
tag=$1

stable='^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$'
if ! [[ $tag =~ $stable ]]; then
  echo "::error::tag is not a stable vX.Y.Z release tag" >&2
  exit 1
fi

version=$(cargo metadata --no-deps --format-version 1 --locked \
  | jq -r '.packages[] | select(.name == "sr") | .version')
if [[ -z $version ]]; then
  echo "::error::could not read the sr version from Cargo.toml" >&2
  exit 1
fi

if [[ $tag != "v$version" ]]; then
  echo "::error::tag $tag does not match Cargo.toml version $version" >&2
  exit 1
fi
echo "tag $tag matches Cargo.toml version $version"
