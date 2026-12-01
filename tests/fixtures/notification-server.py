#!/usr/bin/python3
"""A desktop notification server for native evidence.

A nested evidence session has no notification server, so the alerts the
daemon sends through the notification portal are never drawn. In a session
started with `--portal gtk`, run this on the app's bus, which `evidence nested`
joins, and each notification opens as a window showing its source, summary,
body and action labels in a bubble at the top right, as a desktop would draw
it, so a shot can capture it. Each one is also appended to LOG as a JSON line.

    evidence nested sh -c 'setsid python3 /ABS/notification-server.py /ABS/log \
        </dev/null >/ABS/err 2>&1 & echo $! >/ABS/pid'

Pass absolute paths: `nested` does not expand `{fixture}`. The portal's bus
lasts only as long as the session's first app window, so start the server
after `start` and don't `relaunch` before the shot. Close a bubble with
`gdbus call --session --dest org.freedesktop.Notifications --object-path
/org/freedesktop/Notifications --method
org.freedesktop.Notifications.CloseNotification ID`.
"""

import json
import sys
import warnings

import gi

gi.require_version("Gtk", "4.0")
from gi.repository import Gio, GLib, Gtk  # noqa: E402

NAME = "org.freedesktop.Notifications"
PATH = "/org/freedesktop/Notifications"
INTERFACE = """
<node>
  <interface name="org.freedesktop.Notifications">
    <method name="Notify">
      <arg type="s" direction="in"/><arg type="u" direction="in"/>
      <arg type="s" direction="in"/><arg type="s" direction="in"/>
      <arg type="s" direction="in"/><arg type="as" direction="in"/>
      <arg type="a{sv}" direction="in"/><arg type="i" direction="in"/>
      <arg type="u" direction="out"/>
    </method>
    <method name="CloseNotification"><arg type="u" direction="in"/></method>
    <method name="GetCapabilities"><arg type="as" direction="out"/></method>
    <method name="GetServerInformation">
      <arg type="s" direction="out"/><arg type="s" direction="out"/>
      <arg type="s" direction="out"/><arg type="s" direction="out"/>
    </method>
    <signal name="NotificationClosed"><arg type="u"/><arg type="u"/></signal>
    <signal name="ActionInvoked"><arg type="u"/><arg type="s"/></signal>
  </interface>
</node>
"""


class Server:
    def __init__(self, app: Gtk.Application, log: str | None) -> None:
        self.app = app
        self.log = log
        self.windows: dict[int, Gtk.Window] = {}
        self.next = 1

    def notify(self, app_name, replaces, summary, body, actions) -> int:
        number = replaces or self.next
        if not replaces:
            self.next += 1
        if self.log:
            with open(self.log, "a", encoding="utf-8") as log:
                record = {"id": number, "app": app_name, "summary": summary, "body": body, "actions": actions}
                log.write(json.dumps(record) + "\n")
        window = self.windows.pop(number, None)
        if window is not None:
            window.destroy()
        window = Gtk.Window(application=self.app, title=f"Notification: {summary}")
        # The compositor may give the window the whole screen; the bubble
        # keeps a notification's size in its corner, as a desktop draws it.
        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=6)
        box.set_size_request(380, -1)
        box.set_halign(Gtk.Align.END)
        box.set_valign(Gtk.Align.START)
        for margin in ("top", "bottom", "start", "end"):
            getattr(box, f"set_margin_{margin}")(16)
        bubble = Gtk.Frame(child=box, halign=Gtk.Align.END, valign=Gtk.Align.START)
        for margin in ("top", "end"):
            getattr(bubble, f"set_margin_{margin}")(24)
        source = Gtk.Label(label=app_name or "Notification", xalign=0)
        source.add_css_class("dim-label")
        heading = Gtk.Label(label=summary, xalign=0, wrap=True)
        heading.add_css_class("heading")
        text = Gtk.Label(label=body, xalign=0, wrap=True)
        for label in (source, heading, text):
            label.set_max_width_chars(46)
            box.append(label)
        # Only a labelled action is a button: the default action, often
        # unlabelled, is what clicking the bubble does.
        labels = [label for label in actions[1::2] if label]
        if labels:
            row = Gtk.Box(spacing=6)
            for label in labels:
                row.append(Gtk.Button(label=label))
            box.append(row)
        window.set_child(bubble)
        window.present()
        self.windows[number] = window
        return number

    def close(self, number: int) -> None:
        window = self.windows.pop(number, None)
        if window is not None:
            window.destroy()

    def call(self, _connection, _sender, _path, _interface, method, parameters, invocation) -> None:
        if method == "Notify":
            app_name, replaces, _icon, summary, body, actions, _hints, _timeout = parameters.unpack()
            number = self.notify(app_name, replaces, summary, body, actions)
            invocation.return_value(GLib.Variant("(u)", (number,)))
        elif method == "CloseNotification":
            self.close(parameters.unpack()[0])
            invocation.return_value(None)
        elif method == "GetCapabilities":
            invocation.return_value(GLib.Variant("(as)", (["body", "actions"],)))
        elif method == "GetServerInformation":
            invocation.return_value(GLib.Variant("(ssss)", ("evidence-notifications", "cagents", "1", "1.2")))


def main() -> None:
    log = sys.argv[1] if len(sys.argv) > 1 else None
    app = Gtk.Application(application_id="dev.cagents.EvidenceNotifications", flags=Gio.ApplicationFlags.NON_UNIQUE)
    server = Server(app, log)
    info = Gio.DBusNodeInfo.new_for_xml(INTERFACE).interfaces[0]

    def acquired(connection, _name) -> None:
        with warnings.catch_warnings():
            # PyGObject's replacement takes the same closures under a new name
            # only in recent releases.
            warnings.simplefilter("ignore", DeprecationWarning)
            connection.register_object(PATH, info, server.call, None, None)

    def activate(_app) -> None:
        app.hold()
        Gio.bus_own_name(Gio.BusType.SESSION, NAME, Gio.BusNameOwnerFlags.REPLACE, acquired, None, None)

    app.connect("activate", activate)
    app.run([])


if __name__ == "__main__":
    main()
