#!/usr/bin/env python3
"""Write fixture-frames.jsonl for one long Claude turn shaped like the
transcript in #6937: summarized thoughts between nearly every step, shell
commands that start with `cd PROJECT &&`, short narration paragraphs between
stretches of work, a foreground subagent, failed commands, and a long pause
partway through, on a running `cargo check`, until the scene creates
`fixture-release.activity-hold` in the config directory (or five minutes
pass), so the running turn can be captured.

    frames.py FRAMES PROJECT
    frames.py --follow-up FRAMES PROJECT
    frames.py --steered FRAMES PROJECT

With --follow-up it writes the short turn that answers the reader's next
message instead, so the first exchange has a later one beneath it. With
--steered it writes a shorter turn that pauses right after a word of
narration, until `fixture-release.activity-steer` exists, so the scene can
steer it there, and then holds on a running `cargo check` as the long turn
does.

With --hold-answer the turn also waits, once its last step has finished, for
`fixture-release.activity-answer` before it answers, so a scene can show the
live group after a newer step has joined it.

PROJECT is the conversation's directory, written into the commands the way
an agent writes them. Nothing is run; every result is canned text.
"""
import argparse
import json

# Each entry is one thing the agent did, in order:
#   ("think", text)            a summarized thought
#   ("say", text)              a narration paragraph
#   ("bash", command, result, failed)
#   ("read", path, result)     Claude's own Read tool
#   ("grep", pattern, path, result)
#   ("agent", description, report)
#   ("hold",)                  the live pause
#   ("pause", name)            a pause, with no step running, until
#                              fixture-release.NAME exists
STEPS = [
    ("think", "**Mapping the report code**\nI'm working out how to make charts available across all reports in a generic way. On Discord, PNG attachments are the only option."),
    ("bash", "cd {p} && sed -n 170,262p crates/shared-models/src/report.rs", "pub struct Report {\n    pub title: String,\n    pub sections: Vec<Section>,\n}", False),
    ("agent", "Survey Discord reports' data", "Six report kinds post to Discord; four carry a time series that would chart well."),
    ("bash", "cd {p} && cat Dockerfile.management-api", "FROM rust:1.92 AS build\nCOPY crates crates", False),
    ("think", "**Choosing a renderer**\nI'm weighing resvg as the rendering engine since it's pure Rust and avoids system dependencies we'd need to add to the worker image."),
    ("bash", "cd {p} && rg -n 'post_report' crates --type rust", "crates/bot/src/reports.rs:88: pub async fn post_report(", False),
    ("think", "**Picking a palette**\nDark surface fits the existing visibility chart, and Discord is mostly dark mode anyway, though some readers use light."),
    ("say", "Reading the chart design guidance; next I'm checking font and renderer options for drawing charts in Rust."),
    ("bash", "cd {p} && cargo tree -p resvg --depth 1", "resvg v0.50.0\n├── tiny-skia v0.12.0\n└── usvg v0.50.0", False),
    ("think", "**Sizing the font**\nI'm weighing font size: two weights at about 600KB each come to roughly 1.2MB in the binary. Subsetting would cut that."),
    ("bash", "which pyftsubset; python3 -c \"import fontTools; print(fontTools.version)\"", "pyftsubset not found\nModuleNotFoundError: No module named 'fontTools'", True),
    ("think", "**Getting fonttools**\nI'm weighing how to get font subsetting done: a temp venv with fonttools, or uv tool run with pyftsubset."),
    ("bash", "which uv uvx; cd {p} && sed -n 1,80p crates/report-charts/Cargo.toml", "/usr/bin/uv\n/usr/bin/uvx\n[package]\nname = \"report-charts\"", False),
    ("think", "**Checking ignores**\nI need to check whether the repository ignores .worktrees/, then figure out where tickets go."),
    ("bash", "cd {p} && git remote -v | head -2; grep -n worktrees .gitignore", "origin\tgit@example.test:fixture/project.git (fetch)\n12:.claude/worktrees/", False),
    ("say", "Setting up the ticket and worktree; the design is a shared chart renderer that `post_report` attaches to report messages."),
    ("bash", "cd {p} && git worktree add .claude/worktrees/report-charts -b report-charts", "Preparing worktree (new branch 'report-charts')", False),
    ("think", "**Following the convention**\nI'm checking the repo's convention, which is .claude/worktrees/ and already gitignored, so the worktree goes there."),
    ("read", "{p}/.claude/worktrees/report-charts/crates/bot/src/reports.rs", "pub async fn post_report(report: &Report) -> Result<()> {"),
    ("grep", "fn render_", "{p}/.claude/worktrees/report-charts/crates", "No matches found"),
    ("think", "**Checking the license**\nI'm wondering whether the Noto license file says Apache, since Noto fonts are normally under OFL."),
    ("say", "Bundling a trimmed Noto Sans font for the chart renderer; mise blocked `uvx` inside the worktree, so I'm retrying from another directory."),
    ("bash", "cd {p}/.claude/worktrees/report-charts && uvx --from fonttools pyftsubset assets/NotoSans-Regular.ttf --unicodes=U+0020-007E", "mise ERROR: uvx is not trusted in this directory", True),
    ("bash", "cd {p}/.claude/worktrees/report-charts && uvx --from fonttools pyftsubset assets/NotoSans-Bold.ttf --unicodes=U+0020-007E", "mise ERROR: uvx is not trusted in this directory", True),
    ("bash", "cd /tmp && uvx --from fonttools pyftsubset {p}/.claude/worktrees/report-charts/assets/NotoSans-Regular.ttf --unicodes=U+0020-007E", "Saved NotoSans-Regular.subset.ttf (33 KB)", False),
    ("think", "**Fixing the license text**\nThe license file I copied is the Apache text, which is the wrong one, so I need to write the actual OFL."),
    ("bash", "cd {p}/.claude/worktrees/report-charts && ls -la assets/", "NotoSans-Regular.subset.ttf\nNotoSans-Bold.subset.ttf\nOFL.txt", False),
    ("say", "The trimmed font (about 33 KB per weight) and its license are in place. Next I'm scaffolding the chart crate."),
    ("think", "**Checking the Dockerfiles**\nI'm noting that the worker image's Dockerfiles also copy crates, so adding a new crate means the image picks it up too."),
    ("bash", "cd {p}/.claude/worktrees/report-charts && cat crates/report-charts/src/lib.rs | head -40", "//! Renders report charts to PNG.", False),
    ("bash", "cd ~/.cargo/registry/src/*/resvg-0.50.0 && sed -n 1,80p Cargo.toml | grep -A30 '\\[features\\]'", "[features]\ndefault = [\"text\", \"system-fonts\"]", False),
    ("think", "**Planning the work**\nI'm laying out the plan in four parts: first the report-charts crate as the core, then chart block support, then posting, then tests."),
    ("hold",),
    ("bash", "cd {p}/.claude/worktrees/report-charts && cargo test -p report-charts", "running 6 tests\ntest result: ok. 6 passed", False),
]

ANSWER = """Charts now render through a shared `report-charts` crate:

- `post_report` attaches a PNG rendered with resvg and a bundled, subset Noto Sans (about 33 KB per weight, with its OFL license).
- Series take semantic colours, so good, warning and bad read the same in every report.
- Six tests cover the renderer.

The branch is `report-charts`; I haven't opened a pull request yet."""

FOLLOW_UP = [
    ("bash", "cd {p}/.claude/worktrees/report-charts && git push -u origin report-charts", "branch 'report-charts' set up to track 'origin/report-charts'.", False),
    ("bash", "cd {p}/.claude/worktrees/report-charts && gh pr create --fill", "https://example.test/fixture/project/pull/42", False),
]

FOLLOW_UP_ANSWER = "Opened pull request #42 from `report-charts`."

# The scene steers this turn at its pause, asking for the system's font
# rather than a bundled one; the work after the pause follows that.
STEERED = [
    ("think", "**Finding where reports post**\nI'm looking for the one place every report goes through on its way to Discord, so a chart can be attached there."),
    ("bash", "cd {p} && rg -n 'post_report' crates --type rust", "crates/bot/src/reports.rs:88: pub async fn post_report(", False),
    ("say", "Reports all post through `post_report`; next I'm checking which renderer can draw charts without system dependencies."),
    ("bash", "cd {p} && cargo tree -p resvg --depth 1", "resvg v0.50.0\n├── tiny-skia v0.12.0\n└── usvg v0.50.0", False),
    ("bash", "cd {p} && rg -n 'fonts' Dockerfile.worker", "14:RUN apt-get install -y fonts-noto-core", False),
    ("say", "resvg draws without system libraries, so I'm going to bundle a trimmed Noto Sans for the chart text."),
    ("pause", "activity-steer"),
    ("bash", "cd {p} && fc-match sans-serif", "NotoSans-Regular.ttf: \"Noto Sans\" \"Regular\"", False),
    ("think", "**Using the system font**\nThe worker image already installs Noto, so the renderer can load it from the system and nothing needs bundling."),
    ("hold",),
    ("bash", "cd {p}/.claude/worktrees/report-charts && cargo test -p report-charts", "running 6 tests\ntest result: ok. 6 passed", False),
]

STEERED_ANSWER = """Charts now render through a shared `report-charts` crate, with the worker's own Noto Sans as you asked:

- `post_report` attaches a PNG rendered with resvg.
- Nothing is bundled: the renderer loads the font the worker image installs.
- Six tests cover the renderer."""


def frame(**fields):
    return json.dumps(fields, separators=(",", ":"))


def main():
    parser = argparse.ArgumentParser()
    variant = parser.add_mutually_exclusive_group()
    variant.add_argument("--follow-up", action="store_true")
    variant.add_argument("--steered", action="store_true")
    parser.add_argument("--hold-answer", action="store_true")
    parser.add_argument("frames")
    parser.add_argument("project")
    arguments = parser.parse_args()
    project = arguments.project.rstrip("/")
    lines = []

    def assistant(uid, content):
        lines.append(frame(type="assistant", uuid=f"activity-{uid}-@TURN@",
                           message={"id": f"activity-{uid}-@TURN@", "role": "assistant",
                                    "content": content}))

    def result(uid, call, text, failed=False):
        lines.append(frame(type="user", uuid=f"activity-{uid}-@TURN@-result",
                           message={"role": "user", "content": [{
                               "type": "tool_result", "tool_use_id": call,
                               "is_error": failed, "content": text}]}))

    if arguments.follow_up:
        steps, answer, outcome = FOLLOW_UP, FOLLOW_UP_ANSWER, "Opened pull request #42."
    elif arguments.steered:
        steps, answer, outcome = STEERED, STEERED_ANSWER, "Charts render with the system font."
    else:
        steps, answer, outcome = STEPS, ANSWER, "Charts render in every report."
    # The follow-up's records start activity-reply-, and the steered turn's
    # activity-steered-, so a scene can wait for them.
    turn = "reply-" if arguments.follow_up else "steered-" if arguments.steered else ""
    for index, step in enumerate(steps):
        kind = step[0]
        uid = f"{turn}{index:02d}"
        call = f"activity-call-{uid}-@TURN@"
        fill = lambda text: text.replace("{p}", project)
        if kind == "think":
            assistant(uid, [{"type": "thinking", "thinking": step[1], "signature": "fixture"}])
        elif kind == "say":
            assistant(uid, [{"type": "text", "text": step[1]}])
        elif kind == "bash":
            _, command, output, failed = step
            assistant(uid, [{"type": "tool_use", "id": call, "name": "Bash",
                             "input": {"command": fill(command)}}])
            result(uid, call, output, failed)
        elif kind == "read":
            assistant(uid, [{"type": "tool_use", "id": call, "name": "Read",
                             "input": {"file_path": fill(step[1])}}])
            result(uid, call, step[2])
        elif kind == "grep":
            assistant(uid, [{"type": "tool_use", "id": call, "name": "Grep",
                             "input": {"pattern": step[1], "path": fill(step[2])}}])
            result(uid, call, step[3])
        elif kind == "agent":
            assistant(uid, [{"type": "tool_use", "id": call, "name": "Agent", "input": {
                "description": step[1], "subagent_type": "Explore",
                "prompt": step[1] + " in the fixture data and report what you find."}}])
            lines.append(frame(type="system", subtype="task_started",
                               uuid=f"activity-{uid}-@TURN@-started",
                               task_id=f"activity-task-{uid}-@TURN@", tool_use_id=call,
                               task_type="local_agent", description=step[1]))
            result(uid, call, step[2])
        elif kind == "hold":
            # Recorded as the turn holds, so a scene knows it has reached it.
            assistant(uid, [{"type": "tool_use", "id": call, "name": "Bash", "input": {
                "command": f"cd {project}/.claude/worktrees/report-charts && cargo check -p report-charts"}}])
            lines.append(frame(_await="activity-hold"))
            result(uid, call, "Finished `dev` profile in 41.2s")
        elif kind == "pause":
            lines.append(frame(_await=step[1]))
        # A moment between steps, so each one has a time of its own.
        lines.append(frame(_sleep=0.2))
    if arguments.hold_answer:
        lines.append(frame(_await="activity-answer"))
    assistant(f"{turn}answer", [{"type": "text", "text": answer}])
    # The answer ends the turn: the fixture adds no reply of its own.
    lines.append(frame(type="result", uuid=f"activity-{turn}result-@TURN@", subtype="success",
                       is_error=False, result=outcome))
    lines.append(frame(_end=True))
    with open(arguments.frames, "w") as output:
        output.write("\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
