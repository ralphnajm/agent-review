#!/bin/bash
# A stand-in for curl in the UI checks (AR_TEST_CURL, debug builds): answers
# Linear's and GitHub's APIs from the recorded responses under crates/*/tests/fixtures,
# and never reaches the network. It reads the request from standard input, as the app
# gives it to curl, and fails if a token is in the arguments instead.
#
# Keys and tokens it accepts: Linear `lin_api_good`, GitHub `ghp_good` and `ghp_fixture`
# (what the fixture's `gh auth token` prints). The only repo GitHub knows is fixture/demo.
set -u

here=$(dirname "$(readlink -f "$0")")
root=$(cd "$here/.." && pwd)

case "$*" in
    *lin_api* | *ghp_*) echo "curl: a token is in the arguments" >&2; exit 2 ;;
esac

config=$(cat)
url=$(sed -n 's/^url = "\(.*\)"$/\1/p' <<< "$config" | head -1)
auth=$(sed -n 's/^header = "Authorization: \(.*\)"$/\1/p' <<< "$config" | head -1)
# Which requests were made, never with what they were made with.
[ -z "${XDG_STATE_HOME:-}" ] || printf '%s\n' "$url" >> "$XDG_STATE_HOME/fake-curl.log"

answer() {
    cat "$root/crates/$1/tests/fixtures/$2"
    printf '\n%s' "$3"
}

case "$url" in
    https://api.linear.app/graphql)
        if [ "$auth" = lin_api_good ]; then answer ar-linear viewer_and_teams.json 200; else answer ar-linear not_authenticated.json 401; fi
        ;;
    https://api.github.com/user)
        case "$auth" in
            "Bearer ghp_good" | "Bearer ghp_fixture") answer ar-github user.json 200 ;;
            *) answer ar-github bad_credentials.json 401 ;;
        esac
        ;;
    https://api.github.com/repos/fixture/demo) answer ar-github user.json 200 ;;
    https://api.github.com/repos/*) answer ar-github not_found.json 404 ;;
    *) echo "curl: (6) Could not resolve host" >&2; exit 6 ;;
esac
