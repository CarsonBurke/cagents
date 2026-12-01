#!/usr/bin/python3
"""Desktop notifications for native evidence: a recording server, and their capture.

  notification-server.py serve RECORD
  notification-server.py wait RECORD CURSOR [--timeout SECONDS]
  notification-server.py list RECORD
  notification-server.py draw RECORD CURSOR IMAGE --output-width PX

A nested evidence session has its own D-Bus session bus, where nothing draws
notifications: the daemon's notices go through the notification portal to
`org.freedesktop.Notifications`, which no one owns there. scripts/native-evidence
starts `serve` on the app's bus before the app, so a session needs no setup
beyond `--portal gtk`; use its `notification` command and `shot --notification`
rather than this directly.

`serve` owns that name on the bus it is started on and appends each
notification, and each withdrawal, to RECORD as a JSON line, exactly as the
sender gave them. It opens no window, which would take the app's focus and
place in the compositor's layout, and it never expires a notification, as a
desktop that keeps them until they are read would not. `RECORD` alone, without
`serve`, does the same.

`wait` prints the next notification that no earlier `wait` printed, counting
them in CURSOR, or exits 1 after SECONDS (default 30). `list` prints every
record. `draw` adds the notification the last `wait` printed, or the newest one
when none was waited for, to IMAGE, a capture of the session's output OUTPUT-WIDTH
logical pixels wide, as a card in its top right corner the way a desktop draws
a notification over the app. The card shows the summary, body, application and
buttons the sender gave, in this tool's style rather than any desktop's.
"""

import argparse
import json
import os
from pathlib import Path
import sys
import time
import warnings

NAME = "org.freedesktop.Notifications"
PATH = "/org/freedesktop/Notifications"
INTERFACE = """
<node>
  <interface name="org.freedesktop.Notifications">
    <method name="Notify">
      <arg name="app_name" type="s" direction="in"/>
      <arg name="replaces_id" type="u" direction="in"/>
      <arg name="app_icon" type="s" direction="in"/>
      <arg name="summary" type="s" direction="in"/>
      <arg name="body" type="s" direction="in"/>
      <arg name="actions" type="as" direction="in"/>
      <arg name="hints" type="a{sv}" direction="in"/>
      <arg name="expire_timeout" type="i" direction="in"/>
      <arg name="id" type="u" direction="out"/>
    </method>
    <method name="CloseNotification">
      <arg name="id" type="u" direction="in"/>
    </method>
    <method name="GetCapabilities">
      <arg name="capabilities" type="as" direction="out"/>
    </method>
    <method name="GetServerInformation">
      <arg name="name" type="s" direction="out"/>
      <arg name="vendor" type="s" direction="out"/>
      <arg name="version" type="s" direction="out"/>
      <arg name="spec_version" type="s" direction="out"/>
    </method>
    <signal name="NotificationClosed">
      <arg name="id" type="u"/>
      <arg name="reason" type="u"/>
    </signal>
    <signal name="ActionInvoked">
      <arg name="id" type="u"/>
      <arg name="action_key" type="s"/>
    </signal>
  </interface>
</node>
"""
SERVER_NAME = "evidence-notifications"
# Hints worth reading back; image data and the like would only bloat the record.
KEPT_HINTS = ("desktop-entry", "category", "urgency", "resident", "transient", "sender-pid")
# NotificationClosed reason 3: closed by a call to CloseNotification.
CLOSED_BY_SENDER = 3


def fail(message: str, status: int = 1) -> None:
    print(f"native-evidence: {message}", file=sys.stderr)
    sys.exit(status)


def read_records(record: Path) -> list[dict]:
    try:
        lines = record.read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        return []
    records = []
    for line in lines:
        try:
            records.append(json.loads(line))
        except json.JSONDecodeError:
            # Only a line still being written can be incomplete.
            break
    return records


def notifications(record: Path) -> list[dict]:
    return [entry for entry in read_records(record) if entry.get("event") == "notify"]


def read_cursor(cursor: Path) -> int:
    try:
        return int(cursor.read_text().strip() or 0)
    except FileNotFoundError:
        return 0


def withdrawn(record: Path, notification: dict) -> bool:
    """Whether the sender withdrew or replaced this notification since."""
    later = False
    for entry in read_records(record):
        if entry.get("sequence") == notification["sequence"]:
            later = True
        elif later and entry.get("id") == notification["id"]:
            return True
    return False


# --------------------------------------------------------------------------
# serve


def serve(record: Path) -> None:
    import gi

    gi.require_version("Gio", "2.0")
    from gi.repository import Gio, GLib

    loop = GLib.MainLoop()
    try:
        connection = Gio.bus_get_sync(Gio.BusType.SESSION, None)
    except GLib.Error as error:
        fail(f"could not join the session's bus, so nothing is recorded: {error.message}")
    record.parent.mkdir(parents=True, exist_ok=True)
    output = record.open("a", encoding="utf-8")
    state = {"next": 1, "sequence": len(read_records(record)), "acquired": False}
    info = Gio.DBusNodeInfo.new_for_xml(INTERFACE).interfaces[0]

    def append(entry: dict) -> None:
        state["sequence"] += 1
        entry = {"sequence": state["sequence"], "time": round(time.time(), 3), **entry}
        output.write(json.dumps(entry, ensure_ascii=False) + "\n")
        output.flush()

    def call(connection, sender, path, interface, method, parameters, invocation) -> None:
        # A call left unanswered would hold the portal for the bus's timeout.
        try:
            answer(sender, method, parameters, invocation)
        except Exception as error:  # noqa: BLE001
            print(f"{method} failed: {error!r}", file=sys.stderr, flush=True)
            invocation.return_dbus_error("org.freedesktop.DBus.Error.Failed", str(error))

    def answer(sender, method, parameters, invocation) -> None:
        if method == "Notify":
            app_name, replaces, icon, summary, body, actions, hints, timeout = parameters.unpack()
            number = replaces or state["next"]
            if not replaces:
                state["next"] += 1
            append({
                "event": "notify",
                "id": number,
                "replaces": replaces,
                "app": app_name,
                "icon": icon,
                "summary": summary,
                "body": body,
                "actions": [list(pair) for pair in zip(actions[0::2], actions[1::2])],
                "hints": {key: hints[key] for key in KEPT_HINTS if key in hints},
                "expire_timeout": timeout,
                "sender": sender,
            })
            invocation.return_value(GLib.Variant("(u)", (number,)))
        elif method == "CloseNotification":
            (number,) = parameters.unpack()
            append({"event": "close", "id": number, "reason": CLOSED_BY_SENDER})
            # Answered last, so a failure before it is answered once, as an error.
            connection.emit_signal(None, PATH, NAME, "NotificationClosed",
                                   GLib.Variant("(uu)", (number, CLOSED_BY_SENDER)))
            invocation.return_value(None)
        elif method == "GetCapabilities":
            invocation.return_value(GLib.Variant("(as)", (["actions", "body", "persistence"],)))
        elif method == "GetServerInformation":
            invocation.return_value(GLib.Variant("(ssss)", (SERVER_NAME, "cagents", "1", "1.2")))

    def acquired(_connection, _name) -> None:
        state["acquired"] = True
        print(f"recording notifications to {record}", file=sys.stderr, flush=True)

    def lost(_connection, _name) -> None:
        if not state["acquired"]:
            # A relaunched app starts another recorder on the same bus: the
            # first one keeps recording.
            owner = server_name(connection)
            if owner == SERVER_NAME:
                print("notifications are already being recorded on this bus", file=sys.stderr, flush=True)
                loop.quit()
                return
            print(f"{NAME} belongs to {owner or 'someone else'} on this bus; nothing is recorded",
                  file=sys.stderr, flush=True)
            state["failed"] = True
        # Losing the name, or the bus, ends the recording.
        loop.quit()

    with warnings.catch_warnings():
        # PyGObject's replacement takes the same closures under a new name
        # only in recent releases.
        warnings.simplefilter("ignore", DeprecationWarning)
        connection.register_object(PATH, info, call, None, None)
    Gio.bus_own_name_on_connection(connection, NAME, Gio.BusNameOwnerFlags.DO_NOT_QUEUE, acquired, lost)
    # The bus going away with its session ends the recorder too.
    connection.connect("closed", lambda *_: loop.quit())
    loop.run()
    output.close()
    sys.exit(1 if state.get("failed") else 0)


def server_name(connection) -> str | None:
    from gi.repository import Gio, GLib

    try:
        reply = connection.call_sync(NAME, PATH, NAME, "GetServerInformation", None,
                                     GLib.VariantType("(ssss)"), Gio.DBusCallFlags.NO_AUTO_START, 2000, None)
    except GLib.Error:
        return None
    return reply.unpack()[0]


# --------------------------------------------------------------------------
# wait and list


def describe(notification: dict) -> str:
    lines = [f"title: {notification['summary']}", f"body: {notification['body']}"]
    source = notification.get("app") or notification.get("hints", {}).get("desktop-entry")
    if source:
        lines.append(f"from: {source}")
    buttons = [label for key, label in notification.get("actions", []) if key != "default" and label]
    if buttons:
        lines.append("buttons: " + ", ".join(buttons))
    return "\n".join(lines)


def wait(record: Path, cursor: Path, timeout: float) -> None:
    seen = read_cursor(cursor)
    deadline = time.monotonic() + timeout
    while True:
        arrived = notifications(record)
        if len(arrived) > seen:
            notification = arrived[seen]
            cursor.write_text(f"{seen + 1}\n")
            print(describe(notification))
            return
        if time.monotonic() >= deadline:
            fail(f"no new notification within {timeout:g} seconds ({seen} arrived before); "
                 "the daemon sends them through the notification portal, so the session needs --portal gtk, "
                 "and only for the events its notification settings turn on; "
                 f"see {record.with_suffix('.log')}")
        time.sleep(0.1)


def list_records(record: Path) -> None:
    for entry in read_records(record):
        print(json.dumps(entry, ensure_ascii=False))


# --------------------------------------------------------------------------
# draw


def chosen(record: Path, cursor: Path) -> dict:
    arrived = notifications(record)
    if not arrived:
        fail("no notification has arrived in this session")
    seen = read_cursor(cursor)
    return arrived[seen - 1] if 0 < seen <= len(arrived) else arrived[-1]


def draw(record: Path, cursor: Path, image: Path, output_width: int) -> None:
    import cairo
    import gi

    gi.require_version("Pango", "1.0")
    gi.require_version("PangoCairo", "1.0")
    from gi.repository import Pango, PangoCairo

    notification = chosen(record, cursor)
    if withdrawn(record, notification):
        print(f"native-evidence: notification {notification['id']} was withdrawn or replaced since; "
              "drawing it as it was sent", file=sys.stderr)
    surface = cairo.ImageSurface.create_from_png(str(image))
    # The capture is in device pixels; the card is laid out in logical ones.
    scale = surface.get_width() / output_width if output_width > 0 else 1.0
    context = cairo.Context(surface)
    context.scale(scale, scale)
    logical_width = surface.get_width() / scale
    margin, padding, radius = 12.0, 16.0, 12.0
    width = min(380.0, logical_width - 2 * margin)
    text_width = width - 2 * padding

    def layout(text: str, size: float, weight=Pango.Weight.NORMAL, lines: int = 0):
        result = PangoCairo.create_layout(context)
        font = Pango.FontDescription.from_string("Sans")
        font.set_absolute_size(size * Pango.SCALE)
        font.set_weight(weight)
        result.set_font_description(font)
        result.set_width(int(text_width * Pango.SCALE))
        result.set_wrap(Pango.WrapMode.WORD_CHAR)
        if lines:
            result.set_height(-lines)
            result.set_ellipsize(Pango.EllipsizeMode.END)
        # The recorder offers no body-markup capability, so text is plain.
        result.set_text(text, -1)
        return result

    source = notification.get("app") or notification.get("hints", {}).get("desktop-entry") or "Notification"
    blocks = [(layout(source, 11.5), (1, 1, 1, 0.6), 6.0)]
    if notification["summary"]:
        blocks.append((layout(notification["summary"], 14, Pango.Weight.BOLD, 2), (1, 1, 1, 0.95), 4.0))
    if notification["body"]:
        blocks.append((layout(notification["body"], 13, lines=6), (1, 1, 1, 0.82), 0.0))
    buttons = [label for key, label in notification.get("actions", []) if key != "default" and label]
    button_layouts = [layout(label, 12.5, Pango.Weight.BOLD) for label in buttons]
    for button in button_layouts:
        button.set_width(-1)
    button_height = 30.0
    height = padding * 2 + sum(block.get_pixel_extents()[1].height + gap for block, _, gap in blocks)
    if button_layouts:
        height += 12.0 + button_height

    left, top = logical_width - margin - width, margin

    def rounded(x: float, y: float, w: float, h: float, r: float) -> None:
        context.new_sub_path()
        context.arc(x + w - r, y + r, r, -1.5708, 0)
        context.arc(x + w - r, y + h - r, r, 0, 1.5708)
        context.arc(x + r, y + h - r, r, 1.5708, 3.1416)
        context.arc(x + r, y + r, r, 3.1416, 4.7124)
        context.close_path()

    # A soft shadow lifts the card off the app, as a desktop's popup would be.
    for spread, alpha in ((6, 0.05), (4, 0.07), (2, 0.1)):
        rounded(left - spread, top - spread + 2, width + 2 * spread, height + 2 * spread, radius + spread)
        context.set_source_rgba(0, 0, 0, alpha)
        context.fill()
    rounded(left, top, width, height, radius)
    context.set_source_rgba(0.15, 0.15, 0.16, 0.98)
    context.fill_preserve()
    context.set_source_rgba(1, 1, 1, 0.12)
    context.set_line_width(1)
    context.stroke()

    y = top + padding
    for block, color, gap in blocks:
        context.move_to(left + padding, y)
        context.set_source_rgba(*color)
        PangoCairo.show_layout(context, block)
        y += block.get_pixel_extents()[1].height + gap
    if button_layouts:
        y += 12.0
        x = left + padding
        for button in button_layouts:
            extents = button.get_pixel_extents()[1]
            button_width = extents.width + 28.0
            rounded(x, y, button_width, button_height, 8)
            context.set_source_rgba(1, 1, 1, 0.1)
            context.fill()
            context.move_to(x + 14.0, y + (button_height - extents.height) / 2)
            context.set_source_rgba(1, 1, 1, 0.92)
            PangoCairo.show_layout(context, button)
            x += button_width + 8.0
    surface.flush()
    partial = image.with_name(f".{image.name}.drawn")
    surface.write_to_png(str(partial))
    os.replace(partial, image)
    print(describe(notification), file=sys.stderr)


def main() -> None:
    parser = argparse.ArgumentParser(prog="notification-server.py")
    commands = parser.add_subparsers(dest="command", required=True)
    serving = commands.add_parser("serve")
    serving.add_argument("record", type=Path)
    waiting = commands.add_parser("wait")
    waiting.add_argument("record", type=Path)
    waiting.add_argument("cursor", type=Path)
    waiting.add_argument("--timeout", type=float, default=30.0)
    listing = commands.add_parser("list")
    listing.add_argument("record", type=Path)
    drawing = commands.add_parser("draw")
    drawing.add_argument("record", type=Path)
    drawing.add_argument("cursor", type=Path)
    drawing.add_argument("image", type=Path)
    drawing.add_argument("--output-width", type=int, required=True)
    argv = sys.argv[1:]
    # The original form: a record path alone serves.
    if len(argv) == 1 and argv[0] not in ("serve", "wait", "list", "draw", "-h", "--help"):
        argv = ["serve", *argv]
    arguments = parser.parse_args(argv)
    if arguments.command == "serve":
        serve(arguments.record)
    elif arguments.command == "wait":
        if not 1 <= arguments.timeout <= 600:
            fail("notification wait --timeout must be from 1 to 600 seconds", 2)
        wait(arguments.record, arguments.cursor, arguments.timeout)
    elif arguments.command == "list":
        list_records(arguments.record)
    else:
        draw(arguments.record, arguments.cursor, arguments.image, arguments.output_width)


if __name__ == "__main__":
    main()
