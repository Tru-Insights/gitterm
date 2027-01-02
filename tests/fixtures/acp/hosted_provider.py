#!/usr/bin/python3
import json
import os
import sys
import subprocess
import time
from pathlib import Path

cwd = Path.cwd()
with (cwd / "launches").open("a") as log:
    log.write(f"{os.getpid()} {os.getppid()}\n")
if (cwd / "spawn-descendant").exists():
    descendant = subprocess.Popen(["/bin/sleep", "60"], stdin=subprocess.DEVNULL)
    (cwd / "descendant").write_text(str(descendant.pid))


def emit(**frame):
    print(json.dumps({"jsonrpc": "2.0", **frame}), flush=True)


def text(sid, kind, value):
    emit(method="session/update", params={"sessionId": sid, "update": {
        "sessionUpdate": kind, "content": {"type": "text", "text": value},
    }})


sid = "fixture-acp-session"
for line in sys.stdin:
    frame = json.loads(line)
    method = frame.get("method")
    if method:
        with (cwd / "methods").open("a") as log:
            log.write(f"{method}\n")
    params = frame.get("params", {})
    if method in {"session/load", "session/new"} and (cwd / "record-system-prompt").exists():
        with (cwd / "system-prompts").open("a") as log:
            log.write(json.dumps(params["systemPrompt"]["content"][0]["text"]) + "\n")
    result = {}
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {
            "loadSession": True, "mcpCapabilities": {"http": True},
            "_meta": {"antigravity": {"systemPrompt": {"append": True}}},
        }}
    elif method == "session/load":
        assert sid == params["sessionId"]
        text(sid, "user_message_chunk", "saved prompt")
        text(sid, "agent_message_chunk", "saved reply")
        result = {"sessionId": sid, "modes": {"currentModeId": "plan", "availableModes": [
            {"id": "plan", "name": "Plan"},
        ]}}
    elif method == "session/new":
        if (cwd / "exit-before-ready").exists():
            sys.exit(1)
        if (cwd / "pause-new-session").exists():
            (cwd / "new-session-entered").touch()
            while (cwd / "pause-new-session").exists():
                time.sleep(0.1)
        result = {"sessionId": sid, "modes": {"currentModeId": "default", "availableModes": [
            {"id": "default", "name": "Default"}, {"id": "plan", "name": "Plan"},
        ]}}
    elif method == "session/prompt":
        assert sid == params["sessionId"]
        if (cwd / "pause-prompt").exists():
            (cwd / "prompt-entered").touch()
            for _ in range(100):
                if not (cwd / "pause-prompt").exists():
                    break
                time.sleep(0.1)
        if params["prompt"] == [{"type": "text", "text": "delegation result once"}]:
            emit(id=frame["id"], result={"stopReason": "end_turn"})
            continue
        emit(method="session/request_permission", id=900, params={
            "sessionId": sid,
            "toolCall": {"toolCallId": "fixture-tool", "title": "Fixture tool", "kind": "execute"},
            "options": [{"optionId": "allow", "name": "Allow once", "kind": "allow_once"}],
        })
        answer = json.loads(sys.stdin.readline())
        if params["prompt"] == [{"type": "text", "text": "interrupt this turn"}]:
            assert answer["method"] == "session/cancel"
            assert answer["params"]["sessionId"] == sid
            outcome = json.loads(sys.stdin.readline())
            assert outcome["id"] == 900
            assert outcome["result"]["outcome"] == {"outcome": "cancelled"}
            emit(id=frame["id"], result={"stopReason": "cancelled"})
            continue
        assert answer["id"] == 900
        assert answer["result"]["outcome"] == {"outcome": "selected", "optionId": "allow"}
        text(sid, "agent_message_chunk", "ok")
        result = {"stopReason": "end_turn"}
    if "id" in frame:
        emit(id=frame["id"], result=result)

# Keep a crashed host's fixture child around long enough to test startup
# recovery. Ordinary shutdown and replacement providers use the same protocol.
for _ in range(100):
    if not (cwd / "keep-provider-after-eof").exists():
        break
    time.sleep(0.2)
