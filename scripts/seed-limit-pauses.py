#!/usr/bin/env python3
"""Prepare paused chats and a bot with a waiting notice for the UI reset check."""

import json
import os
from pathlib import Path
import time

data = Path(os.environ["XDG"], "data", "agent-hub")
project = Path(os.environ["PROJECT"])
bot_home = data / "bots" / "watcher"
(bot_home / "memory").mkdir(parents=True)
(bot_home / "bot.json").write_text(json.dumps({
    "version": 3, "id": "watcher", "name": "Watcher", "agent": "claude",
    "thread": "19d0000000a-1-0", "created": 0,
}))
(bot_home / "instructions.md").write_text("Watch.")
now = int(time.time())


def seed(home, threads):
    key = 0xCBF29CE484222325
    for byte in os.fsencode(home):
        key = ((key ^ byte) * 0x100000001B3) & 0xFFFFFFFFFFFFFFFF
    folder = data / "threads" / f"{key:016x}"
    folder.mkdir(parents=True)
    (folder / "index.json").write_text(json.dumps({"version": 1, "threads": threads}))
    for thread in threads:
        message = {"type": "user", "text": thread["title"], "attachments": []}
        (folder / (thread["id"] + ".jsonl")).write_text(
            '{"version":1}\n' + json.dumps({"item": 0, "value": message}) + "\n"
        )
    return folder


def paused(thread, title, age, interrupted):
    return {
        "id": thread, "agent": "claude", "title": title, "created": now - 240, "updated": now - age,
        "state": "paused", "paused": {"since": now - age, "until": now - 20, "interrupted": interrupted},
    }


seed(project, [
    paused("19d0000000a-1-3", "Idle before limit", 100, False),
    paused("19d0000000a-1-2", "Stopped second", 120, True),
    paused("19d0000000a-1-1", "Stopped first", 180, True),
])
folder = seed(bot_home, [paused("19d0000000a-1-0", "Watcher's chat", 60, True)])
(folder / "19d0000000a-1-0.queue.json").write_text(json.dumps({
    "version": 1, "items": [
        {"id": "notice", "origin": "task", "text": "The index is ready, count this notice"},
    ],
}))
