#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# openshell-bump-test.sh: offline tests for openshell-bump.sh and open-openshell-bump-pr.sh, in a
# scratch repository with a local bare origin and stubs for oras, gh and cargo. Needs git and jq.
set -euo pipefail

root=$(pwd -P)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
OLD=1111111111111111111111111111111111111111
NEW=2222222222222222222222222222222222222222
fail=0

mkdir "$tmp/bin"
# oras: STUB_ORAS is ok, missing or denied.
cat >"$tmp/bin/oras" <<'EOF'
#!/usr/bin/env bash
cat >/dev/null
case $1/${STUB_ORAS:-ok} in
resolve/missing) echo "Error: failed to resolve digest: not found" >&2; exit 1 ;;
resolve/denied) echo "Error: response status code 403: Forbidden" >&2; exit 1 ;;
esac
EOF
# gh: pull requests are lines "<branch> <url>" in $tmp/prs; compare answers STUB_COMPARE.
cat >"$tmp/bin/gh" <<'EOF'
#!/usr/bin/env bash
case "$1 $2" in
"auth token") echo token ;;
"api "*) echo "${STUB_COMPARE:-behind}" ;;
"pr list") awk -v b="$6" '$1 == b { print $2 }' "$STUB_DIR/prs" ;;
"pr create") echo "$8 https://example.test/pull/1" >>"$STUB_DIR/prs" ;;
*) exit 1 ;;
esac
EOF
# cargo metadata: point the lockfile's OpenShell source at the manifest's rev.
cat >"$tmp/bin/cargo" <<'EOF'
#!/usr/bin/env bash
dir=$(dirname "${@: -1}")
rev=$(grep -v '^#' "$dir/Cargo.toml" | grep -oE '[0-9a-f]{40}' | head -1)
sed -i.bak -E "s/#[0-9a-f]{40}/#$rev/" "$dir/Cargo.lock" && rm "$dir/Cargo.lock.bak"
EOF
chmod +x "$tmp/bin/"*
export PATH="$tmp/bin:$PATH" STUB_DIR=$tmp

reset() { # a clone of a fresh bare origin whose main pins $OLD, and no pull requests
  rm -rf "$tmp/origin.git" "$tmp/repo"
  : >"$tmp/prs"
  unset STUB_ORAS STUB_COMPARE
  git init --quiet --bare --initial-branch=main "$tmp/origin.git"
  git init --quiet --initial-branch=main "$tmp/repo"
  cd "$tmp/repo"
  git config user.name Test
  git config user.email test@example.test
  git remote add origin "$tmp/origin.git"
  mkdir -p hack/automation tests/kit
  cp "$root"/hack/openshell-rev.sh "$root"/hack/openshell-bump.sh hack/
  cp "$root"/hack/automation/open-openshell-bump-pr.sh hack/automation/
  for dir in . tests/kit; do
    printf '# rev = "%s"\nrepository = "https://github.com/ai-openshell/openshell"\n[dependencies]\nopenshell-core = { git = "https://github.com/ai-openshell/openshell", rev = "%s" }\n' \
      "$OLD" "$OLD" >"$dir/Cargo.toml"
    printf '[[package]]\nname = "openshell-core"\nsource = "git+https://github.com/ai-openshell/openshell?rev=%s#%s"\n' \
      "$OLD" "$OLD" >"$dir/Cargo.lock"
  done
  git add -A
  git commit --quiet -m init
  git push --quiet origin main
}
check() { # <name> <command...>
  local name=$1
  shift
  if "$@"; then echo "ok $name"; else echo "FAIL $name: $(cat "$tmp/out")"; fail=1; fi
}
run() { # <script> <args...>: status in $rc, output in $tmp/out
  rc=0
  "$@" >"$tmp/out" 2>&1 || rc=$?
}
branch() { git ls-remote --heads origin "refs/heads/openshell-pin/$NEW" | cut -f1; }

reset
run hack/openshell-bump.sh "$NEW"
check bump-pins [ "$rc" = 0 -a "$(hack/openshell-rev.sh)" = "$NEW" ]
check bump-skips-comments grep -q "^# rev = \"$OLD\"" Cargo.toml
run hack/openshell-bump.sh "$NEW"
check bump-refuses-dirty [ "$rc" = 1 ]

reset
run hack/openshell-bump.sh "$OLD"
check bump-same-pin [ "$rc" = 0 -a -z "$(git status --porcelain)" ]
STUB_ORAS=missing run hack/openshell-bump.sh "$NEW"
check bump-missing-bundle [ "$rc" = 3 -a -z "$(git status --porcelain)" ]
STUB_ORAS=denied run hack/openshell-bump.sh "$NEW"
check bump-denied [ "$rc" = 4 ]
run hack/openshell-bump.sh "${NEW:0:12}"
check bump-short-sha [ "$rc" = 2 ]

reset
STUB_COMPARE=diverged run hack/automation/open-openshell-bump-pr.sh "$NEW"
check open-not-on-main [ "$rc" = 1 -a -z "$(branch)" ]
run hack/automation/open-openshell-bump-pr.sh "$NEW" --dry-run
check open-dry-run [ "$rc" = 0 -a -z "$(branch)" -a ! -s "$tmp/prs" ]
check open-dry-run-body grep -q "from \`$OLD\` to" "$tmp/out"
STUB_ORAS=missing run hack/automation/open-openshell-bump-pr.sh "$NEW"
check open-missing-bundle [ "$rc" = 3 -a -z "$(branch)" ]
run hack/automation/open-openshell-bump-pr.sh "$NEW"
head=$(branch)
check open-pushes [ "$rc" = 0 -a -n "$head" -a "$(wc -l <"$tmp/prs")" -eq 1 ]
git fetch --quiet origin
check open-one-commit [ "$(git rev-list --count "origin/main..$head")" = 1 ]
check open-signed-off grep -qx 'Signed-off-by: Test <test@example.test>' <(git log -1 --format=%B "$head")
check open-cargo-only [ "$(git diff --name-only origin/main "$head" | grep -cv 'Cargo\.')" = 0 ]
run hack/automation/open-openshell-bump-pr.sh "$NEW"
check open-rerun [ "$rc" = 0 -a "$(wc -l <"$tmp/prs")" -eq 1 -a "$(branch)" = "$head" ]
: >"$tmp/prs"
run hack/automation/open-openshell-bump-pr.sh "$NEW"
check open-branch-without-pr [ "$rc" = 1 -a ! -s "$tmp/prs" ]

reset
run hack/automation/open-openshell-bump-pr.sh "$OLD"
check open-already-pinned [ "$rc" = 0 -a ! -s "$tmp/prs" ]

[ "$fail" -eq 0 ] && echo "openshell bump tests passed"
exit "$fail"
