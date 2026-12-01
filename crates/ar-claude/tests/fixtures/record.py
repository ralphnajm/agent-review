"""Records one Claude Code stream-json session the way Agent Hub drives it.

    record.py OUT.jsonl PROMPT [PROMPT...] [-- CLAUDE ARGS...]

Each prompt is sent once the turn before it has ended; tool requests are
allowed, and questions (AskUserQuestion) answered with each one's first option. After the last turn it asks for the context usage, then stops.
"""
import json, subprocess, sys
args = sys.argv[1:]
out_path = args.pop(0)
extra = args[args.index("--") + 1:] if "--" in args else []
prompts = args[:args.index("--")] if "--" in args else args
command = ["claude", "-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
           "--include-partial-messages", "--permission-prompt-tool", "stdio", *extra]
p = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
def send(obj):
    p.stdin.write(json.dumps(obj) + "\n"); p.stdin.flush()
def prompt(text):
    send({"type": "user", "message": {"role": "user", "content": text}})
send({"type": "control_request", "request_id": "initialize", "request": {"subtype": "initialize"}})
send({"type": "control_request", "request_id": "settings", "request": {"subtype": "get_settings"}})
pending = list(prompts)
prompt(pending.pop(0))
lines = []
for line in p.stdout:
    lines.append(line)
    try: msg = json.loads(line)
    except ValueError: continue
    if msg.get("type") == "control_request" and msg["request"].get("subtype") == "can_use_tool":
        tool_input = dict(msg["request"].get("input", {}))
        # Questions are answered with each one's first option, as Agent Hub answers them.
        if msg["request"].get("tool_name") == "AskUserQuestion":
            tool_input["answers"] = {q["question"]: q["options"][0]["label"] for q in tool_input.get("questions", [])}
        send({"type": "control_response", "response": {"subtype": "success", "request_id": msg["request_id"],
              "response": {"behavior": "allow", "updatedInput": tool_input}}})
    if msg.get("type") == "result":
        if pending:
            prompt(pending.pop(0))
        else:
            send({"type": "control_request", "request_id": "context", "request": {"subtype": "get_context_usage", "detail": "summary"}})
    if msg.get("type") == "control_response" and msg.get("response", {}).get("request_id") == "context":
        break
p.stdin.close()
try: p.wait(timeout=10)
except subprocess.TimeoutExpired: p.kill()
open(out_path, "w").writelines(lines)
print(out_path, len(lines), "lines")
