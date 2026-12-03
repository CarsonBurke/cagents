#!/usr/bin/python3
"""Exercise scripts/ghostty-vt-release's signature checks offline."""
import importlib.machinery
import importlib.util
from pathlib import Path
import shutil
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[1]
loader = importlib.machinery.SourceFileLoader("ghostty_vt_release", str(ROOT / "scripts/ghostty-vt-release"))
spec = importlib.util.spec_from_loader(loader.name, loader)
release = importlib.util.module_from_spec(spec)
loader.exec_module(release)

UPSTREAM = ROOT / "crates/ghostty-vt-sys/upstream"


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        self.sums = (UPSTREAM / "SHA256SUMS").read_bytes()
        self.signature = (UPSTREAM / "SHA256SUMS.minisig").read_text()

    def test_the_pinned_release_is_signed_and_matches_both_crates(self):
        self.assertRegex(release.verify(), r"^1\.\d+\.\d+$")

    def test_rfc_8032_vector_verifies_and_a_flipped_bit_does_not(self):
        # RFC 8032 section 7.1, test 2.
        key = bytes.fromhex("3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c")
        signature = bytes.fromhex(
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da"
            "085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00")
        release.ed25519_verify(key, b"\x72", signature)
        with self.assertRaises(release.VerificationError):
            release.ed25519_verify(key, b"\x73", signature)

    def test_altered_checksums_are_rejected(self):
        altered = self.sums.replace(b"  libghostty-vt-", b"  libghostty-vt-x", 1)
        self.assertNotEqual(altered, self.sums)
        with self.assertRaises(release.VerificationError):
            release.check_release(altered, self.signature)

    def test_an_altered_trusted_comment_is_rejected(self):
        lines = self.signature.splitlines()
        lines[2] = lines[2].replace("file:SHA256SUMS", "file:OTHER")
        with self.assertRaises(release.VerificationError):
            release.check_release(self.sums, "\n".join(lines) + "\n")

    def test_another_key_is_rejected(self):
        with self.assertRaises(release.VerificationError):
            release.minisign_verify("RWSGOq2NVecA2UPNdBUZykf1CCb147pkmdtYxgb3Ti+JO/wCYvhbAb/U", self.sums,
                                    self.signature)

    def test_a_crate_version_that_disagrees_with_the_pin_fails(self):
        with tempfile.TemporaryDirectory(prefix="ghostty-vt-release-") as temporary:
            root = Path(temporary)
            for crate in ("ghostty-vt-sys", "ghostty-vt"):
                (root / "crates" / crate).mkdir(parents=True)
                shutil.copy(ROOT / "crates" / crate / "Cargo.toml", root / "crates" / crate / "Cargo.toml")
            shutil.copytree(UPSTREAM, root / "crates/ghostty-vt-sys/upstream")
            release.verify(root)
            manifest = root / "crates/ghostty-vt/Cargo.toml"
            text = manifest.read_text()
            version = release.verify(root)
            manifest.write_text(text.replace(f'version = "{version}"', 'version = "1.99.0"', 1))
            with self.assertRaisesRegex(release.VerificationError, "declares 1.99.0"):
                release.verify(root)

    def test_checksums_must_list_both_source_tarballs(self):
        sums = release.parse_sums(self.sums.decode())
        version = release.release_version(sums)
        del sums[f"libghostty-vt-{version}-deps.tar.gz"]
        with self.assertRaisesRegex(release.VerificationError, "deps"):
            release.release_version(sums)


if __name__ == "__main__":
    unittest.main()
