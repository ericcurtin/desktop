#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# openshell-bump.sh: move the OpenShell pin to another ai-openshell/openshell commit.
#
# Usage: openshell-bump.sh <sha>
#
# In the current checkout: checks with ORAS that ghcr.io/ai-openshell/openshell/test-inputs:<sha>
# exists (read with GHCR_TOKEN, or else the `gh` login's token; either needs read:packages), sets
# the `rev` of every OpenShell git dependency in every tracked Cargo.toml, lets Cargo re-resolve each
# workspace with a Cargo.lock (only the changed git source moves), and checks the result with
# openshell-rev.sh. Commits nothing.
#
# Exit status: 0 done, or the pin is <sha> already; 2 usage; 3 no bundle for <sha>; 4 the token
# can't read the bundle; 1 any other failure.
set -euo pipefail

sha=${1:-}
if [ $# -ne 1 ] || ! [[ $sha =~ ^[0-9a-f]{40}$ ]]; then
  echo "usage: ${0##*/} <full 40-character lowercase commit SHA>" >&2
  exit 2
fi

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$(git rev-parse --show-toplevel)"

if [ -n "$(git status --porcelain -- '*Cargo.toml' '*Cargo.lock')" ]; then
  echo "error: Cargo.toml or Cargo.lock files have uncommitted changes" >&2
  exit 1
fi

old=$("$here/openshell-rev.sh")
if [ "$old" = "$sha" ]; then
  echo "The OpenShell pin is $sha already."
  exit 0
fi

# The bundle the Driver Build and Test workflow pulls for the pinned commit.
ref="ghcr.io/ai-openshell/openshell/test-inputs:$sha"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
token=${GHCR_TOKEN:-$(gh auth token 2>/dev/null || true)}
if ! err=$(printf '%s' "$token" |
  oras login ghcr.io --registry-config "$tmp/auth.json" -u x-access-token --password-stdin 2>&1 >/dev/null) ||
  ! err=$(oras resolve --registry-config "$tmp/auth.json" "$ref" 2>&1 >/dev/null); then
  case $err in
  *"not found"*)
    echo "error: $ref does not exist; OpenShell publishes it from Release Dev runs on main" >&2
    exit 3
    ;;
  *denied* | *unauthorized* | *401* | *403*)
    echo "error: the token can't read $ref (it needs read:packages): $err" >&2
    exit 4
    ;;
  *)
    echo "error: looking up $ref failed: $err" >&2
    exit 1
    ;;
  esac
fi

echo "Moving the OpenShell pin from $old to $sha."
# Rewrites every `rev` equal to the old commit, not only the OpenShell dependencies'; the
# openshell-rev.sh check below fails if that left any OpenShell pin behind or disagreeing.
git ls-files '*Cargo.toml' | while IFS= read -r manifest; do
  sed -i.bak -E "/^[[:space:]]*(#|repository)/!s/(rev[[:space:]]*=[[:space:]]*\")$old\"/\\1$sha\"/" "$manifest"
  rm -f "$manifest.bak"
done
git ls-files '*Cargo.lock' | while IFS= read -r lock; do
  cargo metadata --quiet --format-version 1 --manifest-path "$(dirname "$lock")/Cargo.toml" >/dev/null
done

"$here/openshell-rev.sh" check
git diff --stat
