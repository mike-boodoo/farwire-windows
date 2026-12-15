#!/usr/bin/env bash
# Prints the version CI builds farwire as, or nothing for a build that isn't a release.
#
# Every push to main is a release: <major>.<minor> from plugin/Cargo.toml, then this
# workflow's run number, which only grows (0.1.57, 0.1.58, ...). Bump the minor in
# plugin/Cargo.toml to start 0.2.x. A pushed tag vX.Y.Z is released as X.Y.Z.
# Pull requests and other branches build as <Cargo version>-dev and aren't released.
set -euo pipefail
cargo_toml="$(dirname "$0")/../plugin/Cargo.toml"
base="$(sed -n 's/^version = "\([0-9]*\)\.\([0-9]*\)\..*"/\1.\2/p' "$cargo_toml" | head -n 1)"
if [ -z "$base" ]; then
  echo "no version in $cargo_toml" >&2
  exit 1
fi
if [ "${GITHUB_REF_TYPE:-}" = tag ] && [[ "${GITHUB_REF_NAME:-}" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "${GITHUB_REF_NAME#v}"
elif [ "${GITHUB_EVENT_NAME:-}" = push ] && [ "${GITHUB_REF:-}" = refs/heads/main ]; then
  echo "$base.${GITHUB_RUN_NUMBER:?}"
fi
