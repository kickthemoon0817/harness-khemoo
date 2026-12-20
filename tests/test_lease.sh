#!/usr/bin/env bash
# `harness lease run` and `harness lease release` against a real fleetd with one gpu slot: the
# holder is the tick a slot file records, the command gets the grant's environment and the lease
# lives as long as it, a wait that runs out notes the claim comment and exits 75, a grant the
# usage windows or the budget refuse is given back, and the runner's release stops what an ended
# tick left. Needs cargo and /proc; without them the suite is skipped, except cargo in CI.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
unset HARNESS_TICK FLEET_SESSION FLEET_SESSION_TICK
if [ ! -r /proc/self/stat ]; then echo "SKIP test_lease.sh: no /proc, so no tick can be recorded"; exit 0; fi
if ! command -v cargo >/dev/null 2>&1; then
    if [ -n "${CI:-}" ]; then echo "FAIL cargo is not installed, and CI must run this suite"; exit 1; fi
    echo "SKIP test_lease.sh: cargo is not installed, so fleet and fleetd cannot be built"
    exit 0
fi
(cd "$here" && cargo build --quiet --locked --bin fleet --bin fleetd --bin harness) || { echo "FAIL cargo build"; exit 1; }
target=$(cd "$here" && cargo metadata --format-version 1 --no-deps | jq -r .target_directory)
FLEET="$target/debug/fleet"; FLEETD="$target/debug/fleetd"; HARNESS_BIN="${HARNESS_BIN:-$target/debug/harness}"

H=$(mktemp -d)
daemon=""
cleanup() { [ -n "$daemon" ] && kill "$daemon" 2>/dev/null; pkill -f "$H/" 2>/dev/null; rm -rf "$H"; }
trap cleanup EXIT
mkdir -p "$H/instance" "$H/state/locks" "$H/libexec" "$H/fakebin"
cat > "$H/fleetd.toml" <<EOF
device = "dev-a"
state_dir = "$H/fleetd"

[leases]
ttl_s = 10
keepalive_s = 1

[resources.gpu0]
kind = "gpu"
labels = { vram_gb = 24 }
grant_env = { CUDA_VISIBLE_DEVICES = "{slot}" }
EOF
cat > "$H/instance/fleet.toml" <<EOF
[devices.dev-a]
transport = "local"
socket = "$H/fleetd/fleetd.sock"
EOF
cat > "$H/instance/harness.env" <<EOF
GH_REPO=example-org/example-repo
TICK_BUDGET_MIN=10
EOF
# The usage check a grant is followed by; it fails while $H/usage-over exists.
printf '#!/bin/sh\n[ ! -e "%s/usage-over" ]\n' "$H" > "$H/libexec/usage-ok.sh"
# gh: lists the claim comment of the tick that holds claim.42, then a stranger's later copy of its
# claim line, and records what is patched.
cat > "$H/fakebin/gh" <<EOF
#!/usr/bin/env bash
case "\$*" in
  "issue view 42 --repo example-org/example-repo --json comments"*)
    pid=\$(awk '{print \$2}' "$H/state/locks/claim.42")
    b="Claimed.

<details><summary>Harness trace</summary>

harness tick 2026-01-01T00:00:00Z pid \$pid claiming, budget 10 min
</details>"
    u=https://github.com/example-org/example-repo/issues/42#issuecomment-
    jq -nc --arg b "\$b" --arg u "\${u}555" '{url: \$u, body: \$b, viewerDidAuthor: true}'
    jq -nc --arg b "\$b" --arg u "\${u}666" '{url: \$u, body: \$b, viewerDidAuthor: false}' ;;
  *"-X PATCH repos/example-org/example-repo/issues/comments/555"*)
    printf '%s\n' "\$@" > "$H/patched" ;;
  *"-X PATCH"*)
    printf '%s\n' "\$@" > "$H/patched-other" ;;
  *) exit 1 ;;
esac
EOF
# A tick: records itself in slot \$1's file as a tick of kind \$2, claims issue 42 when CLAIM is set,
# then runs the rest as its child, as the runner and an agent's tool shell would; with LINGER set it
# stays on after that, as an agent whose tool died does.
cat > "$H/tick" <<'EOF'
#!/usr/bin/env bash
slot=$1 kind=$2; shift 2
stat=$(cat /proc/$$/stat); read -ra f <<<"${stat##*) }"
printf '%s %s %s fake model-a %s\n' $$ "${f[19]}" "$(cat /proc/sys/kernel/random/boot_id)" "$kind" \
    > "$HARNESS_STATE/locks/slot$slot.tick"
[ -n "${CLAIM:-}" ] && echo "42 $$ 2026-01-01T00:00:00Z" > "$HARNESS_STATE/locks/claim.42"
"$@"; rc=$?
[ -n "${LINGER:-}" ] && sleep 30
exit "$rc"
EOF
chmod +x "$H/libexec/usage-ok.sh" "$H/fakebin/gh" "$H/tick"

"$FLEETD" --config "$H/fleetd.toml" 2>"$H/fleetd.log" & daemon=$!
for _ in $(seq 100); do [ -S "$H/fleetd/fleetd.sock" ] && break; sleep 0.1; done
export HARNESS_HOME="$H" HARNESS_INSTANCE_DIR="$H/instance" HARNESS_STATE="$H/state" HARNESS_BIN
export PATH="$H/fakebin:$PATH"
unset FLEET_CONFIG HARNESS_ENV GH_REPO TICK_BUDGET_MIN LEASE_WAIT_S

pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }
held() { "$FLEET" --config "$H/instance/fleet.toml" leases --json | jq -r '.devices[0].resources[0].held'; }

check "fleetd is up" '[ -S "$H/fleetd/fleetd.sock" ]' "$(cat "$H/fleetd.log")"

# The tick's environment names another repository; the holder's project comes from harness.env.
out=$(GH_REPO=forged-org/forged-repo CLAIM=1 "$H/tick" 1 work "$HARNESS_BIN" lease run --kind gpu --match 'vram_gb>=16' -- sh -c \
    'echo "$CUDA_VISIBLE_DEVICES $FLEET_LEASE_GEN $FLEET_LEASE_RESOURCE"; '"'$FLEET'"' --config '"'$H/instance/fleet.toml'"' leases --json --detail > '"'$H/detail.json'"'; exit 7' 2>"$H/err1")
rc=$?
check "the command runs with the grant's environment and its exit status is passed on" \
    '[ "$out" = "0 1 gpu0" ] && [ "$rc" -eq 7 ]' "rc=$rc out=$out $(cat "$H/err1")"
check "the holder is the tick's project and claimed issue, from harness.env and its records, not its environment" \
    '[ "$(jq -r ".devices[0].leases[0] | \"\(.project) \(.issue)\"" "$H/detail.json")" = "example-repo 42" ]' \
    "$(cat "$H/detail.json")"
check "the lease ends with the command, and host state keeps no record of it" \
    '[ "$(held)" = 0 ] && [ -z "$(ls -A "$H/state/leases" 2>/dev/null)" ]' "held=$(held) $(ls -R "$H/state/leases" 2>/dev/null)"

rm -f "$H/state/locks/slot1.tick"
"$HARNESS_BIN" lease run -- true 2>"$H/err2"; rc=$?
check "outside a tick no lease is taken" \
    '[ "$rc" -eq 2 ] && grep -q "no tick above this shell" "$H/err2"' "rc=$rc $(cat "$H/err2")"

# Slot 1 holds the card; slot 2's tick waits a second for it, then notes the wait and pauses.
LINGER=1 "$H/tick" 1 work "$HARNESS_BIN" lease run -- sleep 60 2>/dev/null & first=$!
for _ in $(seq 50); do [ "$(held)" = 1 ] && break; sleep 0.1; done
for _ in $(seq 50); do keeper=$(jq -r .pid "$H"/state/leases/slot1/*.json 2>/dev/null); [ -n "$keeper" ] && [ "$keeper" != null ] && break; sleep 0.1; done
CLAIM=1 "$H/tick" 2 work "$HARNESS_BIN" lease run --wait 1 -- true 2>"$H/err3"; rc=$?
check "a wait that runs out exits 75 and says to pause" \
    '[ "$rc" -eq 75 ] && grep -q "^harness lease: pause: waiting on gpu: no slot within 1s, noted on the claim comment" "$H/err3"' \
    "rc=$rc $(cat "$H/err3")"
check "the wait is noted in the claim comment's trace block" \
    'grep -q "^body=.*" "$H/patched" && grep -qx "waiting on gpu" "$H/patched" && [ "$(tail -1 "$H/patched")" = "</details>" ]' \
    "$(cat "$H/patched" 2>/dev/null)"
check "a stranger's copy of the claim line is never edited" '[ ! -e "$H/patched-other" ]' \
    "$(cat "$H/patched-other" 2>/dev/null)"

# The renewer dies without releasing, as a SIGKILL or the OOM killer would leave it: the keeper
# kills the command's group with it.
group_of() { jq -r .pid "$H"/state/leases/slot1/*.json 2>/dev/null; }
kill -KILL "$(jq -r .renewer "$H"/state/leases/slot1/*.json)"
gone=""
for _ in $(seq 30); do kill -0 -- "-$keeper" 2>/dev/null || { gone=1; break; }; sleep 0.1; done
check "a command dies with its renewer" '[ -n "$gone" ]' "group $keeper still runs"
"$HARNESS_BIN" lease release --slot 1 2>/dev/null
kill "$first" 2>/dev/null; wait "$first" 2>/dev/null

# Keeper and renewer both die, and the command lives on in its group: the device keeps the slot
# past the lease's expiry, so no second holder gets it while the command runs.
LINGER=1 "$H/tick" 1 work "$HARNESS_BIN" lease run -- sleep 60 2>/dev/null & first=$!
for _ in $(seq 50); do [ -n "$(group_of)" ] && [ "$(group_of)" != null ] && break; sleep 0.1; done
keeper=$(group_of)
# As soon as the command runs: the device was told its group before it started.
for _ in $(seq 50); do [ "$(pgrep -g "$keeper" | wc -l)" -ge 2 ] && break; sleep 0.05; done
kill -KILL "$keeper" "$(jq -r .renewer "$H"/state/leases/slot1/*.json)"
# Past the lease's 10 s TTL.
sleep 11
check "the command outlives its keeper and renewer, which the test killed" 'kill -0 -- "-$keeper" 2>/dev/null' "no group $keeper"
# Another instance's tick on this host, with a state directory of its own, so only the device
# stands between it and the slot.
mkdir -p "$H/state2/locks"
HARNESS_STATE="$H/state2" "$H/tick" 1 work "$HARNESS_BIN" lease run --wait 0 -- true 2>"$H/err4"; rc=$?
check "past the lease's expiry the slot is no one else's while the command runs" \
    '[ "$rc" -eq 75 ] && [ "$(held)" = 1 ]' "rc=$rc held=$(held) $(cat "$H/err4")"
"$HARNESS_BIN" lease release --slot 1 2>"$H/err4"
check "release --slot stops the whole group before it gives the lease back" \
    '! kill -0 -- "-$keeper" 2>/dev/null && [ "$(held)" = 0 ] && [ ! -d "$H/state/leases/slot1" ]' \
    "held=$(held) $(cat "$H/err4")"
kill "$first" 2>/dev/null; wait "$first" 2>/dev/null

# The keeper alone is killed: its renewer stops the group and says it was fenced.
"$H/tick" 1 work "$HARNESS_BIN" lease run -- sleep 60 2>"$H/err9" & first=$!
for _ in $(seq 50); do keeper=$(group_of); [ -n "$keeper" ] && [ "$keeper" != null ] && [ "$(pgrep -g "$keeper" | wc -l)" -ge 2 ] && break; sleep 0.1; done
kill -KILL "$keeper"
wait "$first"; rc=$?
check "a keeper killed under its command ends the run as fenced, 76" \
    '[ "$rc" -eq 76 ] && grep -q "^harness lease: fenced: the keeper was killed" "$H/err9" && [ "$(held)" = 0 ]' \
    "rc=$rc held=$(held) $(cat "$H/err9")"

# A holder that left no runner to clean up, as a tick fleetd started does: the next `lease run`, or
# `release --gone`, stops what it left once its renewer is gone.
# Started through a shell that exits at once, so this one never owns it: a child of this shell
# would linger as a zombie until reaped, and its process group with it, which `--gone` waits out.
orphan=$(sh -c 'setsid sleep 60 >/dev/null 2>&1 & echo $!')
for _ in $(seq 20); do [ -r "/proc/$orphan/stat" ] && break; sleep 0.05; done
ostat=$(cat "/proc/$orphan/stat"); read -ra of <<<"${ostat##*) }"
mkdir -p "$H/state/leases/tick-1-2"
printf '{"device":"dev-a","lease":"l-1-00","token":"%s","pid":%s,"start_ticks":%s,"renewer":999999,"renewer_start":1}' \
    "$(printf '0%.0s' $(seq 32))" "$orphan" "${of[19]}" > "$H/state/leases/tick-1-2/l-1-00.json"
"$HARNESS_BIN" lease release --gone 2>"$H/err8"
# A zombie counts as stopped: where nothing reaps orphans (a container without an init), it stays one.
stopped() { local st; st=$(awk '{print $3}' "/proc/$1/stat" 2>/dev/null); [ -z "$st" ] || [ "$st" = Z ]; }
check "release --gone stops a command whose renewer is gone, on a device's record too" \
    'stopped "$orphan" && [ ! -d "$H/state/leases/tick-1-2" ]' "$(cat "$H/err8")"

touch "$H/usage-over"
"$H/tick" 1 work "$HARNESS_BIN" lease run -- touch "$H/ran" 2>"$H/err5"; rc=$?
rm -f "$H/usage-over"
check "a grant the usage windows refuse is given back and the command never runs" \
    '[ "$rc" -eq 75 ] && [ ! -e "$H/ran" ] && [ "$(held)" = 0 ] && grep -q "usage-ok.sh exited 1" "$H/err5"' \
    "rc=$rc held=$(held) $(cat "$H/err5")"

"$H/tick" 1 work "$HARNESS_BIN" lease run --expect 600 -- touch "$H/ran" 2>"$H/err6"; rc=$?
check "a command expected to outlast the tick's budget is refused" \
    '[ "$rc" -eq 75 ] && [ ! -e "$H/ran" ] && [ "$(held)" = 0 ] && grep -q "expected to take 600s" "$H/err6"' \
    "rc=$rc $(cat "$H/err6")"

"$H/tick" 3 supervisor "$HARNESS_BIN" lease run -- true 2>"$H/err7"; rc=$?
check "a tick's kind is its class, and a record that is no work, lane or landing tick takes no lease" \
    '[ "$rc" -eq 2 ]' "rc=$rc $(cat "$H/err7")"

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
