#!/usr/bin/env bash
# Sets up a harness installation's settings home outside the checkout (docs/INSTALL.md):
#   <home>/harness   HARNESS_INSTANCE_DIR: harness.env, prompts/, hooks/, fleet.toml, fleetd.toml, state/
#   <home>/agents    AGENT_ACCOUNTS_DIR: <agent>/<agent>-<account>
#   ~/.local/bin/khemoo   a link to the checkout's release build of khemoo, once it is built
#
#   install.sh [--home DIR]            check the prerequisites, then create what is missing
#   install.sh [--home DIR] --fleetd   also write fleetd's user service and load it
#   install.sh [--home DIR] --check    verify, change nothing; exit 0 only when every line is ok
#
# DIR defaults to $HOME/.khemoo. A file that exists is never overwritten. It never schedules ticks,
# never creates GitHub labels, and never reads or writes a token. It runs on macOS's bash 3.2, which
# is all a Mac has until Homebrew's bash is installed.
set -u
umask 077
repo=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
LABEL=harness.fleetd
UNIT=harness-fleetd.service

usage() {
    echo "usage: install.sh [--home DIR] [--fleetd] [--check]" >&2
    exit 2
}

home=$HOME/.khemoo fleetd="" check=""
while [ $# -gt 0 ]; do
    case $1 in
        --home) [ $# -ge 2 ] || usage; home=$2; shift ;;
        --home=*) home=${1#--home=} ;;
        --fleetd) fleetd=1 ;;
        --check) check=1 ;;
        *) usage ;;
    esac
    shift
done
# The shell expands no ~ after --home=.
case $home in "~"/*) home=$HOME/${home#"~/"} ;; esac
case $home in /*) ;; *) home=$PWD/$home ;; esac
home=${home%/}
inst=$home/harness

# These paths are written unquoted into the harness.env every script sources, and into a plist, a
# systemd unit and a shell line; only characters none of them gives a meaning stay literal in all.
for p in "$home" "$repo"; do
    case $p in
        *[!A-Za-z0-9._/@+-]*)
            echo "install.sh: $p holds a character outside A-Z a-z 0-9 . _ / @ + -; choose another path" >&2
            exit 2 ;;
    esac
done

bad=""
say() { printf '%-8s %s\n' "$1" "$2"; }
# item STATUS NAME [HINT] [hard]: one line per check. Any status but ok fails --check; a hard one
# fails every run.
item() {
    if [ "$1" = ok ]; then say ok "$2"; return; fi
    say "$1" "$2${3:+: $3}"
    if [ -n "$check" ] || [ -n "${4:-}" ]; then bad=1; fi
}
have() { command -v "$1" >/dev/null 2>&1; }
os=$(uname -s)
pkg() { if [ "$os" = Darwin ]; then echo "brew install $1"; else echo "install the distribution's $1"; fi; }
mode_of() { stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"; }

prerequisites() {
    local v
    if have git; then item ok git; else item missing git "$(pkg git)" hard; fi
    if have gh; then
        item ok gh
        # Its exit status alone: gh reads its own credentials, and none of it reaches this script.
        if gh auth status >/dev/null 2>&1; then item ok "gh auth"; else item missing "gh auth" "gh auth login"; fi
    else
        item missing gh "$(pkg gh)" hard
    fi
    if have jq; then item ok jq; else item missing jq "$(pkg jq)" hard; fi
    if [ -x "$repo/target/release/harness" ]; then item ok "harness binary"
    elif have cargo; then item missing "harness binary" "cargo build --release, in $repo"
    else item missing "harness binary" "install Rust (https://rustup.rs), or put a release build at $repo/target/release/harness" hard
    fi
    v=$(bash -c 'echo "${BASH_VERSINFO[0]}"' 2>/dev/null)
    if [[ "$v" =~ ^[0-9]+$ ]] && [ "$v" -ge 4 ]; then item ok "bash 4+"
    else item missing "bash 4+" "$(pkg bash); the launcher needs it first on PATH"
    fi
}

# dir PATH: creates it private when missing; reports it missing, or wrong when others can enter it.
dir() {
    if [ ! -d "$1" ]; then
        if [ -n "$check" ]; then item missing "$1"; return; fi
        mkdir -p "$1" && say created "$1"
    fi
    if [ "$(mode_of "$1")" = 700 ]; then item ok "$1"; else item wrong "$1" "mode $(mode_of "$1"), want 700: chmod 700 $1"; fi
}

# The instance's copy of a template file: an example config under its real name. The hooks keep
# their .example names, since a copied hooks/hold would hold the harness on its placeholder URL.
dest_of() {
    case $1 in
        hooks/*) echo "$1" ;;
        *.example) echo "${1%.example}" ;;
        *) echo "$1" ;;
    esac
}

# harness.env made for this layout: the template derives HARNESS_HOME from its own directory, which
# is no checkout here, and keeps state in the checkout unless HARNESS_STATE moves it.
tailor_env() {
    awk -v repo="$repo" -v inst="$inst" -v agents="$home/agents" '
        index($0, ": \"${HARNESS_HOME:=") == 1 { print ": \"${HARNESS_HOME:=" repo "}\""; next }
        $0 == "# HARNESS_STATE=/path/to/state" { print "HARNESS_STATE=" inst "/state"; next }
        /^# AGENT_ACCOUNTS_DIR=/ { print "# AGENT_ACCOUNTS_DIR=" agents; next }
        { print }
    ' "$1"
}

templates() {
    local src rel dst
    while IFS= read -r src; do
        rel=${src#"$repo/templates/instance/"}
        dst=$inst/$(dest_of "$rel")
        if [ -e "$dst" ]; then
            if [ -n "$check" ]; then item ok "$dst"; else say kept "$dst"; fi
            continue
        fi
        if [ -n "$check" ]; then item missing "$dst" "install.sh copies it from templates/instance/$rel"; continue; fi
        mkdir -p "$(dirname "$dst")"
        # noclobber: a file that appeared since the test above is still never overwritten.
        if [ "$rel" = harness.env.example ]; then ( set -C; tailor_env "$src" > "$dst" ) || { bad=1; continue; }
        else ( set -C; cat "$src" > "$dst" ) || { bad=1; continue; }
        fi
        [ -x "$src" ] && chmod u+x "$dst"
        say copied "$dst"
    done < <(find "$repo/templates/instance" -type f | LC_ALL=C sort)
}

instance_var() {
    if [ -z "${HARNESS_INSTANCE_DIR:-}" ]; then
        item missing HARNESS_INSTANCE_DIR "export HARNESS_INSTANCE_DIR=\"$inst\""
    elif [ "$HARNESS_INSTANCE_DIR" = "$inst" ]; then
        item ok HARNESS_INSTANCE_DIR
    else
        item wrong HARNESS_INSTANCE_DIR "it is $HARNESS_INSTANCE_DIR, this home's is $inst"
    fi
}

# khemoo is the owner's own command, run from a shell, so it goes where the user's commands are; the
# harness binary stays in the checkout, where the scripts find it.
khemoo_link() {
    local bin=$repo/target/release/khemoo link=$HOME/.local/bin/khemoo
    if [ ! -x "$bin" ]; then item missing "khemoo binary" "cargo build --release, in $repo, then install.sh again"; return; fi
    if [ -L "$link" ] && [ "$link" -ef "$bin" ]; then item ok "$link"; return; fi
    if [ -e "$link" ] || [ -L "$link" ]; then item wrong "$link" "not a link to $bin; remove it to have it linked"; return; fi
    if [ -n "$check" ]; then item missing "$link" "install.sh links it to $bin"; return; fi
    if mkdir -p "$(dirname "$link")" && ln -s "$bin" "$link"; then say linked "$link -> $bin"
    else item missing "$link" "ln failed" hard
    fi
}

fleetd_bin() {
    if [ -x "$repo/target/release/fleetd" ]; then echo "$repo/target/release/fleetd"
    else command -v fleetd; fi
}

# fleetd hands its own PATH to every agent it starts, and a service manager gives it almost none.
service_path() { echo "$HOME/.local/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"; }

# The service file for fleetd binary $1. HARNESS_INSTANCE_DIR is there for an adapter's env_allow.
render() {
    if [ "$os" = Darwin ]; then
        cat <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>$LABEL</string>
    <key>ProgramArguments</key>
    <array>
        <string>$1</string>
        <string>--config</string>
        <string>$inst/fleetd.toml</string>
    </array>
    <key>EnvironmentVariables</key>
    <dict>
        <key>HARNESS_INSTANCE_DIR</key>
        <string>$inst</string>
        <key>PATH</key>
        <string>$(service_path)</string>
    </dict>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>StandardOutPath</key>
    <string>$inst/state/logs/fleetd.log</string>
    <key>StandardErrorPath</key>
    <string>$inst/state/logs/fleetd.log</string>
</dict>
</plist>
EOF
    else
        cat <<EOF
[Unit]
Description=fleetd, the harness's device daemon

[Service]
ExecStart="$1" --config "$inst/fleetd.toml"
Environment="HARNESS_INSTANCE_DIR=$inst"
Environment="PATH=$(service_path)"
Restart=on-failure
RestartSec=10

[Install]
WantedBy=default.target
EOF
    fi
}

unit_path() {
    if [ "$os" = Darwin ]; then echo "$HOME/Library/LaunchAgents/$LABEL.plist"
    else echo "${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user/$UNIT"; fi
}

# Loaded, set to start at login, and running now.
loaded() {
    if [ "$os" = Darwin ]; then launchctl print "gui/$(id -u)/$LABEL" 2>/dev/null | grep -q 'state = running'
    else systemctl --user is-enabled --quiet "$UNIT" && systemctl --user is-active --quiet "$UNIT"; fi
}

# Unloads first, so a service file written since the last load is the one that runs.
load() {
    if [ "$os" = Darwin ]; then
        launchctl bootout "gui/$(id -u)/$LABEL" >/dev/null 2>&1
        launchctl bootstrap "gui/$(id -u)" "$1"
    else
        systemctl --user daemon-reload && systemctl --user enable "$UNIT" && systemctl --user restart "$UNIT"
    fi
}

fleetd_service() {
    local bin unit want wrote=""
    case $os in
        Darwin | Linux) ;;
        *) item missing "fleetd service" "install.sh writes one on macOS and Linux only; docs/INSTALL.md covers Windows" hard; return ;;
    esac
    bin=$(fleetd_bin) || { item missing "fleetd binary" "cargo build --release, in $repo" hard; return; }
    item ok "fleetd binary"
    if [ ! -f "$inst/fleetd.toml" ]; then item missing "$inst/fleetd.toml" "" hard; return; fi
    if "$bin" --check --config "$inst/fleetd.toml" >/dev/null 2>&1; then item ok "fleetd --check"
    else item wrong "fleetd --check" "$bin --check --config $inst/fleetd.toml names what to fix" hard; return
    fi
    unit=$(unit_path)
    want=$(render "$bin")
    if [ -f "$unit" ]; then
        if [ "$(cat "$unit")" = "$want" ]; then item ok "$unit"
        else item wrong "$unit" "differs from what install.sh writes; remove it to have it rewritten" hard; return
        fi
    elif [ -n "$check" ]; then
        item missing "$unit" "install.sh --fleetd"; return
    else
        mkdir -p "$(dirname "$unit")" "$inst/state/logs"
        ( set -C; printf '%s\n' "$want" > "$unit" ) || { bad=1; return; }
        say wrote "$unit"
        wrote=1
    fi
    if [ -z "$wrote" ] && loaded; then item ok "fleetd service loaded"
    elif [ -n "$check" ]; then item missing "fleetd service loaded" "install.sh --fleetd"
    elif load "$unit" >/dev/null; then say loaded "$unit"
    else item missing "fleetd service loaded" "loading $unit failed" hard
    fi
}

prerequisites
if [ -n "$bad" ] && [ -z "$check" ]; then
    echo "install.sh: install what is missing above, then run it again" >&2
    exit 1
fi
if [ -n "$check" ] && [ ! -d "$home" ]; then item missing "$home"
else
    [ -d "$home" ] || { mkdir -p "$home" && say created "$home"; }
    dir "$inst"
    dir "$inst/state"
    dir "$home/agents"
    templates
fi
instance_var
khemoo_link
[ -n "$fleetd" ] && fleetd_service

if [ -n "$check" ]; then
    [ -z "$bad" ]
    exit
fi
cat <<EOF

Next (docs/INSTALL.md):
  1. Add this line to your shell profile, and give the same variable to every other entry point:
     the cron line, the dashboard, and fleetd's service.
       export HARNESS_INSTANCE_DIR="$inst"
  2. Set TARGET_REPO and WORKTREE_ROOT in $inst/harness.env, and write the mission in
     $inst/prompts/tick.md.
  3. Build the binaries if they are missing: cargo build --release, in $repo, then run install.sh
     again to link khemoo into ~/.local/bin; that folder must be on PATH.
  4. Run $repo/bin/tick.sh check.
  Ticks are not scheduled. Schedule them yourself once check prints "instance complete".
EOF
[ -z "$bad" ]
