#!/usr/bin/env bash
# Exercises `khemoo accounts` in a scratch home: fake claude, codex and agy on PATH record the
# arguments, the folder variable and the credential variables each ran with; claude's
# `auth status --json` and codex's `login status` answer as the real CLIs do, signed in once their
# sign-in has left `signed-in` in the folder, and the sign-in fails while $FAKE_REFUSE exists. Their
# sign-out removes it, and fails while $FAKE_REFUSE_LOGOUT exists. On macOS a fake security(1),
# which a debug build of khemoo takes from KHEMOO_TEST_SECURITY, stands for the Keychain: it holds
# an entry while $FAKE_SEEN/keychain/<service> exists. tests/run.sh builds debug.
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
    "--open-probe "*)
        # An interactive session: what it sees of its own marker, then its exit status.
        log "$@"
        { echo "pid=$$ claudecode=${CLAUDECODE:-unset} cwd=$(pwd)"; cat "$HARNESS_STATE"/sessions/*; } > "$FAKE_SEEN/open"
        exit 7 ;;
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
cat > "$T/bin/agy" <<'EOF'
#!/bin/sh
echo "args=$# keys=${GEMINI_API_KEY:-unset},${GOOGLE_API_KEY:-unset},${GOOGLE_APPLICATION_CREDENTIALS:-unset},${ANTHROPIC_API_KEY:-unset}" >> "$FAKE_SEEN/agy"
EOF
cat > "$T/security" <<'EOF'
#!/bin/sh
echo "$*" >> "$FAKE_SEEN/security"
[ "$1" = find-generic-password ] && [ "$2" = -s ] && [ -e "$FAKE_SEEN/keychain/$3" ]
EOF
chmod +x "$T/bin"/* "$T/security"

OUT=$T/out out="" rc=0
: > "$OUT"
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
        CLAUDE_CONFIG_DIR="$H/.claude" CODEX_HOME="$H/.codex" "${creds[@]}" ${vars[@]+"${vars[@]}"} \
        "$KHEMOO_BIN" accounts "$@" </dev/null 2>&1)
    rc=$?
    printf '%s\n' "$out" >> "$OUT"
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

mv "$A/claude/claude-work/signed-in" "$T/signed-in"
k -- open claude@work
check "open refuses a signed-out account, naming login" \
    '[ "$rc" -ne 0 ] && grep -qF "claude@work is signed out: sign it in first with khemoo accounts login claude@work" <<<"$out" && [ ! -e "$S/open" ]'
mv "$T/signed-in" "$A/claude/claude-work/signed-in"
k -- login claude@work
mkdir -p "$T/state"
k CLAUDECODE=1 -- open claude@work -- --open-probe a
check "open passes on the CLI's exit status" '[ "$rc" -eq 7 ]'
check "open runs the CLI on the folder with the arguments given, every credential unset" \
    '[ "$(tail -1 "$S/claude")" = "--open-probe a dir=$A/claude/claude-work keys=$(unset_keys 1 2 3 4 5 6 7 8)" ]'
check "the CLI takes khemoo's place, and its marker names it as a session" \
    'pid=$(sed -n "1s/^pid=\([0-9]*\) .*/\1/p" "$S/open") && grep -q "^$pid [0-9]* [^ ]* claude@work session$" "$S/open"'
check "Claude Code's own mark is not passed on" 'grep -q "claudecode=unset" "$S/open"'
k HARNESS_TICK="state=$T/state slot=1 agent=claude@work model=m" -- open claude@work -- --open-probe b
check "open is refused inside a tick" '[ "$rc" -ne 0 ] && grep -q "refused inside a tick" <<<"$out" && ! grep -q "open-probe b" "$S/claude"'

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
k -- add agy other
check "a second agy name is refused" '[ "$rc" -ne 0 ] && grep -q "agy holds one sign-in" <<<"$out" && [ ! -e "$A/agy/agy-other" ]'
k --
check "the list shows agy@studio in place of agy@default" 'grep -q "^agy@studio: unknown; " <<<"$out" && ! grep -q "agy@default" <<<"$out"'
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
    mkdir -p "$S/keychain"; : > "$S/keychain/$svc"; : > "$S/security"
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

check "no output holds a credential or an organization" '! grep -qE "$SENTINEL|Example Org" "$OUT"'
check "output that is no terminal shows no email, the warning of a shared one included" \
    '! grep -q "owner@example.com" "$OUT"'
check "no kept check holds an email" '! grep -rq "example.com" "$T/state"'

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
