#!/usr/bin/env bash
# Exercises `harness pause-edits` against real worktrees of a scratch checkout: two issues paused
# side by side and resumed in fresh worktrees each get their own edits back, and the shared stash
# list is never touched.
set -u
H=$(mktemp -d)
trap 'rm -rf "$H"' EXIT
: "${HARNESS_BIN:?run through tests/run.sh, or set HARNESS_BIN}"
unset BRANCH_PREFIX
export WORKTREE_ROOT="$H/trees"
git init -q --bare "$H/origin.git"
git clone -q "$H/origin.git" "$H/target" 2>/dev/null
g() { git -C "$H/target" -c user.name=t -c user.email=t@example.invalid "$@"; }
export GIT_AUTHOR_NAME=t GIT_AUTHOR_EMAIL=t@example.invalid GIT_COMMITTER_NAME=t GIT_COMMITTER_EMAIL=t@example.invalid
echo base > "$H/target/shared.txt"
g add shared.txt; g commit -q -m base; g push -q origin HEAD:main
g worktree add -q -b ai/1-first "$H/trees/app-1"
g worktree add -q -b ai/2-second "$H/trees/app-2"
# A hook that would fail the commit, one that would leave a mark, and signing that cannot work:
# none may stop the commit.
hooks="$H/target/.git/hooks"
mkdir -p "$hooks"
printf '#!/bin/sh\nexit 1\n' > "$hooks/pre-commit"
printf '#!/bin/sh\ntouch "%s/post-commit-ran"\n' "$H" > "$hooks/post-commit"
chmod +x "$hooks/pre-commit" "$hooks/post-commit"
g config commit.gpgsign true; g config gpg.program false
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }

echo "first's edit" > "$H/trees/app-1/shared.txt"; echo new > "$H/trees/app-1/one.txt"
echo "second's edit" > "$H/trees/app-2/shared.txt"; mkdir -p "$H/trees/app-2/sub"; echo scratch > "$H/trees/app-2/sub/two.log"
out1=$("$HARNESS_BIN" pause-edits --include-untracked "$H/trees/app-1" 2>&1); rc1=$?
out2=$("$HARNESS_BIN" pause-edits "$H/trees/app-2/sub" 2>&1); rc2=$?
check "each issue's edits become a WIP commit on its own branch" \
    '[ "$rc1" = 0 ] && [ "$rc2" = 0 ] && [[ "$out1" == "committed "*" on ai/1-first: WIP: paused edits of #1" ]] \
     && [ "$(git -C "$H/target" log -1 --format=%s ai/2-second)" = "WIP: paused edits of #2" ]' "$out1 / $out2"
check "untracked files are left out and named unless asked for" \
    '[[ "$out2" == *"; 1 untracked file(s) left out, not committed: sub/two.log" ]] && git -C "$H/target" show --stat ai/1-first | grep -q one.txt \
     && ! git -C "$H/target" show --stat ai/2-second | grep -q two.log' "$out2"
check "the tracked edits are committed and the stash list is empty" \
    '[ -z "$(git -C "$H/trees/app-1" status --porcelain)" ] && [ -z "$(git -C "$H/trees/app-2" status --porcelain --untracked-files=no)" ] \
     && [ -z "$(git -C "$H/target" stash list)" ]' "$(git -C "$H/target" stash list)"
check "no hook ran, nothing was signed and nothing was pushed" \
    '[ ! -e "$H/post-commit-ran" ] && [ -z "$(git -C "$H/target" log -1 --format=%G? ai/1-first | tr -d N)" ] \
     && [ -z "$(git -C "$H/origin.git" branch --list "ai/*")" ]' "$(git -C "$H/origin.git" branch)"
out=$("$HARNESS_BIN" pause-edits "$H/trees/app-1" 2>&1); rc=$?
check "with nothing to commit, nothing is committed" \
    '[ "$rc" = 0 ] && [ "$out" = "nothing to commit on ai/1-first" ] && [ "$(git -C "$H/target" rev-list --count ai/1-first)" = 2 ]' "$out"

# Resumed in fresh worktrees, as a later tick resumes each issue from its branch.
g worktree remove --force "$H/trees/app-1"; g worktree remove --force "$H/trees/app-2"
g worktree add -q "$H/trees/app-2" ai/2-second
g worktree add -q "$H/trees/app-1" ai/1-first
check "resuming restores each issue's own edits, and only its own" \
    '[ "$(cat "$H/trees/app-1/shared.txt")" = "first'"'"'s edit" ] && [ -e "$H/trees/app-1/one.txt" ] && [ ! -e "$H/trees/app-1/sub" ] \
     && [ "$(cat "$H/trees/app-2/shared.txt")" = "second'"'"'s edit" ] && [ ! -e "$H/trees/app-2/one.txt" ]' \
    "$(cat "$H/trees/app-1/shared.txt") / $(cat "$H/trees/app-2/shared.txt")"

echo edit > "$H/target/shared.txt"
out=$("$HARNESS_BIN" pause-edits "$H/target" 2>&1); rc=$?
check "a checkout outside WORKTREE_ROOT is refused" \
    '[ "$rc" = 1 ] && [[ "$out" == *"is not under WORKTREE_ROOT"* ]] && [ "$(git -C "$H/target" rev-list --count HEAD)" = 1 ]' "$out"
out=$(env -u WORKTREE_ROOT "$HARNESS_BIN" pause-edits "$H/trees/app-1" 2>&1); rc=$?
check "without WORKTREE_ROOT nothing is committed" '[ "$rc" = 1 ] && [[ "$out" == *"WORKTREE_ROOT is not set"* ]]' "$out"
g worktree add -q -b feature "$H/trees/feature"
echo edit > "$H/trees/feature/shared.txt"
out=$("$HARNESS_BIN" pause-edits "$H/trees/feature" 2>&1); rc=$?
check "a branch that is no issue branch is refused" '[ "$rc" = 1 ] && [[ "$out" == *"feature is no issue branch (ai/<issue>-<slug>)"* ]]' "$out"
git -C "$H/trees/feature" checkout -q --detach 2>/dev/null
out=$("$HARNESS_BIN" pause-edits "$H/trees/feature" 2>&1); rc=$?
check "a detached HEAD is refused" '[ "$rc" = 1 ] && [[ "$out" == *"HEAD is detached"* ]]' "$out"
out=$(BRANCH_PREFIX=work/ "$HARNESS_BIN" pause-edits "$H/trees/app-1" 2>&1); rc=$?
check "BRANCH_PREFIX names the issue branches" '[ "$rc" = 1 ] && [[ "$out" == *"ai/1-first is no issue branch (work/<issue>-<slug>)"* ]]' "$out"
out=$("$HARNESS_BIN" pause-edits "$H/nowhere" 2>&1); rc=$?
check "a path outside any worktree is refused" '[ "$rc" = 1 ] && [[ "$out" == *"is no git worktree"* ]]' "$out"

# A conflicted merge leaves unmerged paths; a `git am` leaves its state directory.
plain() { git -C "$1" -c commit.gpgsign=false -c core.hooksPath=/dev/null "${@:2}"; }
echo "first's other edit" > "$H/trees/app-1/shared.txt"; plain "$H/trees/app-1" commit -q -am "first, again"
plain "$H/trees/app-1" merge -q ai/2-second >/dev/null 2>&1
out=$("$HARNESS_BIN" pause-edits "$H/trees/app-1" 2>&1); rc=$?
check "a merge in progress, unmerged paths and all, is refused" '[ "$rc" = 1 ] && [[ "$out" == *"MERGE_HEAD is in progress"* ]]' "$out"
rm -f "$(git -C "$H/trees/app-1" rev-parse --path-format=absolute --git-path MERGE_HEAD)"
out=$("$HARNESS_BIN" pause-edits "$H/trees/app-1" 2>&1); rc=$?
check "unmerged paths alone are refused" '[ "$rc" = 1 ] && [[ "$out" == *"unmerged paths"* ]]' "$out"
git -C "$H/trees/app-1" reset -q --hard
mkdir -p "$(git -C "$H/trees/app-1" rev-parse --path-format=absolute --git-path rebase-apply)"
echo edit > "$H/trees/app-1/shared.txt"
out=$("$HARNESS_BIN" pause-edits "$H/trees/app-1" 2>&1); rc=$?
check "a git am in progress is refused" '[ "$rc" = 1 ] && [[ "$out" == *"git am"*"in progress"* ]]' "$out"

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
