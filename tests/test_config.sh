#!/usr/bin/env bash
# Exercises the one config loader: `harness config` reading harness.env with an empty environment,
# the environment winning, the supervisor's rails read from harness.env only, credentials never
# printed, the defaults it reports being tick.sh's own, and templates/instance/harness.env.example
# sourcing under `set -u` with nothing exported.
set -u
here=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
: "${HARNESS_BIN:?run through tests/run.sh, which builds the harness binary}"
H=$(mktemp -d)
trap 'rm -rf "$H"' EXIT
mkdir -p "$H/instance" "$H/empty"
pass=0; fail=0
check() { if eval "$2"; then echo "PASS $1"; pass=$((pass + 1)); else echo "FAIL $1 :: $3"; fail=$((fail + 1)); fi; }
cat > "$H/instance/harness.env" <<'ENV'
MAX_SLOTS=3
USAGE_CEILING_PCT=85
export GH_TOKEN='ghp_notreallyasecret0123456789'
HARNESS_STATE=$HARNESS_HOME/st
SUPERVISOR_STOP_GRACE_S=600
AGENT_BIN_codex=$HOME/bin/codex
ENV
# The value of key $2 and its source in `harness config --json` output $1.
entry() { jq -r --arg k "$2" '.keys[] | select(.key == $k) | "\(.source) \(.value)"' <<<"$1"; }
bare() { env -i PATH="$PATH" HOME="$H/home" HARNESS_HOME="$H" "$@"; }

out=$(bare "$HARNESS_BIN" config --json)
check "with nothing exported, harness.env's values are read" \
    '[ "$(entry "$out" MAX_SLOTS)" = "harness.env 3" ] && [ "$(entry "$out" HARNESS_STATE)" = "harness.env $H/st" ]' "$out"
check "a key neither sets is its default" '[ "$(entry "$out" TICK_BUDGET_MIN)" = "default 120" ] && [ "$(entry "$out" TICK_WIDTH)" = "default 3" ]' "$out"
check "a per-agent key the file sets is listed, \$HOME expanded" '[ "$(entry "$out" AGENT_BIN_codex)" = "harness.env $H/home/bin/codex" ]' "$out"
check "a credential shows as set, never its value" \
    '[ "$(entry "$out" GH_TOKEN)" = "harness.env set" ] && [ "$(entry "$out" GITHUB_TOKEN)" = "default unset" ] && ! grep -q notreallyasecret <<<"$out"' "$out"
text=$(bare "$HARNESS_BIN" config)
check "the lines name the file and hide the credential too" \
    'grep -qx "file $H/instance/harness.env" <<<"$text" && grep -qE "^GH_TOKEN +harness.env +set$" <<<"$text" && ! grep -q notreallyasecret <<<"$text"' "$text"
out=$(bare env USAGE_CEILING_PCT=80 CLAIM_GRACE_S=7 SUPERVISOR_STOP_GRACE_S=1 "$HARNESS_BIN" config --json)
check "a key harness.env assigns wins over the environment, as tick.sh reads it, and the override shows" \
    '[ "$(entry "$out" USAGE_CEILING_PCT)" = "harness.env 85" ] && [ "$(jq -r ".keys[] | select(.key == \"USAGE_CEILING_PCT\") | .overridden_env" <<<"$out")" = 80 ]' "$(entry "$out" USAGE_CEILING_PCT)"
check "a key it leaves out is the environment's, and a default derived from the file's follows" \
    '[ "$(entry "$out" CLAIM_GRACE_S)" = "env 7" ] && [ "$(entry "$out" USAGE_TICK_STOP_PCT)" = "default 83" ]' "$(entry "$out" CLAIM_GRACE_S)"
# What tick.sh itself uses agrees: the file's MAX_CHAIN over the environment's.
mkdir -p "$H/lib"; cp "$here/lib/instance.sh" "$H/lib/"
echo "MAX_CHAIN=24" >> "$H/instance/harness.env"
shell=$(bare env MAX_CHAIN=5 bash -c '. "$1/lib/instance.sh"; harness_load; echo "${MAX_CHAIN:-}"' _ "$H")
out=$(bare env MAX_CHAIN=5 "$HARNESS_BIN" config --json)
check "harness config names the value harness_load leaves" '[ "$shell" = 24 ] && [ "$(entry "$out" MAX_CHAIN)" = "harness.env 24" ]' "shell=$shell $(entry "$out" MAX_CHAIN)"
check "a rail set in the environment is not read" '[ "$(entry "$out" SUPERVISOR_STOP_GRACE_S)" = "harness.env 600" ]' "$out"

# The defaults it reports are the launcher's: each `: "${KEY:=VALUE}"` of bin/tick.sh.
out=$(env -i PATH="$PATH" HOME="$H/home" HARNESS_HOME="$H" HARNESS_ENV="$H/empty/harness.env" "$HARNESS_BIN" config --json)
mismatch=""; n=0
while IFS='|' read -r key value; do
    n=$((n + 1))
    [ "$(entry "$out" "$key")" = "default $value" ] || mismatch+="$key=$value got '$(entry "$out" "$key")' "
done < <(sed -n 's/^: "\${\([A-Z_]*\):=\([^}]*\)}"$/\1|\2/p' "$here/bin/tick.sh")
check "every default tick.sh sets is the one harness config reports" '[ "$n" -ge 20 ] && [ -z "$mismatch" ]' "n=$n $mismatch"

# templates/instance/harness.env.example, copied into an instance, sources with nothing exported.
mkdir -p "$H/t/instance"; cp "$here/templates/instance/harness.env.example" "$H/t/instance/harness.env"
out=$(env -i PATH="$PATH" bash -uc '. "$1" && echo "home=$HARNESS_HOME bin=$HARNESS_BIN queue=$QUEUE_DEPTH_CMD"' _ "$H/t/instance/harness.env" 2>&1); rc=$?
check "the template sources under set -u with nothing exported, deriving the harness home" \
    '[ "$rc" -eq 0 ] && [ "$out" = "home=$(cd "$H/t" && pwd) bin=harness queue=harness claimable" ]' "rc=$rc $out"
out=$(env -i PATH="$PATH" HARNESS_HOME=/elsewhere HARNESS_BIN=/opt/harness bash -uc '. "$1" && echo "$HARNESS_HOME $HARNESS_BIN"' _ "$H/t/instance/harness.env" 2>&1)
check "a harness home and binary the caller sets are kept" '[ "$out" = "/elsewhere /opt/harness" ]' "$out"

echo "pass=$pass fail=$fail"
[ "$fail" -eq 0 ]
