#!/usr/bin/env python3
"""A stand-in `claude` CLI for the headless UI checks (scripts/check-ui.sh),
answering the app the way Claude Code does, from the sessions recorded
under crates/ar-claude/tests/fixtures/<version>/. It never reaches a model.

    fake-claude.py --version        the recorded version
    fake-claude.py auth status      signed in
    fake-claude.py -p ...           a stream-json session

In a session, control requests (initialize, get_settings, get_usage,
get_context_usage) get the recorded answers under their request ids.
`mcp_status` says how the servers of `--mcp-config` are doing: connected with
one tool, but one with `broken` in its name failed, and one with `oauth` in
its name needs a sign-in until `mcp_authenticate` was asked for it (in any
session of the fixture).

As Claude Code, it has MCP servers besides the given ones: its account's
connector (`claude.ai Demo`), unless started with `--strict-mcp-config`, and
those of its own files (the user's and this folder's in `~/.claude.json`, and
`.mcp.json` here), unless strict, given one of the same name, or denied by
name in `--settings` (`deniedMcpServers`). `mcp_status` lists them after the
given ones.

Each user message plays a recorded turn picked by a word in it:

    tool, permission   a Bash call that asks for permission (tool.jsonl)
    question           an AskUserQuestion (question.jsonl)
    questions          the same asking two questions (QUESTIONS), its reply
                       "Answers: <question>=<answer>; …" with what the app answered
    thinking, subagent, error, limit, edit   the fixture of that name; with
                       `briefly`, the limit resets in 2 s rather than an hour
    spend limit        spend-limit.jsonl: a member's own spend limit refuses the turn,
                       and every turn of the session after it for an hour, even "Your
                       usage limit has reset"; usage reads say the 5-hour window is
                       used up, with usage credits that look as if they paid
    narrate            two Bash calls of 1 s, NARRATED[0], one call, NARRATED[1], two
                       calls, then "The build passes."; with `hold`, its last call takes 30 s
    slow               a reply streamed a word every 0.4 s, for Stop and the queue
    busy               a Bash call of 20 s, then one of 4 s, then "Done.", and
                       "Noted: <…>" with the messages it took in meanwhile; with
                       `until stopped`, it stays busy until interrupted
    background job     starts a command in the background and ends its turn with
                       "Started the job."; 2 s later the command ends and it goes
                       on by itself, as Claude Code does, with no message: a reply
                       "The job passed, going on: step 1. … step 30." a word every 0.3 s
    fills              the reply "OK: <the message>", and from then on the session
                       reports just over 150,000 tokens (a bot's session then hands over
                       to a fresh one); with `gradually`, it writes its handoff a word
                       every 1.5 s; with `badly`, its handoff fails (error.jsonl);
                       with `until stopped`, its handoff waits for an interrupt
    whoami             the reply "I am <name>.", the bot its system prompt says it is,
                       or "I am nobody's bot."
    whereami           the reply "I am in <folder>.", the folder the session runs in
    Squash-merge <branch> into <base> … review "<id>" or task_complete with id "<id>"
                       (an approved review's answer, ar_tasks::sync::merge_instructions)
                       it merges the branch into the base branch as one commit in
                       its folder and reports the commit with Agent Hub's
                       review_answer tool: the reply "Merged as <commit>. <the
                       tool's answer>", or "Couldn't merge: <why>" (it doesn't
                       merge a branch with `conflict` in its name; with `late` in
                       it, it reports only once the app has seen the merge itself)
    whichservers       the reply "Servers: <names>; connectors: on; own: none.": the
                       servers of --mcp-config, whether its account's connectors are
                       loaded (on, off), and the servers of its own files it loaded,
                       then for each given one with environment variables or headers
                       "<server>: <NAME>=<value>, …", the values as its process has them;
                       given Agent Hub's gateway, "Behind the gateway: <names>." too
    findtool <query>   searches the user's MCP servers through Agent Hub's gateway
                       (`tool_search`, which it starts as Claude Code would): the reply
                       "Found: <server>.<tool>, …. <server> says: <its instructions>"
    calltool <server> <tool> <text>   calls that tool with `{"text": <text>}` through
                       the gateway (`tool_call`), asking permission first as Claude Code
                       does, for `mcp__gateway__tool_call`: the reply "Called: <answer>"
    whichsetup         the reply "Model: <--model>; mode: <--permission-mode>; agents:
                       <names, with their models, of --agents>.", "default" for
                       what it wasn't given, "none" without agents
    planfirst          asks to approve its plan (PLAN) as plan mode's ExitPlanMode does
                       (question.jsonl's turn, asking that instead); approved, the
                       reply "Going ahead with the plan."
    anything else     the reply "OK: <the message>"

Asked to continue a turn cut short by its usage limit, it replies "Back at it."

Asked to hand over to a fresh session (a bot whose session is full), it replies
"Carry on: watch the index.", which the fresh session gets as its first message.

A worker's request forwarded to its bot gets the reply "Noted.", whatever it
holds, unless it holds "escalate": then the bot asks the user (question.jsonl).

Agent Hub's handoff of a thread another agent started (a thread continued
with Claude) gets the reply "Carrying on after <that agent>. Already done, not
redone: <what that agent said last>", whatever words it holds.

A permission or a question waits for the app's answer before the turn goes
on; a denied one ends with the tool's error and "Understood, I won't run it."
An interrupt (Stop) ends the turn at once. Keep these words out of messages
meant only as plain replies.

A message sent during a turn with a uuid, as the app sends one into a turn,
is queued, as Claude Code 2.1.335 does: reported by `command_lifecycle`
lines, taken in once the running tool call ends, or else as a turn of its
own after the turn, and given back by `cancel_async_message` until then.
"""

from datetime import datetime, timezone
import json
import os
from pathlib import Path
import re
import select
import sqlite3
import subprocess
import sys
import time
import uuid

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
VERSION = os.environ.get("AR_FAKE_CLAUDE_VERSION", "2.1.332")
FIXTURES = os.environ.get("AR_FAKE_CLAUDE_FIXTURES", os.path.join(ROOT, "crates/ar-claude/tests/fixtures", VERSION))
# How Agent Hub's message forwarding a worker's request to its bot begins (ar_tools::threads::FORWARDED).
FORWARDED = "A thread working for you waits on you."
# Its account's connector, loaded by itself unless started with --strict-mcp-config.
CONNECTOR = "claude.ai Demo"
# The plan the `planfirst` turn asks to approve.
PLAN = "1. Read the README\n2. Fix the typo in its first line"

# What opens the restart message's account of questions the user answered after the restart.
HELD_NOTE = "Don't ask them again:"
# What the `questions` turn asks: one question that takes one answer, then one that takes any.
QUESTIONS = [
    {"question": "Which color should the theme use?", "header": "Color", "multiSelect": False,
     "options": [{"label": "Red", "description": "Warm"}, {"label": "Blue", "description": "Calm"}]},
    {"question": "Which platforms should it run on?", "header": "Platforms", "multiSelect": True,
     "options": [{"label": "Linux"}, {"label": "macOS"}, {"label": "Windows"}]},
]
# How Agent Hub's request to a bot to hand over to a fresh session begins (ar_store::bots::HANDOFF_REQUEST).
HANDOFF_REQUEST = "Agent Hub: your session is about to give way to a fresh one"
# The note Agent Hub sends with a continuation or queued work after a usage reset.
LIMIT_RESET = "Your usage limit has reset."
# How Agent Hub's handoff to the agent that carries a thread on begins (ar_agents::handoff::CONTINUATION).
CONTINUATION = "Agent Hub: you're continuing work that"
# What the `narrate` turn says between its tool calls.
NARRATED = ["The build is running in a clean worktree.",
            "The first build hit my 10-minute limit, so I'm running it again."]
TURNS = {"permission": "tool", "tool": "tool", "question": "question", "thinking": "thinking",
         "subagent": "subagent", "error": "error", "limit": "limit", "edit": "mcp-edit"}


def load(name):
    with open(os.path.join(FIXTURES, f"{name}.jsonl"), encoding="utf-8") as lines:
        return [json.loads(line) for line in lines if line.strip()]


def answers():
    """The recorded answers to control requests, by their subtype's request id."""
    found = {}
    for name in ("reply", "usage"):
        for line in load(name):
            if line.get("type") == "control_response":
                found[line["response"]["request_id"]] = line["response"]
    return found


class Session:
    def __init__(self, args):
        self.resumed = "--resume" in args
        self.id = args[args.index("--resume") + 1] if self.resumed else str(uuid.uuid4())
        self.cwd = os.getcwd()
        # The bot the session's system prompt says it is (ar_store::bots::bot_prompt), if any.
        prompt = args[args.index("--append-system-prompt") + 1] if "--append-system-prompt" in args else ""
        named = re.search(r"You are (.+?), a bot in Agent Hub", prompt)
        self.bot = named.group(1) if named else None
        self.answers = answers()
        state = os.environ.get("XDG_STATE_HOME")
        self.limit_file = Path(state) / "fake-claude-limit" if state else None
        # Set by a message with `spend limit`: until then, the session refuses every turn
        # (spend-limit.jsonl). The file has the usage reads say so too.
        self.spend_file = Path(state) / "fake-claude-spend" if state else None
        self.spend_until = 0
        # The servers it was given at launch: a file's, or the JSON itself.
        given = args[args.index("--mcp-config") + 1] if "--mcp-config" in args else "{}"
        if not given.lstrip().startswith("{"):
            given = Path(given).read_text()
        self.servers = json.loads(given).get("mcpServers", {})
        self.strict = "--strict-mcp-config" in args
        # The model, mode and subagents it was started with (a ticket's setup, ar_claude).
        given = lambda flag: args[args.index(flag) + 1] if flag in args else None
        agents = json.loads(given("--agents") or "{}")
        self.setup = (
            f"Model: {given('--model') or 'default'}; mode: {given('--permission-mode') or 'default'}; agents: "
            + (", ".join(f"{name} on {agent.get('model', 'default')}" for name, agent in sorted(agents.items())) or "none")
            + "."
        )
        # The settings of the launch: the same, a file's or the JSON itself.
        settings = args[args.index("--settings") + 1] if "--settings" in args else "{}"
        if not settings.lstrip().startswith("{"):
            settings = Path(settings).read_text()
        self.denied_servers = {entry.get("serverName") for entry in json.loads(settings).get("deniedMcpServers", [])}
        self.signed_in_file = Path(state) / "fake-claude-signed-in" if state else None
        # Set by a message with `limit` and `briefly`: the limit resets in 2 s rather than an hour.
        self.brief_limit = False
        self.buffer = b""
        self.pending = []
        # Messages sent during the turn with a uuid, until taken in.
        self.queued = []
        # Set by a message with `fills`: the context is over the bot rollover threshold.
        self.full = False
        # Seconds between the words of the handoff, or None to wait for an interrupt.
        self.handoff_pause = 0.01
        # Set by a message with `fills` and `badly`: the handoff ends in an error.
        self.handoff_fails = False

    def emit(self, line):
        sys.stdout.write(json.dumps(line) + "\n")
        sys.stdout.flush()

    def read_line(self, timeout, pending=True):
        """The next line from the app, or None after `timeout` seconds (None waits until a line arrives).
        EOF ends the session.
        Without `pending`, as during a turn, only what the app sends next: what arrived
        earlier in the turn (`self.pending`) waits for the turn to end."""
        if pending and self.pending:
            return self.pending.pop(0)
        deadline = None if timeout is None else time.time() + timeout
        while b"\n" not in self.buffer:
            left = None if deadline is None else deadline - time.time()
            if left is not None and left <= 0:
                return None
            ready, _, _ = select.select([sys.stdin], [], [], left)
            if not ready:
                return None
            chunk = os.read(sys.stdin.fileno(), 65536)
            if not chunk:
                sys.exit(0)
            self.buffer += chunk
        line, self.buffer = self.buffer.split(b"\n", 1)
        return json.loads(line) if line.strip() else self.read_line(timeout, pending)

    def lifecycle(self, message, state):
        self.emit({"type": "command_lifecycle", "command_uuid": message["uuid"], "state": state,
                   "uuid": str(uuid.uuid4()), "session_id": self.id})

    def arrived(self, line):
        """A message sent during the turn: queued if it has a uuid, else played after the turn."""
        if line.get("type") == "user" and line.get("uuid"):
            self.queued.append(line)
            self.lifecycle(line, "queued")
        else:
            self.pending.append(line)

    def take_in(self):
        """Takes in the queued messages, as at the end of a tool call; returns their texts."""
        taken, self.queued = self.queued, []
        for message in taken:
            self.lifecycle(message, "started")
        return [text_of(message) for message in taken]

    def signed_in(self):
        if self.signed_in_file and self.signed_in_file.exists():
            return self.signed_in_file.read_text().split()
        return []

    def own_servers(self):
        """The servers of its own files that it loads besides the given ones, by name."""
        if self.strict:
            return []

        def read(path):
            try:
                return json.loads(path.read_text())
            except (OSError, ValueError):
                return {}

        state = read(Path.home() / ".claude.json")
        names = set(state.get("mcpServers", {}))
        for folder, project in state.get("projects", {}).items():
            if os.path.realpath(folder) == os.path.realpath(self.cwd):
                names |= set(project.get("mcpServers", {}))
        names |= set(read(Path(self.cwd) / ".mcp.json").get("mcpServers", {}))
        return sorted(names - set(self.servers) - self.denied_servers)

    def mcp_status(self):
        """How the servers it has are doing: the given ones, then its own."""
        servers = []
        for name in self.servers:
            if "broken" in name:
                servers.append({"name": name, "status": "failed", "source": "dynamic", "error": "Connection refused"})
            elif "oauth" in name and name not in self.signed_in():
                servers.append({"name": name, "status": "needs-auth", "source": "dynamic"})
            else:
                servers.append({"name": name, "status": "connected", "source": "dynamic", "tools": [{"name": "ping"}]})
        for name in self.own_servers():
            servers.append({"name": name, "status": "connected", "source": "user", "tools": [{"name": "ping"}]})
        if not self.strict:
            servers.append({"name": CONNECTOR, "status": "connected", "source": "claudeai",
                            "tools": [{"name": "ping"}]})
        return {"mcpServers": servers}

    def call_tool(self, tool, arguments):
        """Calls `tool` of the tool server Agent Hub gave the session; its answer."""
        server = next((server for server in self.servers.values() if "--mcp-tools" in server.get("args", [])), None)
        if server is None:
            return "Agent Hub gave no tools."
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": tool, "arguments": arguments}},
        ]
        done = subprocess.run([server["command"], *server["args"]], capture_output=True, text=True, timeout=60,
                              input="".join(json.dumps(request) + "\n" for request in requests),
                              env={**os.environ, **server.get("env", {})})
        for line in done.stdout.splitlines():
            answer = json.loads(line) if line.strip() else {}
            if answer.get("id") == 2:
                return "".join(part.get("text", "") for part in answer.get("result", {}).get("content", []))
        return done.stderr.strip() or "No answer."

    def gateway(self):
        """The gateway Agent Hub gave the session (the user's MCP servers are behind it), if any."""
        return next((server for server in self.servers.values() if "--mcp-gateway" in server.get("args", [])), None)

    def through_gateway(self, tool, arguments):
        """Calls `tool` of the gateway, started as Claude Code starts a server (the variables its
        configuration names filled in from the session's own); its answer's text."""
        server = self.gateway()
        if server is None:
            return "Agent Hub gave no gateway."

        def value(text):
            return re.sub(r"\$\{(\w+)\}", lambda found: os.environ.get(found.group(1), ""), text)
        requests = [
            {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": tool, "arguments": arguments}},
        ]
        env = {**os.environ, **{name: value(text) for name, text in server.get("env", {}).items()}}
        done = subprocess.run([server["command"], *server["args"]], capture_output=True, text=True, timeout=60,
                              input="".join(json.dumps(request) + "\n" for request in requests), env=env)
        for line in done.stdout.splitlines():
            answer = json.loads(line) if line.strip() else {}
            if answer.get("id") == 2:
                return "".join(part.get("text", "") for part in answer.get("result", {}).get("content", []))
        return done.stderr.strip() or "No answer."

    def tool_use(self, tool_id, name, arguments):
        self.emit({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": tool_id, "name": name, "input": arguments}]},
            "parent_tool_use_id": None, "session_id": self.id, "uuid": str(uuid.uuid4())})

    def tool_result(self, tool_id, text):
        self.emit({"type": "user", "message": {"role": "user", "content": [
            {"tool_use_id": tool_id, "type": "tool_result", "content": text, "is_error": False}]},
            "parent_tool_use_id": None, "session_id": self.id, "uuid": str(uuid.uuid4())})

    def find_tool(self, query):
        """Searches the user's MCP servers through the gateway, which Claude Code doesn't ask
        about (the app allows it at launch); the reply says what was found."""
        tool_id = f"toolu_search_{uuid.uuid4().hex[:8]}"
        self.tool_use(tool_id, "mcp__gateway__tool_search", {"query": query})
        answer = self.through_gateway("tool_search", {"query": query})
        self.tool_result(tool_id, answer)
        try:
            found = json.loads(answer)
        except ValueError:
            return self.reply(answer.split(), 0.01)
        names = [f"{server['server']}.{tool['tool']}" for server in found.get("servers", []) for tool in server["tools"]]
        said = "Found: " + (", ".join(names) or "nothing") + "."
        for server in found.get("servers", []):
            if server.get("instructions"):
                said += f" {server['server']} says: {server['instructions']}"
        for server in found.get("unavailable", []):
            said += f" {server['server']} is unavailable."
        return self.reply(said.split(), 0.01)

    def call_through(self, server, tool, arguments):
        """Calls a tool of one of the user's MCP servers through the gateway, asking first as
        Claude Code does: about the gateway's own tool, suggesting a rule for the whole of it."""
        tool_id = f"toolu_call_{uuid.uuid4().hex[:8]}"
        given = {"server": server, "tool": tool, "arguments": arguments}
        self.tool_use(tool_id, "mcp__gateway__tool_call", given)
        request = {"type": "control_request", "request_id": str(uuid.uuid4()), "request": {
            "subtype": "can_use_tool", "tool_name": "mcp__gateway__tool_call", "input": given, "tool_use_id": tool_id,
            "permission_suggestions": [{"type": "addRules", "behavior": "allow", "destination": "localSettings",
                                        "rules": [{"toolName": "mcp__gateway__tool_call"}]}]}}
        self.emit(request)
        answer = self.wait_for(request["request_id"])
        if answer is None:
            return self.end()
        decision = answer.get("response", {}).get("response", {})
        if decision.get("behavior") == "deny":
            return self.denied(request)
        said = self.through_gateway("tool_call", decision.get("updatedInput", {}))
        self.tool_result(tool_id, said)
        return self.reply(("Called: " + said).split(), 0.01)

    def squash(self, branch, base, review, ticket):
        """Merges `branch` into `base` as one commit and reports it."""
        folder = self.cwd

        def git(*args):
            identity = ["-c", "user.name=Demo", "-c", "user.email=demo@example.com"]
            done = subprocess.run(["git", *identity, *args], cwd=folder, capture_output=True, text=True, check=True)
            return done.stdout.strip()
        if "conflict" in branch:
            return f"Couldn't merge: {branch} doesn't apply to {base}."
        try:
            folder = Path(git("rev-parse", "--path-format=absolute", "--git-common-dir")).parent
            # Only ever in a check-ui fixture, never the operator's own repo.
            fixture = Path(os.environ["XDG_DATA_HOME"]).resolve().parents[1]
            if not folder.resolve().is_relative_to(fixture):
                return f"Couldn't merge: {folder} is outside the check-ui fixture {fixture}."
            git("checkout", "-q", base)
            git("merge", "--squash", "-q", branch)
            git("commit", "-qm", f"Merge the work of {branch}")
            commit = git("rev-parse", "HEAD")
        except subprocess.CalledProcessError as err:
            return f"Couldn't merge: {err.stderr.strip()}"
        if review and "late" in branch:
            # Says so only once Agent Hub has seen the merge on its own and closed the review.
            self.until_merged(review)
        if review:
            answer = self.call_tool("review_answer", {"review": review, "verdict": "merged", "commit": commit})
            return f"Merged as {commit[:7]}. {answer}"
        return self.call_tool("task_complete", {"id": ticket, "commit": commit})

    def until_merged(self, review):
        """Waits (up to 30 s) for the app's data to have `review` merged."""
        hub = Path(os.environ["XDG_DATA_HOME"]) / "agent-hub" / "hub.db"
        stored = "r" + re.sub(r"\D", "", review)  # CR-3 is r3 in the store
        deadline = time.time() + 30
        while time.time() < deadline:
            with sqlite3.connect(f"file:{hub}?mode=ro", uri=True) as db:
                merged = db.execute("SELECT json_extract(body, '$.request.merged') FROM entities "
                                    "WHERE kind = 'review' AND id = ?", (stored,)).fetchone()
            if merged and merged[0]:
                return
            time.sleep(0.1)

    def which_servers(self):
        """The servers it was given and their values, as its process has them."""
        def value(text):
            return re.sub(r"\$\{(\w+)\}", lambda found: os.environ.get(found.group(1), "<unset>"), text)

        said = "Servers: " + ", ".join(sorted(self.servers))
        said += "; connectors: " + ("off" if self.strict else "on")
        said += "; own: " + (", ".join(self.own_servers()) or "none") + "."
        gateway = self.gateway()
        if gateway:
            behind = json.loads(gateway["args"][gateway["args"].index("--mcp-gateway") + 1])["servers"]
            said += " Behind the gateway: " + ", ".join(server["name"] for server in behind) + "."
        for name in sorted(self.servers):
            values = {**self.servers[name].get("env", {}), **self.servers[name].get("headers", {})}
            if values:
                said += f" {name}: " + ", ".join(f"{key}={value(text)}" for key, text in sorted(values.items())) + "."
        return said

    def answer(self, request):
        """Answers a control request; True if it was an interrupt."""
        request_id = request.get("request_id")
        subtype = request.get("request", {}).get("subtype")
        if subtype == "cancel_async_message":
            wanted = request["request"].get("message_uuid")
            found = next((message for message in self.queued if message["uuid"] == wanted), None)
            if found:
                self.queued.remove(found)
                self.lifecycle(found, "cancelled")
            response = {"cancelled": True, "message_uuid": wanted} if found else {"cancelled": False}
            self.emit({"type": "control_response",
                       "response": {"subtype": "success", "request_id": request_id, "response": response}})
            return False
        if subtype in ("mcp_status", "mcp_authenticate"):
            if subtype == "mcp_authenticate" and self.signed_in_file:
                names = set(self.signed_in()) | {request["request"].get("serverName", "")}
                self.signed_in_file.write_text(" ".join(sorted(names)))
            response = self.mcp_status() if subtype == "mcp_status" else {"requiresUserAction": False}
            self.emit({"type": "control_response",
                       "response": {"subtype": "success", "request_id": request_id, "response": response}})
            return False
        key = {"get_settings": "settings", "get_context_usage": "context", "get_usage": "usage"}.get(subtype, subtype)
        recorded = self.answers.get(key, {"subtype": "success", "response": {}})
        if key == "usage" and self.limit_file and self.limit_file.exists():
            reset = int(self.limit_file.read_text())
            if reset > time.time():
                limits = recorded["response"]["rate_limits"]
                limits["five_hour"]["utilization"] = 100
                limits["five_hour"]["resets_at"] = datetime.fromtimestamp(reset, timezone.utc).isoformat()
                limits["extra_usage"]["is_enabled"] = False
        # A member's own spend limit: the window is used up, the credits look as if they paid.
        if key == "usage" and self.spend_file and self.spend_file.exists():
            reset = int(self.spend_file.read_text())
            if reset > time.time():
                limits = recorded["response"]["rate_limits"]
                limits["five_hour"]["utilization"] = 100
                limits["five_hour"]["resets_at"] = datetime.fromtimestamp(reset, timezone.utc).isoformat()
        if key == "context" and self.full:
            usage = dict(recorded["response"])
            usage["totalTokens"] = 150_001
            usage["maxTokens"] = 400_000
            usage["percentage"] = 37.5
            recorded = {**recorded, "response": usage}
        self.emit({"type": "control_response", "response": {**recorded, "request_id": request_id}})
        return subtype == "interrupt"

    def wait_for(self, request_id):
        """Waits for the app's answer to our control request `request_id`, answering its own meanwhile."""
        while True:
            line = self.read_line(3600, pending=False)
            if line is None:
                continue
            if line.get("type") == "control_response" and line.get("response", {}).get("request_id") == request_id:
                return line
            if line.get("type") == "control_request":
                if self.answer(line):
                    return None
            else:
                self.arrived(line)

    def interrupted(self, pause):
        """Waits for an interrupt, for up to `pause` seconds if given, answering other requests."""
        deadline = None if pause is None else time.time() + pause
        while True:
            left = None if deadline is None else max(0, deadline - time.time())
            line = self.read_line(left, pending=False)
            if line is None:
                return False
            if line.get("type") == "control_request":
                if self.answer(line):
                    return True
            else:
                self.arrived(line)

    def own(self, line, recorded_id):
        text = json.dumps(line).replace(recorded_id, self.id) if recorded_id else json.dumps(line)
        line = json.loads(text)
        if line.get("type") == "system" and line.get("subtype") == "init":
            line["cwd"] = self.cwd
        return line

    def end(self, text="Stopped."):
        self.emit({"type": "result", "subtype": "success", "is_error": False, "result": text,
                   "session_id": self.id, "stop_reason": "end_turn"})
        self.emit({"type": "system", "subtype": "session_state_changed", "state": "idle", "session_id": self.id})

    def replay(self, name, fresh_requests=False):
        lines = load(name)
        if fresh_requests:
            # Give reissued requests and their tool calls fresh ids, as a new CLI process does.
            for line in lines:
                if line.get("type") == "control_request":
                    for previous in (line["request_id"], line["request"]["tool_use_id"]):
                        replacement = str(uuid.uuid4())
                        lines = [json.loads(json.dumps(entry).replace(previous, replacement)) for entry in lines]
        if name == "limit":
            reset = int(time.time()) + (2 if self.brief_limit else 3600)
            if self.limit_file:
                self.limit_file.write_text(str(reset))
            lines = [json.loads(json.dumps(line).replace("1796144400", str(reset))) for line in lines]
        if name == "spend-limit":
            if self.spend_until <= time.time():
                self.spend_until = int(time.time()) + 3600
                if self.spend_file:
                    self.spend_file.write_text(str(self.spend_until))
            lines = [json.loads(json.dumps(line).replace("1796649000", str(self.spend_until))) for line in lines]
        recorded = next((line.get("session_id") for line in lines if line.get("session_id")), None)
        for line in lines:
            if line.get("type") == "control_response":
                continue
            line = self.own(line, recorded)
            self.emit(line)
            if line.get("type") == "control_request":
                answer = self.wait_for(line["request_id"])
                if answer is None:
                    return self.end()
                behavior = answer.get("response", {}).get("response", {}).get("behavior")
                if behavior == "deny":
                    return self.denied(line)
            elif self.interrupted(0.02):
                return self.end()
        return None

    def questions(self):
        """question.jsonl's turn asking QUESTIONS instead of its one: the tool's result and the reply
        then say what the app answered, "Answers: <question>=<answer>; …"."""
        lines = [line for line in load("question")
                 if line.get("event", {}).get("delta", {}).get("type") != "input_json_delta"]
        # Fresh ids for the request and its tool call each time, as each question asked has.
        for line in [line for line in lines if line.get("type") == "control_request"]:
            for previous in (line["request_id"], line["request"]["tool_use_id"]):
                replacement = str(uuid.uuid4())
                lines = [json.loads(json.dumps(entry).replace(previous, replacement)) for entry in lines]
        recorded = next((line.get("session_id") for line in lines if line.get("session_id")), None)
        summary = None
        for line in lines:
            if line.get("type") == "control_response":
                continue
            line = self.own(line, recorded)
            if line.get("type") == "control_request":
                line["request"]["input"] = {"questions": QUESTIONS}
            elif line.get("type") == "assistant":
                for block in line["message"]["content"]:
                    if block.get("type") == "tool_use":
                        block["input"] = {"questions": QUESTIONS}
                    elif block.get("type") == "text" and summary:
                        block["text"] = summary
            elif summary and line.get("type") == "user":
                content = line["message"]["content"][0]
                content["content"] = f"Your questions have been answered: {summary}"
                line.pop("tool_use_result", None)
            elif summary and line.get("event", {}).get("delta", {}).get("type") == "text_delta":
                line["event"]["delta"]["text"] = summary
            elif summary and isinstance(line.get("result"), str):
                line["result"] = summary
            self.emit(line)
            if line.get("type") == "control_request":
                answer = self.wait_for(line["request_id"])
                if answer is None:
                    return self.end()
                decision = answer.get("response", {}).get("response", {})
                if decision.get("behavior") == "deny":
                    return self.denied(line)
                answers = decision.get("updatedInput", {}).get("answers", {})
                summary = "Answers: " + "; ".join(f"{question}={given}" for question, given in answers.items())
            elif self.interrupted(0.02):
                return self.end()
        return None

    def held_answers(self, text):
        """What the restart message says the user decided on the questions held through the restart
        (`- "<question>": {"picked": [...], "typed": "..."}`), as questions() reports it."""
        given = []
        for line in text.split(HELD_NOTE, 1)[1].splitlines():
            if not line.startswith("- "):
                continue
            question, end = json.JSONDecoder().raw_decode(line[2:])
            answer = json.loads(line[2 + end:].lstrip(": ")) or {}
            parts = [part.strip() for part in [*answer.get("picked", []), answer.get("typed", "")] if part.strip()]
            given.append(f"{question}={', '.join(parts)}")
        return "Answers: " + "; ".join(given)

    def plan_first(self):
        """question.jsonl's turn asking to approve PLAN with ExitPlanMode instead of its question:
        approved, the reply "Going ahead with the plan.\""""
        lines = [line for line in load("question")
                 if line.get("event", {}).get("delta", {}).get("type") != "input_json_delta"]
        for line in [line for line in lines if line.get("type") == "control_request"]:
            for previous in (line["request_id"], line["request"]["tool_use_id"]):
                replacement = str(uuid.uuid4())
                lines = [json.loads(json.dumps(entry).replace(previous, replacement)) for entry in lines]
        recorded = next((line.get("session_id") for line in lines if line.get("session_id")), None)
        approved = False
        reply = "Going ahead with the plan."
        for line in lines:
            if line.get("type") == "control_response":
                continue
            line = self.own(line, recorded)
            if line.get("type") == "control_request":
                line["request"]["tool_name"] = "ExitPlanMode"
                line["request"]["input"] = {"plan": PLAN}
            elif line.get("type") == "assistant":
                for block in line["message"]["content"]:
                    if block.get("type") == "tool_use":
                        block["name"] = "ExitPlanMode"
                        block["input"] = {"plan": PLAN}
                    elif block.get("type") == "text" and approved:
                        block["text"] = reply
            elif approved and line.get("type") == "user":
                line["message"]["content"][0]["content"] = "User has approved your plan."
                line.pop("tool_use_result", None)
            elif approved and line.get("event", {}).get("delta", {}).get("type") == "text_delta":
                line["event"]["delta"]["text"] = reply
            elif approved and isinstance(line.get("result"), str):
                line["result"] = reply
            self.emit(line)
            if line.get("type") == "control_request":
                answer = self.wait_for(line["request_id"])
                if answer is None:
                    return self.end()
                if answer.get("response", {}).get("response", {}).get("behavior") == "deny":
                    return self.denied(line)
                approved = True
            elif self.interrupted(0.02):
                return self.end()
        return None

    def denied(self, request):
        """The rest of a turn whose tool the app denied: the tool's error, then a short reply."""
        tool_id = request.get("request", {}).get("tool_use_id") or "toolu_denied"
        self.emit({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": tool_id, "is_error": True,
             "content": "The user doesn't want to proceed with this tool use."}]},
            "parent_tool_use_id": None, "session_id": self.id})
        return self.reply(["Understood,", "I", "won't", "run", "it."], 0.01)

    def say(self, text):
        """A message of the agent's own between its tool calls, streamed as Claude Code does."""
        for event in ({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
                      {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": text}},
                      {"type": "content_block_stop", "index": 0}):
            self.emit({"type": "stream_event", "event": event, "session_id": self.id, "parent_tool_use_id": None,
                       "uuid": str(uuid.uuid4())})
        self.emit({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": text}]},
                   "parent_tool_use_id": None, "session_id": self.id, "uuid": str(uuid.uuid4())})

    def work(self, *steps, multiline=False):
        """A Bash call of each of `steps` that is a number of seconds, and the agent's words for
        each that is a text, taking in what was sent meanwhile as each call ends, as Claude Code
        does; returns the texts taken in, or None if stopped."""
        taken = []
        number = 0
        for step in steps:
            if isinstance(step, str):
                self.say(step)
                continue
            number += 1
            tool_id = f"toolu_fake_{number}_{uuid.uuid4().hex[:8]}"
            command = f"sleep {step}"
            if multiline:
                command += "\nprintf 'Step complete'"
            self.emit({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "tool_use", "id": tool_id, "name": "Bash",
                 "input": {"command": command, "description": f"Step {number}"}}]},
                "parent_tool_use_id": None, "session_id": self.id, "uuid": str(uuid.uuid4())})
            if self.interrupted(step):
                return None
            self.emit({"type": "user", "message": {"role": "user", "content": [
                {"tool_use_id": tool_id, "type": "tool_result", "content": f"step {number} done", "is_error": False}]},
                "parent_tool_use_id": None, "session_id": self.id, "uuid": str(uuid.uuid4())})
            taken += self.take_in()
        return taken

    def reply(self, words, pause, work=None, *, multiline=False):
        """A reply of `words`, from reply.jsonl's shape; after `work` (durations of tool calls and
        the agent's words between them), if given."""
        lines = load("reply")
        recorded = next((line.get("session_id") for line in lines if line.get("session_id")), None)
        for line in lines:
            if line.get("type") == "control_response":
                continue
            line = self.own(line, recorded)
            if work and line.get("type") == "stream_event":
                taken = self.work(*work, multiline=multiline)
                if taken is None:
                    return self.end()
                if taken:
                    words = words + ["Noted:"] + " / ".join(taken).split()
                work = None
            event = line.get("event", {})
            if event.get("type") == "content_block_delta":
                for index, word in enumerate(words):
                    event["delta"]["text"] = word if index == 0 else " " + word
                    self.emit(line)
                    if self.interrupted(pause):
                        return self.end()
                continue
            if line.get("type") == "assistant":
                line["message"]["content"] = [{"type": "text", "text": " ".join(words)}]
            if "result" in line and isinstance(line["result"], str):
                line["result"] = " ".join(words)
            self.emit(line)
        return None

    def background_job(self):
        """A turn that leaves a command running in the background, and the turn the agent
        takes by itself when it ends, with no message to start it."""
        task = f"bg_{uuid.uuid4().hex[:8]}"
        self.emit({"type": "system", "subtype": "task_started", "task_id": task, "task_type": "local_bash",
                   "description": "The job", "session_id": self.id})
        self.reply(["Started", "the", "job."], 0.01)
        if self.interrupted(2):
            return None
        self.emit({"type": "system", "subtype": "task_notification", "task_id": task, "status": "completed",
                   "summary": "passed", "session_id": self.id})
        return self.reply(["The", "job", "passed,", "going", "on:"] + [f"step {n}." for n in range(1, 31)], 0.3)

    def turn(self, message):
        text = text_of(message)
        notice = LIMIT_RESET + "\n"
        reset = text.startswith(notice)
        text = text.removeprefix(notice)
        lowered = text.lower()
        if re.match(r"Review (?:CR-|r)\d+: (?:changes requested|comments)\n\n", text):
            # Match fixture keywords in the review feedback, without the app's instructions at the end.
            lowered = text.rsplit("\n\n", 1)[0].lower()
        if "spend limit" in lowered or self.spend_until > time.time():
            return self.replay("spend-limit")
        if text.startswith(CONTINUATION):
            return self.reply(carried_on(text).split(), 0.01)
        if "Reply from thread " in text and "**Checked:** the index is ready." in text:
            return self.reply(["Noted."], 0.01)
        merge = re.search(r"Squash-merge (\S+) into (\S+) as one commit", text)
        review = re.search(r'review_answer with review "([\w-]+)"', text)
        ticket = re.search(r'task_complete with id "([\w-]+)"', text)
        if merge and (review or ticket):
            return self.reply(
                self.squash(*merge.groups(), review and review.group(1), ticket and ticket.group(1)).split(), 0.01)
        if "status-for-bot" in lowered:
            return self.reply([
                "**Checked:** the index is ready.",
                "\n\n- Read `README.md`.\n- Compared the current branch.\n- Ran the checks.",
                "\n\nThe full report is in the worker thread.",
            ], 0.01)
        # What a bot's worker asks it: noted, unless the bot is to bring it to the user.
        if FORWARDED in text:
            return self.replay("question") if "escalate" in lowered else self.reply(["Noted."], 0.01)
        if text.startswith(HANDOFF_REQUEST):
            if self.handoff_fails:
                return self.replay("error")
            gate = os.environ.get("AR_TEST_HANDOFF_GATE")
            while gate and not os.path.exists(gate):
                if self.interrupted(0.1):
                    return self.end()
            return self.reply(["Carry", "on:", "watch", "the", "index."], self.handoff_pause)
        if "fills" in lowered:
            self.full = True
            self.handoff_fails = "badly" in lowered
            if "until stopped" in lowered:
                self.handoff_pause = None
            elif "gradually" in lowered:
                self.handoff_pause = 1.5
        if "whereami" in lowered:
            return self.reply(["I", "am", "in", self.cwd + "."], 0.01)
        if "whichservers" in lowered:
            return self.reply(self.which_servers().split(), 0.01)
        found = re.search(r"findtool (.+)", text)
        if found:
            return self.find_tool(found.group(1).strip())
        called = re.search(r"calltool (\S+) (\S+) (.+)", text)
        if called:
            return self.call_through(called.group(1), called.group(2), {"text": called.group(3).strip()})
        if "whichsetup" in lowered:
            return self.reply(self.setup.split(), 0.01)
        if "planfirst" in lowered:
            return self.plan_first()
        if "serveit" in lowered:
            # A small server, started through Agent Hub's process_start as an agent would.
            started = self.call_tool("process_start", {
                "command": "python3 -u -m http.server 0 --bind 127.0.0.1", "name": "web"})
            return self.reply(started.split(), 0.01)
        if "whoami" in lowered:
            return self.reply(f"I am {self.bot}.".split() if self.bot else ["I", "am", "nobody's", "bot."], 0.01)
        if text.startswith("Agent Hub restarted while you were working.") and self.resumed:
            if HELD_NOTE in text:
                return self.reply(self.held_answers(text).split(), 0.01)
            if "Reissue these unanswered requests" in text:
                if "AskUserQuestion:" in text and QUESTIONS[1]["question"] in text:
                    return self.questions()
                if "AskUserQuestion:" in text:
                    return self.replay("question", fresh_requests=True)
                if "Bash:" in text:
                    return self.replay("tool", fresh_requests=True)
            return self.reply(["Resumed", "session", self.id], 0.01)
        if text.startswith("Your last turn was cut short") and LIMIT_RESET in text:
            return self.reply(["Back", "at", "it."], 0.01)
        if reset and "count this notice" in text:
            return self.reply(f"Reset noted with: {text}".split(), 0.01)
        if "narrate" in lowered:
            last = 30 if "hold" in lowered else 1
            return self.reply(["The", "build", "passes."], 0.01, work=(1, 1, NARRATED[0], 1, NARRATED[1], 1, last))
        if "busy until stopped" in lowered:
            return self.reply(["Working."], None)
        if "busy" in lowered:
            return self.reply(["Done."], 0.01, work=(20, 4), multiline="multiline" in lowered)
        if "background job" in lowered:
            return self.background_job()
        if "slow" in lowered:
            return self.reply(["Working", "on", "it,", "slowly:"] + [f"step {n}." for n in range(1, 40)], 0.4)
        if "questions" in lowered:
            return self.questions()
        self.brief_limit = "briefly" in lowered
        for word, name in TURNS.items():
            if word in lowered:
                return self.replay(name)
        return self.reply(("OK: " + text).split(), 0.01)

    def run(self):
        while True:
            line = self.read_line(3600)
            if line is None:
                continue
            if line.get("type") == "control_request":
                self.answer(line)
            elif line.get("type") == "user":
                if line.get("uuid"):
                    self.lifecycle(line, "queued")
                    self.queued.append(line)
                else:
                    self.turn(line)
            # What was sent during the turn and not taken in: a turn of its own.
            while self.queued and not self.pending:
                first = self.queued[0]
                texts = self.take_in()
                self.turn({**first, "message": {"role": "user", "content": "\n".join(texts)}})


def carried_on(text):
    """The reply to the handoff of a thread another agent started: who it takes over from,
    and the last thing that agent said, which stays as it is."""
    named = re.search(r"continuing work that (.+?) started", text)
    previous = named.group(1) if named else "another agent"
    said = re.findall(rf"^{re.escape(previous)}: (.+)$", text, re.M)
    return f"Carrying on after {previous}. Already done, not redone: {said[-1] if said else 'nothing yet'}"


def text_of(message):
    content = message.get("message", {}).get("content", "")
    if isinstance(content, list):
        return " ".join(block.get("text", "") for block in content if isinstance(block, dict))
    return str(content)


def main():
    args = sys.argv[1:]
    if "--version" in args or "-v" in args:
        print(f"{VERSION} (Claude Code)")
    elif args[:2] == ["auth", "status"]:
        print(json.dumps({"loggedIn": True, "authMethod": "claude.ai"}))
    elif args[:1] == ["mcp"]:
        print("No MCP servers configured.")
    else:
        Session(args).run()


if __name__ == "__main__":
    main()
