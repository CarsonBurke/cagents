#!/usr/bin/env python3
"""Exercise the real smoke wrapper at its sandbox boundary; no host installs."""
import json
import fcntl
import importlib.util
import os
from pathlib import Path
import select
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest


ROOT = Path(__file__).resolve().parents[1]
BUILD = ROOT / "scripts/build-release-linux"
BUILD_CACHE = ROOT / "scripts/release-build-cache"
SMOKE = ROOT / "scripts/smoke-release-artifacts"
PREPARE = ROOT / "scripts/prepare-release-smoke-rootfs"
ENTRYPOINT = ROOT / "packaging/smoke-release-artifact"
_custody_spec = importlib.util.spec_from_file_location("fixture_custody", ROOT / "tests/fixture_custody.py")
fixture_custody = importlib.util.module_from_spec(_custody_spec)
_custody_spec.loader.exec_module(fixture_custody)
TMP_DIR = os.environ.get("TMPDIR", "/var/tmp")
VERSION = "1.2.3"
BUILD_CACHE_ID = (
    "cagents-local-release-v1 ubuntu-22.04.5 amd64 rust-1.93.0 zig-0.17.1 "
    "242cd8898b33ea806ef5f13b1076ed7c76f9f989d18384452f7166692438ff1a\n"
)
EARLIER_BUILD_CACHE_ID = BUILD_CACHE_ID.replace("zig-0.17.1", "zig-0.15.2")
SMOKE_CACHE_ID = (
    "cagents-release-smoke-v6 ubuntu-24.04.3 amd64 "
    "6bc2cde3930ad088b3bb46fa45279e96d25bc3810f209850ecbe4722711874f9\n"
)
# Bounds only a hang; a passing wait returns as soon as its event arrives.
HANG_GUARD = 60
ARTIFACTS = (
    f"cagents_{VERSION}_amd64.deb",
    f"cagents-{VERSION}-x86_64-unknown-linux-gnu.tar.gz",
    f"ceditor-{VERSION}-x86_64-unknown-linux-gnu.tar.gz",
)
APPIMAGE = f"cagents-{VERSION}-x86_64.AppImage"
APPIMAGE_ALIAS = "cagents-x86_64.AppImage"
EDITOR_ARTIFACTS = (*ARTIFACTS, APPIMAGE)
PAYLOAD_ARTIFACTS = (*ARTIFACTS[:2], APPIMAGE)


class SmokeBoundary(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="cagents-smoke-contract-", dir=TMP_DIR)
        self.addCleanup(self.temp.cleanup)
        self.directory = Path(self.temp.name)
        self.bin = self.directory / "bin"
        self.bin.mkdir()
        self.calls = self.directory / "calls.jsonl"
        self.network_calls = self.directory / "network-called"
        boundary = self.bin / "bwrap"
        boundary.write_text(
            "#!/usr/bin/env python3\n"
            "import json,os,pathlib,sys\n"
            "p=pathlib.Path(os.environ['SMOKE_CONTRACT_CALLS'])\n"
            "with p.open('a') as output: output.write(json.dumps(sys.argv[1:])+'\\n')\n"
            "if os.environ.get('SMOKE_CONTRACT_HANG'):\n"
            "    pathlib.Path(os.environ['SMOKE_CONTRACT_HANG'], str(os.getpid())).touch()\n"
            "    import time; time.sleep(600)\n"
            "artifact=sys.argv[-2]\n"
            "bundled=sys.argv[sys.argv.index('CAGENTS_SMOKE_BUNDLED_EDITOR')+1]=='1'\n"
            "scratch=next(sys.argv[i + 1] for i, arg in enumerate(sys.argv)\n"
            "             if arg=='--bind' and sys.argv[i + 2]=='/tmp')\n"
            f"has_editor=artifact=={ARTIFACTS[2]!r} or bundled and artifact in {EDITOR_ARTIFACTS!r}\n"
            "if has_editor and artifact!=os.environ.get('SMOKE_CONTRACT_NO_DIGEST'):\n"
            "    letter='b' if artifact==os.environ.get('SMOKE_CONTRACT_OTHER_EDITOR') else 'a'\n"
            "    pathlib.Path(scratch, 'ceditor.sha256').write_text(letter*64+'\\n')\n"
            f"if artifact in {PAYLOAD_ARTIFACTS!r} and artifact!=os.environ.get('SMOKE_CONTRACT_NO_PAYLOAD'):\n"
            "    letter='a'\n"
            "    daemon='c' if artifact==os.environ.get('SMOKE_CONTRACT_OTHER_DAEMON') else letter\n"
            "    report=f'{letter * 64}  cagents\\n{letter * 64}  cagents-ui\\n{daemon * 64}  cagentsd\\n'\n"
            "    if os.environ.get('SMOKE_CONTRACT_NO_DICTATE') not in ('all', artifact):\n"
            "        helper='d' if artifact==os.environ.get('SMOKE_CONTRACT_OTHER_DICTATE') else letter\n"
            "        report+=f'{helper * 64}  cagents-dictate\\n'\n"
            "    browser=sys.argv[sys.argv.index('CAGENTS_SMOKE_BROWSER_HOST')+1]=='1'\n"
            "    if browser and letter=='a' and os.environ.get('SMOKE_CONTRACT_NO_BROWSER') != artifact:\n"
            "        host='e' if artifact==os.environ.get('SMOKE_CONTRACT_OTHER_BROWSER') else letter\n"
            "        report+=f'{host * 64}  browser/cagents-browser\\n'\n"
            "        if os.environ.get('SMOKE_CONTRACT_NO_LIBCEF') != artifact:\n"
            "            libcef='f' if artifact==os.environ.get('SMOKE_CONTRACT_OTHER_LIBCEF') else letter\n"
            "            report+=f'{libcef * 64}  browser/libcef.so\\n'\n"
            "    if artifact==os.environ.get('SMOKE_CONTRACT_BROWSER_FIRST'):\n"
            "        report=f'{letter * 64}  browser/cagents-browser\\n'+report\n"
            "    if artifact==os.environ.get('SMOKE_CONTRACT_BAD_PAYLOAD'):\n"
            "        report=report.replace('cagentsd\\n', 'cagents-ui\\n')\n"
            "    pathlib.Path(scratch, 'payload.sha256').write_text(report)\n"
            "sys.exit(17 if artifact==os.environ.get('SMOKE_CONTRACT_FAIL_ARTIFACT') else 0)\n"
        )
        boundary.chmod(0o755)
        downloader = self.bin / "curl"
        downloader.write_text('#!/bin/sh\nprintf "unexpected network\\n" > "$SMOKE_CONTRACT_NETWORK"\nexit 99\n')
        downloader.chmod(0o755)
        self.base = self.directory / "rootfs"
        (self.base / "usr/bin").mkdir(parents=True)
        for name in ("dpkg", "jq"):
            executable = self.base / "usr/bin" / name
            executable.write_text("#!/bin/sh\nexit 0\n")
            executable.chmod(0o755)
        (self.base / "etc").mkdir()
        (self.base / "etc/os-release").write_text('ID=ubuntu\nVERSION_ID="24.04"\n')
        (self.base / "base-sentinel").write_text("untouched\n")
        self.dist = self.directory / "dist"
        self.dist.mkdir()
        for artifact in ARTIFACTS:
            (self.dist / artifact).write_text("boundary fixture only\n")
        self.work = self.directory / "work"
        self.work.mkdir()
        self.notes = self.directory / "notes.md"
        self.notes.write_text("Fixture release notes\n")
        self.environment = os.environ.copy()
        self.environment.update(
            PATH=f"{self.bin}:{os.environ['PATH']}",
            SMOKE_CONTRACT_CALLS=str(self.calls),
            SMOKE_CONTRACT_NETWORK=str(self.network_calls),
            CAGENTS_SMOKE_WORK_DIR=str(self.work),
            # These must never become sandbox --setenv values or host mounts.
            CAGENTS_AGENT_CAPABILITY="not-for-the-artifact",
            GITHUB_TOKEN="not-for-the-artifact",
            SSH_AUTH_SOCK=str(self.directory / "host-agent.sock"),
        )

    def invoke(self, script=SMOKE, arguments=None, **environment):
        if arguments is None:
            arguments = ["--dist", str(self.dist), "--version", VERSION, "--rootfs", str(self.base)]
        return subprocess.run(
            [str(script), *arguments], env=self.environment | environment,
            capture_output=True, text=True, timeout=HANG_GUARD,
        )

    def recorded(self):
        return [json.loads(line) for line in self.calls.read_text().splitlines()] if self.calls.exists() else []

    def assert_clean(self):
        self.assertEqual(list(self.work.iterdir()), [])
        self.assertEqual((self.base / "base-sentinel").read_text(), "untouched\n")
        self.assertFalse(self.network_calls.exists())

    def test_appimage_requires_both_names_and_uses_private_nonroot_runtime(self):
        command = ["--dist", str(self.dist), "--version", VERSION, "--rootfs", str(self.base), "--appimage"]
        missing = self.invoke(arguments=command)
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn(APPIMAGE, missing.stderr)
        self.assertEqual(self.recorded(), [])
        (self.dist / APPIMAGE).write_text("boundary fixture only\n")
        missing_alias = self.invoke(arguments=command)
        self.assertNotEqual(missing_alias.returncode, 0)
        self.assertIn(APPIMAGE_ALIAS, missing_alias.stderr)
        self.assertEqual(self.recorded(), [])
        (self.dist / APPIMAGE_ALIAS).hardlink_to(self.dist / APPIMAGE)
        result = self.invoke(arguments=command)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn(f"Artifact smoke passed: {APPIMAGE}", result.stdout)
        by_name = {arguments[-2]: arguments for arguments in self.recorded()}
        self.assertEqual(set(by_name), {*ARTIFACTS, APPIMAGE})
        arguments = by_name[APPIMAGE]
        self.assertEqual(arguments[arguments.index("--uid") + 1], str(os.getuid()))
        self.assertEqual(arguments[arguments.index("--gid") + 1], str(os.getgid()))
        self.assertIn("/home/smoke", arguments)
        self.assertIn("/run/fixture", arguments)
        self.assertIn("/etc/passwd", arguments)
        self.assertIn("/etc/group", arguments)
        self.assertIn("--unshare-all", arguments)
        self.assertIn("--clearenv", arguments)
        self.assert_clean()

    def test_appimage_alias_triggers_validation_even_without_appimage_flag(self):
        (self.dist / APPIMAGE_ALIAS).write_text("stable fixture\n")
        missing_image = self.invoke()
        self.assertNotEqual(missing_image.returncode, 0)
        self.assertIn(APPIMAGE, missing_image.stderr)
        (self.dist / APPIMAGE).write_text("different versioned fixture\n")
        mismatch = self.invoke()
        self.assertNotEqual(mismatch.returncode, 0)
        self.assertIn("AppImage alias differs", mismatch.stderr)
        self.assertEqual(self.recorded(), [])
        self.assert_clean()

    def test_an_interrupted_smoke_stops_every_run_before_removing_their_roots(self):
        running = self.directory / "running"
        running.mkdir()
        smoke = subprocess.Popen(
            [str(SMOKE), "--dist", str(self.dist), "--version", VERSION, "--rootfs", str(self.base)],
            env=self.environment | {"SMOKE_CONTRACT_HANG": str(running)},
            stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        deadline = time.monotonic() + HANG_GUARD
        while len(list(running.iterdir())) < len(ARTIFACTS):
            self.assertLess(time.monotonic(), deadline, "the smokes did not all start")
            time.sleep(0.05)
        smoke.send_signal(signal.SIGTERM)
        _, stderr = smoke.communicate(timeout=HANG_GUARD)
        self.assertNotEqual(smoke.returncode, 0, stderr)
        for pid in (int(path.name) for path in running.iterdir()):
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                continue
            self.fail(f"sandbox {pid} outlived the interrupted smoke")
        self.assert_clean()

    def test_each_artifact_gets_private_offline_namespace_and_read_only_inputs(self):
        result = self.invoke()
        self.assertEqual(result.returncode, 0, result.stderr)
        # The artifacts run at once, so their calls arrive in any order.
        calls = sorted(self.recorded(), key=lambda arguments: ARTIFACTS.index(arguments[-2]))
        self.assertEqual([arguments[-2] for arguments in calls], list(ARTIFACTS))
        for arguments, artifact in zip(calls, ARTIFACTS):
            for flag in ("--unshare-all", "--clearenv", "--die-with-parent", "--new-session"):
                self.assertIn(flag, arguments)
            self.assertEqual(arguments[arguments.index("--uid") + 1], "0")
            self.assertEqual(arguments[arguments.index("--cap-add") + 1], "CAP_SETFCAP")
            self.assertEqual(arguments[arguments.index("--gid") + 1], "0")
            binds = [(arguments[i], arguments[i + 1], arguments[i + 2])
                     for i, argument in enumerate(arguments) if argument in ("--bind", "--ro-bind")]
            self.assertEqual(len(binds), 4)
            writable, scratch, frozen_artifact, frozen_script = binds
            self.assertEqual(writable[0], "--bind")
            self.assertEqual(writable[2], "/")
            self.assertTrue(Path(writable[1]).is_relative_to(self.work))
            self.assertNotEqual(Path(writable[1]), self.base)
            self.assertEqual(scratch[0], "--bind")
            self.assertEqual(scratch[2], "/tmp")
            self.assertTrue(Path(scratch[1]).is_relative_to(self.work))
            self.assertNotEqual(Path(scratch[1]), Path(writable[1]))
            self.assertEqual(frozen_artifact, ("--ro-bind", str(self.dist / artifact), "/artifact"))
            self.assertEqual(frozen_script[0], "--ro-bind")
            self.assertTrue(Path(frozen_script[1]).is_relative_to(self.work))
            self.assertEqual(frozen_script[2], "/smoke")
            private = [arguments[i + 1] for i, argument in enumerate(arguments) if argument == "--tmpfs"]
            self.assertCountEqual(private, ["/run", "/root", "/home"])
            self.assertEqual(arguments[arguments.index("--proc") + 1], "/proc")
            forwarded = {arguments[i + 1]: arguments[i + 2]
                         for i, argument in enumerate(arguments) if argument == "--setenv"}
            self.assertNotIn("GITHUB_TOKEN", forwarded)
            self.assertNotIn("SSH_AUTH_SOCK", forwarded)
            self.assertNotIn("CAGENTS_AGENT_CAPABILITY", forwarded)
            self.assertEqual(forwarded["XDG_RUNTIME_DIR"], "/run/fixture")
            self.assertEqual(forwarded["CAGENTS_SMOKE_BUNDLED_EDITOR"], "1")
            self.assertEqual(arguments[-4:], ["/bin/bash", "/smoke", artifact, VERSION])
        self.assert_clean()

    def test_a_failed_artifact_fails_the_smoke_and_cleans_only_disposable_state(self):
        result = self.invoke(SMOKE_CONTRACT_FAIL_ARTIFACT=ARTIFACTS[1])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{ARTIFACTS[1]} failed (exit 17)", result.stderr)
        self.assertNotIn(f"Artifact smoke passed: {ARTIFACTS[1]}\n", result.stdout)
        for artifact in (*ARTIFACTS[:1], *ARTIFACTS[2:]):
            self.assertIn(f"Artifact smoke passed: {artifact}\n", result.stdout)
        self.assert_clean()

    def test_missing_and_symlink_artifacts_reject_before_any_execution(self):
        artifact = self.dist / ARTIFACTS[-1]
        artifact.unlink()
        result = self.invoke()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.recorded(), [])
        artifact.symlink_to(self.base / "base-sentinel")
        result = self.invoke()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.recorded(), [])
        self.assert_clean()

    def test_missing_editor_digest_fails_the_release_smoke(self):
        result = self.invoke(SMOKE_CONTRACT_NO_DIGEST=ARTIFACTS[1])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{ARTIFACTS[1]} produced no valid editor digest", result.stderr)
        self.assertNotIn(f"Artifact smoke passed: {ARTIFACTS[1]}\n", result.stdout)
        self.assert_clean()

    def test_missing_or_malformed_payload_digests_fail_the_release_smoke(self):
        artifact = ARTIFACTS[0]
        for fault in ("SMOKE_CONTRACT_NO_PAYLOAD", "SMOKE_CONTRACT_BAD_PAYLOAD"):
            with self.subTest(fault=fault):
                result = self.invoke(**{fault: artifact})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"{artifact} produced no valid payload digests", result.stderr)
                self.assertNotIn(f"Artifact smoke passed: {artifact}\n", result.stdout)
                self.assert_clean()

    def test_portable_and_debian_packages_must_ship_the_same_daemon(self):
        debian, portable = ARTIFACTS[0], ARTIFACTS[1]
        result = self.invoke(SMOKE_CONTRACT_OTHER_DAEMON=portable)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(f"{portable} ships different executable bytes from {debian}", result.stderr)
        self.assertNotIn(f"Artifact smoke passed: {portable}\n", result.stdout)
        self.assert_clean()

    def test_portable_and_debian_packages_must_agree_on_the_optional_dictation_helper(self):
        debian, portable = ARTIFACTS[0], ARTIFACTS[1]
        for fault in ("SMOKE_CONTRACT_OTHER_DICTATE", "SMOKE_CONTRACT_NO_DICTATE"):
            with self.subTest(fault=fault):
                result = self.invoke(**{fault: portable})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"{portable} ships different executable bytes from {debian}", result.stderr)
                self.assert_clean()

    def test_appimage_must_match_the_full_debian_payload(self):
        (self.dist / APPIMAGE).write_text("boundary fixture only\n")
        (self.dist / APPIMAGE_ALIAS).hardlink_to(self.dist / APPIMAGE)
        for fault in ("SMOKE_CONTRACT_OTHER_DAEMON", "SMOKE_CONTRACT_NO_DICTATE"):
            with self.subTest(fault=fault):
                result = self.invoke(**{fault: APPIMAGE})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"{APPIMAGE} ships different executable bytes from {ARTIFACTS[0]}", result.stderr)
                self.assertNotIn(f"Artifact smoke passed: {APPIMAGE}\n", result.stdout)
                self.assert_clean()

    def test_legacy_layout_smokes_all_artifacts_without_full_package_editor_digests(self):
        result = self.invoke(arguments=["--dist", str(self.dist), "--version", VERSION,
                                        "--rootfs", str(self.base), "--legacy-editor-layout"],
                             SMOKE_CONTRACT_NO_DICTATE="all")
        self.assertEqual(result.returncode, 0, result.stderr)
        for artifact in ARTIFACTS:
            self.assertIn(f"Artifact smoke passed: {artifact}\n", result.stdout)
        for arguments in self.recorded():
            self.assertEqual(arguments[arguments.index("CAGENTS_SMOKE_BUNDLED_EDITOR") + 1], "0")
        self.assert_clean()

    def test_full_packages_must_ship_the_same_browser_host(self):
        for fault in ("SMOKE_CONTRACT_OTHER_BROWSER", "SMOKE_CONTRACT_NO_BROWSER", "SMOKE_CONTRACT_OTHER_LIBCEF"):
            with self.subTest(fault=fault):
                result = self.invoke(**{fault: ARTIFACTS[1]})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"{ARTIFACTS[1]} ships different executable bytes from {ARTIFACTS[0]}",
                              result.stderr)
                self.assert_clean()
        for fault in ("SMOKE_CONTRACT_BROWSER_FIRST", "SMOKE_CONTRACT_NO_LIBCEF"):
            with self.subTest(fault=fault):
                result = self.invoke(**{fault: ARTIFACTS[0]})
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"{ARTIFACTS[0]} produced no valid payload digests", result.stderr)
                self.assert_clean()

    def test_releases_from_before_the_browser_host_smoke_without_it(self):
        result = self.invoke(arguments=["--dist", str(self.dist), "--version", VERSION,
                                        "--rootfs", str(self.base), "--without-browser-host"])
        self.assertEqual(result.returncode, 0, result.stderr)
        recorded = self.recorded()
        self.assertEqual(len(recorded), len(ARTIFACTS))
        for arguments in recorded:
            self.assertEqual(arguments[arguments.index("CAGENTS_SMOKE_BROWSER_HOST") + 1], "0")
        self.assert_clean()

    def test_same_version_editor_with_different_bytes_fails_the_release_smoke(self):
        (self.dist / APPIMAGE).write_text("boundary fixture only\n")
        (self.dist / APPIMAGE_ALIAS).hardlink_to(self.dist / APPIMAGE)
        for artifact in EDITOR_ARTIFACTS[1:]:
            with self.subTest(artifact=artifact):
                result = self.invoke(SMOKE_CONTRACT_OTHER_EDITOR=artifact)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(f"{artifact} ships different editor bytes from {ARTIFACTS[0]}", result.stderr)
                self.assertNotIn(f"Artifact smoke passed: {artifact}\n", result.stdout)
                self.assert_clean()

    def test_wrong_distribution_rootfs_rejects_before_execution(self):
        for release in ('ID=debian\nVERSION_ID="24.04"\n', 'ID=ubuntu\nVERSION_ID="22.04"\n'):
            with self.subTest(release=release):
                (self.base / "etc/os-release").write_text(release)
                self.assertNotEqual(self.invoke().returncode, 0)
                self.assertEqual(self.recorded(), [])
        self.assert_clean()

    def test_symlink_rootfs_rejects_before_execution(self):
        self.assertEqual(
            (self.base / "etc/os-release").read_text(),
            'ID=ubuntu\nVERSION_ID="24.04"\n',
        )
        link = self.directory / "rootfs-link"
        link.symlink_to(self.base)
        result = self.invoke(arguments=["--dist", str(self.dist), "--version", VERSION,
                                        "--rootfs", str(link)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(
            "missing rootfs; run scripts/prepare-release-smoke-rootfs or provide --rootfs",
            result.stderr,
        )
        self.assertEqual(self.recorded(), [])
        self.assert_clean()

    def test_preparation_refuses_unsafe_cache_before_network_or_namespace(self):
        cache = self.directory / "cache"
        cache.mkdir(mode=0o700)
        unexpected = cache / "unrelated"
        unexpected.write_text("preserve me\n")
        result = self.invoke(PREPARE, ["--cache", str(cache)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("unmarked nonempty", result.stderr)
        self.assertEqual(unexpected.read_text(), "preserve me\n")
        self.assertEqual(self.recorded(), [])
        unexpected.unlink()
        unrelated_lock = cache / ".lock"
        unrelated_lock.write_text("unrelated lock data\n")
        refused = self.invoke(PREPARE, ["--cache", str(cache)])
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("unmarked nonempty", refused.stderr)
        self.assertEqual(unrelated_lock.read_text(), "unrelated lock data\n")
        unrelated_lock.unlink()
        unrelated_lock.touch(mode=0o600)
        marker = cache / ".cagents-release-smoke-cache"
        marker.touch(mode=0o600)
        for name, contents in (("unrelated", b"keep"), (marker.name + ".pending", b"wrong identity")):
            with self.subTest(name=name):
                extra = cache / name
                extra.touch(mode=0o600)
                extra.write_bytes(contents)
                if name.endswith(".pending"):
                    with unrelated_lock.open("r+") as stream:
                        fcntl.flock(stream, fcntl.LOCK_EX)
                        blocked = self.invoke(PREPARE, ["--cache", str(cache)])
                        self.assertIn("another preparation owns this cache", blocked.stderr)
                refused = self.invoke(PREPARE, ["--cache", str(cache)])
                self.assertNotEqual(refused.returncode, 0)
                self.assertIn("unmarked nonempty", refused.stderr)
                self.assertEqual(extra.read_bytes(), contents)
                self.assertEqual(marker.read_bytes(), b"")
                extra.unlink()
        marker.unlink()
        unrelated_lock.unlink()
        for entry in (".lock", marker.name, marker.name + ".pending", "ubuntu-base.tar.gz"):
            with self.subTest(entry=entry):
                link = cache / entry
                link.symlink_to(self.base / "base-sentinel")
                self.assertNotEqual(self.invoke(PREPARE, ["--cache", str(cache)]).returncode, 0)
                self.assertEqual(self.recorded(), [])
                link.unlink()
        cache.chmod(0o755)
        self.assertNotEqual(self.invoke(PREPARE, ["--cache", str(cache)]).returncode, 0)
        self.assertEqual(self.recorded(), [])
        self.assertFalse(self.network_calls.exists())

    def test_preparation_recovers_interrupted_first_cache_publication(self):
        for leftover, contents in (
            (None, b""),
            (".cagents-release-smoke-cache", b""),
            (".cagents-release-smoke-cache.pending", SMOKE_CACHE_ID[:18].encode()),
        ):
            with self.subTest(leftover=leftover):
                cache = self.directory / (leftover or "lock-only")
                cache.mkdir(mode=0o700)
                lock = cache / ".lock"
                lock.touch(mode=0o600)
                marker = cache / ".cagents-release-smoke-cache"
                if leftover is not None:
                    pending = cache / leftover
                    pending.touch(mode=0o600)
                    pending.write_bytes(contents)
                self.network_calls.unlink(missing_ok=True)
                arguments = ["--cache", str(cache)]

                with lock.open("r+") as stream:
                    fcntl.flock(stream, fcntl.LOCK_EX)
                    blocked = self.invoke(PREPARE, arguments)
                    self.assertNotEqual(blocked.returncode, 0)
                    self.assertIn("another preparation owns this cache", blocked.stderr)
                    self.assertEqual(marker.exists(), leftover == marker.name)
                    self.assertFalse(self.network_calls.exists())

                resumed = self.invoke(PREPARE, arguments)
                # The offline downloader records entry to the next stage and stops.
                self.assertEqual(resumed.returncode, 99, resumed.stderr)
                self.assertEqual(marker.read_text(), SMOKE_CACHE_ID)
                self.assertFalse((cache / (marker.name + ".pending")).exists())
                self.assertEqual(self.network_calls.read_text(), "unexpected network\n")
                self.assertEqual(self.recorded(), [])

    def test_preparation_observes_a_writer_publishing_during_the_prelock_scan(self):
        cache = self.directory / "parallel-smoke-cache"
        cache.mkdir(mode=0o700)
        marker = cache / ".cagents-release-smoke-cache"
        hook = self.directory / "publish-before-cache-glob.bash"
        # Complete the existing writer at the deterministic pre-lock glob boundary.
        hook.write_text(
            'shopt() {\n'
            '  if [[ $* == "-s nullglob dotglob" && ! -e $FIXTURE_MARKER ]]; then\n'
            '    printf "%s\\n" "$FIXTURE_CACHE_ID" > "$FIXTURE_MARKER.pending"\n'
            '    mv -- "$FIXTURE_MARKER.pending" "$FIXTURE_MARKER"\n'
            '    mkdir -- "${FIXTURE_MARKER%/*}/rootfs"\n'
            '  fi\n'
            '  builtin shopt "$@"\n'
            '}\n'
        )
        with (cache / ".lock").open("w") as lock:
            os.fchmod(lock.fileno(), 0o600)
            fcntl.flock(lock, fcntl.LOCK_EX)
            blocked = self.invoke(
                PREPARE, ["--cache", str(cache)], BASH_ENV=str(hook),
                FIXTURE_MARKER=str(marker), FIXTURE_CACHE_ID=SMOKE_CACHE_ID.rstrip("\n"),
            )
        self.assertNotEqual(blocked.returncode, 0)
        self.assertIn("another preparation owns this cache", blocked.stderr)
        self.assertEqual(marker.read_text(), SMOKE_CACHE_ID)
        self.assertFalse(self.network_calls.exists())
        self.assertEqual(self.recorded(), [])

    def test_previous_runtime_cache_is_rejected_before_fetch_or_execution(self):
        cache = self.directory / "old-runtime-cache"
        cache.mkdir(mode=0o700)
        digest = "6bc2cde3930ad088b3bb46fa45279e96d25bc3810f209850ecbe4722711874f9"
        marker = cache / ".cagents-release-smoke-cache"
        old = f"cagents-release-smoke-v3 ubuntu-24.04.3 amd64 {digest}\n"
        marker.write_text(old)
        root = cache / "rootfs"
        root.mkdir()
        (root / "opt").mkdir()
        provision_marker = root / "opt/.cagents-release-smoke-provisioned-v3"
        provision_marker.write_text(old)
        sentinel = root / "existing-data"
        sentinel.write_text("preserve\n")
        result = self.invoke(PREPARE, ["--cache", str(cache)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cache marker does not match", result.stderr)
        self.assertFalse((cache / ".lock").exists())
        self.assertEqual(marker.read_text(), old)
        self.assertEqual(provision_marker.read_text(), old)
        self.assertEqual(sentinel.read_text(), "preserve\n")
        self.assertEqual(self.recorded(), [])
        self.assertFalse(self.network_calls.exists())

    def test_release_checks_runtime_cache_before_starting_the_build(self):
        smoke_cache = self.directory / "old-runtime-cache"
        smoke_cache.mkdir(mode=0o700)
        marker = smoke_cache / ".cagents-release-smoke-cache"
        marker.write_text(SMOKE_CACHE_ID.replace("v6", "v5", 1))
        build_cache = self.directory / "build-cache"
        output = self.directory / "release-output"

        result = self.invoke(
            BUILD, ["--ref", "HEAD", "--notes", str(self.notes), "--output", str(output)],
            CARGO_BUILD_JOBS="1",
            CAGENTS_RELEASE_CACHE=str(build_cache),
            CAGENTS_RELEASE_SMOKE_CACHE=str(smoke_cache),
        )

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cache marker does not match this runtime", result.stderr)
        self.assertFalse(self.network_calls.exists())
        self.assertEqual(self.recorded(), [])
        self.assertEqual(list(output.iterdir()), [])

    def build_cache(self):
        cache = self.directory / "build-cache"
        cache.mkdir(mode=0o700)
        (cache / ".cagents-release-cache").write_text(BUILD_CACHE_ID)
        self.environment.update(CAGENTS_RELEASE_CACHE=str(cache), CARGO_BUILD_JOBS="1")
        return cache

    def initialize_builder_cache(self, cache, *options, prelude=""):
        return subprocess.run(
            ["bash", "-c", r"""
                set -euo pipefail
                fail() { printf '%s\n' "$*" >&2; exit 1; }
                CACHE=$1
                CALLER_UID=$(id -u)
                source "$2"
                eval "$3"
                open_release_cache "${@:4}"
                if flock -n "$CACHE/.lock" true; then
                    fail 'builder cache lock was released during initialization'
                fi
            """, "builder-cache-fixture", str(cache), str(BUILD_CACHE), prelude, *options],
            env=self.environment, capture_output=True, text=True, timeout=HANG_GUARD,
        )

    def test_builder_cache_recovers_interrupted_identity_publication(self):
        for leftover, contents in (
            (None, b""),
            (".cagents-release-cache", b""),
            (".cagents-release-cache.pending", BUILD_CACHE_ID[:18].encode()),
        ):
            with self.subTest(leftover=leftover):
                cache = self.directory / (leftover or "builder-lock-only")
                cache.mkdir(mode=0o700)
                (cache / ".lock").touch(mode=0o600)
                if leftover is not None:
                    partial = cache / leftover
                    partial.touch(mode=0o600)
                    partial.write_bytes(contents)
                result = self.initialize_builder_cache(cache)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual((cache / ".cagents-release-cache").read_text(), BUILD_CACHE_ID)
                self.assertFalse((cache / ".cagents-release-cache.pending").exists())

    def earlier_builder_cache(self):
        """A cache another builder left, with what must and must not outlive it."""
        cache = self.directory / "earlier-builder-cache"
        (cache / "rootfs/usr").mkdir(parents=True)
        cache.chmod(0o700)
        for path in ("rootfs/usr/packaged", "cargo/registry", "target/object", "source/file", "source.git/HEAD",
                     "ghostty-vt/library", "cef/library", "ubuntu-base.tar.gz", "timings/report", "notes-of-mine"):
            (cache / path).parent.mkdir(exist_ok=True)
            (cache / path).write_text("earlier")
        (cache / "rootfs/usr").chmod(0o555)
        (cache / "run.ABC123").mkdir(mode=0o700)
        (cache / ".cagents-release-cache").write_text(EARLIER_BUILD_CACHE_ID)
        return cache

    def assert_renewed(self, cache):
        self.assertEqual({path.name for path in cache.iterdir()},
                         {".lock", ".cagents-release-cache", "timings", "notes-of-mine"})
        self.assertEqual((cache / ".cagents-release-cache").read_text(), BUILD_CACHE_ID)
        self.assertEqual((cache / "timings/report").read_text(), "earlier")

    def test_a_changed_builder_starts_a_fresh_cache_in_place_of_an_earlier_ones(self):
        cache = self.earlier_builder_cache()
        result = self.initialize_builder_cache(cache, "--renew")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("starting a fresh one", result.stderr)
        self.assert_renewed(cache)
        # The builder it is now for keeps what it caches.
        (cache / "target").mkdir()
        result = self.initialize_builder_cache(cache, "--renew")
        self.assertEqual((result.returncode, result.stderr), (0, ""))
        self.assertTrue((cache / "target").is_dir())

    def test_a_release_build_gets_past_an_earlier_builders_cache(self):
        cache = self.earlier_builder_cache()
        smoke_cache = self.directory / "wrong-smoke-cache"
        smoke_cache.mkdir(mode=0o700)
        (smoke_cache / ".cagents-release-smoke-cache").write_text("unexpected marker")
        result = self.invoke(
            BUILD, ["--ref", "HEAD", "--notes", str(self.notes), "--output", str(self.directory / "out")],
            CARGO_BUILD_JOBS="1", CAGENTS_RELEASE_CACHE=str(cache), CAGENTS_RELEASE_SMOKE_CACHE=str(smoke_cache))
        # It stops at the next check, of the runtime cache.
        self.assertIn("cache marker does not match this runtime", result.stderr)
        self.assertNotIn("cache marker does not match this builder", result.stderr)
        self.assertEqual((cache / ".cagents-release-cache").read_text(), BUILD_CACHE_ID)
        self.assertFalse((cache / "target/object").exists())

    def test_an_interrupted_renewal_is_finished_by_the_next_build(self):
        cache = self.earlier_builder_cache()
        stopped = self.initialize_builder_cache(
            cache, "--renew", prelude="""
                mv() {
                    [[ $3 == *.pending ]] || { command mv "$@"; return; }
                    printf partial > "$CACHE/.cagents-release-cache.pending"; exit 7
                }""")
        self.assertEqual(stopped.returncode, 7, stopped.stderr)
        self.assertEqual((cache / ".cagents-release-cache").read_text(), EARLIER_BUILD_CACHE_ID)
        result = self.initialize_builder_cache(cache, "--renew")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_renewed(cache)

    def test_an_earlier_builders_cache_is_not_renewed_while_in_use_or_unasked(self):
        cache = self.earlier_builder_cache()
        before = {path.name for path in cache.iterdir()}
        with (cache / ".lock").open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            result = self.initialize_builder_cache(cache, "--renew")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("another release build is using this cache", result.stderr)
        # The form that recovers a cache for its own, older builder.
        result = self.invoke(BUILD_CACHE, [str(cache)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cache marker does not match this builder", result.stderr)
        self.assertEqual({path.name for path in cache.iterdir()}, before | {".lock"})
        self.assertEqual((cache / ".cagents-release-cache").read_text(), EARLIER_BUILD_CACHE_ID)
        self.assertEqual((cache / "target/object").read_text(), "earlier")

    def test_a_renewal_keeps_release_notes_in_an_earlier_run_directory(self):
        cache = self.earlier_builder_cache()
        notes = cache / "run.ABC123/notes.md"
        notes.write_text("Mine\n")
        smoke_cache = self.directory / "wrong-smoke-cache"
        smoke_cache.mkdir(mode=0o700)
        (smoke_cache / ".cagents-release-smoke-cache").write_text("unexpected marker")
        result = self.invoke(
            BUILD, ["--ref", "HEAD", "--notes", str(notes), "--output", str(self.directory / "out")],
            CARGO_BUILD_JOBS="1", CAGENTS_RELEASE_CACHE=str(cache), CAGENTS_RELEASE_SMOKE_CACHE=str(smoke_cache))
        self.assertIn("cache marker does not match this runtime", result.stderr)
        self.assertEqual((cache / ".cagents-release-cache").read_text(), BUILD_CACHE_ID)
        self.assertTrue(notes.is_file(), "the renewal removed the notes it was given")

    def test_a_renewal_does_not_follow_a_symlinked_target(self):
        cache = self.earlier_builder_cache()
        outside = self.directory / "outside"
        (cache / "target").rename(outside)
        (cache / "target").symlink_to(outside)
        before = {path.name for path in cache.iterdir()}
        self.initialize_builder_cache(cache, "--renew")
        self.assertEqual({path.name for path in cache.iterdir()}, before | {".lock"}, "a refusal removed something")
        self.assertTrue((cache / "target").is_symlink())
        self.assertEqual((outside / "object").read_text(), "earlier")

    def test_a_renewal_whose_removal_fails_midway_is_finished_by_the_next_build(self):
        cache = self.earlier_builder_cache()
        # Without its permissions restored, the read-only directory cannot be emptied.
        failed = self.initialize_builder_cache(cache, "--renew", prelude="find() { return 1; }")
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("could not remove the other builder's", failed.stderr)
        # Its own builder, which goes by the marker, must not find half of an entry.
        self.assertFalse((cache / "rootfs").exists())
        self.assertTrue((cache / ".discarded-rootfs/usr/packaged").exists())
        self.assertEqual((cache / ".cagents-release-cache").read_text(), EARLIER_BUILD_CACHE_ID)
        # It may have built in the cache since.
        (cache / "rootfs").mkdir()
        result = self.initialize_builder_cache(cache, "--renew")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assert_renewed(cache)

    def test_a_foreign_owned_cache_is_not_renewed(self):
        # Creating another user's files takes root, so only their owner is faked.
        for name, owned in (("cache root", "$CACHE"), ("rootfs", "$CACHE/rootfs")):
            with self.subTest(name):
                cache = self.earlier_builder_cache()
                result = self.initialize_builder_cache(cache, "--renew", prelude=f"""
                    stat() {{
                        if [[ $2 == %u && ${{*: -1}} == "{owned}" ]]; then echo 4294967294
                        else command stat "$@"; fi
                    }}""")
                self.assertEqual((cache / "rootfs/usr/packaged").read_text(), "earlier")
                self.assertNotEqual(result.returncode, 0, "it opened a cache with another user's files")
                self.assertEqual((cache / ".cagents-release-cache").read_text(), EARLIER_BUILD_CACHE_ID)
                cache.rename(self.directory / f"checked {name}")

    def test_builder_cache_leaves_a_foreign_identity_untouched(self):
        cache = self.directory / "foreign-builder-cache"
        cache.mkdir(mode=0o700)
        marker = cache / ".cagents-release-cache"
        marker.write_bytes(b"unrecognized builder identity\n")
        for options in ((), ("--renew",)):
            result = self.initialize_builder_cache(cache, *options)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("cache marker does not match this builder", result.stderr)
            self.assertEqual(list(cache.iterdir()), [marker])
            self.assertEqual(marker.read_bytes(), b"unrecognized builder identity\n")

    def test_historical_builder_cache_recovery_finishes_a_pending_identity(self):
        cache = self.directory / "historical-builder-cache"
        cache.mkdir(mode=0o700)
        (cache / ".lock").touch(mode=0o600)
        pending = cache / ".cagents-release-cache.pending"
        pending.touch(mode=0o600)
        pending.write_text(BUILD_CACHE_ID[:18])
        result = self.invoke(BUILD_CACHE, [str(cache)])
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual((cache / ".cagents-release-cache").read_text(), BUILD_CACHE_ID)
        self.assertFalse(pending.exists())

    def test_release_source_cache_checks_out_only_the_requested_tree(self):
        cache = self.build_cache()
        source = self.directory / "repository"
        checkout = cache / "source"
        checkout.mkdir()
        source.mkdir()

        def git(*args):
            return subprocess.check_output(
                ["git", "-C", str(source), "-c", "user.name=fixture",
                 "-c", "user.email=fixture@example.invalid", *args],
                text=True, timeout=HANG_GUARD,
            ).strip()

        def materialize(repository, destination, commit, **environment):
            subprocess.run(
                ["bash", "-ec", 'source "$1"; CACHE=$2 checkout_release_source "$3" "$4"',
                 "checkout", str(ROOT / "scripts/release-build-cache"),
                 str(destination), str(repository), commit],
                env=os.environ | environment, check=True, timeout=HANG_GUARD,
            )

        git("init", "-q")
        (source / "unchanged").write_text("shared file\n")
        (source / "changed").write_text("before\n")
        git("add", ".")
        git("commit", "-qm", "first tree")
        before = git("rev-parse", "HEAD")
        (source / "changed").write_text("after\n")
        git("commit", "-qam", "second tree")
        after = git("rev-parse", "HEAD")

        materialize(source, cache, after)
        self.assertEqual((checkout / "changed").read_text(), "after\n")
        self.assertFalse((checkout / ".git").exists())
        exported_history = subprocess.check_output(
            ["git", "--git-dir", str(cache / "source.git"), "rev-list", "--count", "HEAD"],
            text=True, timeout=HANG_GUARD,
        )
        self.assertEqual(exported_history.strip(), "1")
        unchanged = checkout / "unchanged"
        unchanged_mtime = unchanged.stat().st_mtime_ns
        (checkout / "untracked").write_text("left by the build\n")

        # Git hooks can supply a temporary index with caller-owned staging.
        caller_index = self.directory / "caller-index"
        shutil.copyfile(source / ".git/index", caller_index)
        staged = caller_index.read_bytes()
        materialize(source, cache, before, GIT_INDEX_FILE=str(caller_index))
        self.assertEqual(caller_index.read_bytes(), staged, "export overwrote the caller's index")
        self.assertEqual((checkout / "changed").read_text(), "before\n")
        self.assertEqual(unchanged.stat().st_mtime_ns, unchanged_mtime)
        self.assertFalse((checkout / "untracked").exists())

        shallow = self.directory / "shallow"
        subprocess.run(
            ["git", "clone", "-q", "--depth=1", source.as_uri(), str(shallow)],
            check=True, timeout=HANG_GUARD,
        )
        shallow_cache = self.directory / "shallow-cache"
        (shallow_cache / "source").mkdir(parents=True)
        materialize(shallow, shallow_cache, after)
        self.assertEqual((shallow_cache / "source/changed").read_text(), "after\n")

    def test_release_rejects_shallow_history_for_automatic_notes(self):
        self.build_cache()
        git = self.bin / "git"
        system_git = shlex.quote(shutil.which("git"))
        git.write_text(
            '#!/bin/sh\n'
            'if [ "$3" = rev-parse ] && [ "$4" = --is-shallow-repository ]; then\n'
            '    printf "true\\n"\n'
            '    exit 0\n'
            'fi\n'
            f'exec {system_git} "$@"\n'
        )
        git.chmod(0o755)
        output = self.directory / "out"
        result = self.invoke(BUILD, ["--ref", "HEAD", "--output", str(output)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("automatic release notes need full history", result.stderr)
        self.assertFalse(output.exists())
        self.assertFalse(self.network_calls.exists())
        self.assertEqual(self.recorded(), [])

    def test_release_notes_are_written_or_refused_before_the_build(self):
        self.build_cache()
        repository = self.directory / "repository"
        for name in ("scripts/build-release-linux", "scripts/release-build-cache", "scripts/release-cache-identity",
                     "scripts/release-metadata", "src/terminal/ipc.rs"):
            (repository / name).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(ROOT / name, repository / name)
        for name in ("Cargo.lock", "scripts/package-linux.sh", "scripts/package-ceditor-linux.sh", "install.sh"):
            (repository / name).touch()

        def git(*arguments):
            subprocess.run(["git", "-C", str(repository), "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                            *arguments], check=True, capture_output=True, timeout=HANG_GUARD)

        git("init", "-q")
        for version in ("0.2.2", "0.2.3", "0.2.21", "0.2.22"):
            for package, manifest in (("cagents", "Cargo.toml"), ("cagents-ui", "crates/cagents-ui/Cargo.toml"),
                                      ("ceditor", "crates/ceditor/Cargo.toml")):
                (repository / manifest).parent.mkdir(parents=True, exist_ok=True)
                (repository / manifest).write_text(f'[package]\nname = "{package}"\nversion = "{version}"\n')
            git("add", "-A")
            git("commit", "-q", "-m", f"feat: what {version} brings")
            git("tag", "-a", f"v{version}", "-m", f"v{version}")
        # What is refused after the notes and before the build.
        output = self.directory / "full"
        output.mkdir()
        (output / "kept").touch()
        build = repository / "scripts/build-release-linux"
        for ref, notes, reason in (
            ("v0.2.3", (), "output directory must be empty"),
            ("v0.2.22", (), "cannot write the release notes of 0.2.22 (above); pass --notes FILE"),
            ("v0.2.22", ("--notes", str(self.notes)), "output directory must be empty"),
        ):
            with self.subTest(ref=ref, notes=notes):
                result = self.invoke(build, ["--ref", ref, "--output", str(output), *notes])
                self.assertEqual(result.returncode, 1)
                self.assertIn(reason, result.stderr)
        self.assertEqual(self.recorded(), [])
        self.assertFalse(self.network_calls.exists())

    def test_release_builder_refuses_a_source_with_a_submodule(self):
        self.build_cache()

        def git(*arguments):
            return subprocess.run(["git", "-C", str(ROOT), *arguments], env=self.environment, check=True,
                                  capture_output=True, text=True, timeout=HANG_GUARD).stdout.strip()

        head, objects = git("rev-parse", "HEAD"), git("rev-parse", "--path-format=absolute", "--git-path", "objects")
        # Everything written goes beside the checkout's own objects and index.
        written = self.directory / "objects"
        written.mkdir()
        self.environment |= {
            "GIT_OBJECT_DIRECTORY": str(written), "GIT_ALTERNATE_OBJECT_DIRECTORIES": objects,
            "GIT_INDEX_FILE": str(self.directory / "index"),
            "GIT_AUTHOR_NAME": "Test", "GIT_AUTHOR_EMAIL": "test@example.invalid",
            "GIT_COMMITTER_NAME": "Test", "GIT_COMMITTER_EMAIL": "test@example.invalid",
        }
        git("read-tree", head)
        git("update-index", "--add", "--cacheinfo", f"160000,{head},vendor/nested")
        source = git("commit-tree", git("write-tree"), "-p", head, "-m", "Add a submodule")
        output = self.directory / "out"
        result = self.invoke(BUILD, ["--ref", source, "--notes", str(self.notes), "--output", str(output)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("source ref contains submodules", result.stderr)
        self.assertFalse(output.exists())
        self.assertFalse(self.network_calls.exists())

    def test_release_builder_reclaims_only_recognized_scratch_in_its_marked_cache(self):
        cache = self.build_cache()
        abandoned = cache / "run.ABC123"
        (abandoned / "build-tmp").mkdir(parents=True, mode=0o700)
        (abandoned / "sccache-bin").mkdir(mode=0o700)
        abandoned.chmod(0o700)
        (abandoned / "build-tmp/link").symlink_to(self.base, target_is_directory=True)
        (cache / "run.DEF456").mkdir(mode=0o700)  # Interrupted just after mktemp.
        unrelated = cache / "run.GHI789"
        unrelated.mkdir(mode=0o700)
        (unrelated / ".unknown").write_text("unrelated")
        link = cache / "run.JKL012"
        link.symlink_to(self.base, target_is_directory=True)
        other = cache / "run.manual"
        other.write_text("user data")
        pinned = cache / "ubuntu-base.tar.gz"
        pinned.write_text("pinned archive")
        for directory in ("rootfs", "cargo", "target", "source", "source.git"):
            (cache / directory).mkdir()
        smoke_cache = self.directory / "wrong-smoke-cache"
        smoke_cache.mkdir(mode=0o700)
        (smoke_cache / ".cagents-release-smoke-cache").write_text("unexpected marker")
        self.environment["CAGENTS_RELEASE_SMOKE_CACHE"] = str(smoke_cache)
        published = self.directory / "published"
        published.mkdir()
        (published / "archive").write_text("verified asset")
        command = ["--ref", "HEAD", "--notes", str(self.notes), "--output", str(self.directory / "out")]

        with (cache / ".lock").open("w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            result = self.invoke(BUILD, command)
            self.assertIn("another release build", result.stderr)
            self.assertTrue(abandoned.is_dir())
        marker = cache / ".cagents-release-cache"
        marker.write_text("other cache format")
        self.assertIn("cache marker does not match this builder", self.invoke(BUILD, command).stderr)
        self.assertTrue(abandoned.is_dir())
        marker.write_text(BUILD_CACHE_ID)

        result = self.invoke(BUILD, command)

        self.assertIn("cache marker does not match this runtime", result.stderr)
        self.assertFalse(abandoned.exists())
        self.assertFalse((cache / "run.DEF456").exists())
        self.assertEqual((unrelated / ".unknown").read_text(), "unrelated")
        self.assertEqual(other.read_text(), "user data")
        self.assertTrue(link.is_symlink())
        self.assertEqual((self.base / "base-sentinel").read_text(), "untouched\n")
        self.assertEqual(pinned.read_text(), "pinned archive")
        for directory in ("rootfs", "cargo", "target", "source", "source.git"):
            self.assertTrue((cache / directory).is_dir())
        self.assertEqual((published / "archive").read_text(), "verified asset")
        self.assertFalse(self.network_calls.exists())

    def test_killed_build_group_keeps_cache_locked_while_sandbox_descendant_drains(self):
        self.addCleanup(fixture_custody.settle)
        cache = self.build_cache()
        (cache / "ubuntu-base.tar.gz").touch()
        (cache / "rootfs").mkdir()
        smoke_cache = self.directory / "smoke-cache"
        smoke_cache.mkdir(mode=0o700)
        marker = smoke_cache / ".cagents-release-smoke-cache"
        marker.write_text(SMOKE_CACHE_ID)
        (smoke_cache / "ubuntu-base.tar.gz").touch()
        (smoke_cache / "rootfs/opt").mkdir(parents=True)
        (smoke_cache / "rootfs/opt/.cagents-release-smoke-provisioned-v6").write_text(SMOKE_CACHE_ID)
        checksum = self.bin / "sha256sum"
        checksum.write_text("#!/bin/sh\ncat >/dev/null\n")
        checksum.chmod(0o755)
        # Simulate a sandbox child that leaves the launcher's session and
        # keeps using scratch after the launcher receives TERM. Neither
        # process inherits the cache lock from the supervisor.
        boundary = self.bin / "bwrap"
        boundary.write_text(f"#!{sys.executable}\n" + r"""
import fcntl
import os
from pathlib import Path
import signal
import sys

scratch = Path(next(sys.argv[i - 1] for i, arg in enumerate(sys.argv) if arg == "/tmp"))
if os.fork():
    signal.pause()
    sys.exit(1)
os.setsid()
assert not Path("/proc/self/fd/9").exists()
lock = open(scratch.parent.parent / ".lock", "rb")

def draining(*_):
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        assert (scratch / "live").is_file()
        print("locked through sandbox teardown", flush=True)
        sys.exit(0)
    print("cache unlocked before sandbox teardown", flush=True)
    sys.exit(1)

signal.signal(signal.SIGTERM, draining)
(scratch / "live").touch()
print("sandbox ready", flush=True)
signal.pause()
""")
        self.environment["CAGENTS_RELEASE_SMOKE_CACHE"] = str(smoke_cache)
        command = [str(BUILD), "--ref", "HEAD", "--notes", str(self.notes), "--output", str(self.directory / "out")]
        with subprocess.Popen(command, env=self.environment, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT, text=True, start_new_session=True) as builder:
            try:
                deadline = time.monotonic() + HANG_GUARD
                while not tuple(cache.glob("run.*/provision-tmp/live")):
                    self.assertIsNone(builder.poll(), "builder exited before the sandbox started")
                    self.assertLess(time.monotonic(), deadline, "sandbox did not start")
                    time.sleep(0.05)
                (scratch,) = cache.glob("run.*")
                os.killpg(builder.pid, signal.SIGKILL)
                output, _ = builder.communicate(timeout=HANG_GUARD)
            finally:
                if builder.poll() is None:
                    os.killpg(builder.pid, signal.SIGKILL)
        self.assertEqual(builder.returncode, -signal.SIGKILL, output)
        self.assertIn("locked through sandbox teardown", output)
        self.assertTrue(scratch.is_dir())
        marker.write_text("wrong smoke cache marker")

        result = self.invoke(BUILD, command[1:])

        self.assertIn("cache marker does not match this runtime", result.stderr)
        self.assertFalse(scratch.exists())
        self.assertEqual(list((self.directory / "out").iterdir()), [])

    def test_release_builder_validates_and_binds_optional_sccache(self):
        cache = self.build_cache()
        (cache / "ubuntu-base.tar.gz").touch()
        (cache / "rootfs/opt").mkdir(parents=True)
        (cache / "rootfs/opt/.cagents-release-provisioned-v8").write_text("provisioned\n")
        smoke_cache = self.directory / "smoke-cache"
        smoke_cache.mkdir(mode=0o700)
        (smoke_cache / ".cagents-release-smoke-cache").write_text(SMOKE_CACHE_ID)
        (smoke_cache / "ubuntu-base.tar.gz").touch()
        (smoke_cache / "rootfs/opt").mkdir(parents=True)
        (smoke_cache / "rootfs/opt/.cagents-release-smoke-provisioned-v6").write_text(SMOKE_CACHE_ID)
        checksum = self.bin / "sha256sum"
        checksum.write_text("#!/bin/sh\ncat >/dev/null\n")
        checksum.chmod(0o755)
        boundary = self.bin / "bwrap"
        boundary.write_text(
            "#!/usr/bin/env python3\n"
            "import json,os,pathlib,sys\n"
            "with pathlib.Path(os.environ['SMOKE_CONTRACT_CALLS']).open('a') as out:\n"
            "    out.write(json.dumps(sys.argv[1:])+'\\n')\n"
            "sys.exit(17)\n"
        )
        boundary.chmod(0o755)
        self.environment["CAGENTS_RELEASE_SMOKE_CACHE"] = str(smoke_cache)
        command = ["--ref", "HEAD", "--notes", str(self.notes), "--output", str(self.directory / "out")]

        sccache_bin = self.directory / "sccache"
        sccache_bin.write_text("#!/bin/sh\nexit 0\n")
        sccache_bin.chmod(0o755)
        sccache_dir = self.directory / "sccache-cache"
        bad_bin_link = self.directory / "sccache-link"
        bad_bin_link.symlink_to(sccache_bin)
        bad_dir_link = self.directory / "sccache-dir-link"
        bad_dir_link.symlink_to(self.directory)
        non_exec_bin = self.directory / "sccache-noexec"
        non_exec_bin.write_text("not executable\n")
        open_dir = self.directory / "sccache-open"
        open_dir.mkdir(mode=0o755)
        open_dir.chmod(0o755)

        invalid_cases = [
            ({"CAGENTS_RELEASE_SCCACHE_DIR": str(sccache_dir)}, "set both"),
            ({"CAGENTS_RELEASE_SCCACHE_BIN": str(sccache_bin)}, "set both"),
            ({"CAGENTS_RELEASE_SCCACHE_BIN": str(bad_bin_link), "CAGENTS_RELEASE_SCCACHE_DIR": str(sccache_dir)},
             "invalid CAGENTS_RELEASE_SCCACHE_BIN"),
            ({"CAGENTS_RELEASE_SCCACHE_BIN": str(non_exec_bin), "CAGENTS_RELEASE_SCCACHE_DIR": str(sccache_dir)},
             "invalid CAGENTS_RELEASE_SCCACHE_BIN"),
            ({"CAGENTS_RELEASE_SCCACHE_BIN": str(sccache_bin), "CAGENTS_RELEASE_SCCACHE_DIR": str(bad_dir_link)},
             "must not be a symlink"),
            ({"CAGENTS_RELEASE_SCCACHE_BIN": str(sccache_bin), "CAGENTS_RELEASE_SCCACHE_DIR": f"{bad_dir_link}/"},
             "must not be a symlink"),
            ({"CAGENTS_RELEASE_SCCACHE_BIN": str(sccache_bin), "CAGENTS_RELEASE_SCCACHE_DIR": str(open_dir)},
             "mode 0700"),
            ({"CAGENTS_RELEASE_SCCACHE_BIN": str(sccache_bin), "CAGENTS_RELEASE_SCCACHE_DIR": str(sccache_dir),
              "CAGENTS_RELEASE_SCCACHE_SIZE": "2GB"}, "invalid CAGENTS_RELEASE_SCCACHE_SIZE"),
            ({"CAGENTS_RELEASE_SCCACHE_BIN": str(sccache_bin), "CAGENTS_RELEASE_SCCACHE_DIR": str(sccache_dir),
              "CAGENTS_RELEASE_SCCACHE_SIZE": "0G"}, "invalid CAGENTS_RELEASE_SCCACHE_SIZE"),
        ]
        for extra_env, expected in invalid_cases:
            with self.subTest(extra_env=extra_env):
                result = self.invoke(BUILD, command, **extra_env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(expected, result.stderr)
                self.assertEqual(self.recorded(), [])

        # Symlink mount destination inside rootfs must also be rejected.
        (cache / "rootfs/sccache").symlink_to(self.directory)
        bad_mount = self.invoke(
            BUILD, command,
            CAGENTS_RELEASE_SCCACHE_BIN=str(sccache_bin),
            CAGENTS_RELEASE_SCCACHE_DIR=str(sccache_dir),
        )
        self.assertNotEqual(bad_mount.returncode, 0)
        self.assertIn("unsafe sccache mount point", bad_mount.stderr)
        self.assertEqual(self.recorded(), [])
        (cache / "rootfs/sccache").unlink()

        # Valid configuration binds /opt/sccache (read-only) and /sccache and configures UDS.
        result = self.invoke(
            BUILD, command,
            CAGENTS_RELEASE_SCCACHE_BIN=str(sccache_bin),
            CAGENTS_RELEASE_SCCACHE_DIR=str(sccache_dir),
            CAGENTS_RELEASE_SCCACHE_SIZE="2500M",
        )
        self.assertEqual(result.returncode, 17, result.stderr)
        (bwrap_args,) = self.recorded()
        binds = [(bwrap_args[i], bwrap_args[i + 1], bwrap_args[i + 2])
                 for i, arg in enumerate(bwrap_args) if arg in ("--bind", "--ro-bind")]
        self.assertIn(("--bind", str(sccache_dir.resolve()), "/sccache"), binds)
        opt_binds = [b for b in binds if b[2] == "/opt/sccache"]
        self.assertEqual(len(opt_binds), 1)
        self.assertEqual(opt_binds[0][0], "--ro-bind")
        forwarded = {bwrap_args[i + 1]: bwrap_args[i + 2]
                     for i, arg in enumerate(bwrap_args) if arg == "--setenv"}
        self.assertEqual(forwarded["RUSTC_WRAPPER"], "/opt/sccache/sccache")
        self.assertEqual(forwarded["SCCACHE_DIR"], "/sccache")
        self.assertEqual(forwarded["SCCACHE_CACHE_SIZE"], "2500M")
        self.assertEqual(forwarded["SCCACHE_IDLE_TIMEOUT"], "0")
        self.assertEqual(forwarded["SCCACHE_SERVER_UDS"], "/tmp/sccache.sock")

    def test_release_builder_validates_and_binds_sharded_modes_and_external_caches(self):
        cache = self.build_cache()
        (cache / "ubuntu-base.tar.gz").touch()
        (cache / "rootfs/opt").mkdir(parents=True)
        (cache / "rootfs/opt/.cagents-release-provisioned-v8").write_text("provisioned\n")
        smoke_cache = self.directory / "smoke-cache"
        smoke_cache.mkdir(mode=0o700)
        (smoke_cache / ".cagents-release-smoke-cache").write_text(SMOKE_CACHE_ID)
        (smoke_cache / "ubuntu-base.tar.gz").touch()
        (smoke_cache / "rootfs/opt").mkdir(parents=True)
        (smoke_cache / "rootfs/opt/.cagents-release-smoke-provisioned-v6").write_text(SMOKE_CACHE_ID)
        checksum = self.bin / "sha256sum"
        checksum.write_text("#!/bin/sh\ncat >/dev/null\n")
        checksum.chmod(0o755)
        boundary = self.bin / "bwrap"
        boundary.write_text(
            "#!/usr/bin/env python3\n"
            "import json,os,pathlib,sys\n"
            "with pathlib.Path(os.environ['SMOKE_CONTRACT_CALLS']).open('a') as out:\n"
            "    out.write(json.dumps(sys.argv[1:])+'\\n')\n"
            "sys.exit(17)\n"
        )
        boundary.chmod(0o755)
        self.environment["CAGENTS_RELEASE_SMOKE_CACHE"] = str(smoke_cache)

        shards_dir = self.directory / "shards"
        shards_dir.mkdir()
        shards_link = self.directory / "shards-link"
        shards_link.symlink_to(shards_dir)
        ghostty_dir = self.directory / "ghostty-cache"
        ghostty_dir.mkdir(mode=0o700)
        ghostty_open = self.directory / "ghostty-open"
        ghostty_open.mkdir(mode=0o755)
        ghostty_open.chmod(0o755)
        sherpa_dir = self.directory / "sherpa-cache"
        sherpa_dir.mkdir(mode=0o700)
        sherpa_link = self.directory / "sherpa-link"
        sherpa_link.symlink_to(sherpa_dir)
        timings_file = self.directory / "timings-file"
        timings_file.write_text("not a dir\n")
        overlap_out = self.directory / "overlap-out"
        overlap_out.mkdir()
        nested_cache_parent = self.directory / "cache-parent"
        nested_cache = nested_cache_parent / "cache"
        nested_cache.mkdir(parents=True, mode=0o700)
        nested_cache.chmod(0o700)
        (nested_cache / ".cagents-release-cache").write_text(
            (cache / ".cagents-release-cache").read_text()
        )
        cef_dir = self.directory / "cef-cache"
        cef_dir.mkdir(mode=0o700)
        cef_link = self.directory / "cef-link"
        cef_link.symlink_to(cef_dir)
        target_dir = self.directory / "warm-target"
        target_dir.mkdir(mode=0o700)
        target_link = self.directory / "target-link"
        target_link.symlink_to(target_dir)

        invalid = [
            (["--ref", "HEAD", "--output", str(self.directory / "o1"), "--build-shard", "bogus"], {},
             "unknown --build-shard"),
            (["--ref", "HEAD", "--output", str(self.directory / "o2"), "--build-shard", "core",
              "--assemble-shards", str(shards_dir)], {}, "mutually exclusive"),
            (["--ref", "HEAD", "--output", str(self.directory / "o3"), "--assemble-shards", f"{shards_link}/"], {},
             "invalid --assemble-shards"),
            (["--ref", "HEAD", "--output", str(self.directory / "o4"), "--build-shard", "core"],
             {"CAGENTS_RELEASE_GHOSTTY_CACHE_DIR": str(ghostty_open)}, "mode 0700"),
            (["--ref", "HEAD", "--output", str(self.directory / "o5"), "--build-shard", "core"],
             {"CAGENTS_RELEASE_SHERPA_CACHE_DIR": f"{sherpa_link}/"}, "must not be a symlink"),
            (["--timings-dir"], {}, "--timings-dir requires a value"),
            (["--ref", "HEAD", "--output", str(self.directory / "o6"), "--timings-dir", str(timings_file)], {},
             "invalid --timings-dir directory"),
            (["--ref", "HEAD", "--output", str(self.directory / "o7"), "--timings-dir", f"{shards_link}/"], {},
             "invalid --timings-dir directory"),
            (["--ref", "HEAD", "--output", str(self.directory / "o8"), "--timings-dir", "///"], {},
             "invalid --timings-dir directory"),
            (["--ref", "HEAD", "--output", str(self.directory / "o9"), "--assemble-shards", str(shards_dir),
              "--timings-dir", str(self.directory / "t9")], {},
             "--timings cannot be used with --assemble-shards"),
            (["--ref", "HEAD", "--output", str(overlap_out), "--build-shard", "core",
              "--timings-dir", str(overlap_out / "nested-timings")], {},
             "--timings-dir must not overlap --output"),
            (["--ref", "HEAD", "--output", str(self.directory / "o10"), "--build-shard", "core",
              "--timings-dir", str(cache / "nested-timings")], {},
             "--timings-dir must not overlap the cache"),
            (["--ref", "HEAD", "--output", str(self.directory / "o11"), "--build-shard", "core",
              "--timings-dir", str(cache)], {},
             "--timings-dir must not overlap the cache"),
            (["--ref", "HEAD", "--output", str(self.directory / "o12"), "--build-shard", "core",
              "--timings-dir", str(nested_cache_parent)],
             {"CAGENTS_RELEASE_CACHE": str(nested_cache)},
             "--timings-dir must not overlap the cache"),
            (["--ref", "HEAD", "--output", str(self.directory / "o13"), "--build-shard", "core",
              "--timings-dir", str(self.directory)], {},
             "--timings-dir must not overlap --output"),
            (["--ref", "HEAD", "--output", str(self.directory / "o14"), "--build-shard", "editor"],
             {"CAGENTS_RELEASE_CEF_CACHE_DIR": f"{cef_link}/"}, "must not be a symlink"),
            (["--ref", "HEAD", "--output", str(self.directory / "o15"), "--build-shard", "editor"],
             {"CAGENTS_RELEASE_CEF_CACHE_DIR": str(ghostty_open)}, "mode 0700"),
            (["--ref", "HEAD", "--output", str(self.directory / "o16"), "--build-shard", "core"],
             {"CAGENTS_RELEASE_TARGET_DIR": f"{target_link}/"}, "must not be a symlink"),
            (["--ref", "HEAD", "--output", str(self.directory / "o17"), "--build-shard", "core"],
             {"CAGENTS_RELEASE_TARGET_DIR": str(ghostty_open)}, "mode 0700"),
        ]
        for args, extra, expected in invalid:
            with self.subTest(args=args, extra=extra):
                result = self.invoke(BUILD, args, **extra)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(expected, result.stderr)
                self.assertEqual(self.recorded(), [])
        # Rejected nested timings dir must not pollute --output before rejection.
        self.assertEqual(list(overlap_out.iterdir()), [])
        self.assertFalse((cache / "nested-timings").exists())

        # --build-shard skips smoke runtime and binds external ghostty/sherpa caches + --timings-dir.
        timings_dir = self.directory / "cargo-timings"
        result = self.invoke(
            BUILD, ["--ref", "HEAD", "--output", str(self.directory / "shard-out"),
                    "--build-shard", "core", "--timings-dir", str(timings_dir)],
            CAGENTS_RELEASE_GHOSTTY_CACHE_DIR=str(ghostty_dir),
            CAGENTS_RELEASE_SHERPA_CACHE_DIR=str(sherpa_dir),
            CAGENTS_RELEASE_CEF_CACHE_DIR=str(cef_dir),
        )
        self.assertEqual(result.returncode, 17, result.stderr)
        (bwrap_args,) = self.recorded()
        self.assertEqual(bwrap_args[-2:], ["--build-shard", "core"])
        binds = [(bwrap_args[i], bwrap_args[i + 1], bwrap_args[i + 2])
                 for i, arg in enumerate(bwrap_args) if arg in ("--bind", "--ro-bind")]
        self.assertIn(("--bind", str(ghostty_dir.resolve()), "/ghostty-vt"), binds)
        self.assertIn(("--bind", str(sherpa_dir.resolve()), "/sherpa-onnx"), binds)
        self.assertIn(("--bind", str(timings_dir.resolve()), "/timings"), binds)
        self.assertTrue((cache / "rootfs/timings").is_dir())
        forwarded = {bwrap_args[i + 1]: bwrap_args[i + 2]
                     for i, arg in enumerate(bwrap_args) if arg == "--setenv"}
        self.assertEqual(forwarded["GHOSTTY_VT_CACHE_DIR"], "/ghostty-vt")
        self.assertEqual(forwarded["CAGENTS_SHERPA_ONNX_CACHE_DIR"], "/sherpa-onnx")
        self.assertEqual(forwarded["CAGENTS_RELEASE_CARGO_TIMINGS_DIR"], "/timings")
        # A source with scripts/cef-dist links and ships the CEF distribution
        # the caller keeps, or else the release cache's.
        self.assertIn(("--bind", str(cef_dir.resolve()), "/cef"), binds)
        self.assertEqual(forwarded["CEF_PATH"], "/cef")

        # --assemble-shards mounts shards read-only at /shards and passes --assemble-shards /shards.
        self.calls.unlink()
        assemble = self.invoke(
            BUILD, ["--ref", "HEAD", "--notes", str(self.notes),
                    "--output", str(self.directory / "assemble-out"),
                    "--assemble-shards", str(shards_dir)],
        )
        self.assertEqual(assemble.returncode, 17, assemble.stderr)
        (assemble_args,) = self.recorded()
        self.assertEqual(assemble_args[-2:], ["--assemble-shards", "/shards"])
        assemble_binds = [(assemble_args[i], assemble_args[i + 1], assemble_args[i + 2])
                          for i, arg in enumerate(assemble_args) if arg in ("--bind", "--ro-bind")]
        self.assertIn(("--ro-bind", str(shards_dir.resolve()), "/shards"), assemble_binds)
        self.assertIn(("--bind", str(cache / "cef"), "/cef"), assemble_binds)

        # CAGENTS_RELEASE_SOURCE_TIMES refuses symlinks and applies dated mtimes to $CACHE/source.
        times_file = self.directory / "warm.json"
        target_mtime = 1_700_000_000_123_456_789
        times_file.write_text(json.dumps({"format": 1, "files": {"Cargo.toml": ["id", target_mtime]}}))
        times_link = self.directory / "warm-link.json"
        times_link.symlink_to(times_file)
        bad_times = self.invoke(
            BUILD, ["--ref", "HEAD", "--output", str(self.directory / "bad-times-out"),
                    "--build-shard", "core"],
            CAGENTS_RELEASE_SOURCE_TIMES=str(times_link),
        )
        self.assertNotEqual(bad_times.returncode, 0)
        self.assertIn("invalid CAGENTS_RELEASE_SOURCE_TIMES", bad_times.stderr)
        dated = self.invoke(
            BUILD, ["--ref", "HEAD", "--output", str(self.directory / "dated-out"),
                    "--build-shard", "core"],
            CAGENTS_RELEASE_SOURCE_TIMES=str(times_file),
            CAGENTS_RELEASE_TARGET_DIR=str(target_dir),
        )
        self.assertEqual(dated.returncode, 17, dated.stderr)
        self.assertEqual((cache / "source/Cargo.toml").stat().st_mtime_ns, target_mtime)
        dated_binds = [(self.recorded()[-1][i], self.recorded()[-1][i + 1], self.recorded()[-1][i + 2])
                       for i, arg in enumerate(self.recorded()[-1]) if arg in ("--bind", "--ro-bind")]
        self.assertIn(("--bind", str(target_dir.resolve()), "/target"), dated_binds)

        # Failed dating discards any warm target artifacts so Cargo rebuilds cleanly.
        (target_dir / "stale-artifact").write_text("old")
        corrupt_times = self.directory / "corrupt-warm.json"
        corrupt_times.write_text("{not valid json")
        discarded = self.invoke(
            BUILD, ["--ref", "HEAD", "--output", str(self.directory / "discarded-out"),
                    "--build-shard", "core"],
            CAGENTS_RELEASE_SOURCE_TIMES=str(corrupt_times),
            CAGENTS_RELEASE_TARGET_DIR=str(target_dir),
        )
        self.assertEqual(discarded.returncode, 17, discarded.stderr)
        self.assertIn("discarding warm target", discarded.stderr)
        self.assertFalse((target_dir / "stale-artifact").exists())
        self.assertEqual(target_dir.stat().st_mode & 0o777, 0o700)

    def test_preparation_respects_existing_cache_lock_before_fetching(self):
        cache = self.directory / "locked-cache"
        cache.mkdir(mode=0o700)
        (cache / ".cagents-release-smoke-cache").write_text(SMOKE_CACHE_ID)
        running = cache / "prepare.ABC123"
        running.mkdir(mode=0o700)
        partial = running / "ubuntu-base.tar.gz"
        partial.write_text("partial download")
        with (cache / ".lock").open("w") as held:
            fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = self.invoke(PREPARE, ["--cache", str(cache)])
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("another preparation", result.stderr)
            self.assertEqual(partial.read_text(), "partial download")
        self.assertEqual(self.recorded(), [])
        self.assertFalse(self.network_calls.exists())

    def test_preparation_reclaims_only_abandoned_scratch_trees(self):
        cache = self.directory / "interrupted-cache"
        cache.mkdir(mode=0o700)
        (cache / ".cagents-release-smoke-cache").write_text(SMOKE_CACHE_ID)
        abandoned = cache / "prepare.ABC123"
        abandoned.mkdir(mode=0o700)
        (abandoned / "ubuntu-base.tar.gz").write_text("partial download")
        (abandoned / "rootfs").mkdir()
        (abandoned / "rootfs/fixture-link").symlink_to(self.base / "base-sentinel")
        current = cache / "rootfs"
        current.mkdir()
        (current / "current-image").write_text("published image")
        unknown = cache / "prepare.DEF456"
        unknown.mkdir(mode=0o700)
        (unknown / ".unrecognized").write_text("preserve me")
        link = cache / "prepare.GHI789"
        link.symlink_to(self.base, target_is_directory=True)

        result = self.invoke(PREPARE, ["--cache", str(cache)])

        # The test download stub terminates preparation after the sweep.
        self.assertEqual(result.returncode, 99, result.stderr)
        self.assertTrue(self.network_calls.exists())
        self.assertFalse(abandoned.exists())
        self.assertEqual((current / "current-image").read_text(), "published image")
        self.assertEqual((unknown / ".unrecognized").read_text(), "preserve me")
        self.assertTrue(link.is_symlink())
        self.assertEqual((self.base / "base-sentinel").read_text(), "untouched\n")


@unittest.skipUnless(
    sys.platform == "linux" and hasattr(os, "pidfd_open") and hasattr(signal, "pidfd_send_signal"),
    "Linux pidfds required",
)
class ShutdownOrdering(unittest.TestCase):
    def check_shutdown(self, mode):
        self.assertIsNotNone(shutil.which("jq"), "jq is required for the real smoke predicates")
        real_readlink = shutil.which("readlink")
        self.assertIsNotNone(real_readlink, "readlink is required for the real identity guard")
        source = ENTRYPOINT.read_text()
        # Exercise the actual identity guard and shutdown stanza. Only redirect
        # their /tmp receipts into this test's private directory.
        guard = source[source.index("    same_daemon() {"):source.index('    "$daemon_cli" --json terminal list')]
        start = source.index('    "$daemon_cli" --json daemon stop-for-rebuild --including-subagents > /tmp/stop')
        shutdown = source[start:source.index("    daemon_cli=\n", start)]
        with tempfile.TemporaryDirectory(prefix="smoke-stop-", dir=TMP_DIR) as temporary:
            directory = Path(temporary)
            endpoint = directory / "socket"
            acknowledged = directory / "stopping"
            observed = directory / "identity-observed"
            premature = directory / "premature-status"
            processes = []

            def owned_process(*args, **kwargs):
                process = subprocess.Popen(*args, **kwargs)
                processes.append((process, None))
                processes[-1] = (process, os.pidfd_open(process.pid))
                return process

            try:
                daemon = owned_process(
                    [sys.executable, "-c",
                     "import signal,socket,sys\nfrom pathlib import Path\n"
                     "listener=socket.socket(socket.AF_UNIX)\nlistener.bind(sys.argv[1])\nlistener.listen(8)\n"
                     "signal.signal(signal.SIGTERM,lambda *_:Path(sys.argv[2]).write_text('stopping'))\n"
                     "print('ready',flush=True)\nsys.stdin.readline()\nlistener.close()\n",
                     str(endpoint), str(acknowledged)],
                    stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                )
                self.assertTrue(select.select([daemon.stdout], [], [], HANG_GUARD)[0], "fixture listener did not start")
                self.assertEqual(daemon.stdout.readline(), "ready\n")
                epoch = Path(f"/proc/{daemon.pid}/stat").read_text().rsplit(")", 1)[1].split()[19]
                executable = os.readlink(f"/proc/{daemon.pid}/exe")
                tools = directory / "bin"
                tools.mkdir()
                readlink = tools / "readlink"
                readlink.write_text(
                    '#!/bin/sh\nvalue=$(' + shlex.quote(real_readlink) + ' "$@") || exit $?\n'
                    'printf "%s\\n" "$value"\n'
                    'if [ "$1" = "/proc/$SMOKE_PID/exe" ]; then : > "$SMOKE_OBSERVED"; fi\n'
                )
                readlink.chmod(0o755)
                # The wait for the process keeps its pauses. The later one asks a
                # status that never changes here, so its pauses are skipped.
                pause = tools / "sleep"
                pause.write_text(
                    '#!/bin/sh\n[ -e "/proc/$SMOKE_PID" ] || exit 0\n'
                    'exec ' + shlex.quote(shutil.which("sleep")) + ' "$@"\n'
                )
                pause.chmod(0o755)
                cli = tools / "fixture-cli"
                cli.write_text(
                    f"#!{sys.executable} -IS\n"
                    "import json,os,signal,socket,sys\nfrom pathlib import Path\n"
                    "if sys.argv[1:]==['--json','daemon','stop-for-rebuild','--including-subagents']:\n"
                    " p=int(os.environ['SMOKE_PID']);fd=os.pidfd_open(p)\n"
                    " assert Path(f'/proc/{p}/stat').read_text().rsplit(')',1)[1].split()[19]==os.environ['SMOKE_EPOCH']\n"
                    " signal.pidfd_send_signal(fd,signal.SIGTERM);os.close(fd)\n"
                    " print(json.dumps(dict(ok=True,command='daemon.stop_for_rebuild',data=dict(stopped=True))))\n"
                    "elif sys.argv[1:]==['--json','daemon','status']:\n"
                    " connection=socket.socket(socket.AF_UNIX);connection.settimeout(1)\n"
                    " try: connection.connect(os.environ['SMOKE_SOCKET'])\n"
                    " except (FileNotFoundError,ConnectionRefusedError): pass\n"
                    " else:\n"
                    "  Path(os.environ['SMOKE_PREMATURE']).write_text('status while original listener alive')\n"
                    "  print('protocol: Connection reset by peer (os error 104)',file=sys.stderr);sys.exit(1)\n"
                    " finally: connection.close()\n"
                    " if os.environ['SMOKE_MODE']=='error':\n"
                    "  print('unexpected status failure',file=sys.stderr);sys.exit(23)\n"
                    " print(json.dumps(dict(ok=True,command='daemon.status',data=dict(running=os.environ['SMOKE_MODE']=='replacement'))))\n"
                    "else: sys.exit(97)\n"
                )
                cli.chmod(0o755)
                environment = os.environ | dict(
                    SMOKE_BIN=str(tools), SMOKE_PID=str(daemon.pid), SMOKE_EPOCH=epoch,
                    SMOKE_EXECUTABLE=executable, SMOKE_CLI=str(cli), SMOKE_SOCKET=str(endpoint),
                    SMOKE_OBSERVED=str(observed), SMOKE_PREMATURE=str(premature), SMOKE_MODE=mode,
                )
                # Prepend the probe after Bash startup, which can reorder PATH.
                script = (
                    'set -euo pipefail\nexport PATH="$SMOKE_BIN:$PATH"\npid=$SMOKE_PID\nstart=$SMOKE_EPOCH\n'
                    'daemon_executable=$SMOKE_EXECUTABLE\ndaemon_cli=$SMOKE_CLI\n'
                    'fail() { printf "%s\\n" "$*" >&2; exit 1; }\n'
                    + guard + shutdown.replace("/tmp/status", shlex.quote(str(directory / "status")))
                    .replace("/tmp/stop", shlex.quote(str(directory / "stop")))
                )
                smoke = owned_process(
                    ["/bin/bash", "-c", script], env=environment,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
                )
                deadline = time.monotonic() + HANG_GUARD
                while not (acknowledged.exists() and observed.exists()):
                    if smoke.poll() is not None or time.monotonic() >= deadline:
                        self.assertFalse(premature.exists(), "status queried the original closing listener before the identity wait")
                        self.fail("shutdown must observe the real original identity before polling status")
                    time.sleep(0.01)
                self.assertIsNone(daemon.poll(), "fixture must remain alive until the identity wait")
                # This barrier, not a scheduling delay, holds the original socket
                # open until the production same_daemon wait has actually begun.
                with socket.socket(socket.AF_UNIX) as connection:
                    connection.settimeout(HANG_GUARD)
                    connection.connect(str(endpoint))
                daemon.stdin.write("exit\n")
                daemon.stdin.flush()
                daemon.wait(timeout=HANG_GUARD)
                stdout, stderr = smoke.communicate(timeout=HANG_GUARD)
                self.assertFalse(premature.exists(), "status queried the original closing listener")
                return smoke.returncode, stdout, stderr
            finally:
                for process, pidfd in reversed(processes):
                    try:
                        if process.poll() is None:
                            if pidfd is None:
                                # pidfd acquisition failed, but this direct child
                                # remains ours and unreaped, so its PID cannot recycle.
                                process.kill()
                            else:
                                signal.pidfd_send_signal(pidfd, signal.SIGKILL)
                        process.wait(timeout=HANG_GUARD)
                    finally:
                        if pidfd is not None:
                            os.close(pidfd)
                        for stream in (process.stdin, process.stdout, process.stderr):
                            if stream is not None:
                                stream.close()

    def test_async_stop_waits_for_original_process_before_status(self):
        code, stdout, stderr = self.check_shutdown("stopped")
        self.assertEqual(code, 0, stdout + stderr)

    def test_nonzero_status_failure_is_not_ignored(self):
        code, _, stderr = self.check_shutdown("error")
        self.assertEqual(code, 23, stderr)
        self.assertIn("unexpected status failure", stderr)

    def test_running_replacement_status_is_not_accepted_as_stopped(self):
        code, _, stderr = self.check_shutdown("replacement")
        self.assertNotEqual(code, 0, stderr)


if __name__ == "__main__":
    unittest.main()
