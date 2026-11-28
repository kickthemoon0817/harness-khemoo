#!/usr/bin/env bash
# One tick per issue: a local claim taken atomically before the claim comment,
# so two ticks that start seconds apart cannot both claim an issue whose first
# comment has not reached GitHub yet. It belongs to the tick (libexec/tick-pid.sh
# finds it), and a dead holder frees it, unless its slot file still records it and that slot's
# runner, as slot<n>.runner names it, still lives: the runner is deciding whether to retry that
# tick (bin/tick.sh, net_retry).
#   claim.sh acquire <issue>  -> ACQUIRED, or BUSY <issue> <pid> <since> (exit 1)
#   claim.sh status <issue>   -> free, HELD <issue> <pid> <since> or ORPHAN <...>
set -u
H="${HARNESS_HOME:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
S="${HARNESS_STATE:-$H/state}"
L="$S/locks"
cmd="${1:-}"; issue="${2:-}"
[[ "$issue" =~ ^[0-9]+$ ]] || { echo "usage: claim.sh acquire|status <issue>" >&2; exit 2; }
F="$L/claim.$issue"
if [ "$cmd" = status ]; then
  pid=""
elif [ -x "$H/libexec/tick-pid.sh" ]; then
  pid=$("$H/libexec/tick-pid.sh" 2>/dev/null) || {
    echo "ERROR: no tick (an ancestor a tick file records) above this shell; call claim.sh from the tick's own shell" >&2
    exit 2
  }
else
  pid=$PPID
fi
mkdir -p "$L"
# Whether pid $1 holds a claim: alive, or the tick a live runner's slot file still records. The
# runner counts by its pid, start time (field 22 of /proc/<pid>/stat) and boot, which a reused pid
# does not share.
holding() {
  local f t rp rs rb stat
  local -a fields
  kill -0 "$1" 2>/dev/null && return 0
  for f in "$L"/slot*.tick; do
    [ -f "$f" ] || continue
    read -r t _ <"$f" 2>/dev/null || continue
    [ "$t" = "$1" ] || continue
    read -r rp rs rb 2>/dev/null <"${f%.tick}.runner" || continue
    stat=$(cat "/proc/$rp/stat" 2>/dev/null) || continue
    read -ra fields <<<"${stat##*) }"
    [ "${fields[19]:-}" = "$rs" ] && [ "$rb" = "$(cat /proc/sys/kernel/random/boot_id 2>/dev/null)" ] && return 0
  done
  return 1
}
# Without the guard two ticks could both take one issue: no lock, no claim.
exec 8>"$L/claim.guard"; flock 8 || { echo "ERROR: flock could not take $L/claim.guard" >&2; exit 2; }
case "$cmd" in
  acquire)
    hp=""
    if [ -s "$F" ]; then
      hp=$(awk '{print $2}' "$F")
      if [ "$hp" != "$pid" ] && holding "$hp"; then echo "BUSY $(cat "$F")"; exit 1; fi
    fi
    now=$(date -u +%FT%TZ)
    echo "$issue $pid $now" > "$F"
    # Every new claim, for the supervisor's loop signal: an issue claimed by tick after tick. A tick
    # taking again what it holds, as a retried attempt takes the claim its runner handed it, is none.
    if [ "${HARNESS_SUPERVISOR:-}" = 1 ] && [ "$hp" != "$pid" ]; then
      echo "$issue $pid $now" >> "$S/claims.log"
      if [ "$(wc -c 2>/dev/null <"$S/claims.log" || echo 0)" -gt 1048576 ]; then
        tail -n 2000 "$S/claims.log" > "$S/claims.log.new" && mv "$S/claims.log.new" "$S/claims.log"
      fi
    fi
    echo "ACQUIRED"
    ;;
  status)
    if [ -s "$F" ]; then
      hp=$(awk '{print $2}' "$F")
      if holding "$hp"; then echo "HELD $(cat "$F")"; else echo "ORPHAN $(cat "$F")"; fi
    else
      echo "free"
    fi
    ;;
  *) echo "usage: claim.sh acquire|status <issue>" >&2; exit 2;;
esac
