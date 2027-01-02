#!/usr/bin/python3
"""Contract tests for scripts/prove_update_providers.py.

Each stand-in is installed into a private root, started through its launcher
and driven over the transport cagents uses: lines on stdio for Antigravity,
Muse and Oh My Pi, a WebSocket on a Unix socket for Codex. No cagents runs.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid

sys.dont_write_bytecode = True

ROOT = Path(__file__).resolve().parents[1]
SCRIPTS = ROOT / "scripts"
if str(SCRIPTS) not in sys.path:
    sys.path.insert(0, str(SCRIPTS))

import fixture_home
import prove_update_providers as providers
import script_loader

torture = script_loader.load_script("_cagents_test_torture_restart", SCRIPTS / "torture-restart")

WAIT = 15
CUT_OFF = ("You were cut off while working on this. Check what you had already done, then "
           "carry on with the task from where you left off.")


def chat_constants():
    """The messages src/chat.rs sends to have a turn go on, by name."""
    source = (ROOT / "src/chat.rs").read_text()
    found = re.findall(r'const (\w*CONTINUE\w*): &str\s*=\s*"((?:[^"\\]|\\.)*)";', source)
    return {name: text for name, text in found if "carry on" in text}


class PrivateRoot(unittest.TestCase):
    """A root laid out as torture-restart's setup() leaves it."""

    providers = ()

    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="pup", dir="/var/tmp")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        (self.root / fixture_home.FIXTURE_ROOT_MARKER).touch()
        for relative in ("rt", "data", "config", "cache", "state", "work", "bin/lib", "home/.claude",
                         "home/.codex", "home/.config", "home/proj"):
            (self.root / relative).mkdir(parents=True)
        for private in (self.root, self.root / "rt", self.root / "home/.codex"):
            private.chmod(0o700)
        self.running = []
        self.addCleanup(self.stop_all)
        providers.install(self.root, ROOT / "tests", SCRIPTS, list(self.providers))

    def stop_all(self):
        for process in self.running:
            process.kill()
            process.wait()
            for stream in (process.stdin, process.stdout):
                if stream is not None:
                    try:
                        stream.close()
                    except BrokenPipeError:
                        pass

    def env(self):
        home = self.root / "home"
        return {"HOME": str(home), "XDG_RUNTIME_DIR": str(self.root / "rt"),
                "XDG_DATA_HOME": str(self.root / "data"), "XDG_CONFIG_HOME": str(self.root / "config"),
                "CLAUDE_CONFIG_DIR": str(home / ".claude"), "CODEX_HOME": str(home / ".codex"),
                "LANG": "C.UTF-8", "PATH": f"{self.root}/bin:/usr/local/bin:/usr/bin:/bin"}

    def start(self, program, *arguments, **options):
        process = subprocess.Popen([str(self.root / "bin" / program), *arguments], env=self.env(),
                                   cwd=self.root / "home/proj", **options)
        self.running.append(process)
        return process

    def ledger(self):
        path = self.root / "ledger.jsonl"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def events(self, token=None):
        return [row["event"] for row in self.ledger() if token is None or row["token"] == token]

    def await_event(self, event, token, count=1):
        self.until(lambda: self.events(token).count(event) >= count,
                   lambda: f"no {event} of {token} in {self.ledger()}")

    def until(self, condition, explain=lambda: "timed out"):
        deadline = time.monotonic() + WAIT
        while not condition():
            if time.monotonic() >= deadline:
                self.fail(explain())
            time.sleep(0.01)


class Lines:
    """A client of a provider that talks in lines of JSON."""

    def __init__(self, test, process, answer):
        self.test, self.process, self.answer = test, process, answer
        self.frames = []
        self.changed = threading.Condition()
        self.ended = False
        self.number = 0
        threading.Thread(target=self.read, daemon=True).start()

    def read(self):
        for line in self.process.stdout:
            with self.changed:
                self.frames.append(json.loads(line))
                self.changed.notify_all()
        with self.changed:
            self.ended = True
            self.changed.notify_all()

    def send(self, frame):
        self.process.stdin.write(json.dumps(frame) + "\n")
        self.process.stdin.flush()

    def wait(self, matches, since=0):
        found = []

        def look():
            found[:] = [frame for frame in self.frames[since:] if matches(frame)]
            return found or self.ended
        with self.changed:
            self.changed.wait_for(look, WAIT)
        if not found:
            self.test.fail(f"no such frame among {self.frames[since:]}")
        return found[0]

    def request(self, frame, wait=True):
        self.number += 1
        identifier = f"client-{self.number}"
        self.send({"id": identifier, **frame})
        return self.wait(lambda reply: self.answer(reply, identifier)) if wait else identifier


def steps(token, count):
    return [f"step-{number}-{token}" for number in range(1, count + 1)]


class TheCounts(unittest.TestCase):
    def test_a_row_is_written_as_torture_restart_writes_its_own(self):
        with tempfile.TemporaryDirectory(prefix="pup", dir="/var/tmp") as temporary:
            root = Path(temporary)
            (root / fixture_home.FIXTURE_ROOT_MARKER).touch()
            for writer in (torture, providers):
                writer.append_ledger(root, event="prompt_start", token="T1", turn=None)
            ours, theirs = [json.loads(line) for line in (root / "ledger.jsonl").read_text().splitlines()]
            self.assertEqual(list(ours), list(theirs))
            self.assertEqual({**ours, "at": 0}, {**theirs, "at": 0})
            self.assertEqual((root / "ledger.jsonl").stat().st_mode & 0o777, 0o600)

    def test_a_prompt_asks_for_each_of_its_tokens_in_order(self):
        work = providers.asked_work(
            "Hold [torture-prompt: T-1 steps=6 sleep=1.5 approve=bash]\n\nFrom work-a: hi "
            "[torture-mail: M.1]\n[torture-prompt: T_2]")
        self.assertEqual([(w.kind, w.token, w.steps, w.sleep, w.approve) for w in work],
                         [("prompt", "T-1", 6, 1.5, "bash"), ("mail", "M.1", 2, 0.35, None),
                          ("prompt", "T_2", 2, 0.35, None)])
        self.assertEqual(work[0].reply, "Completed prompt T-1 in 6 steps.")
        self.assertEqual(providers.asked_work("Nothing to count"), [])

    def test_asked_work_parses_mail_send_and_reply_frames(self):
        relay = providers.asked_work(
            "Relay mail to agy-1 [torture-prompt: P-1 steps=2 sleep=0.4 "
            "send-mail-to=agy-1 mail-token=SM-1]"
        )
        self.assertEqual(len(relay), 1)
        self.assertEqual((relay[0].kind, relay[0].token, relay[0].send_mail_to,
                          relay[0].mail_token, relay[0].side_effect_done),
                         ("prompt", "P-1", "agy-1", "SM-1", False))
        self.assertEqual(
            relay[0].side_effect_command("12345678-aaaa-bbbb"),
            ("session_mail_sent", ["send", "agy-1", "Relay from 12345678 [torture-mail: SM-1]"],
             "cagents send agy-1 ..."),
        )
        relay[0].side_effect_done = True
        self.assertIsNone(relay[0].side_effect_command("12345678-aaaa-bbbb"))

        batched = (
            "[cagents message from the user]\n"
            "First [torture-mail: M-1] reply-back=R-1\n"
            '[Reply in a shell: cagents reply 11111111-1111-1111-1111-111111111111 "…"]\n\n'
            "[cagents message from the user]\n"
            "Second [torture-mail: M-2]\n"
            '[Reply in a shell: cagents reply 22222222-2222-2222-2222-222222222222 "…"]\n\n'
            "From user (run `cagents reply 33333333-3333-3333-3333-333333333333`):\n"
            "Third [torture-mail: M-3] reply-back=R-3\n"
        )
        mail_work = providers.asked_work(batched)
        self.assertEqual(
            [(w.kind, w.token, w.reply_msg_id, w.reply_token, w.side_effect_done) for w in mail_work],
            [
                ("mail", "M-1", "11111111-1111-1111-1111-111111111111", "R-1", False),
                ("mail", "M-2", "22222222-2222-2222-2222-222222222222", None, False),
                ("mail", "M-3", "33333333-3333-3333-3333-333333333333", "R-3", False),
            ],
        )
        self.assertEqual(
            mail_work[0].side_effect_command("abcdef12-0000"),
            ("mail_reply_sent",
             ["reply", "11111111-1111-1111-1111-111111111111", "Reply from abcdef12 [torture-reply: R-1]"],
             "cagents reply 11111111-1111-1111-1111-111111111111 ..."),
        )
        self.assertIsNone(mail_work[1].side_effect_command("abcdef12-0000"))

    def test_every_message_that_asks_to_go_on_is_recognised(self):
        constants = chat_constants()
        self.assertIn("CONTINUE_AFTER_CUT", constants)
        self.assertIn("CHECK_AND_CONTINUE", constants)
        for name, text in constants.items():
            with self.subTest(name):
                self.assertRegex(text, providers.CARRY_ON)


class Installing(PrivateRoot):
    def names(self):
        return {path.name for path in (self.root / "bin").iterdir()}

    def test_installs_only_the_named_providers(self):
        self.assertEqual(self.names(), {"lib"})
        providers.install(self.root, ROOT / "tests", SCRIPTS, ["muse"])
        self.assertEqual(self.names(), {"lib", "muse", "muse-upstream"})
        self.assertFalse((self.root / "libexec/codex").exists())
        providers.install(self.root, ROOT / "tests", SCRIPTS, list(providers.PROVIDERS))
        self.assertEqual(self.names(), {"lib", "codex", "agy", "muse", "muse-upstream", "omp"})
        for program in self.names() - {"lib"}:
            self.assertTrue(os.access(self.root / "bin" / program, os.X_OK), program)

    def test_codex_keeps_its_turn_when_the_service_disconnects(self):
        providers.install(self.root, ROOT / "tests", SCRIPTS, ["codex"])
        self.assertIs(json.loads((self.root / "codex-fixture.json").read_text())["retained"], True)

    def test_refuses_a_root_that_is_not_marked_itself(self):
        inside = self.root / "work"
        with self.assertRaisesRegex(ValueError, "not a marked fixture root"):
            providers.install(inside, ROOT / "tests", SCRIPTS, ["omp"])
        self.assertEqual(list(inside.iterdir()), [])

    def test_refuses_a_provider_it_does_not_know(self):
        with self.assertRaisesRegex(ValueError, "claude"):
            providers.install(self.root, ROOT / "tests", SCRIPTS, ["claude", "omp"])
        self.assertEqual(self.names(), {"lib"})

    def test_never_writes_through_a_link_out_of_the_root(self):
        with tempfile.TemporaryDirectory(prefix="pup", dir="/var/tmp") as outside:
            (self.root / "scripts").symlink_to(outside)
            with self.assertRaises(SystemExit):
                providers.install(self.root, ROOT / "tests", SCRIPTS, ["omp"])
            self.assertEqual(os.listdir(outside), [])


class Conversations:
    """What holds for every provider. Each class below says how its provider
    is opened, prompted, stopped and cut."""

    def outputs(self):
        """The commands' outputs this connection was sent, in order."""
        raise NotImplementedError

    def prompt(self, text):
        """Sends a prompt; returns a wait for the end of its turn."""
        raise NotImplementedError

    def test_counts_each_prompt_once_and_shows_every_step(self):
        self.open()
        self.assertEqual(self.prompt("Hold [torture-prompt: A steps=3 sleep=0.05]")(), "completed")
        self.assertEqual(self.prompt("Again [torture-prompt: B steps=2 sleep=0.05]")(), "completed")
        self.assertEqual(self.outputs(), steps("A", 3) + steps("B", 2))
        self.assertIn("Completed prompt A in 3 steps.", self.said())
        self.assertIn("Completed prompt B in 2 steps.", self.said())
        self.assertEqual([(row["event"], row["token"]) for row in self.ledger()],
                         [("prompt_start", "A"), ("prompt_done", "A"),
                          ("prompt_start", "B"), ("prompt_done", "B")])
        rows = self.ledger()
        self.assertEqual({row["provider"] for row in rows}, {self.provider})
        self.assertEqual({row["session"] for row in rows}, {self.session})
        self.assertEqual([row["turn"] for row in rows[:2]], [rows[0]["turn"]] * 2)
        self.assertNotEqual(rows[0]["turn"], rows[2]["turn"])
        self.assertTrue(all(isinstance(row["pid"], int) for row in rows))
        self.assertEqual(list((self.root / "provider-work").iterdir()), [])

    def test_counts_mail_beside_the_prompt_it_came_with(self):
        self.open()
        self.prompt("Hold [torture-prompt: A steps=1 sleep=0.05]\n\nMail: [torture-mail: M]")()
        self.assertEqual(self.events("A"), ["prompt_start", "prompt_done"])
        self.assertEqual(self.events("M"), ["mail_received", "mail_done"])

    def test_a_prompt_without_a_token_still_finishes(self):
        self.open()
        self.assertEqual(self.prompt("Hold the tools; work on the edits")(), "completed")
        self.assertEqual(self.events(), ["other_start", "other_done"])

    def test_a_stop_ends_the_turn_and_its_work(self):
        self.open()
        ended = self.prompt("Hold [torture-prompt: A steps=9 sleep=0.5]")
        self.await_event("prompt_start", "A")
        began = time.monotonic()
        self.stop()
        self.assertEqual(ended(), "stopped")
        self.assertLess(time.monotonic() - began, 3)
        self.assertEqual(self.events("A"), ["prompt_start", "prompt_stopped"])
        # Nothing of it is left to take up, and the conversation goes on.
        self.assertEqual(self.prompt(CUT_OFF)(), "completed")
        self.assertEqual(self.events(), ["prompt_start", "prompt_stopped", "other_start", "other_done"])

    def test_a_cut_turn_goes_on_only_when_asked(self):
        self.open()
        self.prompt("Hold [torture-prompt: A steps=4 sleep=0.3]")
        self.until(lambda: "step-2-A" in self.outputs(), lambda: f"no second step: {self.outputs()}")
        self.cut()
        self.assertNotIn("prompt_done", self.events("A"))
        shown = self.outputs()
        self.reopen()
        time.sleep(0.4)
        self.assertNotIn("prompt_done", self.events("A"))
        self.assertEqual(self.prompt(CUT_OFF)(), "completed")
        # What was finished isn't done again, and nothing is left out.
        self.assertEqual(shown + [step for step in self.outputs() if step not in shown], steps("A", 4))
        self.assertEqual(self.events("A").count("prompt_start"), 1)
        self.assertEqual(self.events("A").count("prompt_resumed"), 1)
        self.assertEqual(self.events("A")[-1], "prompt_done")


class Approvals:
    """For the providers whose peer shows how they ask."""

    def test_an_allowed_command_runs(self):
        self.open()
        ended = self.prompt("Hold [torture-prompt: A steps=1 sleep=0.05 approve=bash]")
        self.answer(self.asked(), True)
        self.assertEqual(ended(), "completed")
        self.assertEqual(self.outputs(), ["step-1-A", "approved-A"])
        self.assertIn("Completed prompt A in 1 steps.", self.said())
        self.check_approval("allow", ["prompt_done"])

    def test_a_denied_command_does_not(self):
        self.open()
        ended = self.prompt("Hold [torture-prompt: A steps=1 sleep=0.05 approve=bash]")
        self.answer(self.asked(), False)
        self.assertEqual(ended(), "completed")
        self.assertEqual(self.outputs(), ["step-1-A"])
        self.check_approval("deny", ["prompt_done"])

    def check_approval(self, behavior, after):
        rows = [row for row in self.ledger() if row["token"] == "A"]
        self.assertEqual([row["event"] for row in rows],
                         ["prompt_start", "approval_asked", "approval_answered", *after])
        _, asked, answered, *_ = rows
        self.assertEqual((asked["approval_kind"], answered["approval_kind"]), ("bash", "bash"))
        self.assertEqual(asked["request_id"], answered["request_id"])
        self.assertEqual(answered["behavior"], behavior)


class MailSideEffects:
    """Mail send and reply-back side effects retry across transient failures and run once across cut/resume."""

    def install_fake_cagents(self, *, sleep_sec=0.0):
        calls_log = self.root / "work/cagents-calls.jsonl"
        fail_once = self.root / "work/fail-once"
        script = self.root / "bin/cagents"
        script.write_text(
            "#!/usr/bin/python3\n"
            "import json, os, sys, time\n"
            f"sleep_sec = {sleep_sec!r}\n"
            "if sleep_sec > 0:\n"
            "    time.sleep(sleep_sec)\n"
            f"fail_once = {str(fail_once)!r}\n"
            "if os.path.exists(fail_once):\n"
            "    os.unlink(fail_once)\n"
            '    print("daemon is not running", file=sys.stderr)\n'
            "    sys.exit(1)\n"
            f"with open({str(calls_log)!r}, 'a', encoding='utf-8') as out:\n"
            "    out.write(json.dumps(sys.argv[1:]) + '\\n')\n"
            'print(json.dumps({"ok": True}))\n',
            encoding="utf-8",
        )
        script.chmod(0o755)
        return calls_log, fail_once

    def read_cagents_calls(self, calls_log):
        if not calls_log.exists():
            return []
        return [json.loads(line) for line in calls_log.read_text(encoding="utf-8").splitlines() if line.strip()]

    def test_session_mail_retries_and_stays_idempotent_across_cut(self):
        calls_log, fail_once = self.install_fake_cagents()
        self.open()

        fail_once.touch()
        self.prompt("Relay [torture-prompt: A steps=3 sleep=0.25 send-mail-to=peer-2 mail-token=SM-1]")
        self.await_event("session_mail_sent", "SM-1")
        self.until(lambda: "step-1-A" in self.outputs(), lambda: f"no step 1: {self.outputs()}")
        self.cut()
        self.reopen()
        self.assertEqual(self.prompt(CUT_OFF)(), "completed")

        sent_rows = [row for row in self.ledger() if row.get("event") == "session_mail_sent"]
        self.assertEqual(len(sent_rows), 1)
        self.assertEqual(sent_rows[0]["token"], "SM-1")
        self.assertEqual(sent_rows[0]["source_token"], "A")
        self.assertEqual(sent_rows[0]["target"], "peer-2")
        self.assertEqual(sent_rows[0]["provider"], self.provider)
        self.assertEqual(sent_rows[0]["returncode"], 0)
        self.assertEqual(self.events("A").count("prompt_done"), 1)

        calls = self.read_cagents_calls(calls_log)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][:4], ["--json", "--no-start", "send", "peer-2"])
        self.assertIn("[torture-mail: SM-1]", calls[0][4])

    def test_mail_reply_retries_and_stays_idempotent_across_cut(self):
        calls_log, fail_once = self.install_fake_cagents()
        self.open()

        fail_once.touch()
        msg_id = "11111111-1111-1111-1111-111111111111"
        mail_frame = (
            "[cagents message from the user]\n"
            "Need reply [torture-mail: UM-1] reply-back=REP-1\n"
            f'[Reply in a shell: cagents reply {msg_id} "…"]'
        )
        self.prompt(mail_frame)
        self.await_event("mail_reply_sent", "REP-1")
        self.until(lambda: "step-1-UM-1" in self.outputs(), lambda: f"no mail step 1: {self.outputs()}")
        self.cut("UM-1", "mail_cut")
        self.reopen()
        self.assertEqual(self.prompt(CUT_OFF)(), "completed")

        reply_rows = [row for row in self.ledger() if row.get("event") == "mail_reply_sent"]
        self.assertEqual(len(reply_rows), 1)
        self.assertEqual(reply_rows[0]["token"], "REP-1")
        self.assertEqual(reply_rows[0]["source_token"], "UM-1")
        self.assertEqual(reply_rows[0]["reply_to"], msg_id)
        self.assertEqual(reply_rows[0]["provider"], self.provider)
        self.assertEqual(reply_rows[0]["returncode"], 0)
        self.assertEqual(self.events("UM-1").count("mail_done"), 1)

        calls = self.read_cagents_calls(calls_log)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][:4], ["--json", "--no-start", "reply", msg_id])
        self.assertIn("[torture-reply: REP-1]", calls[0][4])


class LinesConversation(Conversations):
    """A provider that lives as long as its pipe."""

    def cut(self, token="A", expected="prompt_cut"):
        self.client.process.stdin.close()
        self.assertEqual(self.client.process.wait(WAIT), 0)
        self.assertEqual(self.events(token)[-1], expected)

    def launch(self, *arguments):
        process = self.start(self.program, *arguments, stdin=subprocess.PIPE,
                             stdout=subprocess.PIPE, text=True)
        self.client = Lines(self, process, self.answers)

    def test_a_pipe_whose_reader_went_away_leaves_a_start_without_a_done(self):
        self.open()
        self.prompt("Hold [torture-prompt: A steps=9 sleep=0.2]")
        self.await_event("prompt_start", "A")
        self.client.process.send_signal(9)
        self.client.process.wait(WAIT)
        self.assertEqual(self.events("A"), ["prompt_start"])


class AcpConversation(LinesConversation, Approvals, MailSideEffects):
    @staticmethod
    def answers(frame, identifier):
        return frame.get("id") == identifier and "method" not in frame

    def launch_acp(self):
        self.launch("acp")
        self.client.request({"jsonrpc": "2.0", "method": "initialize",
                             "params": {"protocolVersion": 1, "clientCapabilities": {}}})

    def open(self):
        self.launch_acp()
        opened = self.client.request({"jsonrpc": "2.0", "method": "session/new",
                                      "params": {"cwd": str(self.root / "home/proj"), "mcpServers": []}})
        self.session = opened["result"]["sessionId"]

    def reopen(self):
        self.launch_acp()
        self.client.request({"jsonrpc": "2.0", "method": "session/load", "params": {
            "sessionId": self.session, "cwd": str(self.root / "home/proj"), "mcpServers": []}})
        self.client.frames.clear()

    def prompt(self, text):
        identifier = self.client.request({"jsonrpc": "2.0", "method": "session/prompt", "params": {
            "sessionId": self.session, "prompt": [{"type": "text", "text": text}]}}, wait=False)

        def ended():
            reply = self.client.wait(lambda frame: self.answers(frame, identifier))
            return {"end_turn": "completed", "cancelled": "stopped"}[reply["result"]["stopReason"]]
        return ended

    def stop(self):
        self.client.send({"jsonrpc": "2.0", "method": "session/cancel",
                          "params": {"sessionId": self.session}})

    def updates(self, *kinds):
        return [frame["params"]["update"] for frame in list(self.client.frames)
                if frame.get("method") == "session/update"
                and frame["params"]["update"]["sessionUpdate"] in kinds]

    def outputs(self):
        return [self.output(update).strip() for update in self.updates("tool_call_update")
                if update.get("status") == "completed"]

    def said(self):
        return "".join(update["content"]["text"] for update in self.updates("agent_message_chunk"))

    def asked(self):
        return self.client.wait(lambda frame: frame.get("method") == "session/request_permission")

    def answer(self, request, allow):
        kind = "allow_once" if allow else "reject_once"
        option = next(option for option in request["params"]["options"] if option["kind"] == kind)
        self.client.send({"jsonrpc": "2.0", "id": request["id"], "result": {
            "outcome": {"outcome": "selected", "optionId": option["optionId"]}}})

    def test_a_stop_while_it_asks_ends_the_question(self):
        self.open()
        ended = self.prompt("Hold [torture-prompt: A steps=1 sleep=0.05 approve=bash]")
        request = self.asked()
        self.stop()
        self.client.send({"jsonrpc": "2.0", "id": request["id"],
                          "result": {"outcome": {"outcome": "cancelled"}}})
        self.assertEqual(ended(), "stopped")
        self.check_approval("cancelled", ["prompt_stopped"])

    def test_its_own_log_has_each_finished_step_once_across_a_cut(self):
        self.open()
        self.prompt("Hold [torture-prompt: A steps=3 sleep=0.3 approve=bash]")
        self.await_step(1)
        self.cut()
        self.reopen()
        ended = self.prompt(CUT_OFF)
        self.answer(self.asked(), True)
        self.assertEqual(ended(), "completed")
        asked, *work, said = self.logged()
        self.assertIn("[torture-prompt: A steps=3", asked)
        self.assertEqual(work, [*steps("A", 1), CUT_OFF, *steps("A", 3)[1:], "approved-A"])
        self.assertEqual(said, "Completed prompt A in 3 steps.")

    def await_step(self, number):
        self.until(lambda: len(self.outputs()) >= number, lambda: f"too few steps: {self.outputs()}")

    def test_stop_cancels_in_flight_cagents_side_effect(self):
        self.install_fake_cagents(sleep_sec=10.0)
        self.open()
        ended = self.prompt(
            "Relay [torture-prompt: P-C steps=1 sleep=0.05 send-mail-to=peer-2 mail-token=SM-C]"
        )
        self.await_event("prompt_start", "P-C")
        time.sleep(0.15)
        began = time.monotonic()
        self.stop()
        self.assertEqual(ended(), "stopped")
        self.assertLess(time.monotonic() - began, 3.0)
        self.assertEqual([row for row in self.ledger() if row.get("event") == "session_mail_sent"], [])


class AntigravityTests(AcpConversation, PrivateRoot):
    providers, provider, program = ("agy",), "agy", "agy"

    @staticmethod
    def output(update):
        return update["rawOutput"]["output"]

    def logged(self):
        """The prompts, commands and messages in Antigravity's own log."""
        log = (self.root / "home/.gemini/antigravity-cli/brain" / self.session
               / ".system_generated/logs/transcript_full.jsonl")
        rows = [json.loads(line) for line in log.read_text().splitlines()]
        self.assertEqual([row["step_index"] for row in rows], list(range(len(rows))))
        self.assertEqual({row["status"] for row in rows}, {"DONE"})
        return [row["tool_calls"][0]["args"]["CommandLine"].removeprefix("echo ") if "tool_calls" in row
                else row["content"].removeprefix("<USER_REQUEST>\n").removesuffix("\n</USER_REQUEST>")
                for row in rows]

    def test_mail_sent_into_a_turn_is_read_by_that_turn(self):
        self.open()
        first = self.prompt("Hold [torture-prompt: A steps=3 sleep=0.2]")
        self.await_event("prompt_start", "A")
        second = self.prompt("Mail [torture-mail: M]")
        # Antigravity answers the running prompt and goes on under the new one.
        self.assertEqual(first(), "completed")
        self.assertNotIn("prompt_done", self.events("A"))
        self.assertEqual(second(), "completed")
        self.assertEqual(self.outputs(), steps("A", 3) + steps("M", 2))
        self.assertEqual(self.events("A"), ["prompt_start", "prompt_done"])
        self.assertEqual(self.events("M"), ["mail_received", "mail_done"])

    def test_mail_with_reply_back_sent_into_a_turn_replies_back(self):
        calls_log, fail_once = self.install_fake_cagents()
        self.open()
        fail_once.touch()
        msg_id = "22222222-2222-4222-8222-222222222222"
        first = self.prompt("Hold [torture-prompt: A steps=3 sleep=0.2]")
        self.await_event("prompt_start", "A")
        second = self.prompt(
            "[cagents message from the user]\n"
            "Steered [torture-mail: M] reply-back=R-AGY\n"
            f'[Reply in a shell: cagents reply {msg_id} "…"]'
        )
        # Antigravity answers the running prompt and goes on under the new one.
        self.assertEqual(first(), "completed")
        self.assertNotIn("prompt_done", self.events("A"))
        self.assertEqual(second(), "completed")
        self.assertEqual(self.events("A"), ["prompt_start", "prompt_done"])
        self.assertEqual(self.events("M"), ["mail_received", "mail_done"])
        reply_rows = [row for row in self.ledger() if row.get("event") == "mail_reply_sent"]
        self.assertEqual(len(reply_rows), 1)
        self.assertEqual(reply_rows[0]["token"], "R-AGY")
        self.assertEqual(reply_rows[0]["source_token"], "M")
        self.assertEqual(reply_rows[0]["reply_to"], msg_id)
        self.assertEqual(reply_rows[0]["provider"], "agy")
        self.assertEqual(reply_rows[0]["returncode"], 0)
        calls = self.read_cagents_calls(calls_log)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][:4], ["--json", "--no-start", "reply", msg_id])
        self.assertIn("[torture-reply: R-AGY]", calls[0][4])


class MuseTests(AcpConversation, PrivateRoot):
    providers, provider, program = ("muse",), "muse", "muse-upstream"

    @staticmethod
    def output(update):
        return update["content"][0]["content"]["text"]

    def logged(self):
        """The prompts, commands' outputs and messages in Muse's own log."""
        log, = (self.root / "data/muse/sessions").glob(f"*/*/*/{self.session}/session.jsonl")
        shown, calls = [], []
        for line in log.read_text().splitlines():
            event = json.loads(line)["payload"].get("event", {})
            calls += [call["call_id"] for call in event.get("tool_calls", ())]
            for result in event.get("results", ()):
                self.assertEqual(result["tool_call_id"], calls[-1])
                shown.append(json.loads(result["text"])["output"].strip())
            shown += [event[key] for key in ("prompt", "text") if key in event]
        return shown


class OhMyPiTests(LinesConversation, PrivateRoot):
    providers, provider, program = ("omp",), "omp", "omp"

    @staticmethod
    def answers(frame, identifier):
        return frame.get("type") == "response" and frame.get("id") == identifier

    def open(self):
        self.launch("--mode", "rpc-ui")
        self.client.wait(lambda frame: frame["type"] == "ready")
        state = self.client.request({"type": "get_state"})["data"]
        self.assertNotIn("sessionFile", state)
        self.session = state["sessionId"]

    def reopen(self):
        self.launch("--mode", "rpc-ui", "--resume", self.session)
        state = self.client.request({"type": "get_state"})["data"]
        self.assertEqual(state["sessionId"], self.session)
        self.assertTrue(Path(state["sessionFile"]).is_file())
        history = self.client.request({"type": "get_messages_page"})["data"]["messages"]
        self.assertEqual(history[0]["role"], "user")
        self.client.frames.clear()

    def prompt(self, text):
        since = len(self.client.frames)
        identifier = self.client.request({"type": "prompt", "message": text}, wait=False)

        def ended():
            result = self.client.wait(lambda frame: frame.get("type") == "prompt_result"
                                      and frame["id"] == identifier)
            self.client.wait(lambda frame: frame.get("type") == "agent_end", since)
            return {"completed": "completed", "aborted": "stopped"}[result["status"]]
        return ended

    def hold(self, text):
        """Returns once the prompt's first command runs. Before that, the turn
        may still read a steering message at once and hold nothing back."""
        since = len(self.client.frames)
        ended = self.prompt(text)
        self.client.wait(lambda frame: frame["type"] == "tool_execution_start", since)
        return ended

    def stop(self):
        self.client.request({"type": "abort"})

    def outputs(self):
        return [frame["result"]["content"][0]["text"].strip() for frame in list(self.client.frames)
                if frame["type"] == "tool_execution_end" and not frame["isError"]]

    def said(self):
        return "".join(block["text"] for frame in list(self.client.frames)
                       if frame["type"] == "message_end" and frame["message"]["role"] == "assistant"
                       for block in frame["message"]["content"] if block["type"] == "text")

    def test_messages_sent_into_a_turn_are_read_in_their_turn(self):
        self.open()
        ended = self.hold("Hold [torture-prompt: A steps=2 sleep=0.3]")
        self.client.request({"type": "follow_up", "message": "Later [torture-prompt: F steps=1 sleep=0.05]"})
        self.client.request({"type": "steer", "message": "Mail [torture-mail: M]"})
        self.assertEqual(self.client.request({"type": "get_state"})["data"]["queuedMessageCount"], 2)
        self.assertEqual(ended(), "completed")
        self.assertEqual(self.outputs(), steps("A", 2) + steps("M", 2) + steps("F", 1))
        for token in ("A", "F"):
            self.assertEqual(self.events(token), ["prompt_start", "prompt_done"])
        self.assertEqual(self.events("M"), ["mail_received", "mail_done"])

    def test_a_stop_hands_back_what_was_not_read(self):
        self.open()
        ended = self.hold("Hold [torture-prompt: A steps=2 sleep=2]")
        self.client.request({"type": "steer", "message": "Mail [torture-mail: M]"})
        reply = self.client.request({"type": "abort_and_restore_queue"})
        self.assertEqual(reply["data"], {"steering": [{"text": "Mail [torture-mail: M]"}], "followUp": []})
        self.assertEqual(ended(), "stopped")
        self.assertEqual(self.events("M"), [])

    def test_says_that_it_does_not_ask(self):
        self.open()
        self.assertEqual(self.prompt("Hold [torture-prompt: A steps=1 sleep=0.05 approve=bash]")(), "completed")
        self.assertEqual(self.events("A"), ["prompt_start", "approval_skipped", "prompt_done"])


class CodexClient(Lines):
    """A client of the app server's socket, one of several over its life."""

    transport = script_loader.load_script("_cagents_test_codex_transport",
                                          ROOT / "tests/fixtures/terminal-escape-codex.py")

    def __init__(self, test, path):
        self.socket = socket.socket(socket.AF_UNIX)
        self.socket.connect(str(path))
        self.socket.sendall(b"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n"
                            b"Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
                            b"Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n")
        header = b""
        while not header.endswith(b"\r\n\r\n"):
            header += self.transport.exact(self.socket, 1)
        test.assertIn(b"101", header.split(b"\r\n", 1)[0])
        super().__init__(test, None, lambda frame, identifier: frame.get("id") == identifier
                         and "method" not in frame)
        self.request({"method": "initialize", "params": {}})
        self.send({"method": "initialized"})

    def read(self):
        try:
            while True:
                frame = self.transport.receive(self.socket, lambda payload: None)
                with self.changed:
                    self.frames.append(frame)
                    self.changed.notify_all()
        except (EOFError, OSError):
            with self.changed:
                self.ended = True
                self.changed.notify_all()

    def send(self, frame):
        self.socket.sendall(self.transport.frame(frame))

    def close(self):
        """Goes away as a killed client does."""
        self.socket.shutdown(socket.SHUT_RDWR)
        self.socket.close()


class CodexTests(Conversations, Approvals, MailSideEffects, PrivateRoot):
    providers, provider = ("codex",), "codex"

    def serve(self):
        directory = self.root / "rt" / uuid.uuid4().hex[:8]
        directory.mkdir(mode=0o700)
        self.path = directory / "control.sock"
        self.server = self.start("codex", "app-server", "--listen", f"unix://{self.path}")
        # Bound before it listens, so its record says when it can be reached.
        self.until(lambda: any(row["event"] == "listening" and row["socket"] == str(self.path)
                               for row in self.log()), lambda: "the app server never listened")

    def log(self):
        path = self.root / "logs/codex-provider.jsonl"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def connect(self):
        self.client = CodexClient(self, self.path)
        self.addCleanup(self.client.socket.close)

    def open(self):
        self.serve()
        self.connect()
        reply = self.client.request({"method": "thread/start",
                                     "params": {"cwd": str(self.root / "home/proj")}})
        self.session = reply["result"]["thread"]["id"]

    def resume(self):
        return self.client.request({"method": "thread/resume", "params": {"threadId": self.session}})[
            "result"]

    def cut(self, *_args):
        """The app server outlives its clients, so only its own end cuts a turn."""
        self.server.kill()
        self.server.wait()
        self.client.close()

    def reopen(self):
        self.serve()
        self.connect()
        turns = self.resume()["initialTurnsPage"]["data"]
        self.assertEqual([turn["status"] for turn in turns], ["interrupted"])

    def prompt(self, text, client=None):
        reply = self.client.request({"method": "turn/start", "params": {
            "threadId": self.session, "input": [{"type": "text", "text": text}],
            **({"clientUserMessageId": client} if client else {})}})
        self.turn = turn = reply["result"]["turn"]["id"]

        def ended():
            frame = self.client.wait(lambda frame: frame.get("method") == "turn/completed"
                                     and frame["params"]["turn"]["id"] == turn)
            return {"completed": "completed", "interrupted": "stopped"}[frame["params"]["turn"]["status"]]
        return ended

    def stop(self):
        self.client.request({"method": "turn/interrupt",
                             "params": {"threadId": self.session, "turnId": self.turn}})

    def test_a_thread_keeps_the_permissions_it_was_started_with(self):
        self.serve()
        self.connect()
        started = self.client.request({"method": "thread/start", "params": {
            "cwd": str(self.root / "home/proj"), "approvalPolicy": "never", "sandbox": "danger-full-access"}})["result"]
        self.session = started["thread"]["id"]
        self.assertEqual(self.prompt("Work [torture-prompt: A steps=1 sleep=0.05]")(), "completed")
        self.cut()
        self.serve()
        self.connect()
        for answer in (started, self.resume()):
            self.assertEqual((answer["approvalPolicy"], answer["sandbox"]), ("never", {"type": "dangerFullAccess"}))

    def items(self, kind):
        return [frame["params"]["item"] for frame in list(self.client.frames)
                if frame.get("method") == "item/completed" and frame["params"]["item"]["type"] == kind]

    def outputs(self):
        return [item["aggregatedOutput"].strip() for item in self.items("commandExecution")
                if item["status"] == "completed"]

    def said(self):
        return "".join(item["text"] for item in self.items("agentMessage"))

    def asked(self):
        return self.client.wait(
            lambda frame: frame.get("method") == "item/commandExecution/requestApproval")

    def answer(self, request, allow):
        self.client.send({"id": request["id"], "result": {"decision": "accept" if allow else "decline"}})

    def test_a_turn_goes_on_without_a_client_and_the_next_one_sees_all_of_it(self):
        self.open()
        self.prompt("Hold [torture-prompt: A steps=5 sleep=0.1 approve=bash]")
        self.until(lambda: self.outputs(), lambda: "no step before the client left")
        self.client.close()
        # The new client subscribes before it asks for history. Hold the turn
        # at approval so no step can arrive both live and in that history.
        self.await_event("approval_asked", "A")
        self.connect()
        turn, = self.resume()["initialTurnsPage"]["data"]
        self.assertEqual(turn["status"], "inProgress")
        before = [item["aggregatedOutput"].strip() for item in turn["items"]
                  if item["type"] == "commandExecution" and item["status"] == "completed"]
        self.assertEqual(before, steps("A", 5))
        self.answer(self.asked(), True)
        self.client.wait(lambda frame: frame.get("method") == "turn/completed")
        self.assertEqual(self.outputs(), ["approved-A"])
        self.check_approval("allow", ["prompt_done"])
        finished, = self.resume()["initialTurnsPage"]["data"]
        self.assertEqual(finished["status"], "completed")
        self.assertEqual([item["type"] for item in finished["items"]],
                         ["userMessage", *["commandExecution"] * 6, "agentMessage"])

    def test_its_rollout_says_what_each_prompt_came_to(self):
        """As the service reads it: by the ID the prompt was sent with."""
        self.open()
        for token, how in (("A", "completed"), ("B", "stopped"), ("C", "cut")):
            self.prompt(f"Hold [torture-prompt: {token} steps=2 sleep=0.2]", f"run-{token}")
            self.await_event("prompt_start", token)
            if how == "completed":
                self.client.wait(lambda frame: frame.get("method") == "turn/completed")
            elif how == "stopped":
                self.stop()
            else:
                self.cut()
        path, = (self.root / "home/.codex/sessions").glob(f"*/*/*/rollout-*-{self.session}.jsonl")
        turns = []
        for record in map(json.loads, path.read_text().splitlines()[1:]):
            payload = {"type": record["type"], **record["payload"]}
            if payload["type"] == "task_started":
                turns.append([])
            elif payload["type"] == "item_completed":
                turns[-1].append(payload["item"].get("client_id") or payload["item"].get("command"))
            elif payload["type"] in ("task_complete", "turn_aborted"):
                turns[-1].append(payload.get("last_agent_message", payload["type"]))
        self.assertEqual(turns[0], ["run-A", "echo step-1-A", "echo step-2-A",
                                    "Completed prompt A in 2 steps."])
        self.assertEqual((turns[1][0], turns[1][-1]), ("run-B", "turn_aborted"))
        self.assertEqual(turns[2][0], "run-C")
        self.assertNotIn("Completed prompt C in 2 steps.", turns[2])

    def test_a_turn_finishes_while_no_client_is_there(self):
        self.open()
        self.prompt("Hold [torture-prompt: A steps=2 sleep=0.2]")
        self.client.close()
        self.await_event("prompt_done", "A")
        self.connect()
        turn, = self.resume()["initialTurnsPage"]["data"]
        self.assertEqual(turn["status"], "completed")

    def test_asks_the_next_client_what_the_last_one_never_answered(self):
        self.open()
        self.prompt("Hold [torture-prompt: A steps=1 sleep=0.05 approve=bash]")
        first = self.asked()
        self.client.close()
        self.connect()
        self.resume()
        again = self.asked()
        self.assertEqual(again, first)
        self.answer(again, True)
        self.client.wait(lambda frame: frame.get("method") == "turn/completed")
        self.check_approval("allow", ["prompt_done"])

    def test_says_that_a_prompt_is_cached_only_when_asked(self):
        self.open()
        for asked, said in (("", 0), (" cache=5m", 1)):
            self.assertEqual(self.prompt(f"Work [torture-prompt: A{said} steps=1 sleep=0{asked}]")(), "completed")
            usage = [frame["params"] for frame in self.client.frames if frame.get("method") == "thread/tokenUsage/updated"]
            self.assertEqual(len(usage), said)
        self.assertEqual(usage[0]["turnId"], self.turn)
        self.assertGreater(usage[0]["tokenUsage"]["total"]["inputTokens"], 0)

    def test_ends_by_itself_after_a_turn_and_its_conversation_goes_on_in_the_next(self):
        self.open()
        self.assertEqual(self.prompt("Work [torture-prompt: A steps=1 sleep=0 then=exit]")(), "completed")
        self.assertEqual(self.server.wait(timeout=10), 0)
        self.serve()
        self.connect()
        self.assertEqual([turn["status"] for turn in self.resume()["initialTurnsPage"]["data"]], ["completed"])
        self.assertEqual(self.prompt("Work [torture-prompt: B steps=1 sleep=0]")(), "completed")
        self.assertIsNone(self.server.poll())

    def test_mail_steered_into_a_turn_is_read_by_that_turn(self):
        self.open()
        ended = self.prompt("Hold [torture-prompt: A steps=2 sleep=0.2]")
        self.client.request({"method": "turn/steer", "params": {
            "threadId": self.session, "expectedTurnId": self.turn,
            "input": [{"type": "text", "text": "Mail [torture-mail: M]"}]}})
        self.assertEqual(ended(), "completed")
        self.assertEqual(self.events("A"), ["prompt_start", "prompt_done"])
        self.assertEqual(self.events("M"), ["mail_received", "mail_done"])
        self.assertEqual({row["turn"] for row in self.ledger()}, {self.turn})

    def test_mail_with_reply_back_steered_into_a_turn_replies_back(self):
        calls_log, fail_once = self.install_fake_cagents()
        self.open()
        fail_once.touch()
        msg_id = "33333333-3333-4333-8333-333333333333"
        ended = self.prompt("Hold [torture-prompt: A steps=2 sleep=0.2]")
        self.client.request({"method": "turn/steer", "params": {
            "threadId": self.session, "expectedTurnId": self.turn,
            "input": [{"type": "text", "text": (
                "[cagents message from the user]\n"
                "Steered [torture-mail: M] reply-back=R-CDX\n"
                f'[Reply in a shell: cagents reply {msg_id} "…"]'
            )}]}})
        self.assertEqual(ended(), "completed")
        self.assertEqual(self.events("A"), ["prompt_start", "prompt_done"])
        self.assertEqual(self.events("M"), ["mail_received", "mail_done"])
        self.assertEqual({row["turn"] for row in self.ledger()}, {self.turn})
        reply_rows = [row for row in self.ledger() if row.get("event") == "mail_reply_sent"]
        self.assertEqual(len(reply_rows), 1)
        self.assertEqual(reply_rows[0]["token"], "R-CDX")
        self.assertEqual(reply_rows[0]["source_token"], "M")
        self.assertEqual(reply_rows[0]["reply_to"], msg_id)
        self.assertEqual(reply_rows[0]["provider"], "codex")
        self.assertEqual(reply_rows[0]["returncode"], 0)
        calls = self.read_cagents_calls(calls_log)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][:4], ["--json", "--no-start", "reply", msg_id])
        self.assertIn("[torture-reply: R-CDX]", calls[0][4])

    def test_a_stop_withdraws_what_it_asked(self):
        self.open()
        ended = self.prompt("Hold [torture-prompt: A steps=1 sleep=0.05 approve=bash]")
        request = self.asked()
        self.stop()
        self.assertEqual(ended(), "stopped")
        self.client.wait(lambda frame: frame.get("method") == "serverRequest/resolved"
                         and frame["params"]["requestId"] == request["id"])
        self.assertEqual(self.events("A"), ["prompt_start", "approval_asked", "prompt_stopped"])

    def test_a_cancelled_command_stops_its_turn(self):
        self.open()
        ended = self.prompt("Hold [torture-prompt: A steps=1 sleep=0.05 approve=bash]")
        self.client.send({"id": self.asked()["id"], "result": {"decision": "cancel"}})
        self.assertEqual(ended(), "stopped")
        self.check_approval("cancelled", ["prompt_stopped"])

    def test_reconnecting_client_is_not_blocked_during_cagents_side_effect(self):
        self.install_fake_cagents(sleep_sec=1.5)
        self.open()
        ended = self.prompt(
            "Relay [torture-prompt: P-LOCK steps=1 sleep=0.05 send-mail-to=agy-1 mail-token=SM-LOCK]"
        )
        self.await_event("prompt_start", "P-LOCK")
        time.sleep(0.15)
        # Reconnect while the 1.5s cagents subprocess is in flight; thread/resume must answer
        # immediately rather than blocking on request_lock.
        self.client.close()
        began = time.monotonic()
        self.connect()
        resumed = self.resume()
        elapsed = time.monotonic() - began
        self.assertLess(elapsed, 0.8)
        self.assertEqual(resumed["initialTurnsPage"]["data"][0]["status"], "inProgress")
        self.assertEqual(ended(), "completed")
        self.await_event("session_mail_sent", "SM-LOCK")


class StubShebangTests(PrivateRoot):
    providers = ("codex",)

    def test_generated_stub_uses_running_python_interpreter(self):
        stub = self.root / "libexec/codex/rehearsal-codex.py"
        first_line = stub.read_text(encoding="utf-8").splitlines()[0]
        self.assertEqual(first_line, f"#!{os.path.realpath(sys.executable)}")


if __name__ == "__main__":
    unittest.main()
