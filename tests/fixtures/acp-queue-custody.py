#!/usr/bin/python3 -I
"""Offline ACP peer that gates the first reply and can refuse a whole or partial successor."""
import fcntl
import json
import os
from pathlib import Path
import socket
import sys

sys.dont_write_bytecode = True
sys.path.insert(0, str(Path(__file__).resolve().parent / "scripts"))
from fixture_home import open_fixture_write, require_fixture_home

SESSION = "00000000-0000-4000-8000-000000000001"


def send(value):
    print(json.dumps({"jsonrpc": "2.0", **value}), flush=True)


def says(text, message):
    send({"method": "session/update", "params": {
        "sessionId": SESSION,
        "update": {"sessionUpdate": "agent_message_chunk", "messageId": message,
                   "content": {"type": "text", "text": text}},
    }})


def shrink_input():
    # The Linux tests' prompts exceed this pipe's capacity plus the prefix
    # read before closing it.
    fcntl.fcntl(sys.stdin.fileno(), fcntl.F_SETPIPE_SZ, 4096)


def read_incomplete_prompt():
    prefix = os.read(sys.stdin.fileno(), 4096)
    if not prefix or b"\n" in prefix:
        raise RuntimeError("expected an incomplete prompt")


def stop_turn(identifier, action, gate):
    """Answers the held prompt as stopped, which parks the queue. The next
    prompt finds the input closed (b), closed inside its frame (i), or taken
    in full by an agent that then exits (a)."""
    if action == b"b":
        os.close(sys.stdin.fileno())
    elif action == b"i":
        shrink_input()
    send({"id": identifier, "result": {"stopReason": "cancelled"}})
    if action == b"b":
        gate.recv(1)  # Until the test has sent the next prompt.
    elif action == b"i":
        read_incomplete_prompt()


def take_no_steer(action, gate):
    """Keeps the held turn running while what is steered into it finds the
    input closed (s), or stays incomplete as another response begins (t)."""
    if action == b"s":
        os.close(sys.stdin.fileno())
    else:
        shrink_input()
        send({"method": "session/update", "params": {
            "sessionId": SESSION,
            "update": {"sessionUpdate": "usage_update", "used": 12000, "size": 1048576},
        }})
    gate.sendall(b"k")
    if action == b"t":
        read_incomplete_prompt()
        says("Another response began.", "second-answer")
    gate.recv(1)  # Until the test has seen what it needs.


def main():
    require_fixture_home("HOME")
    gate = require_fixture_home("CAGENTS_ACP_QUEUE_CUSTODY_GATE")
    prompts = require_fixture_home("CAGENTS_ACP_QUEUE_CUSTODY_PROMPTS")
    first_prompt = True
    exit_on_prompt = False
    for line in sys.stdin:
        request = json.loads(line)
        method = request.get("method")
        if "id" not in request:
            continue
        identifier = request["id"]
        action = b"1"
        if method == "initialize":
            result = {
                "protocolVersion": 1,
                "agentInfo": {"name": "Offline ACP fixture", "version": "1.5.22"},
            }
        elif method == "session/new":
            result = {"sessionId": SESSION}
        elif method == "session/prompt":
            with open_fixture_write("CAGENTS_ACP_QUEUE_CUSTODY_PROMPTS", prompts, "a") as log:
                log.write(json.dumps(request) + "\n")
            if exit_on_prompt:
                return
            if first_prompt:
                first_prompt = False
                with socket.socket(socket.AF_UNIX) as release:
                    release.settimeout(30)
                    release.connect(str(gate))
                    says("The first prompt completed.", "first-answer")
                    action = release.recv(1)
                    if action == b"0":
                        os.close(sys.stdin.fileno())
                    elif action == b"p":
                        shrink_input()
                    elif action in (b"b", b"i", b"a"):
                        stop_turn(identifier, action, release)
                        if action != b"a":
                            return
                        exit_on_prompt = True
                        continue
                    elif action in (b"s", b"t"):
                        take_no_steer(action, release)
                        return
                    elif action != b"1":
                        return
            result = {"stopReason": "end_turn", "usage": {"inputTokens": 3, "outputTokens": 5}}
        else:
            send({"id": identifier, "error": {"code": -32601, "message": "Unsupported fixture method"}})
            continue
        send({"id": identifier, "result": result})
        if action == b"p":
            read_incomplete_prompt()
            os.close(sys.stdin.fileno())
        if action in (b"0", b"p"):
            return


if __name__ == "__main__":
    main()
