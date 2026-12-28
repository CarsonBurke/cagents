#!/usr/bin/python3
"""Contracts for scripts/check-docs-links."""
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "scripts/check-docs-links"
sys.path.insert(0, str(ROOT / "scripts"))
sys.dont_write_bytecode = True
import script_loader  # noqa: E402

checker = script_loader.load_script("check_docs_links", SCRIPT)
PAGES = 'one: { file: "user-guide.md", sections: ["Work"] }, two: { file: "other.md" }'


class DocsLinks(unittest.TestCase):
    def problems(self, guide, other="# Other\n\n## There\n", pages=PAGES, tasks=""):
        files = {"docs/user-guide.md": guide, "docs/other.md": other, checker.PAGES: pages, checker.TASKS: tasks}
        return checker.problems(files.get, files)

    def test_the_guides_have_no_broken_link(self):
        result = subprocess.run([sys.executable, "-I", "-B", str(SCRIPT)], capture_output=True, text=True)
        self.assertEqual((result.returncode, result.stderr), (0, ""))

    def test_a_link_must_name_a_heading_of_its_guide(self):
        guide = ("# Guide\n\n## Work\n\n<a id=\"tag\"></a>[here](#work), [there](other.md#there), [out](https://a.example/#x),\n"
                 "[no guide of the site's](development.md#gone), [tag](#tag), [gone](other.md#gone) and [wrapped\ntext](#lost).\n"
                 "\n[kept]: #nowhere\n")
        self.assertEqual(self.problems(guide), [
            "docs/user-guide.md: #tag names no heading of docs/user-guide.md",
            "docs/user-guide.md: other.md#gone names no heading of docs/other.md",
            "docs/user-guide.md: #lost names no heading of docs/user-guide.md",
            "docs/user-guide.md: #nowhere names no heading of docs/user-guide.md"])

    def test_code_and_comments_hold_no_links_or_headings(self):
        guide = "# Guide\n\n## Work\n\n`[a](#a)` ``[b](#b) ` ``\n\n- Run:\n  ```sh\n  # A comment\n  [c](#c)\n  ```\n\n<!-- [d](#d) -->\n"
        self.assertEqual(self.problems(guide), [])
        self.assertEqual([words for _, words, _ in checker.headings(guide)], ["Guide", "Work"])

    def test_a_heading_has_the_id_github_gives_it(self):
        headings = "\n\n".join(("## Work", "### Work", "### `a_b` & *c*, [d](x.md)'s", "### Ünï 2: `--x`", "### Work-1", "### Work ##"))
        self.assertEqual([name for *_, name in checker.headings(headings)],
                         ["work", "work-1", "a_b--c-ds", "ünï-2---x", "work-1-1", "work-2"])

    def test_the_pages_and_the_split_guide_must_agree(self):
        self.assertEqual(self.problems("# Guide\n\n## Works\n"), [
            f'{checker.PAGES}: docs/user-guide.md has no section "Work"',
            f'docs/user-guide.md: no page in {checker.PAGES} shows the section "Works"'])
        # Another guide's page may leave sections out.
        some = PAGES.replace('"other.md"', '"other.md", sections: ["There"]')
        self.assertEqual(self.problems("# Guide\n\n## Work\n", other="# Other\n\n## There\n\n## Left out\n", pages=some), [])

    def test_a_guide_is_on_a_page_or_left_out(self):
        guide, left = "# Guide\n\n## Work\n", "{}, export const UNPUBLISHED_DOCS = [\n  {}\n];".format
        self.assertEqual(self.problems(guide, pages=left(PAGES, '"notes.md",')), [])
        self.assertEqual(self.problems(guide, pages=left(PAGES, '"notes.md", "other.md",')), [
            f"docs/other.md: put it on a page or in UNPUBLISHED_DOCS in {checker.PAGES}, which has it in both"])
        alone = PAGES.partition(", two:")[0]
        self.assertEqual(self.problems(guide, pages=left(alone, '"notes.md",')), [
            f"docs/other.md: put it on a page or in UNPUBLISHED_DOCS in {checker.PAGES}, which has it in neither"])
        self.assertEqual(self.problems(guide, pages=left(alone, '"other.md"')), [])

    def test_the_tasks_must_lead_to_headings(self):
        tasks = '{ to: "other.md#there" }, { to: "other.md#gone" }'
        self.assertEqual(self.problems("# Guide\n\n## Work\n", tasks=tasks),
                         [f"{checker.TASKS}: other.md#gone names no heading of docs/other.md"])

    def test_a_tree_is_read_from_git(self):
        with tempfile.TemporaryDirectory(prefix="docs-links-") as directory:
            def git(*arguments):
                return subprocess.run(["git", "-C", directory, "-c", "user.name=t", "-c", "user.email=t@example.invalid",
                                       "-c", "commit.gpgsign=false", *arguments], check=True, capture_output=True, text=True).stdout

            git("init", "-q")
            git("commit", "-q", "--allow-empty", "-m", "without a website")
            self.assertEqual(checker.problems_in_tree(directory, "HEAD"), [])
            for path, text in ((checker.PAGES, 'file: "a.md"'), ("docs/a.md", "# A\n\n[b](#b)\n")):
                (Path(directory) / path).parent.mkdir(parents=True, exist_ok=True)
                (Path(directory) / path).write_text(text)
            git("add", "-A")
            git("commit", "-q", "-m", "a guide")
            self.assertEqual(checker.problems_in_tree(directory, "HEAD"), ["docs/a.md: #b names no heading of docs/a.md"])


if __name__ == "__main__":
    unittest.main()
