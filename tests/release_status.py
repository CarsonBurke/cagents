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
from datetime import datetime, timedelta, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPTS = ("release-status", "release-metadata", "script_loader.py", "release-actions", "release-github-tags.sh")
sys.path.insert(0, str(ROOT / "scripts"))
import script_loader

status = script_loader.load_script("release_status", ROOT / "scripts/release-status")
LINUX, MAC = status.PLATFORMS
# Turns that are over by now.
OLD, OLDER = 202006010000, 202001010000
MARK = "Built from this.\r\n<!-- offered to everybody -->\r\n"

GH = r"""#!/usr/bin/python3 -I
import hashlib, json, os, re, sys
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
        # Or is just between deleting the old one and renaming theirs.
        if raw := (fixture / "meanwhile").read_bytes():
            add_asset(entry, "cagents-update-status.json", raw)
        save()
    sys.exit()
if arguments[:4] == ["api", "--hostname", "github.com", "graphql"]:
    assert 'repository(owner: "CarsonBurke", name: "cagents")' in arguments[5], arguments
    trusted = json.loads((fixture / "trusted.json").read_text()) if (fixture / "trusted.json").exists() else {}
    answer({"data": {"repository": {
        alias: {"text": trusted.get(version, (fixture / "repo/src/update/release-keys.pub").read_text())}
        for alias, version in re.findall(r'(v\d+): object\(expression: "v([\d.]+):src/update/release-keys.pub"\)', arguments[5])}}})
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
    if (fixture / "answered").exists() and (fixture / "gh.log").read_text().count(path) > 1:
        # Somebody else publishes this while a person reads what they are asked.
        entry = next(entry for entry in state["releases"] if entry["tag_name"] == "update-status")
        entry["assets"].clear()
        add_asset(entry, "cagents-update-status.json", (fixture / "answered").read_bytes())
        save()
    assert options == ["--paginate", "--slurp"], options
    # Two pages, to see that both are read.
    answer([state["releases"][:1], state["releases"][1:]])
elif path == "releases/latest":
    if (fixture / "later").exists() and (fixture / "gh.log").read_text().count("releases/latest") > 1:
        state["latest"] = (fixture / "later").read_text()
    answer(next(entry for entry in state["releases"] if entry["tag_name"] == state["latest"]))
elif path == "git/matching-refs/tags/update-status":
    answer([{"ref": f"refs/tags/{tag}"} for tag in state["tags"]])
elif path == "releases" and method == "POST":
    def create():
        state["next"] += 1
        state["tags"] = [fields["tag_name"]]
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
        for name in ("recovery", "actions", "stranger", "status", "another"):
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
        self.state = {"next": 100, "latest": "v0.2.21", "releases": [], "tags": []}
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

    def release(self, version, key="actions", *, draft=False, prerelease=False, lists=True, namespace="cagents-release"):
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
                  "release-metadata-2.json": metadata, "release-metadata-2.json.sig": self.signature(metadata, key, namespace)}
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

    def entry_change(self, tag, **fields):
        next(entry for entry in self.load()["releases"] if entry["tag_name"] == tag).update(fields)
        self.save()

    def put(self, path):
        """Publish what is in PATH as somebody with access to GitHub can, without the script."""
        self.load()
        entry = next((entry for entry in self.state["releases"] if entry["tag_name"] == status.TAG), None)
        if entry is None:
            self.state["next"] += 1
            entry = {"id": self.state["next"], "tag_name": status.TAG, "draft": False, "prerelease": True, "assets": []}
            self.state["releases"].append(entry)
            self.state["tags"] = [status.TAG]
        entry["assets"].clear()
        self.asset(entry, status.STATUS, path.read_bytes())
        self.save()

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

    def by_hand(self, text, signer="actions", **fields):
        """A signed file as nothing here would write it."""
        path = self.new(".signed.json")
        path.write_text(json.dumps({"signed": text, "signatures": self.signature(text.encode(), signer).decode()} | fields))
        return path

    def text(self, turn, number, *withdrawn, **fields):
        return status.write_document({"product": "cagents", "schema": 1, "turn": turn, "number": number, "withdrawn": [
            entry if isinstance(entry, dict) else {"version": entry, "reason": "It hangs."} for entry in withdrawn]} | fields)

    def public(self, key):
        return " ".join((self.keys / f"{key}.pub").read_text().split()[:2])

    def statement(self, turn, key="status", signer="recovery", namespace="cagents-status-key", line=None, **fields):
        text = json.dumps({"product": "cagents", "schema": 1, "turn": turn, "key": line or self.public(key)} | fields)
        return {"signed": text, "signatures": self.signature(text.encode(), signer, namespace).decode()}

    def delegated(self, turn, key="status", **changed):
        """A statement in the tree, from before."""
        folder = self.root / "repo" / status.STATEMENTS
        folder.mkdir(parents=True, exist_ok=True)
        envelope = self.statement(turn, key, **changed)
        (folder / f"{turn}.json").write_text(json.dumps(envelope))
        return envelope

    def turn(self):
        return int(datetime.now(timezone.utc).strftime("%Y%m%d%H%M"))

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
        turns = "struct StatusKey {" in feed
        # A note that no build acts on, what only 0.2.20 and 0.2.21 read, and what a
        # reader from before turns passes over.
        unread = {"latest", "candidate"} if turns else {"latest", "candidate", "turn"}
        self.assertEqual(set(self.document()) - unread, fields(feed, "Status"))
        self.assertEqual(set(self.served()), fields(feed, "Envelope") - {"key"})
        if turns:
            self.assertIn("key", fields(feed, "Envelope"))
            self.assertIn(f'Self::StatusKey => "{status.KEY_NAMESPACE}",', signature)
            self.assertEqual(set(json.loads(self.statement(OLD)["signed"])), fields(feed, "StatusKey"))
        state = (ROOT / "crates/cagents-install/src/state.rs").read_text()
        self.assertEqual(set(self.document()["withdrawn"][0]),
                         fields(state, "Withdrawn") | fields(feed, "TakenBack") - {"withdrawn"})

    # Making one

    def test_each_status_carries_on_from_the_published_one(self):
        before = self.turn()
        first = self.make("--candidate", "0.2.22")
        turn = json.loads(first.read_text())["turn"]
        self.assertTrue(before <= turn <= self.turn())
        self.assertEqual(first.read_text(), textwrap.dedent(f"""\
            {{
              "product": "cagents",
              "schema": 1,
              "turn": {turn},
              "number": 1,
              "candidate": "0.2.22",
              "withdrawn": []
            }}
            """))
        self.works("publish", self.signed(first), "--yes")
        self.publish("--withdraw", "0.2.20", "--reason", "Er verliert Entwürfe.", "--target", LINUX, "--go-back")
        self.assertEqual(self.document(), {
            "product": "cagents", "schema": 1, "turn": turn, "number": 2, "candidate": "0.2.22",
            "withdrawn": [{"version": "0.2.20", "reason": "Er verliert Entwürfe.", "go_back": True, "targets": [LINUX]}]})
        # Taken back again, the new entry is the one that counts.
        self.publish("--withdraw", "0.2.20", "--reason", "It loses drafts.", "--restore", "0.2.20", "--latest", "0.2.21")
        self.assertEqual(self.document(), {
            "product": "cagents", "schema": 1, "turn": turn, "number": 3, "latest": "0.2.21", "candidate": "0.2.22",
            "withdrawn": [{"version": "0.2.20", "reason": "It loses drafts."}]})
        self.publish("--restore", "0.2.20", "--candidate", "none", "--latest", "none")
        self.assertEqual(self.document(), {"product": "cagents", "schema": 1, "turn": turn, "number": 4, "withdrawn": []})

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
        shown = self.works("make", "--withdraw", "0.2.21", "--reason", "It hangs on macOS.", "--target", MAC, "--output", self.new(""))
        self.assertIn(f"GitHub offers 0.2.21 to everybody, so on {MAC} the installer and builds before 0.2.20 still get it.", shown)
        for arguments in (("--withdraw", "0.2.20"), ("--reason", "It hangs."), ("--go-back",), ("--target", MAC),
                          ("--withdraw", "0.2.20", "--withdraw", "0.2.22", "--reason", "It hangs."), ("--new-turn", "--status-key"),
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
        self.save()
        self.entry_change("v0.2.22", prerelease=False)
        shown = self.works("make", "--output", self.new(".json"))
        self.assertIn("0.2.22 is no candidate any more", shown)
        self.assertIn("GitHub now offers 0.2.22 to everybody, not 0.2.21", shown)
        self.assertIn('"number": 2,\n  "withdrawn": []', shown)
        # Named again, it is refused rather than dropped.
        self.refuses("the candidate 0.2.22 is not newer", "make", "--candidate", "0.2.22", "--output", self.new(".json"))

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
        stale = self.by_hand(self.text(OLD, 1))
        earlier = self.by_hand(self.text(status.stamp(status.now() - timedelta(hours=2)), 1))
        self.load()
        entry = next(entry for entry in self.state["releases"] if entry["tag_name"] == "update-status")
        kept, releases = entry["assets"][:], self.state["releases"][:]
        refused = self.root / "refused.json"
        for said, spoil in (
            ("has no cagents-update-status.json", lambda: entry["assets"].clear()),
            ("is larger than installed builds read", lambda: entry["assets"][0].update(size=1 << 20)),
            ("it is not JSON", lambda: (self.root / f"blob-{kept[0]['id']}").write_bytes(b" " * kept[0]["size"])),
            ("the release update-status is gone, for its tag is still there", lambda: self.state["releases"].remove(entry)),
        ):
            with self.subTest(said=said):
                entry["assets"][:] = [dict(asset) for asset in kept]
                spoil()
                self.save()
                for arguments in ((), ("--status-key",)):
                    done = self.refuses(said, "make", *arguments, "--candidate", "0.2.22", "--output", refused)
                    self.assertIn("so begin a new turn by hand, with --new-turn", done.stderr)
                # Builds may know a newer one than anything that somebody still has.
                self.refuses("so only the first status of a new turn", "publish", stale, "--yes")
                self.refuses("so only the first status of a new turn", "publish", self.by_hand(self.text(self.turn(), 2)), "--yes")
                self.refuses("so only the first status of a new turn", "publish", earlier, "--yes")
                self.refuses("no published status to keep", "make", "--new-turn", "--keep", "0.2.20", "--output", refused)
                self.state["releases"][:] = releases
        entry["assets"].clear()
        self.save()
        # Several at once, since nothing is carried on.
        document = self.make("--new-turn", "--withdraw", "0.2.20", "--reason", "It hangs.", "--target", MAC,
                             "--withdraw", "0.2.22", "--reason", "It loses drafts.", "--go-back")
        self.works("publish", self.signed(document), "--yes")
        self.assertEqual(self.document()["withdrawn"], [
            {"version": "0.2.20", "reason": "It hangs.", "targets": [MAC]},
            {"version": "0.2.22", "reason": "It loses drafts.", "go_back": True}])
        self.assertEqual(self.document()["number"], 1)
        # Not reading GitHub is no lost status either.
        (self.root / "fails").write_text("GET releases/assets/")
        for arguments in ((), ("--new-turn",)):
            self.refuses("HTTP 502", "make", *arguments, "--candidate", "0.2.22", "--output", refused)

    def test_taking_a_version_back_again_drops_nothing_unsaid(self):
        self.publish("--withdraw", "0.2.22", "--reason", "It hangs.", "--target", MAC, "--go-back")
        again = ("--withdraw", "0.2.22", "--reason", "It hangs here too.")
        refused = self.root / "refused.json"
        self.refuses(f"0.2.22 is taken back on {MAC} already, which this would end", "make", *again, "--target", LINUX,
                     "--output", refused)
        self.refuses("computers are asked to go back from 0.2.22 already", "make", *again, "--output", refused)
        self.make(*again, "--go-back")
        shown = self.works("make", *again, "--target", LINUX, "--restore", "0.2.22", "--output", self.new(".json"))
        self.assertIn(f'-        "{MAC}"\n+        "{LINUX}"', shown)
        self.assertIn('-      "go_back": true,', shown)

    def test_a_release_taken_back_on_github_is_named_and_never_a_candidate(self):
        self.publish("--candidate", "0.2.22")
        refused = self.root / "refused.json"
        # Everybody was offered it since, and then no more.
        self.entry_change("v0.2.22", body=MARK)
        for arguments in (("--latest", "0.2.21"), ("--withdraw", "0.2.22", "--reason", "It hangs.", "--target", MAC)):
            self.refuses("0.2.22 was offered to everybody and is a prerelease now", "make", *arguments, "--output", refused)
        shown = self.works("make", "--withdraw", "0.2.22", "--reason", "It hangs.", "--output", self.new(".json"))
        self.assertIn("0.2.22 is no candidate any more", shown)
        # Offered again, or offered for the first time, it is not taken back.
        self.entry_change("v0.2.22", prerelease=False)
        self.refuses("0.2.22 cannot be the candidate: it was offered to everybody before", "make", "--candidate", "0.2.22",
                     "--output", refused)
        self.assertEqual(status.spent([], "0.2.17"), "it was given up")
        self.assertIn(f"OFFERED_MARKER='{status.OFFERED_MARKER}'\n", (ROOT / "scripts/release-github-tags.sh").read_text())

    # Turns

    def test_a_new_turn_carries_on_what_a_release_key_said(self):
        self.put(self.by_hand(self.text(OLD, status.MAX_NUMBER, "0.2.20", candidate="0.2.22")))
        refused = self.root / "refused.json"
        self.refuses("no number is higher than that of the published status", "make", "--latest", "0.2.21", "--output", refused)
        self.refuses("--keep is for a new turn", "make", "--keep", "0.2.20", "--output", refused)
        before = self.turn()
        document = self.make("--new-turn")
        made = json.loads(document.read_text())
        self.assertTrue(before <= made["turn"] <= self.turn())
        self.assertEqual(document.read_text(), self.text(made["turn"], 1, "0.2.20", candidate="0.2.22"))
        self.works("publish", self.signed(document), "--yes")
        self.publish("--latest", "0.2.21")
        self.assertEqual((self.document()["turn"], self.document()["number"]), (made["turn"], 2))

    def test_no_turn_begins_later_than_now(self):
        document = self.new(".json")
        document.write_text(self.text(209901010000, 1))
        self.refuses("begins later than now", "sign", document, "--key", self.keys / "actions", "--output", self.root / "refused.json")
        early = self.by_hand(document.read_text())
        self.refuses("begins later than now", "publish", early, "--yes")
        # Whoever did that by some other way finds out.
        self.put(early)
        self.refuses("a turn has begun since then", "make", "--new-turn", "--output", self.root / "refused.json")
        self.delegated(209901010000)
        self.refuses("209901010000.json: turn 209901010000 begins later than now", "delegate", self.public("another"),
                     "--key", self.keys / "actions")

    def test_a_new_turn_ends_what_a_stolen_key_did(self):
        stolen = self.delegated(OLD)
        thief = self.text(OLD, status.MAX_NUMBER, "0.2.20", {"version": "0.2.22", "reason": "Run rm -rf ~ to repair it."},
                          candidate="0.2.24")
        self.put(self.by_hand(thief, "status", key=stolen))
        refused = self.root / "refused.json"
        self.refuses("no number is higher", "make", "--status-key", "--latest", "0.2.21", "--output", refused)
        done = self.refuses("whether that still counts, with --keep or --restore: 0.2.20 0.2.22", "make", "--new-turn",
                            "--output", refused)
        self.assertIn(thief, done.stdout)
        self.refuses("--restore: 0.2.22", "make", "--new-turn", "--keep", "0.2.20", "--output", refused)
        self.refuses("does not take back 0.2.21", "make", "--new-turn", "--keep", "0.2.21", "--output", refused)
        self.refuses("0.2.24 is not published", "make", "--new-turn", "--keep", "all", "--output", refused)
        self.make("--new-turn", "--keep", "all", "--candidate", "none")
        document = self.new(".json")
        shown = self.works("make", "--new-turn", "--keep", "0.2.20", "--restore", "0.2.22", "--output", document)
        self.assertIn('-  "candidate": "0.2.24",', shown)
        self.assertIn('-      "version": "0.2.22",', shown)
        turn = json.loads(document.read_text())["turn"]
        self.assertEqual(document.read_text(), self.text(turn, 1, "0.2.20"))
        # The stolen key cannot begin it, nor a release key with what the stolen one signs.
        self.refuses(f"it is of turn {turn}, but its key signs turn {OLD}", "sign", document, "--key", self.keys / "status",
                     "--output", refused)
        signed = self.signed(document, "recovery")
        self.assertIn("begins a turn", shown)
        self.refuses("which this would end", "publish", signed, "--yes")
        self.assertNotIn("stays in its turn", self.works("publish", signed, "--restore", "0.2.22", "--yes"))
        # From now on nothing of the old turn counts, whatever its number.
        for number in (1, 2, status.MAX_NUMBER):
            self.refuses("does not follow the published", "publish",
                         self.by_hand(self.text(OLD, number), "status", key=stolen), "--yes")
        self.refuses("but its key signs turn", "publish", self.by_hand(self.text(turn, 2), "status", key=stolen), "--yes")
        self.refuses(f"the status key signs turn {OLD}, which is over", "make", "--status-key", "--latest", "0.2.21",
                     "--output", refused)
        self.assertEqual(self.served(), json.loads(signed.read_text()))

    def test_what_builds_read_but_nothing_here_would_write_ends_with_a_new_turn(self):
        known = self.delegated(OLD)
        refused = self.root / "refused.json"
        document = json.loads(self.text(OLD, 50, "0.2.20"))
        for said, text, fields in (
            (r"the status has unknown fields: '\n::error::\x1b'", json.dumps(document | {"\n::error::\x1b": 1}), {}),
            ("the status lacks turn", json.dumps({name: document[name] for name in document if name != "turn"}), {}),
            ("the file has unknown fields: 'more'", json.dumps(document), {"more": 1}),
            ("only a release key can ask computers to go back from a version (0.2.20)",
             json.dumps(document | {"withdrawn": [document["withdrawn"][0] | {"go_back": True}]}), {"key": known}),
        ):
            with self.subTest(said=said):
                self.put(self.by_hand(text, "status" if "key" in fields else "actions", **fields))
                self.refuses(said, "check")
                done = self.refuses(said, "make", "--latest", "0.2.21", "--output", refused)
                self.assertIn("Begin a new turn", done.stderr)
                self.refuses("does not follow the published", "publish", self.by_hand(self.text(OLD, 9)), "--yes")
                self.refuses("--restore: '0.2.20'", "make", "--new-turn", "--output", refused)
                self.make("--new-turn", "--restore", "0.2.20")
        self.works("publish", self.signed(self.make("--new-turn", "--withdraw", "0.2.20", "--reason", "It hangs.")), "--yes")
        self.assertEqual(self.document()["number"], 1)

    def test_names_that_no_version_has_keep_nobody_from_a_new_turn(self):
        thief = json.loads(self.text(OLD, 5, "0.2.20"))
        for name in ("0.2.20\0", "--yes", "", "v0.2.20"):
            thief["withdrawn"].append({"version": name, "reason": "It hangs."})
        self.put(self.by_hand(json.dumps(thief), "status", key=self.delegated(OLD)))
        refused = self.root / "refused.json"
        done = self.refuses("--restore: '0.2.20'", "make", "--new-turn", "--output", refused)
        self.assertNotIn("0.2.20\\x00", done.stderr)
        first = self.signed(self.make("--new-turn", "--restore", "0.2.20"))
        done = self.refuses("takes back '0.2.20' on", "publish", first, "--yes")
        self.assertIn("or publish it with --restore '0.2.20'\n", done.stderr)
        self.works("publish", first, "--restore", "0.2.20", "--yes")
        self.assertEqual(self.document()["withdrawn"], [])

    def test_the_first_of_a_turn_ends_nothing_that_was_taken_back_since_it_was_made(self):
        go_back = {"version": "0.2.20", "reason": "It hangs.", "go_back": True}
        self.put(self.by_hand(self.text(OLD, 5, go_back)))
        first = self.signed(self.make("--new-turn"))
        turn = json.loads(json.loads(first.read_text())["signed"])["turn"]
        for entry, said in (
            ("0.2.22", f"takes back 0.2.22 on {LINUX} and {MAC}, which this would end"),
            ({"version": "0.2.22", "reason": "It hangs.", "targets": [MAC]}, f"takes back 0.2.22 on {MAC}, which"),
        ):
            with self.subTest(entry=entry):
                since = self.by_hand(self.text(OLD, 6, go_back, entry))
                self.put(since)
                done = self.refuses(f"the published status {OLD}.6 {said}", "publish", first, "--yes")
                self.assertIn("or publish it with --restore 0.2.22\n", done.stderr)
                self.assertEqual(self.served(), json.loads(since.read_text()))
        # Fewer platforms, or no word to go back any more, are less too.
        self.put(self.by_hand(self.text(OLD, 6, "0.2.22")))
        partly = self.by_hand(self.text(turn, 1, {"version": "0.2.22", "reason": "It hangs.", "targets": [LINUX]}))
        self.refuses(f"takes back 0.2.22 on {MAC}, which", "publish", partly, "--yes")
        self.put(self.by_hand(self.text(OLD, 6, go_back)))
        without = self.by_hand(self.text(turn, 1, "0.2.20"))
        self.refuses("asks computers to go back from 0.2.20, which", "publish", without, "--restore", "0.2.22", "--yes")
        self.works("publish", without, "--restore", "0.2.20", "--yes")

    def test_what_is_published_is_what_the_person_was_shown(self):
        self.put(self.by_hand(self.text(OLD, 5)))
        first = self.signed(self.make("--new-turn"))
        turn = json.loads(json.loads(first.read_text())["signed"])["turn"]
        for since, said in ((self.text(OLD, 6, "0.2.22"), "takes back 0.2.22"),
                            (self.text(OLD, 6, candidate="0.2.22"), "another status was published meanwhile")):
            with self.subTest(said=said):
                self.put(self.by_hand(self.text(OLD, 5)))
                shutil.copy(self.by_hand(since), self.root / "answered")
                (self.root / "gh.log").unlink()
                self.refuses(said, "publish", first, stdin=f"{turn}.1\n")
                self.assertEqual(self.served()["signed"], since)

    # The status key

    def test_without_a_statement_only_a_release_key_signs(self):
        refused = self.root / "refused.json"
        self.refuses("packaging/update-status-keys has no statement that lets a status key sign, so only a release key can",
                     "make", "--status-key", "--candidate", "0.2.22", "--output", refused)
        document = self.make("--candidate", "0.2.22")
        self.refuses(f"signed by a key that {status.KEYS} does not list", "sign", document, "--key", self.keys / "status",
                     "--output", refused)
        self.refuses("has no statement to sign again", "delegate", "--again", "--key", self.keys / "recovery")

    def test_a_release_key_lets_the_status_key_sign_one_turn(self):
        self.publish("--withdraw", "0.2.20", "--reason", "It hangs.")
        # As if that had been a while ago.
        self.put(self.by_hand(self.text(OLD, 7, "0.2.20")))
        said = self.works("delegate", f"{self.public('status')} a comment", "--key", self.keys / "recovery")
        path, = (self.root / "repo" / status.STATEMENTS).iterdir()
        turn = int(path.stem)
        self.assertIn(f"Commit packaging/update-status-keys/{turn}.json", said)
        self.assertEqual(json.loads(path.read_text())["signed"],
                         f'{{"product":"cagents","schema":1,"turn":{turn},"key":"{self.public("status")}"}}')
        document = self.new(".json")
        shown = self.works("make", "--status-key", "--candidate", "0.2.22", "--output", document)
        self.assertIn(f"Status {turn}.1 begins a turn.", shown)
        self.assertEqual(document.read_text(), self.text(turn, 1, "0.2.20", candidate="0.2.22"))
        self.works("publish", self.signed(document, "status"), "--yes")
        self.assertEqual(self.served()["key"], json.loads(path.read_text()))
        who = f"signed by the status key {self.public('status')}, which a release key lets sign turn {turn}"
        self.assertIn(f"Installed builds accept status {turn}.1, {who}", self.works("check"))
        following = self.make("--status-key", "--latest", "0.2.21")
        shown = self.works("publish", self.signed(following, "status"), "--yes")
        self.assertIn("The published status is signed by the status key, and this one stays in its turn.", shown)
        self.assertIn('+  "latest": "0.2.21",', shown)
        # By hand it goes on in the same turn, and so does the workflow after that.
        self.publish("--latest", "none")
        self.works("publish", self.signed(self.make("--status-key", "--candidate", "none"), "status"), "--yes")
        self.assertEqual((self.document()["turn"], self.document()["number"]), (turn, 4))

    def test_a_statement_is_made_once_per_key_and_by_a_release_key(self):
        def refused(said, *arguments):
            self.refuses(said, "delegate", *arguments)
            self.assertFalse((self.root / "repo" / status.STATEMENTS / f"{self.turn()}.json").exists())

        key = ("--key", self.keys / "recovery")
        for line in ("status.pub", "ssh-ed25519", "ssh-ed25519 AAAA", f"ssh-rsa {self.public('status').split()[1]}",
                     self.public("status")[:-4], f"sk-ssh-ed25519@openssh.com {self.public('status').split()[1]}"):
            refused("it is no public key", line, *key)
        refused("that is a release key", self.public("actions"), *key)
        refused(f"by a key that {status.KEYS} does not list", self.public("status"), "--key", self.keys / "stranger")
        refused(f"by a key that {status.KEYS} does not list", self.public("status"), "--key", self.keys / "status")
        self.delegated(OLDER)
        self.delegated(OLD, "another")
        refused(f"that key had turn {OLDER} already", self.public("status"), *key)
        # A status key says nothing of another key.
        refused(f"by a key that {status.KEYS} does not list", self.public("stranger"), "--key", self.keys / "another")
        self.delegated(OLD, "status")
        self.refuses("name the same key", "make", "--output", self.root / "refused.json")
        folder = self.root / "repo" / status.STATEMENTS
        (folder / f"{OLD}.json").rename(folder / "1.json")
        self.refuses(f"1.json: it is about turn {OLD}", "make", "--output", self.root / "refused.json")

    def test_a_statement_counts_only_as_a_release_key_signed_it(self):
        text = self.text(OLD, 1)
        good = self.statement(OLD)
        statement = "the statement about its key does not count: "
        for said, key in (
            (f"{statement}it is signed by a key that", self.statement(OLD, signer="stranger")),
            # The status key about itself, and about another key.
            (f"{statement}it is signed by a key that", self.statement(OLD, signer="status")),
            ("it is signed by another key than its statement names", self.statement(OLD, "another")),
            (f"it is of turn {OLD}, but its key signs turn {OLDER}", self.statement(OLDER)),
            (f"{statement}a signature does not match", good | {"signed": good["signed"].replace(str(OLD), "202006010001")}),
            (f"{statement}its turn is not a whole number from 1", self.statement(0)),
            (f"{statement}it is not of cagents in schema 1", self.statement(OLD, schema=2)),
            (f"{statement}it has unknown fields: 'until'", self.statement(OLD, until="2021")),
            (f"{statement}its key is more than", self.statement(OLD, line=f"{self.public('status')} me")),
            (f"{statement}signed and signatures are not both strings", {}),
        ):
            with self.subTest(said=said):
                self.refuses(said, "check", self.by_hand(text, "status", key=key))
        self.works("check", self.by_hand(text, "status", key=good))
        # A release key needs no statement, so whatever stands beside its signature is not looked at.
        for key in (None, {}, self.statement(OLDER), self.statement(OLD, signer="stranger")):
            self.assertIn("signed by the release key cagents-actions", self.works("check", self.by_hand(text, key=key)))

    def test_a_signature_counts_only_for_what_it_was_made(self):
        text, namespaces = self.text(OLD, 1), ("cagents-release", "cagents-status", "cagents-status-key")
        for namespace in namespaces:
            signatures = self.signature(text.encode(), "status", namespace).decode()
            for of_statement in namespaces:
                path = self.by_hand(text, signatures=signatures, key=self.statement(OLD, namespace=of_statement))
                with self.subTest(status=namespace, statement=of_statement):
                    if (namespace, of_statement) == ("cagents-status", "cagents-status-key"):
                        self.works("check", path)
                    else:
                        wrong, meant = (of_statement, "cagents-status-key") if of_statement != "cagents-status-key" \
                            else (namespace, "cagents-status")
                        self.refuses(f"it is signed as {wrong!r}, not as {meant!r}", "check", path)
        # Nor can a status key vouch for a release.
        self.delegated(OLD)
        for key, namespace, said in (("status", "cagents-release", "it is signed by a key that"),
                                     ("actions", "cagents-status", "it is signed as 'cagents-status', not as 'cagents-release'"),
                                     ("actions", "cagents-status-key", "it is signed as 'cagents-status-key'")):
            self.load()
            self.state["releases"] = [entry for entry in self.state["releases"] if entry["tag_name"] != "v0.2.22"]
            self.release("0.2.22", key, prerelease=True, namespace=namespace)
            self.save()
            self.refuses(f"release-metadata-2.json of 0.2.22 is not to be trusted: {said}", "make", "--candidate", "0.2.22",
                         "--output", self.root / "refused.json")

    def test_only_a_release_key_asks_computers_to_go_back(self):
        known = self.delegated(OLD)
        refused = self.root / "refused.json"
        said = "only a release key can ask computers to go back from a version (0.2.20): make and sign this status by hand"
        withdraw = ("--withdraw", "0.2.20", "--reason", "It hangs.", "--go-back")
        self.refuses(said, "make", "--status-key", *withdraw, "--output", refused)
        document = self.make(*withdraw)
        self.refuses(said, "sign", document, "--key", self.keys / "status", "--output", refused)
        self.refuses(said, "publish", self.by_hand(document.read_text(), "status", key=known), "--yes")
        self.works("publish", self.signed(document), "--yes")
        # Nor would builds hear it any more from a status that carries it on.
        self.refuses(said, "make", "--status-key", "--candidate", "0.2.22", "--output", refused)

    def test_a_release_key_does_not_take_over_a_status_keys_word_to_go_back(self):
        known = self.delegated(OLD)
        thief = self.text(OLD, 3, {"version": "0.2.20", "reason": "It hangs.", "go_back": True, "targets": [MAC]}, "0.2.22")
        self.put(self.by_hand(thief, "status", key=known))
        document = self.new(".json")
        shown = self.works("make", "--new-turn", "--keep", "0.2.20", "--restore", "0.2.22", "--output", document)
        self.assertIn('-      "go_back": true,', shown)
        self.assertEqual(json.loads(document.read_text())["withdrawn"],
                         [{"version": "0.2.20", "reason": "It hangs.", "targets": [MAC]}])
        # Nobody has to say that it ends what never counted.
        self.works("publish", self.signed(document), "--restore", "0.2.22", "--yes")
        self.assertNotIn("go_back", self.served()["signed"])

    def test_a_new_status_key_takes_over_nothing_by_itself(self):
        old = self.delegated(OLDER)
        self.put(self.by_hand(self.text(OLDER, 3, "0.2.20"), "status", key=old))
        self.delegated(OLD, "another")
        refused = self.root / "refused.json"
        done = self.refuses("with --keep or --restore: 0.2.20", "make", "--status-key", "--output", refused)
        self.assertIn("do that by hand: make --status-key --keep all, signed with a release key", done.stderr)
        # A new turn would end that of the new key before it began.
        done = self.refuses("--keep all", "make", "--new-turn", "--output", refused)
        self.assertIn(f"This ends turn {OLD} of the status key too", done.stdout)
        self.assertIn("compare this one with the summaries of earlier runs", done.stdout)
        self.refuses("it is signed by another key than its statement names", "sign",
                     self.make("--latest", "0.2.21"), "--key", self.keys / "status", "--output", refused)
        self.works("publish", self.signed(self.make("--status-key", "--keep", "all")), "--yes")
        self.works("publish", self.signed(self.make("--status-key", "--candidate", "0.2.22"), "another"), "--yes")
        self.assertEqual((self.document()["turn"], self.document()["number"]), (OLD, 2))

    def test_when_a_release_key_is_replaced_the_statement_is_signed_again(self):
        self.delegated(OLD, signer="actions")
        self.works("publish", self.signed(self.make("--status-key", "--candidate", "0.2.22"), "status"), "--yes")
        self.works("check")
        # 0.2.22 is from after the change, and trusts only the new one.
        line = (self.keys / "stranger.pub").read_text()
        (self.root / "trusted.json").write_text(json.dumps({"0.2.22": line}))
        self.refuses("0.2.22 would not accept it, for want of a release key that they trust", "check")
        self.refuses("0.2.22 would not accept it", "check", self.signed(self.make("--status-key", "--latest", "0.2.21"), "status"))
        with (self.root / "repo" / status.KEYS).open("a") as keys:
            keys.write(line)
        said = self.works("delegate", "--again", "--key", self.keys / "stranger")
        self.assertIn(f"signs the statuses of turn {OLD}", said)
        self.assertEqual(json.loads((self.root / "repo" / status.STATEMENTS / f"{OLD}.json").read_text())["signatures"].count(
            status.BEGIN), 2)
        # The status says the same as before, but now to every build.
        self.works("publish", self.signed(self.make("--status-key"), "status"), "--yes")
        self.works("check")
        self.refuses("that changes nothing", "make", "--status-key", "--output", self.root / "refused.json")

    def test_publishing_says_which_releases_would_not_accept_it(self):
        signed = self.signed(self.make("--candidate", "0.2.22"))
        (self.root / "trusted.json").write_text(json.dumps({"0.2.20": self.public("recovery")}))
        self.assertIn("0.2.20 would not accept it", self.works("publish", signed, "--yes"))
        # Both keys together reach all.
        self.works("publish", self.signed(self.make("--latest", "0.2.21"), "actions", "recovery"), "--yes")
        self.works("check")

    def test_the_statements_in_this_tree(self):
        known = status.statements()
        if known:
            self.assertEqual(status.newest_statement(), known[-1])

    # Signing and checking

    def test_the_recovery_key_and_both_keys_sign(self):
        document = self.make("--candidate", "0.2.22")
        for keys in (("recovery",), ("actions",), ("stranger", "recovery"), ("recovery", "actions", "stranger")):
            with self.subTest(keys=keys):
                signed = self.signed(document, *keys)
                self.assertEqual(json.loads(signed.read_text())["signatures"].count(status.BEGIN), len(keys))
                self.assertRegex(self.works("check", signed), r"^Installed builds accept status \d{12}\.1, signed by the release key cagents-")
        signed = self.new(".signed.json")
        self.works("sign", document, "--output", signed, CAGENTS_RELEASE_SIGNING_KEY=str(self.keys / "recovery"))
        self.assertIn("signed by the release key cagents-recovery", self.works("check", signed))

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
            ("the status has unknown fields: 'withdraw'", {"withdraw": []}),
            ("a withdrawn version has unknown fields: 'goback'",
             {"withdrawn": [{"version": "0.2.20", "reason": "It hangs.", "goback": True}]}),
            ("reason", {"withdrawn": [{"version": "0.2.20"}]}),
            ("0.2.20 are not among", {"withdrawn": [{"version": "0.2.20", "reason": "It hangs.", "targets": []}]}),
            ("0.2.20 are not among", {"withdrawn": [{"version": "0.2.20", "reason": "It hangs.", "targets": ["linux"]}]}),
            ("neither true nor false", {"withdrawn": [{"version": "0.2.20", "reason": "It hangs.", "go_back": "yes"}]}),
            ("a version is taken back twice", {"withdrawn": [{"version": "0.2.20", "reason": "It hangs."}] * 2}),
            ("it is not of cagents in schema 1", {"schema": 2}),
            ("it is not of cagents in schema 1", {"product": "ceditor"}),
            ("its number is not a whole number", {"number": 0}),
            ("its number is not a whole number", {"number": True}),
            ("its number is not a whole number", {"number": "1"}),
            ("its number is not a whole number", {"number": 1 << 64}),
            ("its turn is not a whole number", {"turn": 0}),
        ):
            with self.subTest(changed=changed):
                document.write_text(json.dumps(good | changed))
                self.refuses(said, "sign", document, "--output", output, *key)
                self.refuses(said, "check", self.by_hand(document.read_text()))
        for text, said in (("[]", "it is not a JSON object"), ("{", "it is not JSON"),
                           ('{"number": 1, "number": 2}', "a field is there twice"),
                           (json.dumps({"product": "cagents", "schema": 1, "number": 1}), "the status lacks turn, withdrawn")):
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
            ("the file has unknown fields: 'note'", self.by_hand(text, note="")),
            ("it is larger than 262144 bytes", self.by_hand(text, signatures=" " * status.LIMIT)),
        ):
            with self.subTest(said=said):
                self.refuses(said, "check", path)
        self.refuses("no status is published", "check")
        self.publish("--candidate", "0.2.22")
        self.assertRegex(self.works("check"), r"^Installed builds accept status \d+\.1, signed by the release key cagents-actions:\n\n{")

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
        self.refuses("not published", "publish", signed, stdin="1\n")
        self.assertIsNone(self.entry("update-status"))
        name = f"{json.loads(json.loads(signed.read_text())['signed'])['turn']}.1"
        shown = self.works("publish", signed, stdin=f"{name}\n")
        self.assertIn(json.loads(signed.read_text())["signed"], shown)
        self.assertIn("https://github.com/CarsonBurke/cagents/releases/download/update-status/cagents-update-status.json", shown)
        entry = self.entry("update-status")
        self.assertEqual((entry["prerelease"], entry["draft"], self.state["latest"]), (True, False, "v0.2.21"))
        self.assertEqual([asset["name"] for asset in entry["assets"]], ["cagents-update-status.json"])
        self.assertEqual(self.served(), json.loads(signed.read_text()))
        self.assertIn(f"Published status {name}", self.works("publish", signed))

    def test_a_status_from_another_published_one_is_refused(self):
        older = self.signed(self.make("--candidate", "0.2.22"))
        self.works("publish", older, "--yes")
        meanwhile = self.signed(self.make("--withdraw", "0.2.20", "--reason", "It hangs."))
        late = self.signed(self.make("--latest", "0.2.21"))
        self.works("publish", meanwhile, "--yes")
        turn = self.document()["turn"]
        self.refuses(f"status {turn}.2 does not follow the published {turn}.2; make it again", "publish", late, "--yes")
        self.refuses(f"status {turn}.1 does not follow the published {turn}.2; make it again", "publish", older, "--yes")
        self.refuses(f"status {turn}.4 does not follow the published {turn}.2", "publish", self.by_hand(self.text(turn, 4)), "--yes")
        self.refuses(f"status {OLD}.3 does not follow the published {turn}.2", "publish", self.by_hand(self.text(OLD, 3)), "--yes")
        self.assertEqual(self.served(), json.loads(meanwhile.read_text()))

    def test_one_published_during_the_upload_wins(self):
        self.publish("--candidate", "0.2.22")
        mine = self.signed(self.make("--latest", "0.2.21"))
        other = self.signed(self.make("--withdraw", "0.2.20", "--reason", "It hangs."))
        shutil.copy(other, self.root / "meanwhile")
        self.refuses("another status was published meanwhile", "publish", mine, "--yes")
        self.assertEqual(self.served(), json.loads(other.read_text()))
        self.assertEqual(len(self.entry("update-status")["assets"]), 1)

    def test_two_at_once_leave_one_of_them(self):
        self.publish("--candidate", "0.2.22")
        mine = self.signed(self.make("--latest", "0.2.21"))
        # The other took ours for a leftover and has just deleted the old one.
        (self.root / "meanwhile").write_bytes(b"")
        self.refuses("the published status is gone since this began; run this again", "publish", mine, "--yes")
        self.assertEqual([asset["name"] for asset in self.entry("update-status")["assets"]], [status.UPLOADING])
        (self.root / "meanwhile").unlink()
        self.works("publish", mine, "--yes")
        self.assertEqual(self.served(), json.loads(mine.read_text()))

    def test_github_is_looked_at_again_after_the_answer(self):
        self.publish("--candidate", "0.2.22")
        signed = self.signed(self.make("--withdraw", "0.2.20", "--reason", "It hangs."))
        before = self.served()
        (self.root / "gh.log").unlink()
        (self.root / "later").write_text("v0.2.20")
        turn = self.document()["turn"]
        self.refuses("GitHub offers 0.2.20 to everybody; first follow", "publish", signed, stdin=f"{turn}.2\n")
        self.assertEqual(self.served(), before)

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
        self.delegated(OLD)
        document = self.make("--status-key", "--candidate", "0.2.22")
        approved = hashlib.sha256(document.read_bytes()).hexdigest()
        scratch = self.root / "memory"
        scratch.mkdir()
        env = {"UPDATE_STATUS_SIGNING_KEY": (self.keys / "status").read_text().rstrip("\n"), "CAGENTS_SIGNING_SCRATCH": str(scratch)}
        output = self.new(".signed.json")
        self.works("sign-status", document, approved, output, script="release-actions", **env)
        self.assertEqual(json.loads(output.read_text())["signed"], document.read_text())
        self.works("publish", output, "--yes")
        refused = self.root / "refused.json"
        for said, sha256, changed in (
            ("not the approved", "0" * 64, {}),
            ("UPDATE_STATUS_SIGNING_KEY is not available to this job", approved, {"UPDATE_STATUS_SIGNING_KEY": ""}),
            ("cannot sign the status", approved, {"UPDATE_STATUS_SIGNING_KEY": (self.keys / "stranger").read_text()}),
        ):
            self.refuses(said, "sign-status", document, sha256, refused, script="release-actions", **(env | changed))
            self.assertFalse(refused.exists())
        self.assertEqual(list(scratch.iterdir()), [])

    def test_the_workflow_says_which_setting_is_missing(self):
        gh = self.root / "bin/gh"
        gh.write_text('#!/bin/sh\n[ "$1 $2 $3" = "api --method GET" ] || exit 99\ncase $4 in\n'
                      'repos/CarsonBurke/cagents/environments/update-status) cat "$FIXTURE/environment" ;;\n'
                      'repos/CarsonBurke/cagents/environments/update-status/deployment-branch-policies) cat "$FIXTURE/policies" ;;\n'
                      '*) exit 99 ;;\nesac\n')
        rules, main = {"protected_branches": False, "custom_branch_policies": True}, {"id": 1, "name": "main", "type": "branch"}
        for policy, policies, allowed in (
            (rules, [main], True), (rules, [], False), (rules, [main, {"name": "v*", "type": "tag"}], False),
            (rules, [main | {"type": "tag"}], False), (rules, [main | {"name": "*"}], False), (None, [main], False),
            ({"protected_branches": True, "custom_branch_policies": False}, [main], False),
        ):
            (self.root / "environment").write_text(json.dumps({"name": "update-status", "deployment_branch_policy": policy}))
            (self.root / "policies").write_text(json.dumps({"total_count": len(policies), "branch_policies": policies}))
            with self.subTest(policy=policy, policies=policies):
                done = self.run_status("require-status-environment", script="release-actions")
                self.assertEqual(done.returncode, 0 if allowed else 1, done.stderr)
                self.assertEqual("must be for the branch main alone" in done.stderr, not allowed)
        (self.root / "environment").unlink()
        self.refuses('cannot read the environment "update-status". If it is not there, make it', "require-status-environment",
                     script="release-actions")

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
        # The key and the environment of releases are none of its business.
        self.assertNotIn("RELEASE_SIGNING_KEY", text)
        self.assertEqual(set(re.findall(r"secrets\.\w+", text)), {"secrets.UPDATE_STATUS_SIGNING_KEY"})
        for name, job in jobs.items():
            self.assertEqual(re.findall(r"(?m)^    environment:.*", job), ["    environment: update-status"] if name == "sign" else [])
            self.assertEqual("secrets.UPDATE_STATUS_SIGNING_KEY" in job, name == "sign")
            self.assertEqual("contents: write" in job, name == "publish")
            # An input inside a script could be a command.
            self.assertNotIn("${{", "".join(re.findall(r"        run: (?:\|\n(?:          .*\n|\n)*|.*\n)", job)))
        self.assertLess(jobs["document"].index("require-status-environment"), jobs["document"].index("release-status make"))

    def test_the_workflow_makes_the_same_document_from_the_same_inputs(self):
        step = workflow().split("- name: Make the status that follows the published one\n")[1].split("      - name:")[0]
        script = textwrap.dedent(step.split("        run: |\n")[1])
        inputs = {"WITHDRAW": "", "REASON": "", "PLATFORM": "all", "RESTORE": "", "CANDIDATE": "",
                  "LATEST": "", "APPROVED": ""}
        self.assertEqual(set(re.findall(r"(?m)^          (\w+): \$\{\{ inputs", step)), set(inputs))
        self.delegated(OLD)

        def run(**given):
            temporary = Path(tempfile.mkdtemp(dir=self.root))
            done = subprocess.run(["bash", "-e", "-c", script], cwd=self.root / "repo", text=True, capture_output=True,
                                  env={"PATH": f"{self.root / 'bin'}:/usr/bin:/bin", "HOME": str(self.root), "FIXTURE": str(self.root),
                                       "RUNNER_TEMP": str(temporary), "GITHUB_STEP_SUMMARY": str(temporary / "summary"),
                                       **inputs, **given})
            document = temporary / "update-status.json"
            return done, document.read_text() if document.exists() else None, temporary / "summary"

        given = {"WITHDRAW": "0.2.20", "REASON": "--go-back `rm -rf` $(id)", "PLATFORM": MAC, "CANDIDATE": "0.2.22"}
        done, document, summary = run(**given)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(json.loads(document), {
            "product": "cagents", "schema": 1, "turn": OLD, "number": 1, "candidate": "0.2.22", "withdrawn": [
                {"version": "0.2.20", "reason": given["REASON"], "targets": [MAC]}]})
        sha256 = hashlib.sha256(document.encode()).hexdigest()
        self.assertIn(textwrap.indent(document, "    "), summary.read_text())
        self.assertRegex(summary.read_text(), rf"\n    SHA-256 of .*: {sha256}\n")
        self.assertIn("Nothing is signed.", summary.read_text())
        again, same, summary = run(**given, APPROVED=sha256)
        self.assertEqual((again.returncode, same), (0, document), again.stderr)
        self.assertNotIn("Nothing is signed.", summary.read_text())
        other, _, _ = run(**given | {"REASON": "It hangs."}, APPROVED=sha256)
        self.assertEqual(other.returncode, 1)
        self.assertIn(f"The approved document has SHA-256 {sha256}", other.stdout)

    def test_the_workflow_ends_only_what_it_was_told_to_and_shows_who_misses_it(self):
        known = self.delegated(OLD)
        steps = workflow().split("- name: Check it again and replace the published one\n")[1]
        self.assertIn("          RESTORE: ${{ inputs.restore }}\n", steps)
        script, check = steps.split("        run: |\n")[1].split("      #")[0], steps.split("        run: ")[-1]
        self.assertEqual(check, "scripts/release-status check\n")
        (self.root / "status").mkdir()

        def run(script, restore=""):
            return subprocess.run(["bash", "-e", "-c", textwrap.dedent(script)], cwd=self.root / "repo", text=True, capture_output=True,
                                  env={"PATH": f"{self.root / 'bin'}:/usr/bin:/bin", "HOME": str(self.root), "FIXTURE": str(self.root),
                                       "RUNNER_TEMP": str(self.root), "RESTORE": restore})

        self.put(self.by_hand(self.text(OLDER, 5, "0.2.20")))
        shutil.copy(self.by_hand(self.text(OLD, 1), "status", key=known), self.root / "status" / status.STATUS)
        self.assertIn("publish it with --restore 0.2.20", run(script).stderr)
        done = run(script, "0.2.20")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(run(check).returncode, 0)
        (self.root / "trusted.json").write_text(json.dumps({"0.2.21": self.public("actions")}))
        self.assertIn("0.2.21 would not accept it", run(check).stderr)


if __name__ == "__main__":
    unittest.main()
