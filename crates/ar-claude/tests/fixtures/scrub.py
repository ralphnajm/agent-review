"""Keeps what the decoder reads from a recorded session, without personal data."""
import json, sys, os, re
src, dst, demo = sys.argv[1], sys.argv[2], sys.argv[3]
home = os.path.expanduser("~")
INIT_KEYS = {"type", "subtype", "session_id", "model", "cwd", "tools", "permissionMode", "claude_code_version", "uuid", "output_style"}
def scrub_text(s):
    s = s.replace(demo, "/home/user/demo").replace(home, "/home/user")
    s = re.sub(r"[\w.+-]+@[\w-]+\.[\w.]+", "user@example.com", s)
    return s
def walk(v):
    if isinstance(v, str): return scrub_text(v)
    if isinstance(v, list): return [walk(x) for x in v]
    if isinstance(v, dict): return {k: walk(x) for k, x in v.items()}
    return v
out = []
for line in open(src):
    try: m = json.loads(line)
    except ValueError: continue
    t, sub = m.get("type"), m.get("subtype")
    if t == "system" and sub and (sub.startswith("hook") or sub == "commands_changed"): continue
    if t == "system" and sub == "init": m = {k: v for k, v in m.items() if k in INIT_KEYS}
    if t == "control_response":
        r = m.get("response", {}); body = r.get("response") or {}
        rid = r.get("request_id")
        if rid == "initialize": r["response"] = {"models": body.get("models", [])}
        elif rid == "context": r["response"] = {k: body.get(k) for k in ("categories", "totalTokens", "maxTokens", "percentage")}
        elif rid == "settings": r["response"] = {"applied": {k: body.get("applied", {}).get(k) for k in ("model", "effort")}}
    out.append(json.dumps(walk(m), separators=(",", ":")))
open(dst, "w").write("\n".join(out) + "\n")
