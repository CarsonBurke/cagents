"""Which items a rustfmt-formatted Rust file defines, told from its text.

Two pull requests that each add an item of the same name merge without a
conflict and are each right alone, and main then doesn't compile. This finds
those in seconds, by indentation: rustfmt puts every item of a block four
columns in from the line that opens it. It is not a parser. What it can't place,
or what a `cfg` may leave out, it doesn't list, so it misses some and names none
that Rust would accept.
"""
import collections
import re

Item = collections.namedtuple("Item", "owner space name line")
# `owner` is where the name must be unique: ("module", "a::b"), ("enum", "a::E")
# or, for an inherent impl, ("impl", "E"), whose blocks may stand in any file.
VISIBILITY = r"(?:pub(?:\([^)]*\))? )?"
QUALIFIERS = r"(?:(?:default|const|async|unsafe|safe|extern(?: \"[^\"]*\")?) )*"
FUNCTION = re.compile(VISIBILITY + QUALIFIERS + r"fn (?:r#)?(\w+)")
VALUE = re.compile(VISIBILITY + r"(?:const|static(?: mut)?) (?:r#)?(\w+)\s*:")
TYPE = re.compile(VISIBILITY + r"(?:unsafe )?(struct|enum|union|type|trait|mod) (?:r#)?(\w+)")
IMPL = re.compile(r"(?:unsafe )?impl\b")
# An inherent impl of a type without parameters: `impl a::b::Name`. Blocks of a
# type with parameters may be for different ones, which don't collide.
INHERENT = re.compile(r"impl (?:\w+::)*(\w+)$")
VARIANT = re.compile(r"([A-Z]\w*)\s*(?:[,({=]|$)")
# How the last line of an item ends. Any other line with no bracket open will do.
ENDS = {"function": (";", "}"), "value": (";",), "type": (";", "}"), "variant": (",",)}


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


def items(text):
    """Every item of the file that must have its name to itself."""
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
            conditional = conditional or re.match(r"#!?\[\s*cfg", code) is not None or "macro" in code
            if opened(code) > 0:
                skipping = (opened(code), "")
            continue
        kind, name, block = None, None, None
        module = owner[1] if owner and owner[0] == "module" else None
        if owner and owner[0] == "enum":
            if match := VARIANT.match(code):
                kind, name = "variant", match[1]
        elif match := FUNCTION.match(code):
            kind, name = "function", match[1]
        elif match := VALUE.match(code):
            kind, name = "value", match[1]
        elif IMPL.match(code):
            header = INHERENT.fullmatch(code.removesuffix("{").strip()) if module is not None else None
            block = ("impl", header[1]) if header and not left_out else (None, "")
        elif match := TYPE.match(code):
            kind, name = "type", match[2]
            path = f"{module}::{name}" if module else name
            if module is not None and match[1] in ("mod", "enum"):
                block = ("module" if match[1] == "mod" else "enum", path)
            elif match[1] == "trait":
                block = (None, "")
        out = left_out or conditional
        conditional = False
        if name and name != "_" and owner and owner[0] and not out:
            space = "value" if kind == "function" else kind
            found.append(Item(owner, space, name, number))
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
            if item.owner[0] != "impl":
                groups[item[:3]].append(item)
        return groups
    known = grouped(before)
    return [group for key, group in grouped(after).items() if len(group) > max(1, len(known.get(key, ())))]


def methods(text):
    """The file's items in inherent impls: {(type, name): [line]}."""
    found = collections.defaultdict(list)
    for item in items(text):
        if item.owner[0] == "impl":
            found[item.owner[1], item.name].append(item.line)
    return found
