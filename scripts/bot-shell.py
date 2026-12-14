#!/usr/bin/env python3
"""Runs a shell command as a bot's own shell would, for check-ui steps.

    bot-shell.py <bot id> <command>

The app gives its bot's agent session `AGENT_HUB_KEY`, `AGENT_HUB_APP_SOCKET`, `AGENT_HUB_BOT` and a
`PATH` with the `agent-hub` shim first. This finds that session (the process of the headless app
under `$XDG` whose environment names the bot) and runs the command with the same environment, so
`agent-hub call …` and `agent-hub notify …` reach the app as that bot. Reads /proc: for check-ui only.
Fails when the bot has no session, or the command fails; the command's output is passed on.
"""

import os
import pathlib
import subprocess
import sys


def session_environment(bot):
    """The environment of the running session of `bot`, in the app whose data is under $XDG."""
    wanted = {f"XDG_DATA_HOME={os.environ['XDG']}/data".encode(), f"AGENT_HUB_BOT={bot}".encode()}
    for proc in pathlib.Path("/proc").iterdir():
        if not proc.name.isdigit():
            continue
        try:
            items = (proc / "environ").read_bytes().split(b"\0")
        except OSError:
            continue
        if wanted <= set(items):
            pairs = (item.decode().split("=", 1) for item in items if b"=" in item)
            return {name: value for name, value in pairs}
    sys.exit(f"bot {bot!r} has no running session with AGENT_HUB_BOT set")


def main():
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    bot, command = sys.argv[1:]
    env = session_environment(bot)
    done = subprocess.run(["bash", "-c", command], env=env, capture_output=True, text=True)
    sys.stdout.write(done.stdout)
    sys.stderr.write(done.stderr)
    sys.exit(done.returncode)


if __name__ == "__main__":
    main()
