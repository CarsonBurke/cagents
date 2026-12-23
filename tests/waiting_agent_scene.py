#!/usr/bin/env python3
"""Exercise the waiting-agent scene with recorded shapes of driver output."""

import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCENE = ROOT / "tests/fixtures/waiting-agent-scene.sh"

DRIVER = r"""#!/bin/bash
task=$CAGENTS_EVIDENCE_TASK
printf '%s\n' "$*" >>"$task/commands"
case "$*" in
    'drive click 76,189') touch "$task/opened" ;;
    'drive --json observe'|'drive observe')
        view=closed
        [[ ! -e "$task/opened" ]] || view=opened
        format=txt
        [[ "$2" != --json ]] || format=json
        cat "$task/$view.$format"
        ;;
    shot\ *)
        mkdir -p "$task/shots"
        shot=$task/shots/before-$2.webp
        touch "$shot"
        printf '%s\n' "$shot"
        ;;
esac
"""


class WaitingAgentSceneTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(dir="/var/tmp")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.task = self.root / "task"
        self.home = self.task / "fixture/home"
        self.home.mkdir(parents=True)
        (self.task / ".cagents-fixture-root").touch()
        (self.task / "logs").mkdir()
        fixtures = self.root / "tests/fixtures"
        fixtures.mkdir(parents=True)
        self.scene = fixtures / SCENE.name
        shutil.copyfile(SCENE, self.scene)
        for name in ("lib", "waiting-agent-scene"):
            (fixtures / name).symlink_to(SCENE.parent / name, target_is_directory=True)
        self.executable("scripts/native-evidence", DRIVER)
        self.executable("bin/sleep", "#!/bin/sh\nexit 0\n")

    def executable(self, name, source):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(source)
        path.chmod(0o755)

    def view(self, name, *hits, width=1200, ref_prefix="t"):
        runs = [
            dict(ref=f"{ref_prefix}{index}", x=x, y=y, width=run_width, height=18, text=label)
            for index, (x, y, run_width, label) in enumerate(hits)
        ]
        (self.task / f"{name}.json").write_text(json.dumps({
            "output": {"scale": 1.0},
            "window": {"size": [width, 900]},
            "runs": runs,
        }))
        text = f"window cagents 'Cagents' {width}x900\n" + "".join(
            f"  [{r['ref']}] {r['x']:5},{r['y']:5} {r['width']:4}x18  {r['text']}\n"
            for r in runs
        )
        (self.task / f"{name}.txt").write_text(text)

    def run_scene(self, mode="states"):
        return subprocess.run(
            ["bash", self.scene, mode],
            env={
                **os.environ,
                "CAGENTS_EVIDENCE_TASK": str(self.task),
                "PATH": f"{self.root / 'bin'}:{os.environ['PATH']}",
            },
            capture_output=True, text=True, timeout=10,
        )

    def test_opens_sidebar_row_and_accepts_split_reply(self):
        self.view("closed", (400, 18, 220, "Check the unrelated pane"),
                  (44, 180, 64, "Check"))
        self.view("opened", (44, 180, 64, "Check"),
                  (300, 330, 170, "I will report when it"), (300, 350, 56, "finishes."),
                  (410, 812, 90, "Message"), ref_prefix="a")
        result = self.run_scene()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        commands = (self.task / "commands").read_text().splitlines()
        self.assertEqual(commands.count("drive click 76,189"), 1)
        self.assertNotIn("drive click 510,27", commands)
        self.assertIn("drive click 455,821", commands)
        self.assertIn("shot finished", commands)

    def test_shoots_a_command_left_running_and_once_it_ended(self):
        self.view("closed", (44, 180, 64, "Check"))
        self.view("opened", (300, 350, 56, "finishes."), (410, 812, 90, "Message"),
                  ref_prefix="a")
        result = self.run_scene("command")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        commands = (self.task / "commands").read_text().splitlines()
        self.assertEqual([line for line in commands if line.startswith("shot ")],
                         ["shot running-card", "shot running-board",
                          "shot ended-card", "shot ended-board"])

    def test_opens_provisional_channel_without_a_composer_hint(self):
        self.view("closed", (44, 180, 64, "Open channel New channel, 1 chat"),
                  width=900, ref_prefix="a")
        self.view("opened", (300, 350, 56, "finishes."), width=900)
        result = self.run_scene()
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        commands = (self.task / "commands").read_text().splitlines()
        self.assertIn("drive click 76,189", commands)
        self.assertIn("drive click 405,814", commands)

    def test_saves_observation_and_shot_when_conversation_never_opens(self):
        self.view("closed", (44, 180, 64, "Check"), (44, 210, 90, "finishes."))
        self.view("opened", (44, 180, 64, "Check"), (44, 210, 90, "finishes."))
        result = self.run_scene()
        self.assertEqual(result.returncode, 1)
        self.assertIn("the agent's conversation did not open", result.stdout)
        observation = self.task / "logs/states-open-failed.observe"
        self.assertTrue(observation.is_file(), result.stdout + result.stderr)
        self.assertEqual(observation.read_text(), (self.task / "opened.txt").read_text())
        self.assertTrue((self.task / "shots/before-states-open-failed.webp").is_file())
        commands = (self.task / "commands").read_text().splitlines()
        self.assertNotIn("drive key Return", commands)

    def test_unknown_scene_exits_before_driving_the_app(self):
        result = self.run_scene("../wrong")
        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
        self.assertFalse((self.task / "commands").exists())


if __name__ == "__main__":
    unittest.main()
