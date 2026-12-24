#!/usr/bin/env python3
"""Seed a numbered, saved Claude chat for native history paging checks.

Run through scripts/native-evidence env so HOME belongs to the fixture:
    python3 tests/fixtures/claude-long-history.py PROJECT [--turns 260] [--varied]
The generated conversation exceeds the retained 128-item paging window.
--varied gives exchanges the mixed heights of real work: tool calls, code
blocks, lists and attached screenshots.
--long-paragraph BYTES gives every answer one paragraph of about that many
bytes, which the transcript lays out off the UI thread past 2,048 bytes.
--working N gives each exchange N commands, each with the hook records Claude
Code writes around a tool call, and a one-line answer, so a saved page of 100
records holds only a few rows, as in an agent's long working session.
--find-matches has the person, the agent and command output each say "linker"
and "memory" at different places over several days, for Find in chat.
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
import base64
import json
import struct
import zlib
import os
import re
import time
import uuid

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("project")
parser.add_argument("--turns", type=int, default=260)
parser.add_argument("--scale", type=int, default=1,
                    help="paragraph multiplier; 64 also exceeds Claude's provider history page")
parser.add_argument("--tool-bytes", type=int, default=0,
                    help="insert a collapsed Bash result of this size every 32 exchanges")
parser.add_argument("--first-prompt",
                    help="what the reader first asked, in place of the first checkpoint")
parser.add_argument("--untitled", action="store_true",
                    help="leave out the conversation's name, so only its first prompt names it")
parser.add_argument("--varied", action="store_true",
                    help="mix tool calls, code blocks, lists and images into the exchanges")
parser.add_argument("--working", type=int, default=0, metavar="N",
                    help="run N commands per exchange, each with its hook records")
parser.add_argument("--long-paragraph", type=int, default=0, metavar="BYTES",
                    help="give every answer one paragraph of about BYTES bytes")
parser.add_argument("--final-bytes", type=int, default=0, metavar="N",
                    help="make the last answer N bytes of numbered lines")
parser.add_argument("--final-code", action="store_true",
                    help="interleave numbered report lines with fenced code in the last answer")
parser.add_argument("--bare-fences", action="store_true",
                    help="interleave bare-fenced code and report tables in the last answer")
parser.add_argument("--find-matches", action="store_true",
                    help='have the person, the agent and command output mention "linker memory"')
parser.add_argument("--tag", help="give this fixture a distinct session ID in the same project")
parser.add_argument("--title", default="History paging checkpoints",
                    help="name the saved conversation")
args = parser.parse_args()
home = require_fixture_home("HOME")
config = require_fixture_home("CLAUDE_CONFIG_DIR", home / ".claude")
if args.turns < 129:
    parser.error("use at least 129 turns to exercise history eviction")
if args.scale < 1:
    parser.error("scale must be positive")
if args.tool_bytes < 0:
    parser.error("tool bytes must not be negative")
if args.working < 0:
    parser.error("working commands must not be negative")
if args.final_bytes < 0:
    parser.error("final bytes must not be negative")
if args.long_paragraph < 0:
    parser.error("long paragraph bytes must not be negative")



def png(width, height, turn):
    """A small gradient screenshot, distinct for each turn."""
    rows = b"".join(
        b"\x00" + bytes(
            channel
            for x in range(width)
            for channel in ((x * 255 // width + turn * 37) % 256,
                            (y * 255 // height) % 256, (turn * 91) % 256)
        )
        for y in range(height)
    )

    def chunk(kind, data):
        return (struct.pack(">I", len(data)) + kind + data
                + struct.pack(">I", zlib.crc32(kind + data) & 0xFFFFFFFF))

    return (b"\x89PNG\r\n\x1a\n"
            + chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows, 6)) + chunk(b"IEND", b""))


def code(turn):
    lines = 6 + (turn * 7) % 30
    body = "\n".join(
        f"    let value_{line} = checkpoint({turn}, {line}).map(|row| row.height * {line + 1});"
        for line in range(lines)
    )
    return f"```rust\nfn checkpoint_{turn:03d}() -> Option<f32> {{\n{body}\n    None\n}}\n```"


def varied(turn, call):
    """Tool rows and assistant prose of varying height for one exchange."""
    blocks = []
    if turn % 2 == 0:
        read = f"{call}_read"
        blocks.append([
            ("assistant", [{"type": "tool_use", "id": read, "name": "Read",
                            "input": {"file_path": f"src/checkpoint_{turn % 23}.rs"}}]),
            ("user", [{"type": "tool_result", "tool_use_id": read, "content":
                       "\n".join(f"{line:4}\tfn row_{line}() {{}}"
                                 for line in range(1, 40 + turn % 60))}]),
        ])
    if turn % 3 == 0:
        edit = f"{call}_edit"
        blocks.append([
            ("assistant", [{"type": "tool_use", "id": edit, "name": "Edit",
                            "input": {"file_path": f"src/checkpoint_{turn % 23}.rs",
                                      "old_string": f"let height = {turn};",
                                      "new_string": f"let height = {turn} * 2;"}}]),
            ("user", [{"type": "tool_result", "tool_use_id": edit,
                       "content": "The file has been updated."}]),
        ])
    prose = []
    if turn % 3 == 1:
        prose.append(code(turn))
    if turn % 5 == 0:
        prose.append("\n".join(f"- Row {item}: measured {turn * item % 97} px"
                               for item in range(1, 4 + turn % 6)))
    if turn % 11 == 0:
        prose.append("| Page | Rows | Height |\n|---|---|---|\n" + "\n".join(
            f"| {page} | {turn % 40 + page} | {page * 311 % 900} |" for page in range(1, 6)))
    return blocks, prose


def working(turn, count):
    """Commands with the hook records written before and after each call."""
    records = []
    for step in range(count):
        call = f"toolu_working_{turn}_{step}"
        hook = {"type": "hook_success", "hookName": "", "toolUseID": call,
                "command": "true", "content": "", "stdout": "", "stderr": "",
                "exitCode": 0, "durationMs": 4}
        records.extend([
            ("assistant", [{"type": "tool_use", "id": call, "name": "Bash",
                            "input": {"command": f"make check STEP={step}",
                                      "description": f"Check step {step + 1} of checkpoint {turn:03d}"}}]),
            ("attachment", dict(hook, hookEvent="PreToolUse", hookName="PreToolUse:Bash")),
            ("user", [{"type": "tool_result", "tool_use_id": call,
                       "content": f"step {step + 1}: ok"}]),
            ("attachment", dict(hook, hookEvent="PostToolUse", hookName="PostToolUse:Bash")),
        ])
    return records


# How much later each exchange is where they span days.
DAYS_APART = 900 if args.find_matches else 0


def linked(turn):
    """What the person and the agent say of the linker's memory, if anything,
    and the command whose output does."""
    asked = said = None
    records = []
    if turn % 37 == 5:
        asked = f"Why does the linker run out of memory at checkpoint {turn:03d}?"
    if turn % 29 == 8:
        said = (f"The memory that the **linker** needs at checkpoint {turn:03d} grew with the "
                "debug sections, so the build now splits them.")
    if turn % 7 == 3:
        call = f"toolu_linked_{turn}"
        records = [
            ("assistant", [{"type": "tool_use", "id": call, "name": "Bash",
                            "input": {"command": "make link",
                                      "description": f"Link checkpoint {turn:03d}"}}]),
            ("user", [{"type": "tool_result", "tool_use_id": call,
                       "content": f"linking checkpoint {turn:03d}\n"
                                  f"linker: peak memory {turn * 37 % 900 + 100} MB\n"
                                  "linked"}]),
        ]
    return asked, said, records


project = os.path.realpath(args.project)
identity = f"claude-long-history:{project}"
if args.tag is not None:
    identity = json.dumps([identity, args.tag])
session = str(uuid.uuid5(uuid.NAMESPACE_URL, identity))
directory = config / "projects" / re.sub(r"[^A-Za-z0-9]", "-", project)
path = require_fixture_home("CLAUDE_CONFIG_DIR", directory / f"{session}.jsonl")
path.parent.mkdir(parents=True, exist_ok=True)
parent = None
clock = time.time() - (args.turns * (3 if args.varied else 1) * (1 + 2 * args.working)
                       + (args.turns // 32 if args.tool_bytes else 0)) * 90
clock -= args.turns * DAYS_APART + (args.turns // 7 + 1) * 90 * args.find_matches
with path.open("w") as transcript:
    for turn in range(1, args.turns + 1):
        # Newer pages are taller: paging backward must discard their extent,
        # rather than leaving a blank tail with the old content height.
        details = "\n\n".join(
            f"Check {check + 1}: the fixture keeps each exchange numbered so the reader "
            "can check that paging preserves their position and restores every newer turn."
            # A working session's answers are short; its commands take the room.
            for check in range(0 if args.working else args.scale * (1 + (turn - 1) // 64))
        )
        clock += DAYS_APART
        prompt = f"Review checkpoint {turn:03d}"
        asked, said, link = linked(turn) if args.find_matches else (None, None, [])
        if asked:
            prompt = asked
        if turn == 1 and args.first_prompt:
            prompt = args.first_prompt
        user = [{"type": "text", "text": prompt}]
        if args.varied and turn % 17 == 0:
            width, height = (480, 270) if turn % 34 else (240, 420)
            user.append({"type": "image", "source": {
                "type": "base64", "media_type": "image/png",
                "data": base64.b64encode(png(width, height, turn)).decode()}})
        messages = [("user", user)]
        prose = []
        if args.varied:
            tools, prose = varied(turn, f"toolu_varied_{turn}")
            for pair in tools:
                messages.extend(pair)
        if said:
            prose.append(said)
        messages.extend(link)
        messages.extend(working(turn, args.working))
        if args.tool_bytes and turn % 32 == 0:
            call = f"toolu_checkpoint_{turn}"
            messages.extend([
                ("assistant", [{"type": "tool_use", "id": call, "name": "Bash",
                                "input": {"command": "cat checkpoint.log",
                                          "description": f"Verify checkpoint {turn:03d}"}}]),
                ("user", [{"type": "tool_result", "tool_use_id": call,
                           "content": "".join(
                               f"checkpoint {turn:03d} log line {line:06d}: verification passed\n"
                               for line in range(args.tool_bytes // 52 + 1))[:args.tool_bytes]}]),
            ])
        if args.long_paragraph:
            sentences = []
            while sum(len(sentence) + 1 for sentence in sentences) < args.long_paragraph:
                sentences.append(
                    f"Sentence {len(sentences) + 1} of checkpoint {turn:03d} keeps one long "
                    "paragraph going so that it is laid out off the UI thread.")
            prose.insert(0, " ".join(sentences))
        answer = (f"Checkpoint {turn:03d} is complete.\n\n{details}\n\n"
                  + "".join(f"{part}\n\n" for part in prose))
        if args.final_bytes and turn == args.turns:
            # One answer longer than the transcript keeps loaded at once,
            # numbered so a reader can tell where in it they are.
            line = 0
            lines = []
            size = 0
            while size < args.final_bytes:
                paragraph = f"Final report line {line:06d}: every check passed.\n\n"
                if args.bare_fences:
                    code_lines = "\n".join(
                        f"# Checkpoint {line:06d}, code comment {row:03d}"
                        for row in range(144)
                    )
                    table_rows = "\n".join(
                        f"  | {line:06d}.{row:03d} | Validation passed |"
                        for row in range(96)
                    )
                    paragraph += (f"```\n{code_lines}\n```\n\n"
                                  f"Checkpoint {line:06d} results follow.\n\n"
                                  f"- Recorded validations\n\n"
                                  f"  | Checkpoint | Result |\n  |---|---|\n{table_rows}\n\n")
                elif args.final_code:
                    code_lines = "\n".join(
                        f"    let result_{row} = validate_checkpoint({line}, {row})?;"
                        for row in range(144)
                    )
                    paragraph += f"```rust\n{code_lines}\n```\n\n"
                lines.append(paragraph)
                size += len(lines[-1])
                line += 1
            answer += "".join(lines)
        messages.append(("assistant", [{"type": "text", "text":
                         answer + f"Verification marker: checkpoint-{turn:03d}."}]))
        for index, (role, content) in enumerate(messages):
            uid = str(uuid.uuid5(uuid.NAMESPACE_URL, f"{session}:{turn}:{index}:{role}"))
            record = {
                "parentUuid": parent, "isSidechain": False, "userType": "external",
                "cwd": project, "sessionId": session, "version": "2.1.90",
                "gitBranch": "main", "type": role, "uuid": uid,
                "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime(clock)),
            }
            if role == "attachment":
                record["attachment"] = content
            else:
                message = {"role": role, "content": content}
                if role == "assistant":
                    message.update(model="claude-haiku-4-5", id=f"msg_{uid}", type="message",
                                   usage={"input_tokens": 3, "output_tokens": 60})
                record["message"] = message
            transcript.write(json.dumps(record) + "\n")
            clock += 45
            parent = uid
    if not args.untitled:
        transcript.write(json.dumps({"type": "custom-title", "sessionId": session,
                                     "customTitle": args.title}) + "\n")
print(session)
