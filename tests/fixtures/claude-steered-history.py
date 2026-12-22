#!/usr/bin/env python3
"""Write a Claude Code conversation the reader steered, for resuming.

    claude-steered-history.py PROJECT [--home HOME]

PROJECT is the directory the conversation ran in. The transcript goes where
Claude Code keeps it, under HOME/.claude/projects (HOME defaults to $HOME, so
run it through `scripts/native-evidence env` to write into a fixture). It
prints the session ID. Every name and message is invented.

Claude Code saves a message sent while the agent works not as a `user` record
but as a `queued_command` attachment, under a UUID of its own that names the
one the message was sent with.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
for _fixture_parent in Path(__file__).resolve().parents:
    if (_fixture_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_fixture_parent / "scripts"))
        break
from fixture_home import require_fixture_home

import argparse
import json
import os
import re
import time
import uuid

parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
parser.add_argument("project")
parser.add_argument("--home", default=os.environ.get("HOME"))
args = parser.parse_args()
home = require_fixture_home("HOME", args.home)
config = require_fixture_home("CLAUDE_CONFIG_DIR", home / ".claude")

project = os.path.realpath(args.project)
session = str(uuid.uuid5(uuid.NAMESPACE_URL, f"claude-steered-history:{project}"))
clock = time.time() - 3600
records = []


def record(kind, **fields):
    global clock
    clock += 20
    records.append({
        "parentUuid": records[-1]["uuid"] if records else None,
        "isSidechain": False, "userType": "external", "cwd": project,
        "sessionId": session, "version": "2.1.325", "gitBranch": "main",
        "type": kind, "uuid": str(uuid.uuid5(uuid.NAMESPACE_URL, f"{session}:{len(records)}")),
        "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(clock)), **fields})


def ask(words):
    record("user", message={"role": "user", "content": [{"type": "text", "text": words}]})


def steer(words):
    record("attachment", attachment={
        "type": "queued_command", "commandMode": "prompt", "humanTurn": True,
        "origin": {"kind": "human"}, "prompt": words,
        "source_uuid": str(uuid.uuid5(uuid.NAMESPACE_URL, f"{session}:sent:{words}"))})


def agent(block):
    record("assistant", message={
        "role": "assistant", "type": "message", "model": "claude-haiku-4-5",
        "id": f"msg_{len(records)}", "content": [block],
        "usage": {"input_tokens": 3, "output_tokens": 60}})


def say(words):
    agent({"type": "text", "text": words})


def run(command, output):
    call = f"toolu_steered_{len(records)}"
    agent({"type": "tool_use", "id": call, "name": "Bash", "input": {"command": command}})
    record("user", message={"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": call, "content": output}]})


ask("Add charts to the reports we post.")
run("rg -n 'post_report' crates", "crates/bot/src/reports.rs:88: pub async fn post_report(")
run("cargo tree -p resvg --depth 1", "resvg v0.50.0")
say("resvg draws without system libraries, so I'm going to bundle a trimmed Noto Sans for the chart text.")
steer("Use the fonts the worker image already installs rather than bundling one.")
run("fc-match sans-serif", 'NotoSans-Regular.ttf: "Noto Sans" "Regular"')
run("cargo test -p report-charts", "test result: ok. 6 passed")
say("Reports now carry a chart, drawn with the Noto Sans the worker image installs. Nothing is bundled.")
ask("Thanks. Which reports get one?")
say("All of them: every report goes through `post_report`.")

path = require_fixture_home("CLAUDE_CONFIG_DIR", config / "projects"
                            / re.sub(r"[^A-Za-z0-9]", "-", project) / f"{session}.jsonl")
path.parent.mkdir(parents=True, exist_ok=True)
with path.open("w") as transcript:
    for entry in records:
        transcript.write(json.dumps(entry) + "\n")
    transcript.write(json.dumps({"type": "custom-title", "sessionId": session,
                                 "customTitle": "Report charts"}) + "\n")
print(session)
