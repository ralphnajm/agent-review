#!/bin/bash
set -euo pipefail

cargo=$1 output=$2
cd "$(dirname "$0")/.."
output="$PWD/$output"
app_id=io.github.ralphnajm.AgentHub

if [[ $(uname -sm) != 'Linux x86_64' || -e /run/.toolboxenv ]]; then
    echo "Run make appimage on the x86-64 Linux host, outside any container, so it can check the host's runtime libraries." >&2
    exit 1
fi

mkdir -p target/appimage-tools
cache="$PWD/target/appimage-tools"
stage=$(mktemp -d "$PWD/target/.appimage.XXXXXX")
trap 'rm -rf -- "$stage"' EXIT

download() {
    local file=$1 sha=$2 url=$3
    if [[ ! -f $cache/$file ]]; then
        curl --fail --silent --show-error --location --retry 2 --proto '=https' --proto-redir '=https' \
            --output "$stage/$file" "$url"
        printf '%s  %s\n' "$sha" "$stage/$file" | sha256sum --check
        mv -fT -- "$stage/$file" "$cache/$file"
    else
        printf '%s  %s\n' "$sha" "$cache/$file" | sha256sum --check
    fi
}

# Pin the tool and the runtime it prepends so it never downloads a mutable default.
packager=appimagetool-1.9.1-x86_64.AppImage
runtime=runtime-20251108-x86_64
download "$packager" ed4ce84f0d9caff66f50bcca6ff6f35aae54ce8135408b3fa33abfc3cb384eb0 \
    https://github.com/AppImage/appimagetool/releases/download/1.9.1/appimagetool-x86_64.AppImage
download "$runtime" 2fca8b443c92510f1483a883f60061ad09b46b978b2631c807cd873a47ec260d \
    https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64
chmod +x "$cache/$packager"

build_env=(env -u DISPLAY -u WAYLAND_DISPLAY -u CARGO_TARGET_DIR -u LD_LIBRARY_PATH -u LD_PRELOAD)
# RPATH also resolves indirect dependencies in usr/lib. Keep the environment clean for
# gh and the agent CLIs, which run as host programs with their own libraries.
"${build_env[@]}" "$cargo" rustc --release --locked --bin agent-hub -- \
    '-Clink-arg=-Wl,--disable-new-dtags,-rpath,$ORIGIN/../lib'

appdir="$stage/AgentHub.AppDir"
bin="$appdir/usr/bin/agent-hub"
install -Dm755 target/release/agent-hub "$bin"
install -Dm644 "data/$app_id.desktop" "$appdir/$app_id.desktop"
install -Dm644 "data/$app_id.desktop" "$appdir/usr/share/applications/$app_id.desktop"
install -Dm644 "data/$app_id.metainfo.xml" "$appdir/usr/share/metainfo/$app_id.metainfo.xml"
install -Dm644 "data/icons/hicolor/scalable/apps/$app_id.svg" "$appdir/usr/share/icons/hicolor/scalable/apps/$app_id.svg"
install -Dm644 "data/icons/hicolor/symbolic/apps/$app_id-symbolic.svg" "$appdir/usr/share/icons/hicolor/symbolic/apps/$app_id-symbolic.svg"
ln -s "usr/share/icons/hicolor/scalable/apps/$app_id.svg" "$appdir/$app_id.svg"
ln -s "$app_id.svg" "$appdir/.DirIcon"
install -Dm644 LICENSE "$appdir/usr/share/doc/agent-hub/LICENSE"
install -Dm644 THIRD-PARTY-NOTICES.md "$appdir/usr/share/doc/agent-hub/THIRD-PARTY-NOTICES.md"
install -Dm755 scripts/appimage-run.sh "$appdir/AppRun"
install -Dm755 scripts/install-appimage.sh "$appdir/usr/share/agent-hub/install-appimage.sh"

# ldd locates the source of each dependency, including indirect ones. Those outside
# the host's system library directory need to travel with the app.
deps=$("${build_env[@]}" ldd "$bin")
if [[ $deps == *'=> not found'* ]]; then
    printf 'Missing library:\n%s\n' "$deps" >&2
    exit 1
fi
while read -r soname path; do
    [[ -e /usr/lib64/$soname ]] && continue
    # Keep glibc, graphics loaders and graphics drivers on the host.
    case "$soname" in
        ld-linux*|libc.so.*|libdl.so.*|libm.so.*|libmvec.so.*|libpthread.so.*|libresolv.so.*|librt.so.*|\
        libthread_db.so.*|libutil.so.*|libanl.so.*|libnss_*.so.*|\
        libGL*.so.*|libEGL*.so.*|libGLES*.so.*|libvulkan*.so.*|libdrm*.so.*|libgbm.so.*) continue ;;
    esac
    echo "Bundling $soname"
    "${build_env[@]}" install -Dm755 "$path" "$appdir/usr/lib/$soname"
done < <(awk '$2 == "=>" && $3 ~ /^\// { print $1, $3 }' <<<"$deps")

# Resolve with the real host loader after staging, without shell overrides.
host_deps=$(env -u LD_LIBRARY_PATH -u LD_PRELOAD ldd "$bin")
printf '%s\n' "$host_deps"
if [[ $host_deps == *'not found'* ]]; then
    echo "The AppImage still has unresolved dependencies on this host." >&2
    exit 1
fi

ARCH=x86_64 "$cache/$packager" --appimage-extract-and-run --runtime-file "$cache/$runtime" \
    "$appdir" "$stage/AgentHub.AppImage"
mv -fT -- "$stage/AgentHub.AppImage" "$output"
echo "$output"
