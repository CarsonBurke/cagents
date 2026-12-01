"""Drives an agent's browser pane over the Chrome DevTools Protocol.

Run by tests/fixtures/agent-browser-scene.sh, as a terminal agent's tool call
with the agent's own authority, so the connection is that agent's:

    BU_CDP_WS=$(cagents browser endpoint) python3 -I agent-browser-drive.py \
        OUT URL TEXT [FOREIGN_TARGET...]

It lists the targets the connection sees, opens a pane at URL with
Target.createTarget, attaches to its page, types TEXT into its first text
field, and saves the page's own screenshot to OUT.png. It then tries to attach to each FOREIGN_TARGET, the
pages of other agents and of the person, which must be refused. OUT.json
records what it saw and what each step answered.

With URL "-" it only lists the targets, as the person's connection does to
find the other agents' pages. It needs nothing beyond the standard library.

It also opens a confirm() dialog in the page and records whether the
connection hears of it, whether the page's script waits for it, and what
answering it with Page.handleJavaScriptDialog returns to the page. With
DIALOG_HOLD set, the dialog stays open that many seconds first, and OUT.dialog
exists meanwhile, so a screenshot can show whether anything appeared on the
person's desktop.
"""

import base64
import json
import os
import socket
import struct
import sys
import time
import urllib.parse


class Connection:
    def __init__(self, url):
        parts = urllib.parse.urlsplit(url)
        self.socket = socket.create_connection((parts.hostname, parts.port), timeout=10)
        key = base64.b64encode(os.urandom(16)).decode()
        path = parts.path + (f"?{parts.query}" if parts.query else "")
        self.socket.sendall(
            (
                f"GET {path} HTTP/1.1\r\nHost: {parts.netloc}\r\nUpgrade: websocket\r\n"
                f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
                "Sec-WebSocket-Version: 13\r\n\r\n"
            ).encode()
        )
        response = b""
        while b"\r\n\r\n" not in response:
            chunk = self.socket.recv(4096)
            if not chunk:
                raise OSError("the endpoint closed during the handshake")
            response += chunk
        head, self.buffer = response.split(b"\r\n\r\n", 1)
        status = head.split(b"\r\n", 1)[0].decode()
        if " 101 " not in status:
            raise OSError(f"the endpoint refused the connection: {status}")
        self.next = 0
        self.events = []

    def receive_exactly(self, count):
        while len(self.buffer) < count:
            chunk = self.socket.recv(65536)
            if not chunk:
                raise OSError("the endpoint closed the connection")
            self.buffer += chunk
        data, self.buffer = self.buffer[:count], self.buffer[count:]
        return data

    def send_text(self, text):
        payload = text.encode()
        mask = os.urandom(4)
        header = bytes([0x81])
        if len(payload) < 126:
            header += bytes([0x80 | len(payload)])
        elif len(payload) < 1 << 16:
            header += bytes([0x80 | 126]) + struct.pack(">H", len(payload))
        else:
            header += bytes([0x80 | 127]) + struct.pack(">Q", len(payload))
        masked = bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload))
        self.socket.sendall(header + mask + masked)

    def receive_text(self):
        message = b""
        while True:
            first, second = self.receive_exactly(2)
            length = second & 0x7F
            if length == 126:
                (length,) = struct.unpack(">H", self.receive_exactly(2))
            elif length == 127:
                (length,) = struct.unpack(">Q", self.receive_exactly(8))
            payload = self.receive_exactly(length)
            opcode = first & 0x0F
            if opcode == 0x8:
                reason = payload[2:].decode(errors="replace")
                raise OSError(f"the endpoint closed the connection: {reason}")
            if opcode in (0x9, 0xA):
                continue
            message += payload
            if first & 0x80:
                return json.loads(message)

    def call(self, method, params=None, session=None):
        self.next += 1
        command = {"id": self.next, "method": method, "params": params or {}}
        if session:
            command["sessionId"] = session
        self.send_text(json.dumps(command))
        while True:
            message = self.receive_text()
            if message.get("id") == self.next:
                return message
            self.events.append(message)


def dialog(connection, session, out):
    """Opens a confirm() dialog in the page and answers it, as an agent would."""
    result = {"enabled": "error" not in connection.call("Page.enable", {}, session)}
    connection.call(
        "Runtime.evaluate",
        {"expression": "setTimeout(() => { window.answer = confirm('Agent dialog'); }); 1"},
        session,
    )
    opening = None
    connection.socket.settimeout(5)
    try:
        while opening is None:
            event = connection.receive_text()
            if event.get("method") == "Page.javascriptDialogOpening":
                opening = event["params"]
            else:
                connection.events.append(event)
    except OSError as error:
        result["opening_error"] = str(error)
    result["opening"] = opening and {key: opening.get(key) for key in ("type", "message")}
    # While a dialog is open, the page's script waits for it, so this is
    # answered only once the dialog is.
    connection.socket.settimeout(3)
    try:
        connection.call("Runtime.evaluate", {"expression": "1"}, session)
        result["page_answered_while_open"] = True
    except OSError:
        result["page_answered_while_open"] = False
    hold = float(os.environ.get("DIALOG_HOLD", "0"))
    if hold:
        open(f"{out}.dialog", "w").close()
        time.sleep(hold)
    connection.socket.settimeout(10)
    handled = connection.call("Page.handleJavaScriptDialog", {"accept": True}, session)
    result["handled"] = handled.get("error", {}).get("message", "handled")
    if hold:
        os.remove(f"{out}.dialog")
    answer = connection.call(
        "Runtime.evaluate", {"expression": "String(window.answer)", "returnByValue": True}, session
    )
    result["answer"] = answer.get("result", {}).get("result", {}).get("value")
    return result


def main():
    out, url, text, *foreign = sys.argv[1:]
    record = {}
    connection = Connection(os.environ["BU_CDP_WS"])
    record["version"] = connection.call("Browser.getVersion").get("result", {}).get("product")
    targets = connection.call("Target.getTargets")["result"]["targetInfos"]
    record["targets"] = [
        {"targetId": target["targetId"], "type": target["type"], "url": target["url"]}
        for target in targets
    ]
    if url != "-":
        created = connection.call("Target.createTarget", {"url": url})
        record["created"] = created.get("result") or created.get("error")
        target = created["result"]["targetId"]
        attached = connection.call("Target.attachToTarget", {"targetId": target, "flatten": True})
        session = attached["result"]["sessionId"]
        for _ in range(100):
            state = connection.call(
                "Runtime.evaluate",
                {"expression": "document.readyState", "returnByValue": True},
                session,
            )
            if state.get("result", {}).get("result", {}).get("value") == "complete":
                break
            time.sleep(0.1)
        connection.call(
            "Runtime.evaluate",
            {"expression": "document.querySelector('input').focus()"},
            session,
        )
        connection.call("Input.insertText", {"text": text}, session)
        typed = connection.call(
            "Runtime.evaluate",
            {
                "expression": "document.querySelector('input').value",
                "returnByValue": True,
            },
            session,
        )
        record["typed"] = typed["result"]["result"].get("value")
        record["location"] = connection.call(
            "Runtime.evaluate",
            {"expression": "location.pathname", "returnByValue": True},
            session,
        )["result"]["result"].get("value")
        shot = connection.call("Page.captureScreenshot", {"format": "png"}, session)
        with open(f"{out}.png", "wb") as image:
            image.write(base64.b64decode(shot["result"]["data"]))
        record["dialog"] = dialog(connection, session, out)
        record["clipboard"] = connection.call(
            "Input.dispatchKeyEvent",
            {"type": "keyDown", "key": "c", "commands": ["copy"]},
            session,
        ).get("error", {}).get("message")
    record["foreign"] = {
        target: connection.call("Target.attachToTarget", {"targetId": target, "flatten": True})
        .get("error", {})
        .get("message", "ATTACHED")
        for target in foreign
    }
    record["leaked_events"] = [
        event
        for event in connection.events
        if event.get("params", {}).get("targetInfo", {}).get("targetId") in foreign
    ]
    with open(f"{out}.json", "w") as output:
        json.dump(record, output, indent=2)
        output.write("\n")


if __name__ == "__main__":
    main()
