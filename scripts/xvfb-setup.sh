#!/bin/bash
# Unpacks Xvfb (an X server in memory that takes XTest input, which mutter's
# Xwayland doesn't) under target/headless/xvfb/root, from Fedora's packages,
# for scripts/screenshot.sh with INPUT. Nothing is installed on the system.
# A system Xvfb on PATH is used instead when there is one.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
dir=${XVFB_DIR:-${CARGO_TARGET_DIR:-$root/target}/headless/xvfb}
if command -v Xvfb > /dev/null || [ -x "$dir/root/usr/bin/Xvfb" ]; then
    exit 0
fi
# Different suites and screenshots can share this dependency cache.
mkdir -p "$dir"
exec 9>"$dir/.setup.lock"
flock 9
[ ! -x "$dir/root/usr/bin/Xvfb" ] || exit 0
command -v dnf > /dev/null || { echo "Install Xvfb (xorg-x11-server-Xvfb or xvfb), or run on Fedora for dnf" >&2; exit 1; }
staging=$(mktemp -d "$dir/unpack.XXXXXX")
trap 'rm -rf "$staging"' EXIT
echo "Downloading Xvfb into $dir" >&2
dnf download -q --destdir "$dir" xorg-x11-server-Xvfb xorg-x11-server-common libXfont2 libfontenc \
    libXdmcp libxkbfile xkbcomp
for rpm in "$dir"/*.rpm; do
    (cd "$staging" && rpm2cpio "$rpm" | cpio -idm --quiet)
done
[ -x "$staging/usr/bin/Xvfb" ] || { echo "Xvfb didn't unpack under $dir/root" >&2; exit 1; }
rm -rf "$dir/root"
mv "$staging" "$dir/root"
