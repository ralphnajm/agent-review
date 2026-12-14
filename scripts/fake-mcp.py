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

With `--oauth` the server on `--http` is also its own authorization server, as
the MCP authorization spec has it: it answers 401 with a `resource_metadata`
link until sent a bearer token it issued, serves both discovery documents,
registers clients at /register, sends /authorize straight back to the redirect
with a code, and issues tokens at /token (checking PKCE and the redirect;
`--expires SECONDS` is how long an access token lasts, and refresh tokens
rotate). It appends one line to `--log FILE` for each `register`,
`grant=authorization_code` and `grant=refresh_token`, never the values; when
`--revoke FILE` exists, the access tokens are forgotten and the file removed.

`--http` answers each POST with JSON, or with `--events` as a stream of
server-sent events; with `--token VALUE` it answers 401 unless sent
`Authorization: Bearer VALUE`.
"""

import argparse
import base64
import hashlib
import http.server
import json
import os
import queue
import sys
import threading
import time
import urllib.parse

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


class Oauth:
    """The authorization server of `--oauth`."""

    def __init__(self, port, expires, log, revoke):
        self.base = f"http://127.0.0.1:{port}"
        self.expires, self.log, self.revoke = expires, log, revoke
        self.lock = threading.Lock()
        self.codes, self.access, self.refresh, self.count = {}, {}, set(), 0

    def note(self, line):
        if self.log:
            with open(self.log, "a") as file:
                file.write(line + "\n")

    def valid(self, header):
        with self.lock:
            if self.revoke and os.path.exists(self.revoke):
                self.access.clear()
                os.remove(self.revoke)
            expiry = self.access.get(header.removeprefix("Bearer "))
            return header.startswith("Bearer ") and expiry is not None and expiry > time.time()

    def issue(self):
        self.count += 1
        access, refresh = f"at-{self.count}", f"rt-{self.count}"
        self.access[access] = time.time() + self.expires
        self.refresh.add(refresh)
        return {"access_token": access, "refresh_token": refresh, "token_type": "Bearer", "expires_in": self.expires}

    def resource_metadata(self):
        return {"resource": self.base + "/mcp", "authorization_servers": [self.base]}

    def server_metadata(self):
        return {"issuer": self.base, "authorization_endpoint": self.base + "/authorize",
                "token_endpoint": self.base + "/token", "registration_endpoint": self.base + "/register",
                "response_types_supported": ["code"], "grant_types_supported": ["authorization_code", "refresh_token"],
                "code_challenge_methods_supported": ["S256"], "token_endpoint_auth_methods_supported": ["none"]}

    def authorize(self, query):
        q = {k: v[0] for k, v in urllib.parse.parse_qs(query).items()}
        with self.lock:
            self.count += 1
            code = f"code-{self.count}"
            self.codes[code] = (q.get("code_challenge", ""), q.get("redirect_uri", ""))
        return q.get("redirect_uri", "") + "?" + urllib.parse.urlencode({"code": code, "state": q.get("state", "")})

    def token(self, form):
        f = {k: v[0] for k, v in urllib.parse.parse_qs(form).items()}
        with self.lock:
            if f.get("grant_type") == "authorization_code" and f.get("code") in self.codes:
                challenge, redirect = self.codes.pop(f["code"])
                digest = base64.urlsafe_b64encode(hashlib.sha256(f.get("code_verifier", "").encode()).digest())
                if digest.decode().rstrip("=") == challenge and f.get("redirect_uri") == redirect:
                    self.note("grant=authorization_code")
                    return 200, self.issue()
            elif f.get("grant_type") == "refresh_token" and f.get("refresh_token") in self.refresh:
                self.refresh.discard(f["refresh_token"])
                self.note("grant=refresh_token")
                return 200, self.issue()
        return 400, {"error": "invalid_grant", "error_description": "The grant is not valid."}


def serve(notes, port, events, legacy, token, oauth=None):
    streams = []

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def refused(self):
            if oauth and not oauth.valid(self.headers.get("Authorization", "")):
                self.send_response(401)
                self.send_header("WWW-Authenticate", 'Bearer resource_metadata="'
                                 + oauth.base + '/.well-known/oauth-protected-resource"')
                self.send_header("Content-Length", "0")
                self.end_headers()
                return True
            if token and self.headers.get("Authorization") != f"Bearer {token}":
                self.send_response(401)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return True
            return False

        def json(self, status, value):
            body = json.dumps(value).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            path = urllib.parse.urlsplit(self.path)
            if oauth and path.path.startswith("/.well-known/oauth-protected-resource"):
                return self.json(200, oauth.resource_metadata())
            if oauth and path.path.startswith("/.well-known/oauth-authorization-server"):
                return self.json(200, oauth.server_metadata())
            if oauth and path.path == "/authorize":
                self.send_response(302)
                self.send_header("Location", oauth.authorize(path.query))
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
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
            if oauth and self.path == "/register":
                oauth.note("register")
                return self.json(201, {"client_id": "client-1", **json.loads(body)})
            if oauth and self.path == "/token":
                return self.json(*oauth.token(body.decode()))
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
    parser.add_argument("--oauth", action="store_true")
    parser.add_argument("--expires", type=int, default=3600)
    parser.add_argument("--log")
    parser.add_argument("--revoke")
    args = parser.parse_args()
    notes = Notes(args.name, args.extra)
    if args.http or args.sse:
        port = args.http or args.sse
        oauth = Oauth(port, args.expires, args.log, args.revoke) if args.oauth else None
        serve(notes, port, args.events, bool(args.sse), args.token, oauth)
    else:
        stdio(notes)


if __name__ == "__main__":
    main()
