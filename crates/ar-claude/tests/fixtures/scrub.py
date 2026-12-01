"""Keeps what the decoder reads from a recorded session, without personal data.

    scrub.py RECORDED.jsonl FIXTURE.jsonl DEMO_FOLDER

Record with a Claude Code config of its own (CLAUDE_CONFIG_DIR) in the
project demo.sh makes. What the session can use is cut to Claude Code's
built-ins and the demo project's own command, skill, subagent and MCP server;
the account's claude.ai connectors are cut to two with made-up names.
"""
import json, sys, os, re
src, dst, demo = sys.argv[1], sys.argv[2], sys.argv[3]
home = os.path.expanduser("~")
INIT_KEYS = {"type", "subtype", "session_id", "model", "cwd", "tools", "permissionMode", "claude_code_version", "uuid",
             "output_style", "slash_commands", "skills", "agents", "plugins", "mcp_servers"}
def scrub_text(s):
    s = s.replace(demo, "/home/user/demo").replace(home, "/home/user")
    s = re.sub(r"/tmp/claude-\d+", "/tmp/claude", s)
    s = re.sub(r"[\w.+-]+@[\w-]+\.[\w.]+", "user@example.com", s)
    return s
def walk(v):
    if isinstance(v, str): return scrub_text(v)
    if isinstance(v, list): return [walk(x) for x in v]
    if isinstance(v, dict): return {k: walk(x) for k, x in v.items()}
    return v
def mcp_servers(servers):
    """The project's servers, and two of the account's connectors under made-up names."""
    own = [s for s in servers if s.get("source") in ("project", "local")]
    account = [s for s in servers if s.get("source") == "claudeai"]
    kept = []
    for status in ("needs-auth", "pending", "connected", "failed"):
        found = next((s for s in account if s.get("status") == status), None)
        if found and len(kept) < 2:
            kept.append({**found, "name": f"claude.ai Example {chr(ord('A') + len(kept))}"})
    return own + kept
def tool_names(tools):
    """Connectors' tool names carry the connector's name; keep the session's own."""
    return [t for t in tools if not t.startswith("mcp__claude_ai_")]
messages = []
for line in open(src):
    try: messages.append(json.loads(line))
    except ValueError: continue

# The commands Claude Code itself has, and the demo project's, from the answer to initialize.
commands = next((m["response"]["response"].get("commands", []) for m in messages if m.get("type") == "control_response"
                 and m.get("response", {}).get("request_id") == "initialize"), [])
KEPT_COMMANDS = {c["name"] for c in commands if c.get("builtin") or c.get("description", "").endswith("(project)")}
DEMO_SKILLS = {"tidy"}
KEPT_AGENTS = {"general-purpose", "Explore", "Plan", "statusline-setup", "reviewer"}
def keep_commands(items): return [c for c in items if c.get("name") in KEPT_COMMANDS]
def keep_agents(items): return [a for a in items if (a.get("name") if isinstance(a, dict) else a) in KEPT_AGENTS]
def keep_signature(block):
    if isinstance(block, dict) and "signature" in block: block["signature"] = "signature"
    if isinstance(block, dict) and block.get("type") == "signature_delta": block["signature"] = "signature"

out = []
for m in messages:
    t, sub = m.get("type"), m.get("subtype")
    if t == "system" and sub and sub.startswith("hook"): continue
    if t == "system" and sub == "init":
        m = {k: v for k, v in m.items() if k in INIT_KEYS}
        m["mcp_servers"] = mcp_servers(m.get("mcp_servers", []))
        m["tools"] = tool_names(m.get("tools", []))
        m["slash_commands"] = [c for c in m.get("slash_commands", []) if c in KEPT_COMMANDS or c in DEMO_SKILLS]
        m["skills"] = [c for c in m.get("skills", []) if c in KEPT_COMMANDS or c in DEMO_SKILLS]
        m["agents"] = keep_agents(m.get("agents", []))
        m["plugins"] = [p for p in m.get("plugins", []) if p.get("path") == "builtin"]
    if t == "system" and sub == "commands_changed": m["commands"] = keep_commands(m.get("commands", []))
    if t == "system" and sub == "task_started": m["prompt"] = "The subagent's prompt."
    if t == "stream_event":
        event = m.get("event", {})
        keep_signature(event.get("delta")); keep_signature(event.get("content_block"))
    if t == "assistant":
        for block in m.get("message", {}).get("content") or []: keep_signature(block)
    if t == "control_response":
        r = m.get("response", {}); body = r.get("response") or {}
        rid = r.get("request_id")
        if rid == "initialize":
            r["response"] = {"models": body.get("models", []), "commands": keep_commands(body.get("commands", [])),
                             "agents": keep_agents(body.get("agents", []))}
        elif rid == "context": r["response"] = {k: body.get(k) for k in ("categories", "totalTokens", "maxTokens", "percentage")}
        elif rid == "settings": r["response"] = {"applied": {k: body.get("applied", {}).get(k) for k in ("model", "effort")}}
    out.append(json.dumps(walk(m), separators=(",", ":")))
open(dst, "w").write("\n".join(out) + "\n")
