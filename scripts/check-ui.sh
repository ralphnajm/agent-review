#!/bin/bash
# Clicks through the app headless: runs each steps file under scripts/steps/
# (or the ones named) with scripts/screenshot.sh INPUT=…, on a private Xvfb,
# each against a fresh fixture: a demo git project, and settings with only
# Claude Code on, whose CLI is scripts/fake-claude.py (recorded sessions, no
# model). Prints each file's result; fails if any step fails or the app panics.
#
#   scripts/check-ui.sh [steps file...]
#
# Lines `# setup: command` in a steps file run before the app starts, with
# $PROJECT, $XDG and $ROOT (this checkout) set (to seed tasks or files). `# args: …` replaces the
# app's arguments (the project). `# env: NAME=value` sets a variable for the app,
# such as a debug build's AR_TEST_* hooks (see scripts/screenshot.sh). TOOLBOX, BIN and SIZE pass to screenshot.sh.
# Results land in target/headless/ui/<name>/ (shots, the log, the fixture).
set -uo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
base=${OUT:-${CARGO_TARGET_DIR:-$root/target}/headless}/ui
files=("$@")
[ ${#files[@]} -gt 0 ] || files=("$root"/scripts/steps/*.txt)
mkdir -p "$base"
failed=()
for steps in "${files[@]}"; do
    name=$(basename "$steps" .txt)
    dir="$base/$name"
    rm -rf "$dir"
    mkdir -p "$dir/xdg/config/agent-hub" "$dir/xdg/data" "$dir/xdg/state" "$dir/xdg/cache"
    project="$dir/demo"
    mkdir -p "$project/src"
    printf '# Demo\n\nA project for the UI checks.\n' > "$project/README.md"
    printf 'fn main() {\n    println!("demo");\n}\n' > "$project/src/main.rs"
    git -C "$project" init -q -b main
    git -C "$project" -c user.name=Demo -c user.email=demo@example.com add -A
    git -C "$project" -c user.name=Demo -c user.email=demo@example.com commit -qm "Start the demo"
    SIZE=${SIZE:-1300x900}
    cat > "$dir/xdg/config/agent-hub/settings.json" << JSON
{
  "version": 4,
  "setup_done": true,
  "agents": ["claude"],
  "projects": ["$project"],
  "last_project": "$project",
  "main_window": {"width": ${SIZE%%x*}, "height": ${SIZE##*x}, "maximized": false},
  "agent_defaults": {"claude": {"path": "$root/scripts/fake-claude.py"}}
}
JSON
    args=("$project")
    env=()
    while IFS= read -r line; do
        case "$line" in
            "# setup: "*) ROOT="$root" PROJECT="$project" XDG="$dir/xdg" bash -c "${line#\# setup: }" ;;
            "# args: "*) read -ra args <<< "${line#\# args: }" ;;
            "# env: "*) env+=("$(PROJECT="$project" envsubst <<< "${line#\# env: }")") ;;
        esac
    done < "$steps"
    if env "${env[@]}" OUT="$dir" HEADLESS_XDG="$dir/xdg" INPUT="$steps" AR_UI_PROJECT="$project" WAIT="${WAIT:-4}" \
        "$root/scripts/screenshot.sh" "$name" "${args[@]}" > "$dir/run.txt" 2>&1 \
        && ! grep -q "panicked" "$dir/$name.log"; then
        echo "pass  $name"
    else
        echo "FAIL  $name: $(grep -v '\.png$' "$dir/run.txt" | tail -1)"
        grep -q "panicked" "$dir/$name.log" && grep -m1 -A2 "panicked" "$dir/$name.log"
        failed+=("$name")
    fi
done
[ ${#failed[@]} -eq 0 ] || { echo "${#failed[@]} failed: ${failed[*]}"; exit 1; }
