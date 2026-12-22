#!/usr/bin/python3
"""A small window to drag files out of, as from a file manager.

usage: file-drag-source.py URI...

Run it on a native evidence session's compositor, `evidence nested
/usr/bin/python3 tests/fixtures/file-drag-source.py URI... &`, and drag from
its "Drag files" label. Every URI goes in one `text/uri-list` drag, so a file,
a folder and a link can be dropped together. It has a fixed size, which niri
opens as a floating window; `nested niri msg action move-floating-window`
places it. It closes once a drag ends. It offers only a copy, as dragging out of a file manager into
another application does.
"""

import sys

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gdk, Gio, GLib, Gtk  # noqa: E402


def activate(application, uris):
    window = Gtk.ApplicationWindow(
        application=application, title="Files", resizable=False
    )
    label = Gtk.Label(label="Drag files", width_request=180, height_request=80)
    source = Gtk.DragSource(actions=Gdk.DragAction.COPY)
    offered = "".join(f"{uri}\r\n" for uri in uris).encode()
    source.set_content(
        Gdk.ContentProvider.new_for_bytes("text/uri-list", GLib.Bytes.new(offered))
    )
    source.connect("drag-end", lambda *_: application.quit())
    label.add_controller(source)
    window.set_child(label)
    window.present()


def main():
    uris = sys.argv[1:]
    if not uris:
        raise SystemExit(__doc__)
    application = Gtk.Application(
        application_id="com.example.FileDragSource",
        flags=Gio.ApplicationFlags.NON_UNIQUE,
    )
    application.connect("activate", activate, uris)
    raise SystemExit(application.run([]))


main()
