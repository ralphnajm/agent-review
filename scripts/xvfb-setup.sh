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
command -v dnf > /dev/null || { echo "Install Xvfb (xorg-x11-server-Xvfb or xvfb), or run on Fedora for dnf" >&2; exit 1; }
mkdir -p "$dir/root"
echo "Downloading Xvfb into $dir" >&2
dnf download -q --destdir "$dir" xorg-x11-server-Xvfb xorg-x11-server-common libXfont2 libfontenc \
    libXdmcp libxkbfile xkbcomp
for rpm in "$dir"/*.rpm; do
    (cd "$dir/root" && rpm2cpio "$rpm" | cpio -idm --quiet)
done
[ -x "$dir/root/usr/bin/Xvfb" ] || { echo "Xvfb didn't unpack under $dir/root" >&2; exit 1; }
