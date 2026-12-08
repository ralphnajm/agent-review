#!/usr/bin/env python3
"""Seeds simulated routing outcomes for the UI checks, as the routing history
records them (`routing_work` entities, ar_tasks::routing_history):

    seed-routing-outcomes.py HUB KIND AGENT MODEL EFFORT SOURCE RUNS DONE REWORKED

writes RUNS finished cycles of tickets of KIND that AGENT started with MODEL
at EFFORT, picked from SOURCE (preset, fallback, exploration or override):
DONE of them done and REWORKED needing rework, each reporting 20 cents. Run
it while the app is open (it made HUB); the app reads them at its next start.
"""

import json
import sqlite3
import sys

hub, kind, agent, model, effort, source = sys.argv[1:7]
runs, done, reworked = (int(arg) for arg in sys.argv[7:10])
with sqlite3.connect(hub, timeout=10) as db:
    first = db.execute("SELECT count(*) FROM entities WHERE kind = 'routing_work'").fetchone()[0] + 1000
    for n in range(runs):
        task = f"t{first + n}"
        work = {
            "task": task, "cycle": 1,
            "picks": [{
                "kind": kind, "agent": agent, "model": model, "effort": effort, "source": source,
                "thread": {"project": "/seeded", "id": f"seeded-{task}"}, "at": 1796000000,
                "usage": {"tokens": None, "cost_usd_nanos": 200000000}, "usage_limit_pauses": 0,
            }],
            "turns": 1, "review_rounds": 0, "review": None, "changes_requested": False, "agent_swapped": False,
            "outcome": {"finished_at": 1796000600, "wall_seconds": 600, "succeeded": n < done,
                        "needed_rework": n < reworked},
        }
        db.execute("INSERT INTO entities (kind, id, body, updated_at) VALUES ('routing_work', ?, ?, 1796000600)",
                   (f"{task}.00000001", json.dumps(work)))
