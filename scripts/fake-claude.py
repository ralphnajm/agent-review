#!/usr/bin/env python3
"""A stand-in `claude` CLI for the headless UI checks (scripts/check-ui.sh),
answering the app the way Claude Code does, from the sessions recorded
under crates/ar-claude/tests/fixtures/<version>/. It never reaches a model.

    fake-claude.py --version        the recorded version
    fake-claude.py auth status      signed in
    fake-claude.py -p ...           a stream-json session

In a session, control requests (initialize, get_settings, get_usage,
get_context_usage) get the recorded answers under their request ids, and
each user message plays a recorded turn picked by a word in it:

    tool, permission   a Bash call that asks for permission (tool.jsonl)
    question           an AskUserQuestion (question.jsonl)
    thinking, subagent, error, limit, edit   the fixture of that name
    slow               a reply streamed a word every 0.4 s, for Stop and the queue
    anything else      the reply "OK: <the message>"

A permission or a question waits for the app's answer before the turn goes
on; a denied one ends with the tool's error and "Understood, I won't run it."
An interrupt (Stop) ends the turn at once. Keep these words out of messages
meant only as plain replies.
"""

import json
import os
import select
import sys
import time
import uuid

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
VERSION = os.environ.get("AR_FAKE_CLAUDE_VERSION", "2.1.332")
FIXTURES = os.environ.get("AR_FAKE_CLAUDE_FIXTURES", os.path.join(ROOT, "crates/ar-claude/tests/fixtures", VERSION))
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
        self.id = args[args.index("--resume") + 1] if "--resume" in args else str(uuid.uuid4())
        self.cwd = os.getcwd()
        self.answers = answers()
        self.buffer = b""
        self.pending = []

    def emit(self, line):
        sys.stdout.write(json.dumps(line) + "\n")
        sys.stdout.flush()

    def read_line(self, timeout):
        """The next line from the app, or None after `timeout` seconds; EOF ends the session."""
        if self.pending:
            return self.pending.pop(0)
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

    def answer(self, request):
        """Answers a control request; True if it was an interrupt."""
        request_id = request.get("request_id")
        subtype = request.get("request", {}).get("subtype")
        key = {"get_settings": "settings", "get_context_usage": "context", "get_usage": "usage"}.get(subtype, subtype)
        recorded = self.answers.get(key, {"subtype": "success", "response": {}})
        self.emit({"type": "control_response", "response": {**recorded, "request_id": request_id}})
        return subtype == "interrupt"

    def wait_for(self, request_id):
        """Waits for the app's answer to our control request `request_id`, answering its own meanwhile."""
        while True:
            line = self.read_line(3600)
            if line is None:
                continue
            if line.get("type") == "control_response" and line.get("response", {}).get("request_id") == request_id:
                return line
            if line.get("type") == "control_request":
                if self.answer(line):
                    return None
            else:
                self.pending.append(line)

    def interrupted(self, pause):
        """Answers what the app sent meanwhile; True if it asked to stop."""
        line = self.read_line(pause)
        while line is not None:
            if line.get("type") == "control_request":
                if self.answer(line):
                    return True
            else:
                self.pending.append(line)
                return False
            line = self.read_line(0)
        return False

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

    def replay(self, name):
        lines = load(name)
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

    def denied(self, request):
        """The rest of a turn whose tool the app denied: the tool's error, then a short reply."""
        tool_id = request.get("request", {}).get("tool_use_id") or "toolu_denied"
        self.emit({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": tool_id, "is_error": True,
             "content": "The user doesn't want to proceed with this tool use."}]},
            "parent_tool_use_id": None, "session_id": self.id})
        return self.reply(["Understood,", "I", "won't", "run", "it."], 0.01)

    def reply(self, words, pause):
        """A reply of `words`, from reply.jsonl's shape."""
        lines = load("reply")
        recorded = next((line.get("session_id") for line in lines if line.get("session_id")), None)
        for line in lines:
            if line.get("type") == "control_response":
                continue
            line = self.own(line, recorded)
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

    def turn(self, message):
        content = message.get("message", {}).get("content", "")
        if isinstance(content, list):
            text = " ".join(block.get("text", "") for block in content if isinstance(block, dict))
        else:
            text = str(content)
        lowered = text.lower()
        if "slow" in lowered:
            return self.reply(["Working", "on", "it,", "slowly:"] + [f"step {n}." for n in range(1, 40)], 0.4)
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
                self.turn(line)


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
