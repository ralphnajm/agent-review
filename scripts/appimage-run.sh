#!/bin/sh
set -eu
exec "${APPDIR:-$(dirname "$0")}/usr/bin/agent-hub" "$@"
