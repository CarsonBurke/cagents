#!/usr/bin/python3
"""Contract for the synthetic Claude provider's start-up and exit switches,
run directly: no app, daemon or real provider."""

import json
import os
from pathlib import Path
import selectors
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest

SCRIPT = Path(__file__).resolve().parent / "fixtures/chat-composer-claude.sh"
# Bounds only a hang; a passing run returns as soon as the provider exits.
HANG_GUARD = 60


def prompt(number):
    return {"type": "user", "uuid": f"prompt-{number}", "origin": {"kind": "human"},
            "message": {"role": "user", "content": "Run the check."}}


def control(subtype, request_id=None, **fields):
    return {"type": "control_request", "request_id": request_id or subtype,
            "request": {"subtype": subtype, **fields}}


class Peer:
    def __init__(self, project, config):
        self.process = subprocess.Popen(
            [str(SCRIPT)], cwd=project, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=subprocess.PIPE, start_new_session=True, env={"HOME": str(config.parent),
                                       "CLAUDE_CONFIG_DIR": str(config),
                                       "PATH": "/usr/local/bin:/usr/bin:/bin"})
        self.selector = selectors.DefaultSelector()
        self.selector.register(self.process.stdout, selectors.EVENT_READ)
        self.buffer = b""
        self.frames = []
        self.closed = False

    def close(self):
        if self.closed:
            return
        self.closed = True
        # This peer created its own process group. Settle a sleeper as well as
        # the shell if a replay regression fails before graceful interruption.
        if self.process.returncode is None:
            try:
                os.killpg(self.process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            self.process.wait(timeout=HANG_GUARD)
        self.selector.close()
        for pipe in (self.process.stdin, self.process.stdout, self.process.stderr):
            pipe.close()

    def send(self, *frames):
        self.write("".join(json.dumps(frame) + "\n" for frame in frames).encode())

    def write(self, data):
        self.process.stdin.write(data)
        self.process.stdin.flush()

    def until(self, predicate, timeout=HANG_GUARD):
        deadline = time.monotonic() + timeout
        while True:
            while b"\n" in self.buffer:
                line, self.buffer = self.buffer.split(b"\n", 1)
                frame = json.loads(line)
                self.frames.append(frame)
                if predicate(frame):
                    return frame
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not self.selector.select(remaining):
                raise AssertionError("Provider did not emit the expected frame before the deadline")
            data = os.read(self.process.stdout.fileno(), 65536)
            if not data:
                raise AssertionError(f"Provider closed stdout before the expected frame: {self.frames[-4:]}")
            self.buffer += data

    def response(self, request_id):
        return self.until(lambda f: f.get("response", {}).get("request_id") == request_id)

    def result(self):
        return self.until(lambda frame: frame.get("type") == "result")

    def finish(self):
        stdout, stderr = self.process.communicate(timeout=HANG_GUARD)
        self.frames.extend(json.loads(line) for line in (self.buffer + stdout).splitlines() if line)
        self.buffer = b""
        if self.process.returncode:
            raise AssertionError(f"Provider exited {self.process.returncode}: {stderr.decode()}")
        return self.frames

    def interrupt(self):
        self.send(control("interrupt"))
        self.response("interrupt")
        self.result()
        self.send(control("initialize", "barrier"))
        self.response("barrier")


class Provider(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="chat-provider-contract-", dir="/var/tmp"))
        (self.root / ".cagents-fixture-root").touch()
        self.addCleanup(shutil.rmtree, self.root, True)
        self.config = self.root / "home/.claude"
        self.config.mkdir(parents=True)
        self.project = self.root / "project"
        self.project.mkdir()

    def run_provider(self, *arguments, frames=(prompt(1),)):
        started = time.monotonic()
        result = subprocess.run(
            [str(SCRIPT), *arguments], cwd=self.project, capture_output=True, text=True,
            input="".join(json.dumps(frame) + "\n" for frame in frames), timeout=HANG_GUARD,
            env={"HOME": str(self.root / "home"), "CLAUDE_CONFIG_DIR": str(self.config),
                 "PATH": "/usr/local/bin:/usr/bin:/bin"})
        output = [json.loads(line) for line in result.stdout.splitlines() if line.strip()]
        return result, output, time.monotonic() - started

    def start_peer(self):
        peer = Peer(self.project, self.config)
        self.addCleanup(peer.close)
        return peer

    def frames(self, *lines):
        (self.config / "fixture-frames.jsonl").write_text(
            "".join(json.dumps(line) + "\n" for line in lines))

    def texts(self, output):
        return [block.get("text") for frame in output if frame.get("type") == "assistant"
                for block in frame["message"]["content"] if block.get("type") == "text"]

    def test_mobile_scene_stream_completes_its_first_turn(self):
        task = self.root
        self.root = task / "fixture"
        self.config = self.root / "home/.claude"
        self.config.mkdir(parents=True)
        commands = task / "bin"
        commands.mkdir()
        sleep = commands / "sleep"
        sleep.write_text("#!/bin/sh\nexit 0\n")
        sleep.chmod(0o700)
        evidence = commands / "evidence"
        evidence.write_text('''#!/bin/sh
case "$*" in
    'cli --json channel list '*) printf '%s\\n' "$MOBILE_FIXTURE_CHANNELS" ;;
    'cli --json agent spawn '*)
        case "$*" in
            *'--channel invoice '*) cp "$CLAUDE_CONFIG_DIR/fixture-frames.jsonl" "$CLAUDE_CONFIG_DIR/recorded-frames" ;;
        esac
        printf '%s\\n' '{"data":{"agent":{"id":"offline-agent"}}}' ;;
    'cli --json ls --all') printf '%s\\n' '{"data":{"sessions":[]}}' ;;
    'cli terminal spawn '*) : ;;
    *) exit 2 ;;
esac
''')
        evidence.chmod(0o700)
        channels = ["Markdown export", "Eval harness", "Flaky login test",
                    "Sidebar rail", "Crash on resume", "Invoice rounding"]
        env = {"HOME": str(self.root / "home"), "CLAUDE_CONFIG_DIR": str(self.config),
               "CAGENTS_EVIDENCE_TASK": str(task), "CAGENTS_EVIDENCE_TOOL": str(evidence),
               "MOBILE_FIXTURE_CHANNELS": json.dumps([{"title": title, "id": title.split()[0].lower()}
                                                      for title in channels]),
               "PATH": f"{commands}:/usr/local/bin:/usr/bin:/bin"}
        scene = SCRIPT.with_name("mobile-scene.sh")
        for action in ("live", "stream"):
            subprocess.run([str(scene), action], env=env, check=True, timeout=HANG_GUARD)
        (self.config / "recorded-frames").rename(self.config / "fixture-frames.jsonl")
        (self.config / "fixture-stream-reply").write_text("0\n240\n")

        result, output, _ = self.run_provider()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("The drift came from rounding", self.texts(output)[-1])
        self.assertEqual([frame["subtype"] for frame in output if frame.get("type") == "result"],
                         ["success"])

    def test_side_question_is_answered_beside_a_running_turn_and_never_recorded(self):
        def side(request_id, question, history=()):
            return {"type": "control_request", "request_id": request_id,
                    "request": {"subtype": "side_question", "question": question,
                                "history": list(history)}}

        def answer(output, request_id):
            return next(frame["response"] for frame in output
                        if frame.get("type") == "control_response"
                        and frame["response"]["request_id"] == request_id)

        interrupt = {"type": "control_request", "request_id": "stop",
                     "request": {"subtype": "interrupt"}}
        earlier = [{"question": "first?", "response": "yes"}]
        result, output, _ = self.run_provider(
            frames=(prompt(1), side("side-1", "Which file?", earlier), interrupt))
        self.assertEqual(result.returncode, 0, result.stderr)
        reply = answer(output, "side-1")
        self.assertEqual(reply["subtype"], "success")
        self.assertIn("Which file?", reply["response"]["response"])
        self.assertIn("1 earlier side question", reply["response"]["response"])
        # Asked while the first turn ran, which the interrupt still ends.
        self.assertTrue(any(frame.get("type") == "result" for frame in output))
        history = next(self.config.glob("projects/*/*.jsonl")).read_text()
        self.assertNotIn("Which file?", history)

        (self.config / "fixture-side-answer.md").write_text("**Fixture** answer\n")
        result, output, _ = self.run_provider(frames=(side("side-2", "Again?"),))
        self.assertEqual(answer(output, "side-2")["response"]["response"], "**Fixture** answer\n")

        (self.config / "fixture-side-error").write_text("Overloaded\n")
        result, output, _ = self.run_provider(frames=(side("side-3", "Again?"),))
        self.assertEqual(answer(output, "side-3"), {"subtype": "error", "request_id": "side-3",
                                                    "error": "Overloaded"})

    def test_a_title_asked_for_is_given_and_recorded(self):
        def titled(request_id, **fields):
            result, output, _ = self.run_provider(
                frames=(prompt(1), control("generate_session_title", request_id,
                                           description="Fix the login", **fields)))
            self.assertEqual(result.returncode, 0, result.stderr)
            answer = next(frame["response"] for frame in output
                          if frame.get("type") == "control_response"
                          and frame["response"]["request_id"] == request_id)
            recorded = [json.loads(line) for path in self.config.glob("projects/*/*.jsonl")
                        for line in path.read_text().splitlines()]
            return (answer["response"]["title"],
                    [line["aiTitle"] for line in recorded if line["type"] == "ai-title"])

        self.assertEqual(titled("title-1", persist=True), (None, []))
        (self.config / "fixture-title").write_text("Login fix\n")
        self.assertEqual(titled("title-2"), ("Login fix", []))
        self.assertEqual(titled("title-3", persist=True), ("Login fix", ["Login fix"]))

    def run_auth(self, *arguments, config=None):
        environment = {"HOME": str(self.root / "home"),
                       "CLAUDE_CONFIG_DIR": str(self.config if config is None else config),
                       "PATH": "/usr/local/bin:/usr/bin:/bin"}
        return subprocess.run(
            [str(SCRIPT), *arguments], cwd=self.project,
            capture_output=True, text=True, timeout=HANG_GUARD, env=environment)

    def test_auth_status_uses_each_accounts_explicit_config_with_the_fixture_default(self):
        def status(config=None):
            result = self.run_auth("auth", "status", "--json", config=config)
            self.assertEqual(result.returncode, 0, result.stderr)
            return json.loads(result.stdout)

        default = {"loggedIn": True, "email": "fixture@example.test",
                   "subscriptionType": "pro"}
        self.assertEqual(status(), default)
        system = {**default, "email": "system@example.test"}
        (self.config / "fixture-auth-status.json").write_text(json.dumps(system))
        self.assertEqual(status(), system)
        for name in ("account-one", "account-two"):
            with self.subTest(account=name):
                config = self.root / name
                config.mkdir()
                identity = {**default, "email": f"{name}@example.test"}
                (config / "fixture-auth-status.json").write_text(json.dumps(identity))
                self.assertEqual(status(config), identity)
        # A selected home with no override uses the fixture default, never
        # another account's identity from HOME/.claude.
        self.assertEqual(status(self.root / "unconfigured-account"), default)
        self.assertEqual(status(), system)
        # A sign-in changes the answer only where a scene says who signs in.
        login = ("auth", "login")
        self.assertEqual(self.run_auth(*login).returncode, 0)
        self.assertEqual(status(), system)
        (self.config / "fixture-auth-after-login.json").write_text(json.dumps(default))
        self.assertEqual(self.run_auth(*login).returncode, 0)
        self.assertEqual(status(), default)

    def test_a_refused_sign_in_fails_prompts_until_a_terminal_signs_in(self):
        refused = "Failed to authenticate: this login reached its time limit"
        (self.config / "fixture-login-refused").write_text(refused + "\n")
        (self.config / "fixture-login-seconds").write_text("0\n")
        (self.config / "fixture-turn-seconds").write_text("0\n")

        def failure():
            _, output, _ = self.run_provider()
            self.assertEqual([f["type"] for f in output].count("result"), 1)
            return [(f["error"], f["message"]["content"][0]["text"])
                    for f in output if "error" in f]

        self.assertEqual(failure(), [("authentication_failed", refused)])

        def sign_in():
            # The app's terminals put their message hooks ahead of the command.
            return subprocess.run(
                [str(SCRIPT), "--plugin-dir=/hooks", "auth", "login", "--claudeai"],
                cwd=self.project, env={"HOME": str(self.root / "home"), "CLAUDE_CONFIG_DIR": str(self.config),
                                       "PATH": "/usr/local/bin:/usr/bin:/bin"},
                capture_output=True, text=True, timeout=HANG_GUARD)

        fails = self.config / "fixture-login-fails"
        fails.touch()
        self.assertEqual(sign_in().returncode, 1)
        self.assertEqual(failure(), [("authentication_failed", refused)])
        fails.unlink()
        signed_in = sign_in()
        self.assertEqual(signed_in.returncode, 0, signed_in.stderr)
        self.assertIn("Login successful.", signed_in.stdout)
        self.assertFalse((self.config / "fixture-login-refused").exists())
        self.assertEqual(failure(), [])

    def test_unconfirmed_model_keeps_catalog_and_turn_lifecycle_then_reports_on_next_turn(self):
        catalog = Path(__file__).resolve().parent.parent / "fixtures/accounts/claude-initialize-models.json"
        shutil.copyfile(catalog, self.config / "fixture-models.json")
        (self.config / "fixture-fast-mode").touch()
        marker = self.config / "fixture-unconfirmed-model"
        marker.touch()
        initialize = {"type": "control_request", "request_id": "init",
                      "request": {"subtype": "initialize"}}
        interrupt = {"type": "control_request", "request_id": "stop",
                     "request": {"subtype": "interrupt"}}
        result, output, _ = self.run_provider(frames=(initialize, prompt(1), interrupt))
        self.assertEqual(result.returncode, 0, result.stderr)
        response = next(frame["response"]["response"] for frame in output
                        if frame.get("type") == "control_response")
        self.assertNotIn("model", response)
        self.assertTrue(any(model["value"] == "default" for model in response["models"]))
        init = next(frame for frame in output if frame.get("subtype") == "init")
        self.assertNotIn("model", init)
        self.assertTrue(any(frame.get("state") == "started" for frame in output))
        self.assertTrue(any(frame.get("type") == "result" for frame in output))
        marker.unlink()
        result, output, _ = self.run_provider(frames=(prompt(2),))
        self.assertEqual(result.returncode, 0, result.stderr)
        init = next(frame for frame in output if frame.get("subtype") == "init")
        self.assertEqual(init["model"], "claude-opus-5-5")

    def test_resume_can_branch_from_an_earlier_record_without_removing_turns(self):
        session = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        interrupt = {"type": "control_request", "request_id": "stop",
                     "request": {"subtype": "interrupt"}}
        result, _, _ = self.run_provider("--session-id", session,
                                        frames=(prompt(1), interrupt, prompt(2)))
        self.assertEqual(result.returncode, 0, result.stderr)
        history = next((self.config / "projects").glob(f"*/{session}.jsonl"))
        before = history.read_text().splitlines()
        (self.config / "fixture-resume-parent").write_text("prompt-1\n")
        result, _, _ = self.run_provider("--resume", session, frames=(prompt(3),))
        self.assertEqual(result.returncode, 0, result.stderr)
        after = history.read_text().splitlines()
        self.assertEqual(after[:len(before)], before)
        self.assertEqual(json.loads(after[len(before)])["parentUuid"], "prompt-1")
        uuids = [json.loads(line)["uuid"] for line in after if "uuid" in json.loads(line)]
        self.assertEqual(len(uuids), len(set(uuids)))

    def test_resume_parent_refuses_a_missing_record(self):
        (self.config / "fixture-resume-parent").write_text("missing-record\n")
        result, _, _ = self.run_provider("--resume", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
        self.assertEqual(result.returncode, 2)
        self.assertIn("Invalid fixture-resume-parent", result.stderr)

    def test_a_resumed_transcript_with_damaged_lines_is_read_past_them(self):
        session = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        mangled = "".join(c if c.isalnum() else "-" for c in str(self.project.resolve()))
        history = self.config / "projects" / mangled / f"{session}.jsonl"
        history.parent.mkdir(parents=True)
        good = {**prompt(0), "sessionId": session, "parentUuid": None}
        # A record that parses, one that doesn't, a value that isn't a record,
        # a record without content, and a last line a crash cut short.
        history.write_text(json.dumps(good) + "\n" + '{"type": "assistant", "uuid": \n'
                           + "42\n" + json.dumps({"type": "user", "uuid": "bare"}) + "\n"
                           + '{"type": "user", "uuid": "cut')
        result, output, _ = self.run_provider("--resume", session)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(any(frame.get("type") == "result" for frame in output), output)
        lines = history.read_text().splitlines()
        self.assertEqual(lines[4], '{"type": "user", "uuid": "cut')
        appended = [json.loads(line) for line in lines[5:]]
        self.assertTrue(appended, lines)
        # The fixture goes on from the last record it could read.
        self.assertEqual(appended[0]["parentUuid"], "bare")

    def test_a_transcript_ending_in_nuls_gets_its_next_record_on_a_line_of_its_own(self):
        # A crash can leave a file's last block zero-filled.
        session = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        mangled = "".join(c if c.isalnum() else "-" for c in str(self.project.resolve()))
        history = self.config / "projects" / mangled / f"{session}.jsonl"
        history.parent.mkdir(parents=True)
        history.write_bytes(json.dumps({**prompt(0), "sessionId": session}).encode() + b"\n" + b"\0" * 64)
        result, _, _ = self.run_provider("--resume", session)
        self.assertEqual(result.returncode, 0, result.stderr)
        lines = history.read_bytes().split(b"\n")
        self.assertEqual(lines[1], b"\0" * 64)
        self.assertEqual(json.loads(lines[2])["parentUuid"], "prompt-0")

    def test_a_transcript_ending_in_a_title_goes_on_from_its_last_message(self):
        session = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        mangled = "".join(c if c.isalnum() else "-" for c in str(self.project.resolve()))
        history = self.config / "projects" / mangled / f"{session}.jsonl"
        history.parent.mkdir(parents=True)
        history.write_text(json.dumps({**prompt(0), "sessionId": session, "parentUuid": None}) + "\n"
                           + json.dumps({"type": "custom-title", "customTitle": "Check"}) + "\n")
        result, _, _ = self.run_provider("--resume", session)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(history.read_text().splitlines()[2])["parentUuid"], "prompt-0")

    def test_a_transcript_that_cannot_be_read_is_refused_and_left_alone(self):
        session = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        mangled = "".join(c if c.isalnum() else "-" for c in str(self.project.resolve()))
        history = self.config / "projects" / mangled / f"{session}.jsonl"
        history.parent.mkdir(parents=True)
        # Claude Code writes an origin as an object.
        saved = json.dumps({**prompt(0), "origin": "human"}) + "\n"
        history.write_text(saved)
        result, _, _ = self.run_provider("--resume", session)
        self.assertEqual(result.returncode, 2, result.stderr)
        self.assertEqual(history.read_text(), saved)

    def test_compact_starts_a_new_chain_that_a_resumed_provider_goes_on_from(self):
        session = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        compact = {"type": "user", "uuid": "compact", "origin": {"kind": "human"},
                   "message": {"role": "user", "content": [{"type": "text", "text": "/compact"}]}}
        # The first turn stays busy until it is interrupted.
        interrupt = {"type": "control_request", "request_id": "stop",
                     "request": {"subtype": "interrupt"}}
        result, output, _ = self.run_provider(frames=(prompt(1), interrupt, compact))
        self.assertEqual(result.returncode, 0, result.stderr)
        live = [frame for frame in output if frame.get("type") in ("system", "user", "result")
                and frame.get("subtype") != "init"]
        # Live, the boundary comes first, then the summary and the result.
        compaction = next(index for index, frame in enumerate(live)
                          if frame.get("subtype") == "compact_boundary")
        self.assertTrue(live[compaction + 1].get("isSynthetic"), live)
        self.assertEqual(live[compaction + 2]["type"], "result", live)
        mangled = "".join(c if c.isalnum() else "-" for c in str(self.project.resolve()))
        history = self.config / "projects" / mangled / f"{session}.jsonl"
        records = [json.loads(line) for line in history.read_text().splitlines()]
        boundary = next(index for index, record in enumerate(records)
                        if record.get("subtype") == "compact_boundary")
        # The boundary starts a new chain, linked back only logically.
        self.assertIsNone(records[boundary]["parentUuid"])
        self.assertEqual(records[boundary]["logicalParentUuid"], records[boundary - 1]["uuid"])
        summary, caveat, command, stdout = records[boundary + 1:boundary + 5]
        self.assertTrue(summary["isCompactSummary"])
        self.assertEqual(summary["parentUuid"], records[boundary]["uuid"])
        self.assertTrue(caveat["isMeta"])
        self.assertTrue(command["message"]["content"].startswith("<command-name>/compact</command-name>"))
        self.assertTrue(stdout["repeatsCompactSummary"])
        resumed, _, _ = self.run_provider("--resume", session, frames=(prompt(3),))
        self.assertEqual(resumed.returncode, 0, resumed.stderr)
        later = [json.loads(line) for line in history.read_text().splitlines()][len(records):]
        self.assertEqual(later[0]["parentUuid"], stdout["uuid"])
        # Its records keep their own numbers after the compaction's.
        ids = [record["uuid"] for record in records + later]
        self.assertEqual(len(ids), len(set(ids)), ids)

    def test_a_plan_waits_for_its_answer_and_goes_on_in_the_mode_approved(self):
        (self.config / "fixture-plan.md").write_text("# Plan\n\n1. Edit\n")

        def answer(request, response):
            return {"type": "control_response", "response": {
                "subtype": "success", "request_id": f"fixture-plan-{request}", "response": response}}
        approve = {"behavior": "allow", "updatedInput": {}, "updatedPermissions": [
            {"type": "setMode", "mode": "acceptEdits", "destination": "session"}]}
        keep = {"behavior": "deny", "message": "Keep planning.\n\nWhat they want changed:\nSmaller steps"}
        result, output, _ = self.run_provider(
            frames=(prompt(1), answer("1-1", approve), prompt(2), answer("2-1", keep), answer("2-2", approve)))
        self.assertEqual(result.returncode, 0, result.stderr)
        asked = [frame["request"] for frame in output if frame.get("type") == "control_request"]
        self.assertEqual([request["tool_name"] for request in asked], ["ExitPlanMode"] * 3)
        self.assertTrue(all(request["requires_user_interaction"] for request in asked))
        plan = self.config / "plans" / "plan.md"
        self.assertEqual(asked[0]["input"], {"plan": "# Plan\n\n1. Edit\n", "planFilePath": str(plan)})
        # Keeping it planning revises the plan with what was asked for.
        self.assertEqual(asked[2]["input"]["plan"], "# Plan\n\n1. Edit\n\n## Revised\n\nSmaller steps\n")
        self.assertEqual(plan.read_text(), asked[2]["input"]["plan"])
        calls = [block for frame in output if frame.get("type") == "assistant"
                 for block in frame["message"]["content"] if block.get("type") == "tool_use"]
        # As Claude Code's model does, the call itself carries no plan.
        self.assertEqual([(call["name"], call["input"]) for call in calls if "PlanMode" in call["name"]], [
            ("EnterPlanMode", {}), ("ExitPlanMode", {}),
            ("EnterPlanMode", {}), ("ExitPlanMode", {}), ("ExitPlanMode", {})])
        self.assertEqual([call["name"] for call in calls if call["name"] == "Write"], ["Write"] * 3)
        modes = [frame["permissionMode"] for frame in output
                 if frame.get("type") == "system" and "permissionMode" in frame]
        self.assertEqual(modes, ["plan", "acceptEdits", "plan", "acceptEdits"])
        results = {block["tool_use_id"]: block for frame in output if frame.get("type") == "user"
                   for block in frame["message"]["content"]
                   if isinstance(block, dict) and block.get("type") == "tool_result"}
        approved = results["fixture-plan-tool-1-1"]
        self.assertFalse(approved.get("is_error", False))
        self.assertTrue(approved["content"].startswith("User has approved your plan."), approved)
        self.assertTrue(approved["content"].endswith("## Approved Plan:\n# Plan\n\n1. Edit\n"), approved)
        kept = results["fixture-plan-tool-2-1"]
        self.assertEqual((kept["is_error"], kept["content"]), (True, keep["message"]))
        settled = [frame for frame in output if frame.get("type") == "result"]
        self.assertEqual(len(settled), 2)
        self.assertEqual([denial["tool_use_id"] for denial in settled[1]["permission_denials"]],
                         ["fixture-plan-tool-2-1"])

    def test_a_plan_proposed_in_plan_mode_does_not_enter_it_again(self):
        (self.config / "fixture-plan.md").write_text("# Plan\n")
        result, output, _ = self.run_provider("--permission-mode", "plan", frames=(prompt(1),))
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = [block["name"] for frame in output if frame.get("type") == "assistant"
                 for block in frame["message"]["content"] if block.get("type") == "tool_use"]
        self.assertEqual(calls, ["Write", "ExitPlanMode"])

    def test_bypass_is_refused_unless_the_session_was_launched_in_it(self):
        frame = {"type": "control_request", "request_id": "mode",
                 "request": {"subtype": "set_permission_mode", "mode": "bypassPermissions"}}
        for arguments, expected in [
            (("--permission-mode", "default"), "error"),
            (("--permission-mode", "bypassPermissions"), "success"),
            (("--permission-mode", "default", "--permission-mode", "bypassPermissions"), "success"),
        ]:
            with self.subTest(arguments=arguments):
                result, output, _ = self.run_provider(*arguments, frames=(frame,))
                self.assertEqual(result.returncode, 0, result.stderr)
                answers = [f["response"] for f in output if f.get("type") == "control_response"]
                self.assertEqual([a["subtype"] for a in answers], [expected])

    def test_a_denied_tool_call_is_reported_blocked_and_fails_with_its_reason(self):
        (self.config / "fixture-tools.jsonl").write_text(
            json.dumps({"name": "Read", "input": {"file_path": "README.md"}, "result": "# Project"})
            + "\n"
            + json.dumps({"name": "Bash", "input": {"command": "git push"},
                          "result": "Everything up-to-date",
                          "denied": "Pushing needs your approval"})
            + "\n")
        result, output, _ = self.run_provider()
        self.assertEqual(result.returncode, 0, result.stderr)
        denials = [frame for frame in output if frame.get("subtype") == "permission_denied"]
        self.assertEqual(len(denials), 1, output)
        denial = denials[0]
        self.assertEqual((denial["tool_name"], denial["decision_reason"]),
                         ("Bash", "Pushing needs your approval"))
        # Claude Code checks the call before running it, and names only the
        # call: the adapter takes its input from the call itself.
        calls = [block["id"] for frame in output if frame.get("type") == "assistant"
                 for block in frame["message"]["content"] if block.get("type") == "tool_use"]
        self.assertIn(denial["tool_use_id"], calls)
        self.assertNotIn("tool_input", denial)
        result_at = next(at for at, frame in enumerate(output) if frame.get("type") == "user"
                         and any(isinstance(block, dict) and block.get("tool_use_id") == denial["tool_use_id"]
                                 for block in frame["message"]["content"]))
        self.assertLess(output.index(denial), result_at)
        history = "".join(path.read_text() for path in (self.config / "projects").rglob("*.jsonl"))
        self.assertIn(denial["tool_use_id"], history)
        self.assertNotIn("permission_denied", history)
        results = {block["tool_use_id"]: block for frame in output if frame.get("type") == "user"
                   for block in frame["message"]["content"] if isinstance(block, dict)
                   and block.get("type") == "tool_result"}
        self.assertEqual(results[denial["tool_use_id"]]["is_error"], True)
        self.assertEqual(results[denial["tool_use_id"]]["content"], "Pushing needs your approval")
        allowed = [block for block in results.values() if block["tool_use_id"] != denial["tool_use_id"]]
        self.assertEqual([block["is_error"] for block in allowed], [False])

    def test_an_exit_line_ends_the_provider_mid_turn_without_a_result(self):
        self.frames({"type": "assistant", "uuid": "partial-@TURN@",
                     "message": {"id": "partial-@TURN@", "role": "assistant",
                                 "content": [{"type": "text", "text": "Starting the migration."}]}},
                    {"_exit": 3},
                    {"type": "assistant", "uuid": "never", "message": {
                        "id": "never", "role": "assistant", "content": [{"type": "text", "text": "never"}]}})
        result, output, _ = self.run_provider()
        self.assertEqual(result.returncode, 3)
        self.assertIn("exited with status 3 mid-turn", result.stderr)
        self.assertEqual(self.texts(output), ["Starting the migration."])
        self.assertFalse(any(frame.get("type") == "result" for frame in output))
        # Every turn that reaches it exits again.
        again, _, _ = self.run_provider()
        self.assertEqual(again.returncode, 3)

    def test_an_exit_line_once_lets_the_resumed_provider_go_on(self):
        self.frames({"_exit": 1, "_once": True})
        first, _, _ = self.run_provider()
        self.assertEqual(first.returncode, 1)
        self.assertTrue((self.config / "fixture-frames.exited").exists())
        resumed, output, _ = self.run_provider("--resume", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
        self.assertEqual(resumed.returncode, 0, resumed.stderr)
        self.assertTrue(any(frame.get("type") == "result" for frame in output), output)
        # Each once-only line exits once: a second goes on until it has.
        self.frames({"_exit": 1, "_once": True}, {"_exit": 4, "_once": True})
        (self.config / "fixture-frames.exited").unlink()
        self.assertEqual(self.run_provider()[0].returncode, 1)
        self.assertEqual(self.run_provider()[0].returncode, 4)
        self.assertEqual(self.run_provider()[0].returncode, 0)
        self.frames({"_exit": 1, "_once": True})
        # Removing the record arms it again.
        (self.config / "fixture-frames.exited").unlink()
        rearmed, _, _ = self.run_provider()
        self.assertEqual(rearmed.returncode, 1)

    def test_a_stop_for_a_task_the_frames_started_patches_it_killed_without_a_notice(self):
        # As Claude Code 2.1.296 answers a stop for an agent that already sent
        # its notice and is waiting on its own background work.
        self.frames({"type": "system", "subtype": "task_started", "uuid": "start-@TURN@",
                     "task_id": "fixture-task-toolu_reviewer_1", "tool_use_id": "toolu_reviewer_1",
                     "task_type": "local_agent", "description": "Review restart safety"},
                    {"type": "result", "uuid": "result-@TURN@", "subtype": "success",
                     "is_error": False},
                    {"_end": True})
        stop = {"type": "control_request", "request_id": "stop-1",
                "request": {"subtype": "stop_task", "task_id": "fixture-task-toolu_reviewer_1"}}
        result, output, _ = self.run_provider(frames=(prompt(1), stop))
        self.assertEqual(result.returncode, 0, result.stderr)
        answered = next(index for index, frame in enumerate(output)
                        if frame.get("type") == "control_response")
        self.assertEqual(output[answered]["response"]["request_id"], "stop-1")
        after = output[answered + 1:]
        self.assertEqual(
            [(frame.get("subtype"), frame.get("task_id"), frame.get("patch")) for frame in after],
            [("task_updated", "fixture-task-toolu_reviewer_1", {"status": "killed"})])

    def test_a_stopped_command_leaves_the_list_of_what_runs_after_its_set_time(self):
        (self.config / "fixture-stop-task-seconds").write_text("0.5\n")
        tasks = [{"task_id": name, "task_type": "local_bash", "description": name}
                 for name in ("serve", "follow")]
        self.frames(*({"type": "system", "subtype": "task_started", "uuid": f"{task['task_id']}-@TURN@",
                       "tool_use_id": f"call-{task['task_id']}", **task} for task in tasks),
                    {"type": "system", "subtype": "background_tasks_changed",
                     "uuid": "level-@TURN@", "tasks": tasks},
                    {"type": "result", "uuid": "result-@TURN@", "subtype": "success",
                     "is_error": False},
                    {"_end": True})
        peer = self.start_peer()
        peer.send(prompt(1))
        peer.result()
        asked = time.monotonic()
        peer.send(control("stop_task", "stop-1", task_id="serve"))
        self.assertEqual(peer.response("stop-1")["response"]["subtype"], "success")
        peer.until(lambda frame: frame.get("subtype") == "task_updated")
        self.assertGreaterEqual(time.monotonic() - asked, 0.5)
        level = peer.until(lambda frame: frame.get("subtype") == "background_tasks_changed")
        self.assertEqual([task["task_id"] for task in level["tasks"]], ["follow"])
        peer.finish()

    def test_a_running_call_asked_into_the_background_releases_its_frames(self):
        self.frames({"type": "assistant", "uuid": "call", "message": {
                        "id": "call", "role": "assistant", "content": [
                            {"type": "tool_use", "id": "build", "name": "Bash",
                             "input": {"command": "make"}}]}},
                    {"_await": "backgrounded-build"},
                    {"type": "user", "uuid": "moved", "message": {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "build", "content": "Moved"}]}},
                    {"type": "result", "uuid": "result-@TURN@", "subtype": "success",
                     "is_error": False},
                    {"_end": True})
        peer = self.start_peer()
        peer.send(prompt(1))
        peer.until(lambda frame: frame.get("uuid") == "call")
        for call, moves in (("other", False), ("build", True)):
            peer.send(control("background_tasks", f"move-{call}", tool_use_id=call))
            self.assertEqual(peer.response(f"move-{call}")["response"]["response"],
                             {"backgrounded": moves})
        peer.until(lambda frame: frame.get("uuid") == "moved")
        peer.result()
        peer.finish()

    def test_a_stop_for_a_working_scene_agent_still_reports_it_stopped(self):
        (self.config / "fixture-subagents").touch()
        stop = {"type": "control_request", "request_id": "stop-1",
                "request": {"subtype": "stop_task", "task_id": "fixture-task-scout-1"}}
        interrupt = {"type": "control_request", "request_id": "stop-2",
                     "request": {"subtype": "interrupt"}}
        result, output, _ = self.run_provider(frames=(prompt(1), stop, interrupt))
        self.assertEqual(result.returncode, 0, result.stderr)
        notices = [(frame["task_id"], frame["status"]) for frame in output
                   if frame.get("subtype") == "task_notification"]
        # Scout is stopped by its own Stop, Planner by the interrupt, once each.
        self.assertEqual(notices, [("fixture-task-scout-1", "stopped"),
                                   ("fixture-task-planner-1", "stopped")])
        self.assertFalse(any(frame.get("subtype") == "task_updated" for frame in output), output)

    def send_now(self, answer, *, subagents=False):
        (self.config / "fixture-send-now").write_text(f"{answer}\n0\n")
        if subagents:
            (self.config / "fixture-subagents").touch()
        queued = [dict(prompt(2), uuid="queued-a"), dict(prompt(3), uuid="queued-b")]
        cancel = {"type": "control_request", "request_id": "cancel-1",
                  "request": {"subtype": "cancel_async_message", "message_uuid": "queued-b"}}
        now = {"type": "control_request", "request_id": "now-1",
               "request": {"subtype": "interrupt", "send_now": True, "message_uuid": "queued-a"}}
        result, output, _ = self.run_provider(frames=(prompt(1), *queued, cancel, now))
        self.assertEqual(result.returncode, 0, result.stderr)
        answered = next(index for index, frame in enumerate(output)
                        if frame.get("type") == "control_response"
                        and frame["response"]["request_id"] == "now-1")
        return output, output[answered]["response"]["response"], output[answered + 1:]

    def test_a_first_turn_that_finishes_by_itself_then_starts_what_was_queued(self):
        (self.config / "fixture-first-turn-seconds").write_text("1\n")
        queued = [dict(prompt(2), uuid="queued-a"), dict(prompt(3), uuid="queued-b")]
        peer = self.start_peer()
        peer.send(prompt(1), *queued)
        # Keep stdin open until the first turn and its queued successor end.
        peer.result()
        peer.result()
        output = peer.finish()
        lifecycle = [(frame["command_uuid"], frame["state"]) for frame in output
                     if frame.get("type") == "command_lifecycle"]
        self.assertEqual(lifecycle[-4:], [("queued-a", "started"), ("queued-b", "started"),
                                          ("queued-a", "completed"), ("queued-b", "completed")])
        results = [frame for frame in output if frame.get("type") == "result"]
        self.assertEqual(len(results), 2)
        self.assertEqual([frame["uuid"] for frame in output if frame.get("isReplay")],
                         ["queued-a", "queued-b"])

    def test_the_default_composer_has_its_model_effort_usage_and_context(self):
        (self.config / "fixture-first-turn-seconds").write_text("0\n")
        peer = self.start_peer()

        def answer(subtype):
            peer.send(control(subtype))
            return peer.response(subtype)["response"]["response"]

        [model] = answer("initialize")["models"]
        self.assertIn("high", model["supportedEffortLevels"])
        limits = answer("get_usage")["rate_limits"]
        for window in ("five_hour", "seven_day"):
            self.assertGreater(limits[window]["utilization"], 0)
            self.assertGreater(limits[window]["resets_at"], time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()))
        context = answer("get_context_usage")
        self.assertTrue(0 < context["totalTokens"] < context["autoCompactThreshold"] < context["maxTokens"])
        # The ring doesn't jump between what a reply reports and this.
        peer.send(prompt(1))
        usage = peer.until(lambda frame: frame.get("type") == "assistant")["message"]["usage"]
        self.assertEqual(usage["input_tokens"] + usage["cache_read_input_tokens"], context["totalTokens"])
        peer.result()
        for name in ("usage", "context-usage"):
            (self.config / f"fixture-{name}.json").write_text("{}")
        self.assertEqual(answer("get_usage"), {})
        self.assertEqual(answer("get_context_usage"), {})
        peer.finish()

    def test_a_held_turn_ends_once_its_file_is_removed(self):
        (self.config / "fixture-first-turn-seconds").write_text("0\n")
        hold = self.config / "fixture-hold-turn"
        hold.touch()
        peer = self.start_peer()
        peer.send(prompt(1))
        peer.until(lambda frame: frame.get("subtype") == "init")
        # Its time is up, and it still answers what comes during it.
        for request in ("first", "second"):
            peer.send(control("get_context_usage", request))
            peer.response(request)
        self.assertFalse(any(frame.get("type") == "result" for frame in peer.frames))
        hold.unlink()
        self.assertFalse(peer.result()["is_error"])
        peer.finish()

    def test_every_turn_takes_its_set_time_and_the_turn_log_names_its_process_and_prompts(self):
        (self.config / "fixture-turn-seconds").write_text("1\n")
        (self.config / "fixture-turns.jsonl").touch()
        peer = self.start_peer()

        def numbered(number):
            return dict(prompt(number), message={"role": "user", "content": f"Queued prompt {number}"})

        # A later turn takes the set time too, unlike the default fixture's.
        for number in (1, 2):
            started = time.monotonic()
            peer.send(numbered(number))
            self.assertFalse(peer.result()["is_error"])
            self.assertGreaterEqual(time.monotonic() - started, 1)
        peer.send(numbered(3), control("interrupt", "stop"))
        self.assertTrue(peer.result()["is_error"])
        peer.finish()
        log = [json.loads(line) for line in (self.config / "fixture-turns.jsonl").read_text().splitlines()]
        self.assertEqual([(row["event"], row["turn"]) for row in log],
                         [("started", 1), ("succeeded", 1), ("started", 2), ("succeeded", 2),
                          ("started", 3), ("interrupted", 3)])
        self.assertEqual([row["prompts"] for row in log if row["event"] == "started"],
                         [["Queued prompt 1"], ["Queued prompt 2"], ["Queued prompt 3"]])
        self.assertEqual({row["pid"] for row in log}, {peer.process.pid})
        # The test runner started the provider, so it heads the processes above it.
        self.assertEqual(log[0]["ancestors"][0]["pid"], os.getpid())
        self.assertEqual(log[0]["ancestors"][0]["executable"], os.path.realpath(sys.executable))
        self.assertGreaterEqual(log[1]["time"] - log[0]["time"], 1)

    def test_turn_seconds_that_are_not_whole_seconds_are_refused(self):
        (self.config / "fixture-turn-seconds").write_text("1.5\n")
        result, _, _ = self.run_provider()
        self.assertEqual(result.returncode, 2)
        self.assertIn("fixture-turn-seconds must hold whole seconds", result.stderr)

    def test_next_input_joins_the_running_turn_at_its_next_step_and_later_input_waits(self):
        (self.config / "fixture-first-turn-seconds").write_text("2\n")
        self.frames({"type": "assistant", "uuid": "build-@TURN@", "message": {
                        "id": "build-@TURN@", "role": "assistant", "content": [
                            {"type": "tool_use", "id": "build", "name": "Bash",
                             "input": {"command": "make release"}}]}},
                    {"_sleep": 1},
                    {"type": "assistant", "uuid": "built-@TURN@", "message": {
                        "id": "built-@TURN@", "role": "assistant",
                        "content": [{"type": "text", "text": "The build finished."}]}})
        steer = dict(prompt(2), uuid="steer-a", priority="next")
        later = dict(prompt(3), uuid="later-a", priority="later")
        peer = self.start_peer()
        peer.send(prompt(1), steer, later)
        # The input stays open until both turns end, as the app keeps it.
        peer.result()
        peer.result()
        output = peer.finish()
        lifecycle = [(frame["command_uuid"], frame["state"]) for frame in output
                     if frame.get("type") == "command_lifecycle" and frame["command_uuid"] != "prompt-1"]
        self.assertEqual(lifecycle, [("steer-a", "queued"), ("later-a", "queued"),
                                     ("steer-a", "started"), ("steer-a", "completed"),
                                     ("later-a", "started"), ("later-a", "completed")])
        texts = self.texts(output)
        answered = next(index for index, text in enumerate(texts) if text.startswith("Thanks"))
        self.assertLess(answered, texts.index("The build finished."))
        # Both turns' results: the steer ended none of its own.
        self.assertEqual(len([frame for frame in output if frame.get("type") == "result"]), 2)
        self.assertEqual([frame["uuid"] for frame in output if frame.get("isReplay")],
                         ["steer-a", "later-a"])

    def test_fixture_steer_hook_runs_for_each_next_message_and_preserves_wire_stream(self):
        interpreter = os.path.realpath(sys.executable)
        (self.config / "fixture-first-turn-seconds").write_text("0\n")
        work_hook = self.config / "fixture-work"
        work_hook.write_text(
            f"#!{interpreter}\n"
            "import json, sys\n"
            "step = int(sys.argv[3])\n"
            "if step == 1:\n"
            '    print(json.dumps({"type": "assistant", "uuid": "step-1", "message": {"id": "step-1", "role": "assistant", "content": [{"type": "text", "text": "step-1"}]}}))\n'
            '    print(json.dumps({"_await": "step1"}))\n'
            "elif step == 2:\n"
            '    print(json.dumps({"type": "assistant", "uuid": "step-2", "message": {"id": "step-2", "role": "assistant", "content": [{"type": "text", "text": "step-2"}]}}))\n'
            '    print(json.dumps({"_await": "step2"}))\n'
            "elif step == 3:\n"
            '    print(json.dumps({"type": "assistant", "uuid": "step-3", "message": {"id": "step-3", "role": "assistant", "content": [{"type": "text", "text": "step-3"}]}}))\n'
        )
        work_hook.chmod(0o755)

        steer_log = self.root / "steer-log.jsonl"
        steer_hook = self.config / "fixture-steer"
        steer_hook.write_text(
            f"#!{interpreter}\n"
            "import json, os, sys\n"
            "try:\n"
            "    os.fstat(3)\n"
            "    fd3_open = True\n"
            "except OSError:\n"
            "    fd3_open = False\n"
            f"with open({str(steer_log)!r}, 'a', encoding='utf-8') as out:\n"
            "    out.write(json.dumps({\n"
            "        'history': sys.argv[1],\n"
            "        'turn': sys.argv[2],\n"
            "        'mode': os.environ.get('FIXTURE_MODE'),\n"
            "        'prompt': sys.stdin.read(),\n"
            "        'fd3_open': fd3_open,\n"
            "    }) + '\\n')\n"
            "print('non-json stdout noise from fixture-steer')\n"
        )
        steer_hook.chmod(0o755)

        steer1 = {"type": "user", "uuid": "steer-1", "priority": "next",
                  "message": {"role": "user", "content": "First steer text"}}
        later1 = {"type": "user", "uuid": "later-1", "priority": "later",
                  "message": {"role": "user", "content": "Later queued text"}}
        steer2 = {"type": "user", "uuid": "steer-2", "priority": "next",
                  "message": {"role": "user", "content": [
                      {"type": "text", "text": "Second "},
                      {"type": "text", "text": "steer"},
                  ]}}

        peer = self.start_peer()
        peer.send(prompt(1))
        peer.until(lambda frame: frame.get("uuid") == "step-1")
        peer.send(steer1, later1)
        peer.until(lambda frame: frame.get("type") == "command_lifecycle"
                   and frame.get("command_uuid") == "later-1"
                   and frame.get("state") == "queued")
        (self.config / "fixture-release.step1").touch()

        peer.until(lambda frame: frame.get("uuid") == "step-2")
        peer.send(steer2)
        peer.until(lambda frame: frame.get("type") == "command_lifecycle"
                   and frame.get("command_uuid") == "steer-2"
                   and frame.get("state") == "queued")
        (self.config / "fixture-release.step2").touch()

        peer.result()
        peer.result()
        output = peer.finish()

        logged = [json.loads(line) for line in steer_log.read_text().splitlines() if line.strip()]
        self.assertEqual([row["prompt"] for row in logged], ["First steer text", "Second steer"])
        self.assertEqual([row["turn"] for row in logged], ["1", "1"])
        self.assertEqual([row["mode"] for row in logged], ["default", "default"])
        self.assertEqual([row["fd3_open"] for row in logged], [False, False])
        self.assertTrue(all(row["history"].endswith(".jsonl") for row in logged))

        steered_ids = [frame["uuid"] for frame in output
                       if frame.get("uuid", "").startswith("fixture-steered-")]
        self.assertEqual(steered_ids, ["fixture-steered-1-1", "fixture-steered-1-1-2"])

        for steer_uuid, reply_uuid in (("steer-1", "fixture-steered-1-1"),
                                       ("steer-2", "fixture-steered-1-1-2")):
            replay_at = next(i for i, f in enumerate(output)
                             if f.get("uuid") == steer_uuid and f.get("isReplay"))
            started_at = next(i for i, f in enumerate(output)
                              if f.get("type") == "command_lifecycle"
                              and f.get("command_uuid") == steer_uuid
                              and f.get("state") == "started")
            reply_at = next(i for i, f in enumerate(output) if f.get("uuid") == reply_uuid)
            completed_at = next(i for i, f in enumerate(output)
                                if f.get("type") == "command_lifecycle"
                                and f.get("command_uuid") == steer_uuid
                                and f.get("state") == "completed")
            self.assertLess(replay_at, started_at)
            self.assertLess(started_at, reply_at)
            self.assertLess(reply_at, completed_at)

        history_path = next((self.config / "projects").glob("*/*.jsonl"))
        history_uuids = [json.loads(line)["uuid"] for line in history_path.read_text().splitlines()]
        self.assertEqual(len(history_uuids), len(set(history_uuids)))
        self.assertIn("fixture-steered-1-1", history_uuids)
        self.assertIn("fixture-steered-1-1-2", history_uuids)

        # A failing fixture-steer hook exits 2 and reports the failure on stderr.
        work_hook.unlink()
        (self.config / "fixture-first-turn-seconds").unlink()
        for rel in ("fixture-release.step1", "fixture-release.step2"):
            (self.config / rel).unlink()
        self.frames(
            {"_await": "fail_steer"},
            {"type": "assistant", "uuid": "after-fail", "message": {
                "id": "after-fail", "role": "assistant",
                "content": [{"type": "text", "text": "unreachable"}]}},
        )
        steer_hook.write_text("#!/bin/sh\nprintf '%s\\n' 'steer hook failed' >&2\nexit 17\n")
        steer_hook.chmod(0o755)

        fail_peer = self.start_peer()
        fail_peer.send(prompt(10))
        fail_peer.until(lambda frame: frame.get("subtype") == "init")
        fail_peer.send(dict(prompt(11), uuid="steer-fail", priority="next"))
        fail_peer.until(lambda frame: frame.get("type") == "command_lifecycle"
                        and frame.get("command_uuid") == "steer-fail"
                        and frame.get("state") == "queued")
        (self.config / "fixture-release.fail_steer").touch()
        self.assertEqual(fail_peer.process.wait(timeout=HANG_GUARD), 2)
        stderr_text = fail_peer.process.stderr.read().decode()
        self.assertIn(f"fixture: {self.config.resolve() / 'fixture-steer'} failed", stderr_text)
        self.assertIn("steer hook failed", stderr_text)

    def test_a_stop_can_take_a_steer_into_its_turn_and_answer_after_its_record(self):
        (self.config / "fixture-stop-takes-steers").touch()
        (self.config / "fixture-stop-answer-seconds").write_text("1.5\n")
        self.frames({"_sleep": 30})
        steer = dict(prompt(2), uuid="steer-a", priority="next")
        later = dict(prompt(3), uuid="later-a", priority="later")
        interrupt = {"type": "control_request", "request_id": "stop",
                     "request": {"subtype": "interrupt"}}
        started = time.monotonic()
        result, output, _ = self.run_provider(frames=(prompt(1), steer, later, interrupt))
        self.assertEqual(result.returncode, 0, result.stderr)
        # The record, then the answer, which lists neither message, then the
        # result; nothing says the steer started.
        record = next(index for index, frame in enumerate(output) if frame.get("uuid") == "fixture-stop-1")
        self.assertEqual(output[record]["message"]["content"][0]["text"], "[Request interrupted by user]")
        answer = next(index for index, frame in enumerate(output)
                      if frame.get("type") == "control_response")
        settled = next(index for index, frame in enumerate(output) if frame.get("type") == "result")
        self.assertLess(record, answer)
        self.assertLess(answer, settled)
        self.assertEqual(output[answer]["response"]["response"], {"still_queued": []})
        self.assertGreaterEqual(time.monotonic() - started, 1.5)
        self.assertFalse(any(frame.get("isReplay") for frame in output))
        self.assertEqual([(frame["command_uuid"], frame["state"]) for frame in output
                          if frame.get("type") == "command_lifecycle" and frame["command_uuid"] != "prompt-1"],
                         [("steer-a", "queued"), ("later-a", "queued")])
        # The steer is recorded in the stopped turn, ahead of its stop; the
        # later message is dropped.
        history = next((self.config / "projects").glob("*/*.jsonl"))
        records = [json.loads(line) for line in history.read_text().splitlines()]
        self.assertEqual([record.get("uuid") for record in records[-2:]], ["steer-a", "fixture-stop-1"])
        self.assertNotIn("later-a", [record.get("uuid") for record in records])

    def test_a_stop_withdraws_the_requests_the_frames_left_waiting_first(self):
        # As Claude Code 2.1.296 does: withdraw the requests still waiting
        # before answering the interrupt.
        def asks(request_id):
            return {"type": "control_request", "request_id": request_id,
                    "request": {"subtype": "can_use_tool", "tool_name": "Bash",
                                "tool_use_id": f"tool-{request_id}", "input": {"command": "true"}}}

        answered_id = "ask one\n"
        waiting_id = "ask two * [with punctuation]\n"
        self.frames(asks(answered_id), asks(waiting_id), asks(waiting_id),
                    asks(None), asks(34), asks(""), asks("withdrawn"),
                    {"type": "control_cancel_request", "request_id": "withdrawn"},
                    {"_sleep": 30})
        answered = {"type": "control_response",
                    "response": {"subtype": "success", "request_id": answered_id,
                                 "response": {"behavior": "allow", "updatedInput": {}}}}
        interrupt = {"type": "control_request", "request_id": "stop",
                     "request": {"subtype": "interrupt"}}
        result, output, elapsed = self.run_provider(frames=(prompt(1), answered, interrupt))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertLess(elapsed, 30)
        cancels = [index for index, frame in enumerate(output)
                   if frame.get("type") == "control_cancel_request"
                   and frame["request_id"] != "withdrawn"]
        # Only the one still waiting, and before the stop's answer and result.
        self.assertEqual([output[index]["request_id"] for index in cancels], [waiting_id])
        self.assertEqual(sum(frame.get("type") == "control_cancel_request"
                             and frame.get("request_id") == "withdrawn" for frame in output), 1)
        answer = next(index for index, frame in enumerate(output)
                      if frame.get("type") == "control_response")
        settled = next(index for index, frame in enumerate(output) if frame.get("type") == "result")
        self.assertLess(cancels[0], min(answer, settled))

    def test_a_stop_after_a_replay_settles_does_not_withdraw_its_requests(self):
        ask = {"type": "control_request", "request_id": "same-id-on-every-turn",
               "request": {"subtype": "can_use_tool", "tool_name": "Bash",
                           "tool_use_id": "tool-@TURN@", "input": {"command": "true"}}}
        interrupt = {"type": "control_request", "request_id": "stop",
                     "request": {"subtype": "interrupt"}}
        (self.config / "fixture-frames-before-start").touch()
        for final_frames in ([{"_end": True}],
                             [{"type": "result", "subtype": "success"}, {"_sleep": 30}]):
            with self.subTest(final_frames=final_frames):
                self.frames(ask, *final_frames)
                result, output, _ = self.run_provider(frames=(prompt(1), interrupt))
                self.assertEqual(result.returncode, 0, result.stderr)
                requests = [(frame["type"], frame["request_id"]) for frame in output
                            if frame.get("type") in ("control_request", "control_cancel_request")]
                self.assertEqual(requests, [("control_request", ask["request_id"])])
                self.assertTrue(any(frame.get("type") == "control_response" for frame in output))

    def test_a_stop_answer_delay_that_is_not_seconds_is_refused(self):
        (self.config / "fixture-stop-answer-seconds").write_text("soon\n")
        interrupt = {"type": "control_request", "request_id": "stop",
                     "request": {"subtype": "interrupt"}}
        result, _, _ = self.run_provider(frames=(prompt(1), interrupt))
        self.assertEqual(result.returncode, 2)
        self.assertIn("fixture-stop-answer-seconds must hold seconds", result.stderr)

    def test_send_now_is_advertised_only_with_its_switch(self):
        _, output, _ = self.run_provider()
        init = next(frame for frame in output if frame.get("subtype") == "init")
        self.assertNotIn("capabilities", init)
        (self.config / "fixture-send-now").touch()
        _, output, _ = self.run_provider()
        init = next(frame for frame in output if frame.get("subtype") == "init")
        self.assertEqual(init["capabilities"], ["interrupt_send_now_v1"])

    def test_send_now_delivering_cuts_the_turn_short_and_starts_what_is_still_queued(self):
        _, answer, after = self.send_now("delivering", subagents=True)
        self.assertEqual(answer, {"still_queued": ["queued-a"], "send_now": "delivering"})
        made_way = after[0]
        self.assertEqual((made_way["type"], made_way["subtype"], made_way["terminal_reason"]),
                         ("result", "success", "aborted_streaming"))
        self.assertEqual([frame["uuid"] for frame in after if frame.get("isReplay")], ["queued-a"])
        self.assertEqual([(frame["command_uuid"], frame["state"]) for frame in after
                          if frame.get("type") == "command_lifecycle"],
                         [("queued-a", "started"), ("queued-a", "completed")])
        self.assertEqual(after[-1]["terminal_reason"], "completed")
        # Subagents keep running: none is stopped.
        self.assertFalse(any(frame.get("subtype") == "task_notification" for frame in after))

    def test_stop_without_record_saves_only_the_conversation_messages(self):
        (self.config / "fixture-stop-without-record").touch()
        (self.config / "fixture-session-idle").touch()
        interrupt = {"type": "control_request", "request_id": "stop",
                     "request": {"subtype": "interrupt"}}
        result, output, _ = self.run_provider(frames=(prompt(1), interrupt))
        self.assertEqual(result.returncode, 0, result.stderr)
        response, settled, idle = output[-3:]
        self.assertEqual(response["response"]["request_id"], "stop")
        self.assertEqual(response["response"]["subtype"], "success")
        self.assertEqual((settled["type"], settled["subtype"], settled["is_error"]),
                         ("result", "success", False))
        self.assertEqual(idle["state"], "idle")
        history = next((self.config / "projects").glob("*/*.jsonl"))
        self.assertEqual([json.loads(line)["type"] for line in history.read_text().splitlines()],
                         ["user", "assistant"])

    def test_send_now_withdraws_a_waiting_question_before_starting_the_queue(self):
        (self.config / "fixture-send-now").touch()
        self.frames(
            {"type": "assistant", "uuid": "ask-message",
             "message": {"role": "assistant", "content": [
                 {"type": "tool_use", "id": "ask-tool", "name": "AskUserQuestion", "input": {}}
             ]}},
            control("can_use_tool", "waiting question", tool_name="AskUserQuestion",
                    tool_use_id="ask-tool", input={}),
            {"_await": "answer"},
        )
        peer = self.start_peer()
        peer.send(prompt(1))
        peer.until(lambda frame: frame.get("request_id") == "waiting question")
        now = control("interrupt", "send-now", send_now=True, message_uuid="prompt-2")

        peer.send(now)
        self.assertEqual(peer.response("send-now")["response"]["response"],
                         {"still_queued": [], "send_now": "nothing_waiting"})
        self.assertFalse(any(frame["type"] == "control_cancel_request" for frame in peer.frames))

        peer.send(dict(prompt(2), priority="later"), now)
        self.assertEqual(peer.response("send-now")["response"]["response"],
                         {"still_queued": ["prompt-2"], "send_now": "stopped"})
        self.assertEqual(peer.frames[-2],
                         {"type": "control_cancel_request", "request_id": "waiting question"})
        self.assertEqual(peer.result()["terminal_reason"], "aborted_tools")
        peer.until(lambda frame: frame.get("command_uuid") == "prompt-2"
                   and frame.get("state") == "started")
        self.assertEqual(peer.result()["terminal_reason"], "completed")

    def test_send_now_stopped_records_a_stop_then_starts_the_queue(self):
        _, answer, after = self.send_now("stopped")
        self.assertEqual(answer["send_now"], "stopped")
        self.assertEqual(after[0]["message"]["content"][0]["text"], "[Request interrupted by user]")
        self.assertEqual(after[1]["terminal_reason"], "aborted_streaming")
        self.assertEqual([frame["uuid"] for frame in after if frame.get("isReplay")], ["queued-a"])

    def compacting_after_send_now(self, result="success", *, stop=False):
        (self.config / "fixture-send-now").write_text("stopped\n0\n")
        (self.config / "fixture-compaction").write_text(f"{result}\n")
        peer = self.start_peer()

        def now(request_id, uuid):
            return control("interrupt", request_id, send_now=True, message_uuid=uuid)

        peer.send(prompt(1), dict(prompt(2), uuid="queued-a"), now("now-1", "queued-a"))
        peer.until(lambda frame: frame.get("subtype") == "status" and frame.get("status") == "compacting")
        # Queued and sent now while the turn that took the first one compacts.
        peer.send(dict(prompt(3), uuid="queued-b"), now("now-2", "queued-b"))
        peer.response("now-2")
        if stop:
            peer.send(control("interrupt", "stop"))
            peer.response("stop")
        else:
            (self.config / "fixture-release.compacted").touch()
        peer.result()
        if stop:
            # Keep stdin open and compaction unreleased. A stopped provider
            # starts this prompt immediately, while a stuck one queues it.
            peer.send(dict(prompt(4), uuid="after-stop"))
            lifecycle = peer.until(lambda frame: frame.get("command_uuid") == "after-stop")
            self.assertEqual(lifecycle["state"], "started")
            peer.result()
        return peer.finish()

    def test_a_queued_turn_compacts_first_and_a_send_now_meanwhile_goes_in_after_it(self):
        output = self.compacting_after_send_now()
        answers = {frame["response"]["request_id"]: frame["response"]["response"]
                   for frame in output if frame.get("type") == "control_response"}
        self.assertEqual(answers["now-1"]["send_now"], "stopped")
        self.assertEqual(answers["now-2"]["send_now"], "delivering")
        statuses = [(frame.get("status"), frame.get("compact_result")) for frame in output
                    if frame.get("subtype") == "status"]
        self.assertEqual(statuses, [("compacting", None), (None, "success")])
        boundary = next(index for index, frame in enumerate(output)
                        if frame.get("subtype") == "compact_boundary")
        self.assertEqual(output[boundary]["compact_metadata"]["trigger"], "auto")
        answered = next(index for index, frame in enumerate(output)
                        if frame.get("response", {}).get("request_id") == "now-2")
        started = [index for index, frame in enumerate(output)
                   if frame.get("type") == "command_lifecycle" and frame["state"] == "started"
                   and frame["command_uuid"] in ("queued-a", "queued-b")]
        # Both wait for the compaction, then start together.
        self.assertTrue(answered < boundary < min(started), output)
        self.assertEqual([output[index]["command_uuid"] for index in started],
                         ["queued-a", "queued-b"])
        self.assertEqual(output[-1]["terminal_reason"], "completed")

    def test_a_failed_compaction_says_so_and_the_queue_still_starts(self):
        output = self.compacting_after_send_now("failed")
        self.assertEqual([frame.get("compact_result") for frame in output
                          if frame.get("subtype") == "status"], [None, "failed"])
        self.assertFalse(any(frame.get("subtype") == "compact_boundary" for frame in output))
        self.assertEqual(output[-1]["terminal_reason"], "completed")

    def test_a_stop_ends_a_compaction_and_the_queue_with_it(self):
        output = self.compacting_after_send_now(stop=True)
        self.assertEqual([frame.get("status") for frame in output
                          if frame.get("subtype") == "status"], ["compacting"])
        self.assertFalse(any(frame.get("isReplay") for frame in output))
        results = [frame for frame in output if frame.get("type") == "result"]
        self.assertEqual(results[-2]["subtype"], "error_during_execution")
        self.assertFalse(results[-1]["is_error"])

    def test_send_now_with_nothing_waiting_leaves_the_turn_running(self):
        _, answer, after = self.send_now("nothing_waiting")
        self.assertEqual(answer["send_now"], "nothing_waiting")
        self.assertFalse(any(frame.get("type") == "result" for frame in after), after)

    def test_a_lost_send_now_goes_idle_without_the_queue_and_refuses_to_give_it_back(self):
        (self.config / "fixture-send-now").write_text("lost\n0\n")
        peer = self.start_peer()
        peer.send(prompt(1), dict(prompt(2), uuid="queued-a"),
                  control("interrupt", "now-1", send_now=True, message_uuid="queued-a"))
        self.assertEqual(peer.response("now-1")["response"]["response"],
                         {"still_queued": ["queued-a"], "send_now": "delivering"})
        self.assertEqual(peer.result()["terminal_reason"], "aborted_streaming")
        peer.until(lambda frame: frame.get("subtype") == "session_state_changed")
        peer.send(control("cancel_async_message", "back-1", message_uuid="queued-a"))
        self.assertEqual(peer.response("back-1")["response"]["error"], "Message not found in queue")
        self.assertFalse(any(frame.get("isReplay") for frame in peer.frames), peer.frames)
        # One queued since is still there, so it comes back; the lost one never does.
        peer.send(prompt(3), dict(prompt(4), uuid="queued-b"),
                  control("cancel_async_message", "back-2", message_uuid="queued-b"),
                  control("cancel_async_message", "back-3", message_uuid="queued-a"))
        self.assertEqual(peer.response("back-2")["response"]["subtype"], "success")
        self.assertEqual(peer.response("back-3")["response"]["error"], "Message not found in queue")
        peer.finish()

    def test_a_send_now_answer_that_is_not_one_is_refused(self):
        (self.config / "fixture-send-now").write_text("soon\n")
        result, _, _ = self.run_provider()
        self.assertEqual(result.returncode, 2)
        self.assertIn("fixture-send-now", result.stderr)

    def test_a_status_that_is_not_one_is_refused_with_its_line(self):
        for status in ("x", 256, -1, 1.5):
            with self.subTest(status=status):
                self.frames({"type": "assistant", "uuid": "u", "message": {
                    "id": "u", "role": "assistant", "content": []}}, {"_exit": status})
                result, _, _ = self.run_provider()
                self.assertEqual(result.returncode, 2)
                self.assertIn("line 2 of", result.stderr)
                self.assertIn("_exit must be a status from 0 to 255", result.stderr)

    def test_a_slow_start_that_is_not_seconds_is_refused(self):
        (self.config / "fixture-slow-start").write_text("soon\n")
        result, _, _ = self.run_provider()
        self.assertEqual(result.returncode, 2)
        self.assertIn("fixture-slow-start must hold seconds", result.stderr)

    def test_a_slow_start_holds_a_conversation_but_not_the_account_check(self):
        (self.config / "fixture-slow-start").write_text("1.5\n")
        result, output, elapsed = self.run_provider()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertGreaterEqual(elapsed, 1.5)
        # Then it takes the prompt as usual.
        self.assertTrue(any(frame.get("subtype") == "init" for frame in output), output)
        # A start held this long would outlast the hang guard, so the probe
        # returning at all shows it was not held.
        (self.config / "fixture-slow-start").write_text(f"{2 * HANG_GUARD}\n")
        probe, _, _ = self.run_provider("--no-session-persistence")
        self.assertEqual(probe.returncode, 0, probe.stderr)

    def test_long_history_replays_once_as_one_chain_and_finishes_the_first_turn(self):
        session = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
        (self.config / "fixture-long-history").write_text("6 300\n")
        (self.config / "fixture-first-turn-seconds").write_text("0\n")
        result, output, _ = self.run_provider("--session-id", session, frames=(prompt(1), prompt(2)))
        self.assertEqual(result.returncode, 0, result.stderr)
        replayed = [frame for frame in output if frame.get("uuid", "").startswith("fixture-history-")]
        self.assertEqual([frame["type"] for frame in replayed], ["user", "assistant"] * 3)
        for frame in replayed:
            content = frame["message"]["content"]
            text = content if isinstance(content, str) else content[0]["text"]
            self.assertEqual(len(text), len(f"Step {frame['uuid'][-1]}: ") + 300)
        self.assertEqual(sum(frame.get("type") == "result" for frame in output), 2)
        history = [json.loads(line) for line in
                   next((self.config / "projects").glob(f"*/{session}.jsonl")).read_text().splitlines()]
        chain = [record["uuid"] for record in history]
        self.assertEqual([record["parentUuid"] for record in history], [None, *chain[:-1]])
        self.assertEqual({record["cwd"] for record in history}, {str(self.project.resolve())})
        self.assertEqual(sum(uuid.startswith("fixture-history-") for uuid in chain), 6)

    def test_long_history_that_is_not_a_count_and_size_is_refused(self):
        (self.config / "fixture-long-history").write_text("many\n")
        result, _, _ = self.run_provider("--session-id", "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa")
        self.assertEqual(result.returncode, 2)
        self.assertIn("fixture-long-history must hold a count and a size", result.stderr)


if __name__ == "__main__":
    unittest.main()
