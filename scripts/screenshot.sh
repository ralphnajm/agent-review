#!/bin/bash
# Runs the app on a private headless display, never the desktop's, and
# screenshots its window; then stops the app and the display.
#
#   scripts/screenshot.sh NAME [ARG...]
#
# NAME.png and NAME.log land in $OUT (default target/headless). ARGs go to
# the app. The app keeps its settings and threads under $OUT/xdg, apart
# from the user's own; set HEADLESS_XDG to use other ones.
#
#   WAIT=8          optional delay after the window is ready (default 0 with INPUT)
#   SIZE=1300x900   the virtual monitor
#   BIN=path        the app to run (default target/debug/agent-hub, under CARGO_TARGET_DIR if set)
#   FRAMES=n        take n shots instead of one, as NAME-00.png and on, to see motion;
#                   NAME.times lists when each was taken, in ms after the first
#   EVERY=100       milliseconds between the frames' starts (each shot takes some too)
#   INPUT=steps     drive the app with the steps in this file (clicks, drags, keys, typing,
#                   waits, mid-run shots, clipboard checks: see scripts/interact.py) after
#                   WAIT, then take the shot. Runs on Xvfb, which takes XTest input where
#                   mutter's Xwayland doesn't; scripts/xvfb-setup.sh unpacks it under
#                   target/headless/xvfb the first time (no system install). A failing
#                   step fails the run, naming its line.
#   XVFB=1          use Xvfb without input steps
#
# AGENT_HUB_* and AGENT_REVIEW_* variables (logging, traces) and AR_TEST_* ones (test hooks)
# reach the app.
#
# A steps file (INPUT=…, see scripts/interact.py) may have `restart` or `crash`
# lines: the app gets SIGTERM or SIGKILL and starts again on the same data.
#
#   AR_TEST_MESSAGE=text   a new thread's message starts as text (debug builds)
#   AR_TEST_CHIPS=1        ... with its @path words as chips
#   AR_TEST_THREAD=id      the project's thread id opens (debug builds)
#   AR_TEST_DRAFT=text     the open thread's message box has text in it, saved as its draft (debug builds)
#   AR_TEST_FILE=path      the open thread shows path in the conversation's place (debug builds)
#   AR_TEST_BUSY=1         ... with a turn running, as the file view's pill tells
#   AR_TEST_HELD=1         ... with two messages held, as after a stopped turn
#   AR_TEST_PROMPT=1       ... with a question and a plan the agent asks about
#   AR_TEST_PAUSED=1       ... paused by its agent's usage limit
#   AR_TEST_CARRY_ON=1     ... cut short and going on, as with its Continue
#   AR_TEST_REVIEW="title|summary|path:line,path"   the open thread's agent asks for a review
#                          of those files, and it opens (debug builds); with AR_TEST_FOLLOW_UP=1
#                          the user first requests changes and the agent asks again, which
#                          updates the same review; AR_TEST_TASKS=1 shows the Tasks view
#                          instead
#   AR_TEST_THEME=light    the app starts in the light (or dark) theme (debug builds)
#   AR_TEST_TIMING=1       the file view logs how long it takes to lay out the rows it shows (debug builds)
#   AR_TEST_USAGE=1        made-up usage in the status bar and Settings (Codex limited)
#   AR_TEST_VOICE=text     voice input records no microphone and "hears" text, after 2 s (debug builds)
#   AR_TEST_SETTINGS=tab   the settings open on that tab (its label's start: general, agents...)
#   AR_TEST_SETTINGS_SEARCH=text   ... with text in their search box (debug builds)
#   AR_TEST_TASK_DELETE=menu|list-menu|dialog|deleted   show a task's context menu, delete
#                          confirmation, or the Recently deleted view
#                          (debug builds, use a configured HEADLESS_XDG)
#   AR_TEST_BOT_DELETE=dialog|restore   a bot with a running worker and its delete dialog, or
#                          a deleted bot in Settings > Storage (debug builds)
#   AR_TEST_TASK_FILTERS=menu|submenu|chips   tasks with filters set on the board, and its
#                          filter menu open, its Assignee submenu
#                          searched, or a quick filter applied (debug builds, use a fresh
#                          configured HEADLESS_XDG: it adds tasks each run)
#   AR_TEST_TASK_PAGE=page|assignee|new   a task's page with subtasks, blockers and a comment,
#                          that page with its assignee picker open, or the new task dialog
#                          (debug builds, use a configured HEADLESS_XDG with agents enabled)
#
# Needs mutter (headless Wayland, with Xwayland), dbus-daemon, xprop and
# ImageMagick's import.
set -euo pipefail

name=${1:?usage: scripts/screenshot.sh NAME [ARG...]}
shift
root=$(cd "$(dirname "$0")/.." && pwd)
out=${OUT:-$root/target/headless}
xdg=${HEADLESS_XDG:-$out/xdg}
# This checkout's own build: its CARGO_TARGET_DIR if set, else its target folder.
bin=${BIN:-${CARGO_TARGET_DIR:-$root/target}/debug/agent-hub}
mkdir -p "$out" "$xdg/config" "$xdg/data" "$xdg/state" "$xdg/cache"
# Keep sockets (including the app's PID-specific MCP socket) and portal
# services in a short, per-run runtime directory.
run=$(mktemp -d /tmp/agent-hub-headless.XXXXXX)
unset AT_SPI_BUS_ADDRESS
export XDG_RUNTIME_DIR="$run"
export XDG_CONFIG_HOME="$xdg/config" XDG_DATA_HOME="$xdg/data"
export XDG_STATE_HOME="$xdg/state" XDG_CACHE_HOME="$xdg/cache"
# The MCP servers' secret values go in a file there: the private session bus has no
# unlocked keyring, and starting one would wait on a prompt nobody sees.
export AGENT_HUB_SECRETS=${AGENT_HUB_SECRETS:-file}
socket="$(basename "$run")-wayland"

bus=""
a11y=""
registry=""
compositor=""
app=""
window_pid=""
cleanup() {
    local pid=${window_pid:-$app}
    if [ -n "$pid" ] && kill "$pid" 2> /dev/null; then
        # Gone before this returns: quitting, the app still writes its data and stops
        # its agents, and the next run of the same checks clears that folder.
        for _ in $(seq 100); do
            kill -0 "$pid" 2> /dev/null || break
            sleep 0.1
        done
        kill -KILL "$pid" 2> /dev/null || true
    fi
    [ -n "$compositor" ] && kill "$compositor" 2> /dev/null || true
    [ -n "$registry" ] && kill "$registry" 2> /dev/null || true
    [ -n "$a11y" ] && kill "$a11y" 2> /dev/null || true
    [ -n "$bus" ] && kill "$bus" 2> /dev/null || true
    # Portals can mount filesystems here. Never traverse them on cleanup.
    [ -n "${KEEP:-}" ] || rm -rf --one-file-system "$run" 2>/dev/null || true
}
trap cleanup EXIT

# A session bus of its own, so nothing reaches the desktop's. What it starts (desktop
# portals, a folder chooser) mustn't reach the desktop's display either: no DISPLAY, and a
# Wayland display that doesn't exist (libwayland falls back to wayland-0, the desktop's).
# Once this run's display is up, the bus's services get it instead (below).
export DBUS_SESSION_BUS_ADDRESS="unix:path=$run/bus"
bus_config=(--session)
if [ "${HEADLESS_PORTALS:-1}" = 0 ]; then
    # Most flows don't use desktop services. Disable their activation so each
    # worker doesn't start an entire portal stack and duplicate its watchers.
    cat > "$run/bus.conf" <<'DBUS'
<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow send_destination="*"/>
    <allow receive_sender="*"/>
    <allow own="*"/>
  </policy>
</busconfig>
DBUS
    bus_config=(--config-file="$run/bus.conf")
fi
bus=$(env -u DISPLAY WAYLAND_DISPLAY=agent-hub-headless-none GDK_BACKEND=x11 \
    dbus-daemon "${bus_config[@]}" --address="$DBUS_SESSION_BUS_ADDRESS" --fork --print-pid)

display=""
auth=""
if [ -n "${INPUT:-}" ] || [ -n "${XVFB:-}" ]; then
    # The display: Xvfb, private to this run (a display number nothing else holds, no TCP).
    [ -z "${INPUT:-}" ] || [ -f "$INPUT" ] || { echo "No steps file $INPUT" >&2; exit 1; }
    "$root/scripts/xvfb-setup.sh"
    xvfb=$(command -v Xvfb || true)
    xroot=${XVFB_DIR:-${CARGO_TARGET_DIR:-$root/target}/headless/xvfb}/root
    [ -n "$xvfb" ] || xvfb="$xroot/usr/bin/Xvfb"
    # Let the X server claim a free display atomically and report it once ready.
    env -u DISPLAY -u WAYLAND_DISPLAY LD_LIBRARY_PATH="$xroot/usr/lib64" PATH="$xroot/usr/bin:$PATH" \
        "$xvfb" -displayfd 3 -screen 0 "${SIZE:-1300x900}x24" -nolisten tcp -xkbdir /usr/share/X11/xkb \
        3> "$run/display" > "$run/xvfb.log" 2>&1 &
    compositor=$!
    for _ in $(seq 100); do
        if read -r number < "$run/display" && [[ "$number" =~ ^[0-9]+$ ]]; then
            display=":$number"
            break
        fi
        kill -0 "$compositor" 2> /dev/null || break
        sleep 0.05
    done
    [ -n "$display" ] || { echo "Xvfb didn't start:" >&2; cat "$run/xvfb.log" >&2; exit 1; }
else
    # The display: headless mutter with a virtual monitor, and Xwayland in it.
    env -u DISPLAY -u WAYLAND_DISPLAY DBUS_SESSION_BUS_ADDRESS="$DBUS_SESSION_BUS_ADDRESS" \
        mutter --headless --wayland --wayland-display="$socket" --virtual-monitor "${SIZE:-1300x900}" \
        > "$run/mutter.log" 2>&1 &
    compositor=$!
    for _ in $(seq 50); do
        display=$(grep -aoE "public X11 display :[0-9]+" "$run/mutter.log" | grep -oE ":[0-9]+" || true)
        [ -n "$display" ] && break
        sleep 0.2
    done
    [ -n "$display" ] || { echo "The headless display didn't start:" >&2; cat "$run/mutter.log" >&2; exit 1; }
    auth=$(ls -t "$run"/.mutter-Xwaylandauth.* | head -1)
fi
x() { env -u WAYLAND_DISPLAY DISPLAY="$display" XAUTHORITY="$auth" "$@"; }
if [ -n "${INPUT:-}" ] &&
    grep -E '^[[:space:]]*(within [^ ]+ )?(text|notext|textcount|textmatch|enabled|disabled|[rd]?click) ' "$INPUT" |
        grep -Ev '^[[:space:]]*(within [^ ]+ )?[rd]?click -?[0-9]+[[:space:]]+-?[0-9]+[[:space:]]*(#.*)?$' >/dev/null; then
    # Register AT-SPI on this run's bus before GPUI creates its window.
    launcher=$(sed -n 's/^Exec=//p' /usr/share/dbus-1/services/org.a11y.Bus.service)
    ATSPI_DBUS_IMPLEMENTATION=dbus-daemon x "$launcher" --launch-immediately > "$run/a11y.log" 2>&1 &
    a11y=$!
    address=""
    for _ in $(seq 100); do
        if address=$(gdbus call --timeout 1 --session --dest org.a11y.Bus --object-path /org/a11y/bus \
            --method org.a11y.Bus.GetAddress 2>/dev/null); then
            break
        fi
        kill -0 "$a11y" 2> /dev/null || { cat "$run/a11y.log" >&2; exit 1; }
        sleep 0.05
    done
    AT_SPI_BUS_ADDRESS=$(sed -n "s/^('\(.*\)',)$/\1/p" <<< "$address")
    export AT_SPI_BUS_ADDRESS
    [ -n "$AT_SPI_BUS_ADDRESS" ] || { echo "The accessibility bus didn't start" >&2; exit 1; }
    registry_bin=$(sed -n 's/^Exec=\([^ ]*\).*/\1/p' /usr/share/dbus-1/accessibility-services/org.a11y.atspi.Registry.service)
    x "$registry_bin" > "$run/a11y-registry.log" 2>&1 &
    registry=$!
    gdbus call --timeout 1 --session --dest org.a11y.Bus --object-path /org/a11y/bus \
        --method org.freedesktop.DBus.Properties.Set org.a11y.Status IsEnabled '<true>' >/dev/null
fi
# Whatever the bus starts from now on shows on this run's display, never the desktop's.
dbus-update-activation-environment \
    DISPLAY="$display" XAUTHORITY="$auth" WAYLAND_DISPLAY=agent-hub-headless-none GDK_BACKEND=x11 2> /dev/null || true

# The app, on that display only.
forwarded=()
while IFS= read -r variable; do forwarded+=("$variable=${!variable}"); done \
    < <(compgen -e | grep -E '^(AGENT_HUB_|AGENT_REVIEW_|AR_TEST_)' || true)
launch=(env -u WAYLAND_DISPLAY TMPDIR="$run" DISPLAY="$display" XAUTHORITY="$auth" "${forwarded[@]}" "$bin" "$@")
: > "$out/$name.log"

# Starts the app and waits for its window; tries again (three times in all) if no
# window shows, as when the display was slow to let a restarted app connect.
start_app() {
    local attempt
    for attempt in 1 2 3; do
        "${launch[@]}" >> "$out/$name.log" 2>&1 &
        app=$!
        window=""
        if [ -n "$auth" ]; then
            for _ in $(seq 100); do
                window=$(x xprop -root _NET_CLIENT_LIST 2> /dev/null | grep -oE '0x[0-9a-f]+' | head -1 || true)
                [ -n "$window" ] && break
                sleep 0.2
            done
        else
            # No window manager on Xvfb to list the windows: look for it.
            window=$(x python3 "$root/scripts/interact.py" window 30 2> /dev/null || true)
        fi
        [ -n "$window" ] && break
        echo "screenshot.sh: no window on attempt $attempt; starting the app again" >> "$out/$name.log"
        kill "$app" 2> /dev/null || true
        wait "$app" 2> /dev/null || true
        sleep 1
    done
    [ -n "$window" ] || { echo "The app's window didn't show; see $out/$name.log" >&2; exit 1; }
    # AppImage launchers may wrap the process. Use the PID of the
    # window on this run's private display to stop only this app.
    window_pid=$(x xprop -id "$window" _NET_WM_PID | sed -n 's/^_NET_WM_PID(CARDINAL) = \([1-9][0-9]*\)$/\1/p')
    local delay=${WAIT:-0}
    if [[ -z "${INPUT:-}" && -z "${WAIT:-}" ]]; then
        delay=8
    fi
    if [ "$delay" != 0 ]; then
        sleep "$delay"
    fi
}

# Stops only this app, waiting for it to go.
stop_app() {
    kill "-$1" "${window_pid:-$app}" 2> /dev/null || true
    for _ in $(seq 100); do
        kill -0 "${window_pid:-$app}" 2> /dev/null || break
        sleep 0.1
    done
    wait "$app" 2> /dev/null || true
    window_pid=""
    # Gone from the display, and its one-instance lock let go, before the next starts:
    # else that one finds it still running and hands over to it, or finds its window.
    for _ in $(seq 100); do
        if ! x python3 "$root/scripts/interact.py" shown 2> /dev/null \
            && flock -n "$xdg/state/agent-hub/app.lock" true 2> /dev/null; then
            break
        fi
        sleep 0.1
    done
}

start_app
if [ -n "${INPUT:-}" ]; then
    # Steps after a restart or crash go on in the new window.
    awk -v dir="$run" 'BEGIN { part = 0; file = dir "/steps-0.txt"; printf "" > file }
        /^(restart|crash)[[:space:]]*$/ {
            part++; print ($1 == "restart" ? "TERM" : "KILL") > (dir "/signal-" part)
            print NR + 1 > (dir "/line-" part)
            file = dir "/steps-" part ".txt"; printf "" > file; next
        }
        { print > file }' "$INPUT"
    part=0
    first_line=1
    while [ -f "$run/steps-$part.txt" ]; do
        if [ "$part" -gt 0 ]; then
            first_line=$(cat "$run/line-$part")
            stop_app "$(cat "$run/signal-$part")"
            start_app
        fi
        AR_UI_INPUT="$INPUT" AR_UI_FIRST_LINE="$first_line" AR_UI_XDG="$xdg" AR_UI_LOG="$out/$name.log" AR_UI_PID="${window_pid:-$app}" \
            x python3 "$root/scripts/interact.py" run "$run/steps-$part.txt" "$window" "$out" "$name" \
            || {
                x timeout 5 import -window "$window" "$out/$name-failed.png" 2>/dev/null || true
                exit 1
            }
        part=$((part + 1))
    done
fi
# A window that stopped answering mustn't hang the run.
if [ -n "${FRAMES:-}" ]; then
    start=$(date +%s%3N)
    : >"$out/$name.times"
    for ((i = 0; i < FRAMES; i++)); do
        frame=$(printf '%s/%s-%02d.png' "$out" "$name" "$i")
        taken=$(date +%s%3N)
        x timeout 30 import -window "$window" "$frame" || { echo "The window didn't answer; see $out/$name.log" >&2; exit 1; }
        echo "$((taken - start))" >>"$out/$name.times"
        wait_ms=$((start + (i + 1) * ${EVERY:-100} - $(date +%s%3N)))
        if ((wait_ms > 0)); then sleep "$((wait_ms / 1000)).$(printf '%03d' $((wait_ms % 1000)))"; fi
    done
    echo "$out/$name-00.png … $(printf '%s-%02d.png' "$name" $((FRAMES - 1)))"
else
    x timeout 30 import -window "$window" "$out/$name.png" || { echo "The window didn't answer; see $out/$name.log" >&2; exit 1; }
    echo "$out/$name.png"
fi
