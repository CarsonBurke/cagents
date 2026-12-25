"""Contracts for scripts/release-status and its workflow.

GitHub is a fake `gh` that keeps releases and their assets in files; the keys
are made for the tests, and ssh-keygen is the real one.
"""

import base64
import hashlib
import json
import re
import shutil
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ("release-status", "release-metadata", "script_loader.py", "release-actions", "release-github-tags.sh")
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

status = script_loader.load_script("release_status", ROOT / "scripts/release-status")
LINUX, MAC = status.PLATFORMS

GH = r"""#!/usr/bin/python3 -I
import hashlib, json, os, sys
from pathlib import Path

fixture = Path(os.environ["FIXTURE"])
state = json.loads((fixture / "github.json").read_text())
arguments = sys.argv[1:]
with (fixture / "gh.log").open("a") as log:
    log.write(" ".join(arguments) + "\n")


def save():
    (fixture / "github.json").write_text(json.dumps(state))


def change(does):
    # The change that CUT names is the last: with "before" it does not happen, with "after" nobody hears of it.
    state["changes"] = state.get("changes", 0) + 1
    number, when = os.environ.get("CUT", "0 -").split()
    if str(state["changes"]) == number and when == "before":
        save()
        sys.exit("gh: connection reset")
    answer = does()
    save()
    if str(state["changes"]) == number:
        sys.exit("gh: connection reset")
    return answer


def answer(value):
    sys.stdout.write(json.dumps(value))


def refuse(said):
    sys.exit("gh: " + said)


def add_asset(entry, name, raw):
    if any(asset["name"] == name for asset in entry["assets"]):
        refuse(f"asset under the same name already exists: [{name}]")
    state["next"] += 1
    served = raw[:-1] if (fixture / "damages-uploads").exists() else raw
    (fixture / f"blob-{state['next']}").write_bytes(served)
    entry["assets"].append({"id": state["next"], "name": name, "size": len(served), "state": "uploaded",
                            "digest": "sha256:" + hashlib.sha256(served).hexdigest()})


if arguments[:2] == ["release", "upload"]:
    tag, path = arguments[2], Path(arguments[3])
    assert arguments[4:] == ["--repo", "CarsonBurke/cagents"], arguments
    entry = next(entry for entry in state["releases"] if entry["tag_name"] == tag)
    change(lambda: add_asset(entry, path.name, path.read_bytes()))
    if (fixture / "meanwhile").exists():
        # Somebody else replaces the published status while this one is uploaded.
        entry["assets"] = [asset for asset in entry["assets"] if asset["name"] != "cagents-update-status.json"]
        add_asset(entry, "cagents-update-status.json", (fixture / "meanwhile").read_bytes())
        save()
    sys.exit()
assert arguments[:3] == ["api", "--hostname", "github.com"], arguments
path = arguments[3].removeprefix("repos/CarsonBurke/cagents/")
assert path != arguments[3], arguments
options = arguments[4:]
method = options[options.index("--method") + 1] if "--method" in options else "GET"
fields = dict(options[at + 1].split("=", 1) for at, option in enumerate(options) if option in ("-f", "-F"))
if (fixture / "fails").exists() and (fixture / "fails").read_text() in f"{method} {path}":
    refuse("HTTP 502: Bad Gateway")
if path == "releases?per_page=100":
    assert options == ["--paginate", "--slurp"], options
    # Two pages, to see that both are read.
    answer([state["releases"][:1], state["releases"][1:]])
elif path == "releases/latest":
    answer(next(entry for entry in state["releases"] if entry["tag_name"] == state["latest"]))
elif path == "releases" and method == "POST":
    def create():
        state["next"] += 1
        state["releases"].append({"id": state["next"], "tag_name": fields["tag_name"], "assets": [],
                                  "draft": fields["draft"] == "true", "prerelease": fields["prerelease"] == "true"})
        if fields["make_latest"] != "false":
            state["latest"] = fields["tag_name"]
        return state["releases"][-1]
    answer(change(create))
elif path.startswith("releases/assets/"):
    number = int(path.removeprefix("releases/assets/"))
    entry, asset = next((entry, asset) for entry in state["releases"] for asset in entry["assets"] if asset["id"] == number)
    if method == "DELETE":
        change(lambda: entry["assets"].remove(asset))
    elif method == "PATCH":
        def rename():
            if any(other["name"] == fields["name"] for other in entry["assets"]):
                refuse("Validation Failed (HTTP 422)")
            asset["name"] = fields["name"]
        change(rename)
    else:
        assert "Accept: application/octet-stream" in options, options
        sys.stdout.buffer.write((fixture / f"blob-{number}").read_bytes())
else:
    number = int(path.removeprefix("releases/"))
    answer(next(entry for entry in state["releases"] if entry["id"] == number))
"""


def workflow() -> str:
    return (ROOT / ".github/workflows/release-status.yml").read_text()


class ReleaseStatus(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        folder = tempfile.TemporaryDirectory()
        cls.addClassCleanup(folder.cleanup)
        cls.keys = Path(folder.name)
        for name in ("recovery", "actions", "stranger"):
            subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", f"cagents-{name}", "-f",
                            str(cls.keys / name)], check=True)

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        (self.root / "repo/scripts").mkdir(parents=True)
        for name in SCRIPTS:
            shutil.copy2(ROOT / "scripts" / name, self.root / "repo/scripts" / name)
        trusted = self.root / "repo" / status.KEYS
        trusted.parent.mkdir(parents=True)
        trusted.write_text("# The keys\n\n" + "".join((self.keys / f"{name}.pub").read_text()
                                                      for name in ("recovery", "actions")))
        (self.root / "bin").mkdir()
        gh = self.root / "bin/gh"
        gh.write_text(GH)
        gh.chmod(0o755)
        self.state = {"next": 100, "latest": "v0.2.21", "releases": []}
        for version in ("0.2.20", "0.2.21"):
            self.release(version)
        self.release("0.2.22", prerelease=True)
        self.release("0.2.23", draft=True)
        self.save()
        self.made = 0

    # GitHub

    def save(self):
        (self.root / "github.json").write_text(json.dumps(self.state))

    def load(self):
        self.state = json.loads((self.root / "github.json").read_text())
        return self.state

    def asset(self, entry, name, raw):
        self.state["next"] += 1
        (self.root / f"blob-{self.state['next']}").write_bytes(raw)
        entry["assets"].append({"id": self.state["next"], "name": name, "size": len(raw), "state": "uploaded",
                                "digest": f"sha256:{hashlib.sha256(raw).hexdigest()}"})

    def release(self, version, key="actions", *, draft=False, prerelease=False, lists=True):
        """The release of VERSION with every file its signed metadata names."""
        self.state["next"] += 1
        entry = {"id": self.state["next"], "tag_name": f"v{version}", "draft": draft, "prerelease": prerelease, "assets": []}
        self.state["releases"].append(entry)
        files = {f"cagents-{version}-{target}.tar.gz": f"{version} for {target}".encode() for target in status.PLATFORMS}
        if lists:
            files |= {name: name.encode() for name in status.release.desktop_file_lists(version)}
        metadata = json.dumps({"version": version, "repository": "CarsonBurke/cagents", "assets": {
            name: {"size": len(raw), "sha256": hashlib.sha256(raw).hexdigest()} for name, raw in files.items()}}).encode()
        # An older generation reads another release's metadata here, which says nothing of this one.
        files |= {"release-metadata.json": b"{}", "release-metadata.json.sig": b"-",
                  "release-metadata-2.json": metadata, "release-metadata-2.json.sig": self.signature(metadata, key, "cagents-release")}
        for name, raw in files.items():
            self.asset(entry, name, raw)
        return entry

    def entry(self, tag):
        return next((entry for entry in self.load()["releases"] if entry["tag_name"] == tag), None)

    def served(self):
        """What installed builds read, None when GitHub has nothing at the address."""
        entry = self.entry("update-status")
        asset = next((asset for asset in entry["assets"] if asset["name"] == "cagents-update-status.json"), None) if entry else None
        return asset and json.loads((self.root / f"blob-{asset['id']}").read_text())

    def document(self):
        return json.loads(self.served()["signed"])

    # Running it

    def run_status(self, *arguments, script="release-status", stdin="", **env):
        return subprocess.run(
            [str(self.root / "repo/scripts" / script), *map(str, arguments)], input=stdin, text=True, capture_output=True,
            cwd=self.root, timeout=60,
            env={"PATH": f"{self.root / 'bin'}:/usr/bin:/bin", "HOME": str(self.root), "FIXTURE": str(self.root),
                 "TMPDIR": str(self.root), "LC_ALL": "C.UTF-8", **env})

    def works(self, *arguments, **env):
        done = self.run_status(*arguments, **env)
        self.assertEqual(done.returncode, 0, done.stderr)
        return done.stdout

    def refuses(self, said, *arguments, **env):
        done = self.run_status(*arguments, **env)
        self.assertEqual(done.returncode, 1, done.stdout + done.stderr)
        self.assertIn(said, done.stderr)
        self.assertNotIn("Traceback", done.stderr)
        return done

    def signature(self, message, key, namespace="cagents-status"):
        return subprocess.run(["ssh-keygen", "-q", "-Y", "sign", "-n", namespace, "-f", str(self.keys / key)], input=message,
                              capture_output=True, check=True).stdout

    def new(self, suffix):
        self.made += 1
        return self.root / f"{self.made}{suffix}"

    def make(self, *arguments):
        output = self.new(".json")
        self.works("make", *arguments, "--output", output)
        return output

    def signed(self, document, *keys):
        output = self.new(".signed.json")
        self.works("sign", document, "--output", output, *(part for key in keys or ("actions",) for part in ("--key", self.keys / key)))
        return output

    def publish(self, *arguments):
        self.works("publish", self.signed(self.make(*arguments)), "--yes")

    def by_hand(self, text, key="actions", **fields):
        """A signed file as nothing here would write it."""
        path = self.new(".signed.json")
        path.write_text(json.dumps({"signed": text, "signatures": self.signature(text.encode(), key).decode()} | fields))
        return path

    # What the app reads

    def test_it_writes_what_the_app_reads(self):
        feed = (ROOT / "crates/cagents-stage/src/feed.rs").read_text()
        signature = (ROOT / "crates/cagents-install/src/signature.rs").read_text()
        self.assertIn(f'const STATUS: &str = "download/{status.TAG}/{status.STATUS}";', feed)
        self.assertIn("const STATUS_LIMIT: u64 = 256 << 10;", feed)
        self.assertEqual(status.LIMIT, 256 << 10)
        self.assertIn(f"const STATUS_SCHEMA: u32 = {status.SCHEMA};", feed)
        self.assertIn(f'if status.product != "{status.PRODUCT}" || status.schema != STATUS_SCHEMA', feed)
        self.assertIn(f'Self::Status => "{status.NAMESPACE}",', signature)
        self.assertIn(f"const MAX_SIGNATURES: usize = {status.MAX_SIGNATURES};", signature)
        self.assertIn(f"const USER_PRESENT: u8 = 0x0{status.USER_PRESENT};", signature)

        def fields(source, name):
            return set(re.findall(r"^    (?:pub(?:\(crate\))? )?(\w+): ", re.search(
                rf"struct {name} {{\n(.*?)\n}}", source, re.DOTALL)[1], re.MULTILINE))

        self.publish("--withdraw", "0.2.20", "--reason", "It loses drafts.", "--go-back", "--target", MAC,
                     "--candidate", "0.2.22", "--latest", "0.2.21")
        self.assertEqual(set(self.served()), fields(feed, "Envelope"))
        # A note that no build acts on.
        self.assertEqual(set(self.document()) - {"latest"}, fields(feed, "Status"))
        state = (ROOT / "crates/cagents-install/src/state.rs").read_text()
        self.assertEqual(set(self.document()["withdrawn"][0]),
                         fields(state, "Withdrawn") | fields(feed, "TakenBack") - {"withdrawn"})

    # Making one

    def test_each_status_carries_on_from_the_published_one(self):
        first = self.make("--candidate", "0.2.22")
        self.assertEqual(first.read_text(), textwrap.dedent("""\
            {
              "product": "cagents",
              "schema": 1,
              "number": 1,
              "candidate": "0.2.22",
              "withdrawn": []
            }
            """))
        self.works("publish", self.signed(first), "--yes")
        self.publish("--withdraw", "0.2.20", "--reason", "Er verliert Entwürfe.", "--target", LINUX, "--go-back")
        self.assertEqual(self.document(), {
            "product": "cagents", "schema": 1, "number": 2, "candidate": "0.2.22",
            "withdrawn": [{"version": "0.2.20", "reason": "Er verliert Entwürfe.", "go_back": True, "targets": [LINUX]}]})
        # Taken back again, the new entry is the one that counts.
        self.publish("--withdraw", "0.2.20", "--reason", "It loses drafts.", "--latest", "0.2.21")
        self.assertEqual(self.document(), {
            "product": "cagents", "schema": 1, "number": 3, "latest": "0.2.21", "candidate": "0.2.22",
            "withdrawn": [{"version": "0.2.20", "reason": "It loses drafts."}]})
        self.publish("--restore", "0.2.20", "--candidate", "none", "--latest", "none")
        self.assertEqual(self.document(), {"product": "cagents", "schema": 1, "number": 4, "withdrawn": []})

    def test_making_one_shows_exactly_what_is_signed_and_writes_nothing_to_github(self):
        document = self.new(".json")
        shown = self.works("make", "--candidate", "0.2.22", "--output", document)
        self.assertIn(f"\n{document.read_text()}\n", shown)
        self.assertIn(hashlib.sha256(document.read_bytes()).hexdigest(), shown)
        signed = self.signed(document)
        self.assertEqual(json.loads(signed.read_text())["signed"], document.read_text())
        self.assertNotIn("--method", (self.root / "gh.log").read_text())
        self.assertNotIn("upload", (self.root / "gh.log").read_text())
        self.refuses("File exists", "make", "--candidate", "0.2.22", "--output", document)

    def test_a_status_says_only_what_is_so(self):
        output = self.root / "refused.json"
        for said, *arguments in (
            ("0.2.23 is not published on GitHub", "--withdraw", "0.2.23", "--reason", "A draft."),
            ("0.2.19 is not published on GitHub", "--withdraw", "0.2.19", "--reason", "Never was."),
            ("0.2.23 is not published on GitHub", "--candidate", "0.2.23"),
            ("the candidate 0.2.21 is not newer than 0.2.21", "--candidate", "0.2.21"),
            ("the candidate 0.2.20 is not newer than 0.2.21", "--candidate", "0.2.20"),
            ("the candidate 0.2.22 is taken back", "--candidate", "0.2.22", "--withdraw", "0.2.22", "--reason", "It hangs."),
            ("GitHub offers 0.2.21 to everybody, not 0.2.22", "--latest", "0.2.22"),
            ('GitHub offers 0.2.21 to everybody; first follow "Taking a release back" in docs/releasing.md',
             "--withdraw", "0.2.21", "--reason", "It hangs."),
            ("GitHub offers 0.2.21 to everybody; first", "--withdraw", "0.2.21", "--reason", "It hangs.",
             "--target", LINUX, "--target", MAC),
            ("0.2.20 is not taken back", "--restore", "0.2.20"),
            ("a withdrawn version is not a version like 0.2.21: 'v0.2.20'", "--withdraw", "v0.2.20", "--reason", "It hangs."),
            ("candidate is not a version like 0.2.21: '0.2.022'", "--candidate", "0.2.022"),
            ("is not one line of 1 to 300 characters", "--withdraw", "0.2.20", "--reason", "It hangs.\nAnd more."),
            ("is not one line of 1 to 300 characters", "--withdraw", "0.2.20", "--reason", " "),
            ("is not one line of 1 to 300 characters", "--withdraw", "0.2.20", "--reason", "a" * 301),
            ("the targets of 0.2.20 are not among", "--withdraw", "0.2.20", "--reason", "It hangs.", "--target", MAC,
             "--target", MAC),
        ):
            with self.subTest(arguments=arguments):
                self.refuses(said, "make", *arguments, "--output", output)
                self.assertFalse(output.exists())
        # Taken back on one platform, the version everybody is offered stays that for the other.
        self.make("--withdraw", "0.2.21", "--reason", "It hangs on macOS.", "--target", MAC)
        for arguments in (("--withdraw", "0.2.20"), ("--reason", "It hangs."), ("--go-back",), ("--target", MAC),
                          ("--withdraw", "0.2.20", "--reason", "It hangs.", "--target", "windows")):
            self.assertEqual(self.run_status("make", *arguments, "--output", output).returncode, 2, arguments)

    def test_a_candidate_is_a_release_with_every_file(self):
        def refused(said, spoil):
            self.load()
            kept = json.dumps(self.state)
            spoil(next(entry for entry in self.state["releases"] if entry["tag_name"] == "v0.2.22"))
            self.save()
            with self.subTest(said=said):
                self.refuses(said, "make", "--candidate", "0.2.22", "--output", self.root / "refused.json")
            self.state = json.loads(kept)
            self.save()

        def asset(entry, name):
            return next(asset for asset in entry["assets"] if asset["name"] == name)

        pieces = f"cagents-0.2.22-{MAC}.pieces"
        for said, spoil in (
            (f"{pieces} of 0.2.22 on GitHub is not the file its metadata names", lambda entry: entry["assets"].remove(asset(entry, pieces))),
            (f"{pieces} of 0.2.22 on GitHub is not", lambda entry: asset(entry, pieces).update(state="starter")),
            (f"{pieces} of 0.2.22 on GitHub is not", lambda entry: asset(entry, pieces).update(digest=f"sha256:{'0' * 64}")),
            (f"{pieces} of 0.2.22 on GitHub is not", lambda entry: asset(entry, pieces).update(size=1)),
            ("the release of 0.2.22 has no signed metadata",
             lambda entry: entry["assets"].remove(asset(entry, "release-metadata-2.json.sig"))),
        ):
            refused(said, spoil)

        def replace(**changed):
            def spoil(entry):
                self.state["releases"].remove(entry)
                self.release(**({"version": "0.2.22", "prerelease": True} | changed))
            return spoil

        refused(f"0.2.22 has no cagents-0.2.22-{MAC}.files.json, {pieces}", replace(lists=False))
        refused("release-metadata-2.json of 0.2.22 is not to be trusted: it is signed by a key", replace(key="stranger"))

        def another(entry):
            replace(version="0.2.24")(entry)
            self.state["releases"][-1]["tag_name"] = "v0.2.22"
        refused("release-metadata-2.json of 0.2.22 is that of another release", another)

    def test_what_was_overtaken_is_not_carried_on(self):
        self.publish("--candidate", "0.2.22", "--latest", "0.2.21")
        self.load()["latest"] = "v0.2.22"
        self.entry_change("v0.2.22", prerelease=False)
        shown = self.works("make", "--output", self.new(".json"))
        self.assertIn("0.2.22 is no candidate any more", shown)
        self.assertIn("GitHub now offers 0.2.22 to everybody, not 0.2.21", shown)
        self.assertIn('"number": 2,\n  "withdrawn": []', shown)
        # Named again, it is refused rather than dropped.
        self.refuses("the candidate 0.2.22 is not newer", "make", "--candidate", "0.2.22", "--output", self.new(".json"))

    def entry_change(self, tag, **fields):
        next(entry for entry in self.state["releases"] if entry["tag_name"] == tag).update(fields)
        self.save()

    def test_a_status_that_changes_nothing_is_not_made(self):
        self.publish("--withdraw", "0.2.20", "--reason", "It hangs.")
        for arguments in ((), ("--withdraw", "0.2.20", "--reason", "It hangs."), ("--candidate", "none")):
            self.refuses("that changes nothing", "make", *arguments, "--output", self.root / "same.json")

    def test_a_version_gone_from_github_since_stays_taken_back(self):
        self.publish("--withdraw", "0.2.20", "--reason", "It hangs.")
        self.load()
        self.state["releases"] = [entry for entry in self.state["releases"] if entry["tag_name"] != "v0.2.20"]
        self.save()
        self.publish("--candidate", "0.2.22")
        self.assertEqual([entry["version"] for entry in self.document()["withdrawn"]], ["0.2.20"])

    def test_a_lost_status_is_not_taken_for_none(self):
        self.publish("--withdraw", "0.2.20", "--reason", "It hangs.")
        self.refuses("--number is for when it is lost", "make", "--number", "9", "--candidate", "0.2.22", "--output", self.root / "a")
        self.load()
        entry = next(entry for entry in self.state["releases"] if entry["tag_name"] == "update-status")
        kept = entry["assets"][:]
        for spoil in (lambda: entry["assets"].clear(), lambda: entry["assets"][0].update(size=1 << 20),
                      lambda: (self.root / f"blob-{kept[0]['id']}").write_bytes(b" " * kept[0]["size"])):
            entry["assets"][:] = [dict(asset) for asset in kept]
            spoil()
            self.save()
            self.refuses("whose number is not higher than the last one they read", "make", "--candidate", "0.2.22",
                         "--output", self.root / "a")
        document = self.make("--number", "9", "--withdraw", "0.2.20", "--reason", "It hangs.")
        self.works("publish", self.signed(document), "--yes")
        self.assertEqual(self.document()["number"], 9)
        # Not reading GitHub is no lost status either.
        (self.root / "fails").write_text("GET releases/assets/")
        for number in ((), ("--number", "20")):
            self.refuses("HTTP 502", "make", *number, "--candidate", "0.2.22", "--output", self.root / "a")

    # Signing and checking

    def test_the_recovery_key_and_both_keys_sign(self):
        document = self.make("--candidate", "0.2.22")
        for keys in (("recovery",), ("actions",), ("stranger", "recovery"), ("recovery", "actions", "stranger")):
            with self.subTest(keys=keys):
                signed = self.signed(document, *keys)
                self.assertEqual(json.loads(signed.read_text())["signatures"].count(status.BEGIN), len(keys))
                self.assertIn("Installed builds accept status 1, signed by cagents-", self.works("check", signed))
        signed = self.new(".signed.json")
        self.works("sign", document, "--output", signed, CAGENTS_RELEASE_SIGNING_KEY=str(self.keys / "recovery"))
        self.assertIn("signed by cagents-recovery", self.works("check", signed))

    def test_it_does_not_sign_what_no_build_would_accept(self):
        document = self.make("--candidate", "0.2.22")
        output = self.root / "refused.json"
        key = ("--key", self.keys / "actions")
        self.refuses(f"signed by a key that {status.KEYS} does not list", "sign", document, "--output", output,
                     "--key", self.keys / "stranger")
        self.refuses("name the key", "sign", document, "--output", output)
        self.refuses("at most 4 signatures", "sign", document, "--output", output, *key * 5)
        good = json.loads(document.read_text())
        for said, changed in (
            ("the status has unknown fields: withdraw", {"withdraw": []}),
            ("a withdrawn version has unknown fields: goback",
             {"withdrawn": [{"version": "0.2.20", "reason": "It hangs.", "goback": True}]}),
            ("a withdrawn version lacks reason", {"withdrawn": [{"version": "0.2.20"}]}),
            ("0.2.20 are not among", {"withdrawn": [{"version": "0.2.20", "reason": "It hangs.", "targets": []}]}),
            ("0.2.20 are not among", {"withdrawn": [{"version": "0.2.20", "reason": "It hangs.", "targets": ["linux"]}]}),
            ("neither true nor false", {"withdrawn": [{"version": "0.2.20", "reason": "It hangs.", "go_back": "yes"}]}),
            ("a version is taken back twice", {"withdrawn": [{"version": "0.2.20", "reason": "It hangs."}] * 2}),
            ("it is not a status of cagents in schema 1", {"schema": 2}),
            ("it is not a status of cagents in schema 1", {"product": "ceditor"}),
            ("its number is not a whole number from 1", {"number": 0}),
            ("its number is not a whole number from 1", {"number": True}),
            ("its number is not a whole number from 1", {"number": "1"}),
        ):
            with self.subTest(changed=changed):
                document.write_text(json.dumps(good | changed))
                self.refuses(said, "sign", document, "--output", output, *key)
                self.refuses(said, "check", self.by_hand(document.read_text()))
        for text, said in (("[]", "it is not a JSON object"), ("{", "it is not JSON"),
                           ('{"number": 1, "number": 2}', "a field is there twice"),
                           (json.dumps({"product": "cagents", "schema": 1, "number": 1}), "the status lacks withdrawn")):
            document.write_text(text)
            self.refuses(said, "sign", document, "--output", output, *key)
        self.assertFalse(output.exists())

    def test_checking_one_reads_it_as_the_app_does(self):
        document = self.make("--candidate", "0.2.22")
        text = document.read_text()
        for said, path in (
            ("a signature does not match", self.by_hand(text, signed=text.replace("0.2.22", "0.2.99"))),
            (f"signed by a key that {status.KEYS} does not list", self.by_hand(text, "stranger")),
            ("it is signed as 'cagents-release', not as 'cagents-status'",
             self.by_hand(text, signatures=self.signature(text.encode(), "actions", "cagents-release").decode())),
            ("there is no signature", self.by_hand(text, signatures="\n")),
            ("the signatures are malformed", self.by_hand(text, signatures="see below")),
            ("the signatures are malformed", self.by_hand(text, signatures=status.BEGIN)),
            ("a signature is malformed", self.by_hand(text, signatures=f"{status.BEGIN}\nAAAA\n{status.END}")),
            ("there are more than 4 signatures",
             self.by_hand(text, signatures=self.signature(text.encode(), "actions").decode() * 5)),
            ("the file has unknown fields: note", self.by_hand(text, note="")),
            ("it is larger than 262144 bytes", self.by_hand(text, signatures=" " * status.LIMIT)),
        ):
            with self.subTest(said=said):
                self.refuses(said, "check", path)
        self.refuses("no status is published", "check")
        self.publish("--candidate", "0.2.22")
        self.assertIn("Installed builds accept status 1, signed by cagents-actions:\n\n{", self.works("check"))

    def test_a_security_key_must_have_been_touched(self):
        def string(value):
            return len(value).to_bytes(4, "big") + value

        kind = b"sk-ssh-ed25519@openssh.com"
        # Any point will do: only the flag is looked at here, and no signature by it is genuine.
        point = base64.b64decode((self.keys / "actions.pub").read_text().split()[1])[-32:]
        public = string(kind) + string(point) + string(b"ssh:")
        with (self.root / "repo" / status.KEYS).open("a") as keys:
            keys.write(f"{kind.decode()} {base64.b64encode(public).decode()} security\n")
        text = self.make("--candidate", "0.2.22").read_text()
        for flags, said in ((0, "it was signed without touching the security key"), (1, "a signature does not match")):
            signature = string(kind) + string(bytes(64)) + bytes([flags]) + bytes(4)
            blob = b"SSHSIG" + (1).to_bytes(4, "big") + b"".join(
                map(string, (public, b"cagents-status", b"", b"sha512", signature)))
            armored = f"{status.BEGIN}\n{base64.b64encode(blob).decode()}\n{status.END}\n"
            self.refuses(said, "check", self.by_hand(text, signatures=armored))

    # Publishing

    def test_the_first_one_makes_a_prerelease_that_is_never_the_latest(self):
        signed = self.signed(self.make("--candidate", "0.2.22"))
        self.refuses("not published", "publish", signed)
        self.refuses("not published", "publish", signed, stdin="2\n")
        self.assertIsNone(self.entry("update-status"))
        shown = self.works("publish", signed, stdin="1\n")
        self.assertIn(json.loads(signed.read_text())["signed"], shown)
        self.assertIn("https://github.com/CarsonBurke/cagents/releases/download/update-status/cagents-update-status.json", shown)
        entry = self.entry("update-status")
        self.assertEqual((entry["prerelease"], entry["draft"], self.state["latest"]), (True, False, "v0.2.21"))
        self.assertEqual([asset["name"] for asset in entry["assets"]], ["cagents-update-status.json"])
        self.assertEqual(self.served(), json.loads(signed.read_text()))
        self.assertIn("Published status 1", self.works("publish", signed))

    def test_a_status_from_another_published_one_is_refused(self):
        older = self.signed(self.make("--candidate", "0.2.22"))
        self.works("publish", older, "--yes")
        meanwhile = self.signed(self.make("--withdraw", "0.2.20", "--reason", "It hangs."))
        late = self.signed(self.make("--latest", "0.2.21"))
        self.works("publish", meanwhile, "--yes")
        self.refuses("status 2 does not follow the published 2; make it again", "publish", late, "--yes")
        self.refuses("status 1 does not follow the published 2; make it again", "publish", older, "--yes")
        ahead = json.loads(json.loads(late.read_text())["signed"]) | {"number": 4}
        self.refuses("status 4 does not follow the published 2", "publish", self.by_hand(json.dumps(ahead)), "--yes")
        self.assertEqual(self.served(), json.loads(meanwhile.read_text()))

    def test_one_published_during_the_upload_wins(self):
        self.publish("--candidate", "0.2.22")
        mine = self.signed(self.make("--latest", "0.2.21"))
        other = self.signed(self.make("--withdraw", "0.2.20", "--reason", "It hangs."))
        shutil.copy(other, self.root / "meanwhile")
        self.refuses("another status was published meanwhile", "publish", mine, "--yes")
        self.assertEqual(self.served(), json.loads(other.read_text()))
        self.assertEqual(len(self.entry("update-status")["assets"]), 1)

    def test_what_changed_on_github_since_it_was_made_is_refused(self):
        signed = self.signed(self.make("--candidate", "0.2.22"))
        self.load()["latest"] = "v0.2.22"
        self.save()
        self.refuses("the candidate 0.2.22 is not newer than 0.2.22", "publish", signed, "--yes")
        self.state["latest"] = "v0.2.21"
        self.save()
        self.works("publish", signed, "--yes")
        withdrawn = self.signed(self.make("--withdraw", "0.2.20", "--reason", "It hangs."))
        self.state = self.load()
        self.state["latest"] = "v0.2.20"
        self.save()
        self.refuses("GitHub offers 0.2.20 to everybody", "publish", withdrawn, "--yes")

    def test_a_version_that_the_latest_release_leads_older_builds_to_is_not_taken_back_yet(self):
        # 0.2.20 was the first of its trust generation, so the good 0.2.21 still names it to the builds of the one before.
        self.load()
        raw = b'{"version": "0.2.20"}'
        latest = next(entry for entry in self.state["releases"] if entry["tag_name"] == "v0.2.21")
        older = next(asset for asset in latest["assets"] if asset["name"] == "release-metadata.json")
        (self.root / f"blob-{older['id']}").write_bytes(raw)
        older["size"] = len(raw)
        self.save()
        withdraw = ("--withdraw", "0.2.20", "--reason", "It hangs.")
        self.refuses("GitHub's latest release, 0.2.21, leads builds of an older trust generation to 0.2.20; "
                     'first follow "Taking a release back"', "make", *withdraw, "--output", self.root / "refused.json")
        self.make("--withdraw", "0.2.22", "--reason", "It hangs.")
        self.release("0.2.19")
        self.state["latest"] = "v0.2.19"
        self.save()
        self.make(*withdraw)

    def test_a_release_that_could_become_the_latest_is_refused(self):
        self.publish("--candidate", "0.2.22")
        signed = self.signed(self.make("--latest", "0.2.21"))
        self.load()
        for change in ({"prerelease": False}, {"draft": True}):
            self.entry_change("update-status", prerelease=True, draft=False)
            self.entry_change("update-status", **change)
            self.refuses("prerelease" if "prerelease" in change else "no draft of it", "publish", signed, "--yes")

    def test_a_damaged_upload_leaves_the_old_one(self):
        self.publish("--candidate", "0.2.22")
        before = self.served()
        signed = self.signed(self.make("--latest", "0.2.21"))
        (self.root / "damages-uploads").touch()
        self.refuses("does not serve the status as it was uploaded; the old one still counts", "publish", signed, "--yes")
        self.assertEqual(self.served(), before)
        (self.root / "damages-uploads").unlink()
        self.works("publish", signed, "--yes")
        self.assertEqual(self.served(), json.loads(signed.read_text()))

    def test_it_goes_on_from_wherever_it_stopped(self):
        start = json.dumps(self.state)
        for first in (True, False):
            (self.root / "github.json").write_text(start)
            if not first:
                self.publish("--candidate", "0.2.22")
            signed = self.signed(self.make("--withdraw", "0.2.20", "--reason", "It hangs."))
            new, old = json.loads(signed.read_text()), self.served()
            ready = self.load()
            ready["changes"] = 0
            # Create the release or not, upload, delete the old asset or not, rename.
            for change in range(1, 4):
                for when in ("before", "after"):
                    with self.subTest(first=first, change=change, when=when):
                        (self.root / "github.json").write_text(json.dumps(ready))
                        self.refuses("connection reset", "publish", signed, "--yes", CUT=f"{change} {when}")
                        self.assertEqual(self.load()["changes"], change)
                        # Nobody reads half a one, and what is there still says the newest number.
                        if self.served() is None and not first:
                            leftover, = self.entry("update-status")["assets"]
                            self.assertEqual(json.loads((self.root / f"blob-{leftover['id']}").read_text()), new)
                            self.assertIn('"number": 3', self.works("make", "--latest", "0.2.21", "--output", self.new(".json")))
                        else:
                            self.assertIn(self.served(), (old, new))
                        self.works("publish", signed, "--yes")
                        self.assertEqual(self.served(), new)
                        self.assertEqual(len(self.entry("update-status")["assets"]), 1)
            (self.root / "github.json").write_text(json.dumps(ready))
            self.works("publish", signed, "--yes", CUT="4 before")

    def test_the_next_one_goes_on_from_one_that_stopped(self):
        self.publish("--candidate", "0.2.22")
        stopped = self.signed(self.make("--withdraw", "0.2.20", "--reason", "It hangs."))
        self.load()["changes"] = 0
        self.save()
        self.refuses("connection reset", "publish", stopped, "--yes", CUT="3 before")
        self.assertIsNone(self.served())
        self.publish("--latest", "0.2.21")
        self.assertEqual((self.document()["number"], self.document()["withdrawn"][0]["version"]), (3, "0.2.20"))
        self.assertEqual(len(self.entry("update-status")["assets"]), 1)

    # GitHub Actions

    def test_the_workflow_signs_only_the_document_somebody_approved(self):
        document = self.make("--candidate", "0.2.22")
        approved = hashlib.sha256(document.read_bytes()).hexdigest()
        scratch = self.root / "memory"
        scratch.mkdir()
        env = {"RELEASE_SIGNING_KEY": (self.keys / "actions").read_text().rstrip("\n"), "CAGENTS_SIGNING_SCRATCH": str(scratch)}
        output = self.new(".signed.json")
        self.works("sign-status", document, approved, output, script="release-actions", **env)
        self.assertEqual(json.loads(output.read_text())["signed"], document.read_text())
        self.works("publish", output, "--yes")
        refused = self.root / "refused.json"
        for said, sha256, changed in (
            ("not the approved", "0" * 64, {}),
            ("RELEASE_SIGNING_KEY is not available to this job", approved, {"RELEASE_SIGNING_KEY": ""}),
            ("cannot sign the status", approved, {"RELEASE_SIGNING_KEY": (self.keys / "stranger").read_text()}),
        ):
            self.refuses(said, "sign-status", document, sha256, refused, script="release-actions", **(env | changed))
            self.assertFalse(refused.exists())
        self.assertEqual(list(scratch.iterdir()), [])

    def test_the_workflow_says_which_setting_is_missing(self):
        gh = self.root / "bin/gh"
        gh.write_text('#!/bin/sh\n[ "$4" = repos/CarsonBurke/cagents/environments/release/deployment-branch-policies ] || exit 99\n'
                      'cat "$FIXTURE/policies"\n')
        tag, branch = {"name": "v*", "type": "tag"}, {"name": "main", "type": "branch"}
        for policies, allowed in (([tag], False), ([tag, branch], True), ([tag | {"name": "main"}], False), ([], False),
                                  ([branch | {"name": "main-2"}], False)):
            (self.root / "policies").write_text(json.dumps({"branch_policies": policies}))
            done = self.run_status("require-status-environment", script="release-actions")
            self.assertEqual(done.returncode, 0 if allowed else 1, policies)
        (self.root / "policies").unlink()
        self.assertIn("cannot read which branches", self.run_status("require-status-environment", script="release-actions").stderr)
        # The workflow's header says it in the same words.
        sentence = done.stderr.removeprefix("release-actions: ").split(" See ")[0]
        self.assertIn("deployment branch rule", sentence)
        header = " ".join(re.sub(r"(?m)^#", "", workflow().split("\non:\n")[0]).split())
        self.assertIn(sentence, header)

    def test_the_key_is_only_where_an_approved_document_is_signed(self):
        text = workflow()
        jobs = dict(re.findall(r"^  ([\w-]+):\n((?:^    .*\n|\n)*)", text.split("\njobs:\n")[1], re.MULTILINE))
        self.assertEqual(list(jobs), ["document", "sign", "publish"])
        self.assertEqual(re.findall(r"(?m)^  (\w+):$", text.split("\non:\n")[1].split("\npermissions:")[0]), ["workflow_dispatch"])
        self.assertIn("\npermissions: {}\n", text)
        self.assertIn("concurrency:\n  group: update-status\n  cancel-in-progress: false\n", text)
        self.assertIn("    if: github.ref == 'refs/heads/main'\n", jobs["document"])
        self.assertIn("    needs: document\n    if: github.ref == 'refs/heads/main' && inputs.sha256 != ''\n", jobs["sign"])
        self.assertIn("    needs: sign\n", jobs["publish"])
        for name, job in jobs.items():
            self.assertEqual("environment: release" in job, name == "sign")
            self.assertEqual("secrets.RELEASE_SIGNING_KEY" in job, name == "sign")
            self.assertEqual("contents: write" in job, name == "publish")
            # An input inside a script could be a command.
            self.assertNotIn("${{", "".join(re.findall(r"        run: (?:\|\n(?:          .*\n|\n)*|.*\n)", job)))
        self.assertLess(jobs["document"].index("require-status-environment"), jobs["document"].index("release-status make"))

    def test_the_workflow_makes_the_same_document_from_the_same_inputs(self):
        step = workflow().split("- name: Make the status that follows the published one\n")[1].split("      - name:")[0]
        script = textwrap.dedent(step.split("        run: |\n")[1])
        inputs = {"WITHDRAW": "", "REASON": "", "PLATFORM": "all", "GO_BACK": "false", "RESTORE": "", "CANDIDATE": "",
                  "LATEST": "", "APPROVED": ""}
        self.assertEqual(set(re.findall(r"(?m)^          (\w+): \$\{\{ inputs", step)), set(inputs))

        def run(**given):
            temporary = Path(tempfile.mkdtemp(dir=self.root))
            done = subprocess.run(["bash", "-eo", "pipefail", "-c", script], cwd=self.root / "repo", text=True, capture_output=True,
                                  env={"PATH": f"{self.root / 'bin'}:/usr/bin:/bin", "HOME": str(self.root), "FIXTURE": str(self.root),
                                       "RUNNER_TEMP": str(temporary), "GITHUB_STEP_SUMMARY": str(temporary / "summary"),
                                       **inputs, **given})
            document = temporary / "update-status.json"
            return done, document.read_text() if document.exists() else None, temporary / "summary"

        given = {"WITHDRAW": "0.2.20", "REASON": "--go-back `rm -rf` $(id)", "PLATFORM": MAC, "GO_BACK": "true", "CANDIDATE": "0.2.22"}
        done, document, summary = run(**given)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(json.loads(document), {
            "product": "cagents", "schema": 1, "number": 1, "candidate": "0.2.22", "withdrawn": [
                {"version": "0.2.20", "reason": given["REASON"], "go_back": True, "targets": [MAC]}]})
        sha256 = hashlib.sha256(document.encode()).hexdigest()
        self.assertIn(f"{textwrap.indent(document, '    ')}\nSHA-256: {sha256}\n", summary.read_text())
        self.assertIn("Nothing is signed.", summary.read_text())
        again, same, summary = run(**given, APPROVED=sha256)
        self.assertEqual((again.returncode, same), (0, document), again.stderr)
        self.assertNotIn("Nothing is signed.", summary.read_text())
        other, _, _ = run(**given | {"REASON": "It hangs."}, APPROVED=sha256)
        self.assertEqual(other.returncode, 1)
        self.assertIn(f"The approved document has SHA-256 {sha256}", other.stdout)


if __name__ == "__main__":
    unittest.main()
