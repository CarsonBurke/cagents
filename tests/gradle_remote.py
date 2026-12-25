#!/usr/bin/python3
"""Contracts for scripts/gradle-remote, with fake ssh, rsync and gradlew; no network or Gradle."""
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest

ROOT = Path(__file__).resolve().parents[1]
# Bounds only a hang; a passing run returns at once.
HANG_GUARD = 60

# Records each call and stands in for the host: ssh runs what it is given in
# FAKE_HOME, which reads this side's input until that ends, and rsync copies
# with the real rsync after mapping HOST:PATH to FAKE_HOME/PATH.
FAKE_SSH = f'''#!{sys.executable}
import json, os, subprocess, sys
# As ssh does with what it inherits.
os.closerange(3, 256)
args = sys.argv[1:]
options = []
while args and args[0] == "-o":
    options.append(args[1])
    args = args[2:]
host, command = args[0], args[1:]
with open(os.environ["FAKE_RECORD"], "a") as out:
    out.write(json.dumps({{"tool": "ssh", "host": host, "command": command, "options": options}}) + "\\n")
if hold := os.environ.get("FAKE_SSH_HOLD"):
    open(hold).read()
home = os.environ["FAKE_HOME"]
env = {{**os.environ, "HOME": home}}
sys.exit(subprocess.run(command, cwd=home, env=env, shell=len(command) == 1).returncode)
'''

FAKE_RSYNC = f'''#!{sys.executable}
import json, os, re, subprocess, sys
home = os.environ["FAKE_HOME"]
args = [re.sub(r"^[^/:]+:", home + "/", arg) if re.match(r"^[^/:-][^/:]*:", arg) else arg for arg in sys.argv[1:]]
args = [re.sub(r"^--files-from=:", f"--files-from={{home}}/", arg) for arg in args]
with open(os.environ["FAKE_RECORD"], "a") as out:
    out.write(json.dumps({{"tool": "rsync", "args": sys.argv[1:], "shell": os.environ.get("RSYNC_RSH")}}) + "\\n")
sys.exit(subprocess.run([os.environ["REAL_RSYNC"], *args]).returncode)
'''

# Records its arguments and working directory, and writes what a build makes.
FAKE_GRADLEW = '''#!/bin/sh
printf '%s\\n' "gradlew $* in $(pwd) home=$ANDROID_HOME local=$CAGENTS_GRADLE_LOCAL" >>"$FAKE_GRADLE_RECORD"
[ -z "$FAKE_GRADLE_HOLD" ] || cat "$FAKE_GRADLE_HOLD"
mkdir -p shared/build/test-results/jvmTest androidApp/build/outputs/apk/debug
# A build takes longer than the file system's clock ticks.
sleep 0.05
[ -n "$FAKE_GRADLE_TESTS_SKIPPED" ] || cat shared/src/Main.kt >shared/build/test-results/jvmTest/TEST-a.xml
echo apk >androidApp/build/outputs/apk/debug/app-debug.apk
echo finished >>"$FAKE_GRADLE_RECORD"
exit "${FAKE_GRADLE_STATUS:-0}"
'''


class GradleRemoteTest(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="cagents-gradle-remote-test-", dir="/var/tmp")
        self.addCleanup(directory.cleanup)
        self.temp = Path(directory.name)
        self.checkout = self.temp / "checkout"
        (self.checkout / "scripts").mkdir(parents=True)
        shutil.copy2(ROOT / "scripts/gradle-remote", self.checkout / "scripts/gradle-remote")
        mobile = self.checkout / "mobile"
        (mobile / "shared/src").mkdir(parents=True)
        (mobile / "shared/src/Main.kt").write_text("source\n")
        (mobile / "local.properties").write_text("sdk.dir=/here\n")
        (mobile / "shared/build/stale").mkdir(parents=True)
        (mobile / "gradlew").write_text(FAKE_GRADLEW)
        (mobile / "gradlew").chmod(0o755)
        (self.checkout / "crates/mobile-api/fixtures").mkdir(parents=True)
        (self.checkout / "crates/mobile-api/fixtures/v1.jsonl").write_text("{}\n")
        self.home = self.temp / "host-home"
        self.home.mkdir()
        self.caller_home = self.temp / "caller-home"
        self.caller_home.mkdir()
        bin_directory = self.temp / "bin"
        bin_directory.mkdir()
        for name, text in (("ssh", FAKE_SSH), ("rsync", FAKE_RSYNC)):
            (bin_directory / name).write_text(text)
            (bin_directory / name).chmod(0o755)
        self.record = self.temp / "record.jsonl"
        self.gradle_record = self.temp / "gradle.txt"
        self.env = {
            **os.environ,
            "HOME": str(self.caller_home),
            "PATH": f"{bin_directory}:{os.environ['PATH']}",
            "FAKE_HOME": str(self.home),
            "FAKE_RECORD": str(self.record),
            "FAKE_GRADLE_RECORD": str(self.gradle_record),
            "REAL_RSYNC": shutil.which("rsync"),
            "CAGENTS_BUILD_REMOTE": "buildhost",
        }
        self.env.pop("ANDROID_HOME", None)
        self.env.pop("RSYNC_RSH", None)
        self.env.pop("ANDROID_DEBUG_KEYSTORE", None)
        self.env.pop("CAGENTS_GRADLE_LOCAL", None)

    def run_script(self, *args, **env):
        return subprocess.run([str(self.checkout / "scripts/gradle-remote"), *args],
                              env={**self.env, **env}, capture_output=True, text=True, timeout=HANG_GUARD)

    def remote_mobile(self):
        cache = self.home / ".cache/cagents-gradle"
        [checkout] = list(cache.iterdir())
        return checkout / "mobile"

    def test_builds_on_the_host_and_brings_back_reports_and_fetched_outputs(self):
        result = self.run_script("--fetch", "androidApp/build/outputs/apk/debug", "--", ":a:b", "it's")
        self.assertEqual(result.returncode, 0, result.stderr)
        remote = self.remote_mobile()
        # Sources go; outputs and machine-local settings don't.
        self.assertTrue((remote / "shared/src/Main.kt").is_file())
        self.assertFalse((remote / "local.properties").exists())
        self.assertFalse((remote / "shared/build/stale").exists())
        self.assertTrue((remote.parent / "crates/mobile-api/fixtures/v1.jsonl").is_file())
        # Gradle ran there, with the arguments intact and the SDK default.
        gradle = self.gradle_record.read_text()
        self.assertIn(f"gradlew --console=plain :a:b it's in {remote}", gradle)
        self.assertIn(f"home={self.home}/Android/Sdk local=1", gradle)
        # The scripts went to bash, not the login shell.
        calls = [json.loads(line) for line in self.record.read_text().splitlines()]
        self.assertEqual({tuple(call["command"]) for call in calls if call["tool"] == "ssh"}, {("bash", "-s")})
        # Reports and the fetched APK came back.
        mobile = self.checkout / "mobile"
        self.assertEqual((mobile / "shared/build/test-results/jvmTest/TEST-a.xml").read_text(), "source\n")
        self.assertEqual((mobile / "androidApp/build/outputs/apk/debug/app-debug.apk").read_text(), "apk\n")

    def test_a_failed_build_still_returns_its_reports_but_fetches_nothing(self):
        result = self.run_script("--fetch", "androidApp/build/outputs/apk/debug", ":a", FAKE_GRADLE_STATUS="3")
        self.assertEqual(result.returncode, 3)
        mobile = self.checkout / "mobile"
        self.assertTrue((mobile / "shared/build/test-results/jvmTest/TEST-a.xml").is_file())
        self.assertFalse((mobile / "androidApp/build/outputs/apk/debug/app-debug.apk").exists())

    def test_a_failed_build_leaves_no_earlier_reports_as_its_own(self):
        report = self.checkout / "mobile/shared/build/test-results/jvmTest/TEST-a.xml"
        self.assertEqual(self.run_script(":a").returncode, 0)
        self.assertTrue(report.is_file())
        # As when it doesn't compile: Gradle ends before the tests.
        failed = self.run_script(":a", FAKE_GRADLE_STATUS="1", FAKE_GRADLE_TESTS_SKIPPED="1")
        self.assertEqual(failed.returncode, 1, failed.stderr)
        self.assertFalse(report.exists(), "an earlier build's results came back")
        # A passing build's up-to-date tests write nothing, and their results still hold.
        self.assertEqual(self.run_script(":a", FAKE_GRADLE_TESTS_SKIPPED="1").returncode, 0)
        self.assertTrue(report.is_file())

    def wait_until(self, happened, otherwise):
        deadline = time.monotonic() + HANG_GUARD / 4
        while not happened():
            self.assertLess(time.monotonic(), deadline, otherwise)
            time.sleep(0.02)

    def start_held_build(self):
        """A run whose Gradle has started and waits; returns it and what lets Gradle go on."""
        hold = self.temp / "hold"
        os.mkfifo(hold)
        # Opened for both ends, so it waits for no reader; Gradle's read ends once this closes.
        release = hold.open("r+b", buffering=0)
        run = subprocess.Popen([str(self.checkout / "scripts/gradle-remote"), ":first"],
                               env={**self.env, "FAKE_GRADLE_HOLD": str(hold)},
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
        self.addCleanup(run.communicate)
        self.addCleanup(run.kill)
        self.addCleanup(release.close)
        self.wait_until(self.gradle_record.exists, "Gradle never started")
        return run, release

    def test_a_second_run_leaves_the_sources_of_the_first_alone(self):
        first, release = self.start_held_build()
        source = self.checkout / "mobile/shared/src/Main.kt"
        # Of another length: rsync may take one as long, written in the same second, for the same file.
        source.write_text("edited since\n")
        said = self.temp / "second"
        with said.open("w") as output:
            second = subprocess.Popen([str(self.checkout / "scripts/gradle-remote"), ":second"], env=self.env,
                                      stdout=output, stderr=output)
        self.addCleanup(second.wait)
        self.addCleanup(second.kill)
        self.wait_until(lambda: "waiting for this checkout's other build" in said.read_text(), "it waits without a word")
        self.assertEqual((self.remote_mobile() / "shared/src/Main.kt").read_text(), "source\n")
        release.close()
        self.assertEqual(first.wait(timeout=HANG_GUARD), 0)
        self.assertEqual(second.wait(timeout=HANG_GUARD), 0)
        report = "shared/build/test-results/jvmTest/TEST-a.xml"
        self.assertEqual((self.checkout / "mobile" / report).read_text(), "edited since\n")

    def test_a_build_ends_on_the_host_with_the_command_that_asked_for_it(self):
        run, _ = self.start_held_build()
        run.send_signal(signal.SIGTERM)
        self.assertEqual(run.wait(timeout=HANG_GUARD), -signal.SIGTERM)
        # The build holds its lock on the host for as long as it runs.
        lock = self.remote_mobile().parent / ".lock"
        subprocess.run(["flock", "--timeout", str(HANG_GUARD / 4), str(lock), "true"], check=True)
        self.assertNotIn("finished", self.gradle_record.read_text())

    def test_a_connection_keeps_the_checkouts_lock_after_the_command_is_killed(self):
        hold = self.temp / "hold"
        os.mkfifo(hold)
        release = hold.open("r+b", buffering=0)
        run = subprocess.Popen([str(self.checkout / "scripts/gradle-remote"), ":a"],
                               env={**self.env, "FAKE_SSH_HOLD": str(hold)},
                               stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.addCleanup(run.wait)
        self.addCleanup(run.kill)
        self.addCleanup(release.close)
        self.wait_until(self.record.exists, "it never connected")
        run.kill()
        run.wait(timeout=HANG_GUARD)
        mobile = str(self.checkout / "mobile")
        self.assertEqual(subprocess.run(["flock", "-n", mobile, "true"]).returncode, 1,
                         "another run could change the sources that connection still uses")
        release.close()
        subprocess.run(["flock", "--timeout", str(HANG_GUARD / 4), mobile, "true"], check=True)

    def test_a_host_that_vanishes_ends_the_connection(self):
        self.assertEqual(self.run_script(":a").returncode, 0)
        for call in map(json.loads, self.record.read_text().splitlines()):
            if call["tool"] == "ssh":
                self.assertLessEqual({"ServerAliveInterval=15", "ServerAliveCountMax=4"}, set(call["options"]))
            else:
                self.assertEqual(call["shell"], "ssh -o ServerAliveInterval=15 -o ServerAliveCountMax=4")

    def test_copies_only_the_debug_keystore_supplied_by_the_fixture(self):
        keystore = self.temp / "fixture-debug.keystore"
        keystore.write_text("disposable fixture keystore\n")
        result = self.run_script(":a", ANDROID_DEBUG_KEYSTORE=str(keystore))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("-Pcagents.debugKeystore=../debug.keystore", self.gradle_record.read_text())
        copied = self.remote_mobile().parent / "debug.keystore"
        self.assertEqual(copied.read_text(), "disposable fixture keystore\n")

    def test_runs_here_only_when_asked_to(self):
        result = self.run_script(":a", CAGENTS_BUILD_REMOTE="local")
        self.assertEqual(result.returncode, 64)
        self.assertIn("CAGENTS_GRADLE_LOCAL=1", result.stderr)
        self.assertFalse(self.gradle_record.exists(), "Gradle didn't run")
        result = self.run_script(":a", CAGENTS_GRADLE_LOCAL="1", ANDROID_HOME="/sdk")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"gradlew --console=plain :a in {self.checkout / 'mobile'} home=/sdk local=1",
                      self.gradle_record.read_text())
        self.assertFalse(self.record.exists(), "nothing went to a host")

    def test_the_wrapper_refuses_to_start_gradle_unless_told_to(self):
        gradlew = ROOT / "mobile/gradlew"
        env = {key: value for key, value in self.env.items() if key != "CAGENTS_GRADLE_LOCAL"}
        result = subprocess.run([str(gradlew), "--version"], env=env, cwd=ROOT / "mobile",
                                capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual(result.returncode, 64)
        self.assertIn("mise run mobile:test", result.stderr)

    def test_refuses_no_gradle_arguments(self):
        self.assertEqual(self.run_script().returncode, 2)
        self.assertEqual(self.run_script("--fetch").returncode, 2)


if __name__ == "__main__":
    unittest.main()
