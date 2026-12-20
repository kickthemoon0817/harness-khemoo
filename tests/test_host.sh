#!/usr/bin/env bash
# Exercises the host launcher: bin/tick.sh with HARNESS_PROJECTS_DIR naming a folder of two projects,
# each an instance with its own state, and the folder's host.env. The split by weight, a project
# without work, two projects sharing one seat staying within its cap (the windows' and the host's),
# a project's pause and the host's, chaining that hands a runner to the other project, and one
# project's settings never reaching the other's ticks. A fake claude records each tick's marker and
# environment, holding while a file says so; a fake queue answers per project.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
: "${HARNESS_BIN:?run through tests/run.sh, which builds the harness binary}"
if [ "${BASH_VERSINFO[0]}" -lt 4 ]; then echo "SKIP test_host.sh: the launcher needs bash 4"; exit 0; fi
H=$(mktemp -d)
trap 'pkill -f "$H/" 2>/dev/null; rm -rf "$H"' EXIT
P="$H/projects"
mkdir -p "$H/bin" "$H/lib" "$H/prompts" "$H/fakebin" "$H/seen" "$H/target" "$H/home"
cp "$here/bin/tick.sh" "$H/bin/"; cp "$here/lib/instance.sh" "$H/lib/"
echo "Core rules for {{GH_REPO}}." > "$H/prompts/tick-core.md"
git -C "$H/target" init -q
cat > "$H/fakebin/claude" <<'EOF'
#!/usr/bin/env bash
cat >/dev/null
state=${HARNESS_TICK#state=}; state=${state%% *}
project=$(basename "$(dirname "$state")")
printf '%s\n' "$HARNESS_TICK" "repo=${GH_REPO:-unset} only_a=${ONLY_A:-unset}" > "$FAKE_SEEN/$project.$$"
# Work for the other project appears while this one's tick runs, and its own is done.
if [ -e "$FAKE_SEEN/handoff.$project" ]; then
    rm -f "$FAKE_SEEN/handoff.$project" "$FAKE_SEEN/work.$project"
    echo 1 > "$FAKE_SEEN/work.$(cat "$FAKE_SEEN/other.$project")"
fi
[ -e "$FAKE_SEEN/once.$project" ] && rm -f "$FAKE_SEEN/once.$project" "$FAKE_SEEN/work.$project"
# Each tick does one issue of its project's work.
[ -e "$FAKE_SEEN/each.$project" ] && echo $(( $(cat "$FAKE_SEEN/work.$project") - 1 )) > "$FAKE_SEEN/work.$project"
while [ -e "$FAKE_SEEN/hold" ]; do sleep 0.1; done
exit 0
EOF
cat > "$H/fakebin/queue" <<'EOF'
#!/usr/bin/env bash
case "$ISSUE_LABEL" in ai) cat "$FAKE_SEEN/work.$1" 2>/dev/null || echo 0 ;; *) echo 0 ;; esac
EOF
cat > "$H/fakebin/crontab" <<'EOF'
#!/usr/bin/env bash
echo "*/2 * * * * $HARNESS_HOME/bin/tick.sh"
EOF
chmod +x "$H/fakebin/"*
project() {  # $1 = name, then extra harness.env lines
    local name=$1 dir="$P/$1"
    shift
    mkdir -p "$dir/prompts" "$dir/state/locks"
    echo "Work the queue of $name." > "$dir/prompts/tick.md"
    {
        cat <<ENV
TARGET_REPO=$H/target
WORKTREE_ROOT=$H/worktrees
GH_REPO=example-org/$name
QUEUE_DEPTH_CMD="$H/fakebin/queue $name"
AGENT_BIN_claude=$H/fakebin/claude
AGENT_FLAGS_claude=
TICK_MODELS=claude:model-a
MAX_SLOTS=2
STAGGER_SECONDS=0
CLAIM_GRACE_S=0
CHAIN_MIN_TICK_S=0
MAX_CHAIN=3
HEARTBEAT_INTERVAL=999999
USAGE_CACHE=$H/usage-cache.json
USAGE_REFRESH_AFTER=999999
ENV
        printf '%s\n' "$@"
    } > "$dir/harness.env"
    touch "$dir/state/locks/heartbeat.stamp"
}
usage() {  # $1 = claude's 5-hour percent
    printf '{"timestamp": %s000, "data": {"fiveHourPercent": %s, "weeklyPercent": 10}}\n' "$(date +%s)" "$1" > "$H/usage-cache.json"
}
project a "ONLY_A=from-a" 'TICK_EXPORTS="ONLY_A"'
project b
echo b > "$H/seen/other.a"; echo a > "$H/seen/other.b"
# shellcheck disable=SC2046 # one name a word
unset HARNESS_TICK FLEET_SESSION HARNESS_STATE HARNESS_INSTANCE_DIR HARNESS_ENV GH_TOKEN SUPERVISOR QUEUED_LABEL \
    $(compgen -v USAGE_) $(compgen -v SEAT_) $(compgen -v TICK_)
export HARNESS_HOME="$H" HARNESS_PROJECTS_DIR="$P" HARNESS_PATH="$H/fakebin:$PATH" PATH="$H/fakebin:$PATH" \
    HOME="$H/home" FAKE_SEEN="$H/seen"
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }
settle() {
    local n=0 quiet=0
    while [ "$quiet" -lt 3 ] && [ "$n" -lt 600 ]; do
        if pgrep -f "$H/bin/tick.sh" >/dev/null; then quiet=0; else quiet=$((quiet + 1)); fi
        sleep 0.05; n=$((n + 1))
    done
}
# Waits until $1 ticks have started, across both projects: a slot file alone may still hold only
# the place its runner took for the tick.
live() {
    local n=0
    while [ "$(ls "$H/seen" | grep -c '^[ab]\.[0-9]')" -lt "$1" ] && [ "$n" -lt 400 ]; do
        sleep 0.05; n=$((n + 1))
    done
}
ran() { ls "$H/seen" | grep -c "^$1\.[0-9]" ; }
# Ends every tick and runner of the last case, and its state.
reset() {
    local n=0
    rm -f "$H/seen/hold"
    while pgrep -f "$H/fakebin/claude" >/dev/null && [ "$n" -lt 400 ]; do sleep 0.05; n=$((n + 1)); done
    # Anything a case started (a tick, its timeout wrapper, an agent still reading its prompt) is
    # stopped and gone before the counts are cleared: the agent writes its marker only once its
    # prompt is read, so a survivor would count into the next case.
    pkill -f "$H/" 2>/dev/null
    while pgrep -f "$H/" >/dev/null && [ "$n" -lt 600 ]; do sleep 0.05; n=$((n + 1)); done
    rm -f "$H/seen"/[ab].[0-9]* "$H/seen"/work.* "$H/seen"/handoff.* "$H/seen"/once.* "$H/seen"/each.*
    rm -f "$P"/*/state/paused "$P"/*/state/locks/slot*.tick "$P"/*/state/logs/allocator.log "$P/state/logs/host.log"
    rm -rf "$P"/*/state/model-cooldown
    : > "$P/host.env"
}
usage 10

# --- the folder itself as the instance ------------------------------------------------------------
echo 1 > "$H/seen/work.a"
HARNESS_INSTANCE_DIR="$P/" "$H/bin/tick.sh" > "$H/refused.txt" 2>&1; rc=$?
settle
check "tick.sh refuses the projects folder itself as the instance and starts nothing" \
    '[ "$rc" -eq 1 ] && grep -q "whose state/ is the host.s: name one project.s folder" "$H/refused.txt" && [ ! -e "$P/state/logs/allocator.log" ] && [ "$(ran a)" -eq 0 ]' \
    "rc=$rc $(cat "$H/refused.txt")"

# --- the split ----------------------------------------------------------------------------------
reset
printf '%s\n' STAGGER_SECONDS=0 PROJECT_WEIGHT_a=1 PROJECT_WEIGHT_b=1 > "$P/host.env"
"$H/bin/tick.sh" check > "$H/check.txt" 2>&1; rc=$?
check "check names the folder and each project, and both are complete" \
    '[ "$rc" -eq 0 ] && grep -q "^projects folder: $P$" "$H/check.txt" && grep -q "^project a: weight 1" "$H/check.txt" && [ "$(grep -c "^instance complete" "$H/check.txt")" -eq 2 ] && grep -q "^state:         $P/b/state$" "$H/check.txt"' \
    "rc=$rc $(cat "$H/check.txt")"
touch "$H/seen/hold"; echo 1 > "$H/seen/work.a"; echo 0 > "$H/seen/work.b"
"$H/bin/tick.sh"; live 1; sleep 0.3
check "a project with no claimable work gets no tick" '[ "$(ran a)" -eq 1 ] && [ "$(ran b)" -eq 0 ]' "a=$(ran a) b=$(ran b) $(cat "$P/state/logs/host.log" 2>&1)"
check "each tick runs in its own project's state and repository" \
    'grep -q "^state=$P/a/state slot=1 agent=claude model=model-a kind=work$" "$H"/seen/a.* && grep -q "repo=example-org/a only_a=from-a" "$H"/seen/a.*' \
    "$(cat "$H"/seen/a.* 2>&1)"
reset

# Weights 2 and 1 over four ticks, each project able to take two: the lower running/weight goes first.
printf '%s\n' STAGGER_SECONDS=0 PROJECT_WEIGHT_a=1 PROJECT_WEIGHT_b=2 > "$P/host.env"
project a "ONLY_A=from-a" 'TICK_EXPORTS="ONLY_A"' MAX_SLOTS=3
project b MAX_SLOTS=3
touch "$H/seen/hold"; echo 3 > "$H/seen/work.a"; echo 3 > "$H/seen/work.b"
usage 10
printf '%s\n' "SEAT_CAP_claude=3" >> "$P/host.env"
"$H/bin/tick.sh"; live 3; sleep 0.3
check "the split follows running over weight: b, weighed 2, gets two of the host's three" \
    '[ "$(ran a)" -eq 1 ] && [ "$(ran b)" -eq 2 ]' "a=$(ran a) b=$(ran b) $(cat "$P/state/logs/host.log" 2>&1)"
check "the host log names the plans and the ticks given" \
    'grep -q "plans: a 3 3 claude=3;b 3 3 claude=3 -> spawning 3:" "$P/state/logs/host.log"' "$(cat "$P/state/logs/host.log" 2>&1)"
check "each project's log says what it asked the host for" \
    'grep -q -- "-> asking the host for 3$" "$P/a/state/logs/allocator.log"' "$(cat "$P/a/state/logs/allocator.log" 2>&1)"
"$H/bin/tick.sh"; sleep 0.5
check "with the seat's host cap reached, the next firing starts none" '[ "$(ran a)" -eq 1 ] && [ "$(ran b)" -eq 2 ]' "a=$(ran a) b=$(ran b)"
reset

# --- seats shared by projects ---------------------------------------------------------------------
# claude at 75% of its 5-hour window allows one tick of a width of 2: each project reads that cap,
# and the host's ticks on the seat, both projects', count against it.
printf '%s\n' STAGGER_SECONDS=0 > "$P/host.env"
project a "ONLY_A=from-a" 'TICK_EXPORTS="ONLY_A"'
project b
usage 75
touch "$H/seen/hold"; echo 2 > "$H/seen/work.a"; echo 2 > "$H/seen/work.b"
"$H/bin/tick.sh"; live 1; sleep 0.3
"$H/bin/tick.sh"; sleep 0.5
check "two projects sharing a seat never run it past its limit together" \
    '[ $(( $(ran a) + $(ran b) )) -eq 1 ]' "a=$(ran a) b=$(ran b) $(cat "$P/state/logs/host.log" 2>&1)"
# Two runners started at once, one in each project, both see room before either records its tick:
# the host's seat lock lets one pick at a time.
rm -f "$H/seen/hold"; n=0
while pgrep -f "$H/fakebin/claude" >/dev/null && [ "$n" -lt 100 ]; do sleep 0.05; n=$((n + 1)); done
pkill -f "$H/bin/tick.sh" 2>/dev/null; settle; touch "$H/seen/hold"
rm -f "$H/seen"/[ab].[0-9]*
( HARNESS_INSTANCE_DIR="$P/a" "$HARNESS_BIN" session "$H/bin/tick.sh" runner 2 0 >/dev/null 2>&1 & )
( HARNESS_INSTANCE_DIR="$P/b" "$HARNESS_BIN" session "$H/bin/tick.sh" runner 2 0 >/dev/null 2>&1 & )
live 1; sleep 1
check "two runners racing for a seat's last room start one tick between them" \
    '[ $(( $(ran a) + $(ran b) )) -eq 1 ]' "a=$(ran a) b=$(ran b)"
reset
usage 10
# A seat's share of the computed cap: 0.5 of a cap of 2 leaves this host one.
printf '%s\n' STAGGER_SECONDS=0 SEAT_SHARE_claude=0.5 > "$P/host.env"
touch "$H/seen/hold"; echo 2 > "$H/seen/work.a"; echo 2 > "$H/seen/work.b"
"$H/bin/tick.sh"; live 1; sleep 0.3
check "SEAT_SHARE floors the computed cap: half of 2 runs one tick" \
    '[ $(( $(ran a) + $(ran b) )) -eq 1 ]' "a=$(ran a) b=$(ran b) $(cat "$P/state/logs/host.log" 2>&1)"
out=$(HARNESS_INSTANCE_DIR="$P/a" bash -c '. "$1/lib/instance.sh"; harness_load; set -a; . "$HARNESS_ENV_FILE"; set +a; exec "$HARNESS_BIN" usage' _ "$H")
check "harness usage names the host's share and counts both projects' ticks" \
    'grep -q "^claude: cap 1 of 2, 1 running, host share 0.5, " <<<"$out"' "$out"
reset

# --- pausing --------------------------------------------------------------------------------------
printf '%s\n' STAGGER_SECONDS=0 > "$P/host.env"
echo 1 > "$H/seen/work.a"; echo 1 > "$H/seen/work.b"
touch "$P/a/state/paused"
"$H/bin/tick.sh"; settle
check "a project's state/paused pauses it alone" '[ "$(ran a)" -eq 0 ] && [ "$(ran b)" -ge 1 ]' "a=$(ran a) b=$(ran b)"
reset
printf '%s\n' STAGGER_SECONDS=0 HOST_PAUSED=1 > "$P/host.env"
echo 1 > "$H/seen/work.a"; echo 1 > "$H/seen/work.b"
"$H/bin/tick.sh"; settle
check "the host's pause stops every project" '[ "$(ran a)" -eq 0 ] && [ "$(ran b)" -eq 0 ] && grep -q "host paused" "$P/state/logs/host.log"' \
    "a=$(ran a) b=$(ran b) $(cat "$P/state/logs/host.log" 2>&1)"
reset

# --- chaining across projects ---------------------------------------------------------------------
# a's only issue is done during its tick, which leaves work for b: at the chain boundary the split
# gives the next tick to b, and a's runner becomes b's, from the host's own environment.
printf '%s\n' STAGGER_SECONDS=0 > "$P/host.env"
echo 1 > "$H/seen/work.a"; touch "$H/seen/handoff.a" "$H/seen/once.b"
"$H/bin/tick.sh"; settle
check "chaining asks the split again and hands the runner to the other project" \
    '[ "$(ran a)" -eq 1 ] && [ "$(ran b)" -eq 1 ] && grep -q "slot1 hands over to project b" "$P/a/state/logs/allocator.log"' \
    "a=$(ran a) b=$(ran b) $(cat "$P"/*/state/logs/allocator.log 2>&1)"
check "the runner it became works in b's state, with none of a's settings" \
    'grep -q "^state=$P/b/state slot=1 " "$H"/seen/b.* && grep -q "repo=example-org/b only_a=unset" "$H"/seen/b.*' "$(cat "$H"/seen/b.* 2>&1)"
check "a's slot is free again once its runner moved on" '"$HARNESS_BIN" lock test "$P/a/state/locks/slot1.lock"' ""
reset
# With no work left anywhere, the boundary ends the chain.
printf '%s\n' STAGGER_SECONDS=0 > "$P/host.env"
echo 1 > "$H/seen/work.a"; touch "$H/seen/once.a"
"$H/bin/tick.sh"; settle
check "with no other work, the boundary ends the chain" '[ "$(ran a)" -eq 1 ] && [ "$(ran b)" -eq 0 ]' "a=$(ran a) b=$(ran b)"
reset
# With work left in the runner's own project and none elsewhere, it chains there: one runner, as
# the seat's host cap allows one.
printf '%s\n' STAGGER_SECONDS=0 SEAT_CAP_claude=1 > "$P/host.env"
echo 2 > "$H/seen/work.a"; touch "$H/seen/each.a"
"$H/bin/tick.sh"; settle
check "a boundary with work left in its own project chains there" \
    '[ "$(ran a)" -eq 2 ] && [ "$(ran b)" -eq 0 ] && grep -q "slot1 chains tick 2 after .*the host.s split gives it this project" "$P/a/state/logs/allocator.log"' \
    "a=$(ran a) b=$(ran b) $(cat "$P/a/state/logs/allocator.log" 2>&1)"
reset
# The ticks a runner chained count across a handover: b's MAX_CHAIN of 2 ends it after one tick there.
project b MAX_CHAIN=2
echo 1 > "$H/seen/work.a"; touch "$H/seen/handoff.a"
"$H/bin/tick.sh"; settle
check "MAX_CHAIN bounds a runner across the projects it moved through" \
    '[ "$(ran a)" -eq 1 ] && [ "$(ran b)" -eq 1 ]' "a=$(ran a) b=$(ran b) $(cat "$P"/*/state/logs/allocator.log 2>&1)"
project b
reset

# --- a relative folder, and a seat lock held too long ---------------------------------------------
usage 75
touch "$H/seen/hold"; echo 2 > "$H/seen/work.a"; echo 2 > "$H/seen/work.b"
( cd "$H" && HARNESS_PROJECTS_DIR=projects "$H/bin/tick.sh" ); live 1; sleep 0.3
( cd "$H" && HARNESS_PROJECTS_DIR=./projects "$H/bin/tick.sh" ); sleep 0.5
check "a relative HARNESS_PROJECTS_DIR still keeps one seat's cap across projects" \
    '[ $(( $(ran a) + $(ran b) )) -eq 1 ]' \
    "a=$(ran a) b=$(ran b)"
reset
usage 10
printf '%s\n' STAGGER_SECONDS=0 SEAT_LOCK_WAIT_S=1 > "$P/host.env"
echo 1 > "$H/seen/work.a"
( exec 9>>"$P/state/locks/seats.lock"; "$HARNESS_BIN" lock take <&9; sleep 6 ) &
holder=$!
sleep 0.3
HARNESS_INSTANCE_DIR="$P/a" "$H/bin/tick.sh" runner 2 0
check "a seat lock held too long makes the runner start nothing, and says so" \
    '[ "$(ran a)" -eq 0 ] && grep -q "slot1 starts nothing: the host.s seats.lock was held past 1s" "$P/a/state/logs/allocator.log"' \
    "a=$(ran a) $(cat "$P/a/state/logs/allocator.log" 2>&1)"
kill "$holder" 2>/dev/null; wait "$holder" 2>/dev/null

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
