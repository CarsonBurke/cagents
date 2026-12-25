#!/usr/bin/env python3
"""Writes src/protocol.rs: what the keeper must know of each Wayland message to pass it on.

Usage: protocol.py [WAYLAND.XML] [WAYLAND-PROTOCOLS-DIRECTORY] [EXTRA.xml ...] > src/protocol.rs

A window behind a keeper is offered the globals named here and no others, each at most at the
version read here, so a keeper never has to pass on a message whose shape it can't tell. Leave out
what makes no sense for one window: session management, layer shells, screen capture, other
windows' data.
"""
import sys, xml.etree.ElementTree as ET
from pathlib import Path

FILES = """
stable/xdg-shell/xdg-shell stable/viewporter/viewporter stable/presentation-time/presentation-time
stable/linux-dmabuf/linux-dmabuf-v1 stable/tablet/tablet-v2
staging/alpha-modifier/alpha-modifier-v1 staging/color-management/color-management-v1
staging/color-representation/color-representation-v1 staging/commit-timing/commit-timing-v1
staging/content-type/content-type-v1 staging/cursor-shape/cursor-shape-v1
staging/ext-background-effect/ext-background-effect-v1 staging/ext-idle-notify/ext-idle-notify-v1
staging/fifo/fifo-v1 staging/fractional-scale/fractional-scale-v1
staging/linux-drm-syncobj/linux-drm-syncobj-v1 staging/pointer-warp/pointer-warp-v1
staging/single-pixel-buffer/single-pixel-buffer-v1 staging/tearing-control/tearing-control-v1
staging/xdg-activation/xdg-activation-v1 staging/xdg-dialog/xdg-dialog-v1
staging/xdg-system-bell/xdg-system-bell-v1 staging/xdg-toplevel-drag/xdg-toplevel-drag-v1
staging/xdg-toplevel-icon/xdg-toplevel-icon-v1 staging/xdg-toplevel-tag/xdg-toplevel-tag-v1
unstable/idle-inhibit/idle-inhibit-unstable-v1
unstable/keyboard-shortcuts-inhibit/keyboard-shortcuts-inhibit-unstable-v1
unstable/pointer-constraints/pointer-constraints-unstable-v1
unstable/pointer-gestures/pointer-gestures-unstable-v1
unstable/primary-selection/primary-selection-unstable-v1
unstable/relative-pointer/relative-pointer-unstable-v1 unstable/text-input/text-input-unstable-v3
unstable/xdg-decoration/xdg-decoration-unstable-v1 unstable/xdg-foreign/xdg-foreign-unstable-v2
unstable/xdg-output/xdg-output-unstable-v1
""".split()
# Answered by nobody behind a keeper: they are about the connection, which is the keeper's.
SKIP = {"wl_fixes"}
KINDS = {"int": "Int", "uint": "Uint", "fixed": "Fixed", "string": "Text", "array": "Array", "fd": "Fd"}

core, root = Path(sys.argv[1]), Path(sys.argv[2])
faces = {}
for file in [core, *(root / f"{name}.xml" for name in FILES), *map(Path, sys.argv[3:])]:
    for face in ET.parse(file).getroot().iter("interface"):
        if face.get("name") not in SKIP:
            faces[face.get("name")] = face

camel = lambda name: "".join(part.capitalize() for part in name.split("_"))
word = lambda name: f"r#{name}" if name in {"move", "type", "match", "loop"} else name


def argument(arg):
    kind, face = arg.get("type"), arg.get("interface")
    if kind in KINDS:
        return f"A::{KINDS[kind]}"
    name = {"object": "Object", "new_id": "New"}[kind]
    return f"A::{name}(Some(I::{camel(face)}))" if face in faces else f"A::{name}(None)"


def message(m):
    args = ", ".join(map(argument, m.findall("arg")))
    ends = "true" if m.get("type") == "destructor" else "false"
    return f'M {{ name: "{m.get("name")}", since: {m.get("since", "1")}, ends: {ends}, args: &[{args}] }}'


out = print
out("""// Written by ../protocol.py; change that instead.

/// A kind of Wayland object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Interface {""")
for name in faces:
    out(f"    {camel(name)},")
out("""}

/// One argument of a message, as it lies in the message's words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Arg { Int, Uint, Fixed, Text, Array, Fd, Object(Option<Interface>), New(Option<Interface>) }

#[derive(Debug)]
pub struct Shape {
    pub name: &'static str,
    /// The version of the object from which on this message exists.
    pub since: u32,
    /// Whether the object is gone with it.
    pub ends: bool,
    pub args: &'static [Arg],
}

#[derive(Debug)]
pub struct Description {
    pub name: &'static str,
    pub version: u32,
    pub requests: &'static [Shape],
    pub events: &'static [Shape],
}

impl Interface {
    pub fn describe(self) -> &'static Description { &TABLE[self as usize] }
    pub fn named(name: &str) -> Option<Self> { ALL.iter().copied().find(|face| face.describe().name == name) }
}

use {Arg as A, Interface as I, Shape as M};
""")
out(f"static ALL: [I; {len(faces)}] = [{', '.join('I::' + camel(n) for n in faces)}];\n")
out(f"static TABLE: [Description; {len(faces)}] = [")
for name, face in faces.items():
    out(f'    Description {{ name: "{name}", version: {face.get("version")},')
    for kind, tag in ("requests", "request"), ("events", "event"):
        messages = face.findall(tag)
        out(f"        {kind}: &[" + ("" if messages else "],"))
        for m in messages:
            out(f"            {message(m)},")
        if messages:
            out("        ],")
    out("    },")
out("];\n")
for kind, tag, about in ("request", "request", "What a window says."), ("event", "event", "What the compositor says."):
    out(f"/// {about}\n#[allow(dead_code, non_upper_case_globals)]\npub mod {kind} {{")
    for name, face in faces.items():
        messages = face.findall(tag)
        if messages:
            numbers = " ".join(f'pub const {word(m.get("name"))}: u16 = {i};' for i, m in enumerate(messages))
            out(f"    pub mod {name} {{ {numbers} }}")
    out("}\n" if kind == "request" else "}")
