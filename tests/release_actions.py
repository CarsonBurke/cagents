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


def macos_shard_action():
    return (ROOT / ".github/actions/release-macos-shard/action.yml").read_text()


def macos_bundle_action():
    return (ROOT / ".github/actions/release-macos-bundle/action.yml").read_text()


def jobs():
    return dict(re.findall(r"^  ([\w-]+):\n((?:^    .*\n|\n)*)", workflow(), re.MULTILINE))


def workflow_step(name):
    for text, next_step, run_block, run_inline in (
        (workflow(), "      - name:", "        run: |\n", "        run: "),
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


MACOS_SHARD_JOBS = (
    "build-macos-ui-15",
    "build-macos-ui-26",
    "build-macos-ui-retry-15",
    "build-macos-ui-retry-26",
    "build-macos-core-15",
    "build-macos-core-26",
    "build-macos-core-retry-15",
    "build-macos-core-retry-26",
)


class ReleaseWorkflow(unittest.TestCase):
    def test_the_hosted_workflow_requires_the_exact_commit_rust_tests_before_signing(self):
        release_jobs = jobs()
        admit, linux_shard, build, macos, macos_fallback, files, sign = (
            release_jobs[name]
            for name in ("admit", "build-linux-shard", "build", "build-macos",
                         "build-macos-fallback", "files", "sign")
        )
        gate = next(step for step in admit.split("      - name:") if "scripts/release-actions require-tests" in step)
        self.assertIn("if: steps.admit.outputs.sign == 'true'", gate)
        self.assertIn("COMMIT: ${{ steps.admit.outputs.commit }}", gate)
        self.assertIn('run: scripts/release-actions require-tests "$COMMIT"', gate)
        self.assertNotIn("continue-on-error:", gate)
        self.assertNotIn("statuses: read", admit)
        self.assertIn("actions: read", admit)
        self.assertIn("prepared_linux: ${{ steps.prepared-linux.outputs.artifact_id }}", admit)
        self.assertIn("prepared_macos: ${{ steps.prepared-macos.outputs.artifact_id }}", admit)
        self.assertIn("needs: [admit, qualify]", linux_shard)
        self.assertIn("needs.admit.result == 'success'", linux_shard)
        self.assertIn("needs.admit.outputs.prepared_linux == ''", linux_shard)
        self.assertNotIn("RELEASE_SIGNING_KEY", linux_shard)
        self.assertIn("shard: [full-ui, core, editor]", linux_shard)
        self.assertIn("actions: read", linux_shard)
        self.assertIn("needs: [admit, qualify, build-linux-shard]", build)
        self.assertIn("needs.admit.result == 'success'", build)
        self.assertIn("needs: [admit, build, build-macos, build-macos-fallback, files]", sign)
        self.assertIn("needs.files.result == 'success'", sign)
        self.assertIn("needs: [admit, qualify, build, build-macos, build-macos-fallback]", files)
        self.assertNotIn("RELEASE_SIGNING_KEY", files)
        self.assertIn("github.event_name == 'push'", sign.split("    steps:", 1)[0])
        for job in (files, sign):
            self.assertIn("needs.admit.result == 'success' && needs.admit.outputs.sign == 'true'", job)
            self.assertIn("needs.build.result == 'success'", job)
            self.assertIn(
                "(needs.build-macos.outputs.artifact_id != '' || needs.build-macos-fallback.outputs.artifact_id != '')",
                job,
            )
        self.assertIn("COMMIT: ${{ needs.admit.outputs.commit }}", sign)
        for job_name in MACOS_SHARD_JOBS:
            shard_job = release_jobs[job_name]
            expected_runner = "macos-15" if job_name.endswith("-15") else "macos-26"
            self.assertIn(f"runs-on: {expected_runner}", shard_job, job_name)
            self.assertIn("actions: read", shard_job, job_name)
            self.assertIn("needs.admit.result == 'success'", shard_job, job_name)
            self.assertIn("needs.admit.outputs.prepared_macos == ''", shard_job, job_name)
            self.assertNotIn("RELEASE_SIGNING_KEY", shard_job, job_name)
            if "-retry-" not in job_name:
                self.assertIn("needs: [admit, qualify]", shard_job, job_name)
            else:
                shard_kind = "ui" if "-ui-" in job_name else "core"
                self.assertIn(
                    f"needs: [admit, qualify, build-macos-{shard_kind}-15, build-macos-{shard_kind}-26]",
                    shard_job,
                    job_name,
                )
        for job_name, expected_runner in (("build-macos", "macos-15"), ("build-macos-fallback", "macos-26")):
            pkg = release_jobs[job_name]
            self.assertIn(
                "needs: [admit, qualify, build-macos-ui-15, build-macos-ui-26, build-macos-ui-retry-15, "
                "build-macos-ui-retry-26, build-macos-core-15, build-macos-core-26, "
                "build-macos-core-retry-15, build-macos-core-retry-26]",
                pkg,
            )
            self.assertIn(f"runs-on: {expected_runner}", pkg)
            self.assertIn("!cancelled()", pkg)
            self.assertIn("ref: ${{ needs.admit.outputs.commit || needs.qualify.outputs.commit }}", pkg)
            self.assertIn("needs.admit.result == 'success' && needs.admit.outputs.sign == 'true'", pkg)
            self.assertIn("needs.qualify.result == 'success' && inputs.verify_macos", pkg)
            self.assertNotIn("RELEASE_SIGNING_KEY", pkg)
            # Packaging jobs must never fall back to a monolithic Rust build.
            self.assertNotIn("install-toolchains", pkg)
            self.assertNotIn("release-macos-sccache-v1-", pkg)
        self.assertRegex(workflow(), r"(?m)^      verify_macos:\n        description: .+\n"
                                     r"        type: boolean\n        default: false$")
        self.assertIn("github.event_name == 'push'", sign)
        self.assertIn("needs: [admit, sign]", release_jobs["publish"])
        self.assertIn("  cancel-in-progress: false\n", workflow())

    def test_the_mac_shard_retries_and_claim_race_are_sound(self):
        release_jobs = jobs()

        def eval_if(job_text, outputs, result, *, cancelled=False):
            condition = " ".join(job_text.split("    if: >-\n", 1)[1].split("    runs-on:", 1)[0].split())
            for name, value in (
                (r"&&", " and "),
                (r"\|\|", " or "),
                (r"!(?!=)", " not "),
                (r"\binputs\.verify_macos\b", "True"),
                (r"needs\.([\w-]+)\.result", r"result.get('\1', '')"),
                (r"needs\.([\w-]+)\.outputs\.(\w+)", r"outputs.get('\1.\2', '')"),
            ):
                condition = re.sub(name, value, condition)
            return bool(eval(condition, {"cancelled": lambda: cancelled, "outputs": outputs, "result": result}))

        base_res = {"admit": "skipped", "qualify": "success"}
        # Wave 2 per-shard retry runs ONLY when both wave-1 pools produced no artifact and neither failed.
        for shard in ("ui", "core"):
            for tag in ("15", "26"):
                retry_job = release_jobs[f"build-macos-{shard}-retry-{tag}"]
                w1_15, w1_26 = f"build-macos-{shard}-15", f"build-macos-{shard}-26"
                self.assertTrue(eval_if(retry_job, {}, base_res))
                self.assertFalse(eval_if(retry_job, {}, base_res, cancelled=True))
                self.assertFalse(eval_if(retry_job, {f"{w1_15}.artifact_id": "10"}, base_res))
                self.assertFalse(eval_if(retry_job, {f"{w1_26}.artifact_id": "11"}, base_res))
                self.assertFalse(eval_if(retry_job, {f"{w1_15}.failed": "true"}, base_res))
                self.assertFalse(eval_if(retry_job, {f"{w1_26}.failed": "true"}, base_res))

        # Packaging jobs run only when both ui and core shards produced an artifact (from either wave),
        # or on a tag reusing a prepared bundle — never when a shard is missing.
        for pkg_name in ("build-macos", "build-macos-fallback"):
            pkg_job = release_jobs[pkg_name]
            self.assertFalse(eval_if(pkg_job, {}, base_res))
            self.assertFalse(eval_if(pkg_job, {"build-macos-ui-26.artifact_id": "1"}, base_res))
            self.assertFalse(eval_if(pkg_job, {"build-macos-core-15.artifact_id": "2"}, base_res))
            self.assertTrue(eval_if(
                pkg_job,
                {"build-macos-ui-26.artifact_id": "1", "build-macos-core-retry-15.artifact_id": "2"},
                base_res,
            ))
            self.assertFalse(eval_if(
                pkg_job,
                {"build-macos-ui-26.artifact_id": "1", "build-macos-core-retry-15.artifact_id": "2"},
                base_res,
                cancelled=True,
            ))
            self.assertTrue(eval_if(
                pkg_job,
                {"admit.sign": "true", "admit.prepared_macos": "99"},
                {"admit": "success", "qualify": "skipped"},
            ))

        # Verify every Mac job delegates the twin race claim to the single shared script.
        claim_steps = workflow().count("- name: Claim Apple Silicon job\n")
        self.assertEqual(claim_steps, len(MACOS_SHARD_JOBS) + 2)
        self.assertEqual(workflow().count(".release-claim/scripts/release-macos-claim claim"), claim_steps)
        claim_script = ROOT / "scripts/release-macos-claim"

        def run_claim(jobs_payload, self_name="A", peer_name="B"):
            with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as tmp:
                json.dump({"jobs": jobs_payload}, tmp)
                tmp_path = tmp.name
            try:
                out = subprocess.check_output(
                    [sys.executable, "-I", "-B", str(claim_script), "claim",
                     "--self-job", self_name, "--peer-job", peer_name,
                     "--next-step", "Check out the release source",
                     "--delay", "0", "--jobs-file", tmp_path],
                    text=True,
                ).strip()
            finally:
                Path(tmp_path).unlink(missing_ok=True)
            return out.rsplit(": ", 1)[-1]

        # 1. Peer still queued -> claim.
        self.assertTrue(run_claim([
            {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:00:01Z", "steps": []},
            {"id": 101, "name": "B", "status": "queued", "started_at": None, "steps": []},
        ]).startswith("claim:"))
        # 2. Both got their machine in the same second and nobody has begun -> lower id wins, higher yields.
        # GitHub lists the steps a job has yet to begin as pending; queued and none at all mean the same.
        for ahead in ([{"name": "Check out the release source", "status": "pending", "conclusion": None}],
                      [{"name": "Check out the release source", "status": "queued", "conclusion": None}], []):
            simul = [
                {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:00:01Z", "steps": ahead},
                {"id": 101, "name": "B", "status": "in_progress", "started_at": "2026-12-26T00:00:01Z", "steps": ahead},
            ]
            with self.subTest(ahead=ahead):
                self.assertTrue(run_claim(simul, "A", "B").startswith("claim:"))
                self.assertTrue(run_claim(simul, "B", "A").startswith("yield:"))
                # A second apart, the earlier one wins whatever the ids are.
                simul[0]["started_at"] = "2026-12-26T00:00:02Z"
                self.assertTrue(run_claim(simul, "A", "B").startswith("yield:"))
                self.assertTrue(run_claim(simul, "B", "A").startswith("claim:"))
        # 3. Peer already yielded (completed/success, checkout skipped) -> self MUST still claim.
        self.assertTrue(run_claim([
            {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:00:01Z", "steps": []},
            {"id": 101, "name": "B", "status": "completed", "conclusion": "success", "started_at": "2026-12-26T00:00:02Z",
             "steps": [{"name": "Check out the release source", "status": "completed", "conclusion": "skipped"}]},
        ]).startswith("claim:"))
        # 4. Peer is at work or done -> self yields, however late the peer started.
        for state in ({"status": "in_progress", "conclusion": None}, {"status": "completed", "conclusion": "success"}):
            for checkout in ({"status": "in_progress", "conclusion": None}, {"status": "completed", "conclusion": "success"}):
                self.assertTrue(run_claim([
                    {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:00:05Z", "steps": []},
                    {"id": 101, "name": "B", **state, "started_at": "2026-12-26T00:00:09Z",
                     "steps": [{"name": "Check out the release source", **checkout}]},
                ]).startswith("yield:"))
        # Peer failed at the work -> self, whose machine came later, tries it on its own.
        self.assertTrue(run_claim([
            {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:00:05Z", "steps": []},
            {"id": 101, "name": "B", "status": "completed", "conclusion": "failure", "started_at": "2026-12-26T00:00:01Z",
             "steps": [{"name": "Check out the release source", "status": "completed", "conclusion": "success"}]},
        ]).startswith("claim:"))
        # 5. Peer cancelled for want of a runner (0 steps) -> self claims.
        self.assertTrue(run_claim([
            {"id": 100, "name": "A", "status": "in_progress", "started_at": "2026-12-26T00:15:05Z", "steps": []},
            {"id": 101, "name": "B", "status": "completed", "conclusion": "cancelled", "started_at": "2026-12-26T00:00:01Z", "steps": []},
        ]).startswith("claim:"))

    def test_a_dispatched_run_builds_the_commit_it_names_and_only_once_it_is_admitted(self):
        self.assertIn("\nrun-name: ${{ inputs.commit && format('Qualify {0}', inputs.commit) || '' }}\n", workflow())
        release_jobs = jobs()
        qualify = release_jobs["qualify"]
        # Whole, since a condition, an environment or a shallow checkout could each let an unchecked commit by.
        settings, *steps = qualify.split("      - name: ")
        self.assertEqual(textwrap.dedent(settings), textwrap.dedent("""\
            name: Choose the commit to qualify
            if: github.event_name == 'workflow_dispatch'
            runs-on: ubuntu-24.04
            timeout-minutes: 10
            permissions:
              contents: read
            outputs:
              commit: ${{ steps.commit.outputs.commit }}
            steps:
            """))
        checkout, check, choose = (re.sub(r"(?m)^ +", "", step).splitlines()[1:] for step in steps)
        self.assertEqual(checkout[0], "if: inputs.commit != ''")
        self.assertEqual(checkout[2:], ["with:", "fetch-depth: 0", "persist-credentials: false"])
        self.assertEqual(check, ["if: inputs.commit != ''", "env:", "COMMIT: ${{ inputs.commit }}",
                                 'run: scripts/release-actions require-qualifiable "$COMMIT"'])
        self.assertEqual([line for line in choose if line],
                         ["id: commit", "env:", "COMMIT: ${{ inputs.commit || github.sha }}",
                          "run: printf 'commit=%s\\n' \"$COMMIT\" >> \"$GITHUB_OUTPUT\""])
        # The commit chosen there is the only one a build may take: the run's own is a later one of main.
        self.assertEqual(workflow().count("github.sha"), qualify.count("github.sha"))
        self.assertNotIn("GITHUB_SHA", workflow())
        chosen = "${{ needs.admit.outputs.commit || needs.qualify.outputs.commit }}"
        for name, job in release_jobs.items():
            if name in ("build-linux-shard", "build", *MACOS_SHARD_JOBS, "build-macos", "build-macos-fallback", "files"):
                with self.subTest(job=name):
                    self.assertRegex(job, r"(?m)^    needs: \[admit, qualify\b")
                    self.assertIn("needs.qualify.result == 'success'", job)
                    self.assertNotIn("needs.admit.result == 'skipped'", job)
                    checkout = job.split("uses: actions/checkout@", 1)[1].split("      - name:", 1)[0]
                    self.assertRegex(checkout, r"\n          ref: \$\{\{ .*needs\.qualify\.outputs\.commit \}\}\n")
        self.assertIn(f"REF: {chosen}", release_jobs["build-linux-shard"])
        self.assertIn(f"REF: {chosen}", release_jobs["build"])
        self.assertIn(f"COMMIT: {chosen}", release_jobs["files"])
        for name in (*MACOS_SHARD_JOBS, "build-macos", "build-macos-fallback"):
            self.assertIn(f"commit: {chosen}", release_jobs[name])
        self.assertIn("COMMIT: ${{ inputs.commit }}", macos_shard_action())
        self.assertIn("COMMIT: ${{ inputs.commit }}", macos_bundle_action())

    def test_prepared_bundles_keep_signing_on_the_existing_tagged_run_path(self):
        build = jobs()["build"]
        alias = "steps.prepared.outputs.artifact_id"
        self.assertIn("actions: read", build)
        self.assertIn('run: scripts/release-actions prepared-bundle "$COMMIT"', build)
        self.assertIn("COMMIT: ${{ needs.admit.outputs.commit }}", build)
        self.assertIn("artifact-ids: ${{ " + alias + " }}", build)
        self.assertIn("run-id: ${{ steps.prepared.outputs.run_id }}", build)
        self.assertIn("continue-on-error: true", build.split("- name: Take the prepared artifact", 1)[1]
                      .split("- name:", 1)[0])
        self.assertIn("if: steps.download-prepared.outcome == 'success'", build)
        self.assertIn("github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'"
                      " && format('qualified-linux-{0}', github.run_attempt)", build)
        self.assertIn("if: steps.reuse.outputs.valid != 'true'", build.split("- name: Build, package and smoke-test", 1)[1])
        check = build.index('scripts/release-metadata check --dir "$dist" --version "$VERSION" --source-commit "$COMMIT"')
        self.assertLess(check, build.index('scripts/release-metadata write --dir "$dist"'))
        self.assertNotIn("RELEASE_SIGNING_KEY", build)

        shard_action = macos_shard_action()
        bundle_action = macos_bundle_action()
        self.assertIn('run: scripts/release-actions prepared-bundle "$COMMIT" macos', bundle_action)
        self.assertIn("artifact-ids: ${{ " + alias + " }}", bundle_action)
        self.assertIn("run-id: ${{ steps.prepared.outputs.run_id }}", bundle_action)
        self.assertIn("continue-on-error: true", bundle_action.split("- name: Take the prepared Apple Silicon artifact", 1)[1]
                      .split("- name:", 1)[0])
        self.assertIn("if: steps.download-prepared.outcome == 'success'", bundle_action)
        for skipped_step in (
            "Take the Apple Silicon ui shard",
            "Take the Apple Silicon core shard",
            "Build and inspect the Apple Silicon package and disk image",
            "Verify the mounted disk image",
        ):
            self.assertIn("steps.reuse.outputs.valid != 'true'",
                          bundle_action.split(f"- name: {skipped_step}", 1)[1].split("- name:", 1)[0])
        self.assertNotIn("RELEASE_SIGNING_KEY", bundle_action)
        self.assertNotIn("RELEASE_SIGNING_KEY", shard_action)

        for macos_job_name in ("build-macos", "build-macos-fallback"):
            macos = jobs()[macos_job_name]
            self.assertIn("actions: read", macos)
            self.assertIn("uses: ./.github/actions/release-macos-bundle", macos)
            self.assertIn("github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'"
                          " && format('qualified-macos-{0}', github.run_attempt)", macos)
            upload = macos.split("- name: Keep the verified Apple Silicon assets", 1)[1].split("- name:", 1)[0]
            self.assertIn("path: ${{ steps.bundle.outputs.reuse_valid == 'true' && format('{0}/prepared-macos-dist', runner.temp)"
                          " || format('{0}/macos-dist', runner.temp) }}", upload)
            self.assertIn("overwrite: true", upload)
            self.assertIn("retention-days: ${{ github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'"
                          " && 3 || 1 }}", upload)
            self.assertNotIn("RELEASE_SIGNING_KEY", macos)

        # Release caches fail open (continue-on-error) and never run when reusing a bundle.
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
                "release-linux-cargo-v1-monolithic-",
            )),
            ("publish", ("release-smoke-rootfs-v1-",)),
        ):
            job_text = jobs()[job_name]
            for key_prefix in expected_keys:
                self.assertIn(key_prefix, job_text)
            self.assertNotIn("sccache", job_text)
            for block in job_text.split("      - name:")[1:]:
                if "actions/cache/" in block:
                    self.assertIn("continue-on-error: true", block)
                    self.assertIn("@55cc8345863c7cc4c66a329aec7e433d2d1c52a9", block)
                    if job_name == "build":
                        self.assertIn("steps.reuse.outputs.valid != 'true'", block)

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
            ("build", "linux-monolithic", "release-warm-linux-monolithic"),
        ):
            job_text = jobs()[job_name]
            self.assertIn("actions: read", job_text)
            start_block = job_text.split("- name: Start from main's build output", 1)[1].split("      - name:", 1)[0]
            self.assertIn("continue-on-error: true", start_block)
            self.assertIn("scripts/release-warm start", start_block)
            pack_block = job_text.split("- name: Pack the build output for later runs", 1)[1].split("      - name:", 1)[0]
            self.assertIn("continue-on-error: true", pack_block)
            self.assertIn("github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'", pack_block)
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
        self.assertIn("github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'", pack_block)
        self.assertIn("scripts/release-warm keep", pack_block)
        keep_block = shard_action.split("- name: Keep the build output", 1)[1].split("    - name:", 1)[0]
        self.assertIn("continue-on-error: true", keep_block)
        self.assertIn("name: release-warm-${{ inputs.runner }}-${{ inputs.shard }}\n", keep_block)
        self.assertIn("retention-days: 1", keep_block)
        for job_name in MACOS_SHARD_JOBS:
            shard_text = jobs()[job_name]
            self.assertIn("actions: read", shard_text)
            self.assertIn("uses: ./.github/actions/release-macos-shard", shard_text)
            runner = "macos-15" if job_name.endswith("-15") else "macos-26"
            shard_kind = "ui" if "-ui-" in job_name else "core"
            self.assertIn(f"runner: {runner}", shard_text)
            self.assertIn(f"shard: {shard_kind}", shard_text)
            self.assertEqual(
                f"release-warm-{runner}-{shard_kind}",
                warm_target.artifact_name(f"{runner}-{shard_kind}", warm_target.RELEASE_WORKFLOW),
            )
        self.assertIn("run: .github/release-runner-setup\n", jobs()["build-linux-shard"])
        self.assertIn('rm -rf -- "$work/release-cache"\n', jobs()["build-linux-shard"])
        self.assertIn("CAGENTS_RELEASE_TARGET_DIR: ${{ env.CAGENTS_WORK_ROOT }}/warm-target", jobs()["build-linux-shard"])
        self.assertIn("--build-shard \"$SHARD\" --timings-dir \"$TIMINGS_DIR\"", jobs()["build-linux-shard"])
        self.assertIn("name: linux-shard-${{ matrix.shard }}\n", jobs()["build-linux-shard"])
        self.assertIn("name: linux-cargo-timings-${{ matrix.shard }}\n", jobs()["build-linux-shard"])
        self.assertIn("overwrite: true", jobs()["build-linux-shard"])
        self.assertIn("--assemble-shards \"$SHARDS_DIR\"", jobs()["build"])
        self.assertIn('rm -rf -- "$work/release-cache"\n', jobs()["build"])
        self.assertIn("CAGENTS_RELEASE_TARGET_DIR:", jobs()["build"])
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
        for job_name, step_name, expected_if in (
            ("build-linux-shard", "Keep Linux Cargo build timings",
             "if: always() && !cancelled() && env.CAGENTS_WORK_ROOT != ''"),
            ("build", "Keep Linux Cargo build timings",
             "if: always() && !cancelled() && steps.reuse.outputs.valid != 'true' && needs.build-linux-shard.result != 'success' && env.CAGENTS_WORK_ROOT != ''"),
        ):
            timings_block = jobs()[job_name].split(f"- name: {step_name}", 1)[1].split("      - name:", 1)[0]
            self.assertIn(expected_if, timings_block)
            self.assertIn("actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9", timings_block)
            self.assertIn("continue-on-error: true", timings_block)
            self.assertIn("if-no-files-found: ignore", timings_block)
            self.assertIn("overwrite: true", timings_block)
            self.assertIn("retention-days: 7", timings_block)
        self.assertIn("name: linux-cargo-timings-monolithic\n", jobs()["build"])
        macos_steps = (ROOT / ".github/release-macos-steps").read_text()
        self.assertIn('--stage-only "$RUNNER_TEMP/macos-shard" --subset "$SHARD"', macos_steps)
        self.assertIn('--prebuilt "$PREBUILT_DIR" --dmg', macos_steps)
        self.assertIn("run: .github/release-runner-setup --smoke-only\n", jobs()["publish"])
        self.assertIn("CAGENTS_SMOKE_WORK_DIR: ${{ env.CAGENTS_WORK_ROOT }}/tmp", jobs()["build"])
        self.assertIn("CAGENTS_SMOKE_WORK_DIR: ${{ env.CAGENTS_WORK_ROOT }}/tmp", jobs()["publish"])

    def test_release_runner_setup_smoke_only_and_default_modes(self):
        script = ROOT / ".github/release-runner-setup"
        bad_setup = subprocess.run(
            [str(script), "--unknown"], capture_output=True, text=True, timeout=HANG_GUARD,
        )
        self.assertEqual(bad_setup.returncode, 2)
        self.assertIn("unknown argument: --unknown", bad_setup.stderr)

        def run_setup(args, *, mnt_avail_k, root_avail_k, post_purge_root_avail_k=None):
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
                [str(script), *args], env=env, capture_output=True, text=True, timeout=HANG_GUARD,
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            return calls.read_text().splitlines(), gh_env.read_text().splitlines()

        # Default mode with >=55 GiB free skips the slow toolchain purge and still creates 8G swap.
        full_calls, full_env = run_setup([], mnt_avail_k=65_000_000, root_avail_k=15_000_000)
        self.assertIn("sysctl -q -w kernel.apparmor_restrict_unprivileged_userns=0", full_calls)
        self.assertIn("apt-get -qq install -y bubblewrap", full_calls)
        self.assertFalse(any(c.startswith("rm -rf ") for c in full_calls))
        self.assertTrue(any(c.startswith("fallocate -l 8G /mnt/cagents.swap") for c in full_calls))
        self.assertIn("CAGENTS_WORK_ROOT=/mnt/cagents", full_env)

        # Default mode with <55 GiB on both disks purges unused toolchains and re-measures /.
        post_purge_calls, post_purge_env = run_setup(
            [], mnt_avail_k=30_000_000, root_avail_k=20_000_000, post_purge_root_avail_k=45_000_000,
        )
        self.assertTrue(any(c.startswith("rm -rf /usr/share/dotnet") for c in post_purge_calls))
        self.assertTrue(any(c.startswith("fallocate -l 8G /var/cagents.swap") for c in post_purge_calls))
        self.assertIn("CAGENTS_WORK_ROOT=/var/cagents", post_purge_env)

        # --smoke-only with >=20 GiB free on /mnt: skips both toolchain purge and swap.
        smoke_calls, smoke_env = run_setup(["--smoke-only"], mnt_avail_k=65_000_000, root_avail_k=15_000_000)
        self.assertIn("sysctl -q -w kernel.apparmor_restrict_unprivileged_userns=0", smoke_calls)
        self.assertIn("apt-get -qq install -y bubblewrap", smoke_calls)
        self.assertFalse(any(c.startswith("rm -rf ") for c in smoke_calls))
        self.assertFalse(any("swap" in c for c in smoke_calls))
        self.assertIn("CAGENTS_WORK_ROOT=/mnt/cagents", smoke_env)

        # --smoke-only when both /mnt and / are <20 GiB: purges / and selects /var/cagents once larger.
        low_calls, low_env = run_setup(
            ["--smoke-only"], mnt_avail_k=18_000_000, root_avail_k=14_000_000, post_purge_root_avail_k=38_000_000,
        )
        self.assertTrue(any(c.startswith("rm -rf /usr/share/dotnet") for c in low_calls))
        self.assertFalse(any("swap" in c for c in low_calls))
        self.assertIn("CAGENTS_WORK_ROOT=/var/cagents", low_env)

    def test_sign_and_publish_use_the_same_complete_artifact(self):
        release_jobs = jobs()
        linux, macos, macos_fallback, files, sign, publish = (
            release_jobs[name] for name in ("build", "build-macos", "build-macos-fallback", "files", "sign", "publish")
        )
        for job in (linux, macos, macos_fallback, files, sign):
            self.assertIn("artifact_id: ${{ steps.upload.outputs.artifact-id }}", job)
        # The pieces are made from the very archives that are signed.
        for job in (files, sign):
            self.assertIn("artifact-ids: ${{ needs.build.outputs.artifact_id }}", job)
            self.assertIn(
                "artifact-ids: ${{ needs.build-macos.outputs.artifact_id || needs.build-macos-fallback.outputs.artifact_id }}",
                job,
            )
        self.assertLess(files.index("scripts/release-files make"), files.index("scripts/release-files check"))
        self.assertNotIn("secrets.", files)
        self.assertNotIn("environment:", files)
        # Without an ID the download takes every artifact of the run.
        self.assertIn("        if: needs.build-macos.outputs.artifact_id != '' || needs.build-macos-fallback.outputs.artifact_id != ''\n",
                      files.split("- name: Take the verified Apple Silicon assets\n", 1)[1].split("      - name:", 1)[0])
        self.assertIn("        if: github.event_name == 'push'\n", files.split("- name: Keep the file lists", 1)[1])
        self.assertIn("artifact-ids: ${{ needs.files.outputs.artifact_id }}", sign)
        self.assertIn('--files "$RUNNER_TEMP/files"', sign)
        self.assertLess(sign.index("scripts/release-metadata assemble"), sign.index("RELEASE_SIGNING_KEY:"))
        self.assertIn("path: ${{ runner.temp }}/dist", sign.split("- name: Keep the signed bundle", 1)[1])
        self.assertIn("artifact-ids: ${{ needs.sign.outputs.artifact_id }}", publish)
        self.assertIn("metadata_sha256: ${{ steps.sign.outputs.metadata_sha256 }}", sign)
        self.assertEqual(publish.count('--expect-metadata "$METADATA_SHA256"'), 2)
        self.assertEqual(publish.count("METADATA_SHA256: ${{ needs.sign.outputs.metadata_sha256 }}"), 2)

    def test_a_tag_publishes_the_complete_bundle_its_qualification_made(self):
        release_jobs = jobs()
        admit, files, sign, publish = (release_jobs[name] for name in ("admit", "files", "sign", "publish"))

        def step(job, name):
            return job.split(f"      - name: {name}\n", 1)[1].split("\n      - ", 1)[0]
        # Only a finished qualification on main makes one, of the files it made and checked.
        join = step(files, "Join both platforms' files into the complete bundle")
        self.assertIn("github.event_name == 'workflow_dispatch' && github.ref == 'refs/heads/main'", join)
        self.assertLess(files.index("scripts/release-files check"), files.index("scripts/release-metadata assemble"))
        for name, artifact in (("Keep the complete bundle for the commit's release", "qualified-release-"),
                               ("Keep its metadata by itself", "qualified-release-metadata-")):
            self.assertIn("if: steps.complete.outcome == 'success'", step(files, name))
            self.assertIn(f"name: {artifact}${{{{ github.run_attempt }}}}\n", step(files, name))
            # Failing to keep it leaves the commit qualified: its tag then takes the other way.
            self.assertIn("continue-on-error: true", step(files, name))
        # Whatever goes wrong while looking for it leaves the tag to the other way.
        for name in ("Check for a complete bundle of both", "Take the metadata of the complete bundle",
                     "Refresh the release notes in the metadata", "Keep the metadata for signing"):
            self.assertIn("continue-on-error: true", step(admit, name))
        self.assertIn("if: steps.admit.outputs.sign == 'true'", step(admit, "Check for a complete bundle of both"))
        self.assertIn("if: steps.renote.outcome == 'success'", step(admit, "Keep the metadata for signing"))
        self.assertIn("metadata: ${{ steps.metadata.outputs.artifact-id }}", admit)
        self.assertNotIn("secrets.", admit)
        for name in ("build-linux-shard", "build", *MACOS_SHARD_JOBS, "build-macos", "build-macos-fallback", "files"):
            condition = release_jobs[name].split("    if: >-\n", 1)[1].split("    runs-on:", 1)[0]
            self.assertIn("needs.admit.outputs.sign == 'true' && needs.admit.outputs.metadata == ''", condition, name)
        # Each step that fetches something belongs to one of the two ways.
        whole, made = "if: needs.admit.outputs.metadata != ''\n", "if: needs.admit.outputs.metadata == ''\n"
        for job, count in ((sign, (1, 3)), (publish, (2, 1))):
            downloads = [part for part in job.split("\n      - ") if "uses: actions/download-artifact@" in part]
            self.assertEqual((sum(whole in part for part in downloads), sum(made in part for part in downloads)), count)
        signing = step(sign, "Sign the metadata") if "      - name: Sign the metadata\n" in sign else sign
        self.assertIn("LISTED: ${{ needs.admit.outputs.metadata != '' && 'listed' || '' }}", signing)
        taken = step(publish, "Take the complete bundle, which the qualification installed and ran")
        self.assertIn("run-id: ${{ needs.admit.outputs.complete_run }}", taken)
        self.assertIn("artifact-ids: ${{ needs.admit.outputs.complete }}", taken)
        draft = step(publish, "Verify the complete bundle against what was signed, then upload it as a draft")
        self.assertIn(whole, draft)
        self.assertIn("--draft --smoke-tested", draft)
        self.assertEqual(publish.count("--smoke-tested"), 1)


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

    def prepared_run(self, sha, run_id, attempt=1, conclusion="success"):
        return {
            "id": run_id, "run_attempt": attempt, "path": ".github/workflows/release.yml",
            "head_branch": "main", "head_sha": sha, "event": "workflow_dispatch",
            "status": "completed", "conclusion": conclusion, "repository": {"id": 94},
            "head_repository": {"id": 94}, "display_title": "Release",
        }

    def prepared_job(self, sha, run_id, attempt=1, platform="linux", conclusion="success", ran_in=None):
        """A job as attempt `attempt` lists it. GitHub lists a job carried over from an earlier attempt
        under the later one's number, with a new ID but the times of attempt `ran_in`, which ran it."""
        name = {"linux": "Qualify the Linux bundle", "macos": "Qualify the Apple Silicon bundle",
                "files": "Compress the files updates fetch"}[platform]
        ran_in = ran_in or attempt
        return {
            "id": run_id * 100 + attempt * 10 + len(platform), "run_id": run_id, "run_attempt": attempt,
            "name": name, "head_sha": sha, "head_branch": "main", "status": "completed", "conclusion": conclusion,
            "started_at": f"2026-12-14T{ran_in:02}:13:46Z", "completed_at": f"2026-12-14T{ran_in:02}:59:28Z",
        }

    def prepared_artifact(self, sha, run_id, artifact_id, attempt=1, platform="linux"):
        return {
            "id": artifact_id, "name": f"qualified-{platform}-{attempt}", "expired": False,
            "workflow_run": {"id": run_id, "head_sha": sha, "head_branch": "main",
                             "repository_id": 94, "head_repository_id": 94},
        }

    def write_prepared_runs(self, *runs):
        (self.root / "prepared-runs").write_text(json.dumps({"workflow_runs": runs}))

    def write_prepared_jobs(self, run_id, attempt, *jobs):
        (self.root / f"prepared-jobs-{run_id}-{attempt}").write_text(
            json.dumps({"total_count": len(jobs), "jobs": jobs}))

    def write_qualified_run(self, sha, run_id, attempt=1, platforms=("linux",)):
        """A run whose newest attempt qualified each platform in `platforms`, after earlier attempts failed."""
        for earlier in range(1, attempt + 1):
            conclusion = "success" if earlier == attempt else "failure"
            self.write_prepared_jobs(run_id, earlier, *(self.prepared_job(sha, run_id, earlier, platform, conclusion)
                                                        for platform in platforms))
        return self.prepared_run(sha, run_id, attempt)

    def write_prepared_artifacts(self, run_id, *artifacts):
        (self.root / f"prepared-artifacts-{run_id}").write_text(json.dumps({"artifacts": artifacts}))

    def find_bundle(self, sha, *extra):
        (self.root / "gh.log").unlink(missing_ok=True)
        return self.run_actions("prepared-bundle", sha, *extra, env={"GITHUB_REPOSITORY_ID": "94"})

    def job_lists(self):
        return re.findall(r"/actions/runs/(\d+)/attempts/(\d+)/jobs", self.log_gh())

    def test_prepared_bundle_uses_the_exact_successful_attempt_by_immutable_id(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_prepared_runs(self.write_qualified_run(sha, 27, attempt=2))
        self.write_prepared_artifacts(27, self.prepared_artifact(sha, 27, 101),
                                      self.prepared_artifact(sha, 27, 102, attempt=2))
        result = self.find_bundle(sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"run_id": "27", "artifact_id": "102"})
        log = self.log_gh()
        self.assertIn("release.yml/runs -f branch=main -f event=workflow_dispatch -F per_page=100", log)
        self.assertEqual(self.job_lists(), [("27", "2"), ("27", "1")])
        self.assertIn("/runs/27/artifacts -f name=qualified-linux-2", log)
        self.assertNotIn("qualified-linux-1", log)

    def test_prepared_macos_bundle_selects_qualified_macos_artifact_by_immutable_id(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_prepared_runs(self.write_qualified_run(sha, 27, attempt=2, platforms=("linux", "macos")))
        self.write_prepared_artifacts(
            27,
            self.prepared_artifact(sha, 27, 101, attempt=2, platform="linux"),
            self.prepared_artifact(sha, 27, 202, attempt=2, platform="macos"),
        )
        result = self.find_bundle(sha, "macos")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"run_id": "27", "artifact_id": "202"})
        self.assertIn("/runs/27/artifacts -f name=qualified-macos-2", self.log_gh())
        bad = self.find_bundle(sha, "windows")
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("must be linux, macos or release", bad.stderr)

    def test_the_complete_bundle_is_found_with_its_metadata_from_the_attempt_that_made_it(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_prepared_runs(self.write_qualified_run(sha, 27, attempt=2, platforms=("linux", "macos", "files")))
        whole = [self.prepared_artifact(sha, 27, 300 + attempt, attempt, "release") for attempt in (1, 2)]
        metadata = [self.prepared_artifact(sha, 27, 400 + attempt, attempt, "release-metadata") for attempt in (1, 2)]
        self.write_prepared_artifacts(27, *whole, *metadata)
        result = self.find_bundle(sha, "release")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"run_id": "27", "artifact_id": "302", "metadata_artifact_id": "402"})
        # One without the other, or of another attempt, is no complete bundle.
        for artifacts in ((whole[1],), (metadata[1],), (whole[1], metadata[0]), (whole[1], metadata[1] | {"expired": True})):
            with self.subTest(artifacts=[artifact["name"] for artifact in artifacts]):
                self.write_prepared_artifacts(27, *artifacts)
                result = self.find_bundle(sha, "release")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.outputs(), {})

    def test_a_linux_qualification_counts_whatever_became_of_the_macos_job(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_prepared_artifacts(27, self.prepared_artifact(sha, 27, 101))
        for macos in ("cancelled", "failure"):
            with self.subTest(macos=macos):
                self.write_prepared_runs(self.prepared_run(sha, 27, conclusion="failure"))
                self.write_prepared_jobs(27, 1, self.prepared_job(sha, 27, platform="macos", conclusion=macos),
                                         self.prepared_job(sha, 27))
                result = self.find_bundle(sha)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.outputs(), {"run_id": "27", "artifact_id": "101"})
                self.assertIn("from release run 27, attempt 1", result.stdout)
                self.assertEqual(self.find_bundle(sha, "macos").returncode, 0)
                self.assertEqual(self.outputs(), {})

    def test_a_macos_rerun_keeps_the_linux_artifact_of_the_attempt_that_built_it(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_prepared_jobs(27, 1, self.prepared_job(sha, 27, platform="macos", conclusion="cancelled"),
                                 self.prepared_job(sha, 27))
        self.write_prepared_artifacts(27, self.prepared_artifact(sha, 27, 101),
                                      self.prepared_artifact(sha, 27, 202, attempt=2, platform="macos"))
        rerun = self.prepared_job(sha, 27, attempt=2, platform="macos")
        carried = self.prepared_job(sha, 27, attempt=2, ran_in=1)
        # GitHub lists the Linux job under the rerun as attempt 2, with attempt 1's times.
        for listed, status in (((rerun, carried), "completed"), ((rerun, carried), "in_progress"), ((rerun,), "completed")):
            with self.subTest(listed=len(listed), status=status):
                self.write_prepared_runs(self.prepared_run(sha, 27, attempt=2) | {"status": status})
                self.write_prepared_jobs(27, 2, *listed)
                result = self.find_bundle(sha)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.outputs(), {"run_id": "27", "artifact_id": "101"})
                self.assertIn("from release run 27, attempt 1", result.stdout)
                self.assertNotIn("qualified-linux-2", self.log_gh())
                self.assertEqual(self.job_lists(), [("27", "2"), ("27", "1")])
                result = self.find_bundle(sha, "macos")
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.outputs(), {"run_id": "27", "artifact_id": "202"})

    def test_a_rerun_linux_job_takes_its_own_artifact_before_an_earlier_one(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_prepared_runs(self.prepared_run(sha, 27, attempt=2))
        self.write_prepared_jobs(27, 1, self.prepared_job(sha, 27))
        self.write_prepared_jobs(27, 2, self.prepared_job(sha, 27, attempt=2))
        for artifacts, chosen in ((((101, 1), (102, 2)), "102"), (((101, 1),), "101")):
            with self.subTest(chosen=chosen):
                self.write_prepared_artifacts(27, *(self.prepared_artifact(sha, 27, artifact, attempt=attempt)
                                                    for artifact, attempt in artifacts))
                result = self.find_bundle(sha)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.outputs(), {"run_id": "27", "artifact_id": chosen})
        # A failed rerun leaves the earlier attempt's qualification standing.
        self.write_prepared_jobs(27, 2, self.prepared_job(sha, 27, attempt=2, conclusion="failure"))
        result = self.find_bundle(sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"run_id": "27", "artifact_id": "101"})
        self.assertNotIn("qualified-linux-2", self.log_gh())

    def test_a_failed_linux_job_qualifies_nothing(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_prepared_artifacts(27, self.prepared_artifact(sha, 27, 101))
        for job in ({"conclusion": "failure"}, {"conclusion": "cancelled"}, {"status": "in_progress", "conclusion": None},
                    {"name": "Qualify the Linux bundle (preview)"}, {"run_id": 28}, {"run_attempt": 2},
                    {"started_at": None}):
            with self.subTest(job=job):
                self.write_prepared_runs(self.prepared_run(sha, 27, conclusion="failure"))
                self.write_prepared_jobs(27, 1, self.prepared_job(sha, 27, platform="macos"),
                                         self.prepared_job(sha, 27) | job)
                result = self.find_bundle(sha)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.outputs(), {})
                self.assertNotIn("/artifacts", self.log_gh())
                self.assertIn("Building and smoke-testing the tag", result.stdout)

    def test_prepared_bundle_ignores_runs_without_exact_source(self):
        sha = self.git("rev-parse", "HEAD")
        run = self.write_qualified_run(sha, 27)
        self.write_prepared_artifacts(27, self.prepared_artifact(sha, 27, 101))
        for field, invalid in {
            "head_sha": "0" * 40, "head_branch": "feature", "event": "push", "path": ".github/workflows/other.yml",
            "repository": {"id": 95}, "head_repository": {"id": 95}, "display_title": f"Qualify {sha[:12]}",
        }.items():
            with self.subTest(field=field):
                self.write_prepared_runs(run | {field: invalid})
                result = self.find_bundle(sha)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.outputs(), {})
                self.assertNotIn("/jobs", self.log_gh())
                self.assertNotIn("/artifacts", self.log_gh())

    def test_a_qualification_at_another_commit_is_not_reused(self):
        sha = self.git("rev-parse", "HEAD")
        other = "0" * 40
        self.write_prepared_artifacts(27, self.prepared_artifact(sha, 27, 101))
        for run, job in (({"head_sha": other}, {"head_sha": other}), ({}, {"head_sha": other})):
            with self.subTest(run=run, job=job):
                self.write_prepared_runs(self.prepared_run(sha, 27) | run)
                self.write_prepared_jobs(27, 1, self.prepared_job(sha, 27) | job)
                result = self.find_bundle(sha)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.outputs(), {})
                self.assertNotIn("/artifacts", self.log_gh())

    def test_a_run_named_for_a_commit_counts_for_it_and_not_for_the_one_it_ran_at(self):
        sha, ran_at = "a" * 40, "b" * 40
        platforms = ("linux", "macos")
        named = self.write_qualified_run(ran_at, 27, platforms=platforms) | {"display_title": f"Qualify {sha}"}
        self.write_prepared_artifacts(27, self.prepared_artifact(ran_at, 27, 101),
                                      self.prepared_artifact(ran_at, 27, 201, platform="macos"))
        # A completed success is trusted whole; any other run has its jobs read.
        for conclusion in ("success", "failure"):
            self.write_prepared_runs(named | {"conclusion": conclusion})
            for platform, artifact in zip(platforms, ("101", "201")):
                with self.subTest(conclusion=conclusion, platform=platform):
                    result = self.find_bundle(sha, platform)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(self.outputs(), {"run_id": "27", "artifact_id": artifact})
                    self.assertIn(f"bundle for {sha} from release run 27", result.stdout)
                    result = self.find_bundle(ran_at, platform)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    self.assertEqual(self.outputs(), {})
                    self.assertNotIn("/jobs", self.log_gh())
            with self.subTest(conclusion=conclusion):
                listed = self.run_actions("qualified-commits", env={"GITHUB_REPOSITORY_ID": "94"})
                self.assertEqual(listed.returncode, 0, listed.stderr)
                self.assertEqual(listed.stdout.splitlines(), [f"{sha}\ttrue"])

        # Another run at the same tip, naming nothing, counts for the tip alone.
        tip = self.write_qualified_run(ran_at, 28)
        self.write_prepared_artifacts(28, self.prepared_artifact(ran_at, 28, 102))
        self.write_prepared_runs(named, tip)
        for commit, run, artifact in ((sha, "27", "101"), (ran_at, "28", "102")):
            with self.subTest(commit=commit[0]):
                self.assertEqual(self.find_bundle(commit).returncode, 0)
                self.assertEqual(self.outputs(), {"run_id": run, "artifact_id": artifact})
        listed = self.run_actions("qualified-commits", env={"GITHUB_REPOSITORY_ID": "94"})
        self.assertEqual(listed.stdout.splitlines(), [f"{ran_at}\tfalse", f"{sha}\ttrue"], listed.stderr)

    def test_a_run_whose_name_says_no_commit_qualifies_nothing(self):
        sha = "a" * 40
        run = self.write_qualified_run(sha, 27)
        self.write_prepared_artifacts(27, self.prepared_artifact(sha, 27, 101))
        for title in ("", None, "Qualify", f"Qualify {sha[:39]}", f"Qualify {sha} ", f"Qualify {sha}0", f"qualify {sha}",
                      f"Qualify {sha}\nRelease", "release", f"Release {sha}"):
            with self.subTest(title=title):
                self.write_prepared_runs(run | {"display_title": title})
                self.assertEqual(self.find_bundle(sha).returncode, 0)
                self.assertEqual(self.outputs(), {})
                listed = self.run_actions("qualified-commits", env={"GITHUB_REPOSITORY_ID": "94"})
                self.assertEqual((listed.returncode, listed.stdout), (0, ""), listed.stderr)

    def test_only_a_commit_a_release_could_still_use_is_qualified(self):
        self.install_release_workflow()
        released = self.tag("0.2.5", "security", "actions")
        candidate = self.release_commit("0.2.6", "security", "actions")
        tip = self.release_commit("0.2.7", "security", "actions")
        self.git("checkout", "-q", "-b", "side", candidate)
        side = self.release_commit("0.2.8", "security", "actions")
        self.git("checkout", "-q", "main")

        def qualify(commit, ref="refs/heads/main", running=tip):
            result = self.run_actions("require-qualifiable", commit, env={"GITHUB_REF": ref, "GITHUB_SHA": running})
            return result.returncode, result.stderr

        for commit in (candidate, tip):
            self.assertEqual(qualify(commit), (0, ""))
        for commit, reason in ((released, f"{released} is in v0.2.5 already"), (side, "is not on main"),
                               ("0" * 40, "is not on main"), (candidate[:12], "needs a full commit SHA"),
                               ("main", "needs a full commit SHA")):
            with self.subTest(reason=reason):
                code, error = qualify(commit)
                self.assertEqual(code, 1)
                self.assertIn(reason, error)
        self.assertIn("only a run on main", qualify(candidate, ref="refs/heads/side")[1])

        # The newest release is the highest version, not the last name, and only a version's tag is a release.
        self.git("tag", "v0.2.10", candidate)
        self.git("tag", "v0.2.9", released)
        self.git("tag", "v9-preview", tip)
        code, error = qualify(candidate)
        self.assertEqual(code, 1)
        self.assertIn(f"{candidate} is in v0.2.10 already", error)
        self.assertEqual(qualify(tip), (0, ""))

        path = self.repo / ".github/workflows/release.yml"
        path.write_text(path.read_text() + "# changed\n")
        self.git("commit", "-qam", "change the release workflow")
        changed = self.git("rev-parse", "HEAD")
        code, error = qualify(tip, running=changed)
        self.assertEqual(code, 1)
        self.assertIn("is not the workflow running", error)
        self.assertEqual(qualify(changed, running=changed), (0, ""))

    def test_prepared_bundle_skips_expired_wrong_attempt_and_wrong_origin_artifacts(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_prepared_runs(self.write_qualified_run(sha, 26), self.write_qualified_run(sha, 27, attempt=2))
        artifact = self.prepared_artifact(sha, 27, 103, attempt=2)
        wrong_source = artifact | {"workflow_run": artifact["workflow_run"] | {"head_sha": "0" * 40}}
        self.write_prepared_artifacts(27, self.prepared_artifact(sha, 27, 102),
                                      artifact | {"expired": True}, wrong_source)
        self.write_prepared_artifacts(26, self.prepared_artifact(sha, 26, 101))
        result = self.find_bundle(sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"run_id": "26", "artifact_id": "101"})
        self.assertEqual(self.job_lists(), [("27", "2"), ("27", "1"), ("26", "1")])

    def test_an_expired_or_missing_artifact_is_not_reused(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_prepared_runs(self.write_qualified_run(sha, 27))
        artifact = self.prepared_artifact(sha, 27, 101)
        for artifacts in ((artifact | {"expired": True},), (), (artifact, artifact | {"id": 102})):
            with self.subTest(artifacts=len(artifacts)):
                self.write_prepared_artifacts(27, *artifacts)
                result = self.find_bundle(sha)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(self.outputs(), {})
                self.assertIn("Building and smoke-testing the tag", result.stdout)

    def test_prepared_bundle_prefers_the_newest_run_and_bounds_its_reads(self):
        sha = self.git("rev-parse", "HEAD")
        runs = [self.write_qualified_run(sha, run_id) for run_id in (21, 22)]
        self.write_prepared_artifacts(21, self.prepared_artifact(sha, 21, 101))
        self.write_prepared_artifacts(22, self.prepared_artifact(sha, 22, 102))
        self.write_prepared_runs(*runs)
        result = self.find_bundle(sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"run_id": "22", "artifact_id": "102"})

        # Seven unqualified runs: only the newest five are read, the first through many attempts.
        failed = []
        for run_id, attempts in ((30, 1), (31, 1), (32, 1), (33, 1), (34, 1), (35, 1), (36, 8)):
            for attempt in range(1, attempts + 1):
                self.write_prepared_jobs(run_id, attempt, self.prepared_job(sha, run_id, attempt, conclusion="failure"))
            failed.append(self.prepared_run(sha, run_id, attempt=attempts, conclusion="failure"))
        self.write_prepared_runs(*failed, *runs)
        result = self.find_bundle(sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {})
        self.assertEqual(self.job_lists(), [("36", str(attempt)) for attempt in range(8, 0, -1)]
                         + [("35", "1"), ("34", "1")])
        self.assertNotIn("/artifacts", self.log_gh())

    def test_running_out_of_listings_mid_rerun_history_builds_rather_than_guessing(self):
        sha = self.git("rev-parse", "HEAD")
        # Linux ran in attempt 1; eleven macOS-only reruns relisted it. Ten listings reach attempt 3.
        self.write_prepared_runs(self.prepared_run(sha, 27, attempt=12))
        for attempt in range(1, 13):
            self.write_prepared_jobs(27, attempt, self.prepared_job(sha, 27, attempt, ran_in=1))
        self.write_prepared_artifacts(27, self.prepared_artifact(sha, 27, 101))
        result = self.find_bundle(sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {})
        self.assertEqual(len(self.job_lists()), 10)
        self.assertIn("/runs/27/artifacts -f name=qualified-linux-3", self.log_gh())

    def test_prepared_bundle_distinguishes_an_api_failure_from_a_cache_miss(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_prepared_runs(self.prepared_run(sha, 27))
        result = self.find_bundle(sha)
        self.assertEqual(result.returncode, 1)
        self.assertIn("cannot list the jobs of prepared release run 27 attempt 1", result.stderr)
        self.write_prepared_jobs(27, 1, self.prepared_job(sha, 27))
        result = self.find_bundle(sha)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.outputs(), {})
        self.assertIn("cannot list prepared release artifacts for run 27", result.stderr)

    def test_qualified_commits_lists_live_main_linux_and_macos_qualifications(self):
        first = "a" * 40
        second = "b" * 40
        expired_sha = "c" * 40
        foreign = "d" * 40
        self.write_prepared_runs(
            self.prepared_run(first, 31),
            self.prepared_run(second, 32),
            self.prepared_run(second, 33),
            self.prepared_run(expired_sha, 34),
            self.prepared_run(foreign, 35) | {"head_repository": {"id": 99}},
        )
        self.write_prepared_artifacts(31, self.prepared_artifact(first, 31, 101))
        self.write_prepared_artifacts(32, self.prepared_artifact(second, 32, 102))
        self.write_prepared_artifacts(33, self.prepared_artifact(second, 33, 202, platform="macos"))
        self.write_prepared_artifacts(34, self.prepared_artifact(expired_sha, 34, 103) | {"expired": True})
        self.write_prepared_artifacts(35, self.prepared_artifact(foreign, 35, 104))

        result = self.run_actions("qualified-commits", env={"GITHUB_REPOSITORY_ID": "94"})
        self.assertEqual(result.returncode, 0, result.stderr)
        # Newest-first by run id: second (runs 33+32 combined) has both Linux and macOS;
        # first (run 31) has Linux only; expired and foreign runs are excluded.
        self.assertEqual(result.stdout.splitlines(), [f"{second}\ttrue", f"{first}\tfalse"])

        # Also works when GITHUB_REPOSITORY_ID is unset (local cut --actions path).
        local_result = self.run_actions("qualified-commits", env={"GITHUB_REPOSITORY_ID": ""})
        self.assertEqual(local_result.returncode, 0, local_result.stderr)
        self.assertEqual(local_result.stdout.splitlines(), [f"{second}\ttrue", f"{first}\tfalse"])

    def test_qualified_commits_verifies_non_success_runs_and_looks_past_cancelled_bursts(self):
        good = "1" * 40
        cancelled_after_upload = "2" * 40
        partial_linux_ok = "3" * 40
        queued_runs = [
            self.prepared_run("4" * 40, 200 + i) | {"status": "queued", "conclusion": None}
            for i in range(15)
        ]
        cancelled_empty = []
        for i in range(12):
            run_id = 150 + i
            cancelled_empty.append(self.prepared_run("5" * 40, run_id, conclusion="cancelled"))
            self.write_prepared_artifacts(run_id)
        # Run 120: cancelled after uploading qualified-linux-1 (post-step cancellation) -> rejected!
        self.write_prepared_artifacts(120, self.prepared_artifact(cancelled_after_upload, 120, 501))
        self.write_prepared_jobs(120, 1, self.prepared_job(cancelled_after_upload, 120, conclusion="cancelled"))
        # Run 110: Linux succeeded while macOS was cancelled -> Linux ready, macOS false!
        self.write_prepared_artifacts(
            110,
            self.prepared_artifact(partial_linux_ok, 110, 502),
            self.prepared_artifact(partial_linux_ok, 110, 503, platform="macos"),
        )
        self.write_prepared_jobs(
            110, 1,
            self.prepared_job(partial_linux_ok, 110, conclusion="success"),
            self.prepared_job(partial_linux_ok, 110, platform="macos", conclusion="cancelled"),
        )
        # Run 100: older completed+success run with both platforms behind 15 queued + 12 cancelled runs!
        self.write_prepared_artifacts(
            100,
            self.prepared_artifact(good, 100, 504),
            self.prepared_artifact(good, 100, 505, platform="macos"),
        )
        self.write_prepared_runs(
            *queued_runs,
            *cancelled_empty,
            self.prepared_run(cancelled_after_upload, 120, conclusion="cancelled"),
            self.prepared_run(partial_linux_ok, 110, conclusion="cancelled"),
            self.prepared_run(good, 100, conclusion="success"),
        )
        result = self.run_actions("qualified-commits", env={"GITHUB_REPOSITORY_ID": "94"})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.splitlines(), [f"{partial_linux_ok}\tfalse", f"{good}\ttrue"])

    def declare(self, version):
        (self.repo / "Cargo.toml").write_text(f'[package]\nname = "cagents"\nversion = "{version}"\n')
        self.git("commit", "-qam", f"chore(release): start {version}")
        return self.git("rev-parse", "HEAD")

    def test_from_0_2_20_on_a_commit_is_qualified_only_with_its_files_checked(self):
        page = "https://github.com/CarsonBurke/cagents/actions/runs/27"
        started = ("gh workflow run release.yml -R CarsonBurke/cagents --ref main -f commit={0} -f verify_macos=true. "
                   "It refuses a commit whose release.yml is not main's any more; cut a newer one then")
        ready = ("linux", "macos")

        def qualified(sha, *files, status="completed", conclusion="success"):
            self.write_prepared_runs(self.prepared_run(sha, 27, conclusion=conclusion) | {"status": status})
            self.write_prepared_artifacts(27, *(self.prepared_artifact(sha, 27, 101 + n, platform=platform)
                                                for n, platform in enumerate(ready)))
            self.write_prepared_jobs(27, 1, *(self.prepared_job(sha, 27, platform=platform) for platform in ready), *files)
            listed = self.run_actions("qualified-commits", env={"GITHUB_REPOSITORY_ID": "94"})
            self.assertEqual(listed.returncode, 0, listed.stderr)
            return listed.stdout.splitlines(), self.run_actions("require-checked-files", sha)

        for version in ("0.2.19", "0.2.20", "0.10.0"):
            sha = self.declare(version)
            job = self.prepared_job(sha, 27, platform="files")
            lines, required = qualified(sha, job)
            self.assertEqual((lines, required.returncode), ([f"{sha}\ttrue"], 0), required.stderr)
            for files, status, reason in (
                ([], "completed", f'its qualification run has no job "Compress the files updates fetch" ({page})'),
                ([], "in_progress", f'the job "Compress the files updates fetch" of its qualification run has not finished ({page})'),
                ([job | {"status": "queued", "conclusion": None}], "in_progress",
                 f'the job "Compress the files updates fetch" of its qualification run has not finished ({page})'),
                ([job | {"conclusion": "failure"}], "completed",
                 f'the job "Compress the files updates fetch" of its qualification run ended failure ({page})'),
            ):
                with self.subTest(version=version, reason=reason, status=status):
                    lines, required = qualified(sha, *files, status=status,
                                                conclusion=None if status == "in_progress" else "success")
                    if version == "0.2.19":
                        self.assertEqual((lines, required.returncode), ([f"{sha}\ttrue"], 0), required.stderr)
                    else:
                        self.assertEqual(lines, [f"{sha}\tunchecked\t{reason}"])
                        self.assertEqual(required.returncode, 1)
                        self.assertIn(f"{sha} is not qualified: {reason}; ", required.stderr)
                        self.assertIn(started.format(sha), required.stderr)

        # An older run that passed counts whatever became of a newer one, and no other commit's does.
        self.write_prepared_artifacts(28, self.prepared_artifact(sha, 28, 111))
        self.write_prepared_jobs(28, 1, self.prepared_job(sha, 28), self.prepared_job(sha, 28, platform="files",
                                                                                    conclusion="failure"))
        self.write_prepared_jobs(27, 1, *(self.prepared_job(sha, 27, platform=name) for name in (*ready, "files")))
        self.write_prepared_runs(self.prepared_run(sha, 27), self.prepared_run(sha, 28, conclusion="failure"))
        listed = self.run_actions("qualified-commits", sha, env={"GITHUB_REPOSITORY_ID": "94"})
        self.assertEqual(listed.stdout.splitlines(), [f"{sha}\ttrue"], listed.stderr)
        other = self.declare("0.10.1")
        self.assertEqual(self.run_actions("qualified-commits", other).stdout, "")
        required = self.run_actions("require-checked-files", other)
        self.assertEqual(required.returncode, 1)
        self.assertIn(f"{other} is not qualified: no recent qualification run on GitHub has finished its Linux bundle; ",
                      required.stderr)

        # Jobs that cannot be read are no answer.
        self.write_prepared_runs(self.prepared_run(other, 29))
        self.write_prepared_artifacts(29, self.prepared_artifact(other, 29, 121))
        required = self.run_actions("require-checked-files", other)
        self.assertEqual(required.returncode, 1)
        self.assertIn("cannot list the jobs of prepared release run 29 attempt 1", required.stderr)

    def test_prepared_bundle_and_qualified_commits_accept_macos_fallback_job(self):
        sha = self.git("rev-parse", "HEAD")
        fallback_job = self.prepared_job(sha, 41, platform="macos") | {
            "name": "Qualify the Apple Silicon bundle (fallback)"
        }
        cancelled_primary = self.prepared_job(sha, 41, platform="macos", conclusion="cancelled")
        linux_job = self.prepared_job(sha, 41, platform="linux")
        self.write_prepared_runs(self.prepared_run(sha, 41, conclusion="cancelled"))
        self.write_prepared_jobs(41, 1, linux_job, cancelled_primary, fallback_job)
        self.write_prepared_artifacts(
            41,
            self.prepared_artifact(sha, 41, 601, platform="linux"),
            self.prepared_artifact(sha, 41, 602, platform="macos"),
        )

        # prepared-bundle macos accepts the fallback job when primary was cancelled.
        found = self.find_bundle(sha, "macos")
        self.assertEqual(found.returncode, 0, found.stderr)
        self.assertEqual(self.outputs(), {"run_id": "41", "artifact_id": "602"})

        # qualified-commits also marks macOS ready via the fallback job.
        listed = self.run_actions("qualified-commits", env={"GITHUB_REPOSITORY_ID": "94"})
        self.assertEqual(listed.returncode, 0, listed.stderr)
        self.assertEqual(listed.stdout.splitlines(), [f"{sha}\ttrue"])

        # Ambiguous attempt where both primary and fallback report success is rejected (length == 1 guard).
        self.write_prepared_jobs(
            41, 1, linux_job,
            self.prepared_job(sha, 41, platform="macos"),
            fallback_job,
        )
        ambiguous = self.find_bundle(sha, "macos")
        self.assertEqual(ambiguous.returncode, 0, ambiguous.stderr)
        self.assertEqual(self.outputs(), {})

    def test_prepared_bundle_and_qualified_commits_handle_racing_macos_twins(self):
        sha = self.git("rev-parse", "HEAD")
        uploaded_26 = self.prepared_job(sha, 42, platform="macos") | {
            "name": "Qualify the Apple Silicon bundle (macos-26)",
            "steps": [{"name": "Keep the verified Apple Silicon assets", "conclusion": "success"}],
        }
        yielded_15 = self.prepared_job(sha, 42, platform="macos") | {
            "name": "Qualify the Apple Silicon bundle (macos-15)",
            "steps": [
                {"name": "Claim Apple Silicon job", "conclusion": "success"},
                {"name": "Keep the verified Apple Silicon assets", "conclusion": "skipped"},
            ],
        }
        linux_job = self.prepared_job(sha, 42, platform="linux")
        self.write_prepared_runs(self.prepared_run(sha, 42, conclusion="failure"))
        self.write_prepared_jobs(42, 1, linux_job, yielded_15, uploaded_26)
        self.write_prepared_artifacts(
            42,
            self.prepared_artifact(sha, 42, 701, platform="linux"),
            self.prepared_artifact(sha, 42, 702, platform="macos"),
        )
        found = self.find_bundle(sha, "macos")
        self.assertEqual(found.returncode, 0, found.stderr)
        self.assertEqual(self.outputs(), {"run_id": "42", "artifact_id": "702"})
        listed = self.run_actions("qualified-commits", env={"GITHUB_REPOSITORY_ID": "94"})
        self.assertEqual(listed.returncode, 0, listed.stderr)
        self.assertEqual(listed.stdout.splitlines(), [f"{sha}\ttrue"])

        # A lone yielding twin (without uploading) must NOT count as qualified.
        cancelled_26 = self.prepared_job(sha, 42, platform="macos", conclusion="cancelled") | {
            "name": "Qualify the Apple Silicon bundle (macos-26)",
            "steps": [],
        }
        self.write_prepared_jobs(42, 1, linux_job, yielded_15, cancelled_26)
        found = self.find_bundle(sha, "macos")
        self.assertEqual(found.returncode, 0, found.stderr)
        self.assertEqual(self.outputs(), {})
        listed = self.run_actions("qualified-commits", env={"GITHUB_REPOSITORY_ID": "94"})
        self.assertEqual(listed.returncode, 0, listed.stderr)
        self.assertEqual(listed.stdout.splitlines(), [f"{sha}\tfalse"])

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

    def test_workflow_refreshes_prepared_notes_only_after_verifying_the_download(self):
        self.git("tag", "v0.2.2")
        self.git("commit", "-qm", "feat: shipped on the maintenance branch", "--allow-empty")
        fork = self.git("rev-parse", "HEAD")
        maintenance = self.git("commit-tree", f"{fork}^{{tree}}", "-p", fork, "-m", "fix: maintenance only")
        self.git("tag", "-fa", "v0.2.3", "-m", "maintenance release", maintenance)
        self.git("commit", "-qm", "fix(update): verify a release before offering it", "--allow-empty")
        sha = self.git("rev-parse", "HEAD")
        dist = self.root / "prepared-dist"
        notes = self.root / "old-notes.md"
        notes.write_text("Notes from preparation\n")
        self.write_linux_fixture(dist, sha, notes=notes)
        metadata = dist / "release-metadata.json"
        original = json.loads(metadata.read_bytes())
        step = "Verify the prepared files and refresh their release notes"
        result = self.run_step(step, sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"valid": "true"})
        refreshed = json.loads(metadata.read_bytes())
        self.assertEqual(refreshed, original | {"notes": "### Fixed\n- Verify a release before offering it\n"})

        (dist / f"cagents-{VERSION}-{TARGET}.tar.gz").write_bytes(b"different bytes\n")
        result = self.run_step(step, sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {}, "the corrupted cache must fall through to the fresh build")
        self.assertIn("does not match the release files", result.stderr)
        self.assertEqual(json.loads(metadata.read_bytes()), refreshed)

    def test_prepared_and_fresh_bundles_must_both_have_the_two_appimages(self):
        sha = self.git("rev-parse", "HEAD")
        cached = self.root / "prepared-dist"
        self.write_linux_fixture(cached, sha, appimage=False)
        result = self.run_step("Verify the prepared files and refresh their release notes", sha)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {})
        self.assertIn("missing assets", result.stderr)
        self.assertIn(APPIMAGES[0], result.stderr)

        self.tool(self.repo / "scripts/build-release-linux", "#!/bin/bash\n"
                  '[[ $# == 4 && $1 == --ref && $2 == "$COMMIT" && $3 == --output ]] || exit 9\n'
                  'cp -r -- "$BUNDLE" "$4"\n')
        step = "Build, package and smoke-test the release source"
        result = self.run_step(step, sha, REF=sha, DIST=str(self.root / "incomplete"), BUNDLE=str(cached))
        self.assertNotEqual(result.returncode, 0, result.stdout)
        self.assertIn(APPIMAGES[0], result.stderr)

        complete = self.root / "valid-linux"
        self.write_linux_fixture(complete, sha)
        result = self.run_step(step, sha, REF=sha, DIST=str(self.root / "complete"), BUNDLE=str(complete))
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_the_file_lists_are_made_and_checked_of_the_archives_the_run_has(self):
        sha = self.git("rev-parse", "HEAD")
        self.write_linux_fixture(self.root / "linux-dist", sha)
        self.tool(self.repo / "scripts/release-files", '#!/bin/bash\nprintf "%s\\n" "$*" >> "$RUNNER_TEMP/files.log"\n')
        archives = [str(self.root / f"linux-dist/cagents-{VERSION}-{TARGET}.tar.gz"),
                    str(self.root / f"macos-dist/cagents-{VERSION}-aarch64-apple-darwin.tar.gz")]
        # A tag's run is told its version; one that qualifies a commit reads it from the bundle.
        for admitted, macos, count in ((VERSION, "success", 2), ("", "success", 2), ("", "skipped", 1)):
            with self.subTest(admitted=admitted, macos=macos):
                result = self.run_step("Make and check the file lists and pieces", sha, ADMITTED_VERSION=admitted, MACOS=macos)
                self.assertEqual(result.returncode, 0, result.stderr)
                source = f"--source-commit {sha} --protocol 218"
                files, taken = self.root / "files", " ".join(archives[:count])
                self.assertEqual((self.root / "files.log").read_text().splitlines(),
                                 [f"make {source} --output {files} {taken}", f"check {source} --files {files} {taken}"])
                self.assertEqual("::notice::This run has no Apple Silicon archive" in result.stdout, count == 1)
                files.rmdir()
                (self.root / "files.log").unlink()

    def test_macos_packages_the_exact_source_and_version_for_tags_and_dispatch(self):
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
        self.assertNotEqual(self.run_step(step, sha, ADMITTED_VERSION="0.2.6").returncode, 0)
        for label, admitted_version in (("tag", VERSION), ("dispatch", "")):
            with self.subTest(event=label):
                scratch = self.root / label
                scratch.mkdir()
                result = self.run_step(step, sha, ADMITTED_VERSION=admitted_version, RUNNER_TEMP=str(scratch))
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
        assembled = self.run_step(step, sha, ADMITTED_VERSION=VERSION, RUNNER_TEMP=str(prebuilt_scratch),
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
                result = self.run_step(shard_step, sha, ADMITTED_VERSION=VERSION, RUNNER_TEMP=str(scratch),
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
                  '[[ $1 == --verify && $2 == --strict && -d $3 ]]\n')
        mounts = self.root / "mounts"
        env = {"IMAGE": str(image), "MOUNTS": str(mounts), "PATH": f"{self.bin}:{os.environ['PATH']}"}
        step = "Verify the mounted disk image"
        result = self.run_step(step, sha, **env)
        self.assertEqual(result.returncode, 0, result.stderr)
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

    def test_prepared_macos_verification_reuses_valid_bundle_and_falls_through_on_tampering(self):
        sha = self.git("rev-parse", "HEAD")
        dist = self.root / "prepared-macos-dist"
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
                  '[[ $1 == --verify && $2 == --strict && ( -d $3 || -f $3 ) ]]\n')
        mounts = self.root / "prepared-mounts"
        env = {"IMAGE": str(image), "MOUNTS": str(mounts), "PATH": f"{self.bin}:{os.environ['PATH']}"}
        step = "Verify the prepared Apple Silicon bundle"

        result = self.run_step(step, sha, **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {"valid": "true"})

        # Wrong release-version inside mounted DMG falls through to source build and detaches.
        (resources / "release-version").write_text("0.2.4\n")
        result = self.run_step(step, sha, **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {})
        self.assertIn("failed verification. Building from source.", result.stdout)
        (resources / "release-version").write_text(f"{VERSION}\n")

        # Unexpected extra file in downloaded artifact falls through without mounting.
        stray = dist / "extra.txt"
        stray.write_text("stray\n")
        result = self.run_step(step, sha, **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {})
        stray.unlink()

        # Commented or malformed SHA256SUMS-macos falls through without mounting.
        valid_sums = (dist / "SHA256SUMS-macos").read_text()
        (dist / "SHA256SUMS-macos").write_text(
            "".join(
                f"# {line.split()[1]}\n" if line.endswith("install-macos.sh\n") else line
                for line in valid_sums.splitlines(keepends=True)
            )
        )
        result = self.run_step(step, sha, **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {})
        (dist / "SHA256SUMS-macos").write_text(valid_sums)

        # Symlink replacing an expected file falls through without mounting.
        installer_bytes = (dist / "install-macos.sh").read_bytes()
        external = self.root / "external-install.sh"
        external.write_bytes(installer_bytes)
        (dist / "install-macos.sh").unlink()
        (dist / "install-macos.sh").symlink_to(external)
        result = self.run_step(step, sha, **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {})
        (dist / "install-macos.sh").unlink()
        (dist / "install-macos.sh").write_bytes(installer_bytes)

        # Failed hdiutil attach falls through cleanly without attempting hdiutil detach.
        self.tool(self.bin / "hdiutil", "#!/bin/bash\n"
                  'if [[ $1 == attach ]]; then exit 1\n'
                  'elif [[ $1 == detach ]]; then printf "unexpected-detach\\n" >> "$MOUNTS"; exit 9\n'
                  'else exit 9; fi\n')
        result = self.run_step(step, sha, **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {})

        # Checksum tampering falls through without mounting.
        (dist / DISK_IMAGES[1]).write_bytes(b"tampered alias")
        result = self.run_step(step, sha, **env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.outputs(), {})
        self.assertEqual(mounts.read_text().splitlines(), ["detached", "detached"])

    def test_assembly_verifies_complete_alias_and_checksum_sets_and_keeps_inputs_intact(self):
        sha = self.git("rev-parse", "HEAD")
        linux, macos, output = (self.root / name for name in ("linux-dist", "macos-dist", "dist"))
        self.write_linux_fixture(linux, sha)
        members = self.write_macos_fixture(macos)
        (self.root / "files").mkdir()
        step = "Assemble the release inventory"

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
        self.assertIn(f"--version 0.2.5 --source-commit {'a' * 40}", (self.root / "calls.log").read_text())
        self.assertIn("signed already", self.run_actions("sign", str(dist), "0.2.5", "a" * 40,
                                                         env={"RELEASE_SIGNING_KEY": key}).stderr)

    def test_sign_signs_the_metadata_of_a_complete_bundle_that_is_elsewhere(self):
        dist = self.root / "listed"
        dist.mkdir()
        (dist / "release-metadata.json").write_text("{}\n")
        key = (self.root / "keys/actions").read_text()
        result = self.run_actions("sign", str(dist), "0.2.5", "a" * 40, "listed", env={"RELEASE_SIGNING_KEY": key})
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue((dist / "release-metadata.json.sig").is_file())
        self.assertIn(f"release-metadata check-listed --metadata {dist}/release-metadata.json --version 0.2.5"
                      f" --source-commit {'a' * 40}\n", (self.root / "calls.log").read_text())
        self.assertIn("not anything", self.run_actions("sign", str(dist), "0.2.5", "a" * 40, "anything",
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
        self.assertIn("does not match its metadata", result.stderr)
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

    def test_publish_job_uses_explicit_if_past_skipped_fallback_ancestor(self):
        # When sign depends on an optional fallback job that is skipped, a
        # downstream publish job without an explicit if: gets skipped by GitHub
        # Actions' implicit success() even after both admit and sign succeed.
        workflow = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
        match = re.search(r"(?ms)^  publish:\n(.*?)(?=^  \S|\Z)", workflow)
        self.assertIsNotNone(match, "publish job not found in .github/workflows/release.yml")
        block = match.group(1)
        self.assertRegex(block, r"(?m)^    needs:\s*\[admit,\s*sign\]")
        self.assertRegex(block, r"(?m)^    if:")
        self.assertIn("!cancelled()", block)
        self.assertIn("needs.admit.result == 'success'", block)
        self.assertIn("needs.sign.result == 'success'", block)


class ReleaseWarm(unittest.TestCase):
    """Exercise release warm-start (`scripts/release-warm` and `scripts/warm_target.py`):
    exported-source dating, builder invalidation, fallback shards, and trust boundaries."""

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

            # Fallback shard lets linux-monolithic reuse linux-full-ui when no monolithic cache exists.
            t3, s3 = self.root / "t3", self.root / "s3/warm.json"
            said3 = warm_target.start(
                self.repo, t3, s3, "linux-monolithic", self.fake_github(),
                renews=True, ref=sha2, date_root=False, builder="rustc-1.93 sdk-15",
                check_settings=False, fallback_lanes=("macos-15-ui",),
            )
            self.assertIn(f"starting from main's output at {sha1}", said3)
            self.assertTrue((t3 / "release/cagents-ui").is_file())

            # Builder change refuses without unpacking, falls through to a matching fallback,
            # and clears any pre-existing target directory on a cold start.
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

            # When primary shard has a mismatched builder, start falls through to fallback_lanes
            # without unpacking the mismatched primary shard.
            t_other, s_other = self.root / "t-other", self.root / "s-other/warm.json"
            warm_target.start(
                self.repo, t_other, s_other, "linux-monolithic", self.fake_github(),
                renews=True, ref=sha1, date_root=False, builder="rustc-1.93 sdk-26", check_settings=False,
            )
            (t_other / "release").mkdir(parents=True)
            (t_other / "release/other").write_text("sdk26")
            kept_other = self.root / "kept-other"
            warm_target.keep(t_other, s_other, kept_other, sha1)
            self.runs["linux-monolithic"] = kept_other

            t5, s5 = self.root / "t5", self.root / "s5/warm.json"
            with mock.patch.object(warm_target, "unpack", wraps=warm_target.unpack) as unpack_spy:
                said5 = warm_target.start(
                    self.repo, t5, s5, "linux-monolithic", self.fake_github(),
                    renews=True, ref=sha2, date_root=False, builder="rustc-1.93 sdk-15",
                    check_settings=False, fallback_lanes=("macos-15-ui",),
                )
            self.assertEqual(unpack_spy.call_count, 1)
            self.assertIn(f"starting from main's output at {sha1}", said5)
            self.assertTrue((t5 / "release/cagents-ui").is_file())
            self.assertFalse((t5 / "release/other").exists())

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
