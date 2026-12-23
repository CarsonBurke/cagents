#!/usr/bin/env python3
"""Write fixture-frames.jsonl for one of the short Claude turns the
worked-fold scene sends, one after another:

    frames.py fix FRAMES        narration and commands before its answer
    frames.py survey FRAMES     the same, with a helper started in the
                                background that is still working when the
                                turn ends: no notice of its end follows
    frames.py changelog FRAMES  one command and its answer
    frames.py thanks FRAMES     work the reader steers, and a long answer: it
                                pauses until the scene, having steered it,
                                creates fixture-release.worked-steer
    frames.py release FRAMES    one command and a long answer: it pauses
                                before the answer until the scene creates
                                fixture-release.worked-release
    frames.py credits FRAMES    one command and its answer, pausing likewise
                                for fixture-release.worked-credits

With --helper-finishes RELEASE, once the turn has answered, the survey's
helper finishes when the scene creates fixture-release.RELEASE.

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
    # Long enough to carry the second exchange out of a short window.
    "thanks": ([
        ("say", "Checking the helper's report before I sign off."),
        ("bash", "rg -n 'spawn_timer' crates", "crates/scheduler/src/timer.rs:41: pub fn spawn_timer("),
        ("say", "No other caller. Reading the changelog entry once more."),
        ("bash", "sed -n 5,9p CHANGELOG.md", "- Fixed a timer test that raced its reader."),
        ("pause", "worked-steer"),
        ("say", "Looking at the nightly job as well."),
        ("bash", "rg -n 'timer' .github/workflows/nightly.yml", "No matches found"),
        ("bash", "cargo test -p scheduler -- --ignored", "test result: ok. 3 passed"),
    ], "You're welcome. To recap:\n\n"
       "- The timer test raced its reader; a barrier now orders them.\n"
       "- The helper found no other suite that schedules timers this way.\n"
       "- Neither CI nor the nightly job depends on the timer.\n"
       "- The changelog lists the fix under Unreleased.\n\n"
       "If the test flakes again, the barrier's wait is the first place to look."),
    "release": ([
        ("bash", "sed -n 1,8p docs/release.md", "# Release\n\n1. Bump the version."),
        ("pause", "worked-release"),
        # Long enough to keep the exchange before it clear of a short window's
        # end, where a reader would be following rather than reading back.
    ], "Added the fix to the release notes, under Fixes:\n\n"
       "- A timer test no longer fails when its reader starts late.\n\n"
       "The rest of the draft is unchanged. Before it goes out:\n\n"
       "1. Bump the version in the workspace manifest.\n"
       "2. Move the changelog's Unreleased entries under that version.\n"
       "3. Run the whole suite once from a clean checkout.\n"
       "4. Tag the commit and push the tag.\n"
       "5. Wait for the packages to finish building.\n"
       "6. Read the published notes against the changelog.\n\n"
       "The nightly job runs from the tag, so it needs no change of its own."),
    "credits": ([
        ("bash", "sed -n 1,6p CONTRIBUTORS.md", "# Contributors"),
        ("pause", "worked-credits"),
    ], "The notes credit whoever reported the flaky test, as the last ones did."),
}

# The survey's helper, which a later turn can finish.
HELPER_CALL = "worked-call-survey-helper"
HELPER_TASK = "worked-task-survey-helper"


def frame(**fields):
    return json.dumps(fields, separators=(",", ":"))


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("turn", choices=sorted(TURNS))
    parser.add_argument("frames")
    parser.add_argument("--helper-finishes", metavar="RELEASE")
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
        if kind == "pause":
            lines.append(frame(_await=step[1]))
            continue
        if kind == "say":
            assistant(uid, [{"type": "text", "text": step[1]}])
        elif kind == "bash":
            assistant(uid, [{"type": "tool_use", "id": call, "name": "Bash",
                             "input": {"command": step[1]}}])
            result(uid, call, step[2])
        elif kind == "agent":
            call = HELPER_CALL
            assistant(uid, [{"type": "tool_use", "id": call, "name": "Agent", "input": {
                "description": step[1], "subagent_type": "Explore", "run_in_background": True,
                "prompt": step[1] + " and report what you find."}}])
            lines.append(frame(type="system", subtype="task_started", uuid=record(uid) + "-started",
                               task_id=HELPER_TASK, tool_use_id=call,
                               description=step[1], is_backgrounded=True, task_type="local_agent"))
            result(uid, call, "Async agent launched successfully.\nThe agent is working in the background.",
                   tool_use_result={"isAsync": True, "status": "async_launched",
                                    "agentId": HELPER_TASK, "description": step[1]})
        lines.append(frame(_sleep=0.2))
    assistant("answer", [{"type": "text", "text": answer}])
    lines.append(frame(type="result", uuid=record("result"), subtype="success",
                       is_error=False, result=answer))
    if arguments.helper_finishes:
        lines.append(frame(_await=arguments.helper_finishes))
        lines.append(frame(type="system", subtype="task_notification", uuid=record("helper-finished"),
                           task_id=HELPER_TASK, tool_use_id=HELPER_CALL, status="completed",
                           summary="No other suite schedules timers that race their readers."))
    lines.append(frame(_end=True))
    with open(arguments.frames, "w") as output:
        output.write("\n".join(lines) + "\n")


if __name__ == "__main__":
    main()
