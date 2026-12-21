#!/usr/bin/env python3
"""Write fixture-frames.jsonl for one of the short Claude turns the
worked-fold scene sends, one after another:

    frames.py fix FRAMES        narration and commands before its answer
    frames.py survey FRAMES     the same, with a helper started in the
                                background that is still working when the
                                turn ends: no notice of its end follows
    frames.py changelog FRAMES  one command and its answer

Each turn's records start worked-TURN-, so the scene can wait for them.
Nothing is run; every result is canned text.
"""
import argparse
import json

TURNS = {
    "fix": ([
        ("say", "Looking at how the test schedules its timers."),
        ("bash", "cargo test -p scheduler timer_fires_once", "test timer_fires_once ... FAILED"),
        ("bash", "rg -n 'spawn_timer' crates/scheduler/src", "crates/scheduler/src/timer.rs:41: pub fn spawn_timer("),
        ("say", "The timer races the reader; retrying with a barrier."),
        ("bash", "cargo test -p scheduler timer_fires_once", "test timer_fires_once ... ok"),
    ], "Fixed: the reader now waits on a barrier before the timer fires, so the test no longer races it."),
    "survey": ([
        ("say", "Starting a helper to look for the same race in the other suites while I check CI."),
        ("agent", "Survey suites for timer races"),
        ("bash", "rg -n 'sleep\\(' .github/workflows", "No matches found"),
        ("bash", "cargo test -p scheduler", "test result: ok. 12 passed"),
    ], "CI doesn't depend on the timer. A helper is still surveying the other suites; I'll pass on what it finds."),
    "changelog": ([
        ("bash", "sed -n 1,12p CHANGELOG.md", "# Changelog\n\n## Unreleased"),
    ], "Added the fix to the changelog under Unreleased."),
}


def frame(**fields):
    return json.dumps(fields, separators=(",", ":"))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("turn", choices=sorted(TURNS))
    parser.add_argument("frames")
    arguments = parser.parse_args()
    steps, answer = TURNS[arguments.turn]
    lines = []

    def record(uid):
        return f"worked-{arguments.turn}-{uid}-@TURN@"

    def assistant(uid, content):
        lines.append(frame(type="assistant", uuid=record(uid),
                           message={"id": record(uid), "role": "assistant", "content": content}))

    def result(uid, call, text, **extra):
        lines.append(frame(type="user", uuid=record(uid) + "-result",
                           message={"role": "user", "content": [{
                               "type": "tool_result", "tool_use_id": call,
                               "is_error": False, "content": text}]}, **extra))

    for index, step in enumerate(steps):
        uid = f"{index:02d}"
        call = "worked-call-" + record(uid)
        kind = step[0]
        if kind == "say":
            assistant(uid, [{"type": "text", "text": step[1]}])
        elif kind == "bash":
            assistant(uid, [{"type": "tool_use", "id": call, "name": "Bash",
                             "input": {"command": step[1]}}])
            result(uid, call, step[2])
        elif kind == "agent":
            assistant(uid, [{"type": "tool_use", "id": call, "name": "Agent", "input": {
                "description": step[1], "subagent_type": "Explore", "run_in_background": True,
                "prompt": step[1] + " and report what you find."}}])
            lines.append(frame(type="system", subtype="task_started", uuid=record(uid) + "-started",
                               task_id="worked-task-" + record(uid), tool_use_id=call,
                               description=step[1], is_backgrounded=True, task_type="local_agent"))
            result(uid, call, "Async agent launched successfully.\nThe agent is working in the background.",
                   tool_use_result={"isAsync": True, "status": "async_launched",
                                    "agentId": "worked-task-" + record(uid), "description": step[1]})
        lines.append(frame(_sleep=0.2))
    assistant("answer", [{"type": "text", "text": answer}])
    lines.append(frame(type="result", uuid=record("result"), subtype="success",
                       is_error=False, result=answer))
    lines.append(frame(_end=True))
    with open(arguments.frames, "w") as output:
        output.write("\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
