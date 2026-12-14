#!/bin/sh
# Bundled with Agent Hub. The app supplies the checked release asset, its
# SHA-256 digest and its PID, then quits normally after the swap succeeds.
set -eu

fail() {
    echo "$*" >&2
    exit 1
}

main() {
    [ -n "${APPIMAGE:-}" ] && [ -f "$APPIMAGE" ] ||
        fail "This build is not running from an AppImage"
    [ "$#" -ge 3 ] || fail "Usage: update.sh URL SHA256 PID [APP ARGUMENTS...]"
    url=$1 digest=$2 pid=$3
    shift 3

    case $APPIMAGE in
        /*) ;;
        *) fail "Cannot locate the running AppImage" ;;
    esac
    case $url in
        https://github.com/*/releases/download/*/*.AppImage) ;;
        *) fail "Invalid AppImage download URL" ;;
    esac
    case $digest in
        '' | *[!0-9a-f]*) fail "Invalid AppImage checksum" ;;
    esac
    [ "${#digest}" -eq 64 ] || fail "Invalid AppImage checksum"
    case $pid in
        '' | 0 | *[!0-9]*) fail "Invalid Agent Hub process ID" ;;
    esac

    dir=${APPIMAGE%/*}
    previous="${APPIMAGE%.AppImage}.previous.AppImage"
    exec 9<"${dir:-/}"
    flock -w 15 9 || fail "Another AppImage installation is in progress"
    stage=$(mktemp -d -- "$dir/.AgentHub.XXXXXX") || fail "Cannot write next to the AppImage"
    trap 'rm -rf -- "$stage"' EXIT
    trap 'exit 1' INT TERM

    image="$stage/AgentHub.AppImage"
    curl -fsSL --proto '=https' --proto-redir '=https' --connect-timeout 10 --max-time 300 \
        -o "$image" "$url" || fail "Could not download the AppImage"
    checksum=$(sha256sum <"$image")
    [ "${checksum%% *}" = "$digest" ] || fail "The AppImage checksum did not match"
    chmod 755 -- "$image" || fail "Could not make the AppImage executable"
    cp --reflink=auto --preserve=mode,timestamps -- "$APPIMAGE" "$stage/previous" ||
        fail "Could not keep the previous AppImage"
    mv -fT -- "$stage/previous" "$previous" || fail "Could not save the previous AppImage"
    mv -fT -- "$image" "$APPIMAGE" || fail "Could not replace the AppImage"

    # Close the directory lock and all command pipes in the relauncher.
    (
        while kill -0 "$pid" 2>/dev/null; do sleep 0.2; done
        exec env -u APPIMAGE -u APPDIR -u OWD -u ARGV0 "$APPIMAGE" "$@"
    ) 9<&- </dev/null >/dev/null 2>&1 &
}

main "$@"
