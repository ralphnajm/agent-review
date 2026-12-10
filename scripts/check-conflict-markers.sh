#!/bin/sh
# Fails when a tracked text file holds git conflict markers left by a merge or rebase:
# a line starting with "<<<<<<< " or ">>>>>>> ", or a line that is exactly "=======" between
# them (alone, that's a Markdown heading underline). Code would fail to compile with them, but
# Markdown, steps files and scripts wouldn't. -I skips binary files. Fails too when git grep
# can't search (an exit status other than 1, which means nothing matched).
set -eu
cd "$(dirname "$0")/.."
files="$(mktemp)"
trap 'rm -f "$files"' EXIT
status=0
# The files with a line that may be a marker, NUL-separated: a name can hold ":" or a newline.
git grep -lzIE '^(<<<<<<< |>>>>>>> |=======$)' >"$files" || status=$?
case "$status" in
0) ;;
1)
    echo "No conflict markers"
    exit 0
    ;;
*)
    echo "Couldn't look for conflict markers: git grep failed with status $status." >&2
    exit "$status"
    ;;
esac
# Each file is read on stdin and named through the environment, so no name is parsed or
# taken for an awk option or assignment.
# shellcheck disable=SC2016 # expanded by the inner shell
hits="$(xargs -0 sh -c '
    for file; do
        FILE="$file" awk '\''
            /^<<<<<<< / { open = 1; print ENVIRON["FILE"] ":" NR; next }
            /^>>>>>>> / { open = 0; print ENVIRON["FILE"] ":" NR; next }
            open && /^=======$/ { print ENVIRON["FILE"] ":" NR }
        '\'' <"$file" || exit 255
    done
' sh <"$files")" || {
    echo "Couldn't look for conflict markers: reading the files failed." >&2
    exit 1
}
if [ -n "$hits" ]; then
    echo "$hits"
    echo "Conflict markers found in tracked files: resolve the conflict and remove them." >&2
    exit 1
fi
echo "No conflict markers"
