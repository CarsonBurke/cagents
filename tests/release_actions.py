#!/usr/bin/env python3
"""Exercise `scripts/release-actions` against a private repository, real
ssh-keygen keys and a stand-in GitHub that records secrets and variables in
files. Nothing reaches GitHub."""

import hashlib
import json
import os
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import lane_manifest
import warm_target
HANG_GUARD = 60
VERSION = "0.2.5"
TARGET = "x86_64-unknown-linux-gnu"
APPIMAGES = (f"cagents-{VERSION}-x86_64.AppImage", "cagents-x86_64.AppImage")
DISK_IMAGES = (f"Cagents-{VERSION}-arm64.dmg", "Cagents-arm64.dmg")


def workflow():
    return (ROOT / ".github/workflows/release.yml").read_text()


def macos_workflow():
    return (ROOT / ".github/workflows/release-macos.yml").read_text()


def macos_shard_action():
    return (ROOT / ".github/actions/release-macos-shard/action.yml").read_text()


def macos_bundle_action():
    return (ROOT / ".github/actions/release-macos-bundle/action.yml").read_text()


def jobs(text=None):
    return dict(re.findall(r"^  ([\w-]+):\n((?:^    .*\n|\n)*)", text or workflow(), re.MULTILINE))


def workflow_step(name):
    for text, next_step, run_block, run_inline in (
        (workflow(), "      - name:", "        run: |\n", "        run: "),
        (macos_workflow(), "      - name:", "        run: |\n", "        run: "),
        (macos_shard_action(), "    - name:", "      run: |\n", "      run: "),
        (macos_bundle_action(), "    - name:", "      run: |\n", "      run: "),
    ):
        marker = f"- name: {name}\n"
        if marker in text:
            step = text.split(marker, 1)[1].split(next_step, 1)[0]
            if run_block in step:
                return textwrap.dedent(step.split(run_block, 1)[1])
            if run_inline in step:
                return step.split(run_inline, 1)[1].splitlines()[0] + "\n"
    raise KeyError(f"workflow step not found: {name}")


def step(job, name):
    return job.split(f"      - name: {name}\n", 1)[1].split("\n      - ", 1)[0]


def checksum_file(directory, name, members):
    (directory / name).write_text("".join(f"{hashlib.sha256((directory / member).read_bytes()).hexdigest()}  {member}\n"
                                          for member in sorted(members)))

# Published releases, commit statuses, secrets and variables are files.
GH = r"""#!/bin/bash
echo "$*" >> "$FIXTURE/gh.log"
case "$1 $2" in
    "release list")
        # A release in "held" is a prerelease.
        if [[ " $* " == *" --exclude-pre-releases "* && -e $FIXTURE/held ]]; then
            grep -vxFf "$FIXTURE/held" "$FIXTURE/published" || :
        else
            cat "$FIXTURE/published" 2>/dev/null
        fi ;;
    "release download")
        # "leads" says which release each one names, as TAG NAME VERSION, and otherwise it is v0.2.4.
        tag=$3
        while [[ $1 != --dir ]]; do shift; done
        version=$(sed -n "s/^$tag $4 //p" "$FIXTURE/leads" 2>/dev/null)
        printf '{"version":"%s"}\n' "${version:-0.2.4}" > "$2/$4" ;;
    "api --hostname")
        case $4 in
            repos/*/git/ref/tags/*)
                ref=refs/tags/${4##*/}
                sha=$(git --git-dir="$FIXTURE/origin.git" rev-parse --verify "$ref") || exit 1
                kind=$(git --git-dir="$FIXTURE/origin.git" cat-file -t "$sha") || exit 1 ;;
            repos/*/git/tags/*)
                contents=$(git --git-dir="$FIXTURE/origin.git" cat-file tag "${4##*/}") || exit 1
                sha=$(sed -n '1s/^object //p' <<< "$contents")
                kind=$(sed -n '2s/^type //p' <<< "$contents") ;;
            *) exit 99 ;;
        esac
        printf '{"object":{"sha":"%s","type":"%s"}}\n' "$sha" "$kind" ;;
    "api --method")
        [[ $3 == GET ]] || exit 99
        case $4 in
            repos/*/*)
                case $4 in
                    repos/*/environments/update-status) cat "$FIXTURE/environment" ;;
                    repos/*/environments/update-status/deployment-branch-policies) cat "$FIXTURE/policies" ;;
                    repos/*/actions/workflows/release.yml/runs) cat "$FIXTURE/prepared-runs" ;;
                    repos/*/actions/workflows/rust.yml/runs)
                        page=1
                        for arg in "$@"; do
                            case $arg in page=*) page=${arg#page=} ;; esac
                        done
                        if [[ $page != 1 && -f $FIXTURE/rust-runs-page-$page ]]; then
                            cat "$FIXTURE/rust-runs-page-$page"
                        elif [[ $page == 1 ]]; then
                            cat "$FIXTURE/rust-runs"
                        else
                            printf '{"workflow_runs":[]}\n'
                        fi ;;
                    repos/*/actions/runs/*/attempts/*/jobs)
                        attempt=${4%/jobs}
                        run=${attempt%/attempts/*}
                        cat "$FIXTURE/prepared-jobs-${run##*/}-${attempt##*/}" ;;
                    repos/*/actions/runs/*/jobs)
                        run=${4%/jobs}
                        cat "$FIXTURE/rust-jobs-${run##*/}" ;;
                    repos/*/actions/runs/*/artifacts)
                        run=${4%/artifacts}
                        cat "$FIXTURE/prepared-artifacts-${run##*/}" ;;
                    repos/*/*)
                        [[ $4 != */*/*/* ]] || exit 99
                        cat "$FIXTURE/repo-id" 2>/dev/null || echo 94 ;;
                esac ;;
            *) exit 99 ;;
        esac ;;
    "api --silent")
        [[ $3 == --method && $4 == POST && $5 == repos/*/statuses/* ]] || exit 99
        [[ ! -e $FIXTURE/status-write-fails ]] ;;
    "secret list") [[ ! -e $FIXTURE/list-fails ]] || exit 1; ls "$FIXTURE/secrets" 2>/dev/null ;;
    "secret set") mkdir -p "$FIXTURE/secrets"; cat > "$FIXTURE/secrets/$3" ;;
    "secret delete") rm -f "$FIXTURE/secrets/$3" ;;
    "variable set")
        mkdir -p "$FIXTURE/variables"
        name=$3
        while [[ $1 != --body ]]; do shift; done
        printf '%s' "$2" > "$FIXTURE/variables/$name" ;;
    *) echo "unexpected gh: $*" >&2; exit 99 ;;
esac
"""

# Checks the bundle as the real one would only by the fixture's say-so.
METADATA = r"""#!/bin/bash
echo "release-metadata $*" >> "$FIXTURE/calls.log"
[[ ! -e $FIXTURE/bundle-mismatch ]] || exit 1
dist=$3; [[ $1 != check-listed ]] || dist=${3%/*}
sha256sum < "$dist/release-metadata.json" | cut -d' ' -f1
"""


class ReleaseWorkflow(unittest.TestCase):
    def test_a_tag_signs_only_what_was_tested_and_qualified(self):
        release_jobs = jobs()
        admit = release_jobs["admit"]
        for name, command in (("Require the tagged commit's passing Rust tests", "require-tests"),
                              ("Require the complete bundle its qualification made", "complete-bundle")):
            gate = step(admit, name)
            self.assertIn("if: steps.admit.outputs.sign == 'true'\n", gate)
            self.assertIn("COMMIT: ${{ steps.admit.outputs.commit }}\n", gate)
            self.assertIn(f'run: scripts/release-actions {command} "$COMMIT"', gate)
        # Any of them failing fails admission, on which the signature depends.
        self.assertNotIn("continue-on-error:", admit)
        self.assertNotIn("statuses: read", admit)
        self.assertIn("actions: read", admit)
        for name, needs in (("sign", "[admit]"), ("publish", "[admit, sign]")):
            self.assertIn(f"    needs: {needs}\n", release_jobs[name])
            self.assertNotIn("always()", release_jobs[name])
            self.assertNotIn("cancelled()", release_jobs[name])
        self.assertIn("    if: needs.admit.outputs.sign == 'true'\n", release_jobs["sign"])
        self.assertNotRegex(release_jobs["publish"], r"(?m)^    if:")
        # Everything else builds, and only for a qualification: a tag's run has none of it.
        self.assertIn("    if: github.event_name == 'push'\n", admit)
        self.assertIn("    if: github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'\n", release_jobs["qualify"])
        for name, job in release_jobs.items():
            if name in ("admit", "sign", "publish", "qualify", "push", "workflow_dispatch"):
                continue
            with self.subTest(job=name):
                self.assertRegex(job, r"(?m)^    needs: \[qualify\b")
                self.assertNotIn("needs.admit", job)
        # Only the signing job can read the key.
        self.assertEqual([name for name, job in release_jobs.items() if "secrets." in job or "environment:" in job], ["sign"])
        for text in (macos_workflow(), macos_shard_action(), macos_bundle_action()):
            self.assertNotIn("secrets", text)
            self.assertNotIn("RELEASE_SIGNING_KEY", text)
        self.assertRegex(workflow(), r"(?m)^      verify_macos:\n        description: .+\n"
                                     r"        type: boolean\n        default: false$")
        self.assertIn("  cancel-in-progress: false\n", workflow())
        # Automatic runs wait for one another; a chosen commit and a tag wait for nobody else's.
        self.assertRegex(workflow(), r"(?m)^      automatic:\n        description: .+\n        type: boolean\n        default: false$")
        self.assertIn("  group: release-${{ inputs.automatic && 'automatic' || inputs.commit"
                      " || github.ref }}\n", workflow())

    def test_each_build_runs_where_and_after_what_it_should(self):
        release_jobs = jobs()
        self.assertIn("shard: [full-ui, core, editor]", release_jobs["build-linux-shard"])
        self.assertIn("needs: [qualify, build-linux-shard]", release_jobs["build"])
        # The Macs work in a run of their own, whose missing machines can't fail this one.
        asked = release_jobs["ask-macs"]
        self.assertIn("    needs: [qualify]\n    if: inputs.verify_macos\n", asked)
        self.assertIn("gh workflow run release-macos.yml", asked)
        self.assertIn('-f "commit=$COMMIT" -f "qualification=$GITHUB_RUN_ID"', asked)
        self.assertNotIn("macos-15", workflow())
        files = release_jobs["files"]
        self.assertIn("needs: [qualify, build, ask-macs]", files)
        self.assertIn("if: ${{ !cancelled() && needs.build.result == 'success' }}", files)

    def test_a_dispatched_run_builds_the_commit_it_names_and_only_once_it_is_admitted(self):
        self.assertIn("\nrun-name: ${{ inputs.commit && format('Qualify {0}', inputs.commit) || '' }}\n", workflow())
        release_jobs = jobs()
        qualify = release_jobs["qualify"]
        # Whole, since a condition, an environment or a shallow checkout could each let an unchecked commit by.
        settings, *steps = qualify.split("      - name: ")
        self.assertEqual(textwrap.dedent(settings), textwrap.dedent("""\
            name: Choose the commit to qualify
            # Nothing runs on a branch.
            if: github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'
            runs-on: ubuntu-24.04
            timeout-minutes: 10
            permissions:
              contents: read
            outputs:
              commit: ${{ steps.commit.outputs.commit }}
            steps:
            """))
        checkout, check, choose = ([line for line in re.sub(r"(?m)^ +", "", step).splitlines()[1:] if not line.startswith("#")]
                                   for step in steps)
        self.assertEqual(checkout[0], "if: inputs.commit != ''")
        self.assertEqual(checkout[2:], ["with:", "fetch-depth: 0", "filter: blob:none", "persist-credentials: false"])
        self.assertEqual(check, ["if: inputs.commit != ''", "env:", "COMMIT: ${{ inputs.commit }}",
                                 'run: scripts/release-actions require-qualifiable "$COMMIT"'])
        self.assertEqual([line for line in choose if line],
                         ["id: commit", "env:", "COMMIT: ${{ inputs.commit || github.sha }}",
                          "run: printf 'commit=%s\\n' \"$COMMIT\" >> \"$GITHUB_OUTPUT\""])
        # The commit chosen there is the only one a build may take: the run's own is a later one of main.
        self.assertEqual(workflow().count("github.sha"), qualify.count("github.sha"))
        self.assertNotIn("GITHUB_SHA", workflow())
        chosen = "${{ needs.qualify.outputs.commit }}"
        for name, job in release_jobs.items():
            if name in ("build-linux-shard", "build", "files"):
                with self.subTest(job=name):
                    # One that runs past a failed job it needs must ask for this one itself; files needs
                    # the Linux bundle, which needs it.
                    if "!cancelled()" in job.split("    steps:", 1)[0] and name != "files":
                        self.assertIn("needs.qualify.result == 'success'", job)
                    checkout = job.split("uses: actions/checkout@", 1)[1].split("      - name:", 1)[0]
                    self.assertIn(f"\n          ref: {chosen}\n", checkout)
        self.assertIn(f"REF: {chosen}", release_jobs["build-linux-shard"])
        self.assertIn(f"REF: {chosen}", release_jobs["build"])
        self.assertIn(f"COMMIT: {chosen}", release_jobs["files"])
        for name in ("ask-macs", "files"):
            self.assertIn(f"          COMMIT: {chosen}\n", release_jobs[name])
        self.assertIn("\n          ref: ${{ inputs.commit }}\n", step(macos_workflow(), "Check out the release source"))
        self.assertIn("\n          commit: ${{ inputs.commit }}\n", macos_workflow())
        # It only compares its own commit with the one it builds.
        self.assertNotRegex(macos_workflow().replace("/compare/$COMMIT...$GITHUB_SHA", ""), r"github\.sha|GITHUB_SHA")
        self.assertIn("COMMIT: ${{ inputs.commit }}", macos_shard_action())
        self.assertIn("COMMIT: ${{ inputs.commit }}", macos_bundle_action())

    def test_caches_and_warm_builds_cost_only_time_when_lost(self):
        build = jobs()["build"]
        self.assertIn("name: ${{ github.ref == 'refs/heads/main' && format('qualified-linux-{0}', github.run_attempt)", build)
        shard_action = macos_shard_action()
        bundle_action = macos_bundle_action()
        kept = bundle_action.split("- name: Keep the verified Apple Silicon assets\n", 1)[1]
        # Two Macs may package one build, and neither may take away what the other kept.
        self.assertIn("name: qualified-macos-${{ github.job }}-${{ inputs.runner }}-${{ github.run_attempt }}\n", kept)
        self.assertIn("path: ${{ runner.temp }}/macos-dist\n", kept)
        self.assertNotIn("overwrite", kept)
        self.assertIn("retention-days: ${{ github.ref == 'refs/heads/main' && 3 || 1 }}", kept)

        # Release caches fail open (continue-on-error).
        for job_name, expected_keys in (
            ("build-linux-shard", (
                "release-linux-rootfs-v1-",
                "release-linux-cargo-v1-${{ matrix.shard }}-",
                "release-linux-ghostty-vt-v1-",
                "release-linux-cef-v1-",
                "release-linux-sherpa-onnx-v1-",
            )),
            ("build", (
                "release-smoke-rootfs-v1-",
                "release-linux-rootfs-v1-",
                "release-linux-cef-v1-",
            )),
        ):
            job_text = jobs()[job_name]
            for key_prefix in expected_keys:
                self.assertIn(key_prefix, job_text)
            self.assertNotIn("sccache", job_text)
            for block in job_text.split("      - name:")[1:]:
                if "actions/cache/" in block:
                    self.assertIn("continue-on-error: true", block)
                    self.assertIn("@55cc8345863c7cc4c66a329aec7e433d2d1c52a9", block)

        for key_prefix in (
            "release-macos-cargo-v1-${{ inputs.shard }}-${{ inputs.runner }}-",
            "release-macos-ghostty-vt-v1-zig0.17.1-",
            "install-macos.sh",
            "release-macos-sherpa-onnx-v1-",
        ):
            self.assertIn(key_prefix, shard_action)
        self.assertNotIn("sccache", shard_action)
        install_block = shard_action.split("- name: Install the release build toolchains", 1)[1].split("    - name:", 1)[0]
        self.assertIn("USE_SCCACHE: 'false'", install_block)
        for block in shard_action.split("    - name:")[1:]:
            if "actions/cache/" in block:
                self.assertIn("continue-on-error: true", block)
                self.assertIn("@55cc8345863c7cc4c66a329aec7e433d2d1c52a9", block)

        # Warm build outputs fail open, match warm_target.artifact_name, and are written
        # only by main's qualification dispatches.
        for job_name, sample_shard, expected_name in (
            ("build-linux-shard", "linux-full-ui", "release-warm-linux-${{ matrix.shard }}"),
        ):
            job_text = jobs()[job_name]
            self.assertIn("actions: read", job_text)
            start_block = job_text.split("- name: Start from main's build output", 1)[1].split("      - name:", 1)[0]
            self.assertIn("continue-on-error: true", start_block)
            self.assertIn("scripts/release-warm start", start_block)
            pack_block = job_text.split("- name: Pack the build output for later runs", 1)[1].split("      - name:", 1)[0]
            self.assertIn("continue-on-error: true", pack_block)
            self.assertIn("github.ref == 'refs/heads/main'", pack_block)
            self.assertIn("scripts/release-warm keep", pack_block)
            keep_block = job_text.split("- name: Keep the build output", 1)[1].split("      - name:", 1)[0]
            self.assertIn("continue-on-error: true", keep_block)
            self.assertIn(f"name: {expected_name}\n", keep_block)
            self.assertIn("retention-days: 1", keep_block)
            self.assertEqual(
                expected_name.replace("${{ matrix.shard }}", sample_shard.split("-", 1)[1]),
                warm_target.artifact_name(sample_shard, warm_target.RELEASE_WORKFLOW),
            )
        start_block = shard_action.split("- name: Start from main's build output", 1)[1].split("    - name:", 1)[0]
        self.assertIn("continue-on-error: true", start_block)
        self.assertIn("scripts/release-warm start", start_block)
        pack_block = shard_action.split("- name: Pack the build output for later runs", 1)[1].split("    - name:", 1)[0]
        self.assertIn("continue-on-error: true", pack_block)
        self.assertIn("github.ref == 'refs/heads/main'", pack_block)
        self.assertIn("scripts/release-warm keep", pack_block)
        keep_block = shard_action.split("- name: Keep the build output", 1)[1].split("    - name:", 1)[0]
        self.assertIn("continue-on-error: true", keep_block)
        self.assertIn("name: release-warm-${{ inputs.runner }}-${{ inputs.shard }}\n", keep_block)
        self.assertIn("retention-days: 1", keep_block)
        for runner in ("macos-15", "macos-26"):
            for shard in ("ui", "core"):
                self.assertEqual(f"release-warm-{runner}-{shard}",
                                 warm_target.artifact_name(f"{runner}-{shard}", warm_target.RELEASE_MACOS_WORKFLOW))
        self.assertIn("run: .github/release-runner-setup\n", jobs()["build-linux-shard"])
        self.assertIn('rm -rf -- "$work/release-cache"\n', jobs()["build-linux-shard"])
        self.assertIn("CAGENTS_RELEASE_TARGET_DIR: ${{ env.CAGENTS_WORK_ROOT }}/warm-target", jobs()["build-linux-shard"])
        self.assertIn("--build-shard \"$SHARD\" --timings-dir \"$TIMINGS_DIR\"", jobs()["build-linux-shard"])
        self.assertIn("name: linux-shard-${{ matrix.shard }}\n", jobs()["build-linux-shard"])
        self.assertIn("name: linux-cargo-timings-${{ matrix.shard }}\n", jobs()["build-linux-shard"])
        self.assertIn("overwrite: true", jobs()["build-linux-shard"])
        self.assertIn("--assemble-shards \"$SHARDS_DIR\"", jobs()["build"])
        self.assertIn('rm -rf -- "$work/release-cache"\n', jobs()["build"])
        for shard in ("full-ui", "core", "editor"):
            self.assertIn(f"name: linux-shard-{shard}\n", jobs()["build"])
        self.assertIn("run: .github/release-runner-setup\n", jobs()["build"])
        self.assertIn("run: .github/release-macos-steps build-shard\n", shard_action)
        self.assertIn("CAGENTS_RELEASE_CARGO_TIMINGS_DIR: ${{ runner.temp }}/cargo-timings", shard_action)
        self.assertIn("overwrite: true", shard_action)
        timings_block = shard_action.split("- name: Keep Apple Silicon Cargo build timings", 1)[1]
        self.assertIn("if: always() && !cancelled()", timings_block)
        self.assertIn("actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9", timings_block)
        self.assertIn("continue-on-error: true", timings_block)
        self.assertIn("if-no-files-found: ignore", timings_block)
        self.assertIn("retention-days: 7", timings_block)
        self.assertIn("Take the Apple Silicon ui shard", bundle_action)
        self.assertIn("Take the Apple Silicon core shard", bundle_action)
        self.assertIn("run: .github/release-macos-steps package\n", bundle_action)
        self.assertIn("run: .github/release-macos-steps verify-dmg\n", bundle_action)
        timings_block = step(jobs()["build-linux-shard"], "Keep Linux Cargo build timings")
        self.assertIn("if: always() && !cancelled() && env.CAGENTS_WORK_ROOT != ''", timings_block)
        self.assertIn("actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9", timings_block)
        self.assertIn("continue-on-error: true", timings_block)
        self.assertIn("if-no-files-found: ignore", timings_block)
        self.assertIn("overwrite: true", timings_block)
        self.assertIn("retention-days: 7", timings_block)
        macos_steps = (ROOT / ".github/release-macos-steps").read_text()
        self.assertIn('--stage-only "$RUNNER_TEMP/macos-shard" --subset "$SHARD"', macos_steps)
        self.assertIn('--prebuilt "$PREBUILT_DIR" --dmg', macos_steps)
        self.assertIn("CAGENTS_SMOKE_WORK_DIR: ${{ env.CAGENTS_WORK_ROOT }}/tmp", jobs()["build"])

    def test_the_runner_setup_makes_room_only_when_it_must(self):
        script = ROOT / ".github/release-runner-setup"
        def run_setup(*, mnt_avail_k, root_avail_k, post_purge_root_avail_k=None):
            temp = tempfile.TemporaryDirectory(prefix="runner-setup-")
            self.addCleanup(temp.cleanup)
            root = Path(temp.name)
            stub_bin = root / "bin"
            stub_bin.mkdir()
            calls = root / "calls.log"
            purged = root / "purged"
            gh_env = root / "github.env"
            gh_env.write_text("")
            (stub_bin / "sudo").write_text(
                f"#!/bin/sh\nprintf '%s\\n' \"$*\" >> {shlex.quote(str(calls))}\n"
                f"case \"$1\" in rm) : > {shlex.quote(str(purged))} ;; esac\n"
            )
            (stub_bin / "mountpoint").write_text(
                f"#!/bin/sh\nexit {0 if mnt_avail_k > 0 else 1}\n"
            )
            after_root = root_avail_k if post_purge_root_avail_k is None else post_purge_root_avail_k
            (stub_bin / "df").write_text(
                "#!/bin/sh\n"
                "case \"$*\" in\n"
                f"  *' /mnt') printf 'Avail\\n%s\\n' {mnt_avail_k} ;;\n"
                f"  *' /') if [ -e {shlex.quote(str(purged))} ]; then printf 'Avail\\n%s\\n' {after_root}; "
                f"else printf 'Avail\\n%s\\n' {root_avail_k}; fi ;;\n"
                "  *) exit 0 ;;\n"
                "esac\n"
            )
            (stub_bin / "free").write_text("#!/bin/sh\nexit 0\n")
            for tool in ("sudo", "mountpoint", "df", "free"):
                (stub_bin / tool).chmod(0o755)
            env = {
                "PATH": f"{stub_bin}:{os.environ['PATH']}",
                "GITHUB_ENV": str(gh_env),
            }
            result = subprocess.run(
                [str(script)], env=env, capture_output=True, text=True, timeout=HANG_GUARD,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            return calls.read_text().splitlines(), gh_env.read_text().splitlines()

        # With >=55 GiB free skips the slow toolchain purge and still creates 8G swap.
        full_calls, full_env = run_setup(mnt_avail_k=65_000_000, root_avail_k=15_000_000)
        self.assertIn("sysctl -q -w kernel.apparmor_restrict_unprivileged_userns=0", full_calls)
        self.assertIn("apt-get -qq install -y bubblewrap", full_calls)
        self.assertFalse(any(c.startswith("rm -rf ") for c in full_calls))
        self.assertTrue(any(c.startswith("fallocate -l 8G /mnt/cagents.swap") for c in full_calls))
        self.assertIn("CAGENTS_WORK_ROOT=/mnt/cagents", full_env)

        # With <55 GiB on both disks purges unused toolchains and re-measures /.
        post_purge_calls, post_purge_env = run_setup(
            mnt_avail_k=30_000_000, root_avail_k=20_000_000, post_purge_root_avail_k=45_000_000,
        )
        self.assertTrue(any(c.startswith("rm -rf /usr/share/dotnet") for c in post_purge_calls))
        self.assertTrue(any(c.startswith("fallocate -l 8G /var/cagents.swap") for c in post_purge_calls))
        self.assertIn("CAGENTS_WORK_ROOT=/var/cagents", post_purge_env)

    def test_a_tag_publishes_the_complete_bundle_its_qualification_made(self):
        release_jobs = jobs()
        admit, files, sign, publish = (release_jobs[name] for name in ("admit", "files", "sign", "publish"))
        # A qualification on main makes it, of the very archives whose pieces it made and checked.
        for name in ("build", "sign"):
            self.assertIn("artifact_id: ${{ steps.upload.outputs.artifact-id }}", release_jobs[name], name)
        self.assertIn("artifact-ids: ${{ needs.build.outputs.artifact_id }}", files)
        macos = step(files, "Take the verified Apple Silicon assets")
        self.assertIn("run-id: ${{ steps.mac.outputs.run_id }}", macos)
        self.assertIn("artifact-ids: ${{ steps.mac.outputs.artifact_id }}", macos)
        # Without an ID the download takes every artifact of the run.
        self.assertIn("        if: steps.mac.outputs.artifact_id != ''\n", macos)
        self.assertLess(files.index("scripts/release-files make"), files.index("scripts/release-files check"))
        self.assertLess(files.index("scripts/release-files check"), files.index("scripts/release-metadata assemble"))
        self.assertIn("if: github.ref == 'refs/heads/main' && steps.macos.outcome == 'success'",
                      step(files, "Join both platforms' files into the complete bundle"))
        for name, artifact in (("Keep the complete bundle for the commit's release", "qualified-release-"),
                               ("Keep its metadata by itself", "qualified-release-metadata-")):
            kept = step(files, name)
            self.assertIn("if: steps.complete.outcome == 'success'", kept)
            self.assertIn(f"name: {artifact}${{{{ github.run_attempt }}}}\n", kept)
            # No tag can do without them.
            self.assertNotIn("continue-on-error:", kept)

        # The tag's run signs that bundle's metadata, with the notes as they are now, and publishes its files.
        taken = step(admit, "Take the metadata of the complete bundle")
        self.assertIn("run-id: ${{ steps.complete.outputs.run_id }}", taken)
        self.assertIn("artifact-ids: ${{ steps.complete.outputs.metadata_artifact_id }}", taken)
        self.assertLess(admit.index("scripts/release-metadata renote"), admit.index("- name: Keep the metadata for signing"))
        self.assertIn("metadata: ${{ steps.metadata.outputs.artifact-id }}", admit)
        self.assertIn("artifact-ids: ${{ needs.admit.outputs.metadata }}", sign)
        self.assertIn("COMMIT: ${{ needs.admit.outputs.commit }}", sign)
        self.assertIn('run: scripts/release-actions sign "$RUNNER_TEMP/dist" "$VERSION" "$COMMIT"', sign)
        self.assertIn("metadata_sha256: ${{ steps.sign.outputs.metadata_sha256 }}", sign)
        bundle = step(publish, "Take the complete bundle, which the qualification installed and ran")
        self.assertIn("run-id: ${{ needs.admit.outputs.complete_run }}", bundle)
        self.assertIn("artifact-ids: ${{ needs.admit.outputs.complete }}", bundle)
        self.assertIn("artifact-ids: ${{ needs.sign.outputs.artifact_id }}", publish)
        draft = step(publish, "Verify the complete bundle against what was signed, then upload it as a draft")
        self.assertIn("--draft --smoke-tested", draft)
        self.assertIn("METADATA_SHA256: ${{ needs.sign.outputs.metadata_sha256 }}", draft)
        self.assertIn('--expect-metadata "$METADATA_SHA256"', draft)
        # A download with no ID would take whatever the run has.
        for job in (admit, sign, publish):
            for part in job.split("\n      - "):
                if "uses: actions/download-artifact@" in part:
                    self.assertRegex(part, r"artifact-ids: \$\{\{ [\w.-]+ \}\}\n")


class MacRelease(unittest.TestCase):
    """Runs the scripts of release-macos.yml and of the step that waits for it."""

    CHECKOUT = "Check out the release source"

    def setUp(self):
        directory = tempfile.TemporaryDirectory(prefix="cagents-mac-release-", dir=os.environ.get("TMPDIR", "/var/tmp"))
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        # Answers with the next line of "answers", the last one for good; "fails" is an error.
        (self.root / "gh").write_text("""#!/bin/bash
echo "$*" >> "$FIXTURE/gh.log"
answer=$(head -n1 "$FIXTURE/answers")
if (($(wc -l < "$FIXTURE/answers") > 1)); then sed -i 1d "$FIXTURE/answers"; fi
[[ $answer != fails ]] || exit 1
while (($#)); do
    if [[ $1 == --jq ]]; then jq -r "$2" <<< "$answer"; exit; fi
    shift
done
printf '%s\\n' "$answer"
""")
        (self.root / "gh").chmod(0o755)
        (self.root / "sleep").write_text("#!/bin/sh\n")
        (self.root / "sleep").chmod(0o755)

    def run_script(self, command, *answers, **env):
        (self.root / "answers").write_text("".join(
            (answer if isinstance(answer, str) else json.dumps(answer)) + "\n" for answer in answers))
        (self.root / "gh.log").write_text("")
        output = self.root / "output"
        output.write_text("")
        result = subprocess.run(command, text=True, capture_output=True, timeout=HANG_GUARD, env={
            "PATH": f"{self.root}:{os.environ['PATH']}", "FIXTURE": str(self.root), "GITHUB_OUTPUT": str(output),
            "GITHUB_REPOSITORY": "owner/repo", "GITHUB_RUN_ID": "9", "GITHUB_RUN_ATTEMPT": "2", **env})
        return result, dict(line.split("=", 1) for line in output.read_text().splitlines())

    def run_step(self, name, *answers, **env):
        return self.run_script(["bash", "-eo", "pipefail", "-c", workflow_step(name)], *answers, **env)

    def job(self, runner, number, status="in_progress", conclusion=None, second=1, checkout=None):
        steps = [] if checkout is None else [
            {"name": self.CHECKOUT, "status": "completed" if checkout in ("success", "skipped") else checkout,
             "conclusion": checkout if checkout in ("success", "skipped") else None}]
        return {"id": number, "name": f"ui on {runner}", "status": status, "conclusion": conclusion,
                "started_at": f"2026-12-26T00:00:0{second}Z", "steps": steps}

    def claims(self, runner, *listed, parts="fails"):
        other = {"macos-15": "macos-26", "macos-26": "macos-15"}[runner]
        result, outputs = self.run_step(
            "Leave the work to the other image if its Mac came first",
            {"jobs": list(listed)} if listed else "fails", parts,
            SHARD="ui", NAME="ui on", SELF=runner, OTHER=other)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("repos/owner/repo/actions/runs/9/attempts/2/jobs?", (self.root / "gh.log").read_text())
        return outputs == {"claimed": "true"}

    def test_the_first_mac_of_two_builds_and_never_neither(self):
        mine = self.job("macos-15", 100, second=5)
        for other, claimed, case in (
            (self.job("macos-26", 101, "queued"), True, "has no Mac yet"),
            (self.job("macos-26", 101, "completed", "cancelled"), True, "never got one"),
            (self.job("macos-26", 101, second=4), False, "came first"),
            (self.job("macos-26", 101, second=6), True, "came after"),
            (self.job("macos-26", 101, second=9, checkout="in_progress"), False, "came after and is at work already"),
            (self.job("macos-26", 101, second=9, checkout="success"), False, "came after and is at work already"),
            (self.job("macos-26", 101, "completed", "success", second=9, checkout="success"), False, "has built it"),
            (self.job("macos-26", 101, "completed", "success", second=9, checkout="skipped"), True, "left it to this one"),
            (self.job("macos-26", 101, "completed", "failure", second=1, checkout="success"), True, "failed at it"),
        ):
            with self.subTest(case):
                self.assertEqual(self.claims("macos-15", mine, other), claimed)
        # GitHub lists the steps a job has yet to begin as pending or queued, or not at all.
        for ahead in (None, "pending", "queued"):
            for first, second in ((1, 1), (1, 2), (2, 1)):
                with self.subTest(ahead=ahead, first=first, second=second):
                    both = [self.job("macos-15", 100, second=first, checkout=ahead),
                            self.job("macos-26", 101, second=second, checkout=ahead)]
                    self.assertEqual(self.claims("macos-15", *both), first <= second)
                    self.assertEqual(self.claims("macos-26", *both), first > second)
        # Not knowing costs a second build at worst.
        self.assertTrue(self.claims("macos-15"))
        self.assertTrue(self.claims("macos-15", self.job("macos-26", 101)))
        # What this attempt has kept needs no second build, whatever GitHub says of its job.
        for part, claimed in (("ui-macos-26-2", False), ("ui-macos-26-1", True), ("core-macos-26-2", True)):
            with self.subTest(part):
                self.assertEqual(self.claims("macos-15", mine, parts=self.artifacts((7, f"macos-shard-{part}", 1))), claimed)
        # The other part's jobs are no reason to leave this one.
        self.assertTrue(self.claims("macos-15", mine, self.job("macos-26", 1) | {
            "name": "core on macos-26"}))

    def test_each_part_is_asked_of_both_images_and_again_only_when_no_mac_came(self):
        macos = jobs(macos_workflow())
        self.assertEqual([name for name in macos if name != "workflow_dispatch"], ["ui", "ui-again", "core", "core-again", "outcome"])
        self.assertIn("runner: [macos-15, macos-26]", macos["ui"])
        for shard in ("ui", "core"):
            for name, title in ((shard, f"{shard} on"), (f"{shard}-again", f"{shard} again on")):
                with self.subTest(job=name):
                    # The claim finds both jobs by these names.
                    self.assertIn(f"    name: {title} ${{{{ matrix.runner }}}}\n", macos[name])
                    self.assertIn(f"    env:\n      SHARD: {shard}\n      NAME: {title}\n", macos[name])
                    # GitHub fails a run for a job it had no machine for.
                    self.assertIn("    runs-on: ${{ matrix.runner }}\n    continue-on-error: true\n", macos[name])
                    if name != "ui":
                        self.assertIn("    strategy: *images\n", macos[name])
                        self.assertIn("    outputs: *made\n    steps: *build\n", macos[name])
            self.assertIn(f"    needs: [{shard}]\n    if: ${{{{ !cancelled() && github.ref == 'refs/heads/main' && needs.{shard}.outputs.artifact_id == ''"
                          f" && needs.{shard}.outputs.failed != 'true' }}}}\n", macos[f"{shard}-again"])
        self.assertIn(f'.name == "{self.CHECKOUT}"', macos["ui"])
        self.assertIn(f"      - name: {self.CHECKOUT}\n        if: steps.claim.outputs.claimed == 'true'\n", macos["ui"])
        # Also for a job that ran out of time, which GitHub calls cancelled.
        self.assertIn("if: ${{ !success() }}\n", step(macos["ui"], "Tell a failure from having had no Mac"))

    def test_a_run_at_a_tag_is_of_a_release_on_main(self):
        tip = {"object": {"sha": "e" * 40}}
        for ref, answers, refused in (
            ("refs/heads/main", ["fails"], None), ("refs/tags/v0.2.24", [tip, {"status": "ahead"}], None),
            ("refs/tags/v0.2.24", [tip, {"status": "identical"}], None),
            ("refs/tags/v0.2.24", ["fails", tip, "fails", tip, {"status": "ahead"}], None),
            ("refs/tags/v0.2.24", [tip, {"status": "diverged"}], "is not on main"),
            ("refs/tags/v0.2.24", ["fails"], "GitHub does not say"),
            *((ref, [tip, {"status": "ahead"}], "neither main nor a release tag") for ref in (
                "refs/tags/vfoo", "refs/tags/v0.2.24-topic", "refs/tags/v0.2", "refs/tags/main", "refs/heads/v0.2.24", "refs/heads/topic"))):
            with self.subTest(ref=ref, answers=answers):
                result, _ = self.run_script([str(ROOT / ".github/require-release-ref")], *answers, GITHUB_REF=ref, GITHUB_SHA=self.HEAD)
                self.assertEqual(result.returncode, 1 if refused else 0, result.stderr)
                self.assertIn(refused or "", result.stdout)
        self.assertRegex(workflow(), r'(?m)^    tags:\n      - "v\[0-9\]\+\.\[0-9\]\+\.\[0-9\]\+"\n')

    def test_a_mac_refuses_a_commit_that_is_not_on_main(self):
        name = "Refuse a commit that is not on main"
        for answers, commit, refused in (
            ([{"status": "ahead"}], self.COMMIT, None), ([{"status": "identical"}], self.COMMIT, None),
            (["fails", {"status": "ahead"}], self.COMMIT, None), ([{"status": "diverged"}], self.COMMIT, "is not on main"),
            ([{"status": "behind"}], self.COMMIT, "is not on main"), (["fails"], self.COMMIT, "GitHub does not say"),
            # A branch could move after it was looked at.
            ([{"status": "ahead"}], "topic", "a full SHA"), ([{"status": "ahead"}], "", "a full SHA")):
            with self.subTest(answers=answers, commit=commit):
                result, _ = self.run_step(name, *answers, COMMIT=commit, GITHUB_SHA=self.HEAD)
                self.assertEqual(result.returncode, 1 if refused else 0, result.stderr)
                self.assertIn(refused or "", result.stdout)
                if commit == self.COMMIT:
                    self.assertIn(f"api repos/owner/repo/compare/{commit}...{self.HEAD} ", (self.root / "gh.log").read_text())
        build = jobs(macos_workflow())["ui"]
        self.assertLess(build.index(f"- name: {name}\n        if: steps.claim.outputs.claimed == 'true'\n"),
                        build.index(f"- name: {self.CHECKOUT}\n"))

    @staticmethod
    def artifacts(*listed):
        return {"artifacts": [{"id": number, "name": name, "created_at": f"2026-12-26T00:00:0{second}Z", "expired": expired}
                              for number, name, second, expired in ((*entry, False)[:4] for entry in listed)]}

    def find_parts(self, *answers, shard="core", artifact=20):
        return self.run_script([str(ROOT / ".github/release-macos-steps"), "find-parts"], *answers,
                               SHARD=shard, ARTIFACT_ID=str(artifact))

    def test_the_mac_with_the_last_part_packages_both(self):
        # IDs don't follow the time.
        ui, core = (30, "macos-shard-ui-macos-15-1", 1), (20, "macos-shard-core-macos-26-2", 2)
        both = {"ui": "30", "core": "20"}
        noise = (1, "release-warm-macos-15-ui", 1), (2, "macos-cargo-timings-ui-macos-15", 1)
        self.assertEqual(self.find_parts(self.artifacts(*noise, ui, core))[1], both)
        # The one before it leaves it to that Mac.
        self.assertEqual(self.find_parts(self.artifacts(ui, core), shard="ui", artifact=30)[1], {})
        self.assertEqual(self.find_parts(self.artifacts(ui), shard="ui", artifact=30)[1], {})
        # Kept in one second, one of them does.
        level = self.artifacts((30, ui[1], 2), core)
        self.assertEqual([self.find_parts(level)[1], self.find_parts(level, shard="ui", artifact=30)[1]], [{}, both])
        # A part built twice is taken once.
        self.assertEqual(self.find_parts(self.artifacts((10, "macos-shard-ui-macos-26-2", 0), ui, core))[1], both)
        # An expired one is gone.
        self.assertEqual(self.find_parts(self.artifacts((*ui, True), core))[1], {})
        # GitHub may list a part late, or fail once.
        for late in (self.artifacts(core), self.artifacts(ui), "fails"):
            self.assertEqual(self.find_parts(late, late, self.artifacts(ui, core))[1], both)
        # Without an answer nobody may package them, which must not pass for having no Mac.
        for never in (self.artifacts(ui), "fails"):
            result, outputs = self.find_parts(never)
            self.assertEqual((result.returncode, outputs), (1, {}))
            self.assertIn("does not list the core part", result.stderr)

    def test_the_last_part_is_packaged_before_anything_nobody_waits_for(self):
        action = macos_shard_action()
        steps = re.findall(r"(?m)^    - name: (.+)$", action)
        at = steps.index("Keep the Apple Silicon build shard")
        self.assertEqual(steps[at + 1:at + 4], ["See whether this Mac has the last part",
                                                "Package and verify the Apple Silicon release",
                                                "Pack the build output for later runs"])
        self.assertIn("name: macos-shard-${{ inputs.shard }}-${{ inputs.runner }}-${{ github.run_attempt }}\n", action)
        package = action.split("- name: Package and verify the Apple Silicon release\n", 1)[1].split("    - name:", 1)[0]
        self.assertIn("if: steps.parts.outputs.ui != ''\n", package)
        self.assertIn("uses: ./.github/actions/release-macos-bundle\n", package)
        for part in ("ui", "core"):
            self.assertIn(f"{part}_artifact_id: ${{{{ steps.parts.outputs.{part} }}}}", package)
        self.assertNotIn("continue-on-error", package)

    def test_a_part_starts_from_the_output_of_the_workflow_that_builds_it(self):
        run = {"id": 9, "head_branch": "main", "repository_id": 94, "head_repository_id": 94}
        listed = {"artifacts": [{"id": 5, "created_at": "2026-12-26T00:00:00Z", "expired": False, "workflow_run": run,
                                 "size_in_bytes": 4, "digest": "sha256:0"}]}
        for shard, name in (("macos-15-ui", "release-macos.yml"), ("linux-core", "release.yml")):
            for path in ("release.yml", "release-macos.yml"):
                with self.subTest(shard=shard, path=path):
                    result, _ = self.run_script(
                        [str(ROOT / "scripts/release-warm"), "start", shard, "--target", str(self.root / "target"),
                         "--state", str(self.root / "state")],
                        listed, {"event": "workflow_dispatch", "path": f".github/workflows/{path}"}, "fails")
                    self.assertEqual(result.returncode, 0, result.stderr)
                    asked = (self.root / "gh.log").read_text().splitlines()
                    self.assertTrue(asked[0].endswith(f"&name=release-warm-{shard}"), asked)
                    # The download asks for the token first, and gets none here, so it reaches no network.
                    self.assertEqual(asked[2:], ["auth token"] if path == name else [])
                    self.assertEqual("no run of main left any output" in result.stdout, path != name, result.stdout)

    COMMIT = "c" * 40

    def await_bundle(self, *answers):
        return self.run_script([str(ROOT / "scripts/release-actions"), "macos-bundle", "7", self.COMMIT], *answers,
                               GH_TOKEN="fixture", GITHUB_REF_NAME="main", GITHUB_REPOSITORY_ID="94")

    HEAD, TIP = "d" * 40, {"object": {"sha": "e" * 40}}

    def build(self, status, number=9):
        def run(number, status, asked=7, **other):
            repository = {"id": 94}
            return {"id": number, "display_title": f"Apple Silicon {self.COMMIT} for run {asked}", "status": status,
                    "event": "workflow_dispatch", "path": ".github/workflows/release-macos.yml", "head_branch": "main",
                    "head_sha": self.HEAD, "repository": repository, "head_repository": repository} | other
        # Newer ones: another qualification's, and look-alikes that are not of main's workflow.
        return {"workflow_runs": [run(number + 1, "completed", 8), run(number + 2, "completed", head_branch="other"),
                                  run(number + 3, "completed", path=".github/workflows/other.yml"),
                                  run(number + 4, "completed", head_repository={"id": 95}),
                                  run(number, status), run(number - 1, "completed")]}

    BROKEN = "The code does not compile for Apple Silicon"

    def mac_job(self, broken, name="ui on macos-26"):
        return {"name": name, "conclusion": "failure", "html_url": "https://github.com/the-mac-job",
                "steps": [{"name": "Set up job", "conclusion": "success"}, {"name": self.BROKEN, "conclusion": broken}]}

    def test_a_qualification_ends_once_a_mac_could_not_compile_the_code(self):
        nothing = self.artifacts((3, "macos-shard-core-macos-15-1", 1))
        core = {"name": "core on macos-15", "conclusion": None, "steps": [{"name": "Set up job"}]}
        for status in ("in_progress", "completed"):
            with self.subTest(status):
                result, outputs = self.await_bundle(self.build(status), nothing, {"jobs": [core, self.mac_job("success")]}, "")
                self.assertEqual((result.returncode, outputs), (1, {}))
                self.assertIn(f"{self.COMMIT} does not compile for Apple Silicon: https://github.com/the-mac-job", result.stderr)
                cancelled = "run cancel 9 -R CarsonBurke/cagents" in (self.root / "gh.log").read_text().splitlines()
                self.assertEqual(cancelled, status == "in_progress")
        # The step runs only then, and that job of release.yml may cancel.
        self.assertIn(f"- name: {self.BROKEN}\n        if: ${{{{ failure() && steps.shard.outputs.broken == 'true' }}}}\n", macos_workflow())
        self.assertIn("    value: ${{ steps.build.outputs.broken }}\n", macos_shard_action())
        self.assertIn("      actions: write\n", jobs()["files"])
        self.assertIn(f"MACOS_BROKEN_STEP='{self.BROKEN}'\n", (ROOT / "scripts/release-actions").read_text())

    def test_a_part_says_whether_the_compiler_rejected_the_code(self):
        source = self.root / "source"
        (source / "scripts").mkdir(parents=True)
        (source / ".github").mkdir()
        shutil.copy2(ROOT / ".github/release-macos-steps", source / ".github")
        (source / "Cargo.toml").write_text('[workspace.package]\nversion = "0.2.5"\n[package]\nname = "cagents"\nversion = "0.2.5"\n')
        package = source / "scripts/package-macos"
        package.write_text('#!/bin/bash\ncat "$FIXTURE/said" >&2\nexit "$STATUS"\n')
        package.chmod(0o755)
        git = lambda *args: subprocess.run(["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", *args],
                                           cwd=source, check=True, text=True, capture_output=True).stdout.strip()
        git("init", "-q")
        git("add", ".")
        git("commit", "-qm", "source")
        rejected = "error[E0433]: failed to resolve: use of undeclared type `Ordering`\n"
        ended = "error: could not compile `cagents-ui` (lib) due to 1 previous error\n"
        for said, status, broken in (
            (rejected + ended, 101, True), (rejected + ended, 0, False),
            *((f"error[{code}]: about a crate built before\n" + rejected + ended, 101, False) for code in ("E0460", "E0463", "E0514", "E0786")),
            ("error: linking with `cc` failed: exit status: 1\n" + ended, 101, False),
            ("error: failed to write a.rmeta: No space left on device\n" + ended, 101, False),
            ("error: could not compile `cagents` (lib)\n\nCaused by:\n  (signal: 9, SIGKILL: kill)\n", 101, False),
        ):
            with self.subTest(said=said, status=status):
                (self.root / "said").write_text(said)
                output = self.root / "output"
                output.write_text("")
                result = subprocess.run([str(source / ".github/release-macos-steps"), "build-shard"], cwd=source, text=True,
                                        capture_output=True, timeout=HANG_GUARD, env={
                                            "PATH": f"{self.root}:{os.environ['PATH']}", "FIXTURE": str(self.root), "HOME": str(self.root),
                                            "STATUS": str(status), "SHARD": "ui", "COMMIT": git("rev-parse", "HEAD"),
                                            "RUNNER_TEMP": str(self.root), "GITHUB_OUTPUT": str(output)})
                self.assertEqual(result.returncode != 0, status != 0, result.stderr)
                self.assertIn(said, result.stdout)
                self.assertEqual(output.read_text(), "broken=true\n" if broken else "")

    def test_a_qualification_waits_for_the_mac_build_it_asked_for(self):
        self.assertIn("\nrun-name: Apple Silicon ${{ inputs.commit }} for run ${{ inputs.qualification }}\n", macos_workflow())
        nothing = self.artifacts((3, "macos-shard-ui-macos-15-1", 1))
        package = self.artifacts((5, "qualified-macos-ui-macos-15-1", 1), (4, "qualified-macos-core-macos-26-1", 2),
                                 (6, "release-warm-macos-15-ui", 3))
        # Not listed yet, no answer, still queued, building, and then there, before the run has ended.
        result, outputs = self.await_bundle({"workflow_runs": []}, "fails", self.build("queued"), nothing, {"jobs": []},
                                            self.build("in_progress"), "fails",
                                            # A failure of any other kind may be the Mac's, and its twin may still come.
                                            self.build("in_progress"), nothing, {"jobs": [self.mac_job("skipped")]},
                                            self.build("in_progress"), nothing, "fails", self.build("in_progress"), package,
                                            self.TIP, {"status": "ahead"})
        self.assertEqual((result.returncode, outputs), (0, {"run_id": "9", "artifact_id": "4"}), result.stderr)
        self.assertEqual(result.stdout.count("Waiting for"), 1)
        log = (self.root / "gh.log").read_text()
        self.assertIn("-f branch=main", log)
        self.assertIn(f"compare/{self.HEAD}...{'e' * 40}", log)
        # A tag named like the branch runs a workflow of its own.
        for relation in ("behind", "diverged"):
            result, outputs = self.await_bundle(self.build("completed"), package, self.TIP, {"status": relation})
            self.assertEqual((result.returncode, outputs), (1, {}))
            self.assertIn("not on main", result.stderr)
        # One that never starts is a failure, as nobody would know of it.
        result, outputs = self.await_bundle({"workflow_runs": []})
        self.assertEqual((result.returncode, outputs), (1, {}))
        self.assertIn("cannot find the run", result.stderr)

    def test_only_a_job_that_had_a_mac_fails_the_qualification(self):
        work = [{"name": "Set up job"}]
        never = {"name": "ui on macos-26", "conclusion": "cancelled", "steps": []}
        left = {"name": "ui on macos-15", "conclusion": "success", "steps": work}
        gone = self.artifacts((5, "qualified-macos-ui-macos-15-1", 1, True))
        for listed, failed in (([never, left], None), ([never], None),
                               ([never, left | {"conclusion": "failure"}], "ui on macos-15"),
                               ([never, left | {"conclusion": "timed_out"}], "ui on macos-15"),
                               ([never, left | {"conclusion": "cancelled"}], "ui on macos-15")):
            with self.subTest(listed=listed):
                result, outputs = self.await_bundle(self.build("completed"), gone, {"jobs": listed})
                self.assertEqual((result.returncode, outputs), (1 if failed else 0, {}))
                if failed:
                    self.assertIn(f"the Apple Silicon build failed ({failed}): https://github.com/", result.stderr)
                else:
                    self.assertTrue(result.stdout.startswith("::warning::GitHub had no Mac to give"), result.stdout)
                    self.assertIn(f"gh workflow run release.yml -R CarsonBurke/cagents --ref main -f commit={self.COMMIT}", result.stdout)
                # The run itself says the same.
                for answers in ([{"jobs": listed}], ["fails", {"jobs": listed}]):
                    result, _ = self.run_script([str(ROOT / "scripts/release-actions"), "macos-outcome", "9"], *answers, GH_TOKEN="fixture")
                    self.assertEqual((result.returncode, f"build failed ({failed})" in result.stderr),
                                     (1, True) if failed else (0, False), result.stderr)
        self.assertEqual(self.run_script([str(ROOT / "scripts/release-actions"), "macos-outcome", "9"], "fails",
                                         GH_TOKEN="fixture")[0].returncode, 1)
        for failed, status in (("false", 0), ("true", 1)):
            (self.root / "scripts").mkdir(exist_ok=True)
            (self.root / "scripts/release-actions").write_text("#!/bin/sh\n")
            (self.root / "scripts/release-actions").chmod(0o755)
            step = f"cd '{self.root}'\n" + workflow_step("Look at what the jobs did")
            result, _ = self.run_script(["bash", "-e", "-c", step], FAILED=failed)
            self.assertEqual(result.returncode, status, result.stderr)
        # The last job had no Mac. It is told apart from those, and counts when none of them shows a failure.
        last = {"name": "Fail if a job that had a Mac failed", "steps": work, "html_url": "https://github.com/the-last-job"}
        for listed, said in (([left | {"conclusion": "failure"}, last | {"conclusion": "failure"}], "build failed (ui on macos-15): "),
                             ([never, last | {"conclusion": "failure"}], "no job that had a Mac shows a failure: https://github.com/the-last-job"),
                             ([never, last | {"conclusion": "cancelled"}], "no job that had a Mac shows a failure: https://github.com/the-last-job"),
                             ([never, last | {"conclusion": "success"}], None), ([never, last | {"conclusion": "skipped"}], None)):
            with self.subTest(listed=listed):
                result, outputs = self.await_bundle(self.build("completed"), gone, {"jobs": listed})
                self.assertEqual((result.returncode, outputs), (1 if said else 0, {}), result.stderr)
                self.assertIn(said or "", result.stderr)
        self.assertIn(f"    name: {last['name']}\n", macos_workflow())
        outcome = jobs(macos_workflow())["outcome"]
        self.assertIn("    needs: [ui, ui-again, core, core-again]\n    if: ${{ !cancelled() && github.ref == 'refs/heads/main' }}\n", outcome)
        self.assertIn("          FAILED: ${{ contains(needs.*.outputs.failed, 'true') }}\n", outcome)
        self.assertNotIn("continue-on-error", outcome)
        # Not knowing why is no reason to pass.
        self.assertEqual(self.await_bundle(self.build("completed"), gone, "fails")[0].returncode, 1)


class ReleaseActions(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="cagents-release-actions-",
                                                     dir=os.environ.get("TMPDIR", "/var/tmp"))
        self.addCleanup(self.directory.cleanup)
        self.root = Path(self.directory.name)
        self.repo = self.root / "repo"
        self.origin = self.root / "origin.git"
        self.bin = self.root / "bin"
        for directory in (self.repo / "scripts", self.repo / ".github", self.repo / "src/update", self.bin, self.root / "scratch"):
            directory.mkdir(parents=True)
        self.tool(self.bin / "gh", GH)
        shutil.copy2(ROOT / "scripts/release-actions", self.repo / "scripts/release-actions")
        shutil.copy2(ROOT / ".github/release-macos-steps", self.repo / ".github/release-macos-steps")
        for name in ("release-github-tags.sh", "check-update-sources", "protocol_contract_source.py"):
            shutil.copy2(ROOT / "scripts" / name, self.repo / "scripts" / name)
        self.tool(self.repo / "scripts/release-metadata", METADATA)
        self.keys = {name: self.keygen(name) for name in ("security", "actions", "stranger")}

        self.git("init", "-q", "-b", "main")
        self.git("init", "-q", "--bare", str(self.origin), cwd=self.root)
        self.git("remote", "add", "origin", str(self.origin))
        self.release_commit("0.2.3", "security", generation=1)
        self.git("tag", "-a", "v0.2.3", "-m", "v0.2.3")
        self.published("v0.2.3")
        self.git("push", "-q", "origin", "main")

    def tool(self, path, text):
        path.write_text(text)
        path.chmod(0o755)

    def keygen(self, name):
        path = self.root / "keys" / name
        path.parent.mkdir(exist_ok=True)
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", name, "-f", str(path)], check=True)
        return Path(f"{path}.pub").read_text().strip()

    def git(self, *args, cwd=None):
        return subprocess.run(["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", *args],
                              cwd=cwd or self.repo, check=True, text=True, capture_output=True).stdout.strip()

    def release_commit(self, version, *trusted, generation=2, protocol=9, released=(), retired=(), repo=None):
        repo = repo or self.repo
        (repo / "Cargo.toml").write_text(f'[package]\nname = "cagents"\nversion = "{version}"\n')
        (repo / "src/update/feed.rs").write_text(
            f"const GENERATION: usize = {generation};\n" if generation > 1 else "// before generations\n")
        (repo / "src/update/release-keys.pub").write_text(
            "# Release keys.\n" + "".join(f"{self.keys[name]}\n" for name in trusted))
        (repo / "src/terminal").mkdir(exist_ok=True)
        (repo / "src/terminal/ipc.rs").write_text(f"pub const PROTOCOL_VERSION: u16 = {protocol};\n")
        (repo / "src/update/source.rs").write_text(
            "pub(crate) const RELEASED_SOURCES: &[ReleasedSource] = &[\n"
            + "".join(f'    ReleasedSource {{ protocol: {value}, release: "fixture" }},\n' for value in released)
            + "];\npub(crate) const RETIRED_SOURCES: &[(u16, &str)] = &[\n"
            + "".join(f'    ({value}, "fixture"),\n' for value in retired) + "];\n")
        self.git("add", "-A", cwd=repo)
        self.git("commit", "-q", "-m", f"release {version}", cwd=repo)
        return self.git("rev-parse", "HEAD", cwd=repo)

    def published(self, *tags):
        (self.root / "published").write_text("".join(f"{tag}\n" for tag in tags))
        for tag in tags:
            if self.git("tag", "--list", tag):
                self.git("push", "-q", "origin", f"refs/tags/{tag}")

    def run_actions(self, *args, actions="actions", trusted=("security", "actions"), env=None, stdin=None):
        environment = {
            **os.environ, "FIXTURE": str(self.root), "PATH": f"{self.bin}:{os.environ['PATH']}",
            "GITHUB_OUTPUT": str(self.root / "output"), "CAGENTS_SIGNING_SCRATCH": str(self.root / "scratch"),
            "RELEASE_SIGNING_PUBLIC_KEY": self.keys[actions] if actions else "",
            "RELEASE_TRUSTED_KEYS": "\n".join(self.keys[name] for name in trusted),
        }
        for name in ("GITHUB_SHA", "GITHUB_REPOSITORY_ID", "GITHUB_STEP_SUMMARY", "GIT_DIR", "GIT_WORK_TREE"):
            environment.pop(name, None)
        environment.update(env or {})
        (self.root / "output").unlink(missing_ok=True)
        return subprocess.run([str(self.repo / "scripts/release-actions"), *args], cwd=self.repo, env=environment,
                              input=stdin, text=True, capture_output=True, timeout=HANG_GUARD)

    def outputs(self):
        path = self.root / "output"
        return dict(line.split("=", 1) for line in path.read_text().splitlines()) if path.exists() else {}

    def tag(self, version, *trusted, generation=2, **sources):
        sha = self.release_commit(version, *trusted, generation=generation, **sources)
        self.git("tag", "-a", f"v{version}", "-m", f"v{version}")
        self.git("push", "-q", "origin", "main")
        return sha

    def install_release_workflow(self):
        path = self.repo / ".github/workflows/release.yml"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(workflow())

    def test_the_release_after_one_that_does_not_trust_the_actions_key_is_signed_locally(self):
        sha = self.tag("0.2.4", "security", "actions")
        result = self.run_actions("admit", "v0.2.4", env={"GITHUB_SHA": sha})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"version": "0.2.4", "commit": sha, "sign": "false"})
        self.assertIn("v0.2.4 begins trust generation 2", result.stdout)

    def test_a_release_whose_predecessor_trusts_the_actions_key_is_signed_in_actions(self):
        self.tag("0.2.4", "security", "actions")
        self.published("v0.2.3", "v0.2.4")
        self.install_release_workflow()
        sha = self.tag("0.2.5", "security", "actions")
        result = self.run_actions("admit", "v0.2.5", env={"GITHUB_SHA": sha})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"version": "0.2.5", "commit": sha, "sign": "true"})

    def test_a_direct_tag_dispatch_requires_the_desktop_assembly_command(self):
        self.tag("0.2.4", "security", "actions")
        self.published("v0.2.3", "v0.2.4")
        path = self.repo / ".github/workflows/release.yml"
        path.parent.mkdir(parents=True)
        path.write_text("jobs:\n  build-macos:\n    runs-on: macos-15\n")
        sha = self.tag("0.2.5", "security", "actions")
        # Main advancing to a capable workflow cannot qualify the earlier tag.
        self.install_release_workflow()
        self.git("add", ".github/workflows/release.yml")
        self.git("commit", "-qm", "assemble both desktop packages")
        self.git("push", "-q", "origin", "main")
        result = self.run_actions("admit", "v0.2.5", env={"GITHUB_SHA": sha})
        self.assertEqual(result.returncode, 1, result.stdout)
        self.assertIn("predates the combined desktop Release workflow", result.stderr)
        self.assertNotIn("sign", self.outputs())

    def test_a_release_from_0_2_20_on_needs_a_workflow_that_makes_the_file_lists(self):
        self.tag("0.2.4", "security", "actions")
        path = self.repo / ".github/workflows/release.yml"
        path.parent.mkdir(parents=True)
        path.write_text(re.sub(r"^ +scripts/release-files make .*\n", "", workflow(), flags=re.MULTILINE))
        before = self.tag("0.2.19", "security", "actions")
        self.install_release_workflow()
        after = self.tag("0.2.20", "security", "actions")
        for commit, version, accepted in ((before, "0.2.19", True), (before, "0.2.20", False), (after, "0.2.20", True)):
            with self.subTest(version=version, accepted=accepted):
                result = self.run_actions("require-desktop-source", commit, version)
                self.assertEqual(result.returncode, 0 if accepted else 1, result.stderr)
                self.assertEqual("predates the file lists" in result.stderr, not accepted)

    def test_from_0_2_22_on_a_release_says_where_its_notes_start(self):
        self.tag("0.2.21", "security", "actions")
        self.published("v0.2.3", "v0.2.21")
        (self.root / "leads").write_text("v0.2.21 release-metadata.json 0.2.21\n")
        self.install_release_workflow()
        older = self.tag("0.2.22", "security", "actions")
        result = self.run_actions("require-desktop-source", older, "0.2.22")
        self.assertEqual(result.returncode, 1)
        self.assertIn(f"{older} would start its notes at the tag before it", result.stderr)
        self.assertEqual(self.run_actions("require-desktop-source", older, "0.2.21").returncode, 0)
        script = self.repo / "scripts/release-metadata"
        script.parent.mkdir(exist_ok=True)
        shutil.copy2(ROOT / "scripts/release-metadata", script)
        sha = self.release_commit("0.2.22", "security", "actions")
        self.git("push", "-q", "origin", "main")
        self.assertEqual(self.run_actions("require-desktop-source", sha, "0.2.22").returncode, 0)
        for message, reason in (("v0.2.22", "the tag v0.2.22 doesn't say which release its notes start after"),
                                ("Notes-since: main", "cannot start after 'main'"),
                                ("Notes-since: v0.2.23", "cannot start after 'v0.2.23'"),
                                ("Notes-since: v0.2.22", "cannot start after 'v0.2.22'"),
                                ("Notes-since: v0.2.20", "v0.2.20, which is not among the tags here"),
                                ("Notes-since: v0.2.21\nNotes-since: none", "names more than one release"),
                                ("Notes-since: v0.2.21", None), ("Notes-since: none", None)):
            with self.subTest(message):
                self.git("tag", "-f", "-a", "v0.2.22", "-m", message)
                result = self.run_actions("admit", "v0.2.22")
                self.assertEqual(result.returncode, 1 if reason else 0, result.stderr)
                self.assertIn(reason or "", result.stderr)
                self.assertEqual("the notes of v0.2.22 could not be written" in result.stderr, bool(reason))
                self.assertEqual(self.outputs().get("sign"), None if reason else "true")

    def test_every_published_release_of_the_generation_must_trust_the_actions_key(self):
        # 0.2.5 adds the Actions key partway through generation 2; builds of
        # 0.2.4 still cannot verify a release signed by it alone.
        self.tag("0.2.4", "security")
        self.tag("0.2.5", "security", "actions")
        self.published("v0.2.3", "v0.2.4", "v0.2.5")
        self.tag("0.2.6", "security", "actions")
        result = self.run_actions("admit", "v0.2.6")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs()["sign"], "false")
        self.assertIn("v0.2.4 does not trust the Actions key", result.stdout)

    def test_a_tag_never_published_is_no_ones_build(self):
        self.tag("0.2.4", "security")
        self.tag("0.2.5", "security", "actions")
        self.published("v0.2.3", "v0.2.5")
        (self.root / "leads").write_text("v0.2.5 release-metadata.json 0.2.5\n")
        self.install_release_workflow()
        self.tag("0.2.6", "security", "actions")
        result = self.run_actions("admit", "v0.2.6")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs()["sign"], "true")
        # A published release missing here cannot be checked.
        self.git("tag", "-d", "v0.2.5")
        self.assertIn("the published v0.2.5 is not in this checkout", self.run_actions("admit", "v0.2.6").stderr)

    def test_a_published_release_from_a_maintenance_branch_still_reads_the_next(self):
        self.tag("0.2.4", "security")
        self.tag("0.2.5", "security", "actions")
        # v0.2.4 moves to a maintenance commit off main, outside 0.2.6's history.
        tagged = self.git("rev-parse", "v0.2.4^{commit}").strip()
        branch = self.git("commit-tree", f"{tagged}^{{tree}}", "-p", tagged, "-m", "set version 0.2.4").strip()
        self.git("tag", "-f", "-a", "v0.2.4", "-m", "v0.2.4", branch)
        self.published("v0.2.3", "v0.2.4", "v0.2.5")
        self.tag("0.2.6", "security", "actions")
        result = self.run_actions("admit", "v0.2.6")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs()["sign"], "false")
        self.assertIn("v0.2.4 does not trust the Actions key", result.stdout)

    def test_stale_local_release_tag_cannot_admit_signing(self):
        published = self.tag("0.2.4", "security")
        self.published("v0.2.3", "v0.2.4")
        candidate = self.tag("0.2.5", "security", "actions")
        self.git("tag", "-f", "v0.2.4", candidate)

        result = self.run_actions("admit", "v0.2.5")
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(f"the published v0.2.4 points to {published}, but the local tag points to {candidate}", result.stderr)
        self.assertNotIn("sign", self.outputs())

    def test_local_replacement_cannot_change_the_published_trust_keys(self):
        published = self.tag("0.2.4", "security")
        self.published("v0.2.3", "v0.2.4")
        candidate = self.tag("0.2.5", "security", "actions")
        self.git("replace", published, candidate)

        result = self.run_actions("admit", "v0.2.5")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("v0.2.4 does not trust the Actions key", result.stdout)
        self.assertEqual(self.outputs()["sign"], "false")

    def test_without_an_actions_key_every_release_is_signed_locally(self):
        self.tag("0.2.4", "security")
        result = self.run_actions("admit", "v0.2.4", actions=None)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs()["sign"], "false")

    def test_a_change_of_trusted_keys_is_not_signed_in_actions(self):
        self.tag("0.2.4", "security", "actions")
        self.published("v0.2.3", "v0.2.4")
        self.tag("0.2.5", "security", "actions", "stranger")
        result = self.run_actions("admit", "v0.2.5")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("lists other keys than RELEASE_TRUSTED_KEYS", result.stderr)
        self.assertNotIn("sign", self.outputs())
        # A release that drops the Actions key is signed locally instead.
        self.git("tag", "-d", "v0.2.5")
        self.tag("0.2.6", "security")
        result = self.run_actions("admit", "v0.2.6")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs()["sign"], "false")

    def test_a_release_that_begins_a_trust_generation_is_signed_locally(self):
        self.tag("0.2.4", "security", "actions")
        self.published("v0.2.3", "v0.2.4")
        self.tag("0.2.5", "security", "actions", generation=3)
        result = self.run_actions("admit", "v0.2.5")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs()["sign"], "false")
        self.assertIn("v0.2.5 begins trust generation 3", result.stdout)

    def test_a_release_that_leads_older_builds_on_in_place_of_a_failed_one_is_signed_locally(self):
        self.install_release_workflow()
        self.tag("0.2.4", "security", "actions")
        # 0.2.5 begins generation 3 and fails its canaries: a prerelease that nobody else was offered.
        self.tag("0.2.5", "security", "actions", generation=3)
        self.published("v0.2.3", "v0.2.4", "v0.2.5")
        (self.root / "held").write_text("v0.2.5\n")
        self.tag("0.2.6", "security", "actions", generation=3)
        result = self.run_actions("admit", "v0.2.6")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs()["sign"], "false")
        self.assertIn("No release that everybody was offered leads builds of trust generation 2 on, so v0.2.6 does",
                      result.stdout)
        # Once 0.2.6 is offered, Actions can sign again.
        self.published("v0.2.6", "v0.2.5", "v0.2.4", "v0.2.3")
        (self.root / "leads").write_text("v0.2.6 release-metadata-2.json 0.2.6\n")
        self.tag("0.2.7", "security", "actions", generation=3)
        result = self.run_actions("admit", "v0.2.7")
        self.assertEqual(self.outputs()["sign"], "true", result.stdout + result.stderr)
        # Nor does it sign after 0.2.6 is taken back, though 0.2.7, which names it, is still offered.
        self.published("v0.2.7", "v0.2.6", "v0.2.5", "v0.2.4", "v0.2.3")
        (self.root / "held").write_text("v0.2.5\nv0.2.6\n")
        (self.root / "leads").write_text("v0.2.7 release-metadata-2.json 0.2.6\n")
        self.tag("0.2.8", "security", "actions", generation=3)
        result = self.run_actions("admit", "v0.2.8")
        self.assertEqual(self.outputs()["sign"], "false", result.stdout + result.stderr)
        self.assertIn("leads builds of trust generation 2 on, so v0.2.8 does", result.stdout)

    def test_a_release_two_generations_after_the_last_offered_one_is_signed_locally(self):
        self.install_release_workflow()
        self.tag("0.2.4", "security", "actions")
        self.tag("0.2.5", "security", "actions", generation=3)
        self.published("v0.2.3", "v0.2.4", "v0.2.5")
        (self.root / "held").write_text("v0.2.5\n")
        self.tag("0.2.6", "security", "actions", generation=4)
        result = self.run_actions("admit", "v0.2.6")
        self.assertEqual(self.outputs()["sign"], "false", result.stdout + result.stderr)
        self.assertIn("v0.2.6 begins trust generation 4", result.stdout)

    def test_a_version_is_signed_once_and_only_after_every_published_one(self):
        self.tag("0.2.4", "security", "actions")
        self.published("v0.2.3", "v0.2.4")
        result = self.run_actions("admit", "v0.2.4")
        self.assertIn("published already", result.stderr)
        self.published("v0.2.3", "v0.3.0")
        result = self.run_actions("admit", "v0.2.4")
        self.assertIn("not newer than the published 0.3.0", result.stderr)
        self.assertEqual(self.outputs(), {})

    def test_companion_packages_must_declare_the_tag_version_too(self):
        for package in ("cagents-host", "cagents-cli"):
            with self.subTest(package=package):
                manifest = self.repo / "crates" / package / "Cargo.toml"
                manifest.parent.mkdir(parents=True)
                manifest.write_text(f'[package]\nname = "{package}"\nversion = "0.2.3"\n')
                self.release_commit("0.2.4", "security", "actions")
                self.git("tag", "-f", "-a", "v0.2.4", "-m", "v0.2.4")
                self.git("push", "-q", "origin", "main")
                result = self.run_actions("admit", "v0.2.4")
                self.assertIn(f"crates/{package}/Cargo.toml at v0.2.4 declares 0.2.3, not 0.2.4", result.stderr)
                manifest.unlink()

    def test_the_browser_host_declares_the_tag_version_from_0_2_16(self):
        manifest = self.repo / "crates/cagents-browser/Cargo.toml"
        manifest.parent.mkdir(parents=True)
        manifest.write_text('[package]\nname = "cagents-browser"\nversion = "0.2.7"\n')
        # Tags cut before it shipped keep the crate's own version.
        self.tag("0.2.15", "security", "actions")
        self.published("v0.2.3")
        result = self.run_actions("admit", "v0.2.15")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.tag("0.2.16", "security", "actions")
        result = self.run_actions("admit", "v0.2.16")
        self.assertIn("crates/cagents-browser/Cargo.toml at v0.2.16 declares 0.2.7, not 0.2.16", result.stderr)

    def test_a_tag_must_be_a_commit_on_main_that_declares_its_version(self):
        self.git("checkout", "-q", "-b", "side")
        self.release_commit("0.2.4", "security", "actions")
        self.git("tag", "-a", "v0.2.4", "-m", "v0.2.4")
        result = self.run_actions("admit", "v0.2.4")
        self.assertIn("not a commit on main", result.stderr)
        self.git("checkout", "-q", "main")
        self.git("tag", "-a", "v0.2.5", "-m", "v0.2.5")
        result = self.run_actions("admit", "v0.2.5")
        self.assertIn("Cargo.toml at v0.2.5 declares 0.2.3, not 0.2.5", result.stderr)
        sha = self.tag("0.2.6", "security", "actions")
        result = self.run_actions("admit", "v0.2.6", env={"GITHUB_SHA": "0" * 40})
        self.assertIn(f"v0.2.6 resolves to {sha}", result.stderr)
        self.assertIn("not a release tag", self.run_actions("admit", "v0.2.6-rc1").stderr)

    def test_a_tag_that_drops_a_published_live_update_source_is_not_admitted(self):
        self.tag("0.2.4", "security", "actions", protocol=10, retired=(9,))
        for actions in ("actions", None):
            with self.subTest(actions=actions):
                result = self.run_actions("admit", "v0.2.4", actions=actions)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("v0.2.3 published protocol 9, which is retired in this release", result.stderr)
                self.assertIn("v0.2.4 drops a published live-update source", result.stderr)
                self.assertEqual(self.outputs(), {})
        self.git("tag", "-d", "v0.2.4")
        self.tag("0.2.4", "security", "actions", protocol=10, released=(9,))
        result = self.run_actions("admit", "v0.2.4")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs()["commit"], self.git("rev-parse", "HEAD"))

    def test_require_update_sources_reads_each_published_release_from_github(self):
        # A maintenance release this checkout has neither the tag nor the commit of.
        clone = self.root / "maintenance"
        self.git("clone", "-q", "-b", "main", str(self.origin), str(clone), cwd=self.root)
        self.release_commit("0.2.4", "security", protocol=10, repo=clone)
        self.git("tag", "-a", "v0.2.4", "-m", "v0.2.4", cwd=clone)
        self.git("push", "-q", "origin", "v0.2.4", cwd=clone)
        maintenance = self.git("rev-parse", "v0.2.4^{commit}", cwd=clone)
        # A later release does not read this one.
        (self.root / "published").write_text("update-status\nv0.2.3\nv0.2.4\nv0.3.0\n")
        sha = self.release_commit("0.2.5", "security", protocol=11, released=(9,), retired=(10,))
        result = self.run_actions("require-update-sources", sha, "0.2.5")
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertEqual(self.git("cat-file", "-t", maintenance), "commit")
        self.assertIn("v0.2.4 published protocol 10, which is retired in this release", result.stderr)
        self.assertNotIn("v0.2.3", result.stderr)
        self.assertNotIn("v0.3.0", self.log_gh())
        self.assertEqual(self.git("tag", "--list", "v0.2.4"), "")
        sha = self.release_commit("0.2.5", "security", protocol=11, released=(9, 10))
        result = self.run_actions("require-update-sources", sha, "0.2.5")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Every published release can start a live update by protocol", result.stdout)
        # A local tag that differs from GitHub's cannot stand in for it.
        self.git("tag", "-a", "v0.2.4", "-m", "v0.2.4", sha)
        sha = self.release_commit("0.2.5", "security", protocol=11, released=(9,), retired=(10,))
        self.assertIn("v0.2.4 published protocol 10", self.run_actions("require-update-sources", sha, "0.2.5").stderr)

    def test_require_live_sources_keeps_every_published_release_whatever_the_version(self):
        # A maintenance release this checkout has neither the tag nor the commit of.
        clone = self.root / "maintenance"
        self.git("clone", "-q", "-b", "main", str(self.origin), str(clone), cwd=self.root)
        self.release_commit("0.2.4", "security", protocol=10, repo=clone)
        self.git("tag", "-a", "v0.2.4", "-m", "v0.2.4", cwd=clone)
        self.git("push", "-q", "origin", "v0.2.4", cwd=clone)
        maintenance = self.git("rev-parse", "v0.2.4^{commit}", cwd=clone)
        (self.root / "published").write_text("update-status\nv0.2.3\nv0.2.4\n")
        # Main still declaring a published version, as between a publication
        # and its bump, is no exemption.
        sha = self.release_commit("0.2.4", "security", protocol=11, released=(9,), retired=(10,))
        result = self.run_actions("require-live-sources", sha)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertEqual(self.git("cat-file", "-t", maintenance), "commit")
        self.assertIn("v0.2.4 published protocol 10, which is retired in this release", result.stderr)
        self.assertIn("this source drops a published live-update source", result.stderr)
        # A full checkout stays full.
        self.assertEqual(self.git("rev-parse", "--is-shallow-repository"), "false")
        # One API request lists the releases; their tags come from origin.
        self.assertEqual(self.log_gh().count("release list"), 1)
        self.assertNotIn("git/ref", self.log_gh())
        sha = self.release_commit("0.2.4", "security", protocol=11, released=(9, 10))
        result = self.run_actions("require-live-sources", sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("Every published release can start a live update by protocol", result.stdout)

    def log_gh(self):
        return (self.root / "gh.log").read_text()

    RUST_LANES = lane_manifest.GITHUB_LANES

    def test_rust_test_lanes_match_lane_manifest_github_lanes(self):
        script = (ROOT / "scripts/release-actions").read_text()
        match = re.search(r"^RUST_TEST_LANES=\(([^)]+)\)$", script, re.MULTILINE)
        self.assertIsNotNone(match)
        self.assertEqual(tuple(match.group(1).split()), lane_manifest.GITHUB_LANES)

    def test_rust_ignored_paths_match_rust_compile_workflow(self):
        compile_workflow = (ROOT / ".github/workflows/rust-compile.yml").read_text()
        block = compile_workflow.split("paths-ignore:\n", 1)[1].split("\n\n", 1)[0]
        ignored = [line.strip().lstrip("- ").strip('"') for line in block.splitlines() if line.strip().startswith("-")]
        self.assertEqual(ignored, ["docs/**.md", "website/**", "mobile/**"])
        script = (ROOT / "scripts/release-actions").read_text()
        self.assertIn("docs/*.md|website/*|mobile/*) return 0 ;;", script)

    def rust_run(self, sha, run_id, *, event="workflow_run", conclusion="success", status="completed",
                 head_sha=None, head_branch="main", repo_id=94, head_repo_id=94, title=None,
                 path=".github/workflows/rust.yml", html_url=None):
        if title is None:
            title = f"Rust at {sha}" if event == "workflow_run" else "Rust"
        return {
            "id": run_id, "path": path, "event": event, "status": status, "conclusion": conclusion,
            "head_branch": head_branch, "head_sha": head_sha or sha, "display_title": title,
            "html_url": f"https://github.com/CarsonBurke/cagents/actions/runs/{run_id}" if html_url is None else html_url,
            "repository": {"id": repo_id}, "head_repository": {"id": head_repo_id},
        }

    def write_rust_jobs(self, run_id, lane_conclusions=None, *, extra_jobs=()):
        if lane_conclusions is None:
            lane_conclusions = dict.fromkeys(self.RUST_LANES, "success")
        jobs = [{"name": f"Rust {lane}", "status": "completed", "conclusion": conclusion}
                for lane, conclusion in lane_conclusions.items()]
        jobs.extend(extra_jobs)
        (self.root / f"rust-jobs-{run_id}").write_text(json.dumps({"jobs": jobs}))

    def test_require_tests_accepts_passing_six_lane_github_rust_run_and_refuses_incomplete_or_foreign_runs(self):
        sha = self.tag("0.2.5", "security", "actions")
        other_sha = "a" * 40
        rust_runs = self.root / "rust-runs"

        # API error reading runs exits 1, not 3.
        self.assertEqual(self.run_actions("require-tests", sha).returncode, 1, "API error")

        # Malformed JSON or non-array workflow_runs/jobs exits 1, not 3.
        rust_runs.write_text('{"message": "not runs"}')
        self.assertEqual(self.run_actions("require-tests", sha).returncode, 1, "missing workflow_runs array")
        rust_runs.write_text("{not json")
        self.assertEqual(self.run_actions("require-tests", sha).returncode, 1, "malformed runs JSON")
        rust_runs.write_text(json.dumps({"workflow_runs": [self.rust_run(sha, 98)]}))
        (self.root / "rust-jobs-98").write_text('{"message": "not jobs"}')
        self.assertEqual(self.run_actions("require-tests", sha).returncode, 1, "missing jobs array")

        # Missing, failed, cancelled, dispatched, fork, wrong-repo, wrong-workflow, wrong-branch,
        # mismatched display_title, incomplete 4-lane, duplicate/in-progress jobs, and all-skipped
        # runs are all refused with exit 3.
        refused_cases = (
            ("empty", [], {}),
            ("failed", [self.rust_run(sha, 10, conclusion="failure")], {}),
            ("in_progress", [self.rust_run(sha, 11, status="in_progress", conclusion=None)], {}),
            ("workflow_dispatch", [self.rust_run(sha, 12, event="workflow_dispatch", title=f"Rust at {sha}")],
             {12: (dict.fromkeys(self.RUST_LANES, "success"), ())}),
            ("fork", [self.rust_run(sha, 13, head_repo_id=99)],
             {13: (dict.fromkeys(self.RUST_LANES, "success"), ())}),
            ("wrong_repo_id", [self.rust_run(sha, 131, repo_id=99)],
             {131: (dict.fromkeys(self.RUST_LANES, "success"), ())}),
            ("wrong_workflow_path", [self.rust_run(sha, 132, path=".github/workflows/other.yml")],
             {132: (dict.fromkeys(self.RUST_LANES, "success"), ())}),
            ("other_branch", [self.rust_run(sha, 14, head_branch="feature")],
             {14: (dict.fromkeys(self.RUST_LANES, "success"), ())}),
            ("head_sha_only_on_workflow_run",
             [self.rust_run(other_sha, 15, head_sha=sha, title=f"Rust at {other_sha}")],
             {15: (dict.fromkeys(self.RUST_LANES, "success"), ())}),
            ("only_four_lanes", [self.rust_run(sha, 16)],
             {16: (dict.fromkeys(("cli", "editor", "ui", "host"), "success"), ())}),
            ("all_six_skipped", [self.rust_run(sha, 17)],
             {17: (dict.fromkeys(self.RUST_LANES, "skipped"), ())}),
            ("one_lane_cancelled", [self.rust_run(sha, 18)],
             {18: (dict.fromkeys(self.RUST_LANES, "success") | {"cef": "cancelled"}, ())}),
            ("duplicate_lane_job", [self.rust_run(sha, 181)],
             {181: (dict.fromkeys(self.RUST_LANES, "success"),
                    ({"name": "Rust cef", "status": "in_progress", "conclusion": None},))}),
            ("in_progress_lane_job", [self.rust_run(sha, 182)],
             {182: (dict.fromkeys(("cli", "editor", "ui", "host", "dictate"), "success"),
                    ({"name": "Rust cef", "status": "in_progress", "conclusion": None},))}),
        )
        for label, runs, run_jobs in refused_cases:
            with self.subTest(case=label):
                rust_runs.write_text(json.dumps({"workflow_runs": runs}))
                for run_id, (conclusions, extra) in run_jobs.items():
                    self.write_rust_jobs(run_id, conclusions, extra_jobs=extra)
                result = self.run_actions("require-tests", sha)
                self.assertEqual(result.returncode, 3, f"{label}: {result.stderr}")
                self.assertIn("has no passing GitHub Rust run covering all six lanes", result.stderr)

        # Passing 6-lane workflow_run (including with a newer head_sha, ", where it compiles",
        # skipped unchanged lanes, or an older passing run behind a newer all-skipped run)
        # and passing 6-lane push run all exit 0.
        accepted_cases = (
            ("workflow_run_newer_head_sha",
             [self.rust_run(sha, 20, head_sha=other_sha)],
             {20: dict.fromkeys(self.RUST_LANES, "success")}),
            ("where_it_compiles_all_green",
             [self.rust_run(sha, 21, title=f"Rust at {sha}, where it compiles")],
             {21: dict.fromkeys(self.RUST_LANES, "success")}),
            ("unchanged_lanes_skipped",
             [self.rust_run(sha, 22)],
             {22: dict.fromkeys(self.RUST_LANES, "success") | {"cef": "skipped", "dictate": "skipped"}}),
            ("older_passing_behind_newer_all_skipped",
             [self.rust_run(sha, 221), self.rust_run(sha, 222)],
             {221: dict.fromkeys(self.RUST_LANES, "success"),
              222: dict.fromkeys(self.RUST_LANES, "skipped")}),
            ("push_event",
             [self.rust_run(sha, 23, event="push")],
             {23: dict.fromkeys(self.RUST_LANES, "success")}),
        )
        for label, runs, run_jobs in accepted_cases:
            with self.subTest(case=label):
                rust_runs.write_text(json.dumps({"workflow_runs": runs}))
                for run_id, conclusions in run_jobs.items():
                    self.write_rust_jobs(run_id, conclusions)
                result = self.run_actions("require-tests", sha)
                self.assertEqual(result.returncode, 0, f"{label}: {result.stderr}")

        # Missing jobs response for a matching run is an API error (exit 1), not exit 3.
        rust_runs.write_text(json.dumps({"workflow_runs": [self.rust_run(sha, 99)]}))
        self.assertEqual(self.run_actions("require-tests", sha).returncode, 1)

    def test_require_tests_paginates_rust_runs_and_inherits_across_paths_ignore_commits(self):
        tested_sha = self.tag("0.2.5", "security", "actions")
        # A release-summary commit touching only website/releases.json and a docs/*.md commit
        # never trigger rust-compile.yml and inherit their tested parent's passing verdict.
        website = self.repo / "website/releases.json"
        website.parent.mkdir(parents=True, exist_ok=True)
        website.write_text('[{"tag": "v0.2.5"}]\n')
        self.git("add", "website/releases.json")
        self.git("commit", "-qm", "docs(release): add v0.2.5 summary")
        summary_sha = self.git("rev-parse", "HEAD")

        doc = self.repo / "docs/sub/guide.md"
        doc.parent.mkdir(parents=True, exist_ok=True)
        doc.write_text("# Guide\n")
        self.git("add", "docs/sub/guide.md")
        self.git("commit", "-qm", "docs: add guide")
        doc_sha = self.git("rev-parse", "HEAD")

        # Touching a non-ignored file alongside website/ does NOT inherit the parent's verdict.
        (self.repo / "src/extra.rs").write_text("// code\n")
        website.write_text('[{"tag": "v0.2.5", "extra": true}]\n')
        self.git("add", "src/extra.rs", "website/releases.json")
        self.git("commit", "-qm", "feat: code and summary")
        code_sha = self.git("rev-parse", "HEAD")

        # Put 100 unrelated runs on page 1 and the passing run for tested_sha on page 2.
        unrelated = [self.rust_run("b" * 40, 1000 + i) for i in range(100)]
        (self.root / "rust-runs").write_text(json.dumps({"workflow_runs": unrelated}))
        (self.root / "rust-runs-page-2").write_text(json.dumps({"workflow_runs": [self.rust_run(tested_sha, 500)]}))
        self.write_rust_jobs(500)

        for sha in (tested_sha, summary_sha, doc_sha):
            result = self.run_actions("require-tests", sha)
            self.assertEqual(result.returncode, 0, f"{sha}: {result.stderr}")
        refused = self.run_actions("require-tests", code_sha)
        self.assertEqual(refused.returncode, 3, refused.stderr)

        # test-verdicts resolves both summary_sha and doc_sha to tested_sha and paginates to page 2.
        verdicts = self.run_actions("test-verdicts", summary_sha, doc_sha, code_sha)
        self.assertEqual(verdicts.returncode, 0, verdicts.stderr)
        self.assertEqual(json.loads(verdicts.stdout), {"verdicts": {
            summary_sha: True, doc_sha: True, code_sha: None,
        }})
        # record-tests posts the status against summary_sha with tested_sha's passing run URL.
        recorded = self.run_actions("record-tests", summary_sha)
        self.assertEqual(recorded.returncode, 0, recorded.stderr)
        self.assertIn(f"/statuses/{summary_sha} -f context=cagents/fw16-tests -f state=success "
                      f"-f description=Every Rust test lane passed on GitHub "
                      f"-f target_url=https://github.com/CarsonBurke/cagents/actions/runs/500",
                      self.log_gh())

    def test_record_tests_takes_verdict_from_github_rust_run_and_records_status(self):
        sha = "a" * 40
        rust_runs = self.root / "rust-runs"
        rust_runs.write_text(json.dumps({"workflow_runs": [self.rust_run(sha, 30, conclusion="failure")]}))
        result = self.run_actions("record-tests", sha)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("has no passing GitHub Rust run covering all six lanes", result.stderr)
        self.assertNotIn(f"/statuses/{sha}", self.log_gh())

        rust_runs.write_text(json.dumps({"workflow_runs": [self.rust_run(sha, 31)]}))
        self.write_rust_jobs(31)
        result = self.run_actions("record-tests", sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"/statuses/{sha} -f context=cagents/fw16-tests -f state=success "
                      f"-f description=Every Rust test lane passed on GitHub "
                      f"-f target_url=https://github.com/CarsonBurke/cagents/actions/runs/31",
                      self.log_gh())
        # Empty html_url omits target_url cleanly.
        rust_runs.write_text(json.dumps({"workflow_runs": [self.rust_run(sha, 32, html_url="")]}))
        self.write_rust_jobs(32)
        result = self.run_actions("record-tests", sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"/statuses/{sha} -f context=cagents/fw16-tests -f state=success "
                      f"-f description=Every Rust test lane passed on GitHub\n",
                      self.log_gh())
        (self.root / "status-write-fails").touch()
        result = self.run_actions("record-tests", sha)
        self.assertIn("cannot record the GitHub test status", result.stderr)

    def test_test_verdicts_reports_pass_fail_and_pending_from_one_rust_runs_read(self):
        passed_sha, failed_sha, timed_out_sha, startup_sha, pending_sha, four_lane_sha = (
            "1" * 40, "2" * 40, "5" * 40, "6" * 40, "3" * 40, "4" * 40,
        )
        (self.root / "rust-runs").write_text(json.dumps({"workflow_runs": [
            self.rust_run(passed_sha, 40, conclusion="failure"),
            self.rust_run(passed_sha, 41, conclusion="success"),
            self.rust_run(failed_sha, 42, conclusion="failure"),
            self.rust_run(timed_out_sha, 45, conclusion="timed_out"),
            self.rust_run(startup_sha, 46, conclusion="startup_failure"),
            self.rust_run(pending_sha, 43, status="in_progress", conclusion=None),
            self.rust_run(four_lane_sha, 44, conclusion="success"),
        ]}))
        self.write_rust_jobs(41)
        self.write_rust_jobs(44, dict.fromkeys(("cli", "editor", "ui", "host"), "success"))
        result = self.run_actions("test-verdicts", passed_sha, failed_sha, timed_out_sha,
                                  startup_sha, pending_sha, four_lane_sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(json.loads(result.stdout), {"verdicts": {
            passed_sha: True, failed_sha: False, timed_out_sha: False,
            startup_sha: False, pending_sha: None, four_lane_sha: None,
        }})
        self.assertEqual(self.log_gh().count("actions/workflows/rust.yml/runs"), 1)
        self.assertNotEqual(self.run_actions("test-verdicts", "not-a-sha").returncode, 0)
        (self.root / "rust-runs").unlink()
        self.assertNotEqual(self.run_actions("test-verdicts", passed_sha).returncode, 0)

    def landed(self):
        """A new commit of main, which only origin has yet."""
        self.git("commit", "-q", "--allow-empty", "-m", "land")
        self.git("push", "-q", "origin", "HEAD:refs/heads/main")
        return self.git("rev-parse", "HEAD")

    def qualification(self, sha, run_id, *, attempt=1, status="completed", conclusion="success", title="Release", made=()):
        """A qualification run whose artifacts are MADE, as (name, ID) pairs; its jobs are for `files_job`."""
        self.write_artifacts(run_id, *(self.artifact(sha, run_id, name, number) for name, number in made))
        return {
            "id": run_id, "run_attempt": attempt, "path": ".github/workflows/release.yml",
            "head_branch": "main", "head_sha": sha, "event": "workflow_dispatch",
            "status": status, "conclusion": conclusion if status == "completed" else None,
            "repository": {"id": 94}, "head_repository": {"id": 94}, "display_title": title,
        }

    def whole(self, sha, run_id, *, attempt=1, first=100, **run):
        """A run that kept a complete bundle, whose IDs are FIRST and the next."""
        self.files_job(sha, run_id, attempt=attempt)
        return self.qualification(sha, run_id, attempt=attempt, made=self.complete(attempt, first), **run)

    def complete(self, attempt, first):
        return ((f"qualified-release-{attempt}", first), (f"qualified-release-metadata-{attempt}", first + 1))

    def artifact(self, sha, run_id, name, number):
        return {"id": number, "name": name, "expired": False,
                "workflow_run": {"id": run_id, "head_sha": sha, "head_branch": "main",
                                 "repository_id": 94, "head_repository_id": 94}}

    def files_job(self, sha, run_id, conclusion="success", *, attempt=1, status="completed", listed=True):
        jobs = [{"name": "Qualify the Linux bundle", "status": "completed", "conclusion": "success", "head_sha": sha}]
        if listed:
            jobs.append({"name": "Compress the files updates fetch", "status": status, "conclusion": conclusion, "head_sha": sha})
        (self.root / f"prepared-jobs-{run_id}-{attempt}").write_text(json.dumps({"total_count": len(jobs), "jobs": jobs}))

    def write_runs(self, *runs):
        (self.root / "prepared-runs").write_text(json.dumps({"workflow_runs": runs}))

    def write_artifacts(self, run_id, *artifacts):
        (self.root / f"prepared-artifacts-{run_id}").write_text(json.dumps({"artifacts": artifacts}))

    def find_bundle(self, sha):
        (self.root / "gh.log").unlink(missing_ok=True)
        return self.run_actions("complete-bundle", sha, env={"GITHUB_REPOSITORY_ID": "94"})

    def assert_no_bundle(self, sha, reason):
        result = self.find_bundle(sha)
        self.assertEqual((result.returncode, self.outputs()), (1, {}), result.stdout)
        self.assertIn(f"{sha} has no complete bundle: {reason}; ", result.stderr)
        self.assertIn(f"gh workflow run release.yml -R CarsonBurke/cagents --ref main -f commit={sha} -f verify_macos=true",
                      result.stderr)

    NEVER_BUILT = "no recent qualification run on GitHub has built it"

    def list_commits(self, *only, repository_id="94"):
        listed = self.run_actions("qualified-commits", *only, env={"GITHUB_REPOSITORY_ID": repository_id})
        self.assertEqual(listed.returncode, 0, listed.stderr)
        return listed.stdout.splitlines()

    def test_the_complete_bundle_is_found_with_its_metadata_from_the_attempt_that_made_it(self):
        sha = self.landed()
        # Attempt 3 ran only a job that no bundle needs, so it kept none of its own.
        self.files_job(sha, 27, attempt=2)
        self.write_runs(self.qualification(sha, 27, attempt=3, conclusion="failure", made=(
            *self.complete(1, 301), *self.complete(2, 401), ("qualified-linux-1", 101), ("qualified-macos-2", 201))))
        result = self.find_bundle(sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"run_id": "27", "artifact_id": "401", "metadata_artifact_id": "402"})
        self.assertIn(f"The complete bundle of {sha} is from qualification run 27, attempt 2.", result.stdout)
        self.assertIn("release.yml/runs -f branch=main -f event=workflow_dispatch -F per_page=100", self.log_gh())

        # A tenth attempt is newer than a second, and one half without the other is no bundle.
        self.files_job(sha, 27, attempt=10)
        self.write_runs(self.qualification(sha, 27, attempt=10, made=(
            *self.complete(2, 401), *self.complete(10, 501), ("qualified-release-11", 601))))
        self.assertEqual(self.find_bundle(sha).returncode, 0)
        self.assertEqual(self.outputs()["artifact_id"], "501")

    def test_what_is_not_a_complete_bundle_fails_and_says_what_it_lacks(self):
        sha = self.landed()
        page = "https://github.com/CarsonBurke/cagents/actions/runs/27"
        job = 'the job "Compress the files updates fetch" of its qualification run'
        built = (("qualified-linux-1", 101),)
        whole = self.complete(1, 301)

        def refuse(reason, made, *, listed=True, status="completed", **files):
            with self.subTest(reason=reason, made=made):
                self.files_job(sha, 27, listed=listed, **files)
                self.write_runs(self.qualification(sha, 27, status=status, made=made))
                self.assert_no_bundle(sha, reason)
                self.assertEqual(self.list_commits(), [f"{sha}\tfalse\t{reason}"])

        refuse(f"its qualification run made no Apple Silicon bundle ({page})", built)
        for half in whole:
            refuse(f"its qualification run made no Apple Silicon bundle ({page})", (*built, half))
        refuse(f"{job} ended failure ({page})", built, conclusion="failure")
        refuse(f"{job} ended cancelled ({page})", (*built, *whole), conclusion="cancelled")
        refuse(f"{job} has not finished ({page})", built, status="in_progress", listed=False)
        refuse(f"its qualification run has no job \"Compress the files updates fetch\" ({page})", built, listed=False)

        # A run that has built nothing says nothing.
        self.write_runs(self.qualification(sha, 27, status="in_progress"))
        self.assert_no_bundle(sha, self.NEVER_BUILT)
        self.assertEqual(self.list_commits(), [])
        self.write_runs()
        self.assert_no_bundle(sha, self.NEVER_BUILT)

        # The newest run says what is lacking, and an older complete one is all a commit needs.
        self.files_job(sha, 28, "failure")
        newer = self.qualification(sha, 28, conclusion="failure", made=(("qualified-linux-1", 102),))
        self.files_job(sha, 27)
        self.write_runs(self.qualification(sha, 27, made=built), newer)
        self.assert_no_bundle(sha, f"{job} ended failure ({page[:-2]}28)")
        self.write_runs(self.whole(sha, 27, first=301), newer)
        self.assertEqual(self.find_bundle(sha).returncode, 0)
        self.assertEqual(self.outputs()["run_id"], "27")
        self.assertEqual(self.list_commits(), [f"{sha}\ttrue"])

    def test_only_this_repositorys_runs_and_artifacts_of_main_count(self):
        sha = self.landed()
        run = self.whole(sha, 27)
        for field, invalid in {
            "head_sha": "0" * 40, "head_branch": "feature", "event": "push", "path": ".github/workflows/other.yml",
            "repository": {"id": 95}, "head_repository": {"id": 95}, "display_title": f"Qualify {sha[:12]}",
            # It waits for its turn, and has made nothing.
            "status": "pending",
        }.items():
            with self.subTest(field=field):
                self.write_runs(run | {field: invalid})
                self.assert_no_bundle(sha, self.NEVER_BUILT)
                self.assertNotIn("/actions/runs/", self.log_gh())

        self.write_runs(run)
        bundle, metadata = (self.artifact(sha, 27, name, number) for name, number in self.complete(1, 100))
        source = bundle["workflow_run"]
        for change in ({"expired": True}, *({"workflow_run": source | wrong} for wrong in (
                {"id": 28}, {"head_sha": "0" * 40}, {"head_branch": "feature"}, {"repository_id": 95}, {"head_repository_id": 95}))):
            for artifacts in ((bundle | change, metadata), (bundle, metadata | change)):
                with self.subTest(change=change):
                    self.write_artifacts(27, *artifacts)
                    self.assert_no_bundle(sha, self.NEVER_BUILT)
        # Two of one name: nothing says which was checked.
        self.write_artifacts(27, bundle, bundle | {"id": 102}, metadata)
        self.assert_no_bundle(sha, self.NEVER_BUILT)
        self.write_artifacts(27, bundle, metadata)
        self.assertEqual(self.find_bundle(sha).returncode, 0)

    def test_a_run_at_a_tag_named_main_is_none_of_main(self):
        self.git("commit", "-q", "--allow-empty", "-m", "changes the workflow and never lands")
        stray = self.git("rev-parse", "HEAD")
        self.git("tag", "main")
        self.git("push", "-q", "origin", "refs/tags/main")
        self.git("reset", "-q", "--hard", "HEAD^")
        sha = self.landed()
        # GitHub shows it like one of the branch.
        self.write_runs(self.whole(stray, 27, title=f"Qualify {sha}"))
        self.assert_no_bundle(sha, self.NEVER_BUILT)
        self.assertEqual(self.list_commits(), [])

    def test_a_run_named_for_a_commit_counts_for_it_and_not_for_the_one_it_ran_at(self):
        sha, ran_at = self.landed(), self.landed()
        named = self.whole(ran_at, 27, title=f"Qualify {sha}")
        self.write_runs(named)
        self.assertEqual(self.find_bundle(sha).returncode, 0)
        self.assertEqual(self.outputs()["run_id"], "27")
        self.assert_no_bundle(ran_at, self.NEVER_BUILT)
        self.assertEqual(self.list_commits(), [f"{sha}\ttrue"])
        # Another run at the same tip, naming nothing, counts for the tip alone.
        self.write_runs(named, self.whole(ran_at, 28, first=200))
        for commit, run in ((sha, "27"), (ran_at, "28")):
            with self.subTest(commit=commit[0]):
                self.assertEqual(self.find_bundle(commit).returncode, 0)
                self.assertEqual(self.outputs()["run_id"], run)
        self.assertEqual(self.list_commits(), [f"{ran_at}\ttrue", f"{sha}\ttrue"])
        self.assertEqual(self.list_commits(sha), [f"{sha}\ttrue"])

        run = self.whole(sha, 27)
        for title in ("", None, "Qualify", f"Qualify {sha[:39]}", f"Qualify {sha} ", f"Qualify {sha}0", f"qualify {sha}",
                      f"Qualify {sha}\nRelease", "release", f"Release {sha}"):
            with self.subTest(title=title):
                self.write_runs(run | {"display_title": title})
                self.assert_no_bundle(sha, self.NEVER_BUILT)
                self.assertEqual(self.list_commits(), [])

    def test_only_a_commit_a_release_could_still_use_is_qualified(self):
        self.install_release_workflow()
        older = self.release_commit("0.2.4", "security", "actions")
        released = self.tag("0.2.5", "security", "actions")
        candidate = self.release_commit("0.2.6", "security", "actions")
        tip = self.release_commit("0.2.7", "security", "actions")
        self.git("checkout", "-q", "-b", "side", candidate)
        side = self.release_commit("0.2.8", "security", "actions")
        self.git("checkout", "-q", "main")

        def qualify(commit, ref="refs/heads/main", running=tip):
            result = self.run_actions("require-qualifiable", commit, env={"GITHUB_REF": ref, "GITHUB_SHA": running})
            return result.returncode, result.stderr

        # The newest release's own commit is one: its tag signs nothing until the bundle is there.
        for commit in (released, candidate, tip):
            self.assertEqual(qualify(commit), (0, ""))
        for commit, reason in ((older, f"{older} is in v0.2.5 already"), (side, "is not on main"),
                               ("0" * 40, "is not on main"), (candidate[:12], "needs a full commit SHA"),
                               ("main", "needs a full commit SHA")):
            with self.subTest(reason=reason):
                code, error = qualify(commit)
                self.assertEqual(code, 1)
                self.assertIn(reason, error)
        self.assertIn("only a run on main", qualify(candidate, ref="refs/heads/side")[1])

        # The newest release is the highest version, not the last name, and only a version's tag is a release.
        self.git("tag", "v0.2.10", candidate)
        self.git("tag", "v0.2.9", older)
        self.git("tag", "v9-preview", tip)
        code, error = qualify(released)
        self.assertEqual(code, 1)
        self.assertIn(f"{released} is in v0.2.10 already", error)
        self.assertEqual(qualify(tip), (0, ""))

        for name in ("release.yml", "release-macos.yml"):
            path = self.repo / ".github/workflows" / name
            path.write_text((path.read_text() if path.exists() else "") + "# changed\n")
            self.git("add", str(path))
            self.git("commit", "-qm", "change the release workflow")
            changed = self.git("rev-parse", "HEAD")
            code, error = qualify(tip, running=changed)
            self.assertEqual(code, 1)
            self.assertIn(f"{name} at {tip} is not the workflow running", error)
            self.assertEqual(qualify(changed, running=changed), (0, ""))
            tip = changed

        # The workflow checks out no file of an older commit, and need not fetch one to refuse it.
        self.git("config", "uploadpack.allowFilter", "true")
        whole, partial = self.repo, self.root / "partial"
        subprocess.run(["git", "clone", "-q", "--filter=blob:none", f"file://{whole}", partial], check=True, capture_output=True)
        subprocess.run(["git", "-C", partial, "remote", "set-url", "origin", "/nowhere"], check=True)
        self.repo = partial
        self.addCleanup(setattr, self, "repo", whole)
        self.assertEqual(qualify(tip, running=tip), (0, ""))
        code, error = qualify(candidate, running=tip)
        self.assertEqual((code, error.count("\n")), (1, 1), error)
        self.assertIn("is not the workflow running", error)

    def test_an_api_failure_is_not_an_answer(self):
        sha = self.landed()
        run = self.qualification(sha, 27, made=self.complete(1, 100))
        for missing, reason in (("prepared-jobs-27-1", "cannot list the jobs of qualification run 27 attempt 1"),
                                ("prepared-artifacts-27", "cannot list the artifacts of qualification run 27"),
                                ("prepared-runs", "cannot list the qualification runs of main")):
            with self.subTest(missing=missing):
                self.write_runs(run)
                (self.root / missing).unlink(missing_ok=True)
                for command in (("complete-bundle", sha), ("qualified-commits",)):
                    result = self.run_actions(*command, env={"GITHUB_REPOSITORY_ID": "94"})
                    self.assertEqual((result.returncode, result.stdout, self.outputs()), (1, "", {}))
                    self.assertIn(reason, result.stderr)

    def test_the_commits_listed_are_the_newest_and_their_reading_is_bounded(self):
        waiting = [self.qualification("4" * 40, 200 + n, status="pending") for n in range(30)]
        cancelled = [self.qualification("5" * 40, 150 + n, conclusion="cancelled") for n in range(20)]
        partial = self.landed()
        self.files_job(partial, 110)
        runs = [*waiting, *cancelled, self.qualification(partial, 110, made=(("qualified-linux-1", 1),))]
        good = [self.landed() for _ in range(11)]
        for n, sha in enumerate(good):
            runs.append(self.whole(sha, 100 - n, first=10 * (n + 1)))
        self.write_runs(*reversed(runs))
        (self.root / "gh.log").unlink(missing_ok=True)
        lines = self.list_commits()
        # Ten complete ones are as many as a cut looks among; the rest are not read. The
        # newest may all have failed their tests, which run beside this.
        self.assertEqual([line.split("\t")[:2] for line in lines],
                         [[partial, "false"], *([sha, "true"] for sha in good[:10])])
        self.assertNotIn("/actions/runs/90/", self.log_gh())
        # Nor are those that wait or were cancelled.
        self.assertNotRegex(self.log_gh(), r"/actions/runs/(2\d\d|15\d|16\d)/")
        # Also with GITHUB_REPOSITORY_ID unset, as in a cut on somebody's computer.
        self.assertEqual(self.list_commits(repository_id=""), lines)

        # However many runs made nothing, only so many are read.
        self.write_runs(*(self.qualification(partial, 300 + n, conclusion="failure") for n in range(40)), runs[-1])
        (self.root / "gh.log").unlink(missing_ok=True)
        self.assertEqual(self.list_commits(), [])
        self.assertEqual(self.log_gh().count("/artifacts"), 25)

    def write_linux_fixture(self, dist, sha, *, appimage=True, notes=None):
        shutil.copy2(ROOT / "scripts/release-metadata", self.repo / "scripts/release-metadata")
        dist.mkdir()
        editor = f"ceditor-{VERSION}-{TARGET}.tar.gz"
        for name in (f"cagents-{VERSION}-{TARGET}.tar.gz", f"cagents_{VERSION}_amd64.deb",
                     f"cagents-{VERSION}-sizes.txt", "install.sh",
                     editor, *(APPIMAGES if appimage else ())):
            (dist / name).write_bytes(b"qualified artifact\n")
        checksum_file(dist, "SHA256SUMS-ceditor", (editor,))
        checksum_file(dist, "SHA256SUMS", (path.name for path in dist.iterdir()))
        self.run_metadata("write", "--dir", str(dist), "--version", VERSION, "--source-commit", sha,
                          "--protocol", "218", *(('--notes', str(notes)) if notes else ()), check=True)

    def write_macos_fixture(self, dist):
        dist.mkdir()
        members = (f"cagents-{VERSION}-aarch64-apple-darwin.tar.gz", "install-macos.sh", *DISK_IMAGES)
        for name in members:
            (dist / name).write_bytes(b"verified Apple Silicon fixture bytes\n")
        checksum_file(dist, "SHA256SUMS-macos", members)
        return members

    def run_metadata(self, *args, check=False):
        return subprocess.run(["scripts/release-metadata", *args], cwd=self.repo, text=True, capture_output=True,
                              check=check, timeout=HANG_GUARD)

    def run_step(self, name, sha, **overrides):
        environment = {**os.environ, "RUNNER_TEMP": str(self.root), "GITHUB_WORKSPACE": str(self.repo),
                       "GITHUB_OUTPUT": str(self.root / "output"), "VERSION": VERSION, "COMMIT": sha, **overrides}
        (self.root / "output").unlink(missing_ok=True)
        return subprocess.run(["bash", "-eo", "pipefail", "-c", workflow_step(name)], cwd=self.repo, env=environment,
                              text=True, capture_output=True, timeout=HANG_GUARD)

    def test_a_tag_signs_the_bundles_metadata_with_the_notes_as_they_are_now(self):
        self.git("tag", "v0.2.2")
        self.git("commit", "-qm", "feat: shipped on the maintenance branch", "--allow-empty")
        fork = self.git("rev-parse", "HEAD")
        maintenance = self.git("commit-tree", f"{fork}^{{tree}}", "-p", fork, "-m", "fix: maintenance only")
        self.git("tag", "-fa", "v0.2.3", "-m", "maintenance release", maintenance)
        self.git("commit", "-qm", "fix(update): verify a release before offering it", "--allow-empty")
        sha = self.git("rev-parse", "HEAD")
        notes = self.root / "old-notes.md"
        notes.write_text("Notes from its qualification\n")
        self.write_linux_fixture(self.root / "linux-dist", sha, notes=notes)
        self.write_macos_fixture(self.root / "macos-dist")
        (self.root / "files").mkdir()
        joined = self.run_step("Join both platforms' files into the complete bundle", sha)
        self.assertEqual(joined.returncode, 0, joined.stderr)
        metadata = self.root / "metadata/release-metadata.json"
        metadata.parent.mkdir()
        shutil.copy2(self.root / "complete/release-metadata.json", metadata)
        original = json.loads(metadata.read_bytes())
        name = "Refresh the release notes in the metadata"
        result = self.run_step(name, sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        refreshed = json.loads(metadata.read_bytes())
        self.assertEqual(refreshed, original | {"notes": "### Fixed\n- Verify a release before offering it\n"})
        # That of another commit is refused.
        self.assertNotEqual(self.run_step(name, fork).returncode, 0)
        self.assertEqual(json.loads(metadata.read_bytes()), refreshed)

    def test_a_linux_bundle_must_have_the_two_appimages(self):
        sha = self.git("rev-parse", "HEAD")
        lacking = self.root / "lacking"
        self.write_linux_fixture(lacking, sha, appimage=False)
        self.tool(self.repo / "scripts/build-release-linux", "#!/bin/bash\n"
                  '[[ $# == 6 && $1 == --ref && $2 == "$COMMIT" && $3 == --output && $5 == --assemble-shards'
                  ' && $6 == "$SHARDS_DIR" ]] || exit 9\n'
                  'cp -r -- "$BUNDLE" "$4"\n')
        name = "Build, package and smoke-test the release source"
        shards = str(self.root / "shards")
        result = self.run_step(name, sha, REF=sha, DIST=str(self.root / "incomplete"), BUNDLE=str(lacking), SHARDS_DIR=shards)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(APPIMAGES[0], result.stderr)

        complete = self.root / "valid-linux"
        self.write_linux_fixture(complete, sha)
        result = self.run_step(name, sha, REF=sha, DIST=str(self.root / "complete"), BUNDLE=str(complete), SHARDS_DIR=shards)
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_the_file_lists_are_made_and_checked_of_the_archives_the_run_has(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_linux_fixture(self.root / "linux-dist", sha)
        self.tool(self.repo / "scripts/release-files", '#!/bin/bash\nprintf "%s\\n" "$*" >> "$RUNNER_TEMP/files.log"\n')
        archives = [str(self.root / f"linux-dist/cagents-{VERSION}-{TARGET}.tar.gz"),
                    str(self.root / f"macos-dist/cagents-{VERSION}-aarch64-apple-darwin.tar.gz")]
        for macos, count in (("success", 2), ("skipped", 1)):
            with self.subTest(macos=macos):
                result = self.run_step("Make and check the file lists and pieces", sha, MACOS=macos)
                self.assertEqual(result.returncode, 0, result.stderr)
                source = f"--source-commit {sha} --protocol 218"
                files, taken = self.root / "files", " ".join(archives[:count])
                self.assertEqual((self.root / "files.log").read_text().splitlines(),
                                 [f"make {source} --output {files} {taken}", f"check {source} --files {files} {taken}"])
                self.assertEqual("::notice::This run has no Apple Silicon archive" in result.stdout, count == 1)
                files.rmdir()
                (self.root / "files.log").unlink()

    def test_macos_packages_the_exact_source_and_its_version(self):
        packager = self.repo / "scripts/package-macos"
        self.tool(packager, "#!/bin/sh\n"
                  'test ! -e .git || exit 9\n'
                  'if [ "$1" = --stage-only ]; then\n'
                  '  printf "%s\\n" "$VERSION" "$SOURCE_DATE_EPOCH" "$1" "$2" "$3" "$4" '
                  '"${GHOSTTY_VT_CACHE_DIR-UNSET}" "${CAGENTS_SHERPA_ONNX_CACHE_DIR-UNSET}"\n'
                  'elif [ "$1" = --prebuilt ]; then\n'
                  '  for b in cagents cagentsd cagents-ui cagents-dictate; do test -x "$2/$b" || exit 11; done\n'
                  '  printf "%s\\n" "$VERSION" "$SOURCE_DATE_EPOCH" "$1" "$2" "$3" "$4" "$5"\n'
                  'else\n'
                  '  test "$#" = 3 && test "$1" = --dmg && test "$2" = --output || exit 9\n'
                  '  printf "%s\\n" "$VERSION" "$SOURCE_DATE_EPOCH" "$3"\n'
                  'fi\n')
        sha = self.release_commit(VERSION, "actions")
        packager.write_text("#!/bin/sh\nexit 9\n")
        step = "Build and inspect the Apple Silicon package and disk image"
        self.assertNotEqual(self.run_step(step, "a" * 40).returncode, 0)
        scratch = self.root / "whole"
        scratch.mkdir()
        result = self.run_step(step, sha, RUNNER_TEMP=str(scratch))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines(), [VERSION, self.git("show", "-s", "--format=%ct", sha),
                                                      str(scratch / "macos-dist")])
        self.assertEqual(self.outputs(), {"version": VERSION})

        # Exercise the PREBUILT_DIR (sharded assembly) branch, including chmod 0755 from 0644.
        prebuilt_scratch = self.root / "sharded-macos-assembly"
        prebuilt_dir = prebuilt_scratch / "macos-prebuilt"
        prebuilt_dir.mkdir(parents=True)
        for name in ("cagents", "cagentsd", "cagents-ui", "cagents-dictate"):
            binary = prebuilt_dir / name
            binary.write_text("#!/bin/sh\n")
            binary.chmod(0o644)
        assembled = self.run_step(step, sha, RUNNER_TEMP=str(prebuilt_scratch),
                                  PREBUILT_DIR=str(prebuilt_dir))
        self.assertEqual(assembled.returncode, 0, assembled.stderr)
        self.assertEqual(assembled.stdout.splitlines(), [
            VERSION, self.git("show", "-s", "--format=%ct", sha),
            "--prebuilt", str(prebuilt_dir), "--dmg", "--output", str(prebuilt_scratch / "macos-dist"),
        ])
        self.assertEqual(self.outputs(), {"version": VERSION})

        # Exercise the Build Apple Silicon release shard step for both ui and core.
        shard_step = "Build Apple Silicon release shard"
        for shard, ghostty, sherpa in (
            ("ui", "", ""),
            ("core", str(self.root / "gcache"), str(self.root / "scache")),
        ):
            with self.subTest(shard=shard):
                scratch = self.root / f"shard-{shard}"
                scratch.mkdir()
                result = self.run_step(shard_step, sha, RUNNER_TEMP=str(scratch),
                                       SHARD=shard, GHOSTTY_VT_CACHE_DIR=ghostty,
                                       CAGENTS_SHERPA_ONNX_CACHE_DIR=sherpa)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.splitlines(), [
                    VERSION, self.git("show", "-s", "--format=%ct", sha),
                    "--stage-only", str(scratch / "macos-shard"), "--subset", shard,
                    ghostty or "UNSET", sherpa or "UNSET",
                ])

    def test_macos_verifies_the_mounted_inputs_and_detaches_on_failure(self):
        sha = self.git("rev-parse", "HEAD")
        dist = self.root / "macos-dist"
        members = self.write_macos_fixture(dist)
        first_launch = self.repo / "packaging/macos/first-launch"
        first_launch.parent.mkdir(parents=True)
        first_launch.write_text("fixture first launch\n")
        image = self.root / "disk-image"
        contents = image / "Cagents.app/Contents"
        resources = contents / "Resources"
        resources.mkdir(parents=True)
        (contents / "MacOS").mkdir()
        self.tool(contents / "MacOS/Cagents", "#!/bin/sh\nexit 0\n")
        (image / "Applications").symlink_to("/Applications")
        (resources / "release-version").write_text(f"{VERSION}\n")
        shutil.copy2(first_launch, resources / "first-launch")
        for name in members[:2]:
            shutil.copy2(dist / name, resources / name)
        (resources / "SHA256SUMS-macos").write_text("".join(
            f"{hashlib.sha256((resources / name).read_bytes()).hexdigest()}  {name}\n" for name in members[:2]))

        self.tool(self.bin / "hdiutil", "#!/bin/bash\n"
                  'if [[ $1 == attach && $2 == -readonly && $5 == -mountpoint && -f $7 ]]; then\n'
                  '    cp -a "$IMAGE/." "$6"\n'
                  'elif [[ $1 == detach && -d $2 ]]; then\n'
                  '    printf "detached\\n" >> "$MOUNTS"\n'
                  'else exit 9; fi\n')
        self.tool(self.bin / "codesign", "#!/bin/bash\n"
                  '[[ $1 == --verify && $2 == --strict && ( -d $3 || ( $3 == *.dmg && ! -e $UNSIGNED ) ) ]]\n')
        mounts = self.root / "mounts"
        env = {"IMAGE": str(image), "MOUNTS": str(mounts), "UNSIGNED": str(self.root / "unsigned"),
               "PATH": f"{self.bin}:{os.environ['PATH']}"}
        step = "Verify the mounted disk image"
        result = self.run_step(step, sha, **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        # An unsigned image is refused before it is mounted.
        (self.root / "unsigned").touch()
        self.assertNotEqual(self.run_step(step, sha, **env).returncode, 0)
        (self.root / "unsigned").unlink()
        (resources / "SHA256SUMS-macos").write_text("wrong embedded checksum\n")
        result = self.run_step(step, sha, **env)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        (dist / DISK_IMAGES[1]).write_bytes(b"changed alias")
        result = self.run_step(step, sha, **env)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        checksum_file(dist, "SHA256SUMS-macos", members)
        result = self.run_step(step, sha, **env)
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn("differ", result.stdout)
        self.assertEqual(mounts.read_text().splitlines(), ["detached", "detached"])

    def test_assembly_verifies_complete_alias_and_checksum_sets_and_keeps_inputs_intact(self):
        sha = self.git("rev-parse", "HEAD")
        linux, macos, output = (self.root / name for name in ("linux-dist", "macos-dist", "complete"))
        self.write_linux_fixture(linux, sha)
        members = self.write_macos_fixture(macos)
        (self.root / "files").mkdir()
        step = "Join both platforms' files into the complete bundle"

        for label, removed in (("both DMG names", DISK_IMAGES), ("the entire macOS set", (*members, "SHA256SUMS-macos"))):
            with self.subTest(omission=label):
                backups = {name: (macos / name).read_bytes() for name in removed}
                for name in removed:
                    (macos / name).unlink()
                result = self.run_step(step, sha)
                self.assertNotEqual(result.returncode, 0, result.stdout)
                self.assertIn("missing assets", result.stderr)
                self.assertFalse(output.exists())
                for name, content in backups.items():
                    (macos / name).write_bytes(content)

        (macos / DISK_IMAGES[1]).write_bytes(b"different disk image")
        checksum_file(macos, "SHA256SUMS-macos", members)
        result = self.run_step(step, sha)
        self.assertIn("differs from", result.stderr)
        self.assertFalse(output.exists())
        (macos / DISK_IMAGES[1]).write_bytes((macos / DISK_IMAGES[0]).read_bytes())
        result = self.run_step(step, sha)
        self.assertIn("checksum verification failed: SHA256SUMS-macos", result.stderr)
        self.assertFalse(output.exists())
        checksum_file(macos, "SHA256SUMS-macos", members)

        raw_linux = (linux / "release-metadata.json").read_bytes()
        result = self.run_step(step, sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        args = ("--version", VERSION, "--source-commit", sha, "--require-assets", "desktop")
        checked = self.run_metadata("check", "--dir", str(output), *args, check=True)
        self.assertEqual(checked.stdout, result.stdout)
        self.assertEqual((linux / "release-metadata.json").read_bytes(), raw_linux)
        combined = json.loads((output / "release-metadata.json").read_bytes())
        self.assertEqual([target["os"] for target in combined["targets"]], ["linux", "macos"])
        for original in (linux, macos):
            for path in original.iterdir():
                if path.name != "release-metadata.json":
                    self.assertEqual((output / path.name).read_bytes(), path.read_bytes())

        key = (self.root / "keys/actions").read_text()
        refused = self.run_actions("sign", str(linux), VERSION, sha, env={"RELEASE_SIGNING_KEY": key})
        self.assertIn("missing assets", refused.stderr)
        signed = self.run_actions("sign", str(output), VERSION, sha, env={"RELEASE_SIGNING_KEY": key})
        self.assertEqual(signed.returncode, 0, signed.stderr)
        self.assertEqual(self.outputs(), {"metadata_sha256": checked.stdout.strip()})
        self.assertEqual(self.run_metadata("check", "--dir", str(output), *args, check=True).stdout, checked.stdout)

    def test_sign_signs_the_checked_metadata_with_the_actions_key(self):
        dist = self.root / "dist"
        dist.mkdir()
        metadata = dist / "release-metadata.json"
        metadata.write_text('{"version":"0.2.5"}\n')
        key = (self.root / "keys/actions").read_text()
        result = self.run_actions("sign", str(dist), "0.2.5", "a" * 40, env={"RELEASE_SIGNING_KEY": key})
        self.assertEqual(result.returncode, 0, result.stderr)
        allowed = self.root / "allowed"
        allowed.write_text(f'cagents-release namespaces="cagents-release" {self.keys["actions"]}\n')
        with metadata.open("rb") as stdin:
            subprocess.run(["ssh-keygen", "-q", "-Y", "verify", "-f", str(allowed), "-I", "cagents-release",
                            "-n", "cagents-release", "-s", f"{metadata}.sig"], stdin=stdin, check=True,
                           capture_output=True)
        self.assertEqual(list((self.root / "scratch").iterdir()), [], "the key outlived the signing")
        # The files themselves are elsewhere: publication compares each with what is signed here.
        self.assertIn(f"release-metadata check-listed --metadata {metadata} --version 0.2.5 --source-commit {'a' * 40}\n",
                      (self.root / "calls.log").read_text())
        self.assertIn("signed already", self.run_actions("sign", str(dist), "0.2.5", "a" * 40,
                                                         env={"RELEASE_SIGNING_KEY": key}).stderr)

    def test_sign_refuses_a_bundle_that_does_not_match_or_a_key_that_is_not_the_public_one(self):
        dist = self.root / "dist"
        dist.mkdir()
        (dist / "release-metadata.json").write_text('{"version":"0.2.5"}\n')
        stranger = (self.root / "keys/stranger").read_text()
        result = self.run_actions("sign", str(dist), "0.2.5", "a" * 40, env={"RELEASE_SIGNING_KEY": stranger})
        self.assertIn("does not verify with RELEASE_SIGNING_PUBLIC_KEY", result.stderr)
        self.assertFalse((dist / "release-metadata.json.sig").exists())
        (self.root / "bundle-mismatch").touch()
        result = self.run_actions("sign", str(dist), "0.2.5", "a" * 40, env={"RELEASE_SIGNING_KEY": stranger})
        self.assertIn("the metadata does not list the complete bundle of this version and commit", result.stderr)
        self.assertFalse((dist / "release-metadata.json.sig").exists())
        self.assertEqual(list((self.root / "scratch").iterdir()), [])

    def test_keygen_stores_a_key_no_output_shows_and_refuses_to_replace_it(self):
        (self.root / "secrets").mkdir()
        (self.root / "secrets/RELEASE_KEYGEN_TOKEN").write_text("token")
        result = self.run_actions("keygen", actions=None, env={"GH_TOKEN": "token"})
        self.assertEqual(result.returncode, 0, result.stderr)
        private = (self.root / "secrets/RELEASE_SIGNING_KEY").read_text()
        self.assertIn("OPENSSH PRIVATE KEY", private)
        self.assertNotIn(private.splitlines()[1], result.stdout + result.stderr)
        self.assertFalse((self.root / "secrets/RELEASE_KEYGEN_TOKEN").exists())
        self.assertIn("--env release", (self.root / "gh.log").read_text())
        key = self.root / "stored"
        key.write_text(private)
        key.chmod(0o600)
        public = subprocess.run(["ssh-keygen", "-y", "-f", str(key)], check=True, text=True,
                                capture_output=True).stdout.split()[:2]
        self.assertEqual((self.root / "variables/RELEASE_SIGNING_PUBLIC_KEY").read_text(), " ".join(public))
        self.assertEqual((self.root / "variables/RELEASE_TRUSTED_KEYS").read_text().splitlines(),
                         sorted([" ".join(self.keys["security"].split()[:2]), " ".join(public)]))
        self.assertIn(f"{' '.join(public)} cagents-release-actions", result.stdout)
        self.assertEqual(list((self.root / "scratch").iterdir()), [])
        (self.root / "secrets/RELEASE_KEYGEN_TOKEN").write_text("token")
        result = self.run_actions("keygen", actions=None, env={"GH_TOKEN": "token"})
        self.assertIn("has a signing key already", result.stderr)
        self.assertEqual((self.root / "secrets/RELEASE_SIGNING_KEY").read_text(), private)
        # Refused or failed, the token does not outlive the run.
        self.assertFalse((self.root / "secrets/RELEASE_KEYGEN_TOKEN").exists())

    def test_keygen_stops_when_it_cannot_tell_whether_a_key_exists(self):
        (self.root / "secrets").mkdir()
        (self.root / "secrets/RELEASE_KEYGEN_TOKEN").write_text("token")
        (self.root / "list-fails").touch()
        result = self.run_actions("keygen", actions=None, env={"GH_TOKEN": "token"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("cannot list the release environment secrets", result.stderr)
        self.assertFalse((self.root / "secrets/RELEASE_SIGNING_KEY").exists())
        self.assertFalse((self.root / "secrets/RELEASE_KEYGEN_TOKEN").exists())
        self.assertIn("secret delete RELEASE_KEYGEN_TOKEN --env release-keygen", (self.root / "gh.log").read_text())

    def test_status_keygen_stores_a_key_for_statuses_beside_that_of_releases(self):
        (self.root / "environment").write_text('{"deployment_branch_policy": {"custom_branch_policies": true}}')
        (self.root / "policies").write_text('{"branch_policies": [{"name": "main", "type": "branch"}]}')
        secrets = self.root / "secrets"
        secrets.mkdir()
        (secrets / "RELEASE_SIGNING_KEY").write_text("the release key")

        def run():
            (secrets / "RELEASE_KEYGEN_TOKEN").write_text("token")
            result = self.run_actions("status-keygen", actions=None, env={"GH_TOKEN": "token"})
            self.assertFalse((secrets / "RELEASE_KEYGEN_TOKEN").exists())
            self.assertEqual(list((self.root / "scratch").iterdir()), [])
            return result

        # Never into an environment that any branch can use, or that is not there.
        (self.root / "policies").rename(self.root / "kept")
        self.assertIn('cannot read which branches may use', run().stderr)
        (self.root / "policies").write_text('{"branch_policies": []}')
        self.assertIn("must be for the branch main alone", run().stderr)
        (self.root / "kept").rename(self.root / "policies")
        (self.root / "list-fails").touch()
        self.assertIn("cannot list the update-status environment secrets", run().stderr)
        (self.root / "list-fails").unlink()
        self.assertFalse((secrets / "UPDATE_STATUS_SIGNING_KEY").exists())

        result = run()
        self.assertEqual(result.returncode, 0, result.stderr)
        private = (secrets / "UPDATE_STATUS_SIGNING_KEY").read_text()
        self.assertIn("OPENSSH PRIVATE KEY", private)
        self.assertNotIn(private.splitlines()[1], result.stdout + result.stderr)
        self.assertIn("secret set UPDATE_STATUS_SIGNING_KEY --env update-status", (self.root / "gh.log").read_text())
        key = self.root / "stored"
        key.write_text(private)
        key.chmod(0o600)
        public = subprocess.run(["ssh-keygen", "-y", "-f", str(key)], check=True, text=True,
                                capture_output=True).stdout.split()[:2]
        self.assertIn(f"scripts/release-status delegate '{' '.join(public)}' --key KEY", result.stdout)
        # What releases may trust stays as it is.
        self.assertFalse((self.root / "variables").exists())
        self.assertEqual((secrets / "RELEASE_SIGNING_KEY").read_text(), "the release key")
        self.assertIn("the update-status environment has a signing key already", run().stderr)
        self.assertEqual((secrets / "UPDATE_STATUS_SIGNING_KEY").read_text(), private)

    def test_the_key_workflow_makes_either_key_and_only_from_main(self):
        workflow = (ROOT / ".github/workflows/release-signing-key.yml").read_text()
        self.assertIn("        options:\n          - keygen\n          - status-keygen\n        default: keygen\n", workflow)
        self.assertIn("    if: github.ref == 'refs/heads/main'\n", workflow)
        self.assertIn("          COMMAND: ${{ inputs.command }}\n        run: scripts/release-actions \"$COMMAND\"", workflow)

    def test_the_steps_whose_failure_ends_a_ship_are_those_of_the_rust_workflows(self):
        for workflow, names in (("rust-compile", ("Check and lint every target", "Check the executable as it ships")),
                                ("rust", ("Build and lint", "Test"))):
            text = (ROOT / f".github/workflows/{workflow}.yml").read_text()
            for name in names:
                self.assertIn(f"      - name: {name}\n", text)
                self.assertIn(f'"{name}"', (ROOT / "scripts/release-actions").read_text())

    def test_release_actions_avoids_bash4_features_for_macos_bash32(self):
        # macOS runners invoke scripts/release-actions with system Bash 3.2,
        # which rejects Bash 4+ features like associative arrays (-A), namerefs
        # (-n), case attributes (-l/-u), mapfile, and readarray.
        pattern = re.compile(
            r"^\s*(?:(?:declare|local|typeset)\s+(?:-[A-Za-z]+\s+)*-[A-Za-z]*[Anlu]\b|(?:mapfile|readarray)\b)",
            re.MULTILINE,
        )
        for relpath in ("scripts/release-actions", "scripts/release-github-tags.sh"):
            text = (ROOT / relpath).read_text(encoding="utf-8")
            self.assertIsNone(
                pattern.search(text),
                f"{relpath} must stay compatible with macOS Bash 3.2",
            )


class ReleaseWarm(unittest.TestCase):
    """Exercise release warm-start (`scripts/release-warm` and `scripts/warm_target.py`):
    exported-source dating, builder invalidation and trust boundaries."""

    HOUR = 3600 * 10 ** 9

    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="release-warm-")
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.repo = self.root / "repo"
        self.repo.mkdir()
        self.now = 10 ** 18
        self.runs = {}
        self.git("init", "-q", "-b", "main")
        self.write({"Cargo.toml": "v1\n", "src/lib.rs": "a\n", "src/unchanged.rs": "u\n"})

    def git(self, *args):
        return subprocess.run(
            ["git", "-C", str(self.repo), "-c", "user.name=t", "-c", "user.email=t@example.invalid",
             "-c", "commit.gpgsign=false", *args],
            check=True, capture_output=True, text=True,
        ).stdout.strip()

    def write(self, files):
        for rel, content in files.items():
            path = self.repo / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "change")
        return self.git("rev-parse", "HEAD")

    def fake_github(self):
        runs = self.runs

        class Fake:
            workflow = warm_target.RELEASE_WORKFLOW

            def newest(self, lane, branch):
                if lane not in runs:
                    raise warm_target.Cold(f"no {lane}")
                return runs[lane]

            def download(self, kept, path):
                import zipfile
                with zipfile.ZipFile(path, "w") as packed:
                    for file in kept.iterdir():
                        packed.write(file, file.name)

        return Fake()

    def test_release_warm_dates_exported_source_reuses_target_and_invalidates_on_builder_change(self):
        from unittest import mock
        sha1 = self.git("rev-parse", "HEAD")
        with mock.patch.object(warm_target.time, "time_ns", lambda: self.now):
            t1, s1 = self.root / "t1", self.root / "s1/warm.json"
            said1 = warm_target.start(
                self.repo, t1, s1, "macos-15-ui", self.fake_github(),
                renews=True, ref=sha1, date_root=False, builder="rustc-1.93 sdk-15", check_settings=False,
            )
            self.assertIn("building from nothing", said1)
            (t1 / "release").mkdir(parents=True)
            artifact = t1 / "release/cagents-ui"
            artifact.write_text("bin")
            os.utime(artifact, ns=(self.now + 10, self.now + 10))
            (t1 / "cargo-timings").mkdir()
            (t1 / "cargo-timings/report.html").write_text("timing")
            kept1 = self.root / "kept-1"
            warm_target.keep(t1, s1, kept1, sha1, left_out=("cargo-timings", "cargo-timings/*"))
            self.runs["macos-15-ui"] = kept1

            self.now += self.HOUR
            sha2 = self.write({"src/lib.rs": "b\n"})
            t2, s2 = self.root / "t2", self.root / "s2/warm.json"
            said2 = warm_target.start(
                self.repo, t2, s2, "macos-15-ui", self.fake_github(),
                renews=True, ref=sha2, date_root=False, builder="rustc-1.93 sdk-15", check_settings=False,
            )
            self.assertIn(f"starting from main's output at {sha1}", said2)
            self.assertTrue((t2 / "release/cagents-ui").is_file())
            self.assertFalse((t2 / "cargo-timings").exists())

            # Exported source gets dated via `scripts/release-warm date`: unchanged files stay older
            # than the cached binary, while modified src/lib.rs is newer.
            exported = self.root / "export"
            exported.mkdir()
            archive = subprocess.run(["git", "-C", str(self.repo), "archive", sha2], check=True, capture_output=True)
            subprocess.run(["tar", "-xmf", "-", "-C", str(exported)], input=archive.stdout, check=True)
            res = subprocess.run(
                [sys.executable, "-I", "-B", str(ROOT / "scripts/release-warm"), "date", str(exported), str(s2)],
                capture_output=True, text=True, timeout=30,
            )
            self.assertEqual(res.returncode, 0, res.stderr)
            built_ns = (t2 / "release/cagents-ui").stat().st_mtime_ns
            self.assertLess((exported / "src/unchanged.rs").stat().st_mtime_ns, built_ns)
            self.assertLess((exported / "Cargo.toml").stat().st_mtime_ns, built_ns)
            self.assertGreater((exported / "src/lib.rs").stat().st_mtime_ns, built_ns)

            # A builder change refuses without unpacking, and a cold start clears any
            # pre-existing target directory.
            t4, s4 = self.root / "t4", self.root / "s4/warm.json"
            t4.mkdir()
            (t4 / "stale").write_text("old")
            with mock.patch.object(warm_target, "unpack", wraps=warm_target.unpack) as unpack_spy:
                said4 = warm_target.start(
                    self.repo, t4, s4, "macos-15-ui", self.fake_github(),
                    renews=True, ref=sha2, date_root=False, builder="rustc-1.93 sdk-26", check_settings=False,
                )
            self.assertEqual(unpack_spy.call_count, 0)
            self.assertIn("building from nothing: the builder changed", said4)
            self.assertFalse(t4.exists())

            # Unsafe traversal paths and intermediate symlinks in warm state are refused.
            bad_state = self.root / "bad.json"
            bad_state.write_text(json.dumps({"format": warm_target.FORMAT, "files": {"../escape": ["id", self.now]}}))
            with self.assertRaises(ValueError):
                warm_target.give_state(exported, bad_state)

            outside = self.root / "outside"
            outside.mkdir()
            (outside / "victim").write_text("v")
            (exported / "linkdir").symlink_to(outside)
            link_state = self.root / "link.json"
            link_state.write_text(json.dumps({"format": warm_target.FORMAT, "files": {"linkdir/victim": ["id", self.now]}}))
            with self.assertRaises(ValueError):
                warm_target.give_state(exported, link_state)

    def test_release_warm_github_accepts_only_main_workflow_dispatch_from_release_workflow(self):
        artifact = {"id": 7, "expired": False, "created_at": "2026-12-25T10:00:00Z",
                    "workflow_run": {"id": 9, "head_branch": "main", "repository_id": 1, "head_repository_id": 1}}
        run = {"event": "workflow_dispatch", "path": f"{warm_target.RELEASE_WORKFLOW}@refs/heads/main"}

        def newest(art, meta):
            gh = warm_target.GitHub("o/r", warm_target.RELEASE_WORKFLOW)
            gh.read = lambda path: meta if path == "actions/runs/9" else {"artifacts": [art]}
            return gh.newest("macos-15-ui", "main")

        self.assertEqual(newest(artifact, run)["id"], 7)
        of = artifact["workflow_run"]
        for bad_art, bad_run in (
            (artifact | {"expired": True}, run),
            (artifact | {"workflow_run": of | {"head_branch": "feature"}}, run),
            (artifact | {"workflow_run": of | {"head_repository_id": 2}}, run),
            (artifact | {"workflow_run": of | {"repository_id": None, "head_repository_id": None}}, run),
            (artifact, run | {"event": "pull_request"}),
            (artifact, run | {"event": "push"}),
            (artifact, run | {"path": ".github/workflows/rust.yml"}),
        ):
            with self.assertRaises(warm_target.Cold):
                newest(bad_art, bad_run)


if __name__ == "__main__":
    unittest.main()
