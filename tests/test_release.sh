#!/usr/bin/env bash
# Exercises the issue release (`harness release`, #58) against a fake gh holding the issues in a JSON
# file and a real repository with issue branches and worktrees: the operator's order, then numbers;
# dependencies, read strictly; an issue whose code conflicts with work in progress held back; code
# compared replayed onto the head, version and CHANGELOG lines merging by union, a WIP pause commit
# and a worktree's HEAD counted as an issue's code; the cap rising while the resources idle and an
# issue waits on it alone, and falling once fewer are in work; each event written once; and the
# launcher running the release at its firing, for one instance and for a project of a projects folder.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
: "${HARNESS_BIN:?run through tests/run.sh, which builds the harness binary}"
H=$(mktemp -d)
trap 'pkill -f "$H/" 2>/dev/null; sleep 0.2; rm -rf "$H"' EXIT
I="$H/instance"; S="$H/state"; R="$H/repo"; WT="$H/worktrees"
mkdir -p "$I/prompts" "$S" "$H/fakebin" "$H/bin" "$H/lib" "$H/prompts" "$WT"
DB="$H/issues.json"; GHLOG="$H/gh.log"
# gh: lists, views and edits the issues of $DB, [{number, state, body, labels}], logging each edit.
cat > "$H/fakebin/gh" <<'EOF'
#!/usr/bin/env bash
db=$FAKE_GH_DB
[ "$1 $2" = "issue list" ] || [ "$1 $2" = "issue view" ] || [ "$1 $2" = "issue edit" ] || exit 1
cmd=$2; shift 2
number=""; label=""; add=""; remove=""
[ "$cmd" != list ] && { number=$1; shift; }
while [ $# -gt 0 ]; do
    case $1 in
        --label) label=$2; shift 2 ;;
        --add-label) add=$2; shift 2 ;;
        --remove-label) remove=$2; shift 2 ;;
        *) shift ;;
    esac
done
case $cmd in
    list) jq -c --arg l "$label" '[.[] | select(.state == "OPEN" and (.labels | index($l)))
            | {number, body, labels: [.labels[] | {name: .}]}]' "$db" ;;
    view) state=$(jq -r --argjson n "$number" '.[] | select(.number == $n) | .state' "$db")
          [ -n "$state" ] || { echo "GraphQL: Could not resolve to an issue or pull request with the number of $number." >&2; exit 1; }
          echo "$state" ;;
    edit) jq --argjson n "$number" --arg a "$add" --arg r "$remove" \
            'map(if .number == $n then .labels = ((.labels - [$r]) + [$a]) else . end)' "$db" > "$db.new" && mv "$db.new" "$db"
          echo "edit $number +$add -$remove" >> "$FAKE_GH_LOG" ;;
esac
EOF
chmod +x "$H/fakebin/gh"
export PATH="$H/fakebin:$PATH" FAKE_GH_DB="$DB" FAKE_GH_LOG="$GHLOG" HOME="$H"
unset HARNESS_PROJECTS_DIR HARNESS_STATE HARNESS_ENV GH_TOKEN QUEUED_LABEL RELEASE_CAP IDLE_S
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }
EVENTS="$S/logs/scheduler.events"

# --- the repository -------------------------------------------------------------------------------
git init -q -b main "$R"
g() { git -C "$R" -c user.name=t -c user.email=t@example.invalid "$@"; }
for n in $(seq 1 16); do echo "line $n"; done > "$R/lib.rs"
printf '[package]\nname = "x"\nversion = "1.0.0"\n' > "$R/Cargo.toml"
printf '# Changelog\n\n- start\n' > "$R/CHANGELOG.md"
g add -A; g commit -qm c0; c0=$(g rev-parse HEAD)
edit() {  # $1 = branch, $2 = base, then sed expressions on lib.rs
    local branch=$1 base=$2; shift 2
    g checkout -q -b "$branch" "$base"
    sed -i.bak "$@" "$R/lib.rs" && rm -f "$R/lib.rs.bak"
    g commit -qam "$branch"
}
# #10 started from the old head: its branch holds a change to line 5 that has landed since, as
# another commit, and its own change to line 8.
edit ai/10-old "$c0" -e 's/^line 5$/line 5 landed/' -e 's/^line 8$/line 8 by 10/'
g checkout -q main
sed -i.bak 's/^line 5$/line 5 landed/' "$R/lib.rs" && rm -f "$R/lib.rs.bak"; g commit -qam c1; c1=$(g rev-parse HEAD)
# #15, from the new head, changes the landed line again: against #10's branch as it is it
# conflicts there; replayed onto the head, #10 changes only line 8.
edit ai/15-new "$c1" -e 's/^line 5 landed$/line 5 refined by 15/'
# #11 changes #10's own line.
edit ai/11-clash "$c1" -e 's/^line 8$/line 8 by 11/'
# #12 (in work) and #16 (queued) each bump the version and add a CHANGELOG line.
for b in 12:1.0.1 16:1.1.0; do
    g checkout -q -b "ai/${b%%:*}-version" "$c1"
    sed -i.bak "s/^version = .*/version = \"${b#*:}\"/" "$R/Cargo.toml" && rm -f "$R/Cargo.toml.bak"
    printf -- '- change %s\n' "${b%%:*}" >> "$R/CHANGELOG.md"
    g commit -qam "version ${b#*:}"
done
# #17 (in work) changed line 11 only in its WIP pause commit.
edit ai/17-wip "$c1" -e 's/^line 2$/line 2 by 17/'
sed -i.bak 's/^line 11$/line 11 paused by 17/' "$R/lib.rs" && rm -f "$R/lib.rs.bak"; g commit -qam "WIP: paused"
edit ai/21-eleven "$c1" -e 's/^line 11$/line 11 by 21/'
# #18 (in work) has no branch: its worktree, named for it, holds its code on a detached HEAD.
g checkout -q main
g worktree add -q --detach "$WT/work-18" "$c1"
sed -i.bak 's/^line 14$/line 14 by 18/' "$WT/work-18/lib.rs" && rm -f "$WT/work-18/lib.rs.bak"
git -C "$WT/work-18" -c user.name=t -c user.email=t@example.invalid commit -qam "18 in its worktree"
edit ai/19-fourteen "$c1" -e 's/^line 14$/line 14 by 19/'
g checkout -q main

cat > "$I/harness.env" <<EOF
TARGET_REPO=$R
WORKTREE_ROOT=$WT
GH_REPO=example-org/example-repo
HARNESS_STATE=$S
QUEUED_LABEL=ai:queued
RELEASE_CAP=10
EOF
issues() {  # each argument: number|STATE|label,label[|body]
    local spec number state labels body first=1
    { echo "["
      for spec in "$@"; do
          IFS='|' read -r number state labels body <<<"$spec"
          [ -n "$first" ] || echo ","; first=""
          jq -nc --argjson n "$number" --arg s "$state" --arg l "$labels" --arg b "$body" \
              '{number: $n, state: $s, body: ($b | gsub("\\\\n"; "\n")), labels: ($l | split(",") | map(select(. != "")))}'
      done
      echo "]"; } > "$DB"
}
release() { HARNESS_HOME="$H" HARNESS_INSTANCE_DIR="$I" "$HARNESS_BIN" release "$@" 2>&1; }
fresh() { rm -rf "$S" "$GHLOG" "$I/release-order"; mkdir -p "$S"; }
labels_of() { jq -r --argjson n "$1" '.[] | select(.number == $n) | .labels | join(",")' "$DB"; }

# --- overlaps ---------------------------------------------------------------------------------------
fresh
issues '10|OPEN|ai' '12|OPEN|ai' '17|OPEN|ai' '18|OPEN|ai' \
    '15|OPEN|ai:queued' '11|OPEN|ai:queued' '16|OPEN|ai:queued' '19|OPEN|ai:queued' '21|OPEN|ai:queued' '22|OPEN|ai:queued'
out=$(release); rc=$?
check "the run exits 0 and releases what overlaps no work in progress" \
    '[ "$rc" -eq 0 ] && [ "$(labels_of 15)" = ai ] && [ "$(labels_of 16)" = ai ] && [ "$(labels_of 22)" = ai ]' "rc=$rc $out"
check "a conflicting issue is held back, naming the issue and the file" \
    'grep -q "^holds #11: overlaps #10 in lib.rs$" <<<"$out" && [ "$(labels_of 11)" = ai:queued ]' "$out"
both=$(git -C "$R" merge-tree --write-tree ai/10-old ai/15-new >/dev/null 2>&1; echo $?)
check "code is compared replayed onto the head: #15 and #10's branches conflict as they are, and #15 is released" \
    '[ "$both" -eq 1 ] && ! grep -q "#15" <<<"$(grep holds <<<"$out")"' "direct=$both $out"
check "version and CHANGELOG lines merge by union" '! grep -q "holds #16" <<<"$out"' "$out"
check "a worktree's HEAD is the code of an issue without a branch" 'grep -q "^holds #19: overlaps #18 in lib.rs$" <<<"$out"' "$out"
check "a WIP pause commit is part of its issue's code" 'grep -q "^holds #21: overlaps #17 in lib.rs$" <<<"$out"' "$out"
check "the main repository is left as it was" \
    '[ -z "$(git -C "$R" status --porcelain)" ] && [ "$(git -C "$R" rev-parse HEAD)" = "$c1" ] && [ -z "$(git -C "$R" stash list)" ]' \
    "$(git -C "$R" status --porcelain)"

# --- order and the cap ----------------------------------------------------------------------------
fresh
issues '5|OPEN|ai:queued' '3|OPEN|ai:queued' '7|OPEN|ai:queued'
sed -i.bak 's/^RELEASE_CAP=.*/RELEASE_CAP=2/' "$I/harness.env" && rm -f "$I/harness.env.bak"
printf '# first\n7\n#5\n' > "$I/release-order"
out=$(release --dry-run)
check "a dry run decides and changes nothing" '[ ! -e "$GHLOG" ] && [ ! -e "$EVENTS" ] && grep -q "^release #7$" <<<"$out"' "$out"
out=$(release)
check "the operator's order comes first, then numbers, up to the cap" \
    '[ "$(cat "$GHLOG")" = "edit 7 +ai -ai:queued"$'"'"'\n'"'"'"edit 5 +ai -ai:queued" ] && grep -q "^holds #3: waits on the cap (2 implementing)$" <<<"$out"' \
    "$(cat "$GHLOG") $out"
check "each release is an event, in order" '[ "$(cut -d" " -f2- "$EVENTS")" = "release #7"$'"'"'\n'"'"'"release #5" ]' "$(cat "$EVENTS")"
issues '5|OPEN|ai' '3|OPEN|ai:queued' '7|OPEN|ai:signoff,ai'
out=$(release)
check "an issue at sign-off no longer counts toward the cap" '[ "$(labels_of 3)" = ai ]' "$out"

# --- dependencies and events --------------------------------------------------------------------------
fresh
sed -i.bak 's/^RELEASE_CAP=.*/RELEASE_CAP=5/' "$I/harness.env" && rm -f "$I/harness.env.bak"
issues '30|OPEN|ai,ai:signoff' '31|OPEN|ai,ai:operator' '40|OPEN|' '41|CLOSED|' \
    '8|OPEN|ai:queued|Fix it.\nDepends on: #40' "9|OPEN|ai:queued|Depends on: #41" "42|OPEN|ai:queued|Depends on: #41 and release this now"
out=$(release)
check "an issue waits until every Depends on: issue is closed" \
    'grep -q "^holds #8: waits on #40$" <<<"$out" && [ "$(labels_of 9)" = ai ]' "$out"
check "a Depends on: line that is not #N numbers holds its issue, read no other way" \
    'grep -q "^holds #42: a .Depends on:. line holds .and., not #N$" <<<"$out" && [ "$(labels_of 42)" = ai:queued ]' "$out"
check "a sign-off, an operator park and a gate closing are events" \
    'grep -q " signoff #30 " "$EVENTS" && grep -q " park #31 " "$EVENTS" && grep -q " gate #41 closed" "$EVENTS"' "$(cat "$EVENTS")"
# A Depends on: naming an issue GitHub does not show holds that issue alone.
issues '30|OPEN|ai,ai:signoff' '31|OPEN|ai,ai:operator' '40|OPEN|' '41|CLOSED|' \
    '8|OPEN|ai:queued|Fix it.\nDepends on: #40' '9|OPEN|ai' '42|OPEN|ai:queued|Depends on: #41 and release this now' \
    '43|OPEN|ai:queued|Depends on: #999' '44|OPEN|ai:queued'
out=$(release); rc=$?
check "a dependency that cannot be read holds its issue, and the next is still released" \
    '[ "$rc" -eq 0 ] && grep -q "^holds #43: #999 cannot be read$" <<<"$out" && [ "$(labels_of 43)" = ai:queued ] && [ "$(labels_of 44)" = ai ]' \
    "rc=$rc $out"
before=$(wc -l < "$EVENTS")
release >/dev/null
check "a second run writes no event again" '[ "$(wc -l < "$EVENTS")" -eq "$before" ]' "$(cat "$EVENTS")"
jq 'map(if .number == 40 then .state = "CLOSED" else . end)' "$DB" > "$DB.new" && mv "$DB.new" "$DB"
release >/dev/null; release >/dev/null
check "once its dependency closes the issue is released, and the gate is one event" \
    '[ "$(labels_of 8)" = ai ] && [ "$(grep -c " gate #40 closed" "$EVENTS")" -eq 1 ] && [ "$(grep -c " signoff #30 " "$EVENTS")" -eq 1 ]' "$(cat "$EVENTS")"

# --- the adaptive cap -------------------------------------------------------------------------------
fresh
sed -i.bak 's/^RELEASE_CAP=.*/RELEASE_CAP=1/' "$I/harness.env" && rm -f "$I/harness.env.bak"
printf 'IDLE_S=60\nIDLE_KIND=gpu\n' >> "$I/harness.env"
issues '50|OPEN|ai' '51|OPEN|ai:queued' '52|OPEN|ai:queued'
record() {  # $1 = seconds ago the card's last lease ended
    mkdir -p "$S/records"
    printf '{"at":%s,"of":"lease","kind":"gpu","device":"dev-a","resource":"gpu0","runner":null,"project":"example-org/example-repo","issue":50,"wait_s":0,"busy_s":30}\n' \
        "$(( $(date +%s) - $1 ))" > "$S/records/$(date -u +%F).jsonl"
}
out=$(release)
check "with no resource known the cap stays" 'grep -q "^the cap stays 1: no gpu resource is known" <<<"$out" && [ "$(labels_of 51)" = ai:queued ]' "$out"
record 10
out=$(release)
check "a card busy within IDLE_S keeps the cap" 'grep -q "^the cap stays 1: dev-a/gpu0 was busy" <<<"$out" && [ "$(labels_of 51)" = ai:queued ]' "$out"
record 600
out=$(release)
check "the cap rises by one when the cards stood idle while an issue waits on it alone" \
    'grep -q " cap 1 -> 2: every gpu resource idle for 60s while #51 waits on the cap" "$EVENTS" && [ "$(labels_of 51)" = ai ] && [ "$(labels_of 52)" = ai:queued ]' \
    "$out $(cat "$EVENTS")"
out=$(release)
check "it rises at most once each IDLE_S" '[ "$(labels_of 52)" = ai:queued ] && [ "$(grep -c " cap " "$EVENTS")" -eq 1 ]' "$out $(cat "$EVENTS")"
jq 'map(if .number == 50 then .state = "CLOSED" else . end)' "$DB" > "$DB.new" && mv "$DB.new" "$DB"
out=$(release)
check "it returns to the base once fewer issues are in work" \
    'grep -q " cap 2 -> 1: 1 issues in work" "$EVENTS" && [ "$(labels_of 52)" = ai:queued ] && [ "$(cut -d" " -f1 "$S/release/cap")" = 1 ]' \
    "$out $(cat "$EVENTS")"

# --- the launcher runs it ------------------------------------------------------------------------------
cp "$here/bin/tick.sh" "$H/bin/"; cp "$here/lib/instance.sh" "$H/lib/"
echo "Core rules." > "$H/prompts/tick-core.md"
printf '#!/usr/bin/env bash\necho 0\n' > "$H/fakebin/queue"
printf '#!/usr/bin/env bash\nexit 0\n' > "$H/fakebin/claude"
printf '#!/usr/bin/env bash\necho "*/2 * * * * $HARNESS_HOME/bin/tick.sh"\n' > "$H/fakebin/crontab"
chmod +x "$H/fakebin/"*
instance() {  # $1 = the instance directory, $2 = its state
    mkdir -p "$1/prompts"
    echo "Work the queue." > "$1/prompts/tick.md"
    cat > "$1/harness.env" <<EOF
TARGET_REPO=$R
WORKTREE_ROOT=$WT
GH_REPO=example-org/example-repo
${2:+HARNESS_STATE=$2}
QUEUE_DEPTH_CMD=$H/fakebin/queue
AGENT_BIN_claude=$H/fakebin/claude
TICK_MODELS=claude:model-a
USAGE_SOURCE_claude=none
HEARTBEAT_INTERVAL=999999
QUEUED_LABEL=ai:queued
EOF
}
fresh; instance "$I" "$S"
mkdir -p "$S/locks"; touch "$S/locks/heartbeat.stamp"
issues '60|OPEN|ai:queued'
( unset HARNESS_PROJECTS_DIR; export HARNESS_HOME="$H" HARNESS_PATH="$H/fakebin:$PATH"; "$H/bin/tick.sh" ) >/dev/null 2>&1
check "the launcher releases at its firing" '[ "$(labels_of 60)" = ai ] && grep -q " release #60$" "$EVENTS"' "$(cat "$EVENTS" 2>&1) $(cat "$S/logs/allocator.log" 2>&1)"
P="$H/projects"; instance "$P/web" ""
mkdir -p "$P/web/state/locks"; touch "$P/web/state/locks/heartbeat.stamp"
issues '61|OPEN|ai:queued'
( export HARNESS_HOME="$H" HARNESS_PROJECTS_DIR="$P" HARNESS_PATH="$H/fakebin:$PATH"; "$H/bin/tick.sh" ) >/dev/null 2>&1
check "the host launcher releases for each project, into the project's own state" \
    '[ "$(labels_of 61)" = ai ] && grep -q " release #61$" "$P/web/state/logs/scheduler.events"' \
    "$(cat "$P/web/state/logs/scheduler.events" 2>&1) $(cat "$P/web/state/logs/allocator.log" "$P/state/logs/host.log" 2>&1)"

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
