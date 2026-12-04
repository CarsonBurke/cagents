#!/usr/bin/env python3
"""Replay a hello and one command operation over native-messaging stdio."""
import json
import os
from pathlib import Path
import struct
import sys

fixtures = Path(__file__).parent / "fixtures" / "native.json"
replay = json.loads(fixtures.read_text())
state = Path(os.environ["CAGENTS_BROWSER_REPLAY"])


def read_message():
    stream = sys.stdin.buffer
    header = stream.read(4)
    if not header:
        return None
    if len(header) != 4:
        sys.exit("Truncated frame length")
    size, = struct.unpack("<I", header)
    if not 0 < size <= 64 * 1024:
        sys.exit("Invalid frame length")
    payload = stream.read(size)
    if len(payload) != size:
        sys.exit("Truncated frame")
    message = json.loads(payload)
    with (state / "requests.jsonl").open("a") as log:
        log.write(json.dumps(message) + "\n")
    return message


def write_message(message):
    body = json.dumps(message).encode()
    sys.stdout.buffer.write(struct.pack("<I", len(body)) + body)
    sys.stdout.buffer.flush()


hello = read_message()
if hello is None:
    sys.exit()
if hello.get("type") != "hello":
    sys.exit("Expected hello as the first frame")

mode = (state / "response").read_text().strip()
welcome = replay["hello"]["reply"]
if mode == "unsupported_api" or not hello["api_min"] <= welcome["api"] <= hello["api_max"]:
    write_message(replay["errors"]["unsupported_api"])
    sys.exit()
write_message(welcome)

request = read_message()
if request is None:
    sys.exit()
op = request.get("op")
if request.get("type") != "request" or op not in ("list_commands", "run_command"):
    sys.exit("Expected one command request after hello")
if (mode == "daemon_unavailable" and op == "list_commands") or (
    mode in ("unknown_repository", "already_running") and op == "run_command"
):
    response = replay["errors"][mode]
else:
    response = replay[op]["reply"]
write_message({**response, "id": request["id"]})
