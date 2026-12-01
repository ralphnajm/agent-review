# Claude Code fixtures

Real `claude -p` stream-json sessions, one folder per Claude Code version, with
personal data removed. `tests/fixtures.rs` decodes them.

To record a new version, from a scratch git repository:

```sh
python3 record.py /tmp/reply.jsonl "Reply with just: OK"
python3 record.py /tmp/tool.jsonl "Use the Bash tool to run: echo hi > /tmp/ar-fixture-probe.txt ; then reply with the word DONE."
python3 record.py /tmp/error.jsonl "hi" --model claude-nonexistent-9
python3 scrub.py /tmp/reply.jsonl <version>/reply.jsonl "$PWD"   # and so on for each
```

Recording runs real sessions, so it uses a little of your plan. Check the
scrubbed files for anything personal before committing them.
