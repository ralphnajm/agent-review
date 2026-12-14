#!/bin/bash
# Clicks through the app headless: runs each steps file under scripts/steps/
# (or the ones named) with scripts/screenshot.sh INPUT=…, on a private Xvfb,
# each against a fresh fixture: a demo git repo, and settings with only
# Claude Code on, whose CLI is scripts/fake-claude.py (recorded sessions, no
# model). Runs JOBS files at a time (default: half the CPUs, from 1 to 6), each
# on its own display, session bus, home and runtime folder. Prints each file's result
# as it finishes, then a summary; fails if any step fails or the app panics.
#
#   scripts/check-ui.sh [steps file...]
#   JOBS=1 scripts/check-ui.sh      one at a time
#   SLOTS=n                         cases running at once on the machine, across every
#                                   suite and checkout (default: half the CPUs)
#
# Lines `# setup: command` in a steps file run before the app starts, with
# $REPO, $XDG and $ROOT (this checkout) set (to seed tasks or files). Setup,
# `sh` steps and the app share the fixture's HOME and Git config.
# `# args: …` replaces the app's arguments (the repo). `# env: NAME=value` sets a variable for the app,
# such as a debug build's AR_TEST_* hooks (see scripts/screenshot.sh). BIN and SIZE pass to screenshot.sh.
# Results land in target/headless/ui/<name>/ (shots, the log, the fixture).
set -uo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
base=${OUT:-${CARGO_TARGET_DIR:-$root/target}/headless}/ui
[[ "$base" = /* ]] || base="$PWD/$base"
# xargs starts an independent worker for every file and keeps going after a failure.
if [ "${1:-}" = --run-case ]; then
    # Each case waits for one of SLOTS places shared by every suite on this machine, from
    # any checkout: suites started side by side would otherwise run more apps than there
    # are CPUs for, and their steps would time out.
    slots=${SLOTS:-$(($(nproc) / 2))}
    ((slots >= 1)) || slots=1
    pool=${XDG_RUNTIME_DIR:-/tmp}/agent-hub-check-ui
    mkdir -p "$pool" || exit 1
    while :; do
        for ((slot = 0; slot < slots; slot++)); do
            flock -n -o -E 75 "$pool/slot-$slot" "$0" --run-held "$2"
            status=$?
            ((status == 75)) || exit "$status"
        done
        sleep 0.2
    done
fi
if [ "${1:-}" = --run-held ]; then
    steps=$2
    name=$(basename "$steps" .txt)
    dir="$base/$name"
    # Fail on setup errors too. Run the fixture and app in a separate shell so
    # errexit stays enabled even though we collect its status below.
    started=$SECONDS
    rm -rf -- "$dir" && mkdir -p "$dir" || { printf 'FAIL  %s: could not create fixture directory\n' "$name"; exit 1; }
    (
        set -e
        mkdir -p "$dir/xdg/config/agent-hub" "$dir/xdg/data" "$dir/xdg/state" "$dir/xdg/cache"
        mkdir -p "$dir/home" "$dir/bin"
        # Profile lookups exercise the offline path even if the caller has GitHub credentials.
        printf '#!/bin/sh\nexit 1\n' > "$dir/bin/gh"
        chmod +x "$dir/bin/gh"
        export PATH="$dir/bin:$PATH"
        export HOME="$dir/home"
        export GIT_CONFIG_GLOBAL="$HOME/.gitconfig" GIT_CONFIG_NOSYSTEM=1
        export XDG_CONFIG_HOME="$dir/xdg/config" XDG_DATA_HOME="$dir/xdg/data"
        export XDG_STATE_HOME="$dir/xdg/state" XDG_CACHE_HOME="$dir/xdg/cache"
        # Ignore overrides that can point Git and the agents back at the operator's files.
        unset GIT_CONFIG GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS CODEX_HOME CLAUDE_CONFIG_DIR XDG_RUNTIME_DIR APPIMAGE APPDIR OWD
        cat > "$GIT_CONFIG_GLOBAL" <<'GITCONFIG'
[user]
    name = Demo
    email = demo@example.com
[init]
    defaultBranch = main
GITCONFIG
        repo="$dir/demo"
        mkdir -p "$repo/src"
        printf '# Demo\n\nA repo for the UI checks.\n' > "$repo/README.md"
        printf 'fn main() {\n    println!("demo");\n}\n' > "$repo/src/main.rs"
        git -C "$repo" init -q
        git -C "$repo" add -A
        git -C "$repo" commit -qm "Start the demo"
        SIZE=${SIZE:-1300x900}
        cat > "$dir/xdg/config/agent-hub/settings.json" << JSON
{
  "version": 4,
  "setup_done": true,
  "agents": ["claude"],
  "repos": ["$repo"],
  "last_repo": "$repo",
  "main_window": {"width": ${SIZE%%x*}, "height": ${SIZE##*x}, "maximized": false},
  "agent_defaults": {"claude": {"path": "$root/scripts/fake-claude.py"}}
}
JSON
        args=("$repo")
        env=()
        while IFS= read -r line; do
            case "$line" in
                "# setup: "*) ROOT="$root" REPO="$repo" XDG="$dir/xdg" bash -c "${line#\# setup: }" ;;
                "# args: "*) read -ra args <<< "${line#\# args: }" ;;
                "# env: "*) env+=("$(REPO="$repo" envsubst <<< "${line#\# env: }")") ;;
            esac
        done < "$steps"
        # Software rendering and screenshot encoding can otherwise each use
        # every CPU in every worker.
        export LP_NUM_THREADS=${LP_NUM_THREADS:-2} MAGICK_THREAD_LIMIT=${MAGICK_THREAD_LIMIT:-1}
        env HEADLESS_PORTALS=0 AR_TEST_UPDATES_CURL="$root/scripts/fake-curl.sh" "${env[@]}" \
            HOME="$HOME" GIT_CONFIG_GLOBAL="$GIT_CONFIG_GLOBAL" GIT_CONFIG_NOSYSTEM="$GIT_CONFIG_NOSYSTEM" \
            OUT="$dir" HEADLESS_XDG="$dir/xdg" INPUT="$steps" AR_UI_REPO="$repo" \
            WAIT="${WAIT:-0}" "$root/scripts/screenshot.sh" "$name" "${args[@]}"
    ) > "$dir/run.txt" 2>&1
    status=$?
    log="$dir/$name.log"
    if ((status == 0)) && ! grep -qs 'panicked' "$log"; then
        printf 'pass  %s (%ss)\n' "$name" "$((SECONDS - started))"
        exit 0
    fi
    # One write, so lines from runs finishing together don't interleave.
    report=$(printf 'FAIL  %s: %s\n' "$name" "$(grep -v -e '\.png$' "$dir/run.txt" | tail -1)"
        grep -s -m1 -A2 'panicked' "$log" | sed 's/^/      /')
    printf '%s\n' "$report"
    exit 1
fi

files=("$@")
[ ${#files[@]} -gt 0 ] || files=("$root"/scripts/steps/*.txt)
declare -A names=()
for steps in "${files[@]}"; do
    name=$(basename "$steps" .txt)
    if [[ ! -f "$steps" || "$name" = . || "$name" = .. || -z "$name" || ${names[$name]+set} ]]; then
        printf 'Expected unique, existing steps files: %s\n' "$steps" >&2
        exit 1
    fi
    names[$name]=1
done

cpus=$(nproc)
jobs=$((cpus / 2)); ((jobs >= 1)) || jobs=1; ((jobs <= 6)) || jobs=6
jobs=${JOBS:-$jobs}
if [[ ! "$jobs" =~ ^[1-9][0-9]*$ ]]; then
    echo "JOBS must be a positive integer" >&2
    exit 1
fi
mkdir -p "$base" || exit 1
# Two suites using the same output directory must not reset each other's fixtures.
exec 9>"$base/.lock"
flock 9 || exit 1
"$root/scripts/xvfb-setup.sh" 9>&- || exit 1
printf 'Running %s UI checks with JOBS=%s\n' "${#files[@]}" "$jobs"
started=$SECONDS
status=0
printf '%s\0' "${files[@]}" | xargs -0 -P "$jobs" -n 1 "$root/scripts/check-ui.sh" --run-case 9>&- \
    | tee "$base/results.txt" 9>&- || status=1
passed=$(grep -c '^pass  ' "$base/results.txt")
mapfile -t failed < <(sed -n 's/^FAIL  \([^:]*\): .*/\1/p' "$base/results.txt")
printf '%s/%s passed in %ss\n' "$passed" "${#files[@]}" "$((SECONDS - started))"
if ((${#failed[@]})); then
    echo "${#failed[@]} failed: ${failed[*]}"
fi
exit "$status"
