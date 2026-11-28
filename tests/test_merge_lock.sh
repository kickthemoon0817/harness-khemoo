#!/usr/bin/env bash
# Exercises libexec/merge-lock.sh, the wrapper of `harness merge-lock`, in a scratch harness home,
# with a sleeping process as a live holder.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
: "${HARNESS_BIN:?run through tests/run.sh, which builds the harness binary}"
H=$(mktemp -d)
sleep 600 & A=$!
trap 'kill $A 2>/dev/null; rm -rf "$H"' EXIT
mkdir -p "$H/libexec"
cp "$here/libexec/merge-lock.sh" "$H/libexec/merge-lock.sh"
export HARNESS_HOME="$H"
unset HARNESS_STATE HARNESS_TICK FLEET_SESSION FLEET_SESSION_TICK
# This shell is the tick each lock below is taken under, as the runner records the agent it starts.
mkdir -p "$H/state/locks"
printf '%s %s claude m landing\n' $$ "$("$HARNESS_BIN" identity $$)" > "$H/state/locks/slot1.tick"
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }
ML="$H/libexec/merge-lock.sh"; F="$H/state/locks/merge.lock"

out=$("$ML" acquire 7); check "a free lock is taken, its directory made" '[[ "$out" == ACQUIRED ]] && grep -q "^7 $$ " "$F"' "$out"
out=$("$ML" release 7); check "the holder releases it" '[[ "$out" == RELEASED ]] && [ ! -e "$F" ]' "$out"
out=$("$ML" release); check "a lock no one holds is not released" '[[ "$out" == NOT-HOLDER ]]' "$out"
echo "8 $A 2026-09-28T00:00:00Z" > "$F"
out=$("$ML" acquire 9); rc=$?
check "a live other holder keeps it" '[ "$rc" -eq 1 ] && [[ "$out" == "BUSY 8 $A "* ]]' "rc=$rc $out"
rm -f "$F"
for bad in "7 1" $'7\n1 1' "" "-1" "7x"; do
    out=$("$ML" acquire "$bad" 2>&1); rc=$?
    check "an issue of '$(printf %q "$bad")' is refused and writes nothing" '[ "$rc" -eq 2 ] && [ ! -e "$F" ]' "rc=$rc $out"
done
out=$("$ML" status); check "status of a free lock" '[[ "$out" == free ]]' "$out"
echo "8 $A 2026-09-28T00:00:00Z" > "$F"
out=$("$ML" status); check "status names a live holder" '[[ "$out" == "HELD 8 $A "* ]]' "$out"
out=$("$ML" release 8); check "another tick's lock is not released" '[[ "$out" == NOT-HOLDER ]] && [ -s "$F" ]' "$out"
rm -f "$H/state/locks/slot1.tick"
out=$("$ML" acquire 9 2>&1); rc=$?
check "a shell that no slot file records takes no lock" '[ "$rc" -eq 2 ] && [[ "$out" == ERROR:* ]] && grep -q "^8 $A " "$F"' "rc=$rc $out"

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
