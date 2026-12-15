#!/usr/bin/env python3
"""Fixture replies for Linear mutations, with the supplied comment ID echoed back."""
import json
import pathlib
import sys
import uuid

operation, mode, state_path, fixtures_path = sys.argv[1:]
state = pathlib.Path(state_path)
fixtures = pathlib.Path(fixtures_path)
line = next(line for line in sys.stdin if line.startswith("data = "))
variables = json.loads(json.loads(line.removeprefix("data = ")))["variables"]


def reply(data, status=200):
    print(json.dumps(data))
    print(status, end="")


def fixture(name, status=200):
    reply(json.loads((fixtures / name).read_text()), status)


with (state / "linear-mutations.jsonl").open("a") as log:
    print(json.dumps({"operation": operation, "variables": variables}), file=log)

if mode == "reject":
    fixture("mutation_rejected.json", 403)
elif mode == "limited":
    print((fixtures / "ratelimited.json").read_text().rstrip())
    print("retry-after:17\n429", end="")
elif operation == "IssueUpdate":
    if variables["input"].get("title") == "Sent from Agent Hub":
        (state / "linear-title-sent").touch()
    fixture("issue_update.json")
elif operation == "CommentUpdate":
    fixture("comment_update.json")
elif operation == "CommentCreate":
    fields = variables["input"]
    comment = fields["id"]
    assert uuid.UUID(comment).version == 4
    marker = state / f"linear-comment-{comment}"
    node = {"id": comment, "url": f"https://linear.app/example/issue/WW-1#comment-{comment}"}
    if marker.exists():
        fixture("comment_duplicate.json", 400)
    else:
        marker.write_text(json.dumps({**node, "issue": {"id": fields["issueId"]}}))
        if mode == "lose-ack":
            print("curl: (28) The fixture lost the acknowledgement", file=sys.stderr)
            sys.exit(28)
        reply({"data": {"commentCreate": {"success": True, "comment": node}}})
elif operation == "IssueCreate":
    fields = variables["input"]
    issue = fields["id"]
    assert uuid.UUID(issue).version == 4
    marker = state / f"linear-issue-{issue}"
    node = json.loads((fixtures / "issue_create.json").read_text())["data"]["issueCreate"]["issue"]
    node["id"] = issue
    node["identifier"] = f"WW-{77 + len(list(state.glob('linear-issue-*')))}"
    node["url"] = f"https://linear.app/example/issue/{node['identifier']}"
    node["team"] = {"id": fields["teamId"]}
    if marker.exists():
        fixture("issue_create_duplicate.json", 400)
    else:
        marker.write_text(json.dumps(node))
        if mode == "lose-ack":
            print("curl: (28) The fixture lost the acknowledgement", file=sys.stderr)
            sys.exit(28)
        reply({"data": {"issueCreate": {"success": True, "issue": node}}})
elif operation == "FindIssue":
    marker = state / f"linear-issue-{uuid.UUID(variables['id'])}"
    reply({"data": {"issue": json.loads(marker.read_text())}})
elif operation == "IssueArchive":
    fixture("issue_archive.json")
elif operation == "IssueUnarchive":
    fixture("issue_unarchive.json")
elif operation == "FindComment":
    marker = state / f"linear-comment-{uuid.UUID(variables['id'])}"
    reply({"data": {"comment": json.loads(marker.read_text())}})
