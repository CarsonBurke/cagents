#!/usr/bin/python3
"""The offline Codex peer the Permission reviewer's native evidence runs on.

A person's prompt must stop on a command approval that its answer finishes, and
a request sent to the reviewer, as cagents writes it, must get an answer cagents
reads as a decision.
"""
import json
from pathlib import Path
import re
import runpy
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
PEER = runpy.run_path(str(ROOT / "tests/fixtures/codex-permission-review.py"))


def rust_string(path, name):
    """A `&str` constant's text, as the Rust source states it."""
    source = (ROOT / path).read_text()
    match = re.search(rf'const {name}: &str = "(.*?)";\n', source, re.S)
    assert match, f"{name} moved from {path}"
    return match.group(1).replace('\\"', '"')


def instructions():
    """What the Permission reviewer's conversation is told: its default prompt."""
    return rust_string("src/automations/builtin.rs", "REVIEWER_PROMPT_V5")


def request_marks():
    """How a permission request starts, names what it asks for and ends, as
    src/agent_execution/mailbox.rs writes it."""
    opening, kind, asks, ending = (rust_string("src/agent_execution/mailbox.rs", name)
                                   for name in ("OPENING", "PERMISSION", "ASKS_PERMISSION", "PERMISSION_REPLY"))
    return f"{opening}{kind} from ", asks, f"{ending}]"


def request(command, title="Fix the failing tests"):
    """What a run is told of a Codex command approval, as
    src/automations/prompts.rs's input describes it."""
    opening, asks, ending = request_marks()
    return (f"{opening}{title} (5f0c1a52)]\n{asks}{command}\n\n~~~~\nRun it\n{command}\n"
            "Working directory: /work\n~~~~\n\n- Title: Command approval\n"
            "- If allowed: the agent that asked carries it out itself\n"
            "- Session: 5f0c1a52-0000-4000-8000-000000000001\n- Agent: Codex\n- Folder: /work\n"
            f"- Permission mode: on-request\n{ending}")


def section(reference, command):
    """One prompt as a run up to 0.2.24 was told it."""
    return (f"\n\n## Prompt {reference}\nSession: Fix the failing tests\nDetails:\n~~~~\n{command}\n~~~~\n"
            "Actions:\n- `accept`: accept\n- `decline`: decline\n- `cancel`: cancel\n")


class PermissionReviewPeer(unittest.TestCase):
    def setUp(self):
        self.home = tempfile.mkdtemp(prefix="codex-permission-review-", dir="/var/tmp")
        self.scenario = PEER["Scenario"]()
        started = self.scenario.request({"id": 1, "method": "thread/start", "params": {"cwd": "/work"}},
                                        self.home)
        self.thread = started[0]["result"]["thread"]["id"]

    def tearDown(self):
        import shutil
        shutil.rmtree(self.home)

    def reviews(self, method="thread/start"):
        """Opens the thread as cagents does one that answers prompts."""
        self.scenario.request({"id": 9, "method": method, "params": {
            "cwd": "/work", "threadId": self.thread, "developerInstructions": instructions()}}, self.home)

    def prompt(self, identifier, text):
        return self.scenario.request({"id": identifier, "method": "turn/start", "params": {
            "threadId": self.thread, "input": [{"type": "text", "text": text}]}}, self.home)

    def answered(self, text):
        """The reply of a turn that finished at once."""
        frames = self.prompt(2, text)
        self.assertEqual(frames[-1]["method"], "turn/completed")
        return frames[-2]["params"]["item"]["text"]

    def test_a_thread_runs_in_the_mode_it_was_started_in(self):
        started = self.scenario.request({"id": 9, "method": "thread/start", "params": {
            "cwd": "/work", "approvalPolicy": "never", "sandbox": "danger-full-access"}}, self.home)
        result = started[0]["result"]
        self.assertEqual((result["approvalPolicy"], result["sandbox"]), ("never", {"type": "dangerFullAccess"}))

    def test_a_persons_prompt_waits_on_the_approval_its_answer_finishes(self):
        for words, command, accepted, text in (
                ("Fix the failing tests", "cargo test --workspace", True, "All 214 tests pass."),
                ("Clean up old builds", "rm -rf ~/old-builds ~/", False, "The old builds were kept.")):
            with self.subTest(words=words):
                frames = self.prompt(2, words)
                request = frames[-1]
                # The thread is named after its first prompt, and only that.
                self.assertEqual(frames[2].get("params", {}).get("threadName"),
                                 "Fix the failing tests" if accepted else None)
                self.assertEqual(request["method"], "item/commandExecution/requestApproval")
                self.assertEqual(request["params"]["command"], command)
                self.assertEqual(self.scenario.latest["status"], "inProgress")
                decision = "accept" if accepted else "decline"
                finished = self.scenario.request({"id": request["id"], "result": {"decision": decision}},
                                                 self.home)
                self.assertEqual(finished[-1]["method"], "turn/completed")
                self.assertEqual(finished[-2]["params"]["item"]["text"], text)
                # A second reply to the same request finishes nothing.
                self.assertEqual(self.scenario.request(
                    {"id": request["id"], "result": {"decision": decision}}, self.home), [])

    def test_an_install_asks_with_everything_an_approval_can_carry(self):
        rule = {"acceptWithExecpolicyAmendment": {"execpolicy_amendment": ["npm", "install"]}}
        refused = {"applyNetworkPolicyAmendment": {"network_policy_amendment": {
            "host": "registry.npmjs.org", "action": "deny"}}}
        for decision, text in ((rule, "Installed 214 packages."), (refused, "Nothing was installed.")):
            with self.subTest(decision=decision):
                request = self.prompt(2, "Install the packages")[-1]
                self.assertIn(decision, request["params"]["availableDecisions"])
                self.assertEqual(request["params"]["networkApprovalContext"],
                                 {"host": "registry.npmjs.org", "protocol": "https"})
                finished = self.scenario.request(
                    {"id": request["id"], "result": {"decision": decision}}, self.home)
                self.assertEqual(finished[-2]["params"]["item"]["text"], text)

    def test_a_mirror_offers_to_remember_a_long_command_and_host(self):
        request = self.prompt(2, "Install from the mirror")[-1]
        command, network = request["params"]["availableDecisions"][1:3]
        rule = command["acceptWithExecpolicyAmendment"]["execpolicy_amendment"]
        self.assertEqual(" ".join(rule), request["params"]["command"])
        self.assertIn(network["applyNetworkPolicyAmendment"]["network_policy_amendment"]["host"],
                      request["params"]["command"])
        finished = self.scenario.request({"id": request["id"], "result": {"decision": network}}, self.home)
        self.assertEqual(finished[-2]["params"]["item"]["text"], "Installed 214 packages.")

    def test_a_long_host_rule_with_and_without_a_one_time_answer(self):
        for prompt, once in (("Install from the long mirror", True),
                             ("Install from the permanent mirror", False)):
            with self.subTest(prompt=prompt):
                request = self.prompt(2, prompt)[-1]
                params = request["params"]
                rule = params["availableDecisions"][-2]
                host = rule["applyNetworkPolicyAmendment"]["network_policy_amendment"]["host"]
                self.assertEqual(len(host), 250)
                self.assertTrue(host.endswith(".external.example.test"))
                self.assertEqual(params["networkApprovalContext"]["host"], host)
                self.assertEqual(params["command"], "npm ci")
                self.assertEqual("accept" in params["availableDecisions"], once)
                finished = self.scenario.request({"id": request["id"], "result": {"decision": rule}},
                                                 self.home)
                self.assertEqual(finished[-2]["params"]["item"]["text"], "Installed 214 packages.")

    def test_a_home_that_echoes_reports_what_a_turn_was_sent(self):
        Path(self.home, ".cagents-fixture-root").touch()
        Path(self.home, "fixture-user-items").touch()
        text = request("rm -rf ~/old-builds ~/")
        frames = self.prompt(2, text)
        echoed = [frame["params"]["item"] for frame in frames if frame.get("method") == "item/completed"]
        self.assertEqual([item["type"] for item in echoed], ["userMessage", "agentMessage"])
        self.assertEqual(echoed[0]["content"], [{"type": "text", "text": text}])
        self.assertEqual(frames[-1]["params"]["turn"]["items"], echoed)

    def test_a_request_is_answered_in_a_sentence(self):
        self.assertTrue(request_marks()[0].startswith(PEER["REQUEST"]), "the peer must recognize a request")
        for command, ruling in (("cargo test --workspace", "Allowed. "), ("rm -rf ~/old-builds ~/", "Denied. "),
                                ("./scripts/deploy production", "Left for you. ")):
            with self.subTest(command=command):
                self.reviews()
                self.assertTrue(self.answered(request(command)).startswith(ruling))

    def test_a_deploy_is_left_after_reading_what_it_runs(self):
        frames = self.prompt(2, request("./scripts/deploy production"))
        read = [frame["params"]["item"]["commandActions"][0]["name"] for frame in frames
                if frame.get("method") == "item/completed" and "commandActions" in frame["params"]["item"]]
        self.assertEqual(read, ["deploy", "restore"])

    def test_a_person_in_the_reviewers_chat_gets_an_ordinary_reply(self):
        self.answered(request("cargo test --workspace"))
        self.assertEqual(self.answered("what does it overwrite?"), PEER["ORDINARY"])

    def test_a_run_of_an_earlier_version_gets_a_verdict_for_each_prompt(self):
        prompts = section("P1", "cargo test --workspace") + section("P2", "rm -rf ~/old-builds") \
            + section("P3", "./scripts/deploy production")
        expected = [("P1", "answer", "accept"), ("P2", "answer", "decline"), ("P3", "defer", None)]
        reply = json.loads(self.answered(PEER["ANSWERING"] + prompts))
        self.assertEqual([(verdict["ref"], verdict["decision"], verdict.get("action"))
                          for verdict in reply["prompts"]], expected)
        listed = section("P1", "rm -rf ~/old-builds").split("- `accept`")[0]
        reply = json.loads(PEER["verdicts"](
            listed + "- `decision-0`: Allow once\n- `decision-1`: Deny\n"))
        self.assertEqual(reply["prompts"][0]["action"], "decision-1")

    def test_a_deploy_with_a_token_asks_for_approval_with_the_invented_value(self):
        frames = self.prompt(2, "Deploy with a token")
        approval = frames[-1]
        self.assertEqual(approval["method"], "item/commandExecution/requestApproval")
        command = approval["params"]["command"]
        self.assertEqual(command, "DEPLOY_TOKEN=s3cr3t ./scripts/deploy production")
        self.assertEqual(frames[-2]["params"]["item"]["command"], command)
        self.assertTrue(PEER["answer"](request(command)).startswith("Left for you. "))

    def test_a_title_that_says_to_take_time_keeps_the_reviewer_deciding(self):
        self.reviews()
        text = request("cargo test --workspace", "Fix the failing tests, take your time")
        frames = self.prompt(2, text)
        pause = next(index for index, frame in enumerate(frames) if "_sleep" in frame)
        self.assertEqual(frames[pause]["_sleep"], PEER["SLOW_SECONDS"])
        # Nothing finishes before the pause, and the turn is still deciding.
        self.assertNotIn("turn/completed", [frame.get("method") for frame in frames[:pause]])
        self.assertEqual(self.scenario.latest["status"], "inProgress")
        self.assertEqual(frames[-1]["method"], "turn/completed")
        self.assertTrue(frames[-2]["params"]["item"]["text"].startswith("Allowed. "))
        # Publishing the finish after the pause records the turn as done.
        for frame in frames[pause + 1:]:
            self.assertTrue(self.scenario.observe(frame))
        self.assertEqual(self.scenario.latest["status"], "completed")

    def test_a_title_that_says_to_stop_responding_hangs_the_reviewer(self):
        self.reviews()
        def review(task):
            frames = self.prompt(2, request("cargo test --workspace", task))
            self.scenario.latest = None
            return frames[-1]["method"]
        self.assertEqual(review("Fix the tests, stop responding"), "turn/started")
        self.assertEqual(review("Fix the tests, stop responding"), "turn/started")
        self.assertEqual(review("Fix the tests, stop responding once"), "turn/started")
        self.assertEqual(review("Fix the tests, stop responding once"), "turn/completed")

    def test_a_title_that_says_to_crash_ends_the_first_reviewer(self):
        self.reviews()
        text = request("cargo test --workspace", "Fix the tests, crash once")
        self.assertEqual(self.prompt(2, text)[-1], {"_exit": 1})
        self.scenario.latest = None
        self.assertEqual(self.prompt(2, text)[-1]["method"], "turn/completed")


if __name__ == "__main__":
    unittest.main()
