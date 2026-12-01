# Claude Code fixtures

Real `claude -p` stream-json sessions, one folder per Claude Code version, with
personal data removed. `tests/fixtures.rs` decodes them.

| File | Session |
|---|---|
| `reply.jsonl` | A one-word reply, with the full `init` (commands, skills, subagents, MCP servers) and the answer to `initialize` |
| `tool.jsonl` | A Bash call that asks for permission |
| `error.jsonl` | An unknown model |
| `thinking.jsonl` | A reply with thinking (Opus, high effort) |
| `subagent.jsonl` | A foreground subagent, with its own messages and task events |
| `compact.jsonl` | A reply, then `/compact` |
| `mcp-edit.jsonl` | A call to the demo MCP server's tool, then an Edit |
| `question.jsonl` | An AskUserQuestion, answered with its first option the way Agent Hub answers |

To record a new version, use a Claude Code config of its own, so your own
skills, plugins and MCP servers stay out, in a demo project at a neutral path:

```sh
export CLAUDE_CONFIG_DIR=/tmp/ar-demo-config
mkdir -p "$CLAUDE_CONFIG_DIR" && cp ~/.claude/.credentials.json "$CLAUDE_CONFIG_DIR/"
./demo.sh /tmp/ar-demo && cd /tmp/ar-demo
F=<this folder>
python3 $F/record.py /tmp/reply.jsonl "Reply with just: OK" -- --model haiku
python3 $F/record.py /tmp/tool.jsonl "Use the Bash tool to run: echo hi > /tmp/ar-fixture-probe.txt ; then reply with the word DONE." -- --model haiku
python3 $F/record.py /tmp/error.jsonl "hi" -- --model claude-nonexistent-9
python3 $F/record.py /tmp/thinking.jsonl "Think it through carefully: is 2147483647 prime? Answer yes or no." -- --model opus --effort high
python3 $F/record.py /tmp/subagent.jsonl "Use the Agent tool with the general-purpose subagent, in the foreground, to count the lines in notes.txt. Then reply with just the number." -- --model haiku
python3 $F/record.py /tmp/compact.jsonl "Remember the word kiwi. Reply with just OK." "/compact" -- --model haiku
python3 $F/record.py /tmp/question.jsonl "Use the AskUserQuestion tool once to ask me which color I prefer, with the options red and blue. Then reply with just the color I picked." -- --model haiku
python3 $F/record.py /tmp/mcp-edit.jsonl "Call the echo tool of the demo MCP server with the text hi. Then use the Edit tool to change world to there in notes.txt. Then reply with just DONE." -- --model haiku
rm -rf "$CLAUDE_CONFIG_DIR"
python3 $F/scrub.py /tmp/reply.jsonl $F/<version>/reply.jsonl /tmp/ar-demo   # and so on for each
```

`demo.sh` makes the project with a command (`/greet`), a skill (`tidy`), a
subagent (`reviewer`) and an MCP server (`demo`, `echo_mcp.py`). `scrub.py`
keeps Claude Code's built-ins and those, and two of your account's claude.ai
connectors under made-up names. Recording runs real sessions, so it uses a
little of your plan. Check the scrubbed files for anything personal before
committing them.
