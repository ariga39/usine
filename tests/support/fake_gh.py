#!/usr/bin/env python3
"""Small stateful stand-in for the `gh api` calls Usine makes in tests."""

import json
import os
import sys
import urllib.parse


def fail(message, status=1):
    sys.stderr.write(json.dumps({"message": message}) + "\n")
    sys.exit(status)


def load_state():
    path = os.environ.get("GH_FAKE_STATE")
    if not path:
        fail("GH_FAKE_STATE is not set")
    with open(path, "r", encoding="utf-8") as handle:
        return path, json.load(handle)


def save_state(path, state):
    temporary = path + ".tmp"
    with open(temporary, "w", encoding="utf-8") as handle:
        json.dump(state, handle, indent=2, sort_keys=True)
        handle.write("\n")
    os.replace(temporary, path)


def parse_args():
    args = sys.argv[1:]
    if not args or args[0] != "api":
        fail("fake gh supports only `gh api`")
    method = "GET"
    endpoint = None
    fields = {}
    index = 1
    while index < len(args):
        value = args[index]
        if value == "--method":
            if index + 1 >= len(args):
                fail("missing --method value")
            method = args[index + 1]
            index += 2
        elif value == "-f":
            if index + 1 >= len(args) or "=" not in args[index + 1]:
                fail("missing -f key=value")
            key, field = args[index + 1].split("=", 1)
            fields[key] = field
            index += 2
        else:
            endpoint = value
            index += 1
    if endpoint is None:
        fail("missing endpoint")
    return method, endpoint, fields


def find_pull(state, number):
    for pull in state.get("pull_requests", []):
        if pull.get("number") == number:
            return pull
    fail("pull request not found", 3)


def main():
    path, state = load_state()
    method, endpoint, fields = parse_args()
    parsed = urllib.parse.urlsplit(endpoint)
    route = parsed.path.strip("/")
    query = urllib.parse.parse_qs(parsed.query)
    state.setdefault("api_calls", []).append(
        {"method": method, "route": route, "query": query, "fields": fields}
    )

    if route == "apps" or route.startswith("apps/"):
        slug = route.split("/", 1)[1] if "/" in route else ""
        app = state.get("apps", {}).get(slug)
        if app is None:
            fail("app not found", 3)
        print(json.dumps({"id": app["id"], "slug": slug}))
        save_state(path, state)
        return

    parts = route.split("/")
    if len(parts) < 4 or parts[0] != "repos":
        fail("unsupported route " + route)
    owner, repo = parts[1], parts[2]
    if owner != state.get("owner") or repo != state.get("repo"):
        fail("unexpected repository", 3)
    rest = parts[3:]

    if rest == ["pulls"] and method == "GET":
        branch = (query.get("head") or [""])[0].split(":", 1)[-1]
        pulls = [
            pull
            for pull in state.get("pull_requests", [])
            if pull.get("state") == "open"
            and pull.get("head", {}).get("ref") == branch
        ]
        print(json.dumps(pulls))
        save_state(path, state)
        return

    if rest == ["pulls"] and method == "POST":
        branch = fields.get("head", "")
        number = max(
            [pull.get("number", 0) for pull in state.get("pull_requests", [])] + [0]
        ) + 1
        pull = {
            "number": number,
            "html_url": "https://example.test/%s/%s/pull/%d" % (owner, repo, number),
            "state": "open",
            "merged": False,
            "merge_commit_sha": None,
            "head": {
                "ref": branch,
                "sha": state.get("head_sha", ""),
                "label": "%s:%s" % (owner, branch),
            },
            "base": {"ref": fields.get("base", "")},
            "title": fields.get("title", ""),
            "body": fields.get("body", ""),
        }
        state.setdefault("pull_requests", []).append(pull)
        print(json.dumps(pull))
        save_state(path, state)
        return

    if len(rest) >= 2 and rest[0] == "pulls":
        number = int(rest[1])
        pull = find_pull(state, number)
        if len(rest) == 2 and method == "GET":
            print(json.dumps(pull))
            save_state(path, state)
            return
        if rest[2:] == ["reviews"] and method == "GET":
            print(json.dumps(state.get("reviews", [])))
            save_state(path, state)
            return
        if rest[2:] == ["comments"] and method == "GET":
            print(json.dumps(state.get("review_comments", [])))
            save_state(path, state)
            return
        if rest[2:] == ["merge"] and method == "PUT":
            if state.get("merge_refused"):
                fail("repository rules refused the merge", 1)
            if fields.get("sha") != pull.get("head", {}).get("sha"):
                fail("expected head SHA does not match the live pull request", 1)
            pull["merged"] = True
            pull["state"] = "closed"
            pull["merge_commit_sha"] = state.get(
                "merge_commit_sha", "abcdef0123456789abcdef0123456789abcdef01"
            )
            state.setdefault("merge_calls", []).append(
                {"number": number, "sha": fields.get("sha"), "merge_method": fields.get("merge_method")}
            )
            print(
                json.dumps(
                    {
                        "merged": True,
                        "sha": pull["merge_commit_sha"],
                        "message": "Pull Request successfully merged",
                    }
                )
            )
            save_state(path, state)
            return

    if len(rest) >= 3 and rest[0] == "commits":
        sha = rest[1]
        if rest[2:] == ["check-runs"] and method == "GET":
            runs = [
                run
                for run in state.get("check_runs", [])
                if run.get("head_sha") in (None, sha)
            ]
            print(json.dumps({"total_count": len(runs), "check_runs": runs}))
            save_state(path, state)
            return
        if rest[2:] == ["statuses"] and method == "GET":
            print(json.dumps(state.get("statuses", [])))
            save_state(path, state)
            return

    if len(rest) >= 3 and rest[0] == "issues":
        number = int(rest[1])
        if rest[2:] == ["comments"] and method == "GET":
            print(json.dumps(state.get("issue_comments", [])))
            save_state(path, state)
            return
        if rest[2:] == ["comments"] and method == "POST":
            comments = state.setdefault("issue_comments", [])
            comment = {"id": 8000000000 + len(comments) + 1, "body": fields.get("body", "")}
            comments.append(comment)
            print(json.dumps(comment))
            save_state(path, state)
            return

    fail("unsupported route %s %s" % (method, route))


if __name__ == "__main__":
    main()
