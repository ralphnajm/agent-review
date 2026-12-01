#!/bin/bash
# Makes the demo project the fixtures are recorded in: a git repository with
# a command, a skill, a subagent and an MCP server of its own.
#   demo.sh <folder>
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$1"
cd "$1"
git init -q
printf 'hello\nworld\n' > notes.txt
mkdir -p .claude/commands .claude/skills/tidy .claude/agents
cat > .claude/commands/greet.md <<'MD'
---
description: Greets someone
argument-hint: <name>
---
Say hello to $ARGUMENTS.
MD
cat > .claude/skills/tidy/SKILL.md <<'MD'
---
name: tidy
description: Tidies a text file's whitespace.
---
Trim trailing whitespace in the file you're given.
MD
cat > .claude/agents/reviewer.md <<'MD'
---
name: reviewer
description: Reviews a change.
---
You review changes and reply with one sentence.
MD
cat > .mcp.json <<JSON
{"mcpServers": {"demo": {"command": "python3", "args": ["$here/echo_mcp.py"]}}}
JSON
echo '{"enableAllProjectMcpServers": true}' > .claude/settings.local.json
git add -A
git -c user.name=demo -c user.email=demo@example.com commit -qm demo
