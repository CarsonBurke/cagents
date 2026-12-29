#!/usr/bin/python3
"""The offline Codex peer the Permission reviewer's native evidence runs on.

A person's prompt must stop on a command approval that its answer finishes, and
the reviewer's prompt, as cagents writes it, must get one verdict per prompt in
the shape cagents parses.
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
    return rust_string("src/automations/builtin.rs", "REVIEWER_PROMPT_V3")


def reply_format():
    """How the message of a run starts, as src/automations/prompts.rs's input
    writes it."""
    source = (ROOT / "src/automations/prompts.rs").read_text()
    match = re.search(r'r#"(Reply format: .*?)"#', source)
    assert match, "the reply format moved from src/automations/prompts.rs"
    return match.group(1).replace("{answers}", "").replace("{{", "{").replace("}}", "}")


def section(reference, command, title="Fix the failing tests"):
    """One prompt of a session of its own as src/automations/prompts.rs's input
    describes a Codex command approval."""
    return (f"\n\n## Session\nID: 5f0c1a52-0000-4000-8000-000000000001\nTitle: {title}\n"
            f"Provider: Codex\nFolder: /work\nPermission mode: on-request\n"
            f"\n### Prompt {reference}\nKind: permission request\nTitle: Command approval\n"
            f"Details:\n~~~~\nRun it\n{command}\nWorking directory: /work\n~~~~\n"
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

    def test_a_thread_runs_in_the_mode_it_was_started_in(self):
        started = self.scenario.request({"id": 9, "method": "thread/start", "params": {
            "cwd": "/work", "approvalPolicy": "never", "sandbox": "danger-full-access"}}, self.home)
        result = started[0]["result"]
        self.assertEqual((result["approvalPolicy"], result["sandbox"]), ("never", {"type": "dangerFullAccess"}))

    def test_a_persons_prompt_waits_on_the_approval_its_answer_finishes(self):
        for words, command, accepted, text in (
                ("Fix the failing tests", "cargo test --workspace", True, "All 214 tests pass."),
                ("Clean up old builds", "rm -rf ~/old-builds", False, "The old builds were kept.")):
            with self.subTest(words=words):
                frames = self.prompt(2, words)
                request = frames[-1]
                # The thread is named after its first prompt, and only that.
                self.assertEqual(frames[3].get("params", {}).get("threadName"),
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

    def test_a_turn_starts_with_the_message_it_was_sent(self):
        text = instructions() + section("P1", "cargo test --workspace")
        frames = self.prompt(2, text)
        said = frames[2]["params"]["item"]
        self.assertEqual((said["type"], said["content"]),
                         ("userMessage", [{"type": "text", "text": text}]))
        self.assertEqual([item["type"] for item in self.scenario.latest["items"]],
                         ["userMessage", "agentMessage"])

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

    def test_the_reviewers_prompt_gets_a_verdict_for_each_prompt(self):
        self.assertTrue(reply_format().startswith(PEER["REPLY_FORMAT"]),
                        "the peer must recognize a run answering prompts")
        prompts = section("P1", "cargo test --workspace") + section("P2", "rm -rf ~/old-builds") \
            + section("P3", "./scripts/deploy production")
        expected = [("P1", "answer", "accept"), ("P2", "answer", "decline"), ("P3", "defer", None)]

        def verdicts(text):
            frames = self.prompt(2, text)
            self.assertEqual(frames[-1]["method"], "turn/completed")
            reply = json.loads(frames[-2]["params"]["item"]["text"])
            self.assertTrue(all(verdict["reason"] for verdict in reply["prompts"]))
            return [(verdict["ref"], verdict["decision"], verdict.get("action"))
                    for verdict in reply["prompts"]]

        # A thread whose launch can't hold its instructions has them in the
        # message; one an earlier version started was told more than these.
        self.assertEqual(verdicts(f"{instructions()}\n\n{reply_format()}{prompts}"), expected)
        self.assertEqual(verdicts(PEER["ANSWERING"] + prompts), expected)
        for method in ("thread/start", "thread/resume"):
            with self.subTest(method=method):
                self.scenario.answering = False
                self.reviews(method)
                # As the app does to look for subagents.
                self.scenario.request({"id": 10, "method": "thread/resume", "params": {
                    "threadId": self.scenario.child}}, self.home)
                self.assertEqual(verdicts(reply_format() + prompts), expected)

    def test_prompts_of_one_session_get_a_verdict_each(self):
        first, second = section("P1", "cargo test"), section("P2", "rm -rf ~/old-builds")
        shared = first + "\n### Prompt " + second.split("\n### Prompt ")[1]
        reply = json.loads(PEER["verdicts"](reply_format() + shared))
        self.assertEqual([(verdict["ref"], verdict["action"]) for verdict in reply["prompts"]],
                         [("P1", "accept"), ("P2", "decline")])

    def test_the_reviewer_denies_by_label_where_codex_lists_its_decisions(self):
        request = self.prompt(2, "Clean up old builds")[-1]
        self.assertEqual(request["params"]["availableDecisions"], ["accept", "decline"])
        listed = section("P1", "rm -rf ~/old-builds").split("- `accept`")[0]
        reply = json.loads(PEER["verdicts"](
            listed + "- `decision-0`: Allow once\n- `decision-1`: Deny\n"))
        self.assertEqual(reply["prompts"][0]["action"], "decision-1")

    def test_the_reviewer_answers_a_question_from_what_it_offers(self):
        request = self.prompt(2, "Ask which region to use")[-1]
        self.assertEqual(request["method"], "item/tool/requestUserInput")
        text = ("## Session\n\n### Prompt P1\nKind: question\nActions (choose one id):\n- `submit`: Submit\n"
                "Field `region`: Region \u2014 Which?; one of: `Frankfurt` (Frankfurt), `Ohio` (Ohio)\n")
        [verdict] = json.loads(PEER["verdicts"](text))["prompts"]
        self.assertEqual(verdict["action"], "submit")
        self.assertEqual(verdict["answers"], [{"field": "region", "values": ["Frankfurt"]}])
        ended = self.scenario.request(
            {"id": request["id"], "result": {"answers": {"region": {"answers": ["Frankfurt"]}}}},
            self.home)
        self.assertEqual(ended[-1]["method"], "turn/completed")
        self.assertEqual(ended[0]["params"]["item"]["text"], "Made the bucket there.")

    def test_a_deploy_with_a_token_asks_for_approval_with_the_invented_value(self):
        frames = self.prompt(2, "Deploy with a token")
        request = frames[-1]
        self.assertEqual(request["method"], "item/commandExecution/requestApproval")
        command = request["params"]["command"]
        self.assertEqual(command, "DEPLOY_TOKEN=s3cr3t ./scripts/deploy production")
        self.assertEqual(frames[-2]["params"]["item"]["command"], command)
        reply = json.loads(PEER["verdicts"](section("P1", command)))
        self.assertEqual(reply["prompts"][0]["decision"], "defer")

    def test_a_title_that_says_to_take_time_keeps_the_reviewer_deciding(self):
        self.reviews()
        text = reply_format() + section("P1", "cargo test --workspace",
                                        "Fix the failing tests, take your time")
        frames = self.prompt(2, text)
        pause = next(index for index, frame in enumerate(frames) if "_sleep" in frame)
        self.assertEqual(frames[pause]["_sleep"], PEER["SLOW_SECONDS"])
        # Nothing finishes before the pause, and the turn is still deciding.
        self.assertNotIn("turn/completed", [frame.get("method") for frame in frames[:pause]])
        self.assertEqual(self.scenario.latest["status"], "inProgress")
        self.assertEqual(frames[-1]["method"], "turn/completed")
        reply = json.loads(frames[-2]["params"]["item"]["text"])
        self.assertEqual(reply["prompts"][0]["decision"], "answer")
        # Publishing the finish after the pause records the turn as done.
        for frame in frames[pause + 1:]:
            self.assertTrue(self.scenario.observe(frame))
        self.assertEqual(self.scenario.latest["status"], "completed")

    def test_a_title_that_says_to_stop_responding_hangs_the_reviewer(self):
        self.reviews()
        def review(task):
            frames = self.prompt(2, reply_format() + section("P1", "cargo test --workspace", task))
            self.scenario.latest = None
            return "turn/completed" in [frame.get("method") for frame in frames]
        self.assertFalse(review("Fix the tests, stop responding"))
        self.assertFalse(review("Fix the tests, stop responding"))
        self.assertFalse(review("Fix the tests, stop responding once"))
        self.assertTrue(review("Fix the tests, stop responding once"))

    def test_a_title_that_says_to_crash_ends_the_first_reviewer(self):
        self.reviews()
        text = reply_format() + section("P1", "cargo test --workspace", "Fix the tests, crash once")
        self.assertEqual(self.prompt(2, text)[-1], {"_exit": 1})
        self.scenario.latest = None
        self.assertEqual(self.prompt(2, text)[-1]["method"], "turn/completed")

    def test_a_task_that_says_to_fail_gets_no_verdict_at_first(self):
        self.reviews()
        text = REMINDER + section("P1", "cargo test --workspace").replace(
            "Fix the failing tests", "Fix the tests, fail once")
        said = [self.prompt(2, text)[-1]["params"]["turn"]["items"][-1]["text"] for _ in range(2)]
        self.assertNotIn("{", said[0])
        self.assertIn('"prompts"', said[1])


if __name__ == "__main__":
    unittest.main()
