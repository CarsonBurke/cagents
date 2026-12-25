#!/usr/bin/python3
"""Offline contract tests for scripts/rust_items.py."""
from pathlib import Path
import sys
import textwrap
import unittest

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import rust_items


def named(text):
    return [(owner[1], name) for owner, _, name, _ in rust_items.items(textwrap.dedent(text))]


def repeats(text, before=""):
    return [[item.name for item in same]
            for same in rust_items.repeated(textwrap.dedent(before), textwrap.dedent(text))]


class RustItems(unittest.TestCase):
    def test_items_are_told_with_what_holds_them(self):
        self.assertEqual(named('''\
            use std::fmt;

            /// Holds `fn not_this() {`.
            #[derive(Debug, Clone)]
            pub(crate) enum Notice {
                /// A word.
                DiskFull,
                Failed(String),
                At {
                    path: PathBuf,
                },
            }

            impl<T> Wrapper<T>
            where
                T: Copy,
            {
                fn of_a_generic_type(&self) {}
            }

            impl fmt::Display for Notice {
                fn fmt(&self) {}
            }

            impl super::State {
                const LIMIT: usize = 3;

                pub(in crate::app) async fn long(
                    &mut self,
                    card: CardId,
                ) -> Option<Session>
                where
                    Self: Sized,
                {
                    fn within() {}
                    struct Local;
                    None
                }

                fn after(&self) {}
            }

            static TEXT: &str = "
            fn said() {}
            ";

            mod tests {
                use super::*;

                fn helper() -> char {
                    '{'
                }
            }

            fn last() {}
            '''), [("", "Notice"), ("Notice", "DiskFull"), ("Notice", "Failed"), ("Notice", "At"),
                   ("State", "LIMIT"), ("State", "long"), ("State", "after"), ("", "TEXT"), ("", "tests"),
                   ("tests", "helper"), ("", "last")])

    def test_one_name_twice_in_a_block_is_a_repeat(self):
        self.assertEqual(repeats("fn queued() {}\n\nfn other() {}\n\nfn queued(app: &mut App) {}\n"), [["queued", "queued"]])
        self.assertEqual(repeats("enum Key {\n    DiskFull,\n    Other(u8),\n    DiskFull,\n}\n"), [["DiskFull", "DiskFull"]])

    def test_what_rust_accepts_is_none(self):
        for text in (
            # Types, values and modules have names of their own.
            "mod queue;\n\nfn queue() {}\n",
            "fn new() {}\n\nmod tests {\n    fn new() {}\n}\n",
            "#[cfg(unix)]\nfn kill() {}\n\n#[cfg(not(unix))]\nfn kill() {}\n",
            "#[cfg(unix)]\nmod system {\n    fn kill() {}\n}\n\n#[cfg(\n    windows\n)]\nmod system {\n    fn kill() {}\n}\n",
            "const _: () = ();\nconst _: () = ();\n",
            "enum A {\n    One,\n}\n\nenum B {\n    One,\n}\n",
            "fn one() {\n    let r = r#\"\nfn one() {}\n\"#;\n}\n",
        ):
            with self.subTest(text=text):
                self.assertEqual(repeats(text), [])

    def test_a_repeat_that_was_there_before_is_not_new(self):
        twice = "fn queued() {}\n\nfn queued() {}\n"
        self.assertEqual(repeats(twice, before=twice), [])
        self.assertEqual(repeats(twice, before="fn queued() {}\n"), [["queued", "queued"]])

    def test_methods_are_told_by_their_type_across_blocks(self):
        self.assertEqual(rust_items.methods("impl Chat {\n    fn open() {}\n}\n\nimpl a::Chat {\n    fn close() {}\n}\n"),
                         {("Chat", "open"): [2], ("Chat", "close"): [6]})
        # Blocks of a generic type may be for different ones.
        self.assertEqual(rust_items.methods("impl Reader<u8> {\n    fn open() {}\n}\n"), {})


if __name__ == "__main__":
    unittest.main()
