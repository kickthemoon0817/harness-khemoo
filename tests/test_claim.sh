#!/usr/bin/env bash
# Exercises libexec/claim.sh, the wrapper of `harness claim`, in a scratch harness home, with a
# sleeping process as a live holder.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
: "${HARNESS_BIN:?run through tests/run.sh, which builds the harness binary}"
H=$(mktemp -d)
sleep 600 & A=$!
trap 'kill $A 2>/dev/null; rm -rf "$H"' EXIT
mkdir -p "$H/libexec" "$H/state/locks"
cp "$here/libexec/claim.sh" "$H/libexec/claim.sh"
export HARNESS_HOME="$H"
unset HARNESS_STATE HARNESS_TICK FLEET_SESSION FLEET_SESSION_TICK HARNESS_SUPERVISOR
L="$H/state/locks"; CLAIM="$H/libexec/claim.sh"
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }
record() {  # $1 = pid, $2 = state directory: recorded as slot 1's tick, as the runner records the agent it starts
    printf '%s %s codex m work\n' "$1" "$("$HARNESS_BIN" identity "$1")" > "$2/locks/slot1.tick"
}
# This shell is the tick each claim below is taken under.
mkdir -p "$H/st/locks"; record $$ "$H/state"; record $$ "$H/st"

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
out=$(HARNESS_STATE="$H/st" "$CLAIM" acquire 12); check "the claim lives under HARNESS_STATE when set" '[[ "$out" == ACQUIRED ]] && [ -s "$H/st/locks/claim.12" ] && [ ! -e "$L/claim.12" ]' "$out"
"$CLAIM" acquire abc >/dev/null 2>&1; rc=$?; check "a non-numeric issue is refused" '[ "$rc" -eq 2 ]' "rc=$rc"
"$CLAIM" take 7 >/dev/null 2>&1; rc=$?; check "an unknown command is refused" '[ "$rc" -eq 2 ]' "rc=$rc"

# A dead holder that a slot file still records is held while that slot's runner lives: the runner is
# deciding whether to retry the tick. A leftover child holding the slot lock is no runner.
echo "16 $D 2026-09-28T00:00:00Z" > "$L/claim.16"
sleep 30 & R=$!
runner_id=$("$HARNESS_BIN" identity "$R"); read -r runner_start runner_boot <<<"$runner_id"
echo "$D 1 $runner_boot claude m work" > "$L/slot2.tick"
echo "$R $runner_id" > "$L/slot2.runner"
out=$("$CLAIM" acquire 16); rc=$?; st=$("$CLAIM" status 16)
check "a dead holder whose runner still lives keeps the issue" '[ "$rc" -eq 1 ] && [[ "$out" == "BUSY 16 $D "* ]] && [[ "$st" == "HELD 16 $D "* ]]' "rc=$rc $out $st"
echo "$R 1 $runner_boot" > "$L/slot2.runner"
st=$("$CLAIM" status 16)
check "a runner pid whose start time differs is no runner" '[[ "$st" == "ORPHAN 16 $D "* ]]' "$st"
echo "$R $runner_id" > "$L/slot2.runner"
kill "$R"; wait "$R" 2>/dev/null
bash -c 'exec 9>"$1"; until "$HARNESS_BIN" lock take <&9; do sleep 0.05; done; exec sleep 30' _ "$L/slot2.lock" & K=$!
until ! "$HARNESS_BIN" lock test "$L/slot2.lock"; do sleep 0.05; done
st=$("$CLAIM" status 16)
check "with the runner gone, a leftover holding the slot lock keeps nothing" '[[ "$st" == "ORPHAN 16 $D "* ]]' "$st"
out=$("$CLAIM" acquire 16); check "and the issue is free" '[[ "$out" == ACQUIRED ]]' "$out"
kill "$K"; wait "$K" 2>/dev/null
rm -f "$L/slot2.tick" "$L/slot2.runner"

# Planted files: a forged runner record, a FIFO and a symlink in place of records.
echo "20 $D 2026-09-28T00:00:00Z" > "$L/claim.20"
echo "$D 1 $runner_boot claude m work" > "$L/slotZZ.tick"; echo "$$ $("$HARNESS_BIN" identity $$)" > "$L/slotZZ.runner"
echo "$D 1 other-boot claude m work" > "$L/slot5.tick"; echo "$$ $("$HARNESS_BIN" identity $$)" > "$L/slot5.runner"
st=$("$CLAIM" status 20)
check "a runner record of no numeric slot, or a slot file of another boot, holds nothing" '[[ "$st" == "ORPHAN 20 $D "* ]]' "$st"
rm -f "$L"/slotZZ.* "$L"/slot5.*
mkfifo "$L/claim.21"
"$HARNESS_BIN" timeout 5 "$CLAIM" status 21 > "$H/fifo.out" 2>&1; rc=$?
check "a FIFO in place of a claim is no record and hangs nothing" '[ "$rc" -eq 0 ] && grep -qx free "$H/fifo.out"' "rc=$rc $(cat "$H/fifo.out")"
rm -f "$L/claim.21"
mv "$L/claim.guard" "$H/guard.away"; mkfifo "$L/claim.guard"
"$HARNESS_BIN" timeout 5 "$CLAIM" status 7 > "$H/fifo.out" 2>&1; rc=$?
check "a FIFO in place of the guard refuses the claim and hangs nothing" '[ "$rc" -eq 2 ] && grep -q "^ERROR: could not lock" "$H/fifo.out"' "rc=$rc $(cat "$H/fifo.out")"
rm -f "$L/claim.guard"; mv "$H/guard.away" "$L/claim.guard"
mkfifo "$H/state/claims.log.fifo"; mv "$H/state/claims.log" "$H/claims.away" 2>/dev/null; mv "$H/state/claims.log.fifo" "$H/state/claims.log"
HARNESS_SUPERVISOR=1 "$HARNESS_BIN" timeout 5 "$CLAIM" acquire 23 > "$H/fifo.out" 2>&1; rc=$?
check "a FIFO in place of claims.log hangs nothing" '[ "$rc" -ne 124 ]' "rc=$rc $(cat "$H/fifo.out")"
rm -f "$H/state/claims.log"; mv "$H/claims.away" "$H/state/claims.log" 2>/dev/null
echo keep > "$H/elsewhere"; ln -s "$H/elsewhere" "$L/claim.22"
out=$("$CLAIM" acquire 22)
check "a symlink in place of a claim is replaced, never written through" \
    '[[ "$out" == ACQUIRED ]] && [ "$(cat "$H/elsewhere")" = keep ] && [ ! -L "$L/claim.22" ] && grep -q "^22 $$ " "$L/claim.22"' "$out"
"$HARNESS_BIN" lock take </dev/null 2>/dev/null; rc=$?
check "lock take refuses a stdin that is no lock file" '[ "$rc" -eq 2 ]' "rc=$rc"

# With the supervisor on every new claim is logged for its loop signal, a holder's own again none.
out=$(HARNESS_SUPERVISOR=1 "$CLAIM" acquire 17; HARNESS_SUPERVISOR=1 "$CLAIM" acquire 17)
echo "18 $D 2026-09-28T00:00:00Z" > "$L/claim.18"
HARNESS_SUPERVISOR=1 "$CLAIM" acquire 18 >/dev/null
check "a holder taking its own claim again logs no new claim" \
    '[ "$(grep -c "^17 " "$H/state/claims.log")" = 1 ] && [ "$(grep -c "^18 " "$H/state/claims.log")" = 1 ]' "$(cat "$H/state/claims.log" 2>/dev/null)"

out=$("$CLAIM" release 9); check "the holder releases its claim" '[[ "$out" == RELEASED ]] && [ ! -e "$L/claim.9" ]' "$out"
out=$("$CLAIM" release 8); check "another tick's claim is not released" '[[ "$out" == NOT-HOLDER ]] && [ -s "$L/claim.8" ]' "$out"
out=$(HARNESS_SUPERVISOR=1 "$CLAIM" acquire 19)
check "with the supervisor on, a claim is logged" '[[ "$out" == ACQUIRED ]] && grep -q "^19 $$ " "$H/state/claims.log"' "$out $(cat "$H/state/claims.log" 2>/dev/null)"
# The guard is the lock util-linux's flock takes, so a claim waits for a shell holding it.
if type -P flock >/dev/null; then
    flock -o "$L/claim.guard" sleep 1.5 & g=$!
    sleep 0.3; "$CLAIM" status 7 > "$H/waiting" & w=$!
    sleep 0.5; early=$(cat "$H/waiting"); wait "$w"; wait "$g"
    check "a claim waits for the guard flock(1) holds, then goes on" '[ -z "$early" ] && grep -q "^HELD 7 " "$H/waiting"' "early=$early $(cat "$H/waiting")"
    # A slot an old runner holds through flock(1) is held to the launcher's harness, and the reverse.
    flock -o "$L/slot3.lock" sleep 1 & g=$!
    sleep 0.3; "$HARNESS_BIN" lock test "$L/slot3.lock"; by_flock=$?; wait "$g"
    bash -c 'exec 9>"$1"; until "$HARNESS_BIN" lock take <&9; do sleep 0.05; done; sleep 1' _ "$L/slot3.lock" & g=$!
    sleep 0.3; flock -n "$L/slot3.lock" true; by_harness=$?; wait "$g"
    "$HARNESS_BIN" lock test "$L/slot3.lock"; after=$?
    check "a slot lock is one lock to flock(1) and to harness lock" \
        '[ "$by_flock" -eq 1 ] && [ "$by_harness" -eq 1 ] && [ "$after" -eq 0 ]' "flock-held=$by_flock harness-held=$by_harness after=$after"
fi
rm -f "$L/slot1.tick"

# The claim belongs to the tick the runner recorded in its slot file, whatever agent runs it, a
# non-dumpable one included (Linux, where that hides a process's /proc environ), and a shell
# outside any tick takes none.
export HARNESS_STATE="$H/state" CLAIM H
if [ "$(uname -s)" = Linux ]; then
    cc -o "$H/nodump" "$here/tests/fixtures/nodump.c" || { echo "FAIL cc cannot build the non-dumpable stand-in"; exit 1; }
    agent_cmd=("$H/nodump")
else
    printf '#!/usr/bin/env bash\nbash -c "$1"\nsleep "$2"\n' > "$H/agent"; chmod +x "$H/agent"
    agent_cmd=("$H/agent")
fi
"${agent_cmd[@]}" 'until [ -s "$H/state/locks/slot1.tick" ]; do sleep 0.05; done; "$CLAIM" acquire 13 > "$H/out" 2>&1' 3 &
agent=$!
sleep 0.2; record "$agent" "$H/state"
for _ in $(seq 100); do [ -s "$H/out" ] && break; sleep 0.05; done
status=$("$CLAIM" status 13)
check "an agent's tool shell claims for the agent, held while it runs" \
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
