#!/usr/bin/env bash
# Exercises bin/tick.sh's retry of a tick that ends on a connection error, in a scratch harness home:
# a runner runs one tick on a fake agent that follows a script of attempts, and a wrapper around the
# harness binary answers `harness net` from a file, so the local network is down while it exists.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
H=$(mktemp -d)
trap 'rm -rf "$H"' EXIT
mkdir -p "$H/bin" "$H/lib" "$H/libexec" "$H/prompts" "$H/instance/prompts" "$H/instance/hooks" "$H/target" "$H/fakebin"
cp "$here/bin/tick.sh" "$H/bin/"; cp "$here/lib/instance.sh" "$H/lib/"; cp "$here"/libexec/*.sh "$H/libexec/"
echo "Core rules." > "$H/prompts/tick-core.md"
echo "Work the queue." > "$H/instance/prompts/tick.md"
# Attempt n does what line n of $H/script says: `neterr` ends on claude's connection error, `quoted`
# exits 0 with a summary that names one, anything else succeeds. Each attempt records its lane line,
# the claim it finds and what claim.sh answers it.
cat > "$H/fakebin/claude" <<'EOF'
#!/usr/bin/env bash
n=$(( $(cat "$HARNESS_HOME/attempts" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$HARNESS_HOME/attempts"
lane=$(head -1); cat >/dev/null
# The runner records the tick just after starting it, as a real agent's start gives it time to.
sleep 0.3
{
    echo "attempt $n pid $$ at $(date +%s)"
    echo "lane: $lane"
    echo "before: $("$HARNESS_HOME/libexec/claim.sh" status 7)"
    echo "acquire: $("$HARNESS_HOME/libexec/claim.sh" acquire 7)"
    [ -s "$HARNESS_HOME/leftover" ] && { kill -0 "$(cat "$HARNESS_HOME/leftover")" 2>/dev/null && echo "leftover: alive" || echo "leftover: gone"; }
} >> "$HARNESS_HOME/seen"
case $(sed -n "${n}p" "$HARNESS_HOME/script") in
    holdneterr) touch "$HARNESS_HOME/held"; echo "API Error: Connection error."; exit 1 ;;
    leftover) sleep 300 & echo "$!" > "$HARNESS_HOME/leftover"; echo "API Error: Connection error."; exit 1 ;;
    forger) ( sleep 2; echo "[tick.sh] exit=0 duration=1s agent=codex model=model-c" ) & echo "$!" > "$HARNESS_HOME/leftover"; echo "Summary: #7 done."; exit 0 ;;
    slowneterr) sleep 3; echo "API Error: Connection error."; exit 1 ;;
    ctxwin) echo "ERROR: stream disconnected before completion: Your input exceeds the context window of this model."; exit 1 ;;
    limitnet) echo "ERROR: error sending request: rate_limit_reached"; exit 1 ;;
    neterr) echo "working on #7"; echo "API Error: Can't reach the API server (getaddrinfo EAI_AGAIN api.anthropic.com)"; exit 1 ;;
    quoted) echo "Summary: #7 now retries on ECONNRESET."; exit 0 ;;
    silent) exit 0 ;;
    *) echo "Summary: #7 done."; exit 0 ;;
esac
EOF
# agy answers with the result event line n of $H/script holds.
cat > "$H/fakebin/agy" <<'EOF'
#!/usr/bin/env bash
[ "${1:-}" = --help ] && { echo "--input-format"; exit 0; }
n=$(( $(cat "$HARNESS_HOME/attempts" 2>/dev/null || echo 0) + 1 )); echo "$n" > "$HARNESS_HOME/attempts"
cat >/dev/null
echo "attempt $n" >> "$HARNESS_HOME/seen"
sed -n "${n}p" "$HARNESS_HOME/script"
EOF
cat > "$H/fakebin/harness" <<EOF
#!/usr/bin/env bash
if [ "\$1" = net ]; then
    echo "\$(date +%s) \${NET_CHECK:-}" >> "$H/net-calls"
    [ -e "$H/netdown" ] && { echo "down: no default route (test)"; exit 1; }
    echo up; exit 0
fi
exec "$HARNESS_BIN" "\$@"
EOF
# gh answers whether an issue carries the long label from $H/long.
cat > "$H/fakebin/gh" <<EOF
#!/usr/bin/env bash
[ -e "$H/long" ] && echo true || echo false
EOF
cat > "$H/fakebin/crontab" <<'EOF'
#!/usr/bin/env bash
echo "*/2 * * * * $HARNESS_HOME/bin/tick.sh"
EOF
# Held while $H/held exists.
cat > "$H/instance/hooks/hold" <<EOF
#!/usr/bin/env bash
[ -e "$H/held" ] && { echo "a dependency is down"; exit 0; }
exit 1
EOF
ln -s claude "$H/fakebin/codex"
chmod +x "$H/fakebin/"* "$H/instance/hooks/hold"
mkdir -p "$H/home/.codex/sessions/2026/11/28"
printf '{"timestamp":"%s","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_id":"codex","primary":{"used_percent":30,"window_minutes":10080,"resets_at":%s},"secondary":null}}}\n' \
    "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$(( $(date +%s) + 86400 ))" > "$H/home/.codex/sessions/2026/11/28/rollout-a.jsonl"
git -C "$H/target" init -q
env_file() {  # $1 = TICK_MODELS, then extra lines
    local models=$1; shift
    cat > "$H/instance/harness.env" <<EOF
TARGET_REPO=$H/target
WORKTREE_ROOT=$H/worktrees
GH_REPO=example-org/example-repo
HARNESS_BIN=$H/fakebin/harness
AGENT_BIN_claude=$H/fakebin/claude
AGENT_BIN_agy=$H/fakebin/agy
AGENT_BIN_codex=$H/fakebin/codex
AGENT_FLAGS_codex=
AGENT_FLAGS_claude=
AGENT_FLAGS_agy=
TICK_MODELS=$models
MAX_SLOTS=1
USAGE_CACHE=$H/usage-cache.json
USAGE_FETCH=$H/no-fetch
# The fake agy runs ticks only; its quota, from agy usage, is test_usage.sh's.
USAGE_SOURCE_agy=none
CHAIN_MIN_TICK_S=100000
NET_BACKOFF_S=1
EOF
    printf '%s\n' "$@" >> "$H/instance/harness.env"
}
unset HARNESS_TICK FLEET_SESSION HARNESS_STATE SUPERVISOR
export HARNESS_HOME="$H" HARNESS_PATH="$H/fakebin:$PATH" HOME="$H/home"
S="$H/state"; L="$S/locks"; LOG="$S/logs/allocator.log"
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }
fresh() {  # $@ = the attempts' script
    rm -rf "$S" "$H/seen" "$H/attempts" "$H/net-calls" "$H/netdown" "$H/held" "$H/leftover"
    printf '%s\n' "$@" > "$H/script"
    printf '{"timestamp": %s000, "data": {"fiveHourPercent": 10, "weeklyPercent": 20}}\n' "$(date +%s)" > "$H/usage-cache.json"
}
runner() { bash "$H/bin/tick.sh" runner 1 0; }
trailers() { cat "$S"/logs/tick-*.log 2>/dev/null | grep -c '^\[tick.sh\] exit='; }
state() { cat "$S/logs/allocator.log" 2>/dev/null; cat "$H/seen" 2>/dev/null; }

env_file claude:model-a NET_RETRY_S=60
fresh neterr neterr ok
runner
check "two connection errors, then the same tick completes" \
    '[ "$(cat "$H/attempts")" = 3 ] && [ "$(trailers)" = 3 ] && [ "$(( $(ls "$S"/logs/tick-*.log | wc -l) ))" = 1 ] && tail -1 "$S"/logs/tick-*.log | grep -q "exit=0"' "$(state)"
check "each retry is logged once" \
    '[ "$(grep -c "ended on a connection error; retry 1 in 1s" "$LOG")" = 1 ] && [ "$(grep -c "retry 2 in 2s" "$LOG")" = 1 ] && grep -q "holding #7" "$LOG"' "$(state)"
check "a retry is no chained tick" '! grep -q "chains tick" "$LOG"' "$(state)"
check "each retry finds the claim held and still its own, and takes no other" \
    '[ "$(grep -c "^acquire: ACQUIRED" "$H/seen")" = 3 ] && [ "$(grep "^before: " "$H/seen" | sed -n 2p | cut -d" " -f2-3)" = "HELD 7" ] \
     && [ "$(( $(ls "$L"/claim.[0-9]* | wc -l) ))" = 1 ]' "$(state)"
p2=$(sed -n 's/^attempt 2 pid \([0-9]*\).*/\1/p' "$H/seen")
check "the claim moves to the retry before it starts" \
    'grep "^before: " "$H/seen" | sed -n 2p | grep -q "^before: HELD 7 $p2 "' "$(state)"
check "the retry's lane line names the claim it holds" \
    'grep "^lane: " "$H/seen" | sed -n 2p | grep -q "Its claim on #7 is still this tick.s: resume it"' "$(state)"
check "no outage: harness net is asked only before a retry" '[ "$(( $(wc -l < "$H/net-calls") ))" = 2 ]' "$(cat "$H/net-calls")"

fresh neterr ok
touch "$H/netdown"
( sleep 4; rm -f "$H/netdown"; date +%s > "$H/net-back" ) &
runner
wait
back=$(cat "$H/net-back"); started=$(sed -n 's/^attempt 2 pid [0-9]* at //p' "$H/seen")
check "with the local network down the runner waits, then resumes" \
    'grep -q "slot1 waits for the local network: down: no default route (test)" "$LOG" && [ -n "$started" ] && [ "$started" -ge "$back" ] \
     && [ "$(grep -c "retry 1 in" "$LOG")" = 1 ] && [ "$(cat "$H/attempts")" = 2 ]' "back=$back $(state)"

fresh neterr neterr neterr neterr neterr neterr neterr neterr
env_file claude:model-a NET_RETRY_S=4
start=$(date +%s); runner; took=$(( $(date +%s) - start ))
check "after NET_RETRY_S the runner gives up" \
    'grep -q "slot1 claude:model-a gives up on connection error [0-9]*: NET_RETRY_S (4s) passed" "$LOG" && [ "$took" -lt 20 ]' "took=${took}s $(state)"
check "and ends as a failed tick: an exit=1 trailer, the claim orphaned, no slot record, no chain" \
    'tail -1 "$S"/logs/tick-*.log | grep -q "exit=1" && "$H/libexec/claim.sh" status 7 | grep -q "^ORPHAN 7 " && [ ! -e "$L/slot1.tick" ] && ! grep -q "chains tick" "$LOG"' \
    "$(HARNESS_STATE=$S "$H/libexec/claim.sh" status 7) $(state)"

fresh quoted
env_file claude:model-a NET_RETRY_S=60
runner
check "a tick that exits 0 with an error named in its summary is not retried" \
    '[ "$(cat "$H/attempts")" = 1 ] && ! grep -q "connection error" "$LOG" 2>/dev/null' "$(state)"

fresh '{"event":"result","result":{"status":"SUCCESS","response":"Summary: the API Error: getaddrinfo EAI_AGAIN case is handled."}}'
env_file agy:model-g NET_RETRY_S=60
runner
check "agy: a connection error inside a SUCCESS response is no retry" \
    '[ "$(cat "$H/attempts")" = 1 ] && ! grep -q "connection error" "$LOG" 2>/dev/null' "$(state)"
fresh '{"event":"result","result":{"status":"ERROR","error":"getaddrinfo EAI_AGAIN generativelanguage.googleapis.com"}}' \
    '{"event":"result","result":{"status":"SUCCESS","response":"Summary: done."}}'
runner
check "agy: an ERROR result with a connection error is retried" \
    '[ "$(cat "$H/attempts")" = 2 ] && grep -q "slot1 agy:model-g ended on a connection error; retry 1" "$LOG"' "$(state)"

# A hold that outlasts the retry: the claim is released, and resumes first when the hold ends.
fresh holdneterr neterr
env_file claude:model-a NET_RETRY_S=3
runner
check "a retry waits while the harness is held, then gives its claim up to the hold" \
    '[ "$(cat "$H/attempts")" = 1 ] && grep -q "gives up on connection error 1" "$LOG" && grep -q "^7 " "$L/hold-released"' "$(state)"
rm -f "$H/held"; echo ok > "$H/script"; rm -f "$H/attempts"
runner
check "when the hold ends, its released claim resumes first, noted in the allocator log" \
    'grep -q "hold ended; the claims it released resume first: #7" "$LOG" && grep -q "^lane: .*A hold released the claims on #7: among the issues you may claim, resume those first" "$H/seen"' "$(state)"
rm -f "$H/attempts"; : > "$H/seen"
runner
check "once claimed again, it is no longer named" '! grep -q "A hold released" "$H/seen"' "$(state)"

# The network down and the harness held through the whole wait: the hold still gets the claim.
fresh holdneterr
env_file claude:model-a NET_RETRY_S=3
touch "$H/netdown"
runner
check "a claim given up with the network down while held resumes first after the hold" \
    'grep -q "gives up on connection error 1" "$LOG" && grep -q "^7 " "$L/hold-released"' "$(state)"

# An entry no tick claims lasts an hour, so it cannot keep the launcher starting ticks.
fresh ok
mkdir -p "$L"; echo "7 1 $(( $(date +%s) - 4000 ))" > "$L/resume-first"
runner
check "a resume-first entry over an hour old is no longer named" '! grep -q "A hold released" "$H/seen" && [ ! -s "$L/resume-first" ]' "$(state)"

# A stop sent to the tick while its retry waits reaches the runner, which stands in for it.
fresh neterr ok
env_file claude:model-a NET_RETRY_S=60 NET_BACKOFF_S=30
# As the launcher starts it, in a session of its own.
"$HARNESS_BIN" session bash "$H/bin/tick.sh" runner 1 0 & rpid=$!
n=0; until grep -q "retry 1 in 30s" "$LOG" 2>/dev/null || [ "$n" -ge 200 ]; do sleep 0.05; n=$((n + 1)); done
standin=$(cut -d' ' -f1 "$L/slot1.tick" 2>/dev/null)
kill -TERM -- "-$standin" 2>/dev/null
wait "$rpid"; rc=$?
check "a stop during the wait ends the tick as a stopped one, its claim released" \
    '[ "$standin" = "$rpid" ] && [ "$rc" = 143 ] && tail -1 "$S"/logs/tick-*.log | grep -q "exit=143" && [ ! -e "$L/slot1.tick" ] \
     && "$H/libexec/claim.sh" status 7 | grep -q "^ORPHAN 7 " && [ "$(cat "$H/attempts")" = 1 ]' "standin=$standin rpid=$rpid rc=$rc $(state)"

env_file claude:model-a NET_BACKOFF_S=0
out=$(bash "$H/bin/tick.sh" check 2>&1)
check "check refuses a NET_BACKOFF_S of 0" 'echo "$out" | grep -q "NET_BACKOFF_S must be a whole number of seconds above 0"' "$out"

# A hold that ends inside the retry's bound: the same tick goes on, its claim kept.
fresh holdneterr ok
env_file claude:model-a NET_RETRY_S=60
( sleep 3; rm -f "$H/held" ) &
runner
wait
check "a hold that ends in time lets the retry go on with its claim" \
    '[ "$(cat "$H/attempts")" = 2 ] && grep "^lane: " "$H/seen" | sed -n 2p | grep -q "Its claim on #7" && [ ! -s "$L/hold-released" ]' "$(state)"

# A retried tick re-takes the claim its runner handed it: no new claim for the supervisor's loop signal.
fresh neterr neterr ok
env_file claude:model-a NET_RETRY_S=60 SUPERVISOR=1
SUPERVISOR=1 runner
check "with the supervisor on, a retried tick logs one claim, not one per attempt" \
    '[ "$(cat "$H/attempts")" = 3 ] && [ "$(grep -c "^7 " "$S/claims.log")" = 1 ]' "$(cat "$S/claims.log" 2>/dev/null) $(state)"

# What a dead attempt left running is stopped before the retry.
fresh leftover ok
env_file claude:model-a NET_RETRY_S=60 NET_CHECK=route
runner
check "the dead attempt's leftovers are stopped before the retry" \
    '[ "$(cat "$H/attempts")" = 2 ] && grep -q "^leftover: gone" "$H/seen"' "$(state)"
check "harness net is asked with the instance's NET_CHECK" 'grep -q " route$" "$H/net-calls"' "$(cat "$H/net-calls")"

# A job a tick leaves running ends before the trailer, so nothing it writes follows the runner's.
fresh forger
env_file claude:model-a
runner
sleep 3
check "what a finished attempt left running is stopped before its trailer" \
    '! kill -0 "$(cat "$H/leftover")" 2>/dev/null && tail -1 "$S"/logs/tick-*.log | grep -q "^\[tick.sh\] exit=0 .* model=model-a$" && ! grep -q "model=model-c" "$S"/logs/tick-*.log' \
    "$(cat "$S"/logs/tick-*.log) $(state)"

# An attempt that ended well with no summary is marked so in its trailer, for `harness defects`:
# claude's when it printed nothing, agy's when its result had no response; codex's never, since what
# it prints around a summary was never checked.
last_trailer() { grep -h '^\[tick.sh\] exit=' "$S"/logs/tick-*.log | tail -n 1; }
fresh silent
env_file claude:model-a
runner
check "claude: an attempt that printed nothing is marked silent" \
    'last_trailer | grep -q "^\[tick.sh\] exit=0 .* model=model-a summary=none$"' "$(state) $(last_trailer)"
fresh ok
runner
check "claude: an attempt with its summary is not" 'last_trailer | grep -q " model=model-a$"' "$(last_trailer)"
fresh silent
env_file codex:model-c
runner
check "codex: never marked" 'last_trailer | grep -q "^\[tick.sh\] exit=0 .* model=model-c$"' "$(last_trailer)"
fresh '{"event":"result","result":{"status":"SUCCESS","response":""}}'
env_file agy:model-g
runner
check "agy: a result with no response is marked silent" \
    'last_trailer | grep -q "^\[tick.sh\] exit=0 .* model=model-g summary=none$"' "$(last_trailer)"
fresh '{"event":"result","result":{"status":"SUCCESS","response":"Summary: done."}}'
runner
check "agy: one with its response is not" 'last_trailer | grep -q " model=model-g$"' "$(last_trailer)"

# An attempt that ran a while met a new outage: it gets its own bound.
fresh neterr slowneterr ok
env_file claude:model-a NET_RETRY_S=4
runner
check "a later, separate outage gets a bound of its own" \
    '[ "$(cat "$H/attempts")" = 3 ] && ! grep -q "gives up" "$LOG"' "$(state)"

# codex: a stream cut off by the context window, or a usage limit, is no connection error.
for mode in ctxwin limitnet; do
    fresh "$mode"
    env_file codex:model-x NET_RETRY_S=60 CHAIN_MIN_TICK_S=0 MAX_CHAIN=1
    runner
    check "codex: $mode is not retried as a connection error" \
        '[ "$(cat "$H/attempts")" = 1 ] && ! grep -q "connection error" "$LOG" 2>/dev/null' "$(state)"
done

# An API that fails now and then: each failure is a new outage, but the tick's own budget bounds them.
fresh $(printf 'slowneterr %.0s' $(seq 25))
env_file claude:model-a NET_RETRY_S=4 TICK_BUDGET_MIN=1 LONG_TICK_BUDGET_MIN=3
start=$(date +%s); runner; took=$(( $(date +%s) - start ))
check "a flapping API is retried no longer than the tick's own budget" \
    'grep -q "gives up on connection error [0-9]*: the tick.s budget (1 min) passed" "$LOG" && [ "$took" -lt 90 ]' "took=${took}s $(state)"

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
