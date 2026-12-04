#!/usr/bin/env python3
"""Replay one native message over stdio. Diagnostics go to stderr."""
import json
import os
from pathlib import Path
import struct
import sys

fixtures = Path(__file__).parent / "fixtures" / "native.json"
replay = json.loads(fixtures.read_text())
state = Path(os.environ["CAGENTS_BROWSER_REPLAY"])
stream = sys.stdin.buffer
header = stream.read(4)
if len(header) != 4:
    sys.exit("Missing frame length")
size, = struct.unpack("<I", header)
if not 0 < size <= 64 * 1024:
    sys.exit("Invalid frame length")
payload = stream.read(size)
if len(payload) != size:
    sys.exit("Truncated frame")
message = json.loads(payload)
with (state / "requests.jsonl").open("a") as log:
    log.write(json.dumps(message) + "\n")

op = message.get("op", message["type"])
mode = (state / "response").read_text().strip()
if mode == "unsupported_api" and op == "hello":
    response = replay["errors"][mode]
elif (mode == "daemon_unavailable" and op == "list_commands") or (
    mode in ("unknown_repository", "already_running") and op == "run_command"
):
    response = replay["errors"][mode]
else:
    response = replay[op]["reply"]
if "id" in message:
    response = {**response, "id": message["id"]}
body = json.dumps(response).encode()
sys.stdout.buffer.write(struct.pack("<I", len(body)) + body)
sys.stdout.buffer.flush()
