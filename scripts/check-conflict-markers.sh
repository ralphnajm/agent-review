#!/bin/sh
# Fails when a tracked text file holds git conflict markers left by a merge or rebase:
# a line starting with "<<<<<<< " or ">>>>>>> ", or a line that is exactly "=======" between
# them (alone, that's a Markdown heading underline). Code would fail to compile with them, but
# Markdown, steps files and scripts wouldn't. -I skips binary files.
set -eu
cd "$(dirname "$0")/.."
hits="$(git grep -nIE '^(<<<<<<< |>>>>>>> |=======$)' | awk '
    {
        file = $0; sub(/:.*/, "", file)
        line = substr($0, length(file) + 2); sub(/^[0-9]+:/, "", line)
        if (file != current) { current = file; open = 0 }
        if (line ~ /^<<<<<<< /) { open = 1; print; next }
        if (line ~ /^>>>>>>> /) { open = 0; print; next }
        if (open) print
    }' | cut -d: -f1,2)" || true
if [ -n "$hits" ]; then
    echo "$hits"
    echo "Conflict markers found in tracked files: resolve the conflict and remove them." >&2
    exit 1
fi
echo "No conflict markers"
