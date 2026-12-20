#!/usr/bin/env bash
# Exercises `khemoo accounts` in a scratch home: fake claude, codex and agy on PATH record the
# arguments, the folder variable and the credential variables each ran with; claude's
# `auth status --json` and codex's `login status` answer as the real CLIs do, signed in once their
# sign-in has left `signed-in` in the folder, and the sign-in fails while $FAKE_REFUSE exists. Their
# sign-out removes it, and fails while $FAKE_REFUSE_LOGOUT exists. A fake security(1), which a debug
# build of khemoo takes from KHEMOO_TEST_SECURITY, stands for the Keychain, each item the file
# $FAKE_SEEN/keychain/<service>, and a fake secret-tool(1), from KHEMOO_TEST_SECRET_TOOL, for Linux's
# Secret Service, agy's item the file $FAKE_SEEN/keychain/agy, which a fake gdbus(1), from
# KHEMOO_TEST_GDBUS, lists; security and secret-tool record their arguments, never their stdin. tests/run.sh builds debug.
# Every credential variable holds a sentinel no sign-in may see and no output may hold. The Trash is
# the scratch home's: ~/.Trash on macOS, $XDG_DATA_HOME/Trash elsewhere.
# The checks are strings check() evals, so their variables expand there.
# shellcheck disable=SC2016
set -u
: "${HARNESS_BIN:?tests/run.sh sets it}" "${KHEMOO_BIN:?tests/run.sh sets it}"
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $out"; fail=$((fail + 1)); fi; }
mode_of() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }

H=$T/home S=$T/seen
A=$H/.khemoo/agents
mkdir -p "$T/bin" "$S" "$H" "$T/harness-home"
SENTINEL=sentinel-never-seen-0123456789
# The variables a sign-in runs without, one of each agent's and the harness's own.
CREDS=(ANTHROPIC_API_KEY CLAUDE_CODE_OAUTH_TOKEN OPENAI_API_KEY CODEX_API_KEY GEMINI_API_KEY GOOGLE_API_KEY
    GOOGLE_APPLICATION_CREDENTIALS USAGE_CREDENTIALS_FILE)
cat > "$T/bin/claude" <<'EOF'
#!/bin/sh
log() { echo "$* dir=$CLAUDE_CONFIG_DIR keys=${ANTHROPIC_API_KEY:-unset},${CLAUDE_CODE_OAUTH_TOKEN:-unset},${OPENAI_API_KEY:-unset},${CODEX_API_KEY:-unset},${GEMINI_API_KEY:-unset},${GOOGLE_API_KEY:-unset},${GOOGLE_APPLICATION_CREDENTIALS:-unset},${USAGE_CREDENTIALS_FILE:-unset}" >> "$FAKE_SEEN/claude"; }
case "$*" in
    "auth status --json")
        if [ -e "$CLAUDE_CONFIG_DIR/signed-in" ]; then
            echo '{"loggedIn": true, "authMethod": "claude.ai", "loginExpiresAt": "2099-01-01T00:00:00.000Z", "email": "owner@example.com", "orgName": "Example Org", "subscriptionType": "max", "planTier": "max_20x"}'
        else
            echo '{"loggedIn": false, "authMethod": "none"}'
        fi ;;
    "auth logout")
        log "$@"
        [ -e "$FAKE_REFUSE_LOGOUT" ] && exit 1
        rm -f "$CLAUDE_CONFIG_DIR/signed-in" ;;
    *)
        log "$@"
        [ -e "$FAKE_REFUSE" ] && exit 1
        touch "$CLAUDE_CONFIG_DIR/signed-in" ;;
esac
EOF
cat > "$T/bin/codex" <<'EOF'
#!/bin/sh
case "$*" in
    "login status")
        if [ -e "$CODEX_HOME/signed-in" ]; then echo "Logged in using ChatGPT" >&2; else echo "Not logged in" >&2; fi ;;
    logout)
        echo "$* dir=$CODEX_HOME keys=${ANTHROPIC_API_KEY:-unset},${OPENAI_API_KEY:-unset},${CODEX_API_KEY:-unset},${USAGE_CREDENTIALS_FILE:-unset}" >> "$FAKE_SEEN/codex"
        rm -f "$CODEX_HOME/signed-in" ;;
    *)
        echo "$* dir=$CODEX_HOME keys=${ANTHROPIC_API_KEY:-unset},${OPENAI_API_KEY:-unset},${CODEX_API_KEY:-unset},${USAGE_CREDENTIALS_FILE:-unset}" >> "$FAKE_SEEN/codex"
        [ -e "$FAKE_REFUSE" ] && exit 1
        touch "$CODEX_HOME/signed-in" ;;
esac
EOF
# agy signs in by leaving $FAKE_AGY_SIGNS_IN where it keeps its sign-in, where it is set: the
# Keychain on macOS, and elsewhere its file, since khemoo runs here with no session bus.
cat > "$T/bin/agy" <<'EOF'
#!/bin/sh
echo "args=$# keys=${GEMINI_API_KEY:-unset},${GOOGLE_API_KEY:-unset},${GOOGLE_APPLICATION_CREDENTIALS:-unset},${ANTHROPIC_API_KEY:-unset}" >> "$FAKE_SEEN/agy"
if [ -n "${FAKE_AGY_SIGNS_IN:-}" ]; then
    item=$HOME/.gemini/antigravity-cli/antigravity-oauth-token
    [ "$(uname -s)" = Darwin ] && item=$FAKE_SEEN/keychain/gemini
    mkdir -p "$(dirname "$item")"
    printf %s "$FAKE_AGY_SIGNS_IN" > "$item"
fi
EOF
# A keyring tool runs with none of khemoo's environment: where each keeps its items is written in.
mkdir -p "$S/keychain"
cat > "$T/security" <<'EOF'
#!/usr/bin/env bash
k=$(dirname "$0")/seen/keychain
echo "$*" >> "$(dirname "$0")/seen/security"
if [ "$1" = -i ]; then read -r line; eval "set -- $line"; fi
cmd=$1; shift; w=""
while [ $# -gt 0 ]; do
    case $1 in -s) service=$2; shift ;; -a) shift ;; -w) w=1; [ "$cmd" = add-generic-password ] && { data=$2; shift; } ;; esac
    shift
done
case $cmd in
    find-generic-password) [ -e "$k/$service" ] || exit 44; [ -z "$w" ] || { cat "$k/$service"; echo; } ;;
    add-generic-password) printf %s "$data" > "$k/$service" ;;
    delete-generic-password) [ -e "$k/$service" ] || exit 44; rm "$k/$service" ;;
esac
EOF
cat > "$T/secret-tool" <<'EOF'
#!/usr/bin/env bash
item=$(dirname "$0")/seen/keychain/agy
echo "$*" >> "$(dirname "$0")/seen/security"
case $1 in
    lookup) [ -e "$item" ] || exit 1; cat "$item" ;;
    store) cat > "$item" ;;
    clear) rm -f "$item" ;;
esac
EOF
cat > "$T/gdbus" <<'EOF'
#!/usr/bin/env bash
if [ -e "$(dirname "$0")/seen/keychain/agy" ]; then echo "([objectpath '/x/1'], @ao [])"; else echo "(@ao [], @ao [])"; fi
EOF
chmod +x "$T/bin"/* "$T/security" "$T/secret-tool" "$T/gdbus"

OUT=$T/out out="" rc=0
: > "$OUT"
# The processes khemoo sees running, `pid name` a line, which a debug build takes from
# KHEMOO_TEST_PROCESSES: none, so no check depends on what runs on this host.
: > "$T/processes"
# k [VAR=value...] -- ARGS...: khemoo with only the scratch home, the fakes and the system on PATH, the default
# account's folder variables and every credential variable set, and stdin from /dev/null; its
# output lands in $out and is kept for the sentinel check.
k() {
    local creds=() vars=()
    while [ "$1" != -- ]; do vars+=("$1"); shift; done
    shift
    for c in "${CREDS[@]}"; do creds+=("$c=$SENTINEL"); done
    out=$(env -i HOME="$H" PATH="$T/bin:/usr/bin:/bin" XDG_DATA_HOME="$T/xdg" HARNESS_HOME="$T/harness-home" \
        HARNESS_STATE="$T/state" FAKE_SEEN="$S" FAKE_REFUSE="$T/refuse" FAKE_REFUSE_LOGOUT="$T/refuse-logout" KHEMOO_TEST_SECURITY="$T/security" \
        KHEMOO_TEST_SECRET_TOOL="$T/secret-tool" KHEMOO_TEST_GDBUS="$T/gdbus" KHEMOO_TEST_PROCESSES="$T/processes" \
        CLAUDE_CONFIG_DIR="$H/.claude" CODEX_HOME="$H/.codex" "${creds[@]}" ${vars[@]+"${vars[@]}"} \
        "$KHEMOO_BIN" accounts "$@" <"${KHEMOO_STDIN:-/dev/null}" 2>&1)
    rc=$?
    printf '%s\n' "$out" >> "$OUT"
}
# ki KEY [VAR=value...] -- ARGS...: k at a terminal, which a debug build takes KHEMOO_TEST_TERMINAL
# for, with KEY typed to confirm.
ki() {
    local key=$1; shift
    printf '%s\n' "$key" > "$T/typed"
    KHEMOO_STDIN="$T/typed" k KHEMOO_TEST_TERMINAL=1 "$@"
}
unset_keys() { printf 'unset%.0s,' "$@" | sed 's/,$//'; }

k --
check "a list with no folder exits 0" '[ "$rc" -eq 0 ]'
check "it names the default root" 'grep -qF "no claude or codex account under $A" <<<"$out"'
check "it lists agy@default, unknown" 'grep -q "^agy@default: unknown; sign-in unknown (agy keeps it in the OS keychain); cap " <<<"$out"'
check "a list makes no folder" '[ ! -e "$H/.khemoo" ]'
check "it names what settings it read" 'grep -qxF "khemoo: no harness.env read" <<<"$out"'

k AGENT_ACCOUNTS_DIR= -- add claude work
check "an empty AGENT_ACCOUNTS_DIR turns accounts off" \
    '[ "$rc" -ne 0 ] && grep -qxF "accounts off: AGENT_ACCOUNTS_DIR is set empty" <<<"$out" && [ ! -e "$H/.khemoo" ]'
k AGENT_ACCOUNTS_DIR= --
check "and the list says so" '[ "$rc" -eq 0 ] && grep -qxF "accounts off: AGENT_ACCOUNTS_DIR is set empty" <<<"$out"'
k AGENT_ACCOUNTS_DIR= -- --json
out=$(grep -v "^khemoo: " <<<"$out")
check "and --json says so in JSON" '[ "$rc" -eq 0 ] && [ "$(jq -c . <<<"$out")" = "{\"accounts_off\":true,\"accounts\":[]}" ]'

k -- add claude work
check "add claude exits 0" '[ "$rc" -eq 0 ]'
check "the root, claude/ and the folder are mode 700" \
    '[ "$(mode_of "$A")" = 700 ] && [ "$(mode_of "$A/claude")" = 700 ] && [ "$(mode_of "$A/claude/claude-work")" = 700 ]'
check "it notes the providers' terms" 'grep -q "allow several" <<<"$out" && grep -q "not to get around one workload.s rate" <<<"$out"'
check "claude auth login ran on the folder, every credential unset" \
    '[ "$(cat "$S/claude")" = "auth login dir=$A/claude/claude-work keys=$(unset_keys 1 2 3 4 5 6 7 8)" ]'
check "it prints the sign-in found after" 'grep -qxF "claude@work: signed in (claude.ai), ends 2099-01-01T00:00:00.000Z" <<<"$out"'
check "the default account's folders were left alone" '[ ! -e "$H/.claude" ] && [ ! -e "$H/.codex" ]'

k -- add codex work
check "add codex exits 0" '[ "$rc" -eq 0 ]'
check "codex login ran on the folder, every credential unset" \
    '[ "$(cat "$S/codex")" = "login dir=$A/codex/codex-work keys=$(unset_keys 1 2 3 4)" ]'
check "it prints codex's sign-in" 'grep -qxF "codex@work: signed in (chatgpt)" <<<"$out"'

k -- add claude work
check "an existing account is refused" '[ "$rc" -ne 0 ] && grep -q "claude@work already exists" <<<"$out"'
check "and signs nothing in" '[ "$(wc -l < "$S/claude")" -eq 1 ]'
k -- add agy default
check "add agy default is refused with the reason" '[ "$rc" -ne 0 ] && grep -q "OS keychain" <<<"$out" && [ ! -e "$A/agy" ]'
k -- add claude a_b
check "a bad name is refused" '[ "$rc" -ne 0 ] && grep -q "is not 1 to 32" <<<"$out" && [ ! -e "$A/claude/claude-a_b" ]'
k -- add aider work
check "a bad agent is refused" '[ "$rc" -ne 0 ] && [ ! -e "$A/aider" ]'

touch "$T/refuse"
k -- add claude home
check "a failed sign-in exits non-zero" '[ "$rc" -ne 0 ]'
check "it leaves the folder and names login" \
    '[ -d "$A/claude/claude-home" ] && grep -qF "retry with khemoo accounts login claude@home" <<<"$out"'
rm "$T/refuse"
k -- login claude@home
check "login signs the folder in" '[ "$rc" -eq 0 ] && grep -qxF "claude@home: signed in (claude.ai), ends 2099-01-01T00:00:00.000Z" <<<"$out"'
check "login ran claude auth login on it, every credential unset" \
    '[ "$(tail -1 "$S/claude")" = "auth login dir=$A/claude/claude-home keys=$(unset_keys 1 2 3 4 5 6 7 8)" ]'
k -- login claude@absent
check "login on a missing folder is refused" '[ "$rc" -ne 0 ] && grep -q "claude-absent" <<<"$out"'
k -- login agy@default
check "login agy@default starts agy, saying so" '[ "$rc" -eq 0 ] && grep -q "agy signs in inside its own session" <<<"$out"'
check "it says its exit status is agy's, not a sign-in check" 'grep -q "khemoo exits 0 only if agy did, which says nothing of agy.s" <<<"$out"'
check "agy ran with no argument, every credential unset" '[ "$(cat "$S/agy")" = "args=0 keys=$(unset_keys 1 2 3 4)" ]'

k --
check "the list exits 0" '[ "$rc" -eq 0 ]'
check "it lists each account with its state and sign-in" \
    '[ "$(grep -v "^khemoo: " <<<"$out" | cut -d";" -f1,2 | sed "s/ (in [0-9]* days)//; s/last confirmed [0-9TZ:-]*/last confirmed TIME/")" = "claude@home: ready; signed in (claude.ai), ends 2099-01-01, plan max_20x
claude@work: ready; signed in (claude.ai), ends 2099-01-01, plan max_20x
codex@work: ready; signed in (chatgpt), end not reported, last confirmed TIME
agy@default: unknown; sign-in unknown (agy keeps it in the OS keychain)
warning: claude@home and claude@work are signed in to the same email, so their ticks share one account'\''s usage limits" ]'
k -- --json
out=$(grep -v "^khemoo: " <<<"$out")
check "--json lists agent@account and state" \
    '[ "$(jq -r ".accounts[] | \"\(.agent)@\(.account) \(.sign_in.state)\"" <<<"$out")" = "claude@home signed_in
claude@work signed_in
codex@work signed_in
agy@default unknown" ]'
check "--json carries each reading and cap" '[ "$(jq "[.accounts[] | has(\"reading\") and has(\"cap\")] | all" <<<"$out")" = true ]'
check "--json carries each state, days left and plan" \
    '[ "$(jq -c "[.accounts[] | [.state, (.days_left > 365), .plan]]" <<<"$out")" = "[[\"ready\",true,\"max_20x\"],[\"ready\",true,\"max_20x\"],[\"ready\",false,null],[\"unknown\",false,null]]" ]'

k -- remove claude@work
check "remove without --yes or a terminal is refused" '[ "$rc" -ne 0 ] && grep -q "needs --yes" <<<"$out" && [ -d "$A/claude/claude-work" ]'
k HARNESS_STATE= -- remove claude@work --yes
check "remove is refused while the state folder is a guess" \
    '[ "$rc" -ne 0 ] && grep -q "export HARNESS_STATE, or HARNESS_PROJECTS_DIR on a projects host, first" <<<"$out" && [ -d "$A/claude/claude-work" ]'
k -- remove agy@default --yes
check "remove agy@default is refused" '[ "$rc" -ne 0 ] && grep -q "OS keychain" <<<"$out"'
k -- add agy studio
check "add agy names agy's one account with an empty owner-only folder, signing nothing in" \
    '[ "$rc" -eq 0 ] && [ "$(mode_of "$A/agy/agy-studio")" = 700 ] && [ -z "$(ls -A "$A/agy/agy-studio")" ] && [ "$(wc -l < "$S/agy")" -eq 1 ]'
k --
check "the list shows agy@studio, agy's own, in place of agy@default" 'grep -q "^agy@studio (default): unknown; " <<<"$out" && ! grep -q "agy@default" <<<"$out"'
k -- --json
check "and so does --json" '[ "$(grep -v "^khemoo: " <<<"$out" | jq -r ".accounts[-1] | \"\(.agent)@\(.account)\"")" = agy@studio ]'
k -- remove agy@studio --yes
check "remove agy@studio moves only the folder and says agy was not signed out" \
    '[ "$rc" -eq 0 ] && [ ! -e "$A/agy/agy-studio" ] && grep -q "agy was not signed out" <<<"$out"'
k --
check "unnamed again, it is agy@default" 'grep -q "^agy@default: unknown; " <<<"$out"'

# A live tick on claude@work: this process's sleep, recorded as the runner records one.
mkdir -p "$T/state/locks"
sleep 300 & tick=$!
printf '%s %s claude@work claude-opus-5-5 work\n' "$tick" "$("$HARNESS_BIN" identity "$tick")" > "$T/state/locks/slot1.tick"
k -- remove claude@work --yes
check "remove refuses an account a live tick runs on" '[ "$rc" -ne 0 ] && grep -qF "claude@work runs 1 live tick(s), pid $tick" <<<"$out" && [ -d "$A/claude/claude-work" ]'
check "it names the state directory it looked in" 'grep -qxF "live ticks looked for in $T/state" <<<"$out"'
mv "$T/state/locks/slot1.tick" "$T/slot1.tick"
# The same tick in a project of a projects folder: seen only with HARNESS_PROJECTS_DIR exported.
P=$T/projects
mkdir -p "$P/web/state/locks"
: > "$P/web/harness.env"
mv "$T/slot1.tick" "$P/web/state/locks/slot1.tick"
k HARNESS_PROJECTS_DIR="$P" -- remove claude@work --yes
check "remove sees a project's tick with HARNESS_PROJECTS_DIR" \
    '[ "$rc" -ne 0 ] && grep -qF "pid $tick" <<<"$out" && grep -qxF "live ticks looked for in $T/state, $P/web/state" <<<"$out"'
kill "$tick"; wait "$tick" 2>/dev/null

if [ "$(uname -s)" = Darwin ]; then trashed=$H/.Trash; else trashed=$T/xdg/Trash/files; fi
# A login file the fake's sign-out leaves, as a real one might: never read, only noticed.
echo '{}' > "$A/claude/claude-work/.credentials.json"
k -- remove claude@work --yes
check "remove --yes exits 0" '[ "$rc" -eq 0 ] && [ ! -e "$A/claude/claude-work" ]'
check "it says a login file the sign-out left goes to the Trash" \
    'grep -qF "$A/claude/claude-work/.credentials.json is still there after the sign-out" <<<"$out" && [ -e "$trashed/claude-work/.credentials.json" ]'
check "it signed the account out first, every credential unset" \
    '[ "$(tail -1 "$S/claude")" = "auth logout dir=$A/claude/claude-work keys=$(unset_keys 1 2 3 4 5 6 7 8)" ]'
check "the folder is in the Trash, signed out" '[ -d "$trashed/claude-work" ] && [ ! -e "$trashed/claude-work/signed-in" ]'
if [ "$(uname -s)" != Darwin ]; then
    check "its .trashinfo names where it was" 'grep -qxF "Path=$A/claude/claude-work" "$T/xdg/Trash/info/claude-work.trashinfo"'
fi
k -- add claude work
touch "$T/refuse-logout"
k -- remove claude@work --yes
check "a failed sign-out stops remove" \
    '[ "$rc" -ne 0 ] && grep -q "signing out claude@work failed" <<<"$out" && [ -e "$A/claude/claude-work/signed-in" ]'
k -- remove claude@work --yes --keep-signed-in
rm "$T/refuse-logout"
check "--keep-signed-in moves it without signing out" \
    '[ "$rc" -eq 0 ] && [ "$(grep -c "auth logout" "$S/claude")" -eq 2 ] && [ -e "$trashed/claude-work 2/signed-in" ]'
check "a second removal of one name takes a free one" '[ -d "$trashed/claude-work" ] && [ -d "$trashed/claude-work 2" ]'
k -- remove codex@work --yes
check "codex logout signs a codex account out first" \
    '[ "$rc" -eq 0 ] && [ "$(tail -1 "$S/codex")" = "logout dir=$A/codex/codex-work keys=$(unset_keys 1 2 3 4)" ]'
check "a removal that leaves no login file says nothing of one" '! grep -q "still there" <<<"$out"'

if [ "$(uname -s)" = Darwin ]; then
    svc="Claude Code-credentials-$(printf %s "$A/claude/claude-work" | shasum -a 256 | cut -c1-8)"
    : > "$S/keychain/$svc"; : > "$S/security"
    k -- add claude work
    check "add warns of a Keychain entry an earlier account at the path left" \
        'grep -qF "delete it first with: security delete-generic-password -s '"'"'$svc'"'"'" <<<"$out"'
    k -- remove claude@work --yes
    check "remove names the command that deletes the entry left" \
        'grep -qxF "the Keychain still holds claude@work'"'"'s sign-in; delete it with: security delete-generic-password -s '"'"'$svc'"'"'" <<<"$out"'
    check "add and remove never ask security for a secret" '! grep -q -- "-w" "$S/security" && grep -q "^find-generic-password -s " "$S/security"'
fi
k --
check "the list no longer holds it" '! grep -q "^claude@work" <<<"$out"'

# use: a sign-in moves between its account's store and the default store, and is never copied.
SECRET=sentinel-signin-0123456789
# Compact, keys in order, as khemoo writes a sign-in back.
signin() { printf '{"claudeAiOauth":{"accessToken":"a","refreshToken":"%s-%s"}}' "$SECRET" "$1"; }
mkdir -p "$A/claude/claude-alpha" "$H/.claude"; chmod 700 "$A/claude/claude-alpha"
if [ "$(uname -s)" = Darwin ]; then
    default_store="$S/keychain/Claude Code-credentials"
    alpha_store="$S/keychain/Claude Code-credentials-$(printf %s "$A/claude/claude-alpha" | shasum -a 256 | cut -c1-8)"
else
    default_store=$H/.claude/.credentials.json
    alpha_store=$A/claude/claude-alpha/.credentials.json
fi
signin default > "$default_store"; signin alpha > "$alpha_store"
: > "$S/security"
k CLAUDE_CONFIG_DIR= -- use claude@alpha
check "use is refused without a terminal" '[ "$rc" -ne 0 ] && grep -q "refused without one on stdin and stdout" <<<"$out"'
ki claude@alpha CLAUDECODE=1 CLAUDE_CONFIG_DIR= -- use claude@alpha
check "and under an agent" '[ "$rc" -ne 0 ] && grep -q "CLAUDECODE is set" <<<"$out"'
ki claude@other CLAUDE_CONFIG_DIR= -- use claude@alpha
check "a key not typed in full moves nothing" \
    '[ "$rc" -ne 0 ] && grep -q "claude@alpha was not typed; nothing was moved" <<<"$out" && [ "$(cat "$default_store")" = "$(signin default)" ]'
ki claude@alpha CLAUDE_CONFIG_DIR= -- use claude@alpha
check "use refuses a default sign-in no account is named for, naming --adopt" \
    '[ "$rc" -ne 0 ] && grep -qF "khemoo accounts use --adopt <name> claude@alpha" <<<"$out" && [ "$(cat "$default_store")" = "$(signin default)" ]'
ki claude@alpha CLAUDE_CONFIG_DIR= -- use --adopt beta claude@alpha
check "use --adopt names the default sign-in and swaps" \
    '[ "$rc" -eq 0 ] && grep -qF "claude@alpha is now claude'"'"'s default sign-in; claude@beta is back in its own folder" <<<"$out"'
check "the default store holds alpha's sign-in, alpha's own store none" \
    '[ "$(cat "$default_store")" = "$(signin alpha)" ] && [ ! -e "$alpha_store" ]'
check "beta's folder, owner-only, holds the default's, owner-only" \
    '[ "$(mode_of "$A/claude/claude-beta")" = 700 ] && [ "$(cat "$A/claude/claude-beta/.credentials.json")" = "$(signin default)" ] && [ "$(mode_of "$A/claude/claude-beta/.credentials.json")" = 600 ]'
check "the marker names alpha, owner-only" '[ "$(cat "$A/claude/.default")" = alpha ] && [ "$(mode_of "$A/claude/.default")" = 600 ]'
check "no lock or journal is left behind" \
    '[ ! -e "$H/.claude/.oauth_refresh.lock" ] && [ ! -e "$H/.claude.lock" ] && [ ! -e "$H/.claude/.storage-write.lock" ] && [ ! -e "$A/claude/.use-journal" ]'
ki claude@alpha CLAUDE_CONFIG_DIR= -- use claude@alpha
check "use on the default again changes nothing" '[ "$rc" -eq 0 ] && grep -qF "claude@alpha is claude'"'"'s default sign-in" <<<"$out"'
env_out=$(env -i HOME="$H" PATH=/usr/bin:/bin AGENT_ACCOUNTS_DIR="$A" "$HARNESS_BIN" accounts env claude@alpha claude@beta 2>&1)
check "alpha's ticks keep its folder and pin the default store; beta's run on its folder" \
    '[ "$(grep -v "^--unset=" <<<"$env_out")" = "CLAUDE_CONFIG_DIR=$A/claude/claude-alpha
CLAUDE_SECURESTORAGE_CONFIG_DIR=
CLAUDE_CONFIG_DIR=$A/claude/claude-beta" ]'
k CLAUDE_CONFIG_DIR= --
check "the list marks the default" 'grep -q "^claude@alpha (default): " <<<"$out" && grep -q "^claude@beta: " <<<"$out"'
k CLAUDE_CONFIG_DIR= -- --json
check "--json marks the default" \
    '[ "$(grep -v "^khemoo: " <<<"$out" | jq -c "[.accounts[] | select(.agent == \"claude\") | [.account, .default]] | sort")" = "[[\"alpha\",true],[\"beta\",false],[\"home\",false]]" ]'
k CLAUDE_CONFIG_DIR= -- remove claude@alpha --yes
check "remove refuses the default sign-in's account" '[ "$rc" -ne 0 ] && grep -q "default sign-in" <<<"$out" && [ -d "$A/claude/claude-alpha" ]'
ki claude@beta CLAUDE_CONFIG_DIR=/elsewhere -- use claude@beta
check "use refuses while CLAUDE_CONFIG_DIR moves the owner's default" '[ "$rc" -ne 0 ] && grep -q "CLAUDE_CONFIG_DIR is set" <<<"$out"'
ki claude@beta CLAUDE_CONFIG_DIR= -- use claude@beta
check "use swaps back" \
    '[ "$rc" -eq 0 ] && [ "$(cat "$default_store")" = "$(signin default)" ] && [ ! -e "$A/claude/claude-beta/.credentials.json" ] && [ "$(cat "$A/claude/.default")" = beta ]'
check "alpha's sign-in went back to its folder's file" '[ "$(cat "$A/claude/claude-alpha/.credentials.json")" = "$(signin alpha)" ]'
check "no sign-in reached a keyring tool's command line" '! grep -q "$SECRET" "$S/security"'
bare() { env_out=$(env -i HOME="$H" PATH=/usr/bin:/bin AGENT_ACCOUNTS_DIR="$A" "$HARNESS_BIN" accounts env codex 2>&1); rc=$?; }
echo '{}' > "$A/codex/.use-journal"
bare
check "a bare codex tick is refused while a swap of codex's sign-ins waits to be completed" \
    '[ "$rc" -eq 1 ] && grep -q "interrupted khemoo accounts use" <<<"$env_out"'
rm "$A/codex/.use-journal"
bare
check "and otherwise starts, with no variable of its own" '[ "$rc" -eq 0 ] && [ -z "$env_out" ]'

# agy: a second name signs agy in to a new account, saving the first in its folder.
if [ "$(uname -s)" = Darwin ]; then agy_item=$S/keychain/gemini; else agy_item=$H/.gemini/antigravity-cli/antigravity-oauth-token; fi
mkdir -p "$(dirname "$agy_item")"
k -- add agy one
printf %s "go-keyring-base64:$SECRET-agy-one" > "$agy_item"
ki agy@two FAKE_AGY_SIGNS_IN="go-keyring-base64:$SECRET-agy-two" -- add agy two
check "add agy for a second name signs agy in to it" \
    '[ "$rc" -eq 0 ] && [ "$(cat "$agy_item")" = "go-keyring-base64:$SECRET-agy-two" ] && [ "$(cat "$A/agy/.default")" = two ]'
check "the first one's sign-in waits in its folder, owner-only" \
    '[ "$(cat "$A/agy/agy-one/oauth-token")" = "go-keyring-base64:$SECRET-agy-one" ] && [ "$(mode_of "$A/agy/agy-one/oauth-token")" = 600 ]'
k -- login agy@one
check "login refuses an agy account whose sign-in waits in its folder" '[ "$rc" -ne 0 ] && grep -q "use agy@one first" <<<"$out"'
echo "4242 antigravity" > "$T/processes"
ki agy@one -- use agy@one
check "use refuses while Antigravity runs" '[ "$rc" -ne 0 ] && grep -q "antigravity (pid 4242) runs" <<<"$out" && [ "$(cat "$A/agy/.default")" = two ]'
: > "$T/processes"
ki agy@one -- use agy@one
check "use agy@one makes it agy's again" \
    '[ "$rc" -eq 0 ] && [ "$(cat "$agy_item")" = "go-keyring-base64:$SECRET-agy-one" ] && [ "$(cat "$A/agy/agy-two/oauth-token")" = "go-keyring-base64:$SECRET-agy-two" ]'
k --
check "the list shows both agy accounts, one the default" \
    'grep -q "^agy@one (default): " <<<"$out" && grep -q "^agy@two: unknown; sign-in unknown (kept in its folder" <<<"$out"'
ki agy@three -- add agy three
check "an agy sign-in that makes none puts the saved one back" \
    '[ "$rc" -eq 0 ] && [ "$(cat "$agy_item")" = "go-keyring-base64:$SECRET-agy-one" ] && [ "$(cat "$A/agy/.default")" = one ] && [ ! -e "$A/agy/agy-one/oauth-token" ]'
check "no agy sign-in reached a keyring tool's command line" '! grep -q "$SECRET" "$S/security"'

check "no output holds a credential or an organization" '! grep -qE "$SENTINEL|Example Org" "$OUT"'
check "no output holds a sign-in that moved" '! grep -q "$SECRET" "$OUT"'
check "output that is no terminal shows no email, the warning of a shared one included" \
    '! grep -q "owner@example.com" "$OUT"'
check "no kept check holds an email" '! grep -rq "example.com" "$T/state"'

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
