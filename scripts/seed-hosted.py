#!/usr/bin/env python3
"""Writes hosted items straight into a fixture's store, as a sync would have left them:

    seed-hosted.py HUB_DB PROJECT

HUB_DB is the fixture's hub.db (never a real one) and PROJECT its repo folder. Adds a Linear
ticket with the key WW-9514 (and the alias AH-155 it had here), a Linear ticket with no key yet,
a GitHub pull request as a review, agent-review#123, and the counters of their namespaces.
Nothing here talks to Linear or GitHub. Run it while the app is stopped, then start it (the
`restart` step does).
"""

import json
import sqlite3
import sys
import time

db_path, project = sys.argv[1:3]
now = int(time.time())
actor = {"type": "operator"}

linear = {"host": "linear", "connection": "work", "id": "a1b2c3", "key": "WW-9514",
          "url": "https://linear.app/work/issue/WW-9514", "scope": "team-ww"}
rows = [
    ("task", "h1", {
        "id": "h1", "title": "Hosted on Linear", "purpose": "Pulled from Linear.", "repo": project,
        "status": "to_do", "created_by": actor, "created": now, "updated": now,
        "remote": linear, "aliases": ["WW-12", "AH-155"],
    }),
    ("task", "h2", {
        "id": "h2", "title": "Waiting to reach Linear", "status": "to_do", "created_by": actor,
        "created": now, "updated": now - 5, "remote": {"host": "linear", "connection": "work"},
    }),
    ("review", "q1", {
        "id": "q1", "title": "Pull request on GitHub", "repo": project,
        "on": {"type": "ticket", "ticket": "h1"}, "created_by": actor, "created": now, "updated": now,
        "remote": {"host": "github", "connection": "gh", "id": "PR_node1", "key": "agent-review#123",
                   "url": "https://github.com/example/agent-review/pull/123", "scope": "example/agent-review"},
    }),
    ("hosted_task_counter", "next", {"next": 3}),
    ("hosted_review_counter", "next", {"next": 2}),
]

db = sqlite3.connect(db_path)
with db:
    for kind, id_, body in rows:
        db.execute(
            "INSERT OR REPLACE INTO entities (kind, id, body, updated_at) VALUES (?, ?, ?, ?)",
            (kind, id_, json.dumps(body), now),
        )
db.close()
