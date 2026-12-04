#!/usr/bin/env python3
"""Seeds a thread for the UI checks, as Agent Hub kept threads before the data
layer (so the app imports it as it starts):

    seed-thread.py XDG PROJECT ID TITLE [WORKSPACE] [STATE] [REPLY]

writes XDG/data/agent-hub/threads/<project hash>/{index.json, ID.jsonl}: the
thread (working in WORKSPACE when given, in STATE, idle by default) with its
first message and a reply (REPLY, markdown, when given).
"""

import json
import os
import sys

xdg, project, thread, title = sys.argv[1:5]
workspace = sys.argv[5] if len(sys.argv) > 5 and sys.argv[5] else None
state = sys.argv[6] if len(sys.argv) > 6 and sys.argv[6] else "idle"
reply = sys.argv[7] if len(sys.argv) > 7 else f"OK: {title}"
key = 0xCBF29CE484222325
for byte in os.fsencode(project):
    key = ((key ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
folder = os.path.join(xdg, "data", "agent-hub", "threads", f"{key:016x}")
os.makedirs(folder, exist_ok=True)
meta = {"id": thread, "agent": "claude", "title": title, "created": 1796000000, "updated": 1796000000,
        "state": state, "workspace": workspace}
if state == "done":
    meta["finished_at"] = 1796000000
with open(os.path.join(folder, "index.json"), "w", encoding="utf-8") as index:
    json.dump({"version": 1, "threads": [meta]}, index)
items = [{"type": "user", "text": title, "attachments": []}, {"type": "agent", "text": reply}]
with open(os.path.join(folder, f"{thread}.jsonl"), "w", encoding="utf-8") as log:
    log.write('{"version":1}\n')
    for n, item in enumerate(items):
        log.write(json.dumps({"item": n, "value": item}) + "\n")
