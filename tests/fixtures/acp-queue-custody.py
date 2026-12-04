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


def main():
    require_fixture_home("HOME")
    gate = require_fixture_home("CAGENTS_ACP_QUEUE_CUSTODY_GATE")
    prompts = require_fixture_home("CAGENTS_ACP_QUEUE_CUSTODY_PROMPTS")
    first_prompt = True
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
            if first_prompt:
                first_prompt = False
                with socket.socket(socket.AF_UNIX) as release:
                    release.settimeout(30)
                    release.connect(str(gate))
                    send({"method": "session/update", "params": {
                        "sessionId": SESSION,
                        "update": {"sessionUpdate": "agent_message_chunk", "messageId": "first-answer",
                                   "content": {"type": "text", "text": "The first prompt completed."}},
                    }})
                    action = release.recv(1)
                    if action == b"0":
                        os.close(sys.stdin.fileno())
                    elif action == b"p":
                        # The Linux test's prompt exceeds this pipe's capacity
                        # plus the prefix read before closing it.
                        fcntl.fcntl(sys.stdin.fileno(), fcntl.F_SETPIPE_SZ, 4096)
                    elif action != b"1":
                        return
            result = {"stopReason": "end_turn", "usage": {"inputTokens": 3, "outputTokens": 5}}
        else:
            send({"id": identifier, "error": {"code": -32601, "message": "Unsupported fixture method"}})
            continue
        send({"id": identifier, "result": result})
        if action == b"p":
            prefix = os.read(sys.stdin.fileno(), 4096)
            if not prefix or b"\n" in prefix:
                raise RuntimeError("expected an incomplete successor prompt")
            os.close(sys.stdin.fileno())
        if action in (b"0", b"p"):
            return


if __name__ == "__main__":
    main()
