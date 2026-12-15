#!/bin/bash
# A stand-in for curl in the UI checks (AR_TEST_CURL or AR_TEST_UPDATES_CURL
# in debug builds). Answers Linear, GitHub and release checks from fixtures,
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
# Updates use independent fixtures and stay out of the integration request log.
case "$url" in
    https://api.github.com/repos/*/releases* | https://downloads.claude.ai/claude-code-releases/* | https://registry.npmjs.org/@openai%2Fcodex/latest)
        key=${url##*/}
        case "$url" in
            https://api.github.com/*) key=hub ;;
            https://registry.npmjs.org/*) key=codex ;;
            *) key="claude-$key" ;;
        esac
        fixture="${XDG_STATE_HOME:-}/updates/$key"
        if [ -n "${XDG_STATE_HOME:-}" ] && [ -f "$fixture" ]; then
            cat "$fixture"
            printf '\n200'
        else
            # Expected offline for cases that aren't exercising updates.
            exit 6
        fi
        exit
        ;;
esac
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
        IssueUpdate | CommentCreate | CommentUpdate | FindComment | IssueCreate | FindIssue | IssueArchive | IssueUnarchive \
            | ProjectCreate | FindProject | ProjectEdit | ProjectDelete | ProjectUnarchive | ProjectUpdatePost | FindProjectUpdate \
            | ProjectUpdateEdit | ProjectUpdateArchive | ProjectUpdateUnarchive)
            local mode
            mode=$(cat "$XDG_STATE_HOME/linear-send-mode" 2>/dev/null || true)
            python3 "$root/scripts/fake-linear-mutation.py" "$op" "$mode" "$XDG_STATE_HOME"                 "$root/crates/ar-linear/tests/fixtures" <<< "$config"
            ;;
        Workspace) answer ar-linear viewer_and_teams.json 200 ;;
        Reference) answer ar-linear reference.json 200 ;;
        States) answer ar-linear states.json 200 ;;
        ProjectStatuses) answer ar-linear project_statuses.json 200 ;;
        # The projects: the import is two pages (cursor-p1 is the second), the changes none
        # until Linear says `updated` (Website relaunch renamed, a new update on it).
        Projects) if grep -q cursor-p1 <<< "$config"; then answer ar-linear projects_page2.json 200; else answer ar-linear projects_page1.json 200; fi ;;
        ChangedProjects) if [ "$stage" = updated ]; then answer ar-linear projects_updated.json 200; else answer ar-linear projects_empty.json 200; fi ;;
        ProjectsById) answer ar-linear projects_by_id.json 200 ;;
        ProjectUpdates) if grep -q proj-1 <<< "$config"; then answer ar-linear project_updates.json 200; else answer ar-linear project_updates_empty.json 200; fi ;;
        ChangedProjectUpdates) if [ "$stage" = updated ]; then answer ar-linear project_updates_updated.json 200; else answer ar-linear project_updates_empty.json 200; fi ;;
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

# What is sent to pull request 17 (queries and mutations by name): scripts/fake-github-push.py keeps
# what was sent, so that a later read of the pull request shows it.
github_push() {
    local state="${XDG_STATE_HOME:-}"
    [ "$auth" = "Bearer ghp_good" ] || [ "$auth" = "Bearer ghp_fixture" ] || { answer ar-github bad_credentials.json 401; return; }
    printf '%s' "$config" | python3 "$root/scripts/fake-github-push.py" "$state" "$root" || exit 2
    printf '\n200'
}

# Pull fixtures use only commits made inside this check's private Git repository.
github_pull() {
    local state="${XDG_STATE_HOME:-}"
    local stage=""
    [ -z "$state" ] || stage=$(cat "$state/github-stage" 2>/dev/null || true)
    local fixture="pulls" etag=initial
    case "$stage" in
        "") fixture=""; etag=empty ;;
        updated) fixture=pulls_updated; etag=updated ;;
    esac
    local headers=""
    local body=${config//\\/}
    if [[ "$url" == */pulls\?* ]]; then
        [[ "$url" == *'per_page=10&'* ]] || { echo "fake-curl: expected a small GitHub page" >&2; exit 2; }
        case "$url" in
            *'&page=1') ;;
            *'&page=2') fixture=pulls_page_2; etag=page2 ;;
            *) echo "fake-curl: unexpected GitHub page" >&2; exit 2 ;;
        esac
        local link=""
        if [ -n "$stage" ] && [[ "$url" == *'&page=1' ]]; then
            link=',"link":["<https://api.github.com/repos/fixture/demo/pulls?per_page=10&page=2>; rel=\"next\""]'
        fi
        headers=$(printf '{"etag":[%s%s%s]%s}' '"\"' "$etag" '\""' "$link")
        if [[ "$body" == *"If-None-Match: \"$etag\""* ]]; then
            printf '\nheaders:%s\n304' "$headers"
            [ -z "$state" ] || printf '%s\n' 304 >> "$state/fake-github.ops"
            return
        fi
        [ -z "$state" ] || printf 'page %s\n' "${url##*=}" >> "$state/fake-github.ops"
    else
        local number
        local number_pattern='"number":([0-9]+)'
        [[ "$body" =~ $number_pattern ]] || exit 2
        number=${BASH_REMATCH[1]}
        if [ "$number" = 18 ] && [ -f "$state/github-limit-once" ]; then
            rm "$state/github-limit-once"
            printf 'limited 18 %s\n' "$(date +%s%N)" >> "$state/fake-github.ops"
            answer ar-github secondary_limit.json 403 '{"retry-after":["2"],"x-ratelimit-remaining":["4800"]}'
            return
        fi
        if [ "$number" = 18 ]; then
            printf 'read 18 %s\n' "$(date +%s%N)" >> "$state/fake-github.ops"
        fi
        case "$number" in
            17) if [ "$stage" = updated ]; then fixture=pull_17_updated; else fixture=pull_17; fi ;;
            18|19) fixture="pull_$number" ;;
            *) echo "fake-curl: unexpected pull request" >&2; exit 2 ;;
        esac
        [ -z "$state" ] || printf '%s\n' "$number" >> "$state/fake-github.ops"
    fi
    if [ -z "$fixture" ]; then
        printf '[]'
    else
        local head base
        read -r head base < "$state/github-commits"
        # What was sent to it is part of what it shows.
        if [ "${number:-}" = 17 ] && [ -f "$state/github-push.json" ]; then
            python3 "$root/scripts/fake-github-push.py" "$state" "$root" pull "$fixture.json" |
                sed -e "s/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/$head/g" -e "s/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/$base/g"
        else
            sed -e "s/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/$head/g" \
                -e "s/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/$base/g" "$root/crates/ar-github/tests/fixtures/$fixture.json"
        fi
    fi
    [ -z "$headers" ] || printf '\nheaders:%s' "$headers"
    printf '\n200'
}

if [[ "$url" == https://api.github.com/* ]] && [ -n "${XDG_STATE_HOME:-}" ]; then
    date +%s%N >> "$XDG_STATE_HOME/fake-github.times"
fi

case "$url" in
    https://api.linear.app/graphql) linear ;;
    https://api.github.com/user)
        case "$auth" in
            "Bearer ghp_good" | "Bearer ghp_fixture") answer ar-github user.json 200 ;;
            *) answer ar-github bad_credentials.json 401 ;;
        esac
        ;;
    https://api.github.com/graphql)
        # A read of a pull request is named PullRequest (or ReviewNodes, to see which still exist).
        case "$config" in
            *'operationName\":\"PullRequest\"'* | *'operationName\":\"ReviewNodes\"'*) github_pull ;;
            *) github_push ;;
        esac
        ;;
    https://api.github.com/repos/fixture/demo/pulls\?*) github_pull ;;
    https://api.github.com/repos/fixture/demo) answer ar-github user.json 200 ;;
    https://api.github.com/repos/*) answer ar-github not_found.json 404 ;;
    *) echo "curl: (6) Could not resolve host" >&2; exit 6 ;;
esac
