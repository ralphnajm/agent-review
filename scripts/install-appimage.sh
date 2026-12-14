#!/bin/bash
set -euo pipefail

action=$1
app_id=io.github.ralphnajm.AgentHub
applications="${HOME:?}/Applications"
image="$applications/AgentHub.AppImage"
previous="$applications/AgentHub.previous.AppImage"
data="${XDG_DATA_HOME:-$HOME/.local/share}"
desktop="$data/applications/$app_id.desktop"
icons="$data/icons/hicolor"
icon="scalable/apps/$app_id.svg"
symbolic="symbolic/apps/$app_id-symbolic.svg"

# Serialise updates without leaving a lock file behind.
if [[ $action == install ]]; then
    mkdir -p -- "$applications"
fi
if [[ -d $applications ]]; then
    exec 9<"$applications"
    flock 9
fi

case "$action" in
    install)
        artifact=$2
        if [[ ! -x $artifact ]]; then
            echo "Missing executable $artifact. Run make appimage first." >&2
            exit 1
        fi

        stage=$(mktemp -d "$applications/.AgentHub.XXXXXX")
        trap 'rm -rf -- "$stage"' EXIT
        install -m755 -- "$artifact" "$stage/AgentHub.AppImage"
        if [[ -f $image ]]; then
            cp --reflink=auto --preserve=mode,timestamps -- "$image" "$stage/AgentHub.previous.AppImage"
            mv -fT -- "$stage/AgentHub.previous.AppImage" "$previous"
        fi
        # A running image keeps its open file and mount. New launches open the new inode.
        mv -fT -- "$stage/AgentHub.AppImage" "$image"

        resources=${3:-$(cd "$(dirname "$0")/../data" && pwd)}
        desktop_source="$resources/$app_id.desktop"
        if [[ -d $resources/applications ]]; then
            desktop_source="$resources/applications/$app_id.desktop"
        fi
        install -Dm644 -- "$resources/icons/hicolor/$icon" "$icons/$icon"
        install -Dm644 -- "$resources/icons/hicolor/$symbolic" "$icons/$symbolic"
        mkdir -p -- "$data/applications"

        # % is a desktop field code. Quote paths containing spaces or shell characters,
        # escaping for the Exec grammar and then for the desktop value grammar.
        exec_path=${image//%/%%}
        if [[ $exec_path == *[!a-zA-Z0-9_./%+-]* ]]; then
            exec_path=${exec_path//\\/\\\\}
            exec_path=${exec_path//\"/\\\"}
            exec_path=${exec_path//\$/\\\$}
            exec_path=${exec_path//\`/\\\`}
            exec_path="\"${exec_path//\\/\\\\}\""
        fi
        icon_path="$icons/$icon"
        icon_path=${icon_path//\\/\\\\}
        while IFS= read -r line; do
            case "$line" in
                Exec=*) printf 'Exec=%s %%U\n' "$exec_path" ;;
                Icon=*) printf 'Icon=%s\n' "$icon_path" ;;
                *) printf '%s\n' "$line" ;;
            esac
        done <"$desktop_source" >"$stage/$app_id.desktop"
        install -m644 -- "$stage/$app_id.desktop" "$desktop"
        ;;
    uninstall)
        rm -f -- "$image" "$previous" "$desktop" "$icons/$icon" "$icons/$symbolic"
        ;;
    *)
        echo "Usage: $0 install APPIMAGE | uninstall" >&2
        exit 1
        ;;
esac

if [[ -d $data/applications ]] && command -v update-desktop-database >/dev/null; then
    update-desktop-database -q "$data/applications"
fi
if [[ -d $icons ]] && command -v gtk-update-icon-cache >/dev/null; then
    gtk-update-icon-cache -qtf "$icons"
fi
