#!/usr/bin/env bash
# Exercises the platform diagnosis: `harness platform` and lib/instance.sh's reading of it, its
# shell fallback, the helpers, the up-front refusal of tick.sh and worktree-gc.sh on a host that
# lacks what they need (a Linux PATH without flock, or without timeout), and tick.sh's use of each
# fleet device's own platform: `tick.sh check` and the FLEET_REQUIRE its dispatch runs with.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
: "${HARNESS_BIN:?run through tests/run.sh, which builds the harness binary}"
H=$(mktemp -d)
trap 'rm -rf "$H"' EXIT
mkdir -p "$H/bin" "$H/lib" "$H/prompts" "$H/instance/prompts" "$H/state" "$H/target" "$H/fakebin"
cp "$here/bin/tick.sh" "$here/bin/worktree-gc.sh" "$H/bin/"; cp "$here/lib/instance.sh" "$H/lib/"
echo "Core rules." > "$H/prompts/tick-core.md"
echo "Work the queue." > "$H/instance/prompts/tick.md"
git -C "$H/target" init -q
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }
# Prints HARNESS_OS, HARNESS_ARCH, HARNESS_CAPS and HARNESS_TIMEOUT as platform_load sets them.
loaded() { bash -c '. "$1/lib/instance.sh"; platform_load; echo "$HARNESS_OS|$HARNESS_ARCH|$HARNESS_CAPS|$HARNESS_TIMEOUT"' _ "$H"; }

# --- harness platform, and the shell's reading of it ---------------------------------------------
out=$("$HARNESS_BIN" platform)
check "harness platform prints family, arch and each capability, one a line" \
    '[ "$(printf "%s\n" "$out" | cut -d" " -f1 | tr "\n" " ")" = "family arch procfs flock lslocks setsid gnu_stat gnu_date timeout pgrep " ]' "$out"
json=$("$HARNESS_BIN" platform --json)
check "harness platform --json is the same record" \
    '[ "$(jq -r ".family" <<<"$json")" = "$(sed -n "s/^family //p" <<<"$out")" ] && [ "$(jq -r ".capabilities.flock" <<<"$json")" = "$(sed -n "s/^flock yes$/true/p; s/^flock no$/false/p" <<<"$out")" ]' "$json"
binary=$(loaded)
fallback=$(HARNESS_BIN=/nonexistent loaded)
check "platform_load reads what harness platform found" \
    '[ "${binary%%|*}" = "$(sed -n "s/^family //p" <<<"$out")" ] && [ -n "${binary#*|*|}" ]' "$binary"
check "without a harness binary the shell finds the same platform" '[ "$fallback" = "$binary" ]' "binary=$binary fallback=$fallback"
if [ "$(uname -s)" = Linux ]; then
    check "this Linux host has every capability the harness uses" \
        '[ "$binary" = "linux|$(uname -m)|procfs flock lslocks setsid gnu_stat gnu_date timeout pgrep|timeout" ]' "$binary"
fi

# --- the helpers ---------------------------------------------------------------------------------
touch -d @1700000000 "$H/stamp" 2>/dev/null || TZ=UTC touch -t 202311142213.20 "$H/stamp"
ln -s "$H/stamp" "$H/stamp-link"
helpers=$(bash -c '. "$1/lib/instance.sh"; platform_load
    file_mtime "$1/stamp-link"; utc_date 1700000000 +%Y%m%dT%H%M%SZ
    with_timeout 1 sleep 5; echo "timeout rc=$?"; with_timeout 5 true; echo "true rc=$?"
    sh -c "sleep 5; :" "two words" & sleep 0.3; proc_args $! | tail -n +2 | tr "\n" "|"; kill $!' _ "$H" 2>&1)
check "file_mtime follows a symlink to the file's time" '[ "$(sed -n 1p <<<"$helpers")" = "$(TZ=UTC date -r "$H/stamp" +%s)" ]' "$helpers"
check "utc_date formats a Unix time in UTC" '[ "$(sed -n 2p <<<"$helpers")" = 20231114T221320Z ]' "$helpers"
if [ -n "${binary##*|}" ]; then
    check "with_timeout ends a command at its limit and passes a quick one's status" \
        '[ "$(sed -n 3p <<<"$helpers")" = "timeout rc=124" ] && [ "$(sed -n 4p <<<"$helpers")" = "true rc=0" ]' "$helpers"
fi
if [ "$(uname -s)" = Linux ]; then
    check "proc_args keeps each argument whole" '[ "$(sed -n 5p <<<"$helpers")" = "-c|sleep 5; :|two words|" ]' "$helpers"
fi
nohelper=$(bash -c '. "$1/lib/instance.sh"; platform_loaded=1 HARNESS_TIMEOUT=; with_timeout 1 true; echo "rc=$?"' _ "$H" 2>&1)
check "with_timeout fails, as a missing command does, on a host without one" \
    'grep -qx "rc=127" <<<"$nohelper" && grep -q "no timeout or gtimeout" <<<"$nohelper"' "$nohelper"
missing=$(bash -c '. "$1/lib/instance.sh"; platform_loaded=1
    HARNESS_OS=macos HARNESS_CAPS="pgrep"; platform_missing procfs flock timeout pgrep
    HARNESS_OS=linux HARNESS_CAPS="procfs gnu_stat"; platform_missing procfs flock setsid lslocks timeout
    HARNESS_OS=windows HARNESS_CAPS=""; platform_missing procfs
    HARNESS_OS=linux HARNESS_CAPS="procfs flock"; platform_missing procfs flock' _ "$H")
check "platform_missing names what a Mac lacks, its install, and what no install gives it" \
    '[ "$(sed -n 1p <<<"$missing")" = "this macos host lacks procfs, flock, timeout; brew install util-linux coreutils, with \$(brew --prefix)/opt/util-linux/bin and \$(brew --prefix)/opt/coreutils/libexec/gnubin first on HARNESS_PATH; no install gives a macos host procfs (docs/ARCHITECTURE.md, Platforms)" ]' "$missing"
check "platform_missing names each Linux package once" \
    '[ "$(sed -n 2p <<<"$missing")" = "this linux host lacks flock, setsid, lslocks, timeout; install the distribution'"'"'s util-linux coreutils" ]' "$missing"
check "platform_missing gives a host without the tools no install" \
    '[ "$(sed -n 3p <<<"$missing")" = "this windows host lacks procfs; no install gives a windows host procfs (docs/ARCHITECTURE.md, Platforms)" ] && [ "$(wc -l <<<"$missing")" -eq 3 ]' "$missing"

mkdir -p "$H/hookdir/hooks"; printf '#!/bin/sh\necho held by the hook\n' > "$H/hookdir/hooks/hold"; chmod +x "$H/hookdir/hooks/hold"
hooked=$(bash -c '. "$1/lib/instance.sh"; HARNESS_INSTANCE_DIR=$1/hookdir HOOK_TIMEOUT_S=5 harness_hook hold' _ "$H" 2>&1)
if [ -n "${binary##*|}" ]; then
    check "a hook runs under its time limit in a script that never called platform_load" '[ "$hooked" = "held by the hook" ]' "$hooked"
fi

# --- a Linux host without one of the tools ---------------------------------------------------------
# A PATH holding every command of this one but those named.
path_without() {
    local dir="$H/path-without-$1" d f
    mkdir -p "$dir"
    for d in /usr/local/bin /usr/bin /bin; do
        for f in "$d"/*; do
            [ -x "$f" ] && [ ! -e "$dir/${f##*/}" ] && [[ " $* " != *" ${f##*/} "* ]] && ln -s "$f" "$dir/${f##*/}"
        done
    done
    printf '%s' "$H/fakebin:$dir"
}
cat > "$H/instance/harness.env" <<ENV
TARGET_REPO=$H/target
WORKTREE_ROOT=$H/worktrees
GH_REPO=example-org/example-repo
ENV
export HARNESS_HOME="$H" HOME="$H"
unset HARNESS_STATE HARNESS_TICK FLEET_SESSION SUPERVISOR TICK_MODELS FLEET_DISPATCH
if [ "$(uname -s)" = Linux ]; then
    noflock=$(path_without flock flock)
    out=$(PATH="$noflock" "$HARNESS_BIN" platform | grep -E '^(flock|setsid) ')
    check "harness platform finds no flock on a PATH without one" '[ "$out" = $'"'"'flock no\nsetsid yes'"'"' ]' "$out"
    HARNESS_PATH="$noflock" "$H/bin/tick.sh" check >"$H/check.txt" 2>&1; rc=$?
    check "tick.sh check refuses a Linux host without flock up front, in one line" \
        '[ "$rc" -eq 1 ] && [ "$(cat "$H/check.txt")" = "missing: a host that runs ticks: this linux host lacks flock; install the distribution'"'"'s util-linux" ]' \
        "rc=$rc $(cat "$H/check.txt")"
    HARNESS_PATH="$noflock" "$H/bin/tick.sh"; rc=$?
    check "the launcher logs the same refusal once and starts nothing" \
        '[ "$rc" -eq 0 ] && grep -q " no tick runs here: this linux host lacks flock; install" "$H/state/logs/allocator.log" && [ ! -e "$H/state/locks/slot1.lock" ]' \
        "rc=$rc $(cat "$H/state/logs/allocator.log" 2>/dev/null)"
    HARNESS_PATH="$noflock" "$H/bin/tick.sh"
    check "a refusal that persists is logged once" '[ "$(grep -c "no tick runs here" "$H/state/logs/allocator.log")" -eq 1 ]' "$(cat "$H/state/logs/allocator.log")"
    # A relative PATH entry names wherever a script runs, so neither diagnosis counts what it holds.
    mkdir -p "$H/rel"; printf '#!/bin/sh\nexit 0\n' > "$H/rel/flock"; chmod +x "$H/rel/flock"
    out=$(cd "$H/rel" && PATH=".:$noflock" "$HARNESS_BIN" platform | grep '^flock ')
    fallback=$(cd "$H/rel" && PATH=".:$noflock" HARNESS_BIN=/nonexistent bash -c '. "$1/lib/instance.sh"; platform_load; echo "$HARNESS_CAPS"' _ "$H")
    check "a relative PATH entry's flock is no flock, to harness platform or the shell" \
        '[ "$out" = "flock no" ] && [[ " $fallback " != *" flock "* ]] && [[ " $fallback " == *" setsid "* ]]' "out=$out fallback=$fallback"
    # On a device whose only timeout is gtimeout, with the environment fleetd gives an agent. A
    # wrapper, not a link: a multicall coreutils (uutils) picks its tool by the name it runs as.
    gtonly=$(path_without gtimeout-only timeout gtimeout)
    printf '#!/bin/sh\nexec %s "$@"\n' "$(type -P timeout)" > "$H/path-without-gtimeout-only/gtimeout"
    chmod +x "$H/path-without-gtimeout-only/gtimeout"
    mkdir -p "$H/tp/libexec" "$H/tp/state/locks"; cp "$here/libexec/tick-pid.sh" "$H/tp/libexec/"
    out=$(env -i PATH="$gtonly" HARNESS_HOME="$H/tp" HARNESS_STATE="$H/tp/state" bash -c '
        stat=$(cat /proc/$$/stat); read -ra f <<<"${stat##*) }"
        printf "%s %s %s codex m work\n" $$ "${f[19]}" "$(cat /proc/sys/kernel/random/boot_id)" > "$HARNESS_STATE/locks/slot1.tick"
        echo "$("$HARNESS_HOME/libexec/tick-pid.sh" 2>&1) $$"')
    check "tick-pid.sh reads a tick file under gtimeout where that is the only timeout" '[ "${out% *}" = "${out#* }" ]' "$out"
    mkdir -p "$H/libexec"; cp "$here/libexec/claim.sh" "$here/libexec/merge-lock.sh" "$H/libexec/"
    out=$(PATH="$noflock" HARNESS_STATE="$H/claims" "$H/libexec/claim.sh" acquire 5 2>&1); rc=$?
    check "claim.sh takes no claim when flock cannot take its guard" \
        '[ "$rc" -eq 2 ] && [ ! -e "$H/claims/locks/claim.5" ] && grep -q "^ERROR: flock could not take" <<<"$out"' "rc=$rc $out"
    out=$(PATH="$noflock" HARNESS_STATE="$H/claims" "$H/libexec/merge-lock.sh" acquire 5 2>&1); rc=$?
    check "merge-lock.sh takes no slot when flock cannot take its guard" \
        '[ "$rc" -eq 2 ] && [ ! -e "$H/claims/locks/merge.lock" ] && grep -q "^ERROR: flock could not take" <<<"$out"' "rc=$rc $out"
    out=$(HARNESS_STATE="$H/claims" "$H/libexec/claim.sh" acquire 5 2>&1)
    check "with flock, claim.sh takes the claim" '[ "$out" = ACQUIRED ] && [ -s "$H/claims/locks/claim.5" ]' "$out"
    # A hooks/env.sh that puts flock on the PATH is heard before the host is diagnosed.
    mkdir -p "$H/flockdir" "$H/instance/hooks"; ln -s "$(type -P flock)" "$H/flockdir/flock"
    printf 'export PATH="%s:$PATH"\n' "$H/flockdir" > "$H/instance/hooks/env.sh"
    rm -f "$H/state/logs/allocator.log"
    printf '#!/usr/bin/env bash\necho "*/2 * * * * $HARNESS_HOME/bin/tick.sh"\n' > "$H/fakebin/crontab"; chmod +x "$H/fakebin/crontab"
    HARNESS_PATH="$noflock" "$H/bin/tick.sh"
    check "the launcher diagnoses the PATH hooks/env.sh leaves" \
        '! grep -q "no tick runs here" "$H/state/logs/allocator.log" && grep -q "instance incomplete" "$H/state/logs/allocator.log"' \
        "$(cat "$H/state/logs/allocator.log" 2>/dev/null)"
    rm -f "$H/instance/hooks/env.sh"
    nolslocks=$(path_without lslocks lslocks pgrep)
    HARNESS_PATH="$nolslocks" "$H/bin/tick.sh" check >"$H/check.txt" 2>&1
    check "a Linux host without lslocks or pgrep still runs ticks: tick.sh needs neither" \
        '! grep -q "a host that runs ticks" "$H/check.txt" && grep -q "^harness home:" "$H/check.txt"' "$(cat "$H/check.txt")"
    notimeout=$(path_without timeout timeout gtimeout)
    out=$(HARNESS_PATH="$notimeout" "$H/bin/worktree-gc.sh" 2>&1); rc=$?
    check "worktree-gc.sh refuses a host without timeout, removing nothing" \
        '[ "$rc" -eq 1 ] && [ "$out" = "worktree-gc.sh: this linux host lacks timeout; install the distribution'"'"'s coreutils; nothing removed" ]' "rc=$rc $out"
fi

# --- dashboard.sh's detached server, with and without setsid -------------------------------------
cp "$here/bin/dashboard.sh" "$H/bin/"
# Starts the dashboard on PATH $1, then prints `<status exit> <its session is its own: yes/no>
# <stop exit> <alive after stop: yes/no>`.
dashboard_cycle() {
    local data="$H/dash-$2" pid sid own alive status stop
    PATH="$1" DASHBOARD_DATA_DIR="$data" "$H/bin/dashboard.sh" --port 0 --remote-interval 0 --claimable-interval 0 >/dev/null 2>&1 || { echo "start failed: $(tail -3 "$data/dashboard.log" 2>/dev/null)"; return; }
    PATH="$1" DASHBOARD_DATA_DIR="$data" "$H/bin/dashboard.sh" status >/dev/null; status=$?
    pid=$(cut -d' ' -f1 "$data/dashboard.pid"); sid=$(ps -o sid= -p "$pid" 2>/dev/null | tr -d ' ')
    own=no; [ "$sid" = "$pid" ] && own=yes
    PATH="$1" DASHBOARD_DATA_DIR="$data" "$H/bin/dashboard.sh" stop >/dev/null; stop=$?
    alive=no; kill -0 "$pid" 2>/dev/null && alive=yes
    echo "$status $own $stop $alive"
}
if [ "$(uname -s)" = Linux ]; then
    out=$(dashboard_cycle "$PATH" setsid)
    check "dashboard.sh starts its server in a session of its own, reports it and stops it" '[ "$out" = "0 yes 0 no" ]' "$out"
    out=$(dashboard_cycle "$(path_without setsid setsid)" nosetsid)
    check "without setsid, dashboard.sh still starts, reports and stops its server, in the caller's session" '[ "$out" = "0 no 0 no" ]' "$out"
else
    out=$(dashboard_cycle "$PATH" here)
    check "dashboard.sh starts, reports and stops its server" '[ "${out%% *}" = 0 ] && [ "${out##* }" = no ] && [ "$(cut -d" " -f3 <<<"$out")" = 0 ]' "$out"
fi

# --- each fleet device's own platform -------------------------------------------------------------
# A fleet status document: a Linux device that can run a tick, a Mac that cannot, and one whose
# fleetd reports no platform.
platform() {  # $1 = family, $2 = procfs flock timeout as true/false/command
    printf '{"family": "%s", "arch": "aarch64", "capabilities": {"procfs": %s, "flock": %s, "lslocks": false, "setsid": false, "gnu_stat": false, "gnu_date": false, "timeout": %s, "pgrep": true}}' "$@"
}
device() {  # $1 = name, $2 = the platform object, or empty for none
    local p=""; [ -n "$2" ] && p=", \"platform\": $2"
    printf '{"name": "%s", "transport": "ssh", "ok": true, "error": null, "sessions": [], "sessions_truncated": false, "status": {"device": {"name": "%s", "hostname": "%s", "os": "x", "kernel": "x", "arch": "aarch64", "cpus": 4, "fleetd_version": "0.1.0"%s}, "metrics": {}, "adapters": [{"name": "claude", "models": ["m"], "max_concurrent": 1, "running": 0}]}}' "$1" "$1" "$1" "$p"
}
write_status() { printf '{"version": 1, "generated_at": 0, "devices": [%s]}\n' "$(IFS=,; echo "$*")" > "$H/status.json"; }
cat > "$H/fakebin/fleet" <<'EOF'
#!/usr/bin/env bash
case "$1" in
    status) cat "$HARNESS_HOME/status.json" ;;
    dispatch) cat >/dev/null; printf '%s\n' "${FLEET_REQUIRE-unset}" > "$HARNESS_HOME/fleet-require" ;;
esac
EOF
printf '#!/usr/bin/env bash\necho "*/2 * * * * $HARNESS_HOME/bin/tick.sh"\n' > "$H/fakebin/crontab"
printf '#!/usr/bin/env bash\necho 1\n' > "$H/fakebin/queue"
chmod +x "$H/fakebin/"*
cat >> "$H/instance/harness.env" <<ENV
FLEET_DISPATCH=1
FLEET_BIN=$H/fakebin/fleet
QUEUE_DEPTH_CMD=$H/fakebin/queue
TICK_MODELS=claude:m
MAX_SLOTS=1
CLAIM_GRACE_S=0
USAGE_CACHE=$H/usage-cache.json
USAGE_FETCH=$H/no-fetch
ENV
export HARNESS_PATH="$H/fakebin:$PATH"
if [ "$(uname -s)" = Linux ]; then
    write_status "$(device mac "$(platform macos false false '"gtimeout"')")" \
        "$(device older "")" "$(device lin "$(platform linux true true '"timeout"')")"
    "$H/bin/tick.sh" check >"$H/check.txt" 2>&1
    check "check names each device's platform and what a tick lacks there" \
        'grep -qx "fleet device:  mac (ssh) reachable, macos aarch64, lacks procfs, flock for a tick, claude 0/1 running" "$H/check.txt" && grep -qx "fleet device:  older (ssh) reachable, claude 0/1 running" "$H/check.txt" && grep -qx "fleet device:  lin (ssh) reachable, linux aarch64, claude 0/1 running" "$H/check.txt" && ! grep -q "missing: a fleet device" "$H/check.txt"' \
        "$(cat "$H/check.txt")"
    printf '{"version": 1, "generated_at": 0, "devices": [{"name": "bad", "transport": "ssh", "ok": false, "error": {"code": "internal", "message": "x\\u001b]0;owned\\u0007\\u202ey"}, "status": null, "sessions": [], "sessions_truncated": false}]}\n' > "$H/status.json"
    "$H/bin/tick.sh" check >"$H/check.txt" 2>&1
    check "a device's error message reaches the terminal without control or bidi characters" \
        'grep -q "^fleet device:  bad (ssh) unreachable: internal: x�\]0;owned��y$" "$H/check.txt"' "$(cat -v "$H/check.txt")"
    write_status "$(device mac "$(platform macos false false '"gtimeout"')")"
    "$H/bin/tick.sh" check >"$H/check.txt" 2>&1; rc=$?
    check "check fails when the only device's platform cannot run a tick" \
        '[ "$rc" -eq 1 ] && grep -qx "missing: a fleet device that can take a claude tick" "$H/check.txt"' "rc=$rc $(cat "$H/check.txt")"
    echo "FLEET_DEVICE=lin" >> "$H/instance/harness.env"
    write_status "$(device lin "$(platform linux true true null)")"
    "$H/bin/tick.sh" check >"$H/check.txt" 2>&1; rc=$?
    check "a named device lacking timeout cannot take a tick either" \
        '[ "$rc" -eq 1 ] && grep -qx "fleet device:  lin (ssh) reachable, linux aarch64, lacks timeout for a tick, claude 0/1 running" "$H/check.txt"' "rc=$rc $(cat "$H/check.txt")"
    sed -i '/^FLEET_DEVICE=/d' "$H/instance/harness.env"
    write_status "$(device lin "$(platform linux true true '"timeout"' | sed 's/"aarch64"/"x\\u001b]0;y"/')")"
    "$H/bin/tick.sh" check >"$H/check.txt" 2>&1
    check "a device's arch reaches the terminal without its control characters" \
        'grep -q "^fleet device:  lin (ssh) reachable, linux x�\]0;y, claude 0/1 running$" "$H/check.txt" && ! grep -q $'"'"'\e'"'"' "$H/check.txt"' "$(cat -v "$H/check.txt")"
    printf '{"timestamp": %s000, "data": {"fiveHourPercent": 10, "weeklyPercent": 10}}\n' "$(date +%s)" > "$H/usage-cache.json"
    "$H/bin/tick.sh"
    for _ in $(seq 1 200); do [ -s "$H/fleet-require" ] && break; sleep 0.05; done
    check "a dispatched tick asks fleet for a device that offers what its shell needs" \
        '[ "$(cat "$H/fleet-require" 2>/dev/null)" = procfs,flock,timeout ]' "$(cat "$H/fleet-require" 2>/dev/null) $(tail -3 "$H/state/logs/allocator.log" 2>/dev/null)"
    for _ in $(seq 1 100); do pgrep -f "$H/bin/tick.sh" >/dev/null || break; sleep 0.05; done
fi

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
