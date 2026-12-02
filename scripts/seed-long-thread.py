#!/usr/bin/env python3
"""Seeds a long thread for the UI checks, as Agent Hub kept threads before the
data layer (so the app imports it as it starts):

    seed-long-thread.py XDG PROJECT ID COUNT

writes XDG/data/agent-hub/threads/<project hash>/{index.json, ID.jsonl} with
COUNT items: a first message "the first of them all", then replies and tool calls.
"""

import json
import os
import sys

xdg, project, thread, count = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
key = 0xCBF29CE484222325
for byte in os.fsencode(project):
    key = ((key ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
folder = os.path.join(xdg, "data", "agent-hub", "threads", f"{key:016x}")
os.makedirs(folder, exist_ok=True)
meta = {"id": thread, "agent": "claude", "title": "the first of them all", "created": 1796000000,
        "updated": 1796000000, "state": "idle"}
with open(os.path.join(folder, "index.json"), "w", encoding="utf-8") as index:
    json.dump({"version": 1, "threads": [meta]}, index)
with open(os.path.join(folder, f"{thread}.jsonl"), "w", encoding="utf-8") as log:
    log.write('{"version":1}\n')
    for n in range(count):
        if n == 0:
            item = {"type": "user", "text": "the first of them all", "attachments": []}
        elif n % 2:
            item = {"type": "agent", "text": f"Reply {n}: " + "a line of text. " * 12}
        else:
            item = {"type": "tool", "id": f"call-{n}", "name": "Bash", "kind": "run", "summary": "cargo test",
                    "status": "done", "output": "ok\n" * 5}
        log.write(json.dumps({"item": n, "value": item}) + "\n")
