#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# open-openshell-bump-pr.sh: open the pull request that moves the OpenShell pin to <sha>.
#
# Usage: open-openshell-bump-pr.sh <sha> [--dry-run]
#
# Run from the root of a clone whose origin is ai-openshell/desktop; the OpenShell Pin Bump
# workflow runs it with a GitHub App token in GH_TOKEN. Stops unless <sha> is on OpenShell's main.
# Does nothing when origin/main pins <sha> already or when branch openshell-pin/<sha> or a pull
# request from it (in any state) exists, so a rerun never opens a second pull request. Otherwise
# builds the branch from origin/main in a temporary worktree with hack/openshell-bump.sh (exit 3
# without a test-inputs bundle, 4 when the token can't read it), commits it with a sign-off, pushes
# it and opens the pull request against main. --dry-run prints the pull request instead of pushing.
set -euo pipefail

desktop=ai-openshell/desktop
openshell=ai-openshell/openshell

sha=${1:-}
dry=0
[ "${2:-}" != --dry-run ] || dry=1
if ! [[ $sha =~ ^[0-9a-f]{40}$ ]] || [ $# -gt 2 ] || { [ $# -eq 2 ] && [ "$dry" -eq 0 ]; }; then
  echo "usage: ${0##*/} <full 40-character lowercase commit SHA> [--dry-run]" >&2
  exit 2
fi
branch=openshell-pin/$sha
title="build(deps): bump the OpenShell pin to ${sha:0:8}"
hack="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

status=$(gh api "repos/$openshell/compare/main...$sha" --jq .status)
case $status in
identical | behind) ;;
*) echo "error: $sha is not on $openshell main ($status)" >&2; exit 1 ;;
esac

prs=$(gh pr list -R "$desktop" --head "$branch" --state all --json url --jq '.[].url')
if [ -n "$prs" ]; then
  echo "A pull request from $branch exists already: $prs"
  exit 0
fi
if [ -n "$(git ls-remote --heads origin "refs/heads/$branch")" ]; then
  echo "error: branch $branch exists without a pull request; open one from it or delete it" >&2
  exit 1
fi

git fetch --quiet origin main
work=$(mktemp -d)
trap 'git worktree remove --force "$work/wt" >/dev/null 2>&1 || true; rm -rf "$work"' EXIT
git worktree add --quiet --detach "$work/wt" origin/main
cd "$work/wt"

old=$("$hack/openshell-rev.sh")
if [ "$old" = "$sha" ]; then
  echo "main pins OpenShell at $sha already."
  exit 0
fi
"$hack/openshell-bump.sh" "$sha"
if git diff --name-only | grep -vE '(^|/)Cargo\.(toml|lock)$'; then
  echo "error: the bump changed the files above besides Cargo.toml and Cargo.lock" >&2
  exit 1
fi
git commit --quiet --all --signoff -m "$title" -m "Move the OpenShell pin from $old to $sha."

body="$work/body.md"
cat >"$body" <<EOF
Moves the OpenShell pin from \`$old\` to [\`$sha\`](https://github.com/$openshell/commit/$sha) ([changes](https://github.com/$openshell/compare/$old...$sha)), made with \`hack/openshell-bump.sh\`. Its test-inputs bundle exists.

\`\`\`
$(git diff --stat HEAD^ HEAD)
\`\`\`
EOF

if [ "$dry" -eq 1 ]; then
  echo "dry-run: would push $(git rev-parse HEAD) to $branch and open \"$title\":"
  cat "$body"
  exit 0
fi
git push --quiet origin "HEAD:refs/heads/$branch"
gh pr create -R "$desktop" --base main --head "$branch" --title "$title" --body-file "$body"
