#!/usr/bin/env python3
"""Verify that Cargo.toml [patch.*] vendor overrides stay in sync with vendor/README.md."""

from pathlib import Path
import re
import sys
import tomllib
import unittest


sys.dont_write_bytecode = True
ROOT = Path(__file__).resolve().parents[1]
CARGO_TOML = ROOT / "Cargo.toml"
VENDOR_DIR = ROOT / "vendor"
VENDOR_README = VENDOR_DIR / "README.md"

ROW_RE = re.compile(
    r"^\|\s*`([^`]+)`\s*\|\s*`(vendor/[^`]+)`\s*\|\s*`([^`]+)`\s*\|\s*`([^`]+)`\s*\|\s*([^|]+?)\s*\|\s*([^|]+?)\s*\|$"
)


def cargo_vendor_patches() -> dict[str, tuple[str, str, str]]:
    """Return {vendor_rel_path: (crate_name, pinned_version, upstream_source)}."""
    manifest = tomllib.loads(CARGO_TOML.read_text(encoding="utf-8"))
    result: dict[str, tuple[str, str, str]] = {}
    for source, patches in manifest.get("patch", {}).items():
        for crate_name, spec in patches.items():
            if not isinstance(spec, dict) or "path" not in spec:
                continue
            rel_path = spec["path"]
            crate_manifest = tomllib.loads((ROOT / rel_path / "Cargo.toml").read_text(encoding="utf-8"))
            version = crate_manifest["package"]["version"]
            result[rel_path] = (crate_name, version, source)
    return result


def documented_vendor_patches() -> dict[str, tuple[str, str, str, str, str]]:
    """Parse table rows from vendor/README.md."""
    rows: dict[str, tuple[str, str, str, str, str]] = {}
    for line in VENDOR_README.read_text(encoding="utf-8").splitlines():
        match = ROW_RE.match(line.strip())
        if match is None:
            continue
        crate_name, rel_path, version, source, summary, exit_criterion = match.groups()
        assert rel_path not in rows, f"duplicate vendor/README.md entry for {rel_path}"
        rows[rel_path] = (crate_name, version, source, summary.strip(), exit_criterion.strip())
    return rows


class VendorPatchInventory(unittest.TestCase):
    def test_cargo_patches_match_vendor_directories_on_disk(self) -> None:
        patched = set(cargo_vendor_patches())
        on_disk = {
            f"vendor/{entry.name}"
            for entry in VENDOR_DIR.iterdir()
            if entry.is_dir() and not entry.name.startswith(".")
        }
        self.assertEqual(
            patched,
            on_disk,
            "every vendor/<dir> directory on disk must match a [patch.*] path override in Cargo.toml",
        )

    def test_vendor_readme_matches_cargo_patches_and_versions(self) -> None:
        patched = cargo_vendor_patches()
        documented = documented_vendor_patches()
        self.assertEqual(
            set(documented),
            set(patched),
            "vendor/README.md rows must exactly match Cargo.toml [patch.*] vendor overrides",
        )
        for rel_path, (crate_name, version, source) in sorted(patched.items()):
            doc_crate, doc_version, doc_source, summary, exit_criterion = documented[rel_path]
            self.assertEqual(doc_crate, crate_name, f"crate name mismatch for {rel_path}")
            self.assertEqual(doc_version, version, f"pinned version mismatch for {rel_path}")
            self.assertEqual(doc_source, source, f"upstream source mismatch for {rel_path}")
            self.assertTrue(summary, f"missing local patch summary for {rel_path}")
            self.assertTrue(exit_criterion, f"missing upstream exit criterion for {rel_path}")

    def test_linked_local_docs_exist(self) -> None:
        text = VENDOR_README.read_text(encoding="utf-8")
        for target in re.findall(r"\]\(([^)]+\.md)\)", text):
            if target.startswith(("http://", "https://")):
                continue
            resolved = VENDOR_DIR / target
            self.assertTrue(resolved.is_file(), f"broken doc link in vendor/README.md: {target}")


if __name__ == "__main__":
    unittest.main()
