#!/usr/bin/python3
"""Writes the frames one streaming-chats-scene chat replays.

usage: frames.py [--history N] [--cycles N | --finished] CHAT PATH

CHAT, a number, seeds the invented text and chooses the history's length, so
the chats differ but every run of the scene replays the same ones. A cycle is
one streamed message and one command, about two and a half seconds. A
finished chat ends its turn after its history.
"""

import argparse
import json
from pathlib import Path
import random

WORDS = ("daemon window frame report chart budget reader parser change review "
         "branch commit layout signal worker queue").split()
HISTORY = (120, 60, 60, 30)
CYCLES = 260


def prose(rng, words):
    return " ".join(rng.choice(WORDS) for _ in range(words)).capitalize() + "."


def reply(rng, index):
    """A message shaped as agents write them: headings, code, lists, tables."""
    kind = index % 4
    if kind == 0:
        return f"## Step {index}\n\n" + "\n\n".join(prose(rng, 60) for _ in range(3))
    if kind == 1:
        code = "\n".join(f"    let part_{line} = value.checked_add({line})?;" for line in range(24))
        return f"{prose(rng, 25)}\n\n```rust\nfn step_{index}(value: usize) -> Option<usize> {{\n{code}\n    Some(value)\n}}\n```\n"
    if kind == 2:
        items = "\n".join(f"- **{rng.choice(WORDS)}** `{rng.choice(WORDS)}`: {prose(rng, 14)}" for _ in range(10))
        return f"{prose(rng, 20)}\n\n{items}"
    rows = "\n".join(f"| {rng.choice(WORDS)} | {line} | {prose(rng, 6)} |" for line in range(10))
    return f"{prose(rng, 20)}\n\n| Name | State | Note |\n| --- | --- | --- |\n{rows}"


def message(key, content, **extra):
    return {"type": "assistant", "uuid": f"{key}-@TURN@", **extra,
            "message": {"id": f"{key}-@TURN@", "role": "assistant", "content": [content]}}


def text(key, words, **extra):
    return message(key, {"type": "text", "text": words}, **extra)


def command(rng, index):
    tool = f"toolu-{index}-@TURN@"
    output = "\n".join(f"{prose(rng, 8)}" for _ in range(rng.randrange(3, 30)))
    yield message(f"call-{index}", {"type": "tool_use", "id": tool, "name": "Bash", "input": {
        "command": f"rg -n {rng.choice(WORDS)} src", "description": f"Search for the {rng.choice(WORDS)}"}})
    yield {"_sleep": round(rng.uniform(0.3, 1.5), 2)}
    yield {"type": "user", "uuid": f"result-{index}-@TURN@", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": tool, "is_error": False, "content": output}]}}


def frames(chat, history, cycles):
    rng = random.Random(chat)
    for index in range(history):
        yield text(f"history-{index}", reply(rng, index))
    if not cycles:
        yield {"type": "result", "uuid": "scene-result-@TURN@", "subtype": "success",
               "is_error": False, "result": "Done."}
        yield {"_end": True}
        return
    for index in range(cycles):
        yield text(f"streamed-{index}", reply(rng, index), _streamed=True)
        yield from command(rng, index)
    yield {"_sleep": 3600}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--history", type=int)
    parser.add_argument("--cycles", type=int, default=CYCLES)
    parser.add_argument("--finished", action="store_const", dest="cycles", const=0)
    parser.add_argument("chat", type=int)
    parser.add_argument("path", type=Path)
    given = parser.parse_args()
    history = HISTORY[(given.chat - 1) % len(HISTORY)] if given.history is None else given.history
    given.path.write_text("".join(
        json.dumps(frame) + "\n" for frame in frames(given.chat, history, given.cycles)))


if __name__ == "__main__":
    main()
