"""The module tree of a crate, read from its source without compiling it.

A module may be inline, in a file of its own, or pulled in by `#[path]` or
`include!`. A module that a macro writes is not seen, nor what a cfg leaves out.
"""

import re
from dataclasses import dataclass, field
from functools import cached_property
from pathlib import Path

# A leading inner attribute, `#![...]`, after any whitespace.
INNER = re.compile(r"\s*#!\s*\[")
# A module declaration, or the start of an `include!`.
ITEM = re.compile(r"\bmod\s+(r#)?([A-Za-z_][A-Za-z0-9_]*)\s*([;{])|\binclude!\s*[({\[]")
STRING = re.compile(r'"((?:\\.|[^"\\])*)"')


# The starts of the lexical forms whose contents are not structure.
LEXICAL = re.compile(r"""//|/\*|(?<![A-Za-z0-9_])[bc]?r#*"|"|'""")
LINE_COMMENT = re.compile(r"[^\n]*")
BLOCK_COMMENT = re.compile(r"/\*|\*/")
QUOTED = re.compile(r'"(?:\\.|[^"\\])*"', re.DOTALL)
CHARACTER = re.compile(r"'(?:\\(?:u\{[0-9a-fA-F]+\}|x[0-9a-fA-F]{2}|.)|[^\\'\n])'")
NOT_NEWLINE = re.compile(r"[^\n]")


def blank(text: str) -> str:
    """Replace the contents of comments, strings and character literals with
    spaces, keeping every offset, so structure can be read from what is left.
    A quote that starts no character literal is a lifetime and stays."""
    pieces, i, n = [], 0, len(text)
    while (start := LEXICAL.search(text, i)):
        token = start.group()
        if token == "//":
            end = LINE_COMMENT.match(text, start.end()).end()
            keep, close, resume = start.start(), end, end
        elif token == "/*":
            depth, j = 1, start.end()
            while depth and (mark := BLOCK_COMMENT.search(text, j)):
                depth += 1 if mark.group() == "/*" else -1
                j = mark.end()
            keep = start.start()
            close = resume = j if not depth else n
        elif token == "'":
            literal = CHARACTER.match(text, start.start())
            if not literal:
                pieces.append(text[i:start.end()])
                i = start.end()
                continue
            keep, close, resume = start.end(), literal.end() - 1, literal.end()
        elif token == '"':
            literal = QUOTED.match(text, start.start())
            keep = start.end()
            close, resume = (literal.end() - 1, literal.end()) if literal else (n, n)
        else:
            terminator = '"' + token[token.index("r") + 1:-1]
            end = text.find(terminator, start.end())
            keep = start.end()
            close, resume = (n, n) if end < 0 else (end, end + len(terminator))
        pieces.append(text[i:keep])
        pieces.append(NOT_NEWLINE.sub(" ", text[keep:close]))
        pieces.append(text[close:resume])
        i = resume
    pieces.append(text[i:])
    return "".join(pieces)


def compact(attribute: str) -> str:
    return re.sub(r"\s+", "", attribute)


def matching(structure: str, open_at: int, opening: str, closing: str) -> int:
    depth = 0
    for k in range(open_at, len(structure)):
        if structure[k] == opening:
            depth += 1
        elif structure[k] == closing:
            depth -= 1
            if depth == 0:
                return k
    raise ValueError("unbalanced")


def attributes_before(text: str, structure: str, at: int) -> list[str]:
    """The outer attributes directly preceding the item that starts at `at`."""
    found = []
    end = at
    while True:
        k = end - 1
        while k >= 0 and structure[k].isspace():
            k -= 1
        # Visibility: `pub`, `pub(crate)`, `pub(super)`, `pub(in path)`.
        if k >= 0 and structure[k] == ")":
            opening = structure.rfind("(", 0, k)
            if structure[:opening].rstrip().endswith("pub"):
                end = structure[:opening].rstrip().rfind("pub")
                continue
        if structure[:k + 1].endswith("pub"):
            end = k - 2
            continue
        if k < 0 or structure[k] != "]":
            return found
        depth, j = 0, k
        while j >= 0:
            if structure[j] == "]":
                depth += 1
            elif structure[j] == "[":
                depth -= 1
                if depth == 0:
                    break
            j -= 1
        h = j - 1
        while h >= 0 and structure[h].isspace():
            h -= 1
        if h < 0 or structure[h] != "#":
            return found
        found.insert(0, text[j + 1:k])
        end = h


# A macro called where an item could stand, with braces already taken out.
CALL = re.compile(r"(?:\A|[;}\]])\s*((?:::)?\s*(?:\w+\s*::\s*)*\w+)\s*!")
# Those that write no module or test: the rest might. The library's own
# `test_binary_setup!`, at the root of every crate, writes statics.
PLAIN_MACROS = {"include", "macro_rules", "test_binary_setup", "thread_local"}
# Those that make neither a test nor a module of what they stand on: the rest
# might, as `tokio::test` and `test_case` do.
PLAIN_ATTRIBUTES = {
    "allow", "arg", "cfg", "command", "default", "deny", "derive", "doc", "error", "expect", "forbid", "from",
    "global_allocator", "ignore", "inline", "macro_export", "must_use", "non_exhaustive", "path", "repr", "rustfmt",
    "serde", "should_panic", "source", "track_caller", "unsafe", "used", "warn", "zbus"}
ATTRIBUTE = re.compile(r"#\s*!?\s*(\[)")


def attribute_names(attribute: str):
    """The first name of `attribute`, blanked and without its brackets, or of
    each that a `cfg_attr` holds."""
    named = re.match(r"\s*(?:::\s*)?(\w+)\s*", attribute)
    name = named.group(1) if named else ""
    if name != "cfg_attr":
        yield name
        return
    parts, depth = [""], 0
    for character in attribute[named.end():].strip()[1:-1]:
        depth += (character in "([{") - (character in ")]}")
        if character == "," and not depth:
            parts.append("")
        else:
            parts[-1] += character
    for part in filter(str.strip, parts[1:]):
        # A path that depends on the build names a file `Tree` doesn't read.
        yield from (name if name != "path" else "cfg_attr" for name in attribute_names(part))


def outside_braces(structure: str) -> str:
    """`structure` with `{}` for each outermost block."""
    pieces, depth, position = [], 0, 0
    for brace in re.finditer(r"[{}]", structure):
        if brace.group() == "{":
            if not depth:
                pieces.append(structure[position:brace.end()])
            depth += 1
        elif depth:
            depth -= 1
            position = brace.start()
    pieces.append(structure[position:] if not depth else "")
    return "".join(pieces)


@dataclass
class Module:
    path: str
    # Its attributes: those of the declaration, then its file's own inner ones.
    declaration: list[str]
    files: list[Path] = field(default_factory=list)
    children: list["Module"] = field(default_factory=list)
    parent: "Module | None" = None
    # Its own source, blanked, each file or block of it apart.
    bodies: list[str] = field(default_factory=list)
    # The same source as written: each file's text, and where the module's part starts and ends.
    spans: list[tuple[Path, str, int, int]] = field(default_factory=list)
    # The attributes of the declaration alone, and where the last of them sits.
    outer: tuple[str, ...] = ()
    site: tuple[Path, int] | None = None

    @cached_property
    def generated(self) -> bool:
        """Whether a macro could write modules or tests into it: one its own
        source calls, or one whose definition holds the module."""
        return any("$" in outside_braces(body) for body in self.bodies) or any(name.split("::")[-1].strip() not in PLAIN_MACROS
                   for body in self.bodies for name in CALL.findall(outside_braces(body)))

    @property
    def rewritten(self) -> bool:
        """Whether an attribute on the module could change what is in it."""
        return any(name not in PLAIN_ATTRIBUTES for attribute in self.declaration
                   for name in attribute_names(blank(attribute)))

    def own_source(self) -> str:
        """Its source as written, without that of the modules declared inside it."""
        pieces = []
        for file, text, start, end in self.spans:
            for inner in sorted((from_, to) for child in self.children for path, _, from_, to in child.spans
                                if path == file and start <= from_ and to <= end):
                pieces.append(text[start:inner[0]])
                start = inner[1]
            pieces.append(text[start:end])
        return "".join(pieces)

    def has_function(self, name: str) -> bool:
        return any(re.search(rf"\bfn\s+(?:r#)?{re.escape(name)}\b", body) for body in self.bodies)

    @property
    def may_test(self) -> bool:
        try:
            return self.generated or self.rewritten or any(
                name not in PLAIN_ATTRIBUTES for body in self.bodies for start in ATTRIBUTE.finditer(body)
                for name in attribute_names(body[start.end():matching(body, start.start(1), "[", "]")]))
        except ValueError:
            return True  # An attribute that isn't closed, which the compiler reports.


class Tree:
    """The modules of the crate whose root is `library`. `follow` says, by its
    path, whether to read a module that has a file of its own."""

    def __init__(self, library: Path, follow=lambda path: True):
        self.follow = follow
        self.problems: list[str] = []
        self.crate = Module("crate", [])
        self.read(self.crate, library, library.parent)

    def read(self, module: Module, file: Path, directory: Path) -> None:
        """Read `file` as the source of `module`, whose submodule files live
        in `directory`."""
        try:
            text = file.read_text(encoding="utf-8")
        except OSError as error:
            self.problems.append(f"{module.path}: cannot read {file}: {error}")
            return
        module.files.append(file)
        structure = blank(text)
        try:
            self.parse(module, file, text, structure, directory)
        except ValueError:
            self.problems.append(f"{module.path}: unbalanced brackets in {file}")

    def parse(self, module, file, text, structure, directory) -> None:
        # A file's leading inner attributes, such as `#![cfg(...)]`, gate
        # its module as an outer attribute on the declaration would.
        position = 0
        while (inner := INNER.match(structure, position)):
            close = matching(structure, inner.end() - 1, "[", "]")
            module.declaration.append(text[inner.end():close])
            position = close + 1
        self.scan(module, file, text, structure, 0, len(text), directory)

    def scan(self, module, file, text, structure, start, end, directory) -> None:
        module.bodies.append(structure[start:end])
        module.spans.append((file, text, start, end))
        position = start
        while True:
            declaration = ITEM.search(structure, position, end)
            if not declaration:
                return
            if not declaration.group(2):
                quoted = STRING.search(text, declaration.end())
                position = declaration.end()
                if quoted:
                    self.read(module, (file.parent / quoted.group(1)).resolve(), directory)
                    position = quoted.end()
                continue
            name, form = declaration.group(2), declaration.group(3)
            attributes = attributes_before(text, structure, declaration.start())
            child = Module(f"{module.path}::{name}", attributes, parent=module)
            module.children.append(child)
            if attributes:
                child.outer = tuple(attributes)
                child.site = (file, text.rfind("#", 0, declaration.start()))
            explicit = next((STRING.search(a).group(1) for a in attributes
                             if re.match(r"\s*path\s*=", a) and STRING.search(a)), None)
            if form == "{":
                close = matching(structure, declaration.end() - 1, "{", "}")
                child.files.append(file)
                self.scan(child, file, text, structure, declaration.end(), close, directory / name)
                position = close + 1
            elif not self.follow(child.path):
                position = declaration.end()
            else:
                if explicit:
                    target = (file.parent / explicit) if directory == self.child_directory(file) else (directory / explicit)
                    # A file loaded through #[path] declares its submodules
                    # beside itself, as a mod.rs does.
                    sub = target.parent
                elif (directory / f"{name}.rs").exists():
                    target, sub = directory / f"{name}.rs", directory / name
                else:
                    target, sub = directory / name / "mod.rs", directory / name
                self.read(child, target.resolve(), sub.resolve())
                position = declaration.end()

    @staticmethod
    def child_directory(file: Path) -> Path:
        if file.name in ("lib.rs", "main.rs", "mod.rs"):
            return file.parent
        return file.parent / file.stem

    def modules(self, module: Module | None = None):
        module = module or self.crate
        yield module
        for child in module.children:
            yield from self.modules(child)


def without_tests(library: Path, prefixes=(), names=()) -> dict[str, str]:
    """Those of `prefixes`, each `MODULE::`, and of the exact test `names` that
    the source under `library` shows to select no test, with why. What it can't
    tell, such as a module that a macro may write, is left out."""
    def steps(path):
        return tuple(name.removeprefix("r#") for name in path.split("::"))

    wanted = [(prefix, steps(prefix.removesuffix("::")), None) for prefix in prefixes]
    wanted += [(name, steps(name)[:-1], steps(name)[-1]) for name in names]
    paths = [("crate", *segments) for _, segments, _ in wanted]

    def follow(path):
        path = steps(path)
        return any(path[:len(want)] == want[:len(path)] for want in paths)

    tree = Tree(library, follow)
    if tree.problems:
        return {}
    found = {}
    for value, segments, function in wanted:
        modules = [tree.crate]
        for depth, segment in enumerate(segments):
            if any(module.generated or module.rewritten for module in modules):
                break  # Another of this name may be written here.
            inside = [child for module in modules for child in module.children
                      if child.path.rpartition("::")[2] == segment]
            if not inside:
                # An attribute can turn a function into a module of cases.
                if not any(module.has_function(segment) for module in modules):
                    found[value] = f"{'::'.join(segments[:depth]) or 'the crate'} has no module {segment}"
                break
            modules = inside
        else:
            if function is not None:
                if not any(module.generated or module.rewritten or module.has_function(function) for module in modules):
                    found[value] = f"{'::'.join(segments) or 'the crate'} has no function {function}"
            elif not any(module.may_test for top in modules for module in tree.modules(top)):
                found[value] = f"{'::'.join(segments)} has no tests"
    return found
