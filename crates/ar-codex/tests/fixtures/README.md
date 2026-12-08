# Codex fixtures

Real `codex app-server` sessions, one folder per Codex version, cut down to the
server's lines the decoder reads, with personal data removed. `tests/fixtures.rs`
replays them through the adapter.

| File | Session |
|---|---|
| `reply.jsonl` | A one-word reply, with the models and the token usage |
| `turn.jsonl` | Commands, an edit and Agent Hub's own `set_plan`, recorded from the app (`AGENT_HUB_TRACE=1`) |
| `approval.jsonl` | A command Codex asks about, with its proposed rule |
| `edit.jsonl` | A file change Codex asks about |
| `interrupt.jsonl` | A turn interrupted during a command |
| `resume.jsonl` | A thread resumed in a new server, asked about its first message |
| `mcp.jsonl` | A call to a session's own MCP server (`echo_mcp.py`, from the Claude fixtures) |
| `limit.jsonl` | A turn the plan's limit refused (`codexErrorInfo: usageLimitExceeded`), after an `account/rateLimits/updated` of another limit; cut from a `reply` recording made while the account was limited |
| `rate-limits.jsonl` | The answers the usage probe reads: `initialize`, then `account/rateLimits/read` (`scrub.py … --usage`, from the same recording) |
| `rate-limit-resets.jsonl` | `initialize`, then `account/rateLimits/read` of an account with two banked limit resets (`rateLimitResetCredits`), the account and credit ids replaced |
| `reset-consume.jsonl` | `rate-limit-resets.jsonl`, then the answer to `account/rateLimitResetCredit/consume`. Not recorded, since that spends a reset: the answer is written from 0.172.0's `generate-json-schema --experimental` |
| `capabilities.jsonl` | A thread's skills and MCP servers (`skills/list`, `mcpServerStatus/list`), recorded from the app; only the project's and Codex's own skills and Agent Hub's server are kept |

To record, from a scratch git repository (Codex signed in; it only reads `~/.codex`):

```sh
F=<this folder>
python3 $F/record.py /tmp/reply.jsonl reply "$PWD"       # likewise approval, edit, interrupt, mcp
python3 $F/record.py /tmp/resume.jsonl resume "$PWD" <the reply's thread id>
python3 $F/scrub.py /tmp/reply.jsonl $F/<version>/reply.jsonl "$PWD"   # and so on for each
python3 $F/scrub.py /tmp/reply.jsonl $F/<version>/rate-limits.jsonl "$PWD" --usage
```

An app trace (`$XDG_STATE_HOME/agent-hub/traces/*.jsonl`) scrubs the same way.
`scrub.py` keeps only the messages and fields the decoder reads and renumbers the
app's requests to the adapter's order. Check the result for anything personal before
committing it; never commit a recording itself.
