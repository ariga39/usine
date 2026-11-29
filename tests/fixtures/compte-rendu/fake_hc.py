#!/usr/bin/env python3
"""Sanitized herdr-core stand-in for delivery fixture tests."""
import json
import os
import signal
import subprocess
import sys
import time

state = os.environ["FAKE_HC_STATE"]
os.makedirs(state, exist_ok=True)


def path(name):
    return os.path.join(state, name + ".json")


def load(name):
    with open(path(name)) as handle:
        return json.load(handle)


def save(record):
    with open(path(record["name"]), "w") as handle:
        json.dump(record, handle)


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except OSError:
        return False


def append(name, entry):
    log = os.environ.get(name)
    if not log:
        return
    with open(log, "a") as handle:
        handle.write(json.dumps(entry, sort_keys=True) + "\n")


args = sys.argv[1:]
if not args:
    sys.exit(2)
command = args[0]

if command == "run":
    name = None
    labels = {}
    cwd = None
    argv = []
    i = 1
    while i < len(args):
        argument = args[i]
        if argument == "--name":
            name = args[i + 1]
            i += 2
        elif argument == "--label":
            key, value = args[i + 1].split("=", 1)
            labels[key] = value
            i += 2
        elif argument == "--cwd":
            cwd = args[i + 1]
            i += 2
        elif argument in ("--bg", "--json", "--no-parent", "--no-notify"):
            i += 1
        elif argument == "--":
            argv = args[i + 1:]
            break
        else:
            argv = args[i:]
            break
    if not name or not argv:
        sys.exit(2)
    append("FAKE_HC_LOG", {"name": name, "argv": argv, "cwd": cwd})
    process = subprocess.Popen(
        argv,
        cwd=cwd,
        env=os.environ,
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    record = {
        "name": name,
        "labels": labels,
        "pid": process.pid,
        "state": "live",
        "exit_code": None,
        "reason": None,
        "argv": argv,
        "cwd": cwd,
    }
    save(record)
    print(json.dumps(record))
    sys.exit(0)

if command == "send":
    append("FAKE_HC_SEND_LOG", {"name": args[1], "text": args[2]})
    print(json.dumps({"name": args[1], "sent": True}))
    sys.exit(0)

if command == "get":
    name = args[1]
    if not os.path.exists(path(name)):
        sys.stderr.write("no terminal\n")
        sys.exit(1)
    record = load(name)
    if record["state"] == "live" and not alive(record["pid"]):
        record["state"] = "finished"
        save(record)
    print(json.dumps(record))
    sys.exit(0)

if command == "kill":
    name = args[1]
    if os.path.exists(path(name)):
        record = load(name)
        if record["state"] == "live":
            try:
                os.killpg(record["pid"], signal.SIGTERM)
            except OSError:
                pass
            time.sleep(0.05)
            try:
                os.killpg(record["pid"], signal.SIGKILL)
            except OSError:
                pass
        record["state"] = "finished"
        record["reason"] = "killed"
        save(record)
    sys.exit(0)

if command == "rm":
    try:
        os.remove(path(args[1]))
    except FileNotFoundError:
        pass
    sys.exit(0)

if command == "ls":
    terminals = []
    for name in os.listdir(state):
        if name.endswith(".json"):
            terminals.append(load(name[:-5]))
    print(json.dumps({"terminals": terminals}))
    sys.exit(0)

sys.exit(2)
