#!/usr/bin/env python3
"""The controls that scripts/prove_update_app.py presses still have the names it finds them by.

It runs before a release and nowhere else. Without this, whoever renames a control learns
from a refused release that the rehearsal needs the new name too."""

import sys

sys.dont_write_bytecode = True

import ast
import functools
import itertools
from pathlib import Path
import re
import unittest

ROOT = Path(__file__).resolve().parents[1]
WALK = ROOT / "scripts/prove_update_app.py"
# The toolkit names these. The window's own test holds them.
TOOLKIT = ("Maximize", "Restore")
TOOLKIT_TEST = ROOT / "crates/cagents-ui/src/app/chrome_ui/tests.rs"
# What the window calls a permission mode, and the answers to Claude's questions.
CALLED_ELSEWHERE = ("src/chat/permission_mode.rs", "crates/cagents-chat-host/src/chat/protocol/claude/session_prompts.rs")
FINDERS = ("find", "click", "choose", "shown", "gone", "controls")
# What a name has where the walk leaves it open: nothing, a title, or a title and what follows it.
OPEN = ("", "\0", "\0, \0", "\0, \0, \0")
TOKEN = re.compile(r"""//[^\n]*|/\*.*?\*/|'(?:\\.|[^\\'])'|r(?P<hashes>#*)"(?P<raw>.*?)"(?P=hashes)|"(?P<text>(?:[^"\\]|\\.)*)\"""",
                   re.DOTALL)
HOLE = re.compile(r"\{[^{}]*\}")


def texts(source):
    """The strings in Rust source, without its comments and its tests."""
    source = re.split(r"^#\[cfg\(test\)\]\n(?:#\[[^\n]*\n)*(?:pub(?:\([a-z]+\))? )?mod \w+ \{", source, maxsplit=1, flags=re.MULTILINE)[0]
    return {found["raw"] if found["raw"] is not None else found["text"] for found in TOKEN.finditer(source)} - {None}


def wanted(source):
    """The names a walk finds controls by, as regular expressions in which a zero byte stands for what it fills in."""
    found = set()
    top = ast.parse(source).body
    for function in (node for each in top for node in (each.body if isinstance(each, ast.ClassDef) else [each])
                     if isinstance(node, ast.FunctionDef)):
        given = {argument.arg for argument in function.args.args}
        loops = {node.target.id: [each.value for each in node.iter.elts] for node in ast.walk(function)
                 if isinstance(node, ast.For) and isinstance(node.target, ast.Name) and isinstance(node.iter, ast.Tuple)
                 and all(isinstance(each, ast.Constant) for each in node.iter.elts)}
        for call in ast.walk(function):
            if not (isinstance(call, ast.Call) and isinstance(call.func, ast.Attribute) and call.func.attr in FINDERS
                    and isinstance(call.func.value, ast.Name) and call.func.value.id == "self"):
                continue
            name = call.args[0]
            if isinstance(name, ast.Name) and name.id in given:
                continue  # a finder that hands on what it was given
            parts = name.values if isinstance(name, ast.JoinedStr) else [name]
            choices = []
            for part in parts:
                value = part.value if isinstance(part, ast.FormattedValue) else part
                if isinstance(value, ast.Constant):
                    choices.append([value.value])
                elif isinstance(value, ast.Name) and value.id in loops:
                    choices.append(loops[value.id])
                elif isinstance(part, ast.FormattedValue):
                    choices.append(["\0"])
                else:
                    raise ValueError(f"line {call.lineno}: the name of this control can't be told from the source")
            found |= {"".join(choice) for choice in itertools.product(*choices)}
    return found


class Named:
    """The names that the strings of some source can give a control."""

    def __init__(self, strings):
        self.plain = {string for string in strings if not HOLE.search(string)}
        # One that is hardly more than its holes would fit every name.
        self.filled = [re.compile("(.+)".join(map(re.escape, HOLE.split(string))), re.DOTALL) for string in strings
                       if HOLE.search(string) and re.search("[A-Za-z]{3}", HOLE.sub("", string))]

    def has(self, name):
        """Whether some string is `name`, or becomes it once its holes are filled with other strings or a title."""
        return name in self.plain or any(
            all(set(part) <= set("\0, ") or part in self.plain for part in fits.groups())
            for form in self.filled if (fits := form.fullmatch(name)))

    def missing(self, patterns):
        return sorted(pattern.replace("\0", "…") for pattern in patterns if not any(
            self.has("".join(itertools.chain(*itertools.zip_longest(pattern.split(".*"), filling, fillvalue=""))))
            for filling in itertools.product(OPEN, repeat=pattern.count(".*"))))


@functools.cache
def window():
    """What the window's crates say, and those that name something it shows."""
    strings = set()
    for path in (*ROOT.glob("crates/cagents-ui*/src/**/*.rs"), *(ROOT / name for name in CALLED_ELSEWHERE)):
        if not re.search(r"(^|/|_)tests?(/|_|\.rs$)", str(path.relative_to(ROOT))):
            strings |= texts(path.read_text(encoding="utf-8"))
    return Named(strings)


class Controls(unittest.TestCase):
    def test_every_control_the_rehearsal_looks_for_has_that_name_in_the_window(self):
        names = wanted(WALK.read_text(encoding="utf-8"))
        self.assertGreater(len(names), 25)
        self.assertEqual(window().missing(names - set(TOOLKIT)), [],
                         "the window no longer names these, so change scripts/prove_update_app.py with it")
        held = texts(TOOLKIT_TEST.read_text(encoding="utf-8"))
        self.assertEqual([name for name in TOOLKIT if name not in held], [])

    def test_a_renamed_control_is_missed_whether_its_name_is_put_together_or_not(self):
        source = '''// "Hide old"
            /* "Hide older" */ let quote = '"';
            let names = ["Hide list", "Settings", "focused", r#"Raw "name""#, "{a} {b}"];
            format!("Close {kind} pane {title}"); format!("{kind} pane {title}, {}, {state}");
#[cfg(test)]
mod tests {
    const NAME: &str = "Hide tested";
}'''
        named = Named(texts(source))
        self.assertEqual(named.missing({"Hide list", 'Raw "name"', "Settings pane .*, focused.*", "Close Settings pane .*",
                                        "Close \0 pane .*"}), [])
        gone = {"Hide old", "Hide older", "Hide tested", "Hide it", "Close Tools pane .*", "Settings pane .*, active.*",
                "Close Settings tab .*", "Settings focused"}
        self.assertEqual(named.missing(gone), sorted(gone))

    def test_the_names_are_read_from_the_walk_and_none_is_passed_over(self):
        self.assertEqual(wanted('''def part(self):
    for name in ("One", "Two"):
        self.click(name)
        self.shown(rf"{name} pane .*")
    self.gone(f"Open {re.escape(self.project)}", "said")
def click(self, called):
    self.controls(called)
'''), {"One", "Two", "One pane .*", "Two pane .*", "Open \0"})
        with self.assertRaisesRegex(ValueError, "line 2"):
            wanted("def part(self):\n    self.click(NAME)\n")


if __name__ == "__main__":
    unittest.main()
