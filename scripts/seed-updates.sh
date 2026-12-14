#!/bin/bash
# Fake releases and updaters in the check-ui fixture's home.
set -euo pipefail

claude_versions="$HOME/.local/share/claude/versions"
node_prefix="$HOME/.nvm/versions/node/v24.0.0"
codex_package="$node_prefix/lib/node_modules/@openai/codex/bin"
updates="$XDG/state/updates"
mkdir -p "$updates" "$HOME/.local/bin" "$HOME/.claude" "$claude_versions" "$node_prefix/bin" "$codex_package"

printf '%s\n' '{"autoUpdatesChannel":"stable"}' >"$HOME/.claude/settings.json"
printf '%s\n' "$ROOT/scripts/fake-claude.py" >"$updates/claude-fixture"
printf '%s\n' 0.110.0 >"$updates/codex-installed"
cat >"$claude_versions/2.1.88" <<'CLAUDE'
#!/bin/bash
set -euo pipefail
state="$XDG_STATE_HOME/updates"
case ${1:-} in
    --version)
        printf '%s (Claude Code)\n' "$(basename "$(readlink -f "$0")")"
        ;;
    update)
        touch "$state/claude-started"
        # Keep the button loading until the step can see it.
        for _ in {1..300}; do
            [ ! -f "$state/allow-claude" ] || break
            sleep 0.1
        done
        [ -f "$state/allow-claude" ]
        cp "$0" "$HOME/.local/share/claude/versions/2.1.90"
        ln -sfn ../share/claude/versions/2.1.90 "$HOME/.local/bin/claude"
        ;;
    *) exec "$(cat "$state/claude-fixture")" "$@" ;;
esac
CLAUDE

cat >"$codex_package/codex.js" <<'CODEX'
#!/bin/sh
[ "$1" = --version ] || exit 1
printf 'codex-cli %s\n' "$(cat "$XDG_STATE_HOME/updates/codex-installed")"
CODEX

cat >"$node_prefix/bin/npm" <<'NPM'
#!/bin/sh
set -eu
bin=$(dirname "$0")
[ "$*" = 'install -g @openai/codex@latest' ]
[ "$(command -v node)" = "$bin/node" ]
[ "$npm_config_prefix" = "${bin%/bin}" ]
state="$XDG_STATE_HOME/updates"
if [ ! -f "$state/allow-npm" ]; then
    echo "The fake npm registry is unavailable" >&2
    exit 1
fi
printf '%s\n' 0.111.0 >"$state/codex-installed"
NPM
printf '#!/bin/sh\nexit 1\n' >"$node_prefix/bin/node"
chmod +x "$claude_versions/2.1.88" "$codex_package/codex.js" "$node_prefix/bin/"{node,npm}
ln -s ../share/claude/versions/2.1.88 "$HOME/.local/bin/claude"
ln -s ../lib/node_modules/@openai/codex/bin/codex.js "$node_prefix/bin/codex"

python3 - "$XDG/config/agent-hub/settings.json" "$node_prefix" "$updates" "${1:-available}" <<'PYTHON'
import json
import os
import pathlib
import sys

settings, node_prefix, updates, mode = sys.argv[1:]
file = pathlib.Path(settings)
data = json.loads(file.read_text())
# The fixture's active Claude handles usage and sessions. The separately
# installed fake Codex is discoverable even while Codex is disabled in Agent Hub.
data["channel"] = "prerelease"
data["agent_defaults"]["claude"]["path"] = os.path.join(os.environ["HOME"], ".local", "bin", "claude")
data["agent_defaults"]["codex"] = {"path": os.path.join(node_prefix, "bin", "codex")}
file.write_text(json.dumps(data))

updates = pathlib.Path(updates)
offers = mode == "available"
(updates / "claude-stable").write_text("2.1.90" if offers else "2.1.88")
(updates / "claude-latest").write_text("9.0.0")
(updates / "codex").write_text(json.dumps({"version": "0.111.0" if offers else "0.110.0"}))
release = {
    "tag_name": "v9.0.0-alpha.1", "prerelease": True,
    "assets": [{"name": "AgentHub-9.0.0-alpha.1-x86_64.AppImage", "digest": "sha256:" + "0" * 64}],
}
(updates / "hub").write_text(json.dumps([release] if offers else []))
PYTHON
