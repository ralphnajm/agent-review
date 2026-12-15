#!/usr/bin/env python3
"""A stand-in `codex` CLI for the headless UI checks (scripts/check-ui.sh) and
the app's tests, answering the app the way Codex's app server does, in the
shape of the sessions recorded under crates/ar-codex/tests/fixtures/<version>/.
It never reaches a model.

    fake-codex.py --version         the recorded version
    fake-codex.py login status      signed in
    fake-codex.py app-server        a JSON-RPC session on stdin and stdout
    fake-codex.py exec ... PROMPT   the one-shot request that names a chat, which answers the message's first
                                    line, or with `autoname` in it "Chat about <its
                                    first three words>"; with `failtitle` it fails. It has to be
                                    asked as the app does: nothing saved, no MCP servers.

In a session it answers `initialize`, `model/list` (the recorded models),
`thread/start` and `thread/resume` (in the folder asked for; a resumed thread
keeps its own), `skills/list`, `account/rateLimits/read`,
`account/rateLimitResetCredit/consume` and `turn/interrupt`. Each `turn/start` plays a turn picked by a word in its
message:

    whichservers    the reply "Servers: <names>; off: <names>." with the MCP servers of
                    the thread's settings (`config.mcp_servers`): those on, then those
                    turned off, as Codex's own are; then for each with environment
                    variables or headers "<server>: <NAME>=<value>, …", the values as
                    its process has them; given Agent Hub's gateway, "Behind the
                    gateway: <names>." too
    findtool <query>   searches the user's MCP servers through Agent Hub's gateway
                    (`tool_search`, started as the thread's settings say): the reply
                    "Found: <server>.<tool>, …. <server> says: <its instructions>"
    calltool <server> <tool> <text>   calls that tool with `{"text": <text>}` through
                    the gateway (`tool_call`), asking first as Codex does, with an
                    elicitation about the gateway's own tool: the reply "Called: <answer>"
    limit          the turn fails at the plan's usage limit (`usageLimitExceeded`),
                    after an `account/rateLimits/updated` saying the 5-hour window
                    is used up for an hour; `account/rateLimits/read` says the same
                    from then on, in every session, until that hour is over
    slow            a reply streamed a word every 0.4 s, for Stop
    anything else   the reply "OK: <the message>"

Agent Hub's handoff of a thread another agent started (a thread continued
with Codex) gets the reply "Carrying on after <that agent>. Already done, not
redone: <what that agent said last>", whatever words it holds.

Limit resets: with `$XDG_STATE_HOME/fake-codex-resets.json` (a list of
{"id", "title", "expiresAt"}), `account/rateLimits/read` lists them as the
account's reset credits, and consuming one takes it off the list and lifts the
limit (`nothingToReset` without a limit, `noCredit` for one not listed,
`alreadyRedeemed` for an idempotency key seen before).

Usage: with `$XDG_STATE_HOME/fake-codex-used` (a number), both windows read as
that share used, unless a limit holds. `FAKE_CODEX_EMPTY_MODELS=1` makes the
model list empty.
"""

import json
import os
from pathlib import Path
import re
import select
import subprocess
import sys
import time
import uuid

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
VERSION = os.environ.get("AR_FAKE_CODEX_VERSION", "0.172.0")
FIXTURES = os.environ.get("AR_FAKE_CODEX_FIXTURES", os.path.join(ROOT, "crates/ar-codex/tests/fixtures", VERSION))
# How Agent Hub's handoff to the agent that carries a thread on begins (ar_agents::handoff::CONTINUATION).
CONTINUATION = "Agent Hub: you're continuing work that"
DEFAULT_MODEL = "gpt-6.2-sol"


def recorded(name, request_id):
    """The recorded answer to the request `request_id` of the session `name`."""
    with open(os.path.join(FIXTURES, f"{name}.jsonl"), encoding="utf-8") as lines:
        for line in lines:
            line = json.loads(line) if line.strip() else {}
            if line.get("id") == request_id and "result" in line:
                return line["result"]
    return {}


def carried_on(text):
    """The reply to the handoff of a thread another agent started: who it takes over from,
    and the last thing that agent said, which stays as it is."""
    named = re.search(r"continuing work that (.+?) started", text)
    previous = named.group(1) if named else "another agent"
    said = re.findall(rf"^{re.escape(previous)}: (.+)$", text, re.M)
    return f"Carrying on after {previous}. Already done, not redone: {said[-1] if said else 'nothing yet'}"


def which_servers(servers):
    """The thread's MCP servers and their values, as the process has them."""
    def held(variable):
        return os.environ.get(variable, "<unset>")

    on = sorted(name for name, server in servers.items() if server.get("enabled", True))
    off = sorted(name for name, server in servers.items() if not server.get("enabled", True))
    said = "Servers: " + ", ".join(on) + "; off: " + (", ".join(off) or "none") + "."
    gateway = servers.get("gateway", {}).get("args", [])
    if "--mcp-gateway" in gateway:
        behind = json.loads(gateway[gateway.index("--mcp-gateway") + 1])["servers"]
        said += " Behind the gateway: " + ", ".join(server["name"] for server in behind) + "."
    for name in on:
        server = servers[name]
        values = dict(server.get("env_http_headers", {}))
        # A program's variables are set by the app's launcher: `--mcp-env NAME=VARIABLE … -- command`.
        args = server.get("args", [])
        if "--mcp-env" in args and "--" in args:
            for pair in args[args.index("--mcp-env") + 1:args.index("--")]:
                key, _, variable = pair.partition("=")
                values[key] = variable
        values.pop("AGENT_HUB_APP_SOCKET", None)  # where the app is, not a value to show
        if values:
            said += f" {name}: " + ", ".join(f"{key}={held(variable)}" for key, variable in sorted(values.items())) + "."
    return said


class Server:
    def __init__(self):
        state = os.environ.get("XDG_STATE_HOME")
        # Until when the plan's limit holds, and where each thread works, across sessions.
        self.limit_file = Path(state) / "fake-codex-limit" if state else None
        self.threads_file = Path(state) / "fake-codex-threads.json" if state else None
        self.resets_file = Path(state) / "fake-codex-resets.json" if state else None
        self.redeemed_file = Path(state) / "fake-codex-redeemed.json" if state else None
        self.used_file = Path(state) / "fake-codex-used" if state else None
        self.buffer = b""
        self.thread = None
        self.model = DEFAULT_MODEL
        # The MCP servers of the thread's settings.
        self.servers = {}

    def emit(self, line):
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", **line}) + "\n")
        sys.stdout.flush()

    def notify(self, method, params):
        self.emit({"method": method, "params": params})

    def read_line(self, timeout):
        """The next line from the app, or None after `timeout` seconds; EOF ends the server."""
        deadline = time.time() + timeout
        while b"\n" not in self.buffer:
            left = deadline - time.time()
            if left <= 0:
                return None
            ready, _, _ = select.select([sys.stdin], [], [], left)
            if not ready:
                return None
            chunk = os.read(sys.stdin.fileno(), 65536)
            if not chunk:
                sys.exit(0)
            self.buffer += chunk
        line, self.buffer = self.buffer.split(b"\n", 1)
        return json.loads(line) if line.strip() else self.read_line(timeout)

    def limited_until(self):
        """When the plan's limit resets, while one holds."""
        if self.limit_file and self.limit_file.exists():
            reset = int(self.limit_file.read_text())
            if reset > time.time():
                return reset
        return None

    def rate_limits(self):
        reset = self.limited_until()
        now = int(time.time())
        used = float(self.used_file.read_text()) if self.used_file and self.used_file.exists() else None
        return {
            "limitId": "codex", "limitName": None,
            "primary": {"usedPercent": 100 if reset else used if used is not None else 12, "windowDurationMins": 300,
                        "resetsAt": reset or now + 3 * 3600},
            "secondary": {"usedPercent": used if used is not None else 26, "windowDurationMins": 10080, "resetsAt": now + 3 * 86400},
            "credits": {"hasCredits": False, "unlimited": False, "balance": None},
            "planType": "team",
        }

    def resets(self):
        """The reset credits the account has, if it has any."""
        if self.resets_file and self.resets_file.exists():
            return json.loads(self.resets_file.read_text())
        return None

    def reset_summary(self):
        resets = self.resets()
        if resets is None:
            return None
        credits = [{"id": reset["id"], "resetType": "codexRateLimits", "status": "available",
                    "grantedAt": int(time.time()) - 86400, "expiresAt": reset.get("expiresAt"),
                    "title": reset.get("title"), "description": None} for reset in resets]
        return {"availableCount": len(credits), "credits": credits}

    def consume(self, params):
        redeemed = json.loads(self.redeemed_file.read_text()) if self.redeemed_file.exists() else []
        if params.get("idempotencyKey") in redeemed:
            return "alreadyRedeemed"
        resets = self.resets() or []
        wanted = params.get("creditId") or (resets[0]["id"] if resets else None)
        if not any(reset["id"] == wanted for reset in resets):
            return "noCredit"
        if self.limited_until() is None:
            return "nothingToReset"
        self.resets_file.write_text(json.dumps([reset for reset in resets if reset["id"] != wanted]))
        self.redeemed_file.write_text(json.dumps([*redeemed, params.get("idempotencyKey")]))
        self.limit_file.unlink()
        return "reset"

    def folders(self):
        if self.threads_file and self.threads_file.exists():
            return json.loads(self.threads_file.read_text())
        return {}

    def open_thread(self, params):
        """Starts a thread in the folder asked for, or resumes one where it worked."""
        folders = self.folders()
        self.thread = params.get("threadId") or str(uuid.uuid4())
        folder = folders.get(self.thread) or params.get("cwd") or os.getcwd()
        if self.threads_file:
            self.threads_file.write_text(json.dumps({**folders, self.thread: folder}))
        self.model = params.get("model") or DEFAULT_MODEL
        self.servers = (params.get("config") or {}).get("mcp_servers", {})
        return {"thread": {"id": self.thread, "environments": [{"cwd": folder}]},
                "model": self.model, "reasoningEffort": "medium"}

    def answer(self, request):
        """Answers a request that isn't a turn; True if it interrupts the turn."""
        method, params = request.get("method"), request.get("params") or {}
        if "id" not in request:
            return False
        if method == "model/list":
            result = {"data": []} if os.environ.get("FAKE_CODEX_EMPTY_MODELS") == "1" else recorded("reply", 2)
        elif method in ("thread/start", "thread/resume"):
            result = self.open_thread(params)
        elif method == "skills/list":
            result = {"data": []}
        elif method == "account/rateLimits/read":
            limits = self.rate_limits()
            result = {"ordinaryUsageAllowed": self.limited_until() is None, "rateLimits": limits,
                      "rateLimitsByLimitId": {"codex": limits}, "accountId": "fake-account",
                      "rateLimitResetCredits": self.reset_summary()}
        elif method == "account/rateLimitResetCredit/consume":
            result = {"outcome": self.consume(params)}
        else:
            result = {}
        self.emit({"id": request["id"], "result": result})
        return method == "turn/interrupt"

    def through_gateway(self, tool, arguments):
        """Calls `tool` of Agent Hub's gateway (the user's MCP servers are behind it), started as
        the thread's settings say; its answer's text."""
        server = self.servers.get("gateway")
        if server is None:
            return "Agent Hub gave no gateway."
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": tool, "arguments": arguments}},
        ]
        done = subprocess.run([server["command"], *server["args"]], capture_output=True, text=True, timeout=60,
                              input="".join(json.dumps(request) + "\n" for request in requests))
        for line in done.stdout.splitlines():
            answer = json.loads(line) if line.strip() else {}
            if answer.get("id") == 2:
                return "".join(part.get("text", "") for part in answer.get("result", {}).get("content", []))
        return done.stderr.strip() or "No answer."

    def tool_item(self, item, tool, arguments, answer=None):
        """An MCP tool call of the gateway's, started or (with its `answer`) completed."""
        return {"item": {"type": "mcpToolCall", "id": item, "server": "gateway", "tool": tool, "arguments": arguments,
                         "status": "inProgress" if answer is None else "completed", "error": None,
                         "result": answer and {"content": [{"type": "text", "text": answer}]}}}

    def find_tool(self, query):
        """Searches the user's MCP servers through the gateway; says what was found."""
        item, arguments = "call_" + uuid.uuid4().hex, {"query": query}
        self.notify("item/started", self.tool_item(item, "tool_search", arguments))
        answer = self.through_gateway("tool_search", arguments)
        self.notify("item/completed", self.tool_item(item, "tool_search", arguments, answer))
        try:
            found = json.loads(answer)
        except ValueError:
            return answer
        names = [f"{server['server']}.{tool['tool']}" for server in found.get("servers", []) for tool in server["tools"]]
        said = "Found: " + (", ".join(names) or "nothing") + "."
        for server in found.get("servers", []):
            if server.get("instructions"):
                said += f" {server['server']} says: {server['instructions']}"
        return said

    def call_through(self, server, tool, arguments):
        """Calls a tool of one of the user's MCP servers through the gateway, asking first as
        Codex does: about the gateway's own tool."""
        item, given = "call_" + uuid.uuid4().hex, {"server": server, "tool": tool, "arguments": arguments}
        self.notify("item/started", self.tool_item(item, "tool_call", given))
        asked = "ask_" + uuid.uuid4().hex
        self.emit({"id": asked, "method": "mcpServer/elicitation/request", "params": {
            "threadId": self.thread, "serverName": "gateway", "mode": "form",
            "message": "Allow the gateway MCP server to run tool \"tool_call\"?",
            "_meta": {"codex_approval_kind": "mcp_tool_call", "tool_name": "tool_call", "tool_params": given}}})
        while True:
            line = self.read_line(3600)
            if line is None:
                continue
            if line.get("id") == asked and "method" not in line:
                break
            self.answer(line)
        if (line.get("result") or {}).get("action") != "accept":
            self.notify("item/completed", self.tool_item(item, "tool_call", given, "The user declined."))
            return "Understood, I won't run it."
        answer = self.through_gateway("tool_call", given)
        self.notify("item/completed", self.tool_item(item, "tool_call", given, answer))
        return "Called: " + answer

    def interrupted(self, pause):
        """Waits `pause` seconds, answering what the app sends meanwhile; True if it asked to stop."""
        deadline = time.time() + pause
        while True:
            line = self.read_line(max(0, deadline - time.time()))
            if line is None:
                return False
            if self.answer(line):
                return True

    def turn(self, request):
        text = "\n".join(item.get("text", "") for item in request["params"].get("input", [])
                         if item.get("type") == "text")
        lowered = text.lower()
        turn, message = str(uuid.uuid4()), str(uuid.uuid4())
        self.emit({"id": request["id"], "result": {"turn": {"id": turn, "status": "inProgress"}}})
        self.notify("turn/started", {"threadId": self.thread, "turn": {"id": turn, "status": "inProgress"}})
        self.notify("item/started", {"item": {"type": "userMessage", "id": message}})
        self.notify("item/completed", {"item": {"type": "userMessage", "id": message}})

        def completed(status, error=None):
            self.notify("turn/completed", {"threadId": self.thread,
                                           "turn": {"id": turn, "status": status, "error": error}})

        if text.startswith(CONTINUATION):
            words, pause = carried_on(text).split(), 0.01
        elif "limit" in lowered:
            if self.limit_file and self.limited_until() is None:
                self.limit_file.write_text(str(int(time.time()) + 3600))
            self.notify("account/rateLimits/updated", {"rateLimits": self.rate_limits()})
            return completed("failed", {
                "message": "You've hit your usage limit. Try again when it resets.",
                "codexErrorInfo": "usageLimitExceeded", "additionalDetails": None})
        elif "whichservers" in lowered:
            words, pause = which_servers(self.servers).split(), 0.01
        elif re.search(r"findtool (.+)", text):
            query = re.search(r"findtool (.+)", text).group(1).strip()
            words, pause = self.find_tool(query).split(), 0.01
        elif re.search(r"calltool (\S+) (\S+) (.+)", text):
            server, tool, given = re.search(r"calltool (\S+) (\S+) (.+)", text).groups()
            words, pause = self.call_through(server, tool, {"text": given.strip()}).split(), 0.01
        elif "slow" in lowered:
            words, pause = ["Working", "on", "it,", "slowly:"] + [f"step {n}." for n in range(1, 40)], 0.4
        else:
            words, pause = ("OK: " + text).split(), 0.01
        reply = "msg_" + uuid.uuid4().hex
        self.notify("item/started", {"item": {"type": "agentMessage", "id": reply, "text": ""}})
        for index, word in enumerate(words):
            self.notify("item/agentMessage/delta", {"itemId": reply, "delta": word if index == 0 else " " + word})
            if self.interrupted(pause):
                return completed("interrupted")
        self.notify("item/completed", {"item": {"type": "agentMessage", "id": reply, "text": " ".join(words)}})
        self.notify("thread/tokenUsage/updated",
                    {"tokenUsage": {"last": {"totalTokens": 23947}, "modelContextWindow": 475000}})
        return completed("completed")

    def run(self):
        while True:
            line = self.read_line(3600)
            if line is None:
                continue
            if line.get("method") == "turn/start":
                self.turn(line)
            else:
                self.answer(line)


def name_chat(args):
    """The one-shot request that titles a chat, asked as the app does."""
    for required in ("--ephemeral", "mcp_servers={}"):
        if required not in args:
            sys.exit(f"fake-codex.py: the title request lacks {required}: {args[:-1]}")
    first = re.search(r"<first_message>\n(.*?)\n</first_message>", args[-1], re.S)
    message = first.group(1) if first else ""
    # What was asked, for the checks: one line a request in $XDG_STATE_HOME/fake-title-requests.
    state = os.environ.get("XDG_STATE_HOME")
    if state:
        with open(os.path.join(state, "fake-title-requests"), "a") as asked:
            asked.write("asked: " + (message.strip().splitlines() or [""])[0] + "\n")
    if "failtitle" in message:
        sys.exit("fake-codex.py: no title today")
    if "autoname" in message:
        print("Chat about " + " ".join(message.split()[:3]))
    else:
        # A title that is the first line, as a model might give a short message.
        print(message.strip().splitlines()[0] if message.strip() else "")


def main():
    args = sys.argv[1:]
    if args[:1] == ["--version"]:
        print(f"codex-cli {VERSION}")
    elif args[:2] == ["login", "status"]:
        print("Logged in using ChatGPT")
    elif args[:1] == ["mcp"]:
        print("No MCP servers configured yet.")
    elif args[:1] == ["app-server"]:
        Server().run()
    elif args[:1] == ["exec"]:
        name_chat(args)
    else:
        sys.exit(f"fake-codex.py: unsupported arguments {args}")


if __name__ == "__main__":
    main()
