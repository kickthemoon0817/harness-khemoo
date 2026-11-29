#!/usr/bin/env bash
# `harness job` against a real fleetd with one card and one runner: a job is queued for the tick
# a slot file records, runs its pushed commit, and comes back with its exit code, log tail and
# artifacts; it is recorded, with the leases `harness lease run` held, in the day's records; only
# jobs this state submitted can be followed or cancelled; and QUIET_HOSTS_MAX comes from
# harness.env, never from the tick. Needs cargo, git and /proc; without them the suite is skipped,
# except cargo in CI.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
unset HARNESS_TICK FLEET_SESSION FLEET_SESSION_TICK
if [ ! -r /proc/self/stat ]; then echo "SKIP test_job.sh: no /proc, so no tick can be recorded"; exit 0; fi
if ! command -v cargo >/dev/null 2>&1; then
    if [ -n "${CI:-}" ]; then echo "FAIL cargo is not installed, and CI must run this suite"; exit 1; fi
    echo "SKIP test_job.sh: cargo is not installed, so fleet and fleetd cannot be built"
    exit 0
fi
(cd "$here" && cargo build --quiet --locked --bin fleet --bin fleetd --bin harness) || { echo "FAIL cargo build"; exit 1; }
target=$(cd "$here" && cargo metadata --format-version 1 --no-deps | jq -r .target_directory)
FLEETD="$target/debug/fleetd"; HARNESS_BIN="${HARNESS_BIN:-$target/debug/harness}"

H=$(mktemp -d)
daemon=""
cleanup() { [ -n "$daemon" ] && kill "$daemon" 2>/dev/null; pkill -f "$H/" 2>/dev/null; rm -rf "$H"; }
trap cleanup EXIT
mkdir -p "$H/instance" "$H/state/locks" "$H/src" "$H/jobs" "$H/out"
git -C "$H/src" init -q
cat > "$H/src/run.sh" <<'EOF'
[ "$1" = slow ] && sleep 60
echo "arm=$1 card=$CUDA_VISIBLE_DEVICES"
printf done > "$FLEET_JOB_ARTIFACTS/result.txt"
exit 3
EOF
git -C "$H/src" add run.sh
git -C "$H/src" -c user.name=t -c user.email=t@example.com commit -q -m one
commit=$(git -C "$H/src" rev-parse HEAD)
cat > "$H/fleetd.toml" <<EOF
device = "dev-a"
state_dir = "$H/fleetd"
kill_grace_s = 1

[resources.gpu0]
kind = "gpu"
grant_env = { CUDA_VISIBLE_DEVICES = "{slot}" }

[resources.quiet]
kind = "quiet"

[runners.arm]
kind = "gpu"
exe = "/bin/sh"
args = ["run.sh", "{arm}"]
params = ["arm"]
repo = "$H/src"
workdir_root = "$H/jobs"
git = "$(command -v git)"
EOF
cat > "$H/instance/fleet.toml" <<EOF
[devices.dev-a]
transport = "local"
socket = "$H/fleetd/fleetd.sock"
EOF
cat > "$H/instance/harness.env" <<EOF
GH_REPO=example-org/example-repo
QUIET_HOSTS_MAX=0
EOF
# A tick: records itself in slot $1's file as a tick of kind $2, claims issue 42, then runs the
# rest as its child.
cat > "$H/tick" <<'EOF'
#!/usr/bin/env bash
slot=$1 kind=$2; shift 2
stat=$(cat /proc/$$/stat); read -ra f <<<"${stat##*) }"
printf '%s %s %s fake model-a %s\n' $$ "${f[19]}" "$(cat /proc/sys/kernel/random/boot_id)" "$kind" \
    > "$HARNESS_STATE/locks/slot$slot.tick"
echo "42 $$ 2026-01-01T00:00:00Z" > "$HARNESS_STATE/locks/claim.42"
"$@"
EOF
chmod +x "$H/tick"

"$FLEETD" --config "$H/fleetd.toml" 2>"$H/fleetd.log" & daemon=$!
# A first build or a busy runner can take fleetd a while to come up.
for _ in $(seq 300); do [ -S "$H/fleetd/fleetd.sock" ] && break; sleep 0.1; done
export HARNESS_HOME="$H" HARNESS_INSTANCE_DIR="$H/instance" HARNESS_STATE="$H/state" HARNESS_BIN
unset FLEET_CONFIG HARNESS_ENV GH_REPO QUIET_HOSTS_MAX

pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }

check "fleetd is up" '[ -S "$H/fleetd/fleetd.sock" ]' "$(cat "$H/fleetd.log")"

"$HARNESS_BIN" job submit --runner arm --param arm=x --ref "$commit" --deadline 60 >/dev/null 2>"$H/err0"; rc=$?
check "outside a tick no job is queued" '[ "$rc" -eq 2 ] && grep -q "no tick above this shell" "$H/err0"' "rc=$rc $(cat "$H/err0")"

"$HARNESS_BIN" job submit --runner arm --param arm=x --ref HEAD --deadline 60 >/dev/null 2>"$H/err1"; rc=$?
check "a ref that is not a full commit id is refused before anything is asked" '[ "$rc" -eq 2 ]' "rc=$rc $(cat "$H/err1")"

sub=$("$H/tick" 1 work "$HARNESS_BIN" job submit --runner arm --param arm=identity-1 --ref "$commit" --deadline 600 2>"$H/err2")
job=$(jq -r .job <<<"$sub")
check "a job is queued on the device and recorded, private, in host state" \
    '[ "$(jq -r .device <<<"$sub")" = dev-a ] && [ "$(stat -c %a "$H/state/jobs/$job.json")" = 600 ]' "$sub $(cat "$H/err2")"
out=$("$HARNESS_BIN" job wait "$job" --artifacts "$H/out" 2>"$H/err3"); rc=$?
check "wait exits with the job's own code and returns its log tail and artifacts" \
    '[ "$rc" -eq 3 ] && [ "$(jq -r .exit_code <<<"$out")" = 3 ] && jq -r .log_tail <<<"$out" | grep -q "arm=identity-1 card=0" && [ "$(jq -r ".artifacts[0].name" <<<"$out")" = result.txt ] && [ "$(cat "$H/out/result.txt")" = done ]' \
    "rc=$rc $out $(cat "$H/err3")"
"$HARNESS_BIN" job status "$job" --artifacts "$H/out" >/dev/null 2>"$H/err4"; rc=$?
check "an artifact is never written over a file already there" '[ "$rc" -eq 1 ]' "rc=$rc $(cat "$H/err4")"
st=$("$HARNESS_BIN" job status "$job" 2>/dev/null)
check "status reports the ended job and its record" \
    '[ "$(jq -r .phase <<<"$st")" = ended ] && [ "$(jq -r .record.resource <<<"$st")" = gpu0 ]' "$st"
"$HARNESS_BIN" job status "$job" >/dev/null 2>&1
day="$H/state/records/$(date -u +%F).jsonl"
check "the job's end is recorded once, for its issue and runner" \
    '[ "$(jq -s "[.[] | select(.of == \"job\" and .issue == 42 and .runner == \"arm\")] | length" "$day")" = 1 ]' "$(cat "$day" 2>/dev/null)"

"$HARNESS_BIN" job status j-1-0000000000000000 >/dev/null 2>"$H/err5"; rc=$?
check "a job this state did not submit cannot be followed" '[ "$rc" -eq 2 ] && grep -q "not a job this harness submitted" "$H/err5"' "rc=$rc $(cat "$H/err5")"

slow=$("$H/tick" 1 work "$HARNESS_BIN" job submit --runner arm --param arm=slow --ref "$commit" --deadline 600 2>/dev/null | jq -r .job)
sleep 2
"$HARNESS_BIN" job cancel "$slow" >/dev/null 2>"$H/err6"
"$HARNESS_BIN" job wait "$slow" >/dev/null 2>&1; rc=$?
check "a cancelled job's wait exits 130" '[ "$rc" -eq 130 ]' "rc=$rc $(cat "$H/err6")"

"$H/tick" 1 work "$HARNESS_BIN" lease run --kind gpu -- true 2>/dev/null
check "a lease run is recorded with its device and resource" \
    '[ "$(jq -s "[.[] | select(.of == \"lease\" and .resource == \"gpu0\" and .device == \"dev-a\")] | length" "$day")" = 1 ]' "$(cat "$day")"

QUIET_HOSTS_MAX=5 "$H/tick" 1 work "$HARNESS_BIN" lease run --kind quiet --wait 0 -- true 2>"$H/err7"; rc=$?
check "QUIET_HOSTS_MAX comes from harness.env, not the tick, and a quiet lease past it pauses" \
    '[ "$rc" -eq 75 ] && grep -q "pause: waiting on quiet" "$H/err7"' "rc=$rc $(cat "$H/err7")"
check "a quiet lease that got no slot is recorded as a quiet wait" \
    '[ "$(jq -s "[.[] | select(.of == \"unserved\" and .kind == \"quiet\")] | length" "$day")" = 1 ]' "$(cat "$day")"

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
