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

# answer <crate> <fixture> <status> [<headers as JSON, as curl's %{header_json}>]
answer() {
    cat "$root/crates/$1/tests/fixtures/$2"
    [ -z "${4:-}" ] || printf '\nheaders:%s' "$4"
    printf '\n%s' "$3"
}

# Linear: the answer follows the operation named in the body. A step switches what Linear says
# by writing a word to $XDG_STATE_HOME/linear-stage: `updated` (WW-1 moved to QA, a new comment),
# `ratelimited`, or `limit-once` (the second page of the import is answered with HTTP 429 and
# Retry-After once, then all is as normal).
linear() {
    [ "$auth" = lin_api_good ] || { answer ar-linear not_authenticated.json 401; return; }
    local stage=""
    [ -z "${XDG_STATE_HOME:-}" ] || stage=$(cat "$XDG_STATE_HOME/linear-stage" 2>/dev/null || true)
    local op
    op=$(grep -o 'operationName\\":\\"[A-Za-z]*' <<< "$config" | head -1 | sed 's/.*"//')
    [ -z "${XDG_STATE_HOME:-}" ] || printf '%s\n' "$op" >> "$XDG_STATE_HOME/fake-curl.ops"
    # What was asked, for the tests that check it: the request without its headers (the key).
    [ -z "${XDG_STATE_HOME:-}" ] || { grep -v '^header' <<< "$config"; printf '\n--\n'; } >> "$XDG_STATE_HOME/fake-curl.bodies"
    if [ "$stage" = ratelimited ] && [ "$op" != Workspace ]; then answer ar-linear ratelimited.json 400; return; fi
    if [ "$stage" = limit-once ] && [ "$op" = Issues ] && grep -q cursor-1 <<< "$config" && [ ! -f "$XDG_STATE_HOME/linear-limited" ]; then
        : > "$XDG_STATE_HOME/linear-limited"
        answer ar-linear ratelimited.json 429 '{"retry-after":["1"],"x-ratelimit-requests-remaining":["0"]}'
        return
    fi
    # `partial`: the changed issues come with data and errors, the description null where it failed.
    if [ "$stage" = partial ] && [ "$op" = Issues ] && ! grep -q completedAt <<< "$config"; then
        answer ar-linear issues_partial_error.json 200
        return
    fi
    # `many-comments`: WW-1 has 35 comments, in two pages.
    if [ "$stage" = many-comments ] && [ "$op" = IssueComments ] && grep -q 'iss-1' <<< "$config"; then
        if grep -q comments-2 <<< "$config"; then answer ar-linear issue_comments_many_2.json 200; else answer ar-linear issue_comments_many_1.json 200; fi
        return
    fi
    case "$op" in
        IssueUpdate | CommentCreate | CommentUpdate | FindComment)
            local mode
            mode=$(cat "$XDG_STATE_HOME/linear-send-mode" 2>/dev/null || true)
            python3 "$root/scripts/fake-linear-mutation.py" "$op" "$mode" "$XDG_STATE_HOME"                 "$root/crates/ar-linear/tests/fixtures" <<< "$config"
            ;;
        Workspace) answer ar-linear viewer_and_teams.json 200 ;;
        Reference) answer ar-linear reference.json 200 ;;
        States) answer ar-linear states.json 200 ;;
        IssueComments)
            # The comments of WW-1, when it's one of the issues asked about.
            if ! grep -q 'iss-1' <<< "$config"; then answer ar-linear comments_empty.json 200
            elif [ "$stage" = updated ]; then answer ar-linear issue_comments_updated.json 200
            else answer ar-linear issue_comments.json 200; fi
            ;;
        IssuesById)
            if [ "$stage" = updated ]; then
                answer ar-linear issues_updated.json 200
            elif [ -f "$XDG_STATE_HOME/linear-title-sent" ]; then
                answer ar-linear issues_title_edited.json 200
            else
                answer ar-linear issues_by_id.json 200
            fi
            ;;
        Comments) if [ "$stage" = updated ]; then answer ar-linear comments.json 200; else answer ar-linear comments_empty.json 200; fi ;;
        Issues)
            if grep -q completedAt <<< "$config"; then
                # The import, a page at a time.
                if grep -q cursor-1 <<< "$config"; then answer ar-linear issues_page2.json 200; else answer ar-linear issues_page1.json 200; fi
            elif [ "$stage" = updated ]; then
                answer ar-linear issues_updated.json 200
            else
                answer ar-linear issues_empty.json 200
            fi
            ;;
        *) echo "fake-curl: no recorded answer for Linear's '$op'" >&2; exit 2 ;;
    esac
}

case "$url" in
    https://api.linear.app/graphql) linear ;;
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
