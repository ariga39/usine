#!/usr/bin/env python3
"""Sanitized loopback Forge used by delivery fixture tests.

The server derives a pull request's head SHA from a local bare Git repository
so that an ordinary push changes the observed exact head without test hooks.
"""
import argparse
import json
import os
import socketserver
import subprocess
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, urlparse

LOCK = threading.Lock()


def load(state_path):
    with open(state_path) as handle:
        return json.load(handle)


def save(state_path, state):
    temporary = state_path + ".tmp"
    with open(temporary, "w") as handle:
        json.dump(state, handle, indent=2, sort_keys=True)
    os.replace(temporary, state_path)


def log(state, entry):
    with open(state["log"], "a") as handle:
        handle.write(json.dumps(entry, sort_keys=True) + "\n")


def branch_head(state):
    repo = state.get("repo")
    branch = state.get("branch")
    if not repo or not branch:
        return None
    result = subprocess.run(
        ["git", "--git-dir", repo, "rev-parse", "--verify", f"refs/heads/{branch}"],
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        return None
    return result.stdout.strip()


def pull_body(state, pull):
    head = dict(pull["head"])
    head.setdefault("ref", state.get("branch", "usine/task"))
    derived = (
        branch_head(state)
        if pull.get("derive_head", True) and head.get("ref") == state.get("branch")
        else None
    )
    if derived:
        head["sha"] = derived
    return {
        "number": pull["number"],
        "state": pull.get("state", "open"),
        "merged": pull.get("merged", False),
        "head": head,
        "base": pull["base"],
        "merge_commit_sha": pull.get("merge_commit_sha"),
    }


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    state_path = None

    def log_message(self, *_args):
        pass

    def reply(self, status, value):
        payload = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def authorized(self, state):
        return self.headers.get("Authorization") == "Bearer " + state.get("token", "test-token")

    def read_body(self):
        length = int(self.headers.get("Content-Length", "0"))
        if not length:
            return {}
        return json.loads(self.rfile.read(length).decode())

    def do_GET(self):
        self.dispatch("GET")

    def do_POST(self):
        self.dispatch("POST")

    def do_PUT(self):
        self.dispatch("PUT")

    def dispatch(self, method):
        state = load(self.state_path)
        parsed = urlparse(self.path)
        path = parsed.path
        query = parse_qs(parsed.query)
        entry = {"method": method, "path": path, "query": query}
        parts = [part for part in path.split("/") if part]
        with LOCK:
            if not self.authorized(state):
                log(state, dict(entry, status=401))
                self.reply(401, {"message": "bad credentials"})
                return
            if len(parts) >= 3 and parts[0] == "repos":
                owner, name = parts[1], parts[2]
                rest = parts[3:]
                if rest and rest[0] == "pulls":
                    if method == "GET" and len(rest) == 1:
                        pulls = [pull_body(state, pull) for pull in state.get("pulls", [])]
                        head = query.get("head", [None])[0]
                        if head:
                            pulls = [
                                pull
                                for pull in pulls
                                if pull["head"]["repo"]["owner"]["login"] + ":" + pull["head"]["ref"] == head
                            ]
                        pulls = [pull for pull in pulls if pull["state"] == "open"]
                        log(state, dict(entry, status=200))
                        self.reply(200, pulls)
                        return
                    if method == "POST" and len(rest) == 1:
                        body = self.read_body()
                        entry["body"] = body
                        number = state.get("next_number", 1)
                        pulls = state.setdefault("pulls", [])
                        pull = {
                            "number": number,
                            "state": "open",
                            "merged": False,
                            "head": {
                                "ref": body["head"],
                                "sha": state.get("placeholder_sha", "0" * 40),
                                "repo": {
                                    "name": name,
                                    "owner": {"login": owner},
                                },
                            },
                            "base": {
                                "ref": body["base"],
                                "sha": state.get("placeholder_sha", "0" * 40),
                                "repo": {
                                    "name": name,
                                    "owner": {"login": owner},
                                },
                            },
                        }
                        pulls.append(pull)
                        state["next_number"] = number + 1
                        log(state, dict(entry, status=201))
                        save(self.state_path, state)
                        self.reply(201, pull_body(state, pull))
                        return
                    if len(rest) == 2:
                        number = int(rest[1])
                        pulls = [pull for pull in state.get("pulls", []) if pull["number"] == number]
                        if not pulls:
                            log(state, dict(entry, status=404))
                            self.reply(404, {"message": "not found"})
                            return
                        pull = pulls[0]
                        if method == "GET":
                            log(state, dict(entry, status=200))
                            self.reply(200, pull_body(state, pull))
                            return
                    if len(rest) == 3 and rest[2] == "reviews" and method == "GET":
                        number = int(rest[1])
                        log(state, dict(entry, status=200))
                        self.reply(200, state.get("reviews", {}).get(str(number), []))
                        return
                    if (
                        len(rest) == 5
                        and rest[2] == "reviews"
                        and rest[4] == "comments"
                        and method == "GET"
                    ):
                        number = int(rest[1])
                        review_id = int(rest[3])
                        comments = state.get("review_comments", {}).get(str(number), {})
                        log(state, dict(entry, status=200))
                        self.reply(200, comments.get(str(review_id), []))
                        return
                    if len(rest) == 3 and rest[2] == "merge" and method == "PUT":
                        number = int(rest[1])
                        body = self.read_body()
                        entry["body"] = body
                        pulls = [pull for pull in state.get("pulls", []) if pull["number"] == number]
                        if not pulls:
                            log(state, dict(entry, status=404))
                            self.reply(404, {"message": "not found"})
                            return
                        pull = pulls[0]
                        merge = state.get("merge", {})
                        status = merge.get("status", 200)
                        if status != 200:
                            log(state, dict(entry, status=status))
                            self.reply(status, {"message": merge.get("message", "not mergeable")})
                            return
                        expected = branch_head(state)
                        if body.get("sha") != expected:
                            log(state, dict(entry, status=409))
                            self.reply(409, {"message": "head changed", "expected": expected})
                            return
                        pull["merged"] = True
                        pull["state"] = "closed"
                        pull["merge_commit_sha"] = "a" * 40
                        log(state, dict(entry, status=200))
                        save(self.state_path, state)
                        self.reply(200, {"merged": True, "sha": "a" * 40, "message": "merged"})
                        return
                if rest and rest[0] == "commits" and len(rest) == 3 and rest[2] == "check-runs":
                    sha = rest[1]
                    runs = state.get("check_runs", {}).get(sha, [])
                    log(state, dict(entry, status=200))
                    self.reply(200, {"total_count": len(runs), "check_runs": runs})
                    return
            log(state, dict(entry, status=404))
            self.reply(404, {"message": "not found"})


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--state", required=True)
    args = parser.parse_args()
    Handler.state_path = args.state

    class Server(ThreadingHTTPServer):
        def server_bind(self):
            socketserver.TCPServer.server_bind(self)
            self.server_name = "127.0.0.1"
            self.server_port = self.server_address[1]

    server = Server(("127.0.0.1", 0), Handler)
    print(json.dumps({"port": server.server_address[1]}), flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
