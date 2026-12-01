"""Records one Claude Code stream-json session the way Agent Review drives it."""
import json, subprocess, sys
out_path, prompt = sys.argv[1], sys.argv[2]
extra = sys.argv[3:]
args = ["claude", "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
        "--include-partial-messages", "--permission-prompt-tool", "stdio", *extra]
p = subprocess.Popen(args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
def send(obj):
    p.stdin.write(json.dumps(obj) + "\n"); p.stdin.flush()
send({"type": "control_request", "request_id": "initialize", "request": {"subtype": "initialize"}})
send({"type": "control_request", "request_id": "settings", "request": {"subtype": "get_settings"}})
send({"type": "user", "message": {"role": "user", "content": prompt}})
lines = []
asked_context = False
for line in p.stdout:
    lines.append(line)
    try: msg = json.loads(line)
    except ValueError: continue
    if msg.get("type") == "control_request" and msg["request"].get("subtype") == "can_use_tool":
        send({"type": "control_response", "response": {"subtype": "success", "request_id": msg["request_id"],
              "response": {"behavior": "allow", "updatedInput": msg["request"].get("input", {})}}})
    if msg.get("type") == "result" and not asked_context:
        asked_context = True
        send({"type": "control_request", "request_id": "context", "request": {"subtype": "get_context_usage", "detail": "summary"}})
    if msg.get("type") == "control_response" and msg.get("response", {}).get("request_id") == "context":
        break
p.stdin.close()
try: p.wait(timeout=10)
except subprocess.TimeoutExpired: p.kill()
open(out_path, "w").writelines(lines)
print(out_path, len(lines), "lines")
