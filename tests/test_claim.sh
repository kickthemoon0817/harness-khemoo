#!/usr/bin/env bash
# Exercises libexec/claim.sh in a scratch harness home, with a sleeping process as a live holder.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
H=$(mktemp -d)
sleep 600 & A=$!
trap 'kill $A 2>/dev/null; rm -rf "$H"' EXIT
mkdir -p "$H/libexec" "$H/state/locks"
cp "$here/libexec/claim.sh" "$H/libexec/claim.sh"
export HARNESS_HOME="$H"
L="$H/state/locks"; CLAIM="$H/libexec/claim.sh"
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }

out=$("$CLAIM" acquire 7); check "a free issue is claimed by this tick" '[[ "$out" == ACQUIRED ]] && grep -q "^7 $$ " "$L/claim.7"' "$out"
out=$("$CLAIM" acquire 7); check "the holder may claim again" '[[ "$out" == ACQUIRED ]]' "$out"
echo "8 $A 2026-09-28T00:00:00Z" > "$L/claim.8"
out=$("$CLAIM" acquire 8); rc=$?
check "a live other holder keeps the issue" '[ "$rc" -eq 1 ] && [[ "$out" == "BUSY 8 $A "* ]] && grep -q "^8 $A " "$L/claim.8"' "rc=$rc $out"
sleep 0 & D=$!; wait $D
echo "9 $D 2026-09-28T00:00:00Z" > "$L/claim.9"
out=$("$CLAIM" acquire 9); check "a dead holder's issue is taken over" '[[ "$out" == ACQUIRED ]] && grep -q "^9 $$ " "$L/claim.9"' "$out"
out=$("$CLAIM" status 8); check "status names a live holder" '[[ "$out" == "HELD 8 $A "* ]]' "$out"
echo "10 $D 2026-09-28T00:00:00Z" > "$L/claim.10"
out=$("$CLAIM" status 10); check "status names a dead holder" '[[ "$out" == "ORPHAN 10 $D "* ]]' "$out"
out=$("$CLAIM" status 11); check "status of an unclaimed issue is free" '[[ "$out" == free ]]' "$out"
mkdir -p "$H/st"
out=$(HARNESS_STATE="$H/st" "$CLAIM" acquire 12); check "the claim lives under HARNESS_STATE when set" '[[ "$out" == ACQUIRED ]] && [ -s "$H/st/locks/claim.12" ] && [ ! -e "$L/claim.12" ]' "$out"
"$CLAIM" acquire abc >/dev/null 2>&1; rc=$?; check "a non-numeric issue is refused" '[ "$rc" -eq 2 ]' "rc=$rc"
"$CLAIM" take 7 >/dev/null 2>&1; rc=$?; check "an unknown command is refused" '[ "$rc" -eq 2 ]' "rc=$rc"

# A dead holder that a slot file still records is held while that slot's runner lives: the runner is
# deciding whether to retry the tick. A leftover child holding the slot lock is no runner.
start_of() { local stat; local -a f; stat=$(cat "/proc/$1/stat"); read -ra f <<<"${stat##*) }"; echo "${f[19]}"; }
echo "16 $D 2026-09-28T00:00:00Z" > "$L/claim.16"
echo "$D 1 x claude m work" > "$L/slot2.tick"
sleep 30 & R=$!
echo "$R $(start_of "$R") $(cat /proc/sys/kernel/random/boot_id)" > "$L/slot2.runner"
out=$("$CLAIM" acquire 16); rc=$?; st=$("$CLAIM" status 16)
check "a dead holder whose runner still lives keeps the issue" '[ "$rc" -eq 1 ] && [[ "$out" == "BUSY 16 $D "* ]] && [[ "$st" == "HELD 16 $D "* ]]' "rc=$rc $out $st"
echo "$R 1 $(cat /proc/sys/kernel/random/boot_id)" > "$L/slot2.runner"
st=$("$CLAIM" status 16)
check "a runner pid whose start time differs is no runner" '[[ "$st" == "ORPHAN 16 $D "* ]]' "$st"
echo "$R $(start_of "$R") $(cat /proc/sys/kernel/random/boot_id)" > "$L/slot2.runner"
kill "$R"; wait "$R" 2>/dev/null
flock -o "$L/slot2.lock" sleep 30 & K=$!
until ! flock -n "$L/slot2.lock" true 2>/dev/null; do sleep 0.05; done
st=$("$CLAIM" status 16)
check "with the runner gone, a leftover holding the slot lock keeps nothing" '[[ "$st" == "ORPHAN 16 $D "* ]]' "$st"
out=$("$CLAIM" acquire 16); check "and the issue is free" '[[ "$out" == ACQUIRED ]]' "$out"
kill "$K"; wait "$K" 2>/dev/null
rm -f "$L/slot2.tick" "$L/slot2.runner"

# With the supervisor on every new claim is logged for its loop signal, a holder's own again none.
out=$(HARNESS_SUPERVISOR=1 "$CLAIM" acquire 17; HARNESS_SUPERVISOR=1 "$CLAIM" acquire 17)
echo "18 $D 2026-09-28T00:00:00Z" > "$L/claim.18"
HARNESS_SUPERVISOR=1 "$CLAIM" acquire 18 >/dev/null
check "a holder taking its own claim again logs no new claim" \
    '[ "$(grep -c "^17 " "$H/state/claims.log")" = 1 ] && [ "$(grep -c "^18 " "$H/state/claims.log")" = 1 ]' "$(cat "$H/state/claims.log" 2>/dev/null)"

# With libexec/tick-pid.sh beside it, the claim belongs to the tick the runner recorded in its slot
# file, whatever agent runs it, a non-dumpable one included, and a shell outside any tick takes none.
cp "$here/libexec/tick-pid.sh" "$H/libexec/"
cc -o "$H/nodump" "$here/tests/fixtures/nodump.c" || { echo "FAIL cc cannot build the non-dumpable stand-in"; exit 1; }
export HARNESS_STATE="$H/state" CLAIM H
unset HARNESS_TICK FLEET_SESSION
record() {  # $1 = pid: recorded as slot 1's tick, as the runner records the agent it starts
    local stat; local -a f
    stat=$(cat "/proc/$1/stat"); read -ra f <<<"${stat##*) }"
    printf '%s %s %s codex m work\n' "$1" "${f[19]}" "$(cat /proc/sys/kernel/random/boot_id)" > "$L/slot1.tick"
}
"$H/nodump" 'until [ -s "$H/state/locks/slot1.tick" ]; do sleep 0.05; done; "$CLAIM" acquire 13 > "$H/out" 2>&1' 3 &
agent=$!
sleep 0.2; record "$agent"
for _ in $(seq 100); do [ -s "$H/out" ] && break; sleep 0.05; done
status=$("$CLAIM" status 13)
check "a non-dumpable agent's tool shell claims for the agent, held while it runs" \
    'grep -qx ACQUIRED "$H/out" && grep -q "^13 $agent " "$L/claim.13" && [[ "$status" == "HELD 13 $agent "* ]]' \
    "$(cat "$H/out") $(cat "$L/claim.13" 2>/dev/null) status=$status"
kill "$agent" 2>/dev/null; wait "$agent" 2>/dev/null
rm -f "$L/slot1.tick"
bash -c 'bash -c "\"\$CLAIM\" acquire 14 > \"\$H/out\" 2>&1; echo rc=\$? >> \"\$H/out\""; true'
check "a shell that no slot file records takes no claim" \
    'grep -qx "rc=2" "$H/out" && [ ! -e "$L/claim.14" ]' "$(cat "$H/out")"

# A shell that names itself fleetd and forges FLEET_SESSION takes neither a claim nor the merge lock.
cp "$here/libexec/merge-lock.sh" "$H/libexec/"
cp "$(command -v bash)" "$H/fleetd"
export MERGE="$H/libexec/merge-lock.sh"
cat > "$H/spoof.sh" <<'EOF'
FLEET_SESSION=forged bash -c '"$CLAIM" acquire 15 > "$H/out" 2>&1; echo "claim rc=$?" >> "$H/out"; "$MERGE" acquire 15 >> "$H/out" 2>&1; echo "merge rc=$?" >> "$H/out"'
EOF
"$H/fleetd" "$H/spoof.sh"
check "a renamed bash under a forged FLEET_SESSION takes no claim and no merge lock" \
    'grep -qx "claim rc=2" "$H/out" && grep -qx "merge rc=2" "$H/out" && [ ! -e "$L/claim.15" ] && [ ! -e "$L/merge.lock" ]' "$(cat "$H/out")"

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
