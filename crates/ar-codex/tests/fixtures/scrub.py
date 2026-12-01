"""Makes a fixture from a recorded `codex app-server` session: only the server's lines
the decoder reads, with only the fields it reads, and no personal data.

    scrub.py RECORDED.jsonl FIXTURE.jsonl DEMO_FOLDER [--usage]

RECORDED is an Agent Hub trace (AGENT_HUB_TRACE=1, lines {"to": "<json>"} and
{"from": "<json>"}) or a recording with objects in place of the strings. Request ids
are renumbered to the adapter's own order (initialize 1, model/list 2, the thread 3,
then turns), so a fixture replays through the decoder whatever made it. With
--usage it keeps only what the usage probe reads: the answers to initialize (1)
and account/rateLimits/read (2).
"""
import json, os, re, sys

src, dst, demo = sys.argv[1], sys.argv[2], sys.argv[3]
usage = "--usage" in sys.argv[4:]
home = os.path.expanduser("~")
ORDER = {"initialize": 1, "model/list": 2, "thread/start": 3, "thread/resume": 3, "skills/list": 4, "mcpServerStatus/list": 5}
# The usage probe's own request, left out of a session's fixture.
SKIPPED = {"account/rateLimits/read"}
if usage:
    ORDER, SKIPPED = {"initialize": 1, "account/rateLimits/read": 2}, set()
# The MCP servers and skills a fixture keeps: Agent Hub's and the demo project's, Codex's own.
SERVERS = {"agent-hub", "demo"}
SKILL_SCOPES = {"repo", "system"}

def scrub_text(text):
    text = text.replace(demo, "/home/user/demo").replace(home, "/home/user")
    text = re.sub(r"/tmp/claude-\d+[^\s\"']*", "/tmp/scratch", text)
    return re.sub(r"[\w.+-]+@[\w-]+\.[\w.]+", "user@example.com", text)

def walk(value):
    if isinstance(value, str): return scrub_text(value)
    if isinstance(value, list): return [walk(item) for item in value]
    if isinstance(value, dict): return {key: walk(item) for key, item in value.items()}
    return value

def pick(value, keys):
    return {key: value[key] for key in keys if isinstance(value, dict) and key in value}

LIMITS = ("limitId", "limitName", "primary", "secondary", "credits", "planType")
ITEM = ("type", "id", "text", "command", "status", "exitCode", "aggregatedOutput", "changes", "server", "tool",
        "arguments", "result", "error", "query")
NOTIFIED = {
    "turn/started": lambda p: {"turn": pick(p.get("turn", {}), ("id", "status"))},
    "turn/completed": lambda p: {"turn": pick(p.get("turn", {}), ("id", "status", "error"))},
    "item/agentMessage/delta": lambda p: pick(p, ("itemId", "delta")),
    "item/reasoning/summaryTextDelta": lambda p: pick(p, ("itemId", "delta")),
    "item/reasoning/textDelta": lambda p: pick(p, ("itemId", "delta")),
    "item/started": lambda p: {"item": pick(p.get("item", {}), ITEM)},
    "item/completed": lambda p: {"item": pick(p.get("item", {}), ITEM)},
    "turn/plan/updated": lambda p: {"plan": p.get("plan", [])},
    "thread/tokenUsage/updated": lambda p: {"tokenUsage": {
        "last": pick(p.get("tokenUsage", {}).get("last", {}), ("totalTokens",)),
        "modelContextWindow": p.get("tokenUsage", {}).get("modelContextWindow")}},
    "thread/compacted": lambda p: {},
    "mcpServer/startupStatus/updated": lambda p: pick(p, ("name", "status")) if p.get("name") in SERVERS else None,
    "account/rateLimits/updated": lambda p: {"rateLimits": pick(p.get("rateLimits", {}), LIMITS)},
}
if usage:
    NOTIFIED = {}
ASKED = {
    "item/commandExecution/requestApproval": ("itemId", "command", "commandActions", "reason", "proposedExecpolicyAmendment"),
    "item/fileChange/requestApproval": ("itemId", "reason"),
}

def answer(kind, result):
    if kind == "model/list":
        return {"data": [pick(model, ("id", "model", "displayName", "supportedReasoningEfforts", "hidden", "isDefault", "defaultReasoningEffort"))
                         for model in result.get("data", [])]}
    if kind in ("thread/start", "thread/resume"):
        thread = result.get("thread", {})
        return {"thread": {"id": thread.get("id"), "environments": [pick(env, ("cwd",)) for env in thread.get("environments", [])]},
                **pick(result, ("model", "reasoningEffort"))}
    if kind == "skills/list":
        return {"data": [{"skills": [pick(skill, ("name", "description", "shortDescription", "path", "scope", "enabled"))
                                     for entry in result.get("data", []) for skill in entry.get("skills", [])
                                     if skill.get("scope") in SKILL_SCOPES]}]}
    if kind == "mcpServerStatus/list":
        return {"data": [{**pick(server, ("name", "runtimeStatus", "authStatus")), "tools": {name: {} for name in server.get("tools", {})}}
                         for server in result.get("data", []) if server.get("name") in SERVERS]}
    if kind == "account/rateLimits/read":
        return {**pick(result, ("ordinaryUsageAllowed",)), "rateLimits": pick(result.get("rateLimits", {}), LIMITS),
                "rateLimitsByLimitId": {key: pick(limits, LIMITS) for key, limits in result.get("rateLimitsByLimitId", {}).items()}}
    return {}

messages = []
for line in open(src):
    record = json.loads(line)
    (way, message), = record.items()
    messages.append((way, json.loads(message) if isinstance(message, str) else message))

ids, turns, out = {}, 5, []
for way, message in messages:
    method = message.get("method")
    if way == "to":
        if "id" in message and method:
            if method in SKIPPED:
                continue
            if method in ORDER:
                ids[message["id"]] = (ORDER[method], method)
            elif usage:
                continue
            else:
                turns += 1
                ids[message["id"]] = (turns, method)
        continue
    if "id" in message and method:
        if usage:
            continue
        if method in ASKED:
            out.append({"jsonrpc": "2.0", "id": message["id"], "method": method, "params": pick(message.get("params", {}), ASKED[method])})
        elif method == "mcpServer/elicitation/request":
            params = message.get("params", {})
            meta = pick(params.get("_meta", {}), ("codex_approval_kind", "tool_name", "tool_params"))
            out.append({"jsonrpc": "2.0", "id": message["id"], "method": method, "params": {"serverName": params.get("serverName"), "_meta": meta}})
        continue
    if "id" in message:
        if message["id"] not in ids: continue
        number, kind = ids[message["id"]]
        line = {"jsonrpc": "2.0", "id": number}
        if "error" in message: line["error"] = pick(message["error"], ("message",))
        else: line["result"] = answer(kind, message.get("result", {}))
        out.append(line)
        continue
    if method in NOTIFIED:
        params = NOTIFIED[method](message.get("params", {}))
        if params is not None:
            out.append({"jsonrpc": "2.0", "method": method, "params": params})

open(dst, "w").write("\n".join(json.dumps(walk(line), separators=(",", ":")) for line in out) + "\n")
print(dst, len(out), "lines")
