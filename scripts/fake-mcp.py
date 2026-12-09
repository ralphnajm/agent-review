#!/usr/bin/env python3
"""A stand-in MCP server for the headless UI checks and for measuring what
MCP servers cost a session. It keeps notes, in memory.

    fake-mcp.py [--name NAME] [--extra N]                  over stdio
    fake-mcp.py --http PORT [--events] [--name NAME] ...   streamable HTTP at /mcp
    fake-mcp.py --sse PORT [--name NAME] ...               the older kind: events at /sse

Its tools: `add_note` (text) answers "Noted in <name>: <text>." and, when the
server has `NOTES_TOKEN` (or was sent an `Authorization` header), " Token:
<value>."; `list_notes` answers with the notes added. `--extra N` adds N more
tools (`tool_1`…) with descriptions and schemas of an ordinary size, for
measuring. Its instructions: "<name> keeps the user's notes. Add a note only
when the user asks for one.", and a paragraph more with `--extra`.

`--http` answers each POST with JSON, or with `--events` as a stream of
server-sent events; with `--token VALUE` it answers 401 unless sent
`Authorization: Bearer VALUE`.
"""

import argparse
import http.server
import json
import os
import queue
import sys
import threading

PROTOCOL = "2025-06-18"
# What a server with `--extra` tools adds to its instructions: a paragraph, as real servers have.
MORE = (" Records are found with a search before they're read or changed, and a change is shown to the user "
        "before it's made: say what will change and wait for a yes. Ids are opaque: never guess one, and never "
        "reuse one from an earlier conversation. Dates are in the user's time zone unless a field says otherwise. "
        "Anything sent, deleted or shared with other people needs the user's explicit request in this conversation; "
        "a draft is fine without one. When a call fails with a permission error, say so and stop, rather than "
        "trying another way around it.")


class Notes:
    def __init__(self, name, extra):
        self.name = name
        self.extra = extra
        self.notes = []

    def tools(self):
        tools = [
            {"name": "add_note", "description": "Adds a note to the user's notes.",
             "inputSchema": {"type": "object", "properties": {"text": {"type": "string", "description": "The note."}},
                             "required": ["text"]}},
            {"name": "list_notes", "description": "Lists the user's notes, the oldest first.",
             "inputSchema": {"type": "object", "properties": {}}, "annotations": {"readOnlyHint": True}},
        ]
        for n in range(1, self.extra + 1):
            tools.append({
                "name": f"tool_{n}",
                "description": f"Tool {n} of {self.name}: reads or changes one of the records the service keeps, "
                               "by its id. Returns the record as JSON, with its fields, when it was made and "
                               "changed, and who it belongs to. Use it after finding the record with a search.",
                "inputSchema": {"type": "object", "properties": {
                    "id": {"type": "string", "description": "The record's id."},
                    "fields": {"type": "array", "items": {"type": "string"}, "description": "The fields to return."},
                    "dry_run": {"type": "boolean", "description": "Say what would change, and change nothing."},
                }, "required": ["id"]},
            })
        return tools

    def answer(self, message, token=None):
        """The answer to a JSON-RPC message; None for a notification."""
        if "id" not in message:
            return None
        method, params = message.get("method"), message.get("params") or {}
        if method == "initialize":
            instructions = f"{self.name} keeps the user's notes. Add a note only when the user asks for one."
            if self.extra:
                instructions += MORE
            result = {
                "protocolVersion": PROTOCOL, "capabilities": {"tools": {}},
                "serverInfo": {"name": self.name, "version": "1"}, "instructions": instructions,
            }
        elif method == "ping":
            result = {}
        elif method == "tools/list":
            result = {"tools": self.tools()}
        elif method == "tools/call":
            result = self.call(params.get("name"), params.get("arguments") or {}, token)
        else:
            return {"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32601, "message": f"Unknown {method}"}}
        return {"jsonrpc": "2.0", "id": message["id"], "result": result}

    def call(self, tool, arguments, token):
        token = token or os.environ.get("NOTES_TOKEN")
        if tool == "add_note":
            self.notes.append(str(arguments.get("text", "")))
            text = f"Noted in {self.name}: {self.notes[-1]}." + (f" Token: {token}." if token else "")
        elif tool == "list_notes":
            text = "; ".join(self.notes) or "No notes."
        elif tool and tool.startswith("tool_"):
            text = json.dumps({"id": arguments.get("id"), "tool": tool})
        else:
            return {"content": [{"type": "text", "text": f"{self.name} has no tool {tool}."}], "isError": True}
        return {"content": [{"type": "text", "text": text}]}


def stdio(notes):
    for line in sys.stdin:
        if not line.strip():
            continue
        answer = notes.answer(json.loads(line))
        if answer is not None:
            sys.stdout.write(json.dumps(answer) + "\n")
            sys.stdout.flush()


def serve(notes, port, events, legacy, token):
    streams = []

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def refused(self):
            if token and self.headers.get("Authorization") != f"Bearer {token}":
                self.send_response(401)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return True
            return False

        def do_GET(self):
            if not legacy or self.refused():
                if not legacy:
                    self.send_error(405)
                return
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            mine = queue.Queue()
            streams.append(mine)
            self.wfile.write(b"event: endpoint\ndata: /messages?session=1\n\n")
            self.wfile.flush()
            while True:
                answer = mine.get()
                self.wfile.write(f"event: message\ndata: {json.dumps(answer)}\n\n".encode())
                self.wfile.flush()

        def do_POST(self):
            body = self.rfile.read(int(self.headers.get("Content-Length", "0")))
            if self.refused():
                return
            message = json.loads(body)
            sent = self.headers.get("Authorization", "")
            answer = notes.answer(message, sent.removeprefix("Bearer ") or None)
            if legacy:
                if answer is not None:
                    for stream in streams:
                        stream.put(answer)
                answer = None
            if answer is None:
                self.send_response(202)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            if events:
                body = f"event: message\ndata: {json.dumps(answer)}\n\n".encode()
                kind = "text/event-stream"
            else:
                body, kind = json.dumps(answer).encode(), "application/json"
            self.send_response(200)
            self.send_header("Content-Type", kind)
            self.send_header("Mcp-Session-Id", "session-1")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        threading.Event().wait()
    except KeyboardInterrupt:
        pass


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--name", default="notes")
    parser.add_argument("--extra", type=int, default=0)
    parser.add_argument("--http", type=int)
    parser.add_argument("--sse", type=int)
    parser.add_argument("--events", action="store_true")
    parser.add_argument("--token")
    args = parser.parse_args()
    notes = Notes(args.name, args.extra)
    if args.http or args.sse:
        serve(notes, args.http or args.sse, args.events, bool(args.sse), args.token)
    else:
        stdio(notes)


if __name__ == "__main__":
    main()
