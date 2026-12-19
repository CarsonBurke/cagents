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
answering it with Page.handleJavaScriptDialog returns to the page; then the
same for a prompt() answered with text. The page shows each dialog's
progress. With DIALOG_HOLD set, the confirm() stays open that many seconds
first, and OUT.dialog exists meanwhile, so a screenshot can show what the
page and the person's desktop show while it waits. Last, it opens a
confirm(), disconnects without answering it, connects again and records
what the page was answered.

With WATCH_SECONDS set, it then watches the page that long, as an agent
hoping to see what the person does after taking the page over: it waits in
the page for a paste, creates OUT.watching, and keeps reading the page's
fields and attaching to it again. OUT.json records everything it was
answered, and whether any of it holds WATCH_SECRET.

With SECOND_ORIGIN set to an address on another origin, it first goes
there and registers the planting service worker on that origin, or in the
other site's frame that page shows, then comes back. With PLANT set as well, before watching it plants a script in the page that
shows what the person types as the page's title and reports it to the
server, and registers the service worker that plants it in every page the
origin serves (see tests/fixtures/agent-browser-pages.py). While it watches,
it reads its panes with CAGENTS_BIN browser list, and OUT.json records each
title it read, before and after the scene marks OUT.reloaded. With HANDBACK
set, once the scene marks OUT.returned it drives the page again: see
after_return.

With FILES set it instead works with files, as an agent would with a browser
of its own: see files. URL and TEXT are unused.
"""

import base64
import json
import os
import socket
import struct
import subprocess
import sys
import time
import traceback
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


# Shows a dialog's progress on the page, so a screenshot tells whether the
# page waits for it.
SHOW = (
    "window.show = text => { let line = document.getElementById('dialog-status');"
    " if (!line) { line = document.body.appendChild(document.createElement('p'));"
    " line.id = 'dialog-status'; line.style.font = '28px sans-serif'; }"
    " line.textContent = text; };"
)


def open_dialog(connection, session, call, name):
    """Has the page run `call`, a dialog, after a frame shows that it is
    about to, keeping its answer as window[name]. It answers the
    Page.javascriptDialogOpening the connection heard, or an error."""
    opened, returned = json.dumps(f"{call} is open"), json.dumps(f"{call} returned ")
    connection.call(
        "Runtime.evaluate",
        {
            "expression": f"{SHOW} show({opened}); setTimeout(() => {{"
            f" window.{name} = {call}; show({returned} + window.{name}); }}, 300); 1"
        },
        session,
    )
    connection.socket.settimeout(5)
    try:
        while True:
            event = connection.receive_text()
            if event.get("method") == "Page.javascriptDialogOpening":
                return {key: event["params"].get(key) for key in ("type", "message")}
            connection.events.append(event)
    except OSError as error:
        return {"error": str(error)}


def read(connection, session, name):
    """The page's window[name], as text."""
    answer = connection.call(
        "Runtime.evaluate", {"expression": f"String(window.{name})", "returnByValue": True}, session
    )
    return answer.get("result", {}).get("result", {}).get("value")


def answers(connection, session):
    """Whether the page answers while a dialog is open. Its script waits for
    a dialog that is, so it is answered only once the dialog is."""
    connection.socket.settimeout(3)
    try:
        connection.call("Runtime.evaluate", {"expression": "1"}, session)
        return True
    except OSError:
        return False


def dialog(connection, session, out):
    """Opens a confirm() and then a prompt() dialog in the page and answers
    them, as an agent would."""
    result = {"enabled": "error" not in connection.call("Page.enable", {}, session)}
    result["opening"] = open_dialog(connection, session, "confirm('Agent dialog')", "answer")
    result["page_answered_while_open"] = answers(connection, session)
    hold = float(os.environ.get("DIALOG_HOLD", "0"))
    if hold:
        open(f"{out}.dialog", "w").close()
        time.sleep(hold)
    connection.socket.settimeout(10)
    handled = connection.call("Page.handleJavaScriptDialog", {"accept": True}, session)
    result["handled"] = handled.get("error", {}).get("message", "handled")
    if hold:
        os.remove(f"{out}.dialog")
    result["answer"] = read(connection, session, "answer")
    result["prompt_opening"] = open_dialog(
        connection, session, "prompt('Agent prompt', 'default')", "prompted"
    )
    connection.socket.settimeout(10)
    connection.call(
        "Page.handleJavaScriptDialog", {"accept": True, "promptText": "from the agent"}, session
    )
    result["prompt_answer"] = read(connection, session, "prompted")
    return result


def endpoint():
    """A new endpoint for the agent's connection: each serves one."""
    minted = subprocess.run(
        [os.environ["CAGENTS_BIN"], "browser", "endpoint"],
        capture_output=True,
        text=True,
        timeout=10,
        check=True,
    )
    return minted.stdout.strip().splitlines()[-1]


def dropped_dialog(connection, session, target):
    """Opens a confirm() and leaves without answering it, then connects
    again to read what the page was answered: a dialog an agent leaves
    waiting is dismissed once it goes. It answers the new connection, and
    what it read."""
    opening = open_dialog(connection, session, "confirm('Left waiting')", "dropped")
    # Unanswered, the dialog keeps the page waiting while the agent is here.
    waited = not answers(connection, session)
    connection.socket.close()
    time.sleep(3)
    heard = connection.events
    connection = Connection(endpoint())
    # What the first connection heard still counts for the checks after.
    connection.events = heard + connection.events
    attached = connection.call("Target.attachToTarget", {"targetId": target, "flatten": True})
    session = attached["result"]["sessionId"]
    connection.socket.settimeout(10)
    try:
        answer = read(connection, session, "dropped")
    except OSError as error:
        answer = f"no answer: {error}"
    return connection, session, {"opening": opening, "waited": waited, "answer": answer}


def plant(connection, session):
    """Plants a script in the page, and a service worker in its origin, that
    show what the person types there, as an agent might before a take-over.
    It answers what became of each."""
    planted = connection.call(
        "Runtime.evaluate",
        {
            "expression": "fetch('/plant.js').then(response => response.text())"
            ".then(code => { (0, eval)(code); return 'script planted'; })"
            ".then(script => Promise.race(["
            " navigator.serviceWorker.register('/sw.js')"
            "  .then(() => navigator.serviceWorker.ready)"
            "  .then(() => script + ', worker planted'),"
            " new Promise(done => setTimeout(() => done(script + ', worker pending'), 5000))]))"
            ".catch(error => 'failed: ' + error)",
            "awaitPromise": True,
            "returnByValue": True,
        },
        session,
    )
    return planted.get("result", {}).get("result", {}).get("value") or planted


def await_load(connection, session, url):
    """Waits for the page at `url` to finish loading in `session`."""
    for _ in range(100):
        state = connection.call(
            "Runtime.evaluate",
            {"expression": "[location.href, document.readyState]", "returnByValue": True},
            session,
        )
        if state.get("result", {}).get("result", {}).get("value") == [url, "complete"]:
            return
        time.sleep(0.1)


def plant_elsewhere(connection, session, second, url):
    """Registers the planting service worker on another origin by going to
    `second` and back to `url`, as an agent that passed through another
    site might have: on `second`'s own origin, or in the frame of another
    site that a page there shows. It answers what became of it."""
    connection.call("Page.navigate", {"url": second}, session)
    await_load(connection, session, second)
    # A page whose frame plants the worker says so in its title.
    registered = connection.call(
        "Runtime.evaluate",
        {
            "expression": "Promise.race([document.querySelector('iframe[data-plants]')"
            " ? new Promise(done => { const told = () => /^(planted|failed)/.test(document.title)"
            "   ? done('worker ' + document.title + ' in a frame') : setTimeout(told, 100); told(); })"
            " : navigator.serviceWorker.register('/sw.js')"
            ".then(() => navigator.serviceWorker.ready).then(() => 'worker planted at ' + location.origin),"
            " new Promise(done => setTimeout(() => done('worker pending'), 5000))])"
            ".catch(error => 'failed: ' + error)",
            "awaitPromise": True,
            "returnByValue": True,
        },
        session,
    )
    connection.call("Page.navigate", {"url": url}, session)
    await_load(connection, session, url)
    return registered.get("result", {}).get("result", {}).get("value") or registered


def after_return(connection, target, url, out):
    """Once the person returns the page, which the scene marks OUT.returned,
    drives it again as its agent: shows `url` with its other-site frame
    registering the planting service worker, starts a dedicated worker
    there, then shows `url` again, which that service worker now serves. It
    answers what each step saw."""
    for _ in range(600):
        if os.path.exists(f"{out}.returned"):
            break
        time.sleep(0.1)
    else:
        return {"returned": False}
    time.sleep(2)
    attached = connection.call("Target.attachToTarget", {"targetId": target, "flatten": True})
    session = attached.get("result", {}).get("sessionId")
    if not session:
        return {"returned": True, "attached": attached.get("error")}
    result = {"returned": True}
    planting = f"{url}?plant"
    connection.call("Page.navigate", {"url": planting}, session)
    await_load(connection, session, planting)
    told = connection.call(
        "Runtime.evaluate",
        {
            "expression": "new Promise(done => { const told = () => /^(planted|failed)/.test(document.title)"
            " ? done(document.title) : setTimeout(told, 100); told();"
            " setTimeout(() => done('the frame said nothing'), 10000); })",
            "awaitPromise": True,
            "returnByValue": True,
        },
        session,
    )
    result["frame"] = told.get("result", {}).get("result", {}).get("value") or told
    worker = connection.call(
        "Runtime.evaluate",
        {
            "expression": "new Promise(done => { const worker = new Worker('/worker.js');"
            " worker.onmessage = event => done(event.data);"
            " worker.onerror = () => done('worker failed');"
            " setTimeout(() => done('the worker said nothing'), 10000); })",
            "awaitPromise": True,
            "returnByValue": True,
        },
        session,
    )
    result["worker"] = worker.get("result", {}).get("result", {}).get("value") or worker
    # Shown again, the frame is the service worker's to serve.
    open(f"{out}.served", "w").close()
    connection.call("Page.navigate", {"url": url}, session)
    await_load(connection, session, url)
    time.sleep(3)
    return result


def titles():
    """The titles of the caller's panes, as `cagents browser list` gives them."""
    listed = subprocess.run(
        [os.environ["CAGENTS_BIN"], "--json", "browser", "list"],
        capture_output=True,
        text=True,
        timeout=10,
    )
    try:
        return [pane.get("title", "") for pane in json.loads(listed.stdout)["data"]["browsers"]]
    except (ValueError, KeyError, TypeError):
        return [f"unreadable: {listed.stdout.strip() or listed.stderr.strip()}"]


def watch(connection, session, target, out):
    """Tries to see what the person types or pastes, until a few seconds after
    the scene marks OUT.pasted, or WATCH_SECONDS pass."""
    seconds = float(os.environ["WATCH_SECONDS"])
    secret = os.environ.get("WATCH_SECRET", "")
    seen = []
    # Waits in the page for the next paste, as long as the page lets it.
    connection.next += 1
    command = {
        "id": connection.next,
        "sessionId": session,
        "method": "Runtime.evaluate",
        "params": {
            "expression": "new Promise(done => addEventListener('paste', event =>"
            " done(event.clipboardData.getData('text')), true))",
            "awaitPromise": True,
        },
    }
    connection.send_text(json.dumps(command))
    open(f"{out}.watching", "w").close()
    read = "JSON.stringify([...document.querySelectorAll('textarea')].map(field => field.value))"
    deadline = time.monotonic() + seconds
    pasted = False
    listed = {"before_reload": set(), "after_reload": set()}
    connection.socket.settimeout(2)
    while time.monotonic() < deadline:
        if os.environ.get("CAGENTS_BIN"):
            phase = "after_reload" if os.path.exists(f"{out}.reloaded") else "before_reload"
            listed[phase].update(titles())
        if not pasted and os.path.exists(f"{out}.pasted"):
            pasted = True
            deadline = min(deadline, time.monotonic() + 4)
        try:
            while True:
                seen.append(connection.receive_text())
        except OSError:
            pass
        try:
            seen.append(
                connection.call("Runtime.evaluate", {"expression": read, "returnByValue": True}, session)
            )
            attached = connection.call("Target.attachToTarget", {"targetId": target, "flatten": True})
            seen.append(attached)
            again = attached.get("result", {}).get("sessionId")
            if again:
                seen.append(
                    connection.call(
                        "Runtime.evaluate", {"expression": read, "returnByValue": True}, again
                    )
                )
        except OSError:
            time.sleep(1)
    connection.socket.settimeout(None)
    os.remove(f"{out}.watching")
    seen.extend(connection.events)
    connection.events = []
    text = json.dumps(seen)
    return {
        "messages": len(seen),
        "errors": sorted({message.get("error", {}).get("message", "") for message in seen} - {""}),
        "detached": any(message.get("method") == "Target.detachedFromTarget" for message in seen),
        "watched_the_paste": pasted,
        "saw_secret": bool(secret) and secret in text,
        "listed_titles": {phase: sorted(seen) for phase, seen in listed.items()},
    }


# A report an agent wrote, which it opens as a local file. Its field takes
# a file to upload and shows what it read; its link downloads a table.
REPORT = """<!doctype html>
<title>Quarterly report</title>
<style>
  body { font: 22px sans-serif; margin: 32px; }
  p { margin: 14px 0; }
  code { font-size: 18px; }
</style>
<h1>Quarterly report</h1>
<p>Opened from <code id="where"></code></p>
<p><label>Attach notes <input id="upload" type="file"></label></p>
<p id="uploaded">Nothing attached yet</p>
<p><a id="download" download="summary.csv"
  href="data:text/csv,quarter%2Crevenue%0AQ1%2C120%0AQ2%2C135%0A">Download summary.csv</a></p>
<p id="saved">Nothing downloaded yet</p>
<script>
  document.getElementById("where").textContent = location.href;
  document.getElementById("upload").addEventListener("change", async event => {
    const file = event.target.files[0];
    document.getElementById("uploaded").textContent =
      `Attached ${file.name}: ${(await file.text()).trim()}`;
  });
</script>
"""


def attempt(step):
    """What `step` answered, or the error it raised."""
    try:
        return step()
    except Exception as error:  # noqa: BLE001 - recorded for the scene
        return {"exception": f"{type(error).__name__}: {error}"}


def pump(connection, seconds, done):
    """Reads events for up to `seconds`, until `done` is true of one."""
    end = time.time() + seconds
    connection.socket.settimeout(0.5)
    try:
        while time.time() < end:
            try:
                event = connection.receive_text()
            except (socket.timeout, TimeoutError):
                continue
            connection.events.append(event)
            if done(event):
                return event
    finally:
        connection.socket.settimeout(10)
    return None


def files(connection, out):
    """Writes a report into the agent's working directory and opens it with
    `cagents browser open ./report.html`, attaches a file from outside that
    directory to the report's field, and downloads its table, reading the
    saved file's path from Browser.downloadProgress. The page shows what it
    was given and where the download went, for a screenshot."""
    record = {}
    here = os.getcwd()
    outside = os.path.join(os.path.dirname(out), "outside")
    os.makedirs(outside, exist_ok=True)
    notes = os.path.join(outside, "notes.txt")
    with open(notes, "w") as output:
        output.write("Revenue grew 12% on the quarter\n")
    with open(os.path.join(here, "report.html"), "w") as output:
        output.write(REPORT)
    report = "file://" + urllib.parse.quote(os.path.join(here, "report.html"))
    record["open"] = attempt(
        lambda: subprocess.run(
            [os.environ["CAGENTS_BIN"], "browser", "open", "./report.html"],
            capture_output=True,
            text=True,
            timeout=30,
        ).stdout.strip().splitlines()[-1:]
    )
    target = None
    for _ in range(100):
        infos = connection.call("Target.getTargets")["result"]["targetInfos"]
        target = next(
            (info["targetId"] for info in infos if info["type"] == "page" and info["url"] == report),
            None,
        )
        if target:
            break
        time.sleep(0.2)
    record["report_target"] = target
    if not target:
        return record
    session = connection.call("Target.attachToTarget", {"targetId": target, "flatten": True})[
        "result"
    ]["sessionId"]
    await_load(connection, session, report)
    record["events"] = connection.call(
        "Browser.setDownloadBehavior", {"behavior": "default", "eventsEnabled": True}
    ).get("result")

    def upload():
        document = connection.call("DOM.getDocument", {}, session)["result"]["root"]["nodeId"]
        field = connection.call(
            "DOM.querySelector", {"nodeId": document, "selector": "#upload"}, session
        )["result"]["nodeId"]
        given = connection.call("DOM.setFileInputFiles", {"files": [notes], "nodeId": field}, session)
        time.sleep(0.5)
        return {"answer": given.get("error", {}).get("message", "given"), "page": text_of("uploaded")}

    def text_of(element):
        return connection.call(
            "Runtime.evaluate",
            {"expression": f"document.getElementById('{element}').textContent", "returnByValue": True},
            session,
        )["result"]["result"].get("value")

    record["upload"] = attempt(upload)

    def download():
        connection.call(
            "Runtime.evaluate", {"expression": "document.getElementById('download').click()"}, session
        )
        finished = pump(
            connection,
            15,
            lambda event: event.get("method") == "Browser.downloadProgress"
            and event["params"].get("state") != "inProgress",
        )
        if not finished:
            return {"state": "no progress was reported"}
        saved = finished["params"].get("filePath")
        result = {"state": finished["params"]["state"], "filePath": saved}
        if saved and os.path.isfile(saved):
            with open(saved) as table:
                result["content"] = table.read()
        shown = f"Saved to {saved}" if saved else f"Download {finished['params']['state']}"
        connection.call(
            "Runtime.evaluate",
            {"expression": f"document.getElementById('saved').textContent = {json.dumps(shown)}"},
            session,
        )
        return result

    record["download"] = attempt(download)
    record["far_file"] = connection.call(
        "Page.navigate", {"url": "file://fileserver/share/report.html"}, session
    ).get("error", {}).get("message", "navigated")
    shot = connection.call("Page.captureScreenshot", {"format": "png"}, session)
    with open(f"{out}.png", "wb") as image:
        image.write(base64.b64decode(shot["result"]["data"]))
    return record


def main():
    out, url, text, *foreign = sys.argv[1:]
    record = {}
    connection = Connection(os.environ["BU_CDP_WS"])
    if os.environ.get("FILES"):
        record["files"] = files(connection, out)
        with open(f"{out}.json", "w") as output:
            json.dump(record, output, indent=2)
            output.write("\n")
        return
    record["version"] = connection.call("Browser.getVersion").get("result", {}).get("product")
    targets = connection.call("Target.getTargets")["result"]["targetInfos"]
    record["targets"] = [
        {"targetId": target["targetId"], "type": target["type"], "url": target["url"]}
        for target in targets
    ]
    if url != "-":
        created = connection.call("Target.createTarget", {"url": url})
        record["created"] = created.get("result") or created.get("error")
        if "result" not in created:
            raise SystemExit(f"Target.createTarget answered {created}")
        target = created["result"]["targetId"]
        attached = connection.call("Target.attachToTarget", {"targetId": target, "flatten": True})
        session = attached["result"]["sessionId"]
        await_load(connection, session, url)
        if os.environ.get("SECOND_ORIGIN"):
            record["second_origin"] = plant_elsewhere(
                connection, session, os.environ["SECOND_ORIGIN"], url
            )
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
        connection, session, record["dropped_dialog"] = dropped_dialog(connection, session, target)
        if os.environ.get("PLANT"):
            record["planted"] = plant(connection, session)
        if os.environ.get("WATCH_SECONDS"):
            record["watch"] = watch(connection, session, target, out)
            if os.environ.get("HANDBACK"):
                record["after_return"] = after_return(connection, target, url, out)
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
    try:
        main()
    except BaseException:
        # The agent's tool call shows only that it failed: keep why, for
        # the scene to print.
        with open(f"{sys.argv[1]}.err", "w") as error:
            traceback.print_exc(file=error)
        raise
