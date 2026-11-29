# Sourced by the core scripts: finds the harness home, the instance overlay and its config, and
# diagnoses the host's platform. The instance holds everything specific to one installation
# (docs/INSTANCE.md); the core reads it only through harness_load and harness_hook.

# Sets and exports HARNESS_HOME, HARNESS_INSTANCE_DIR, HARNESS_STATE and HARNESS_BIN, sources the config
# file, puts the instance's bin/ first on PATH and exports the names listed in TICK_EXPORTS.
# An empty GH_REPO is derived from TARGET_REPO's origin remote and exported, so every gh call
# and queue count names the same repository; it stays empty when the origin names none.
# The config is sourced, not exported wholesale: a caller that wants every key exported wraps
# the call in `set -a` / `set +a`. HARNESS_ENV_FILE names the file read, present or not.
harness_load() {
    local name
    HARNESS_HOME="${HARNESS_HOME:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
    # Environment only: the config cannot name the directory it is read from.
    HARNESS_INSTANCE_DIR="${HARNESS_INSTANCE_DIR:-$HARNESS_HOME/instance}"
    HARNESS_ENV_FILE="${HARNESS_ENV:-$HARNESS_INSTANCE_DIR/harness.env}"
    # Set before the config is read, so the config can name it (QUEUE_DEPTH_CMD) or replace it.
    if [ -z "${HARNESS_BIN:-}" ]; then
        if [ -x "$HARNESS_HOME/target/release/harness" ]; then HARNESS_BIN=$HARNESS_HOME/target/release/harness
        else HARNESS_BIN=harness; fi
    fi
    # shellcheck source=/dev/null
    [ -r "$HARNESS_ENV_FILE" ] && . "$HARNESS_ENV_FILE"
    # Every project of a projects folder shares the one harness home, so each keeps its own state.
    if [ -n "${HARNESS_PROJECTS_DIR:-}" ]; then : "${HARNESS_STATE:=$HARNESS_INSTANCE_DIR/state}"
    else : "${HARNESS_STATE:=$HARNESS_HOME/state}"; fi
    if [ -z "${GH_REPO:-}" ] && [ -n "${TARGET_REPO:-}" ]; then
        GH_REPO=$(harness_repo_from_origin "$TARGET_REPO")
    fi
    [ -n "${GH_REPO:-}" ] && export GH_REPO
    export HARNESS_HOME HARNESS_INSTANCE_DIR HARNESS_STATE HARNESS_BIN
    export PATH="$HARNESS_INSTANCE_DIR/bin:$PATH"
    for name in ${TICK_EXPORTS:-}; do
        if [[ "$name" =~ ^[A-Za-z_][A-Za-z0-9_]*$ ]]; then export "${name?}"
        else echo "lib/instance.sh: TICK_EXPORTS: '$name' is not a variable name" >&2; fi
    done
}

# Sets and exports HARNESS_HOME and HARNESS_BIN as harness_load does, for the host launcher, which
# serves the projects of HARNESS_PROJECTS_DIR and reads no instance of its own.
harness_host_load() {
    HARNESS_HOME="${HARNESS_HOME:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}"
    if [ -z "${HARNESS_BIN:-}" ]; then
        if [ -x "$HARNESS_HOME/target/release/harness" ]; then HARNESS_BIN=$HARNESS_HOME/target/release/harness
        else HARNESS_BIN=harness; fi
    fi
    export HARNESS_HOME HARNESS_BIN
}

# Prints the [HOST/]OWNER/NAME that gh takes for the origin remote of checkout $1, or nothing
# when it has no origin, the URL has no owner/name path, or its host is not a real host name.
harness_repo_from_origin() {
    local url host path ssh_url=""
    url=$(git -C "$1" remote get-url origin 2>/dev/null) || return 0
    case "$url" in
        ssh://*) ssh_url=1; url=${url#ssh://}; url=${url#*@}; host=${url%%/*}; path=${url#*/} ;;
        *://*) url=${url#*://}; url=${url#*@}; host=${url%%/*}; path=${url#*/} ;;
        *:*) ssh_url=1; url=${url#*@}; host=${url%%:*}; path=${url#*:} ;;
        *) return 0 ;;
    esac
    host=${host%%:*}; path=${path%/}; path=${path%.git}
    # An ssh remote may name a ~/.ssh/config alias (github-work), which gh would take for an
    # Enterprise host; ssh resolves it to the host it connects to.
    [ -n "$ssh_url" ] && [ -n "$host" ] && host=$(ssh -G "$host" 2>/dev/null | awk '/^hostname /{print $2; exit}')
    [[ "$path" =~ ^[^/]+/[^/]+$ ]] && [[ "$host" == *.* ]] || return 0
    if [ "$host" = github.com ]; then echo "$path"; else echo "$host/$path"; fi
}

# Runs the instance hook hooks/<name> with the given arguments and returns its status, or 3
# when the instance has none. A hook named *.sh is sourced into the caller's shell, so what it
# exports reaches everything the caller starts; any other hook is executed, under
# `with_timeout HOOK_TIMEOUT_S` when the caller sets that.
harness_hook() {
    local name=$1 f rc had_u=""
    shift
    f="$HARNESS_INSTANCE_DIR/hooks/$name"
    case "$name" in
        *.sh)
            [ -r "$f" ] || return 3
            # An unset variable in the hook must not end the caller under its `set -u`.
            [[ $- == *u* ]] && had_u=1
            set +u
            # shellcheck source=/dev/null
            . "$f" "$@"; rc=$?
            [ -n "$had_u" ] && set -u
            return "$rc"
            ;;
    esac
    [ -x "$f" ] || return 3
    if [ -n "${HOOK_TIMEOUT_S:-}" ]; then with_timeout "$HOOK_TIMEOUT_S" "$f" "$@"; else "$f" "$@"; fi
}

# ---- the platform ----------------------------------------------------------------------------
# This host's platform, diagnosed once per script by platform_load, and a helper for each operation
# whose form differs between hosts. A helper branches on a capability the diagnosis found, never on
# the OS family, which only names the host in messages; a capability no helper stands in for is
# refused up front (platform_missing). Written for bash 3.2 too, which macOS runs dashboard.sh with.

# Sets and exports HARNESS_OS (linux, macos, freebsd, windows or other), HARNESS_ARCH, HARNESS_CAPS
# (the capabilities present, space-separated; docs/INSTANCE.md, Platform) and HARNESS_TIMEOUT (the
# timeout command, or empty), from `harness platform` with the PATH in force. Without a binary that
# answers, as before the first build, uname names the family and the same checks run here. A
# script calls it once its PATH is final; a helper called before that loads it on the PATH then in
# force, so a script that only sources this file still gets an answer.
platform_load() {
    local out k v os="" arch="" caps="" timeout="" rest entry dirs=""
    if out=$("${HARNESS_BIN:-harness}" platform 2>/dev/null); then
        while read -r k v; do
            case $k in
                family) os=$v ;;
                arch) arch=$v ;;
                timeout) [ "$v" = no ] || { timeout=$v; caps+="timeout "; } ;;
                *) [ "$v" = yes ] && caps+="$k " ;;
            esac
        done <<<"$out"
    fi
    if [ -z "$os" ]; then
        case $(uname -s) in
            Linux) os=linux ;; Darwin) os=macos ;; FreeBSD) os=freebsd ;; *) os=other ;;
        esac
        # In the names `harness platform` gives, Rust's.
        case $(uname -m) in
            arm64) arch=aarch64 ;; amd64) arch=x86_64 ;; i?86) arch=x86 ;; armv*) arch=arm ;; *) arch=$(uname -m) ;;
        esac
        # Only the absolute entries of PATH count, as `harness platform` counts them. The probes
        # keep this script's environment and have no time limit: this runs only before the first
        # build, on the operator's own PATH.
        rest=$PATH:
        while [ -n "$rest" ]; do
            entry=${rest%%:*}; rest=${rest#*:}
            [[ "$entry" == /* ]] && dirs+="${dirs:+:}$entry"
        done
        [ -f /proc/self/stat ] && [ -f /proc/sys/kernel/random/boot_id ] && caps+="procfs "
        for k in flock lslocks setsid; do PATH=$dirs type -P "$k" >/dev/null && caps+="$k "; done
        [[ "$(PATH=$dirs stat -L -c %Y / 2>/dev/null)" =~ ^[0-9]+$ ]] && caps+="gnu_stat "
        PATH=$dirs date --version >/dev/null 2>&1 && [ "$(PATH=$dirs date -u -d @0 +%s 2>/dev/null)" = 0 ] \
            && caps+="gnu_date "
        if PATH=$dirs type -P timeout >/dev/null; then timeout=timeout
        elif PATH=$dirs type -P gtimeout >/dev/null; then timeout=gtimeout; fi
        [ -n "$timeout" ] && caps+="timeout "
        PATH=$dirs type -P pgrep >/dev/null && caps+="pgrep "
    fi
    HARNESS_OS=$os HARNESS_ARCH=$arch HARNESS_CAPS=${caps% } HARNESS_TIMEOUT=$timeout
    export HARNESS_OS HARNESS_ARCH HARNESS_CAPS HARNESS_TIMEOUT
    platform_loaded=1
}

# Exported values alone are not this script's diagnosis: they may come from a parent whose PATH
# differed.
platform_ready() { [ -n "${platform_loaded:-}" ] || platform_load; }

platform_has() { platform_ready; [[ " $HARNESS_CAPS " == *" $1 "* ]]; }

# Prints one line when this host lacks any of the capabilities $@, `bash4` (a bash of version 4 or
# later running this script) among them: what it lacks, and how to get each, or that it cannot be
# had here. Prints nothing when it lacks none. The family picks only the advice.
platform_missing() {
    local c lack="" pkgs="" none="" mount="" dirs=""
    platform_ready
    for c in "$@"; do
        if [ "$c" = bash4 ]; then [ "${BASH_VERSINFO[0]}" -ge 4 ] && continue
        else platform_has "$c" && continue; fi
        lack+="${lack:+, }$c"
        case $HARNESS_OS:$c in
            linux:procfs) mount=1 ;;
            linux:flock|linux:lslocks|linux:setsid|macos:flock|macos:setsid) pkgs+=" util-linux" ;;
            linux:gnu_stat|linux:gnu_date|linux:timeout|macos:gnu_stat|macos:gnu_date|macos:timeout) pkgs+=" coreutils" ;;
            linux:pgrep) pkgs+=" procps" ;;
            linux:bash4|macos:bash4) pkgs+=" bash" ;;
            *) none+="${none:+, }$c" ;;
        esac
    done
    [ -n "$lack" ] || return 0
    # shellcheck disable=SC2086 # one package a word
    [ -n "$pkgs" ] && pkgs=$(printf '%s\n' $pkgs | awk '!seen[$0]++' | tr '\n' ' ')
    local line="this $HARNESS_OS host lacks $lack"
    if [ -n "$pkgs" ] && [ "$HARNESS_OS" = macos ]; then
        line+="; brew install ${pkgs% }"
        [[ " $pkgs" == *" util-linux "* ]] && dirs+="\$(brew --prefix)/opt/util-linux/bin"
        [[ " $pkgs" == *" coreutils "* ]] && dirs+="${dirs:+ and }\$(brew --prefix)/opt/coreutils/libexec/gnubin"
        [ -n "$dirs" ] && line+=", with $dirs first on HARNESS_PATH"
    elif [ -n "$pkgs" ]; then
        line+="; install the distribution's ${pkgs% }"
    fi
    [ -n "$mount" ] && line+="; mount /proc"
    [ -n "$none" ] && line+="; no install gives a $HARNESS_OS host $none (docs/ARCHITECTURE.md, Platforms)"
    printf '%s\n' "$line"
}

# file_mtime PATH: its modification time in Unix seconds, following a symlink.
file_mtime() {
    if platform_has gnu_stat; then stat -L -c %Y -- "$1"; else stat -L -f %m -- "$1"; fi
}

# utc_date SECONDS +FORMAT: the Unix time SECONDS in UTC, formatted.
utc_date() {
    if platform_has gnu_date; then date -u -d "@$1" "$2"; else date -u -r "$1" "$2"; fi
}

# with_timeout SECONDS COMMAND...: COMMAND under the host's timeout command, else under `harness
# timeout`, with GNU timeout's options (-k) and exit codes (124 on expiry). Fails as a missing
# command does where the host has neither.
with_timeout() {
    platform_ready
    if [ -n "$HARNESS_TIMEOUT" ]; then "$HARNESS_TIMEOUT" "$@"
    elif type -P -- "${HARNESS_BIN:-harness}" >/dev/null; then "${HARNESS_BIN:-harness}" timeout "$@"
    else echo "with_timeout: this host has no timeout, gtimeout or harness binary on PATH" >&2; return 127; fi
}

# proc_args PID: the process's arguments, one a line. procfs keeps them apart; elsewhere ps joins
# them with spaces, so an argument holding one comes back split.
proc_args() {
    if platform_has procfs; then tr '\0' '\n' < "/proc/$1/cmdline"
    else ps -o args= -p "$1" | tr ' ' '\n'; fi
}

# proc_identity PID: the process's start time, which a reused pid does not share, then the boot it
# counts from, as `harness identity` reads them on every host (docs/INSTANCE.md, Tick identity).
proc_identity() {
    "${HARNESS_BIN:-harness}" identity "$1" 2>/dev/null
}

# start_detached COMMAND...: execs COMMAND in a session and process group of its own (`harness
# session`). It replaces the shell it runs in, so run it as a background job: `$!` is then
# COMMAND's pid.
start_detached() {
    exec "${HARNESS_BIN:-harness}" session "$@"
}
