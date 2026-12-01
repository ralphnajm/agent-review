"""Drives `codex app-server` through one scenario and records every line both ways.
   drive.py OUT.jsonl SCENARIO CWD [THREAD_ID]"""
import json, subprocess, sys, time, threading, queue, os
out, scenario, cwd = sys.argv[1], sys.argv[2], sys.argv[3]
resume_id = sys.argv[4] if len(sys.argv) > 4 else None

echo = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../../../ar-claude/tests/fixtures/echo_mcp.py")
p = subprocess.Popen(["codex", "app-server"], cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
log = open(out, "w")
lines = queue.Queue()
def reader():
    for line in p.stdout:
        log.write(json.dumps({"from": json.loads(line)}) + "\n"); log.flush(); lines.put(json.loads(line))
threading.Thread(target=reader, daemon=True).start()
next_id = [0]
def send(obj):
    log.write(json.dumps({"to": obj}) + "\n"); log.flush()
    p.stdin.write(json.dumps(obj) + "\n"); p.stdin.flush()
def request(method, params):
    next_id[0] += 1; send({"jsonrpc": "2.0", "id": next_id[0], "method": method, "params": params}); return next_id[0]
def wait(pred, timeout=180):
    end = time.time() + timeout
    while time.time() < end:
        try: m = lines.get(timeout=1)
        except queue.Empty: continue
        # Answer approvals as the scenario wants.
        if "method" in m and "id" in m and m["method"].endswith("requestApproval"):
            send({"jsonrpc": "2.0", "id": m["id"], "result": {"decision": "accept"}})
        if "method" in m and "id" in m and m["method"] == "mcpServer/elicitation/request":
            send({"jsonrpc": "2.0", "id": m["id"], "result": {"action": "accept"}})
        if pred(m): return m
    raise SystemExit(f"timed out in {scenario}")
def response(i): return lambda m: m.get("id") == i and ("result" in m or "error" in m)
i = request("initialize", {"clientInfo": {"name": "agent-hub-spike", "version": "0.0.0"}}); wait(response(i))
send({"jsonrpc": "2.0", "method": "initialized"})
if scenario == "reply":
    i = request("model/list", {}); wait(response(i))
    i = request("account/rateLimits/read", {}); wait(response(i))
start = {"cwd": cwd, "approvalPolicy": "untrusted", "sandbox": "workspace-write",
         "developerInstructions": "You're running inside Agent Hub. Keep replies short."}
if scenario == "mcp":
    start["config"] = {"mcp_servers": {"demo": {"command": "python3", "args": [echo], "default_tools_approval_mode": "approve"}},
                       "sandbox_workspace_write": {"writable_roots": ["/tmp/ar-codex-scratch"]}}
if resume_id:
    i = request("thread/resume", {"threadId": resume_id, "cwd": cwd}); r = wait(response(i))
else:
    i = request("thread/start", start); r = wait(response(i))
thread = r["result"]["thread"]["id"]
prompts = {
    "reply": "Reply with just: OK",
    "approval": "Run this shell command: echo hi > probe.txt . Then reply DONE.",
    "edit": "First make a short plan with your plan tool (two steps). Then create notes.txt containing hello, using your file editing tool. Then reply DONE.",
    "interrupt": "Run the shell command: sleep 60 ; then reply DONE.",
    "resume": "What exactly did I ask you in my first message? Quote it.",
    "mcp": "Call the echo tool of the demo MCP server with the text hi. Then write its result to /tmp/ar-codex-scratch/echo.txt with a shell command. Then reply DONE.",
}
i = request("turn/start", {"threadId": thread, "input": [{"type": "text", "text": prompts[scenario]}]})
r = wait(response(i))
turn = r.get("result", {}).get("turn", {}).get("id")
if scenario == "interrupt":
    wait(lambda m: m.get("method") == "item/started" and m["params"]["item"].get("type") == "commandExecution")
    time.sleep(2)
    i = request("turn/interrupt", {"threadId": thread, "turnId": turn}); wait(response(i))
wait(lambda m: m.get("method") == "turn/completed")
time.sleep(1)
p.stdin.close()
try: p.wait(timeout=10)
except subprocess.TimeoutExpired: p.kill()
print(scenario, "thread", thread)
