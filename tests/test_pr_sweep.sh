#!/usr/bin/env bash
# Exercises bin/pr-sweep.sh with a fake gh that serves GitHub's REST objects for the open pull
# requests and the issues from fixtures, applies the sweep's own --jq to them with jq, and logs every
# write.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
mkdir -p "$T/fake" "$T/h/instance" "$T/h/state/logs"
echo "GH_REPO=org/repo" > "$T/h/instance/harness.env"
export CALLS="$T/calls.log" FX="$T/fx"; mkdir -p "$FX"
cat > "$T/fake/gh" <<'G'
#!/usr/bin/env bash
filter=""; prev=""
for a in "$@"; do [ "$prev" = --jq ] && filter=$a; prev=$a; done
case "$*" in
  *"-X POST"*|*"-X PATCH"*) echo "$*" >> "$CALLS"; [ -e "$FX/fail_write" ] && exit 1; echo 1 ;;
  *"pulls?state=open"*) jq -r "$filter" "$FX/prs" ;;
  *"repos/org/repo/issues/"*) a="$*"; n=${a##*issues/}; n=${n%% *}; [ -e "$FX/issue.$n" ] && jq -r "$filter" "$FX/issue.$n" || exit 1 ;;
  *) exit 1 ;;
esac
G
chmod +x "$T/fake/gh"; export PATH="$T/fake:$PATH" HARNESS_HOME="$T/h"
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }
pr() {  # number, branch, head repository (default org/repo; "null" for a deleted fork)
    jq -nc --argjson n "$1" --arg ref "$2" --arg head "${3:-org/repo}" \
        '{number: $n, head: {ref: $ref, repo: (if $head == "null" then null else {full_name: $head} end)},
          base: {ref: "main", repo: {full_name: "org/repo"}}}'
}
prs() { local IFS=,; echo "[$*]" > "$FX/prs"; }
issue() {  # number, state, closed_at
    jq -nc --arg s "$2" --arg c "${3:-}" '{state: $s, closed_at: (if $c == "" then null else $c end)}' > "$FX/issue.$1"
}
prs "$(pr 2386 ai/2382-converted-push)" "$(pr 2472 ai/2464-unit-rest-host)" "$(pr 2030 ai/2026-still-island-sleep)"
issue 2382 closed 2026-11-23T19:59:09Z
issue 2464 open
issue 2026 closed 2026-11-25T06:31:33Z

out=$(bash "$here/bin/pr-sweep.sh" --dry-run)
check "--dry-run names each pull request whose issue is closed" '[ "$(echo "$out" | grep -c "would close")" = 2 ] && echo "$out" | grep -q "PR #2386" && echo "$out" | grep -q "PR #2030"' "$out"
check "--dry-run writes nothing" '[ ! -s "$CALLS" ]' "$(cat "$CALLS" 2>/dev/null)"

: > "$CALLS"; bash "$here/bin/pr-sweep.sh"
check "a pull request whose issue is closed gets a comment and is closed" 'grep -q "POST repos/org/repo/issues/2386/comments" "$CALLS" && grep -q "PATCH repos/org/repo/pulls/2386 -f state=closed" "$CALLS"' "$(cat "$CALLS")"
check "the other one is closed too" 'grep -q "PATCH repos/org/repo/pulls/2030 -f state=closed" "$CALLS"' "$(cat "$CALLS")"
check "a pull request whose issue is open is left alone" '! grep -q "2472" "$CALLS"' "$(cat "$CALLS")"
check "each close is logged with its issue" '[ "$(grep -c "closed PR #" "$T/h/state/logs/pr-sweep.log")" = 2 ] && grep -q "closed PR #2386 (ai/2382-converted-push): #2382 closed" "$T/h/state/logs/pr-sweep.log"' "$(cat "$T/h/state/logs/pr-sweep.log")"

: > "$CALLS"; prs "$(pr 1 ai/docs)" "$(pr 2 ai/9999-gone)"
bash "$here/bin/pr-sweep.sh"
check "a branch without an issue number, or an issue that cannot be read, is left alone" '[ ! -s "$CALLS" ]' "$(cat "$CALLS")"

: > "$CALLS"; : > "$T/h/state/logs/pr-sweep.log"; touch "$FX/fail_write"; prs "$(pr 2386 ai/2382-converted-push)"
bash "$here/bin/pr-sweep.sh"
check "a failed comment leaves the pull request open and says so" '! grep -q PATCH "$CALLS" && grep -q "PR #2386 comment failed" "$T/h/state/logs/pr-sweep.log"' "$(cat "$CALLS") / $(cat "$T/h/state/logs/pr-sweep.log")"

rm -f "$FX/fail_write"; : > "$CALLS"; : > "$T/h/state/logs/pr-sweep.log"
prs "$(pr 2386 ai/2382-converted-push)" "$(pr 2030 bot/2026-still-island-sleep)"
BRANCH_PREFIX=bot/ bash "$here/bin/pr-sweep.sh"
check "BRANCH_PREFIX names the branches swept" 'grep -q "pulls/2030 -f state=closed" "$CALLS" && ! grep -q 2386 "$CALLS"' "$(cat "$CALLS")"

# Issue 2382 is closed, so each of these would be swept but for its head or its branch name.
: > "$CALLS"; : > "$T/h/state/logs/pr-sweep.log"
prs "$(pr 3001 ai/2382-from-a-fork stranger/repo)" "$(pr 3005 ai/2382-deleted-fork null)" \
    "$(pr 3002 'ai/2382-a`@octocat`www.example.com')" "$(pr 3003 ai/2382-hi@octocat)" "$(pr 3004 ai/2382-converted-push)"
bash "$here/bin/pr-sweep.sh"
check "a pull request from a fork, or from a deleted one, is not swept" '! grep -q 3001 "$CALLS" && ! grep -q 3005 "$CALLS"' "$(cat "$CALLS")"
check "a branch name with a backtick or an @ is not swept" '! grep -q 3002 "$CALLS" && ! grep -q 3003 "$CALLS"' "$(cat "$CALLS")"
check "each skipped name is logged, without the name" '[ "$(grep -c "skipped: its branch name" "$T/h/state/logs/pr-sweep.log")" = 2 ] && ! grep -q octocat "$T/h/state/logs/pr-sweep.log"' "$(cat "$T/h/state/logs/pr-sweep.log")"
check "a plain branch beside them is swept" 'grep -q "POST repos/org/repo/issues/3004/comments" "$CALLS" && grep -q "PATCH repos/org/repo/pulls/3004 -f state=closed" "$CALLS"' "$(cat "$CALLS")"
check "no body names anything but the checked branch" '[ "$(grep -c "POST" "$CALLS")" = 1 ] && ! grep -q "[@\`]octocat" "$CALLS"' "$(cat "$CALLS")"

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
