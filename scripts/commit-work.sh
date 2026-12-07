#!/usr/bin/env bash
# Commits everything in a check-ui fixture's demo project on a branch of its
# own, as an agent does before it asks for a review: reviews show committed
# work.
#
#     commit-work.sh <project> [<message>] [<branch>]
#
# The branch (`work` unless given) is made from the one checked out the first
# time. Refuses any folder that isn't a fixture's demo repository.
set -euo pipefail

project=${1:?the demo project}
message=${2:-Change the demo}
branch=${3:-work}

top=$(git -C "$project" rev-parse --show-toplevel)
if [[ "$(basename "$top")" != demo || ! -d "$top/.git" ]]; then
    echo "commit-work.sh: $project isn't a fixture's demo repository" >&2
    exit 1
fi
demo=(git -C "$top" -c user.name=Demo -c user.email=demo@example.com)
if [[ "$("${demo[@]}" branch --show-current)" != "$branch" ]]; then
    "${demo[@]}" checkout -q "$branch" 2> /dev/null || "${demo[@]}" checkout -qb "$branch"
fi
"${demo[@]}" add -A
"${demo[@]}" commit -qm "$message"
