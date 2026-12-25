"""Which items a rustfmt-formatted Rust file defines, told from its text.

Two pull requests that each add an item of the same name merge without a
conflict and are each right alone, and main then doesn't compile. This finds
those in seconds, by indentation: rustfmt puts every item of a block four
columns in from the line that opens it. It is not a parser. It names no repeat
where it can't place an item or a `cfg` may leave one out, so it misses some.
"""
import collections
import functools
import re

Item = collections.namedtuple("Item", "owner space name line conditional")
# `owner` is where the name must be unique: ("module", "a::b"), ("enum", "a::E"),
# ("struct", "a::S") or, for an inherent impl, ("impl", "a::b", "E"): E as written
# in the file's module a::b, perhaps with a path. Its blocks may stand in any file of the crate.
# `conditional`: a cfg may leave the item out, other than cfg(test), beside which
# an item that is always there still counts twice.
VISIBILITY = r"(?:pub(?:\([^)]*\))? )?"
QUALIFIERS = r"(?:(?:default|const|async|unsafe|safe|extern(?: \"[^\"]*\")?) )*"
FUNCTION = re.compile(VISIBILITY + QUALIFIERS + r"fn (?:r#)?(\w+)")
VALUE = re.compile(VISIBILITY + r"(?:const|static(?: mut)?) (?:r#)?(\w+)\s*:")
TYPE = re.compile(VISIBILITY + r"(?:unsafe )?(struct|enum|union|type|trait|mod) (?:r#)?(\w+)")
IMPL = re.compile(r"(?:unsafe )?impl\b")
# An inherent impl of a type without parameters: `impl a::b::Name`. Blocks of a
# type with parameters may be for different ones, which don't collide.
INHERENT = re.compile(r"impl ((?:\w+::)*\w+)$")
FIELD = re.compile(VISIBILITY + r"(?:r#)?(\w+)\s*:")
VARIANT = re.compile(r"([A-Z]\w*)\s*(?:[,({=]|$)")
# How the last line of an item ends. Any other line with no bracket open will do.
ENDS = {"function": (";", "}"), "value": (";",), "type": (";", "}"), "variant": (",",), "field": (",",)}


def opened(code):
    """How many more brackets CODE opens than it closes."""
    return sum(map(code.count, "{([")) - sum(map(code.count, "})]"))


def blanked(text):
    """TEXT with comments and what strings say blanked out, line for line."""
    def spaces(match):
        said = match[0]
        if said.startswith("'") and len(said) > 1 and not said.endswith("'"):
            return said  # A lifetime.
        return re.sub(r"[^\n]", " ", said)
    return re.sub(r'//[^\n]*|/\*.*?\*/|\bb?c?r(#*)".*?"\1|"(?:\\.|[^"\\])*"'
                  r"|'(?:\\(?:u\{[^}]*\}|x..|.)|[^\\'\n])'", spaces, text, flags=re.S)


@functools.lru_cache(maxsize=None)  # A crate's lib.rs or a type's file is asked for often.
def items(text):
    """The file's items that must have their name to themselves."""
    found = []
    # Open blocks, innermost last: how far in its items stand, their owner and
    # whether a cfg may leave the block out. None: a block with no such items.
    blocks = [(0, ("module", ""), False)]
    skipping = pending = None  # An item (open brackets, how it ends) or block goes on over lines.
    conditional = False
    for number, line in enumerate(blanked(text).split("\n"), 1):
        code = line.strip()
        if not code:
            continue
        depth = len(line) - len(line.lstrip(" "))
        if skipping is not None:
            brackets, ends = skipping[0] + opened(code), skipping[1]
            skipping = (brackets, ends) if brackets > 0 or not code.endswith(ends) else None
            continue
        if pending is not None:
            if depth == pending[0] - 4 and code.endswith("{"):
                blocks.append(pending)
                pending = None
            elif depth == pending[0] - 4 and code.endswith((";", "}")):
                pending = None
            continue
        if code.startswith("}") and len(blocks) > 1 and depth == blocks[-1][0] - 4:
            blocks.pop()
            conditional = False
            continue
        inside, owner, left_out = blocks[-1]
        if depth != inside:
            continue
        if code.startswith("#"):
            conditional = conditional or (code.startswith("#[cfg") and code != "#[cfg(test)]") or "macro" in code
            if opened(code) > 0:
                skipping = (opened(code), "")
            continue
        kind, name, block = None, None, None
        module = owner[1] if owner and owner[0] == "module" else None
        if owner and owner[0] == "enum":
            if match := VARIANT.match(code):
                kind, name = "variant", match[1]
        elif owner and owner[0] == "struct":
            if match := FIELD.match(code):
                kind, name = "field", match[1]
        elif match := FUNCTION.match(code):
            kind, name = "function", match[1]
        elif match := VALUE.match(code):
            kind, name = "value", match[1]
        elif IMPL.match(code):
            header = INHERENT.fullmatch(code.removesuffix("{").strip()) if module is not None else None
            block = ("impl", module, header[1]) if header else (None, "")
        elif match := TYPE.match(code):
            kind, name = "type", match[2]
            path = f"{module}::{name}" if module else name
            if module is not None and match[1] in ("mod", "enum", "struct"):
                block = ("module" if match[1] == "mod" else match[1], path)
            elif match[1] == "trait":
                block = (None, "")
        out = left_out or conditional
        conditional = False
        if name and name != "_" and owner and owner[0]:
            space = "value" if kind == "function" else kind
            found.append(Item(owner, space, name, number, out))
        if block is not None:
            entry = (inside + 4, block, out)
            if code.endswith("{"):
                blocks.append(entry)
            elif not code.endswith((";", "}")):
                pending = entry
        elif opened(code) > 0 or not code.endswith(ENDS.get(kind, "")):
            skipping = (opened(code), ENDS.get(kind, ""))
    return found


def repeated(before, after):
    """The items AFTER defines more than once and BEFORE didn't, as lists of
    the same item. Methods are left to `methods`, whose blocks span files."""
    def grouped(text):
        groups = collections.defaultdict(list)
        for item in items(text):
            if item.owner[0] != "impl" and not item.conditional:
                groups[item[:3]].append(item)
        return groups
    known = grouped(before)
    return [group for key, group in grouped(after).items() if len(group) > max(1, len(known.get(key, ())))]


def methods(text):
    """The file's items in inherent impls: {(module, type, name): [line]}."""
    found = collections.defaultdict(list)
    for item in items(text):
        if item.owner[0] == "impl" and not item.conditional:
            found[(*item.owner[1:], item.name)].append(item.line)
    return found


def types(text, name):
    """The modules within the file that define a type NAME, whatever their cfg."""
    return {item.owner[1] for item in items(text)
            if item.owner[0] == "module" and item.space == "type" and item.name == name}


@functools.lru_cache(maxsize=None)
def imports(text):
    """The paths that the file's own `use` lines import types from: {name: [path]}.
    One below an attribute is left out, since a cfg may leave it out too."""
    found = collections.defaultdict(list)
    for use in re.finditer(rf"(?<!\]\n)^{VISIBILITY}use ([^;]+);", blanked(text), re.M):
        around, path = [], ""  # The paths before each open brace, and the one being read.
        for token in re.findall(r"\w+ as \w+|\w+|::|[{},]", use[1] + ","):
            if token == "{":
                around.append(path)
            elif token in ("}", ","):
                if name := re.search(r"(?:^|::)(?:\w+ as )?([A-Z]\w*)$", path):
                    found[name[1]].append(path.partition(" as ")[0])
                if token == "}":
                    around.pop()
                    path = ""
                else:
                    path = around[-1] if around else ""
            else:
                path += token
    return found


def imported(path, text, inner, name):
    """The type that an impl for NAME is for in the file at PATH or its module INNER:
    the module its `use` line names, or None, and what the type is called there."""
    paths = imports(text).get(name, ()) if not inner else ()
    if len(paths) != 1:  # As for a name written with a path, which no import is.
        return None, name.rpartition("::")[2]
    here, steps = [*filter(None, module(path).split("::"))], paths[0].split("::")
    if steps[0] == "crate":
        here = []
    while steps[0] in ("crate", "self", "super"):
        here = here[:-1] if steps.pop(0) == "super" else here
    return "::".join([*here, *steps[:-1]]), steps[-1]


def module(path, inner=""):
    """The module that the file at PATH is, or its module INNER, by its place in the crate."""
    parts = path.rpartition("src/")[2].removesuffix(".rs").split("/")
    if parts[-1] in ("mod", "lib", "main"):
        parts.pop()
    return "::".join([*parts, *filter(None, [inner])])


def home(place, homes):
    """Which of HOMES, the modules that define a type of some name, defines the one
    that an impl in the module PLACE is for: the nearest one around it, or the only one."""
    around = place
    while around not in homes:
        if not around:
            return next(iter(homes)) if len(homes) == 1 else None
        around = around.rpartition("::")[0]
    return around


def conditional_modules(path, read):
    """The modules that the file at PATH is or is within and a cfg may leave out,
    as the `mod` lines leading to it say. READ gives a file's text, or ""."""
    root = path.rpartition("src/")[0]
    names = module(path).split("::") if module(path) else []
    found = set()
    while names:
        inside = "::".join(names)
        name = names.pop()
        parents = [f"{'/'.join(names)}.rs", f"{'/'.join(names)}/mod.rs"] if names else ["lib.rs", "main.rs"]
        lines = [item for parent in parents for item in items(read(f"{root}src/{parent}"))
                 if item.owner == ("module", "") and item.space == "type" and item.name == name]
        if lines and all(line.conditional for line in lines):
            found.add(inside)
    return found
