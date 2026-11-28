#!/usr/bin/env bash
# Exercises `harness pause-edits` against real worktrees of a scratch checkout: two issues paused
# side by side and resumed in fresh worktrees each get their own edits back, and the shared stash
# list is never touched.
set -u
H=$(mktemp -d)
trap 'rm -rf "$H"' EXIT
: "${HARNESS_BIN:?run through tests/run.sh, or set HARNESS_BIN}"
unset BRANCH_PREFIX
git init -q --bare "$H/origin.git"
git clone -q "$H/origin.git" "$H/target" 2>/dev/null
g() { git -C "$H/target" -c user.name=t -c user.email=t@example.invalid "$@"; }
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
echo base > "$H/target/shared.txt"
g add shared.txt; g commit -q -m base; g push -q origin HEAD:main
g worktree add -q -b ai/1-first "$H/trees/app-1"
g worktree add -q -b ai/2-second "$H/trees/app-2"
# A hook that would fail the commit, and one that would leave a mark: neither may run.
hooks="$H/target/.git/hooks"
mkdir -p "$hooks"
printf '#!/bin/sh\nexit 1\n' > "$hooks/pre-commit"
printf '#!/bin/sh\ntouch "%s/post-commit-ran"\n' "$H" > "$hooks/post-commit"
chmod +x "$hooks/pre-commit" "$hooks/post-commit"
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }

echo "first's edit" > "$H/trees/app-1/shared.txt"; echo new > "$H/trees/app-1/one.txt"
echo "second's edit" > "$H/trees/app-2/shared.txt"; mkdir -p "$H/trees/app-2/sub"; echo new > "$H/trees/app-2/sub/two.txt"
out1=$("$HARNESS_BIN" pause-edits "$H/trees/app-1" 2>&1); rc1=$?
out2=$("$HARNESS_BIN" pause-edits "$H/trees/app-2/sub" 2>&1); rc2=$?
check "each issue's edits become a WIP commit on its own branch" \
    '[ "$rc1" = 0 ] && [ "$rc2" = 0 ] && [[ "$out1" == "committed "*" on ai/1-first: WIP: paused edits of #1" ]] \
     && [ "$(git -C "$H/target" log -1 --format=%s ai/2-second)" = "WIP: paused edits of #2" ]' "$out1 / $out2"
check "the worktrees are clean and the stash list is empty" \
    '[ -z "$(git -C "$H/trees/app-1" status --porcelain)" ] && [ -z "$(git -C "$H/trees/app-2" status --porcelain)" ] \
     && [ -z "$(git -C "$H/target" stash list)" ]' "$(git -C "$H/target" stash list)"
check "no hook ran and nothing was pushed" \
    '[ ! -e "$H/post-commit-ran" ] && [ -z "$(git -C "$H/origin.git" branch --list "ai/*")" ]' "$(git -C "$H/origin.git" branch)"
out=$("$HARNESS_BIN" pause-edits "$H/trees/app-1" 2>&1); rc=$?
check "with nothing to commit, nothing is committed" \
    '[ "$rc" = 0 ] && [ "$out" = "nothing to commit on ai/1-first" ] && [ "$(git -C "$H/target" rev-list --count ai/1-first)" = 2 ]' "$out"

# Resumed in fresh worktrees, as a later tick resumes each issue from its branch.
g worktree remove --force "$H/trees/app-1"; g worktree remove --force "$H/trees/app-2"
g worktree add -q "$H/trees/app-2" ai/2-second
g worktree add -q "$H/trees/app-1" ai/1-first
check "resuming restores each issue's own edits, and only its own" \
    '[ "$(cat "$H/trees/app-1/shared.txt")" = "first'"'"'s edit" ] && [ -e "$H/trees/app-1/one.txt" ] && [ ! -e "$H/trees/app-1/sub" ] \
     && [ "$(cat "$H/trees/app-2/shared.txt")" = "second'"'"'s edit" ] && [ -e "$H/trees/app-2/sub/two.txt" ] && [ ! -e "$H/trees/app-2/one.txt" ]' \
    "$(cat "$H/trees/app-1/shared.txt") / $(cat "$H/trees/app-2/shared.txt")"

echo edit > "$H/target/shared.txt"
out=$("$HARNESS_BIN" pause-edits "$H/target" 2>&1); rc=$?
check "a branch that is no issue branch is refused" \
    '[ "$rc" = 1 ] && [[ "$out" == *" is no issue branch (ai/<issue>-<slug>)"* ]] && [ "$(git -C "$H/target" rev-list --count HEAD)" = 1 ]' "$out"
g checkout -q --detach
out=$("$HARNESS_BIN" pause-edits "$H/target" 2>&1); rc=$?
check "a detached HEAD is refused" '[ "$rc" = 1 ] && [[ "$out" == *"HEAD is detached"* ]]' "$out"
out=$(BRANCH_PREFIX=work/ "$HARNESS_BIN" pause-edits "$H/trees/app-1" 2>&1); rc=$?
check "BRANCH_PREFIX names the issue branches" '[ "$rc" = 1 ] && [[ "$out" == *"ai/1-first is no issue branch (work/<issue>-<slug>)"* ]]' "$out"
out=$("$HARNESS_BIN" pause-edits "$H/nowhere" 2>&1); rc=$?
check "a path outside any worktree is refused" '[ "$rc" = 1 ] && [[ "$out" == *"is no git worktree"* ]]' "$out"

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
