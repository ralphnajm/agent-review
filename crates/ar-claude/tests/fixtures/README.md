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
| `usage.jsonl` | The answer to `get_usage` (with `skip_behaviors`), as the usage probe asks it in a session of its own |
| `usage-resets.jsonl` | `usage.jsonl` with banked limit resets (`cedar_ember`). Not recorded: the account had none, so the grants are written from the schema in 2.1.332's binary |
| `limit.jsonl` | A turn the plan's limit refused: `rate_limit_event` rejected, the API error message (`api_error: usage_limit_reached`) and the error result. Not recorded: a limit can't be reached on demand, so it's written from the stream-json schema in 2.1.332's binary, with the shapes of the recorded `rate_limit_event`s and of `error.jsonl` |
| `spend-limit.jsonl` | The same refused by a Team member's own spend limit once the 5-hour window is used up (`overageDisabledReason: org_spend_cap_reached`, which Claude Code calls the "individual spend limit"). Written like `limit.jsonl`, with the message 2.1.335 wrote on a real refusal |

Every session's turns write `rate_limit_event`s too (`reply.jsonl` has one): the
5-hour and weekly windows as fractions, and the status of the one that limits.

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
# usage.jsonl: initialize, then {"type":"control_request","request_id":"usage","request":{"subtype":"get_usage","skip_behaviors":true}};
# keep only the answer to "usage" (the answer to initialize names the account)
rm -rf "$CLAUDE_CONFIG_DIR"
python3 $F/scrub.py /tmp/reply.jsonl $F/<version>/reply.jsonl /tmp/ar-demo   # and so on for each
```

`demo.sh` makes the project with a command (`/greet`), a skill (`tidy`), a
subagent (`reviewer`) and an MCP server (`demo`, `echo_mcp.py`). `scrub.py`
keeps Claude Code's built-ins and those, and two of your account's claude.ai
connectors under made-up names. Recording runs real sessions, so it uses a
little of your plan. Check the scrubbed files for anything personal before
committing them.
