#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# openshell-rev.sh: the ai-openshell/openshell commit this repository is pinned to.
#
# Usage: openshell-rev.sh [print|check]
#
# The pin is the `rev` of the OpenShell git dependencies in every Cargo.toml (the root workspace
# and the test workspaces under tests/), which Cargo.lock resolves to a full commit SHA. The
# workflows take the commit for tmachine and the test-inputs bundle from here, so there is no
# other copy to keep in step.
#
#   print  (default) check, then print the commit.
#   check  exit non-zero, naming the file and value, unless every Cargo.toml dependency has a
#          `rev` of a full commit SHA, every Cargo.lock resolves OpenShell to that SHA, and all of
#          them are the same commit.
#
# To move the pin, run openshell-bump.sh <sha>, which changes every `rev`, runs `cargo update` for
# the OpenShell packages in each workspace and then this script (see CONTRIBUTING.md).
set -euo pipefail

mode="${1:-print}"
case "$mode" in
print | check) ;;
*)
  echo "usage: ${0##*/} [print|check]" >&2
  exit 2
  ;;
esac

cd "$(git rev-parse --show-toplevel)"

# Matches the repository with or without a .git suffix.
repo='https://github\.com/ai-openshell/openshell(\.git)?'
sha='[0-9a-f]{40}'

errors=0
fail() {
  echo "error: $*" >&2
  errors=$((errors + 1))
}

# "<file> <sha>" for every pin found.
pins=()

while IFS= read -r manifest; do
  # Every dependency on the OpenShell repository must be pinned to a full SHA: a tag, branch or
  # short revision would make the commit ambiguous for the workflows.
  while IFS= read -r line; do
    if [[ $line =~ rev[[:space:]]*=[[:space:]]*\"($sha)\" ]]; then
      pins+=("$manifest ${BASH_REMATCH[1]}")
    else
      fail "$manifest: an OpenShell git dependency has no rev of a full commit SHA: $line"
    fi
  done < <(grep -E "git[[:space:]]*=[[:space:]]*\"$repo\"" "$manifest" | grep -vE '^[[:space:]]*(#|repository[[:space:]]*=)' || true)
done < <(git ls-files '*Cargo.toml')

while IFS= read -r lock; do
  while IFS= read -r sources; do
    [ -n "$sources" ] || continue
    pins+=("$lock $sources")
  done < <(grep -oE "git[+]${repo}[^\"]*#${sha}" "$lock" | sed -E 's/.*#//' | sort -u)
done < <(git ls-files '*Cargo.lock')

if [ ${#pins[@]} -eq 0 ]; then
  fail "no OpenShell git dependency found in any Cargo.toml"
fi

rev=""
for pin in ${pins[@]+"${pins[@]}"}; do
  file="${pin% *}"
  value="${pin##* }"
  if [ -z "$rev" ]; then
    rev="$value"
    first="$file"
  elif [ "$value" != "$rev" ]; then
    fail "$file pins OpenShell at $value, but $first pins it at $rev"
  fi
done

if [ "$errors" -ne 0 ]; then
  echo "the OpenShell pins disagree; see CONTRIBUTING.md (OpenShell versions)" >&2
  exit 1
fi

if [ "$mode" = print ]; then
  echo "$rev"
fi
