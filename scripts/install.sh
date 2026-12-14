#!/bin/bash
# Install the published AppImage and its desktop launcher for the current user.
set -euo pipefail

fail() {
    echo "agent-hub: $*" >&2
    exit 1
}

main() {
    local endpoint=releases/latest
    if [[ ${1:-} == --prerelease ]]; then
        endpoint='releases?per_page=30'
        shift
    fi
    local repo=${1:-}
    if [[ $# == 0 && -f ${BASH_SOURCE[0]:-} ]]; then
        repo=$(sed -n 's/^repository = "\(.*\)"$/\1/p' "$(dirname "${BASH_SOURCE[0]}")/../Cargo.toml")
    fi
    local api
    if [[ $repo =~ ^https://github\.com/[a-zA-Z0-9._-]+/[a-zA-Z0-9._-]+$ ]]; then
        api="https://api.github.com/repos/${repo#https://github.com/}"
    elif [[ $repo =~ ^https://api\.github\.com/repositories/[0-9]+$ ]]; then
        api=$repo
    else
        fail "Usage: install.sh [--prerelease] [GITHUB_REPOSITORY_URL]"
    fi
    [[ $# -le 1 ]] || fail "Usage: install.sh [--prerelease] [GITHUB_REPOSITORY_URL]"
    [[ $(uname -sm) == 'Linux x86_64' ]] || fail "The AppImage is built for x86-64 Linux"
    for tool in curl python3 sha256sum; do
        command -v "$tool" >/dev/null || fail "Installation needs $tool"
    done

    local asset url digest image
    stage=$(mktemp -d)
    trap 'rm -rf -- "$stage"' EXIT
    trap 'exit 1' INT TERM
    asset=$(curl -fsSL --connect-timeout 10 --max-time 30 "$api/$endpoint" |
        python3 -c '
import json, sys

data = json.load(sys.stdin)
for release in data if isinstance(data, list) else [data]:
    if release.get("draft"):
        continue
    for asset in release.get("assets", []):
        if asset["name"].endswith("-x86_64.AppImage") and asset.get("digest"):
            print(asset["browser_download_url"], asset["digest"].removeprefix("sha256:"))
            sys.exit(0)
sys.exit(1)
') || fail "Could not find a release with a verified AppImage"
    read -r url digest <<<"$asset"
    [[ $url == https://github.com/*/releases/download/*/*.AppImage && $digest =~ ^[0-9a-f]{64}$ ]] ||
        fail "Invalid AppImage asset"
    image="$stage/AgentHub.AppImage"
    curl -fL --proto '=https' --proto-redir '=https' --connect-timeout 10 --max-time 300 -o "$image" "$url"
    checksum=$(sha256sum <"$image")
    [[ ${checksum%% *} == "$digest" ]] || fail "The AppImage checksum did not match"
    chmod 755 "$image"

    # The desktop entry, icons and local installer travel with the AppImage.
    (cd "$stage" && "$image" --appimage-extract >/dev/null)
    local resources="$stage/squashfs-root/usr/share"
    "$resources/agent-hub/install-appimage.sh" install "$image" "$resources"
    printf 'Agent Hub is installed in %s/Applications. Open it from your apps.\n' "$HOME"
}

main "$@"
