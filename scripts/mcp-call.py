#!/usr/bin/env python3
"""Calls one of Agent Hub's tools as the agent of a thread would, for check-ui steps.

    mcp-call.py <thread title> <tool> <arguments JSON> [<text the answer must hold>]

It runs the app's tool server (`agent-hub --mcp-tools`) for the thread with that
title, against the headless app the steps drive (found by its XDG data folder,
`$XDG`), and prints the tool's answer. In the arguments, "@<title>" stands for the
id of the thread with that title. Fails when the call fails or its answer doesn't
hold the text. `MCP_ROLE=bot` calls as a bot's session would (agent by default).
"""

import json
import os
import pathlib
import sqlite3
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
XDG = os.environ["XDG"]
HUB = os.path.join(XDG, "data/agent-hub/hub.db")


def thread(title):
    """The repo and id of the thread titled `title`."""
    with sqlite3.connect(f"file:{HUB}?mode=ro", uri=True) as db:
        for (body,) in db.execute("SELECT body FROM entities WHERE kind = 'thread'"):
            meta = json.loads(body)
            if meta.get("title") == title:
                return meta.get("repo") or os.environ.get("REPO", ""), meta["id"]
    sys.exit(f"no thread is titled {title!r}")


def app_socket():
    """The socket of the app whose data is under $XDG."""
    wanted = f"XDG_DATA_HOME={XDG}/data".encode()
    for proc in pathlib.Path("/proc").iterdir():
        if not proc.name.isdigit():
            continue
        try:
            if (proc / "comm").read_text().strip() != "agent-hub":
                continue
            environ = (proc / "environ").read_bytes().split(b"\0")
        except OSError:
            continue
        if wanted in environ:
            runtime = next((item.split(b"=", 1)[1].decode() for item in environ
                            if item.startswith(b"XDG_RUNTIME_DIR=")), "/tmp")
            return os.path.join(runtime, f"agent-hub-{proc.name}.sock")
    sys.exit(f"no Agent Hub runs with its data in {XDG}")


def resolved(value):
    """`value` with "@<title>" strings turned into those threads' ids."""
    if isinstance(value, dict):
        return {key: resolved(item) for key, item in value.items()}
    if isinstance(value, list):
        return [resolved(item) for item in value]
    if isinstance(value, str) and value.startswith("@"):
        return thread(value[1:])[1]
    return value


def main():
    title, tool, arguments = sys.argv[1:4]
    expected = sys.argv[4] if len(sys.argv) > 4 else ""
    repo, thread_id = thread(title)
    binary = pathlib.Path(os.environ.get("CARGO_TARGET_DIR") or ROOT / "target") / "debug/agent-hub"
    command = [str(binary), "--mcp-tools", "--workspace", repo, "--thread", thread_id, "--app", app_socket()]
    # A bot's tools (report_to_main, repo_lock…) are listed for its role: MCP_ROLE=bot.
    if os.environ.get("MCP_ROLE"):
        command += ["--role", os.environ["MCP_ROLE"]]
    requests = [
        {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
        {"jsonrpc": "2.0", "id": 2, "method": "tools/call",
         "params": {"name": tool, "arguments": resolved(json.loads(arguments))}},
    ]
    stdin = "".join(json.dumps(request) + "\n" for request in requests)
    done = subprocess.run(command, input=stdin, capture_output=True, text=True, timeout=60)
    answers = [json.loads(line) for line in done.stdout.splitlines() if line.strip()]
    result = next((answer.get("result") for answer in answers if answer.get("id") == 2), None)
    if result is None:
        sys.exit(f"no answer to {tool}: {done.stderr.strip() or done.stdout.strip()}")
    text = "".join(part.get("text", "") for part in result.get("content", []))
    print(text)
    if result.get("isError"):
        sys.exit(f"{tool} failed: {text}")
    if expected not in text:
        sys.exit(f"{tool}'s answer doesn't hold {expected!r}: {text}")


if __name__ == "__main__":
    main()
