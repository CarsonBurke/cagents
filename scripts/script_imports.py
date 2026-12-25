"""Which of the repository's files a Python script loads, read from its source without running it.

`scripts/script-contracts verify` uses this to find what a suite loads and
doesn't declare. It follows import statements, and calls that load a file by its
path, such as scripts/script_loader.py's, where the source spells the path out:
as text, from `__file__`, through a module's constants, or as an argument to a
function of the same file.

Loading a file runs its top level only. An import within a function counts where
the top level calls that function, and one under `if __name__ == "__main__"`
never does: scripts load late what only some of their commands need, which a
suite that loads the script for something else never reads. A suite's own
functions are its tests, so there every import counts.
"""

from __future__ import annotations

import ast
import bisect
from collections import ChainMap
import os
from pathlib import Path
import re
import sys

# Functions that load a file: the arguments whose joined values are its path.
# An absolute second value stands alone, as in any join.
LOADERS = {
    "load_script": ((1, "path"),),
    "load_sibling": ((0, "script_file"), (2, "filename")),
    "load_repo_script": ((0, "root"), (1, "rel_path")),
    "spec_from_file_location": ((1, "location"),),
    "run_path": ((0, "path_name"),),
}
MAIN, TYPING = "__name__ == '__main__'", ("TYPE_CHECKING", "typing.TYPE_CHECKING")
FUNCTIONS = (ast.FunctionDef, ast.AsyncFunctionDef)
# The directories that suites and scripts put on sys.path, searched before the
# importing file's own.
SEARCHED = ("scripts", "tests")


class Imports:
    """What the files under ROOT load, each read once."""

    def __init__(self, root):
        self.root = Path(root).resolve()
        self.found = {}

    def loads(self, path, suite=False):
        """The repository's files that the script at PATH loads itself: as it is
        loaded, or when it is a SUITE as any of its functions runs."""
        key = path, suite
        if key not in self.found:
            try:
                text = (self.root / path).read_text(encoding="utf-8")
                self.found[key] = sorted(Reader(self.root, path, suite).read(text))
            except (OSError, SyntaxError, ValueError):
                self.found[key] = []  # Python cannot read it either, as running the suite shows.
            except RecursionError:
                self.found[key] = []  # Nested too deeply to follow: left to running the suite.
        return self.found[key]

    def reached(self, suite):
        """{file: the script that loads it} for all that running SUITE loads."""
        reached, pending = {}, [(suite, True)]
        while pending:
            path, own = pending.pop()
            for loaded in self.loads(path, own):
                if loaded != suite and loaded not in reached:
                    reached[loaded] = path
                    pending.append((loaded, False))
        return reached


class Reader:
    """Finds what one script loads by walking the code that runs."""

    def __init__(self, root, path, suite):
        self.root, self.path, self.suite = root, path, suite
        self.constants = {"__file__": str(root / path)}
        self.functions, self.called, self.found = {}, set(), set()
        # A suite's function bodies, read once every constant they use is known.
        self.bodies = []

    def read(self, text):
        tree = ast.parse(text)
        self.functions = {node.name: node for node in tree.body if isinstance(node, FUNCTIONS)}
        self.mark(text)
        self.run(tree.body, self.constants)
        while self.bodies:
            body, arguments, names = self.bodies.pop()
            self.run(body, ChainMap(dict.fromkeys(parameters(arguments)), names))
        return self.found - {self.path}

    def mark(self, text):
        """Note the lines that name an import, a loader or a function here that
        has one, so that the rest, nearly all of a suite, is passed over."""
        starts = [0, *(match.end() for match in re.finditer("\n", text))]
        wanted, waiting, self.marked = {"import", *LOADERS}, dict(self.functions), []
        while True:
            # Only what the last round added is new.
            found = re.finditer(rf"\b(?:{'|'.join(wanted)})\b", text)
            self.marked = sorted({*self.marked, *(bisect.bisect_right(starts, match.start()) for match in found)})
            more = {name for name, node in waiting.items() if self.loading(node)}
            if not more:
                return
            wanted = more
            for name in more:
                del waiting[name]

    def loading(self, node):
        """Whether the statement NODE has a marked line."""
        first = bisect.bisect_left(self.marked, node.lineno)
        return first < len(self.marked) and self.marked[first] <= node.end_lineno

    def run(self, nodes, names):
        """Walk NODES as they run, where NAMES has the values known by name."""
        for node in nodes:
            if isinstance(node, (ast.Assign, ast.AnnAssign)):
                for target in node.targets if isinstance(node, ast.Assign) else [node.target]:
                    if isinstance(target, ast.Name):
                        names[target.id] = self.value(node.value, names)
            if isinstance(node, ast.stmt) and not self.loading(node):
                continue
            if isinstance(node, (*FUNCTIONS, ast.Lambda)):
                self.run([*getattr(node, "decorator_list", ()), *node.args.defaults,
                          *filter(None, node.args.kw_defaults)], names)
                if self.suite:
                    self.bodies.append(([node.body] if isinstance(node, ast.Lambda) else node.body, node.args, names))
                continue
            if isinstance(node, ast.If) and ast.unparse(node.test) in (TYPING if self.suite else (MAIN, *TYPING)):
                self.run(node.orelse, names)
                continue
            if isinstance(node, ast.Import):
                for alias in node.names:
                    self.module(alias.name)
            elif isinstance(node, ast.ImportFrom):
                self.module(node.module or "", node.level, [alias.name for alias in node.names])
            elif isinstance(node, ast.Call):
                self.call(node, names)
            self.run(ast.iter_child_nodes(node), ChainMap({}, names) if isinstance(node, ast.ClassDef) else names)

    def call(self, node, names):
        """Follow a call that loads a file, or runs a function of this one."""
        name = called_name(node)
        given = {keyword.arg: self.value(keyword.value, names) for keyword in node.keywords}
        positional = [self.value(argument, names) for argument in node.args]
        function = self.functions.get(name) if isinstance(node.func, ast.Name) else None
        if function is not None:
            if self.loading(function):
                own = parameters(function.args)
                given |= zip(own, positional)
                call = name, frozenset(given.items())
                if call not in self.called:
                    self.called.add(call)
                    self.run(function.body, ChainMap({**dict.fromkeys(own), **given}, self.constants))
        elif name in LOADERS:
            parts = [positional[index] if index < len(positional) else given.get(keyword)
                     for index, keyword in LOADERS[name]]
            if None not in parts:
                if name == "load_sibling":
                    parts[0] = os.path.dirname(parts[0])
                self.file(os.path.join(*parts))

    def file(self, path):
        """Count the file at PATH, if it is one of the repository's."""
        relative = os.path.relpath(os.path.join(self.root, path), self.root)
        if not relative.startswith("../") and (self.root / relative).is_file():
            self.found.add(relative)
            return True
        return False

    def module(self, name, level=0, members=()):
        """Count the files that importing MEMBERS from module NAME runs."""
        here = os.path.dirname(self.path)
        if level:
            places = [os.path.normpath(os.path.join(here, *[".."] * (level - 1)))]
        elif name.partition(".")[0] in sys.stdlib_module_names:
            return
        else:
            places = dict.fromkeys((*SEARCHED, here))
        for place in places:
            if self.package(os.path.join(place, *name.split(".")) if name else place, place, members):
                return

    def package(self, target, place, members):
        """Count module TARGET below PLACE, with the packages around it and those
        of MEMBERS that are modules. Whether it was there."""
        found = self.file(f"{target}.py") or self.file(f"{target}/__init__.py")
        for member in members:
            found |= self.file(f"{target}/{member}.py") or self.file(f"{target}/{member}/__init__.py")
        if not found:
            return False
        while (target := os.path.dirname(target)) and target != place:
            self.file(f"{target}/__init__.py")
        return True

    def value(self, node, names):
        """The text or path that the expression NODE has, or None where the source doesn't say."""
        if isinstance(node, ast.Constant):
            return node.value if isinstance(node.value, str) else None
        if isinstance(node, ast.Name):
            return names.get(node.id)
        if isinstance(node, ast.JoinedStr):
            parts = [self.value(part.value if isinstance(part, ast.FormattedValue) else part, names)
                     for part in node.values]
            return None if None in parts else "".join(parts)
        if isinstance(node, ast.BinOp) and isinstance(node.op, ast.Div):
            return self.joined((node.left, node.right), names)
        if isinstance(node, ast.Attribute) and node.attr == "parent":
            path = self.value(node.value, names)
            return path and os.path.dirname(path)
        if (isinstance(node, ast.Subscript) and isinstance(node.value, ast.Attribute) and node.value.attr == "parents"
                and isinstance(node.slice, ast.Constant) and isinstance(node.slice.value, int)):
            path = self.value(node.value.value, names)
            for _ in range(node.slice.value + 1 if path else 0):
                path = os.path.dirname(path)
            return path
        if isinstance(node, ast.Call):
            name = called_name(node)
            if name in ("Path", "str") and node.args:
                return self.joined(node.args, names)
            if isinstance(node.func, ast.Attribute):
                if name in ("resolve", "absolute"):
                    return self.value(node.func.value, names)
                if name == "joinpath":
                    return self.joined((node.func.value, *node.args), names)
                if name == "with_name" and node.args:
                    path, last = self.value(node.func.value, names), self.value(node.args[0], names)
                    return path and last and os.path.join(os.path.dirname(path), last)
        return None

    def joined(self, nodes, names):
        parts = [self.value(node, names) for node in nodes]
        return None if None in parts else os.path.join(*parts)


def called_name(call):
    return call.func.id if isinstance(call.func, ast.Name) else getattr(call.func, "attr", None)


def parameters(arguments):
    return [argument.arg for argument in (*arguments.posonlyargs, *arguments.args, *arguments.kwonlyargs)]
