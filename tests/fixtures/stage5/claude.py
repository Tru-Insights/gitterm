#!/usr/bin/python3
import json
import os
import signal
import sys
import time

root = os.path.dirname(os.path.realpath(sys.argv[0]))
if os.path.basename(root) == "preset-bin":
    root = os.path.dirname(root)
argv = sys.argv[1:]

def argument(name):
    for index, value in enumerate(argv):
        if value == name:
            return argv[index + 1]
        if value.startswith(name + "="):
            return value.split("=", 1)[1]
    return None

if argument("--output-format") == "stream-json":
    for line in sys.stdin:
        frame = json.loads(line)
        if frame.get("type") == "control_request":
            print(json.dumps({"type":"control_response","response":{
                "subtype":"success", "request_id":frame["request_id"], "response":{}}}), flush=True)
            if frame["request"].get("subtype") == "initialize":
                print(json.dumps({"type":"system","subtype":"init","session_id":"stage5-parent",
                                  "tools":[],"mcp_servers":[],"model":"opus","permissionMode":"auto"}),flush=True)
        elif frame.get("type") == "user":
            with open(os.path.join(root,"parent-input.jsonl"), "a") as log:
                log.write(json.dumps(frame)+"\n")
            print(json.dumps({"type":"result","subtype":"success","is_error":False,
                              "result":"Received.","session_id":"stage5-parent"}),flush=True)
    sys.exit(0)

conversation = argument("--resume") or argument("--session-id")
stage = "resume" if argument("--resume") is not None else "launch"
checkout = os.getcwd()
kind = os.path.basename(checkout)
escaped = kind == "checkout"
detach_between_scans = escaped and stage == "launch" and os.path.exists(os.path.join(root, "fast-orphan"))
provider = os.getpid()
if detach_between_scans:
    receipts = os.path.join(root, "agent", "worker-exit-receipts")
    marker = os.environ["GITTERM_V6_WORKER_ATTEMPT"]
    def watched():
        for name in os.listdir(receipts):
            if not name.endswith(".json"):
                continue
            with open(os.path.join(receipts, name)) as file:
                tracking = json.load(file).get("tracking", {})
            if tracking.get("marker") == marker and str(os.getpgrp()) in tracking["groups"]:
                return True
        return False
    while not watched():
        time.sleep(0.005)
child = os.fork()
if child == 0:
    if escaped:
        os.setsid()
    else:
        os.setpgid(0, 0)
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    if detach_between_scans:
        intermediate = os.getpid()
        if os.fork() != 0:
            os._exit(0)
        while os.getppid() == intermediate:
            time.sleep(0.001)
        os.chdir(root)
    prefix = "" if kind == "checkout" else kind + "-"
    path = os.path.join(root, prefix + stage + ".json")
    with open(path + ".tmp", "w") as out:
        json.dump({"child":os.getpid(), "provider":provider, "parent":os.getppid(),
                   "group":os.getpgrp(), "conversation":conversation,
                   "executable":sys.argv[0], "argv":argv,
                   "url":os.environ["GITTERM_V6_TASK_MCP_URL"],
                   "token":os.environ["GITTERM_V6_TASK_MCP_TOKEN"]},out)
    os.rename(path + ".tmp", path)
    if escaped:
        filename = os.path.join(checkout, stage + "-writes.txt")
        until = time.monotonic() + 90
        while time.monotonic() < until:
            with open(filename, "a") as out:
                out.write("worker write\n")
            time.sleep(0.05)
        sys.exit(0)
    while True:
        signal.pause()
if detach_between_scans:
    os.waitpid(child, 0)
while True:
    signal.pause()
