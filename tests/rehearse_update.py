#!/usr/bin/env python3
"""Contracts of the private user that updates are rehearsed in; no compositor or installed daemon."""
from __future__ import annotations

import fcntl
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest

REPOSITORY = Path(__file__).resolve().parent.parent
SCRIPT = REPOSITORY / "scripts/rehearse-update"
AUTHORITY = ("CAGENTS_AGENT_AUTHORITY", "CAGENTS_AGENT_TOKEN", "CAGENTS_SESSION_TOKEN")
# Bounds only a hang; a passing wait returns as soon as its event arrives.
HANG_GUARD = 60
# Lifetime of helper processes whose liveness a test asserts: longer than any
# test, but finite, so a killed runner leaks nothing for long.
HELPER_LIFETIME = str(10 * HANG_GUARD)


def require_user_manager(test: unittest.TestCase) -> None:
    """Skip TEST unless the real systemd user manager answers as `stop` asks it.

    `stop` lists running scopes there to prove none it attributed survive, so
    it fails, as it should, on a host whose user has no manager.
    """
    try:
        listed = subprocess.run(
            ["systemctl", "--user", "--plain", "--no-legend", "--no-pager",
             "list-units", "--type=scope", "--state=running"],
            env={"HOME": os.environ.get("HOME", "/"), "XDG_RUNTIME_DIR": f"/run/user/{os.getuid()}",
                 "PATH": "/usr/local/bin:/usr/bin:/bin"},
            capture_output=True, text=True, timeout=HANG_GUARD)
    except (OSError, subprocess.TimeoutExpired) as error:
        test.skipTest(f"stop needs the systemd user manager: {error}")
    if listed.returncode:
        test.skipTest("stop needs the systemd user manager: " + (listed.stderr.strip() or f"exit {listed.returncode}"))


class Pty(unittest.TestCase):
    def run_peer(self, body, *options, **kwargs):
        command = [sys.executable, str(REPOSITORY / "scripts/rehearse_update_pty.py"),
                   *options, "--", sys.executable, "-c", body]
        # Outlasts a helper given --timeout HANG_GUARD, so the helper's own
        # deadline, which also ends the peer, reports a hang first.
        return subprocess.run(command, capture_output=True, text=True, timeout=2 * HANG_GUARD, **kwargs)

    def test_waits_for_split_prompt_and_answers_each_prompt_on_controlling_tty(self):
        result = self.run_peer(
            "import os,sys,time; "
            "assert sys.stdin.isatty(); "
            "tty=open('/dev/tty','r'); "
            "sys.stdout.write('Proceed with this update? [y/'); sys.stdout.flush(); "
            "time.sleep(.1); sys.stdout.write('N] '); sys.stdout.flush(); "
            "assert tty.readline().strip() == 'yes'; "
            "sys.stdout.write('End them and continue? [Y/n] '); sys.stdout.flush(); "
            "assert tty.readline().strip() == 'yes'; "
            "print('both confirmations received')", "--answer", "yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout.count("[rehearsal prompt="), 2)
        self.assertIn("both confirmations received", result.stdout)

    def test_answers_the_working_choice_and_the_stop_list_separately(self):
        result = self.run_peer(
            "import sys; "
            "tty=open('/dev/tty','r'); "
            "sys.stdout.write('Update now? [Y/n] '); sys.stdout.flush(); "
            "assert tty.readline().strip() == 'yes'; "
            "sys.stdout.write('Enter: update when they finish   i: interrupt them now   n: cancel\\n'); sys.stdout.flush(); "
            "assert tty.readline() == '\\n'; "
            "sys.stdout.write('Type \"stop\" to stop these and update. Anything else cancels.\\n'); sys.stdout.flush(); "
            "assert tty.readline().strip() == 'stop'; "
            "print('all three answered')", "--answer", "yes", "--stop", "stop")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(result.stdout.count("[rehearsal prompt="), 3)
        self.assertIn("all three answered", result.stdout)

    def test_idle_stop_review_uses_ordinary_consent_before_typed_stop(self):
        for answer in ('yes', 'no'):
            with self.subTest(answer=answer):
                result = self.run_peer(
                    "import sys,time; tty=open('/dev/tty','r'); "
                    "sys.stdout.write('Enter: review what stops'); sys.stdout.flush(); "
                    "time.sleep(.05); sys.stdout.write('   n: cancel\\n'); sys.stdout.flush(); "
                    f"assert tty.readline().strip() == {answer!r}; "
                    + ("sys.stdout.write('Type \\\"stop\\\" to stop these and update. Anything else cancels.\\n'); "
                       "sys.stdout.flush(); assert tty.readline().strip() == 'stop'; " if answer == 'yes' else '')
                    + "print('idle review answered')", '--answer', answer, '--working', 'i', '--stop', 'stop', '--timeout', str(HANG_GUARD))
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertEqual(result.stdout.count('[rehearsal prompt='), 2 if answer == 'yes' else 1)
                self.assertIn('idle review answered', result.stdout)

    def test_stop_list_is_cancelled_unless_asked(self):
        result = self.run_peer(
            "import sys; tty=open('/dev/tty','r'); "
            "sys.stdout.write('Type \"stop\" to stop these and update. Anything else cancels.\\n'); sys.stdout.flush(); "
            "raise SystemExit(0 if tty.readline() == '\\n' else 3)", "--answer", "yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_child_exit_status_is_preserved(self):
        result = self.run_peer("raise SystemExit(7)")
        self.assertEqual(result.returncode, 7, result.stdout + result.stderr)

    def test_timeout_allows_peer_to_finish_sigterm_handler_before_pty_closes(self):
        with tempfile.TemporaryDirectory(prefix="ru-pty-", dir="/var/tmp") as temporary:
            marker = Path(temporary) / "terminated"
            # The peer starts with SIGTERM blocked and unblocks it once its
            # handler exists, so a slow interpreter start cannot let the .3 s
            # deadline's SIGTERM kill it before the handler is installed.
            result = self.run_peer(
                "import signal,time,pathlib; "
                f"signal.signal(signal.SIGTERM, lambda *_: (time.sleep(.1), pathlib.Path({str(marker)!r}).write_text('done'), exit(0))); "
                "signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGTERM}); "
                "print('ready',flush=True); time.sleep(30)", "--timeout", ".3",
                preexec_fn=lambda: signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM}))
            self.assertEqual(result.returncode, 124, result.stdout + result.stderr)
            self.assertEqual(marker.read_text(), "done")

    def test_timeout_kills_peer_that_ignores_sigterm(self):
        result = self.run_peer("import signal,time; signal.signal(signal.SIGTERM, signal.SIG_IGN); signal.signal(signal.SIGHUP, signal.SIG_IGN); time.sleep(30)",
                               "--timeout", ".2")
        self.assertEqual(result.returncode, 124, result.stdout + result.stderr)
        self.assertIn("exceeded PTY timeout", result.stdout)


class Arguments(unittest.TestCase):
    def test_inherited_authority_is_refused_before_any_action(self):
        for name in AUTHORITY:
            with self.subTest(name=name):
                result = subprocess.run([str(SCRIPT), "--root", "/var/tmp/should-not-create", "init"],
                                        env={**os.environ, name: "fixture-authority"},
                                        capture_output=True, text=True)
                self.assertEqual(result.returncode, 77)
                self.assertIn("inherited agent authority was not modified", result.stderr)

    def test_help_is_available_with_inherited_authority(self):
        for arguments in (["-h"], ["--help"], ["--root", "/var/tmp/unused", "--help"]):
            result = subprocess.run([str(SCRIPT), *arguments],
                                    env={**os.environ, AUTHORITY[0]: "fixture-authority"},
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("usage:", result.stdout.lower())

    @unittest.skipIf(any(name in os.environ for name in AUTHORITY),
                     "argument parsing is tested in a genuine user shell; never strip authority")
    def test_argument_checks(self):
        for arguments in (["--root", "/" + "x" * 41, "init"],
                          ["--root", "/var/tmp/bad space", "init"],
                          ["--root", "/var/tmp/nonexistent-rehearsal", "unknown"],
                          ["--root", "/home/rehearsal", "init"],
                          ["--root", "/dev/shm", "init"]):
            with self.subTest(arguments=arguments):
                result = subprocess.run([str(SCRIPT), *arguments], capture_output=True, text=True)
                self.assertEqual(result.returncode, 2)


@unittest.skipIf(any(name in os.environ for name in AUTHORITY),
                 "harness actions require a genuine user shell; never strip authority")
class PrivateRoot(unittest.TestCase):
    def setUp(self):
        # A sandbox that masks .git in /var/tmp leaves an empty /var/tmp/.git,
        # which init rightly refuses; REHEARSE_UPDATE_TEST_PARENT=/dev/shm moves the roots.
        parent = os.environ.get("REHEARSE_UPDATE_TEST_PARENT", "/var/tmp")
        self.temporary = tempfile.TemporaryDirectory(prefix="ru-contract-", dir=parent)
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)

    def call(self, *args, **kwargs):
        return subprocess.run([str(SCRIPT), "--root", str(self.root), *args],
                              capture_output=True, text=True, timeout=HANG_GUARD, **kwargs)

    def test_init_skips_empty_git_ancestors_and_refuses_gitfiles(self):
        marker = self.root / ".git"
        marker.mkdir()
        initial = self.root / "first"
        initialized = subprocess.run(
            [str(SCRIPT), "--root", str(initial), "init"],
            capture_output=True, text=True, timeout=HANG_GUARD,
        )
        self.assertEqual(initialized.returncode, 0, initialized.stderr)
        self.assertTrue((initial / ".rehearse-update").is_file())

        marker.rmdir()
        marker.write_text("gitdir: /elsewhere/worktrees/rehearsal\n")
        second = self.root / "second"
        refused = subprocess.run(
            [str(SCRIPT), "--root", str(second), "init"],
            capture_output=True, text=True, timeout=HANG_GUARD,
        )
        self.assertEqual(refused.returncode, 2, refused.stderr)
        self.assertIn(f"root must be outside Git ancestry; found {marker}", refused.stderr)
        self.assertFalse(second.exists())

    def test_counted_daemon_stop_is_private_and_leaves_other_private_processes_alive(self):
        self.assertEqual(self.call('init').returncode,0)
        prefix=self.root/'home/.local/share/cagents-install'
        cli=prefix/'versions/new/bin/cagents';cli.parent.mkdir(parents=True)
        cli.write_text('''#!/usr/bin/python3
import json,os,sys
from pathlib import Path
args=sys.argv[1:]
if args==['--no-start','daemon','preflight']:
 print('fixture-private-counted-capability')
elif args==['--no-start','--json','daemon','stop','--confirm','fixture-private-counted-capability']:
 Path(os.environ['CAGENTS_REHEARSAL_ROOT'],'logs','stop-only.json').write_text(json.dumps({'home':os.environ['HOME']}))
 print(json.dumps({'ok':True,'data':{'stopped':True}}))
else:sys.exit(2)
''')
        cli.chmod(0o755)
        (prefix/'current').symlink_to('versions/new')
        launcher=self.root/'home/.local/bin/cagents';launcher.symlink_to(prefix/'current/bin/cagents')
        peer=subprocess.Popen(['sleep',HELPER_LIFETIME],env={**os.environ,'HOME':str(self.root/'home')})
        try:
            result=self.call('stop-daemon')
            self.assertEqual(result.returncode,0,result.stdout+result.stderr)
            self.assertNotIn('fixture-private-counted-capability',result.stdout+result.stderr)
            self.assertIsNone(peer.poll())
            self.assertEqual(json.loads((self.root/'logs/stop-only.json').read_text())['home'],str(self.root/'home'))
            launcher.unlink();launcher.symlink_to('/usr/bin/false')
            refused=self.call('stop-daemon')
            self.assertEqual(refused.returncode,2)
            self.assertIn('installed CLI',refused.stderr)
        finally:
            peer.terminate();peer.wait(timeout=HANG_GUARD)

    def test_a_daemon_stop_is_confirmed_anew_only_if_what_runs_changed(self):
        self.assertEqual(self.call("init").returncode, 0)
        prefix = self.root / "home/.local/share/cagents-install"
        cli = prefix / "versions/new/bin/cagents"
        cli.parent.mkdir(parents=True)
        cli.write_text("""#!/bin/sh
cd "$CAGENTS_REHEARSAL_ROOT/logs" || exit 2
case "$*" in
*preflight) echo asked >>asked; wc -l <asked ;;
*--confirm*)
    outcome=$(sed -n "$(wc -l <asked)p" outcomes)
    [ "$outcome" != accepted ] || { echo '{"ok":true}'; exit 0; }
    printf '{"error":{"details":{"outcome":"%s"}},"ok":false}\\n' "$outcome" >&2; exit 1 ;;
esac
""")
        cli.chmod(0o755)
        (prefix / "current").symlink_to("versions/new")
        (self.root / "home/.local/bin/cagents").symlink_to(prefix / "current/bin/cagents")
        for outcomes, asked, status in ((["inventory_changed", "accepted"], 2, 0), (["expired", "accepted"], 1, 1),
                                        (["inventory_changed"] * 9, 5, 1)):
            with self.subTest(outcomes=outcomes):
                (self.root / "logs/asked").unlink(missing_ok=True)
                (self.root / "logs/outcomes").write_text("\n".join(outcomes) + "\n")
                result = self.call("stop-daemon")
                self.assertEqual(result.returncode, status, result.stdout + result.stderr)
                self.assertEqual(len((self.root / "logs/asked").read_text().split()), asked)
                self.assertIn('"ok":true' if status == 0 else outcomes[0], result.stderr if status else result.stdout)

    def test_init_records_root_and_cleanup_refuses_mismatched_or_symlink_marker(self):
        result = self.call("init")
        self.assertEqual(result.returncode, 0, result.stderr)
        marker = self.root / ".rehearse-update"
        self.assertEqual(marker.read_text(), str(self.root)+"\n")
        self.assertTrue((self.root / ".cagents-fixture-root").is_file())
        for kind in ("mismatch", "symlink"):
            with self.subTest(kind=kind):
                marker.unlink()
                if kind == "mismatch":
                    marker.write_text("/var/tmp/somewhere-else\n")
                else:
                    target = self.root / "other-marker"
                    target.write_text(str(self.root)+"\n")
                    marker.symlink_to(target)
                result = self.call("cleanup")
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("matching root marker", result.stderr)
                self.assertTrue(self.root.exists())

    @unittest.skipIf(sys.platform == "darwin", "only Linux has a runtime directory in memory")
    def test_a_runtime_directory_that_another_root_has_taken_is_left_alone(self):
        runtime = Path("/dev/shm", f"{self.root.name}-rt")
        self.addCleanup(shutil.rmtree, runtime, True)
        self.assertEqual(self.call("init", "--runtime-in-memory").returncode, 0)
        shutil.rmtree(runtime)  # by a reboot
        runtime.mkdir(mode=0o700)
        (runtime / ".rehearse-update").write_text(f"/tmp/{self.root.name}\n")
        for option in ((), ("--runtime-in-memory",)):
            refused = self.call("init", *option)
            self.assertEqual(refused.returncode, 2, refused.stderr)
            self.assertIn("another root has taken", refused.stderr)
        require_user_manager(self)
        theirs = subprocess.Popen(["sleep", HELPER_LIFETIME], env={"XDG_RUNTIME_DIR": str(runtime)})
        self.addCleanup(theirs.wait)
        self.addCleanup(theirs.kill)
        result = self.call("cleanup")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIsNone(theirs.poll())
        self.assertTrue((runtime / ".rehearse-update").exists())
        self.assertFalse(self.root.exists())
        self.root.mkdir()  # for the test's own cleanup

    @unittest.skipIf(sys.platform == "darwin", "only Linux has a runtime directory in memory")
    def test_a_runtime_directory_in_memory_is_private_and_goes_with_its_root(self):
        runtime = Path("/dev/shm", f"{self.root.name}-rt")
        self.addCleanup(shutil.rmtree, runtime, True)
        runtime.mkdir()
        (runtime / "somebody's").touch()
        refused = self.call("init", "--runtime-in-memory")
        self.assertEqual(refused.returncode, 2, refused.stderr)
        self.assertIn("already in use", refused.stderr)
        self.assertFalse((self.root / "runtime-in-memory").exists(), "a cleanup would remove what isn't ours")
        shutil.rmtree(runtime)

        for again in (("init", "--runtime-in-memory"), ("init",)):  # it stays there
            result = self.call(*again)
            self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(runtime.stat().st_mode & 0o777, 0o700)
        self.assertFalse((self.root / "rt").exists())
        asked = self.call("env", "printenv", "XDG_RUNTIME_DIR")
        self.assertEqual(asked.stdout, f"{runtime}\n", asked.stderr)
        require_user_manager(self)
        # Known by its runtime directory alone, as it has another HOME.
        peer = subprocess.Popen(["sleep", HELPER_LIFETIME], env={"XDG_RUNTIME_DIR": str(runtime)})
        self.addCleanup(peer.kill)
        reaper = threading.Thread(target=peer.wait)
        reaper.start()
        result = self.call("cleanup")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        reaper.join(HANG_GUARD)
        self.assertIsNotNone(peer.returncode)
        self.assertFalse(runtime.exists())
        self.assertFalse(self.root.exists())
        self.root.mkdir()  # for the test's own cleanup

    def test_an_existing_rehearsal_gains_the_shared_fixture_marker(self):
        self.assertEqual(self.call("init").returncode, 0)
        marker = self.root / ".cagents-fixture-root"
        marker.unlink()
        result = self.call("env", "test", "-f", str(marker))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(marker.is_file())

    def test_reinitializing_refuses_a_curl_wrapper_linked_outside_the_fixture(self):
        self.assertEqual(self.call("init").returncode, 0)
        with tempfile.TemporaryDirectory(prefix="rehearsal-account-", dir="/var/tmp") as outside:
            account = Path(outside) / "account.json"
            account.write_text("invented account")
            curl = self.root / "bin/curl"
            curl.unlink()
            curl.symlink_to(account)
            result = self.call("init")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("fixture-home: refusing", result.stderr)
            self.assertEqual(account.read_text(), "invented account")

    def feed(self, version="2.0.0"):
        """A file feed serving VERSION's archive, as scripts/release feed lays it out."""
        # `ROOT/feed` is where the harness records the feed it serves.
        feed = self.root / "releases"
        (feed / "latest/download").mkdir(parents=True)
        (feed / "latest/download/release-metadata.json").write_text('{"version":"%s"}' % version)
        release = feed / f"download/v{version}"
        release.mkdir(parents=True)
        name = f"cagents-{version}-x86_64-unknown-linux-gnu.tar.gz"
        (release / name).write_bytes(b"archive")
        (release / "SHA256SUMS").write_text(f"{'0' * 64}  {name}\n{'1' * 64}  install.sh\n")
        self.assertEqual(self.call("feed", str(feed)).returncode, 0)
        return feed, name

    def test_feed_refuses_a_release_whose_checksums_omit_the_installer(self):
        self.assertEqual(self.call("init").returncode, 0)
        feed, _ = self.feed()
        sums = feed / "download/v2.0.0/SHA256SUMS"
        sums.write_text(sums.read_text().splitlines()[0] + "\n")
        refused = self.call("feed", str(feed))
        self.assertEqual(refused.returncode, 2)
        self.assertIn("does not cover install.sh", refused.stderr)
        # Only the release the feed offers matters; an older archive-only one is fine.
        (feed / "latest/download/release-metadata.json").write_text('{"version":"3.0.0"}')
        (feed / "download/v3.0.0").mkdir()
        refused = self.call("feed", str(feed))
        self.assertEqual(refused.returncode, 2)
        self.assertIn("latest release 3.0.0 has no SHA256SUMS", refused.stderr)
        (feed / "download/v3.0.0/SHA256SUMS").write_text(f"{'1' * 64}  install.sh\n")
        self.assertEqual(self.call("feed", str(feed)).returncode, 0)

    def test_feed_offers_the_generation_2_release_over_the_bridge_release(self):
        self.assertEqual(self.call("init").returncode, 0)
        feed, _ = self.feed("0.2.4")
        # After 0.2.4 the old name keeps 0.2.4's metadata for 0.2.3; the
        # release the feed offers is the one release-metadata-2.json names.
        (feed / "latest/download/release-metadata-2.json").write_text('{"version":"0.2.5"}')
        (feed / "download/v0.2.5").mkdir()
        refused = self.call("feed", str(feed))
        self.assertEqual(refused.returncode, 2)
        self.assertIn("latest release 0.2.5 has no SHA256SUMS", refused.stderr)

    def test_feed_answers_a_published_builds_github_requests_from_the_feed(self):
        self.assertEqual(self.call("init").returncode, 0)
        feed, name = self.feed()
        curl = self.root / "bin/curl"
        github = "https://github.com/CarsonBurke/cagents/releases"
        # The exact request a published build's updater makes.
        published = ["--disable", "--silent", "--fail", "--location", "--max-redirs", "10",
                     "--proto", "=https", "--proto-redir", "=https", "--connect-timeout", "30",
                     "--user-agent", "cagents-updater", "--max-filesize", "1000", "--"]
        fetched = subprocess.run([curl, *published, f"{github}/latest/download/release-metadata.json"],
                                 capture_output=True, text=True, timeout=HANG_GUARD)
        self.assertEqual((fetched.returncode, fetched.stdout), (0, '{"version":"2.0.0"}'), fetched.stderr)
        fetched = subprocess.run([curl, *published, f"{github}/download/v2.0.0/{name}"],
                                 capture_output=True, timeout=HANG_GUARD)
        self.assertEqual((fetched.returncode, fetched.stdout), (0, b"archive"))
        # A missing asset reads as GitHub's 404, which the updater treats as absent.
        missing = subprocess.run([curl, *published, f"{github}/download/v9.0.0/{name}"],
                                 capture_output=True, timeout=HANG_GUARD)
        self.assertEqual(missing.returncode, 22)
        local = [argument if argument != "=https" else "=file" for argument in published]
        fetched = subprocess.run([curl, *local, f"file://{feed}/download/v2.0.0/{name}"],
                                 capture_output=True, timeout=HANG_GUARD)
        self.assertEqual((fetched.returncode, fetched.stdout), (0, b"archive"))
        for url in ("https://github.com/someone/else/releases/x", "https://example.com/x",
                    f"{github}/download/../../etc/passwd", "file:///etc/passwd",
                    # curl decodes these in a file path, which would leave the feed.
                    f"{github}/download/%2e%2e/%2e%2e/etc/passwd", f"file://{feed}/%2e%2e/x",
                    f"{github}/download/v2.0.0/{name}?x=1", f"{github}/download/v2.0.0/{name}#x"):
            with self.subTest(url=url):
                refused = subprocess.run([curl, *published, url], capture_output=True, text=True,
                                         timeout=HANG_GUARD)
                self.assertEqual(refused.returncode, 7, refused.stderr)

    def test_a_proxy_and_its_certificates_last_until_another_feed_is_named(self):
        self.assertEqual(self.call("init").returncode, 0)
        feed, _ = self.feed()
        web = self.root / "web"
        self.assertEqual(self.call("feed", str(feed), "http://127.0.0.1:9").returncode, 2)
        self.assertFalse(web.exists())
        for *other, name in ((str(feed), "a directory alone"), ("--github", "GitHub itself")):
            with self.subTest(then=name):
                self.assertEqual(self.call("feed", str(feed), "http://127.0.0.1:9", "/certificates.pem").returncode, 0)
                self.assertEqual(web.read_text(), "http://127.0.0.1:9\n/certificates.pem\n")
                self.assertEqual(self.call("feed", *other).returncode, 0)
                self.assertFalse(web.exists())

    def test_an_https_only_feed_keeps_the_proxy_without_the_local_override(self):
        self.assertEqual(self.call("init").returncode, 0)
        feed, _ = self.feed()
        proxy, cert = "http://127.0.0.1:9", "/certificates.pem"
        self.assertEqual(self.call("feed", "--https-only", feed).returncode, 2)
        self.assertTrue((self.root / "feed").is_file())
        result = self.call("feed", "--https-only", feed, proxy, cert)
        self.assertEqual(result.returncode, 0, result.stderr)
        environment = self.call("env", "/usr/bin/env").stdout.splitlines()
        self.assertIn(f"HTTPS_PROXY={proxy}", environment)
        self.assertIn(f"SSL_CERT_FILE={cert}", environment)
        self.assertFalse(any(line.startswith("CAGENTS_UPDATE_FEED=") for line in environment))
        self.assertEqual(self.call("feed", feed).returncode, 0)
        self.assertIn(f"CAGENTS_UPDATE_FEED=file://{feed}", self.call("env", "/usr/bin/env").stdout.splitlines())

    def test_an_update_runs_the_installed_builds_upgrade_to_the_feeds_release(self):
        self.assertEqual(self.call("init").returncode, 0)
        prefix = self.root / "home/.local/share/cagents-install"
        cli = prefix / "versions/1.0.0/bin/cagents"
        cli.parent.mkdir(parents=True)
        cli.write_text('#!/bin/sh\nprintf "%s\\n" "$*" >"$CAGENTS_REHEARSAL_ROOT/logs/upgrade-argv"\n')
        cli.chmod(0o755)
        (prefix / "current").symlink_to("versions/1.0.0")
        (self.root / "home/.local/bin/cagents").symlink_to(prefix / "current/bin/cagents")
        archives = self.root / "archives"
        archives.mkdir()
        refused = self.call("update", str(archives), "2.0.0")
        self.assertEqual(refused.returncode, 2)
        self.assertIn("run feed DIR first", refused.stderr)
        feed, name = self.feed()
        (archives / name).write_bytes(b"another archive")
        refused = self.call("update", str(archives), "2.0.0")
        self.assertEqual(refused.returncode, 2)
        self.assertIn("serves a different", refused.stderr)
        (archives / name).write_bytes(b"archive")
        refused = self.call("update", str(archives), "2.0.0", "--version", "3.0.0")
        self.assertEqual(refused.returncode, 2, refused.stderr)
        self.assertIn("already selects VERSION", refused.stderr)
        (prefix / "versions/2.0.0").symlink_to("missing")
        refused = self.call("update", str(archives), "2.0.0")
        self.assertEqual(refused.returncode, 2)
        self.assertIn("the update installs it", refused.stderr)
        (prefix / "versions/2.0.0").unlink()
        result = self.call("update", str(archives), "2.0.0", "--yes")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual((self.root / "logs/upgrade-argv").read_text(), "daemon upgrade --version 2.0.0 --yes\n")
        self.assertFalse((prefix / "versions/2.0.0").exists(), "the harness installs nothing itself")

    @unittest.skipIf(sys.platform == "darwin", "a Mac records no core dumps with systemd")
    def test_a_program_that_crashed_is_named(self):
        self.assertEqual(self.call("init").returncode, 0)
        began = int((self.root / "began").stat().st_mtime)
        self.assertEqual(self.call("init").returncode, 0)
        self.assertEqual(int((self.root / "began").stat().st_mtime), began, "a second init forgets no crash")
        tools = self.root / "tools"
        tools.mkdir()
        installed = f"{self.root}/home/.local/share/cagents-install/versions/0.2.26/bin/cagents-ui"
        dumps = [{"time": 1798828528000000, "pid": 41, "sig": 11, "corefile": "present", "exe": installed},
                 {"time": 1798828529000000, "pid": 42, "sig": 6, "exe": installed + " (deleted)"},
                 {"time": 1798828530000000, "pid": 43, "sig": 11, "exe": f"{self.root}2" + installed},
                 {"time": 1798828531000000, "pid": 44, "sig": 11, "exe": None}]
        env = {**os.environ, "PATH": f"{tools}:{os.environ['PATH']}", "TZ": "UTC"}
        # One recording of a crash failed once, and is listed from then on.
        for name, body in (("systemctl", "case \"$*\" in *--state=*active*) ;; "
                            "*systemd-coredump@*) echo systemd-coredump@0-7-0.service loaded failed failed ;; esac"),
                           ("coredumpctl", f"printf '%s\\n' \"$*\" >{tools}/asked; cat {tools}/dumps")):
            (tools / name).write_text(f"#!/bin/sh\n{body}\n")
            (tools / name).chmod(0o755)
        for command in (("status",), ("desktop", "stop")):
            with self.subTest(command=command):
                (tools / "dumps").write_text(json.dumps(dumps))
                asked = time.monotonic()
                result = self.call(*command, env=env)
                self.assertLess(time.monotonic() - asked, 9, "nothing is still being recorded")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual([line for line in result.stdout.splitlines() if "crash" in line], [
                    "crashed: cagents-ui of 0.2.26 ended with SIGSEGV at 18:35:28; see `coredumpctl info 41`",
                    "crashed: cagents-ui of 0.2.26 ended with SIGABRT at 18:35:29; see `coredumpctl info 42`"])
                self.assertIn(f"--since @{began} ", (tools / "asked").read_text())
                (tools / "dumps").write_text("No coredumps found.\n")
                result = self.call(*command, env=env)
                self.assertEqual((result.returncode, result.stderr), (0, ""))
                self.assertNotIn("crashed", result.stdout)

    def test_desktop_waiting_for_lock_exits_on_stop_without_starting_compositor(self):
        self.assertEqual(self.call("init").returncode, 0)
        desktop = self.root / "desktop"
        desktop.mkdir()
        with (self.root / "native.lock").open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            with (self.root / "waiter.log").open("w") as output:
                peer = subprocess.Popen([str(SCRIPT), "--root", str(self.root), "__desktop", "60"],
                                        # The only slot: with another free, the desktop would take that.
                                        env={**os.environ, "CAGENTS_EVIDENCE_NATIVE_LOCK": str(self.root / "native.lock"),
                                             "CAGENTS_EVIDENCE_NATIVE_SLOTS": "1"},
                                        stdout=output, stderr=subprocess.STDOUT, start_new_session=True)
                try:
                    deadline = time.monotonic()+HANG_GUARD
                    while "waiting for the native lock" not in (self.root / "waiter.log").read_text():
                        self.assertIsNone(peer.poll())
                        self.assertLess(time.monotonic(), deadline)
                        time.sleep(.05)
                    (desktop / "stop").touch()
                    self.assertEqual(peer.wait(timeout=HANG_GUARD), 0)
                    self.assertFalse((self.root / "logs/kwin.log").exists())
                finally:
                    if peer.poll() is None:
                        os.killpg(peer.pid, signal.SIGKILL)
                        peer.wait()

    def test_stop_reports_surviving_attributed_scope_without_stopping_other_members(self):
        require_user_manager(self)
        self.assertEqual(self.call("init").returncode, 0)
        unit = self.root.name+".scope"
        # The wrapper and second child retain the real environment. Only the
        # first child's HOME attributes this scope to the private root.
        body = (f'env HOME="$1/home" sleep {HELPER_LIFETIME} & echo $! >"$1/private.pid"; '
                f'sleep {HELPER_LIFETIME} & echo $! >"$1/unrelated.pid"; wait')
        peer = subprocess.Popen(["systemd-run", "--user", "--scope", "--unit="+unit,
                                 "bash", "-c", body, "bash", str(self.root)],
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                                start_new_session=True)
        try:
            deadline = time.monotonic()+HANG_GUARD
            while not (self.root / "unrelated.pid").exists():
                if peer.poll() is not None:
                    self.fail("scope fixture failed: "+peer.communicate()[1])
                self.assertLess(time.monotonic(), deadline)
                time.sleep(.05)
            unrelated = int((self.root / "unrelated.pid").read_text())
            result = self.call("stop")
            self.assertNotEqual(result.returncode, 0, result.stdout+result.stderr)
            self.assertIn("attributed scopes still running:\n"+unit, result.stderr)
            os.kill(unrelated, 0)
        finally:
            # This test created the whole group, unlike stop's attributed PID
            # cleanup. End it here even when an assertion failed.
            try:
                os.killpg(peer.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            peer.communicate(timeout=HANG_GUARD)

    def test_drive_and_app_receive_only_their_private_environments(self):
        self.assertEqual(self.call("init").returncode, 0)
        desktop = self.root / "desktop"
        (desktop / "home").mkdir(parents=True)
        (desktop / "pid").write_text(str(os.getpid()))
        (desktop / "ready").touch()
        (desktop / "env").write_text("WAYLAND_DISPLAY=fixture-wayland\n"
                                     "DBUS_SESSION_BUS_ADDRESS=unix:path=/fixture\n"
                                     f"XDG_RUNTIME_DIR={desktop}/rt\n"
                                     "PRIVATE_SECRET=must-not-pass\n")
        (desktop / "app-env").write_text("WAYLAND_DISPLAY='nested-wayland'\n"
                                         f"NIRI_SOCKET='{desktop}/rt/niri.sock'\n"
                                         "DBUS_SESSION_BUS_ADDRESS=unix:path=/nested\n"
                                         "HOME=/real-home\nPATH=/real-bin\nCODEX_HOME=/real-provider\n"
                                         "/unexpected-command\n")
        tools = self.root / "caller-tools"
        tools.mkdir()
        harness = tools / "niri-harness"
        harness.write_text("#!/usr/bin/python3\nimport json,os\nprint(json.dumps(dict(os.environ)))\n")
        harness.chmod(0o755)
        caller = {**os.environ, "PATH": str(tools)+":"+os.environ["PATH"],
                  "PRIVATE_SECRET": "caller-secret", "CODEX_HOME": "/real-provider"}
        result = self.call("drive", "observe", env=caller)
        self.assertEqual(result.returncode, 0, result.stderr)
        environment = json.loads(result.stdout)
        result = self.call("app", "/usr/bin/python3", "-c", "import json,os; print(json.dumps(dict(os.environ)))",
                           env=caller)
        self.assertEqual(result.returncode, 0, result.stderr)
        app = json.loads(result.stdout)
        self.assertEqual(app["WAYLAND_DISPLAY"], str(desktop / "rt/nested-wayland"))
        self.assertEqual(app["NIRI_SOCKET"], str(desktop / "rt/niri.sock"))
        self.assertEqual(app["DBUS_SESSION_BUS_ADDRESS"], "unix:path=/nested")
        nested = (desktop / "app-env").read_text()
        (desktop / "app-env").write_text(nested.replace("path=/nested", f"path=/run/user/{os.getuid()}/bus"))
        refused = self.call("app", "/usr/bin/true", env=caller)
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("no bus of its own", refused.stderr)
        # Without one no control would have a name, which isn't the app's fault.
        for none in ("DBUS_SESSION_BUS_ADDRESS=", ""):
            (desktop / "app-env").write_text(re.sub("DBUS_SESSION_BUS_ADDRESS=.*", none, nested))
            refused = self.call("app", "/usr/bin/true", env=caller)
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("no bus of its own", refused.stderr)
        (desktop / "app-env").write_text(nested)
        self.assertEqual(app["HOME"], str(self.root / "home"))
        self.assertEqual(app["CODEX_HOME"], str(self.root / "home/.codex"))
        self.assertTrue(app["PATH"].startswith(str(self.root / "bin")+":"))
        self.assertNotIn("PRIVATE_SECRET", app)
        self.assertEqual(set(environment) - {"LC_CTYPE"},
                         {"HOME", "PATH", "LANG", "TERM", "WAYLAND_DISPLAY",
                          "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"})
        self.assertEqual(environment["HOME"], str(desktop / "home"))
        self.assertEqual(environment["PATH"], str(desktop / "tools")+":/usr/local/bin:/usr/bin:/bin")

    @unittest.skipIf(sys.platform == "darwin", "desktop is Linux-only")
    def test_desktop_limit_allows_up_to_2400_seconds(self):
        self.assertEqual(self.call("init").returncode, 0)
        desktop = self.root / "desktop"
        desktop.mkdir()
        (desktop / "pid").write_text(f"{os.getpid()}\n")
        rejected = self.call("desktop", "start", "--limit", "2401")
        self.assertEqual(rejected.returncode, 2)
        self.assertIn("at most 2400 seconds", rejected.stderr)
        accepted = self.call("desktop", "start", "--limit", "2400")
        self.assertEqual(accepted.returncode, 1)
        self.assertIn("desktop is already running", accepted.stderr)


class DarwinRehearsalShell(unittest.TestCase):
    def test_darwin_feed_install_stop_and_desktop_refusal(self):
        with tempfile.TemporaryDirectory(prefix="ru-mac-", dir="/var/tmp") as temporary:
            base = Path(temporary)
            fake_bin = base / "fake-bin"
            fake_bin.mkdir()
            uname = fake_bin / "uname"
            uname.write_text("#!/bin/sh\necho Darwin\n")
            uname.chmod(0o755)
            env = {k: v for k, v in os.environ.items() if k not in AUTHORITY}
            env["PATH"] = f"{fake_bin}:{env.get('PATH', '/usr/bin:/bin')}"
            env["CAGENTS_PYTHON"] = sys.executable
            root = base / "r"

            def run_rehearse(*args):
                return subprocess.run(
                    [str(SCRIPT), "--root", str(root), *args],
                    env=env, capture_output=True, text=True, timeout=HANG_GUARD,
                )

            for cmd in (("desktop", "start"), ("wm", "msg"), ("drive", "observe")):
                res = run_rehearse(*cmd)
                self.assertEqual(res.returncode, 2, res.stdout + res.stderr)
                self.assertIn("unsupported on macOS", res.stderr)

            res = run_rehearse("init")
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)

            feed = base / "feed"
            rel = feed / "download/v0.2.20"
            rel.mkdir(parents=True)
            (feed / "latest").mkdir()
            (feed / "latest/download").symlink_to("../download/v0.2.20")
            (rel / "release-metadata-2.json").write_text('{"version":"0.2.20"}\n')
            (rel / "cagents-0.2.20-aarch64-apple-darwin.tar.gz").write_bytes(b"archive")
            (rel / "SHA256SUMS-macos").write_text("0" * 64 + "  install-macos.sh\n")
            res = run_rehearse("feed", str(feed))
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)

            installer = rel / "install-macos.sh"
            probe = base / "install-env.txt"
            installer.write_text(
                f'printf "ARCHIVE=%s\\nCHECKSUMS=%s\\nREPO=%s\\nPATH=%s\\n" '
                f'"$CAGENTS_ARCHIVE" "$CAGENTS_CHECKSUMS" "${{CAGENTS_REPOSITORY:-}}" "$PATH" > "{probe}"\n'
            )
            installer.chmod(0o755)
            res = run_rehearse("install", str(rel), "0.2.20", str(installer))
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            recorded = dict(line.split("=", 1) for line in probe.read_text().splitlines())
            self.assertTrue(recorded["ARCHIVE"].endswith("cagents-0.2.20-aarch64-apple-darwin.tar.gz"))
            self.assertTrue(recorded["CHECKSUMS"].endswith("SHA256SUMS-macos"))
            self.assertEqual(recorded["REPO"], "CarsonBurke/cagents")
            self.assertIn("/opt/homebrew/bin", recorded["PATH"].split(":"))

            res = run_rehearse("stop")
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)


if __name__ == "__main__":
    unittest.main()
