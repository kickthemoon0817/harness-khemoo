#!/usr/bin/env bash
# Exercises bin/install.sh in a scratch checkout and home: the prerequisites, the layout and its
# modes, a second run, files it must keep, --check, fleetd's user service on macOS and on Linux,
# and that no token reaches anything it writes or prints. Fake gh, launchctl, systemctl, fleetd and
# uname stand in, and PATH holds only the tools named here, so a missing one can be staged.
# The checks are strings check() evals, so their variables expand there.
# shellcheck disable=SC2016,SC2034
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
T=$(mktemp -d)
trap 'chmod -R u+rwx "$T" 2>/dev/null; rm -rf "$T"' EXIT
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $out"; fail=$((fail + 1)); fi; }
mode_of() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }

R=$T/repo
mkdir -p "$R/bin" "$R/target/release"
cp "$here/bin/install.sh" "$R/bin/"
cp -R "$here/templates" "$R/"

sys=$T/sys fake=$T/fake
mkdir -p "$sys" "$fake"
for t in awk basename cat chmod cksum cp dirname env find grep head id ln ls mkdir mktemp mv readlink rm sed sort stat touch tr wc; do
    p=$(type -P "$t") && ln -s "$p" "$sys/$t"
done
real_uname=$(type -P uname)
cat > "$fake/uname" <<EOF
#!/bin/sh
if [ -n "\${FAKE_UNAME:-}" ] && [ "\${1:-}" = -s ]; then echo "\$FAKE_UNAME"; else exec "$real_uname" "\$@"; fi
EOF
# The bash on PATH answers only the version question install.sh asks of it.
printf '#!/bin/sh\necho "${FAKE_BASH_MAJOR:-5}"\n' > "$fake/bash"
for t in git jq cargo; do printf '#!/bin/sh\nexit 0\n' > "$fake/$t"; done
cat > "$fake/gh" <<'EOF'
#!/bin/sh
echo "$*" >> "$FAKE_LOG/gh"
[ "$1 $2" = "auth status" ] && exit "${FAKE_GH_AUTH:-0}"
exit 0
EOF
cat > "$fake/launchctl" <<'EOF'
#!/bin/sh
echo "$*" >> "$FAKE_LOG/launchctl"
case $1 in
    print) [ -e "$FAKE_LOG/launchd.loaded" ] && echo "	state = running" ;;
    bootout) [ -e "$FAKE_LOG/launchd.loaded" ] && rm "$FAKE_LOG/launchd.loaded" ;;
    bootstrap) touch "$FAKE_LOG/launchd.loaded" ;;
esac
EOF
cat > "$fake/systemctl" <<'EOF'
#!/bin/sh
echo "$*" >> "$FAKE_LOG/systemctl"
case "$2" in
    is-enabled | is-active) [ -e "$FAKE_LOG/systemd.loaded" ] ;;
    restart) touch "$FAKE_LOG/systemd.loaded" ;;
esac
EOF
cat > "$R/target/release/fleetd" <<'EOF'
#!/bin/sh
echo "$*" >> "$FAKE_LOG/fleetd"
exit "${FAKE_FLEETD_RC:-0}"
EOF
chmod +x "$fake"/* "$R/target/release/fleetd"

H=$T/home
L=$T/log
mkdir -p "$H/.config/gh" "$L"
# A token where gh keeps one and in the environment: neither may reach anything install.sh writes or prints.
TOKEN=ghp_sentinel_never_read_0123456789
printf 'github.com:\n    oauth_token: %s\n' "$TOKEN" > "$H/.config/gh/hosts.yml"
OUT=$T/out out=""
: > "$OUT"
# run [VAR=value...] -- ARGS: install.sh under the bash running this suite, with only the fakes
# and the linked tools on PATH; its output lands in $out and is kept for the token check.
run() {
    local vars=()
    while [ "$1" != -- ]; do vars+=("$1"); shift; done
    shift
    out=$(env -i HOME="$H" PATH="$fake:$sys" FAKE_LOG="$L" GH_TOKEN="$TOKEN" ${vars[@]+"${vars[@]}"} \
        "$BASH" "$R/bin/install.sh" "$@" 2>&1)
    rc=$?
    printf '%s\n' "$out" >> "$OUT"
}
# Every path under $1 with its mode and checksum.
manifest() {
    find "$1" | LC_ALL=C sort | while IFS= read -r p; do
        if [ -f "$p" ]; then echo "$p $(mode_of "$p") $(cksum < "$p")"; else echo "$p $(mode_of "$p")"; fi
    done
}

K=$H/.khemoo
I=$K/harness

# A hard miss stops before anything is created.
rm -f "$fake/jq"
run -- ; check "a missing jq fails the run" '[ "$rc" -ne 0 ]'
check "it names jq" 'grep -q "^missing  jq" <<<"$out"'
check "it creates nothing" '[ ! -e "$K" ]'
printf '#!/bin/sh\nexit 0\n' > "$fake/jq"; chmod +x "$fake/jq"

# A soft miss is reported, and the run goes on.
run FAKE_BASH_MAJOR=3 FAKE_GH_AUTH=1 --
check "a fresh run exits 0" '[ "$rc" -eq 0 ]'
check "it names bash 4+ and gh auth" 'grep -q "^missing  bash 4+" <<<"$out" && grep -q "^missing  gh auth" <<<"$out"'
check "it names the unbuilt binary" 'grep -q "^missing  harness binary: cargo build --release" <<<"$out"'
check "it names the unbuilt khemoo" 'grep -q "^missing  khemoo binary: cargo build --release" <<<"$out"'
check "it links nothing before the build" '[ ! -e "$H/.local/bin" ]'
for d in "$I" "$I/state" "$K/agents"; do
    check "${d#"$H"/} is mode 700" '[ "$(mode_of "$d")" = 700 ]'
done
for f in harness.env fleet.toml fleetd.toml lint_rules.json prompts/tick.md prompts/runbook.md prompts/glossary.md \
    hooks/env.sh.example hooks/hold.example; do
    check "$f is copied, mode 600 or 700" '[ -f "$I/$f" ] && case $(mode_of "$I/$f") in 600|700) true ;; *) false ;; esac'
done
check "no .example remains outside hooks" '[ -z "$(find "$I" -name "*.example" ! -path "*/hooks/*")" ]'
check "hooks/hold is not activated" '[ ! -e "$I/hooks/hold" ] && [ -x "$I/hooks/hold.example" ]'
check "harness.env names this checkout" 'grep -qxF ": \"\${HARNESS_HOME:=$R}\"" "$I/harness.env"'
check "harness.env keeps state in the instance" 'grep -qxF "HARNESS_STATE=$I/state" "$I/harness.env"'
check "harness.env points accounts at agents/" 'grep -qxF "# AGENT_ACCOUNTS_DIR=$K/agents" "$I/harness.env"'
check "harness.env sources alone" '(unset HARNESS_HOME HARNESS_BIN; set -u; . "$I/harness.env" && [ "$HARNESS_HOME" = "$R" ])'
check "it prints the export line" 'grep -qxF "       export HARNESS_INSTANCE_DIR=\"$I\"" <<<"$out"'
check "it schedules nothing and creates no label" '! grep -q "label" "$L/gh" && [ ! -e "$L/launchctl" ] && [ ! -e "$L/systemctl" ]'

# A second run changes nothing.
before=$(manifest "$K")
run --
check "a second run exits 0" '[ "$rc" -eq 0 ]'
check "a second run changes nothing" '[ "$before" = "$(manifest "$K")" ]'
check "a second run copies nothing" '! grep -qE "^(created|copied)" <<<"$out"'

# What the operator wrote stays; only what is missing comes back.
echo "TARGET_REPO=/mine" > "$I/harness.env"
echo "my mission" > "$I/prompts/tick.md"
rm "$I/fleet.toml"
run --
check "an edited harness.env is kept" '[ "$(cat "$I/harness.env")" = "TARGET_REPO=/mine" ]'
check "an edited tick.md is kept" '[ "$(cat "$I/prompts/tick.md")" = "my mission" ]'
check "a removed file comes back" '[ -f "$I/fleet.toml" ] && grep -q "^copied   $I/fleet.toml" <<<"$out"'
check "a kept file is reported" 'grep -q "^kept     $I/harness.env" <<<"$out"'

# --check changes nothing, and passes only once everything is in place.
H2=$T/other
run -- --check --home "$H2"
check "--check before an install fails" '[ "$rc" -ne 0 ] && grep -q "^missing  $H2" <<<"$out"'
check "--check creates nothing" '[ ! -e "$H2" ]'
run -- --check
check "--check without the variable fails" '[ "$rc" -ne 0 ] && grep -q "^missing  HARNESS_INSTANCE_DIR" <<<"$out"'
run HARNESS_INSTANCE_DIR="$T/elsewhere" -- --check
check "--check names another instance wrong" '[ "$rc" -ne 0 ] && grep -q "^wrong    HARNESS_INSTANCE_DIR" <<<"$out"'
touch "$R/target/release/harness" "$R/target/release/khemoo"; chmod +x "$R/target/release/harness" "$R/target/release/khemoo"
link=$H/.local/bin/khemoo
run HARNESS_INSTANCE_DIR="$I" -- --check
check "--check names khemoo unlinked, and links nothing" \
    '[ "$rc" -ne 0 ] && grep -q "^missing  $link: install.sh links it" <<<"$out" && [ ! -e "$link" ]'
run --
check "a run once khemoo is built links it into ~/.local/bin" \
    '[ "$rc" -eq 0 ] && [ "$(readlink "$link")" = "$R/target/release/khemoo" ] && grep -q "^linked   $link -> $R/target/release/khemoo" <<<"$out"'
run --
check "a second run keeps the link" 'grep -q "^ok       $link$" <<<"$out" && ! grep -q "^linked" <<<"$out"'
rm "$link"; echo mine > "$link"
run --
check "a file of the user's at the link is kept and named" \
    '[ "$rc" -eq 0 ] && grep -q "^wrong    $link: not a link" <<<"$out" && [ "$(cat "$link")" = mine ]'
rm "$link"; ln -s /elsewhere/khemoo "$link"
run --
check "a link elsewhere is kept and named" '[ "$(readlink "$link")" = /elsewhere/khemoo ] && grep -q "^wrong    $link" <<<"$out"'
rm "$link"; ln -s "$R" "$T/repo-link"; ln -s "$T/repo-link/target/release/khemoo" "$link"
run --
check "a link reaching the same binary by another path is ok" '[ "$rc" -eq 0 ] && grep -q "^ok       $link$" <<<"$out"'
rm "$link"; chmod 500 "$H/.local/bin"
run --
chmod 700 "$H/.local/bin"
check "a link that cannot be made fails the run and is named" \
    '[ "$rc" -ne 0 ] && grep -q "^missing  $link: ln failed" <<<"$out" && [ ! -e "$link" ]'
run --
run HARNESS_INSTANCE_DIR="$I" -- --check
check "--check passes once all is in place" '[ "$rc" -eq 0 ]'
check "--check prints only ok lines" '[ -z "$(grep -v "^ok " <<<"$out")" ]'
chmod 755 "$I"
run HARNESS_INSTANCE_DIR="$I" -- --check
check "--check names an open mode wrong" '[ "$rc" -ne 0 ] && grep -q "^wrong    $I: mode 755" <<<"$out"'
chmod 700 "$I"
before=$(manifest "$K")
run HARNESS_INSTANCE_DIR="$I" -- --check --fleetd
check "--check --fleetd before the service fails" '[ "$rc" -ne 0 ] && grep -q "^missing  .*harness.fleetd.plist\|^missing  .*harness-fleetd.service" <<<"$out"'
check "--check changes nothing" '[ "$before" = "$(manifest "$K")" ] && [ ! -e "$H/Library" ] && [ ! -e "$H/.config/systemd" ]'

# fleetd's service: a launchd agent on macOS.
plist=$H/Library/LaunchAgents/harness.fleetd.plist
run FAKE_UNAME=Darwin FAKE_FLEETD_RC=2 -- --fleetd
check "a failing fleetd --check stops --fleetd" '[ "$rc" -ne 0 ] && [ ! -e "$plist" ] && [ ! -e "$L/launchctl" ]'
run FAKE_UNAME=Darwin -- --fleetd
check "--fleetd on macOS exits 0" '[ "$rc" -eq 0 ]'
check "fleetd --check reads the instance's config" 'grep -qxF -- "--check --config $I/fleetd.toml" "$L/fleetd"'
check "the plist runs fleetd on the instance's config" \
    'tr -d " \n" < "$plist" | grep -qF "<array><string>$R/target/release/fleetd</string><string>--config</string><string>$I/fleetd.toml</string></array>"'
check "the plist sets HARNESS_INSTANCE_DIR" \
    'tr -d " \n" < "$plist" | grep -qF "<key>HARNESS_INSTANCE_DIR</key><string>$I</string>"'
check "the plist is the user's own" '[ "$(mode_of "$plist")" = 600 ]'
if type -P plutil >/dev/null; then check "the plist parses" 'plutil -lint "$plist" >/dev/null'; fi
check "launchctl bootstraps it in the user's domain" 'grep -qxF "bootstrap gui/$(id -u) $plist" "$L/launchctl"'
check "its log directory exists" '[ -d "$I/state/logs" ]'
run FAKE_UNAME=Darwin -- --fleetd
check "a second --fleetd loads nothing again" '[ "$(grep -c bootstrap "$L/launchctl")" = 1 ] && grep -q "^ok       fleetd service loaded" <<<"$out"'
rm "$plist"
run FAKE_UNAME=Darwin -- --fleetd
check "a rewritten plist is loaded again" '[ "$rc" -eq 0 ] && [ -f "$plist" ] && [ "$(grep -c bootout "$L/launchctl")" = 2 ] && [ "$(grep -c bootstrap "$L/launchctl")" = 2 ]'
run FAKE_UNAME=Darwin HARNESS_INSTANCE_DIR="$I" -- --check --fleetd
check "--check --fleetd passes on macOS" '[ "$rc" -eq 0 ]'
echo "<!-- mine -->" >> "$plist"
run FAKE_UNAME=Darwin -- --fleetd
check "an edited plist is kept and named" '[ "$rc" -ne 0 ] && grep -q "^wrong    $plist" <<<"$out" && tail -1 "$plist" | grep -q mine'

# A systemd user unit on Linux.
unit=$H/.config/systemd/user/harness-fleetd.service
run FAKE_UNAME=Linux -- --fleetd
check "--fleetd on Linux exits 0" '[ "$rc" -eq 0 ]'
check "the unit runs fleetd on the instance's config" \
    'grep -qxF "ExecStart=\"$R/target/release/fleetd\" --config \"$I/fleetd.toml\"" "$unit"'
check "the unit sets HARNESS_INSTANCE_DIR" 'grep -qxF "Environment=\"HARNESS_INSTANCE_DIR=$I\"" "$unit"'
check "systemctl enables it for the user only" \
    'grep -qxF -- "--user daemon-reload" "$L/systemctl" && grep -qxF -- "--user enable harness-fleetd.service" "$L/systemctl" && grep -qxF -- "--user restart harness-fleetd.service" "$L/systemctl" && ! grep -qv -- "^--user " "$L/systemctl"'
run FAKE_UNAME=Linux -- --fleetd
check "a second --fleetd restarts nothing" '[ "$(grep -c restart "$L/systemctl")" = 1 ]'
rm "$unit"
run FAKE_UNAME=Linux -- --fleetd
check "a rewritten unit is reloaded and restarted" '[ "$rc" -eq 0 ] && [ "$(grep -c daemon-reload "$L/systemctl")" = 2 ] && [ "$(grep -c restart "$L/systemctl")" = 2 ]'
run FAKE_UNAME=Linux HARNESS_INSTANCE_DIR="$I" -- --check --fleetd
check "--check --fleetd passes on Linux" '[ "$rc" -eq 0 ]'

# Boundaries.
for bad in "a b" "x;y" "{x,y}" "a\$b"; do
    run -- --home "$T/$bad"
    check "a home of $bad is refused" '[ "$rc" -eq 2 ] && [ ! -e "$T/$bad" ] && [ ! -e "$T/x" ] && [ ! -e "$T/y" ]'
done
run -- --home=~/tilde --check
check "--home=~/x is under HOME" 'grep -q "^missing  $H/tilde\$" <<<"$out"'
run -- --bogus
check "an unknown flag is refused" '[ "$rc" -eq 2 ]'

# No token anywhere: gh was asked only whether it is signed in.
check "gh was asked only auth status" '[ -z "$(grep -vxF "auth status" "$L/gh")" ]'
check "no token in the output" '! grep -qF "$TOKEN" "$OUT"'
check "no token in any file written" '[ -z "$(grep -rlF "$TOKEN" "$K" "$H/Library" "$H/.config/systemd" "$L")" ]'

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
