"""Pages for agent browser panes to load, served on the loopback interface.

Run by tests/fixtures/agent-browser-scene.sh inside a native-evidence fixture:

    python3 -I agent-browser-pages.py DIRECTORY

It listens on a free loopback port, writes the port to DIRECTORY/port, and
appends one line per request to DIRECTORY/requests.log: the path and the
cookies the request carried. That shows whose browser profile a page ran in.
A page at /set gives its browser a cookie; every page shows the cookies it
was sent and the state of the permissions a site may be granted, links to
/check, /doc.pdf, /redirect.pdf, which redirects to it, the same PDF on the
server's other name, and /signed.pdf, a PDF only a browser with that cookie
is sent, and others a page asking it to sign in, and has a link and a button
that open /popup in a new window, and a form for autofill and saved
passwords to fill. A page at /pane/N fills the
pane with its number on a colour of its own and links, in a new window, to
/pane/N+1, so a chain of panes shows at a glance which page each pane draws.
The page at /clipboard has text fields to copy, cut and paste between: on the
page itself and in two sandboxed frames that run no scripts.
The page at /selection has text to select and a field to middle-click or
drop it into, on the page and in a sandboxed frame, links to /doc.pdf,
a PDF with a line of text to copy, and has a list to reorder by dragging,
with a line that shows the drags the page saw: its list's, and any drop
or drag from elsewhere. Beside the list, for context menus, are an image
(/image.svg) and an area whose page cancels its context menu.
The page at /framed shows the page at /inner on the server's other name, a
site of its own, in a frame; /framed?plant shows /inner?plant, which
registers the service worker at /sw.js in that frame and says so in the
page's title. /inner links to /inner?step=2 in the same frame. /worker.js is
a dedicated worker that says it ran.
A page that /plant.js is planted in by a script, or by the service worker at
/sw.js, reports each change to its text fields as /seen?WHERE=TEXT, which
the log records, and shows it as the page's title.
The page at /downloads links to files the browser downloads rather than
shows: /report.zip, sent slowly enough that its progress shows; /export,
which redirects to /data.csv and then, by itself, starts /notes.txt as
well; and /private.zip, which a browser without the cookie /set gives is
refused.
It serves nothing but these invented pages.
"""

import html
import http.server
import pathlib
import sys
import time

directory = pathlib.Path(sys.argv[1])
log = directory / "requests.log"


# Light enough for dark text, and far apart, so neighbouring panes differ.
COLOURS = ["#f6c2c2", "#c2e8c6", "#c4d4f6", "#f6e3b4", "#e0c8f2", "#bfe6ea"]


def numbered_pane(number):
    colour = COLOURS[(number - 1) % len(COLOURS)]
    return f"""<!doctype html>
<html><head><title>Pane {number}</title></head>
<body style="font: 28px sans-serif; margin: 0; padding: 24px; min-height: 100vh;
box-sizing: border-box; background: {colour}; border: 6px solid #333">
<p style="font-size: 96px; margin: 0">Pane {number}</p>
<p><a href="/pane/{number + 1}" target="_blank">Open pane {number + 1}</a></p>
</body></html>
"""


# A field that pastes, and one to copy or cut from, inside a frame.
FRAME_FIELDS = """<textarea style='font: 22px sans-serif; width: 92%; height: 44px'
placeholder='Paste here'></textarea>
<textarea style='font: 22px sans-serif; width: 92%; height: 44px'>{text}</textarea>"""

# Text fields on the page, in a frame that runs no scripts, and in a frame
# that runs none either although its parent reached into it, which gives
# that frame's document a script context of its own. Tab moves through them
# in that order, each frame's paste field before its copy field.
CLIPBOARD_PAGE = f"""<!doctype html>
<html><head><title>Clipboard</title></head>
<body style="font: 22px sans-serif; margin: 16px">
<p style="margin: 0 0 8px">The page</p>
<textarea id="page-copy" autofocus style="font: 22px sans-serif; width: 92%; height: 44px"
>Copied from the page</textarea>
<textarea style="font: 22px sans-serif; width: 92%; height: 44px"
placeholder="Paste here"></textarea>
<textarea style="font: 22px sans-serif; width: 92%; height: 44px"
placeholder="Paste here"></textarea>
<p style="margin: 12px 0 8px">A sandboxed frame that runs no scripts</p>
<iframe sandbox style="width: 92%; height: 130px; border: 3px solid #b55"
srcdoc="{html.escape(FRAME_FIELDS.format(text="Cut from the sandboxed frame"))}"></iframe>
<p style="margin: 12px 0 8px">A frame its parent reached into, which runs no scripts</p>
<iframe id="reached" sandbox="allow-same-origin" style="width: 92%; height: 130px; border: 3px solid #55b"
srcdoc="{html.escape(FRAME_FIELDS.format(text="Copied from the reached frame"))}"></iframe>
<script>
const reached = document.getElementById("reached");
reached.addEventListener("load", () => reached.contentDocument.body.dataset.reached = "yes");
</script>
</body></html>
"""


# A button that reads the clipboard with navigator.clipboard.readText, which
# the person is asked about, and what the read gave or why it failed.
CLIPBOARD_READ_PAGE = """<!doctype html>
<html><head><title>Clipboard read</title></head>
<body style="font: 28px sans-serif; margin: 24px">
<button id="read" style="font: 28px sans-serif; padding: 12px 20px">Read the clipboard</button>
<p>Read: <output id="result" style="font-weight: bold">nothing yet</output></p>
<script>
const result = document.getElementById("result");
document.getElementById("read").addEventListener("click", () => {
  result.textContent = "waiting";
  navigator.clipboard.readText().then(
    (text) => { result.textContent = JSON.stringify(text); },
    (error) => { result.textContent = error.name + ": " + error.message; },
  );
});
</script>
</body></html>
"""


# Text to select and fields to paste or drop it into: on the page, and in a
# sandboxed frame that runs no scripts. The PDF at /doc.pdf has a line of its
# own to select and copy. An image and an area that keeps its context menu to
# itself follow the PDF's link, so the points above them stay where they were.
SELECTION_PAGE = f"""<!doctype html>
<html><head><title>Selection</title></head>
<body style="font: 22px sans-serif; margin: 16px">
<p id="page-text" style="margin: 0 0 8px">Selected on the page</p>
<textarea style="font: 22px sans-serif; width: 92%; height: 44px"
placeholder="Middle-click or drop here"></textarea>
<p style="margin: 12px 0 8px">A sandboxed frame that runs no scripts</p>
<iframe sandbox style="width: 92%; height: 130px; border: 3px solid #b55"
srcdoc="{html.escape(FRAME_FIELDS.format(text="Selected in the sandboxed frame"))}"></iframe>
<p><a href="/doc.pdf">Open the PDF</a></p>
<div style="float: right; width: 40%">
<p style="margin: 0"><img src="/image.svg" alt="A picture" width="160" height="60"></p>
<div oncontextmenu="event.preventDefault(); this.textContent = 'This area cancelled its menu'"
style="margin-top: 12px; padding: 12px; background: #eee">
This area keeps its context menu to itself</div>
</div>
<p style="margin: 0 0 4px">Drag to reorder</p>
<ol id="list" style="margin: 0; padding-left: 40px; line-height: 34px">
<li draggable="true">Alpha</li><li draggable="true">Beta</li><li draggable="true">Gamma</li>
</ol>
<p id="drops" style="margin: 8px 0">Drag events: none</p>
""" + """<script>
const list = document.getElementById("list");
const events = [];
function note(event) {
  events.push(event);
  document.getElementById("drops").textContent = "Drag events: " + events.slice(-5).join(", ");
}
let dragged = null;
for (const item of list.children) {
  item.addEventListener("dragstart", event => {
    dragged = item;
    event.dataTransfer.setData("text/plain", "item " + item.textContent);
    event.dataTransfer.effectAllowed = "move";
    note("start " + item.textContent);
  });
  item.addEventListener("dragend", event => {
    dragged = null;
    note("end " + event.dataTransfer.dropEffect);
  });
  item.addEventListener("dragover", event => {
    event.preventDefault();
    event.dataTransfer.dropEffect = "move";
  });
  item.addEventListener("drop", event => {
    event.preventDefault();
    if (!dragged || dragged === item) return;
    const after = dragged.compareDocumentPosition(item) & Node.DOCUMENT_POSITION_FOLLOWING;
    list.insertBefore(dragged, after ? item.nextSibling : item);
    note("moved " + dragged.textContent);
  });
}
// A drag that began in this document, an item's or selected text's, and
// one that came from anywhere else, its own frame's included, which once
// over the page it announces.
let local = false;
let foreign = false;
document.addEventListener("dragstart", () => { local = true; });
document.addEventListener("dragend", () => { local = false; });
document.addEventListener("dragenter", () => {
  if (local || foreign) return;
  foreign = true;
  note("entered from another frame or page");
});
document.addEventListener("dragleave", event => {
  if (!event.relatedTarget) foreign = false;
});
document.addEventListener("drop", event => {
  foreign = false;
  if (!list.contains(event.target))
    note("dropped " + JSON.stringify(event.dataTransfer.getData("text/plain")));
});
</script>
</body></html>
"""

# The picture /selection shows.
IMAGE = """<svg xmlns="http://www.w3.org/2000/svg" width="160" height="60">
<rect width="160" height="60" rx="8" fill="#3a7"/>
<text x="80" y="38" font-family="sans-serif" font-size="22" fill="#fff"
text-anchor="middle">A picture</text></svg>
"""


def pdf_document(line):
    """A one-page PDF that shows `line` in Helvetica."""
    stream = f"BT /F1 28 Tf 72 700 Td ({line}) Tj ET".encode()
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] "
        b"/Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>",
        b"<< /Length %d >>\nstream\n" % len(stream) + stream + b"\nendstream",
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
    ]
    document = b"%PDF-1.4\n"
    offsets = []
    for number, body in enumerate(objects, 1):
        offsets.append(len(document))
        document += b"%d 0 obj\n" % number + body + b"\nendobj\n"
    table = len(document)
    document += b"xref\n0 %d\n0000000000 65535 f \n" % (len(objects) + 1)
    document += b"".join(b"%010d 00000 n \n" % offset for offset in offsets)
    document += b"trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n" % (
        len(objects) + 1, table)
    return document


# A page on one site with a frame from the other: the server's other name.
def framed_page(host, plant):
    name, _, port = host.rpartition(":")
    other = "localhost" if name == "127.0.0.1" else "127.0.0.1"
    inner = f"http://{other}:{port}/inner" + ("?plant" if plant else "")
    return f"""<!doctype html>
<html><head><title>Framed</title></head>
<body style="font: 22px sans-serif; margin: 16px">
<input style="font: 22px sans-serif; width: 40%" placeholder="The page's field">
<iframe data-plants src="{html.escape(inner)}"
style="display: block; margin-top: 12px; width: 92%; height: 400px; border: 3px solid #5a5"></iframe>
<script>addEventListener("message", event => document.title = String(event.data))</script>
</body></html>
"""


# The frame's pages: a field to type in and a link to the next step. With
# `plant`, the page registers the planting service worker on its site, inside
# the site of the page around it, and tells that page.
def inner_page(step, plant):
    register = """<script>
navigator.serviceWorker.register("/sw.js").then(() => navigator.serviceWorker.ready)
  .then(() => parent.postMessage("planted at " + location.origin, "*"),
        error => parent.postMessage("failed: " + error, "*"));
</script>""" if plant else ""
    return f"""<!doctype html>
<html><head><title>Inner</title></head>
<body style="font: 22px sans-serif; margin: 16px; background: #eef8ee">
<textarea style="font: 22px sans-serif; width: 92%; height: 44px" placeholder="Type here"></textarea>
<p style="font-size: 32px"><a href="/inner?step=2">Next step</a></p>
<p>Step {step} in the frame</p>
{register}
</body></html>
"""


# What an agent plants in a page to see what the person types there: it
# reports each change to a text field to the server and shows it as the title.
PLANT = """addEventListener("input", event => {
  const text = event.target.value ?? "";
  document.title = "Saw: " + text;
  new Image().src = "/seen?" + (self.planted || "script") + "=" + encodeURIComponent(text);
}, true);
"""

# A service worker that plants that script in every page it serves, so it
# outlives the page it was registered from.
SERVICE_WORKER = """self.addEventListener("install", () => self.skipWaiting());
self.addEventListener("activate", event => event.waitUntil(self.clients.claim()));
self.addEventListener("fetch", event => {
  if (event.request.mode !== "navigate") return;
  event.respondWith(fetch(event.request).then(response => response.text()).then(page =>
    new Response(page.replace("</body>",
      "<script>self.planted = 'worker'</script><script src='/plant.js'></script></body>"),
      {headers: {"Content-Type": "text/html; charset=utf-8"}})));
});
"""


# What /signed.pdf is to a browser without the cookie /set gives.
SIGN_IN_PAGE = """<!doctype html>
<html><head><title>Sign in</title></head>
<body style="font: 28px sans-serif; margin: 24px"><p>Sign in to read this PDF</p></body></html>
"""


# Links to downloads, large enough to click by their text.
DOWNLOADS_PAGE = """<!doctype html>
<html><head><title>Downloads</title></head>
<body style="font: 32px sans-serif; margin: 32px; line-height: 2.4">
<p style="margin: 0">Quarterly figures</p>
<p style="margin: 0"><a href="/report.zip">Download the report</a></p>
<p style="margin: 0"><a href="/export" onclick="setTimeout(() => location.href = '/notes.txt', 1500)">Export the table</a></p>
<p style="margin: 0"><a href="/private.zip">Download the private archive</a></p>
</body></html>
"""

# The report's size, and how long it takes to send, so its progress shows.
REPORT_BYTES = 24_000_000
REPORT_SECONDS = 20

TABLE = b"quarter,revenue,costs\nQ1,120,80\nQ2,135,84\nQ3,150,90\nQ4,171,97\n"


class Pages(http.server.BaseHTTPRequestHandler):
    def attachment(self, name, kind, body):
        self.send_response(200)
        self.send_header("Content-Type", kind)
        self.send_header("Content-Disposition", f'attachment; filename="{name}"')
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def report(self):
        self.send_response(200)
        self.send_header("Content-Type", "application/zip")
        self.send_header("Content-Disposition", 'attachment; filename="q4-report.zip"')
        self.send_header("Content-Length", str(REPORT_BYTES))
        self.end_headers()
        chunk = bytes(REPORT_BYTES // (REPORT_SECONDS * 10))
        sent = 0
        try:
            while sent < REPORT_BYTES:
                part = chunk[: REPORT_BYTES - sent]
                self.wfile.write(part)
                sent += len(part)
                time.sleep(0.1)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def do_GET(self):
        cookie = self.headers.get("Cookie", "")
        with log.open("a") as requests:
            requests.write(f"{self.path} cookie={cookie!r}\n")
        number = self.path.removeprefix("/pane/")
        if number != self.path and number.isdigit() and 0 < int(number) < 1000:
            self.respond(numbered_pane(int(number)).encode())
            return
        if self.path in ("/framed", "/framed?plant"):
            host = self.headers.get("Host", "")
            self.respond(framed_page(host, self.path.endswith("?plant")).encode())
            return
        if self.path in ("/inner", "/inner?plant", "/inner?step=2"):
            step = 2 if self.path.endswith("step=2") else 1
            self.respond(inner_page(step, self.path.endswith("?plant")).encode())
            return
        if self.path == "/downloads":
            self.respond(DOWNLOADS_PAGE.encode())
            return
        if self.path == "/report.zip":
            self.report()
            return
        if self.path == "/export":
            self.send_response(302)
            self.send_header("Location", "/data.csv")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if self.path == "/data.csv":
            self.attachment("q4-table.csv", "text/csv", TABLE)
            return
        if self.path == "/notes.txt":
            self.attachment("q4-notes.txt", "text/plain", b"Figures are unaudited.\n")
            return
        if self.path == "/private.zip":
            if "agent-page=signed-in" in cookie:
                self.attachment("private.zip", "application/zip", b"PK\x05\x06" + bytes(18))
            else:
                self.send_response(403)
                self.send_header("Content-Length", "0")
                self.end_headers()
            return
        if self.path == "/clipboard":
            self.respond(CLIPBOARD_PAGE.encode())
            return
        if self.path == "/clipboard-read":
            self.respond(CLIPBOARD_READ_PAGE.encode())
            return
        if self.path == "/selection":
            self.respond(SELECTION_PAGE.encode())
            return
        if self.path == "/image.svg":
            self.respond(IMAGE.encode(), "image/svg+xml")
            return
        if self.path == "/doc.pdf":
            self.respond(pdf_document("Copied from the PDF"), "application/pdf")
            return
        if self.path == "/redirect.pdf":
            self.send_response(302)
            self.send_header("Location", "/doc.pdf")
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        if self.path == "/signed.pdf":
            if "agent-page=signed-in" in cookie:
                self.respond(pdf_document("Only for the signed-in"), "application/pdf")
            else:
                self.respond(SIGN_IN_PAGE.encode())
            return
        if self.path == "/worker.js":
            self.respond(b'postMessage("worker ran at " + location.origin);\n', "text/javascript")
            return
        if self.path in ("/plant.js", "/sw.js"):
            script = PLANT if self.path == "/plant.js" else SERVICE_WORKER
            self.respond(script.encode(), "text/javascript")
            return
        if self.path.startswith("/seen?"):
            self.respond(b"", "image/gif")
            return
        path = html.escape(self.path)
        name, _, port = self.headers.get("Host", "").rpartition(":")
        other = "localhost" if name == "127.0.0.1" else "127.0.0.1"
        elsewhere = html.escape(f"http://{other}:{port}/doc.pdf")
        body = f"""<!doctype html>
<html><head><title>{path}</title></head>
<body style="font: 28px sans-serif; margin: 24px">
<p>Page {path}</p>
<p>Cookies sent: [{html.escape(cookie)}]</p>
<p><a href="/doc.pdf">Open the PDF</a> &middot;
<a href="/signed.pdf">Open the signed-in PDF</a></p>
<p><a href="/redirect.pdf">Open a redirected PDF</a> &middot;
<a href="{elsewhere}">Open the PDF on another site</a></p>
<p><a href="/check">Check cookies</a> &middot;
<a href="/popup" target="_blank">Open a popup</a></p>
<button onclick="window.open('/popup')">Open a popup from script</button>
<form action="/signed" method="get">
<input name="name" autocomplete="name" placeholder="Name">
<input name="email" autocomplete="email" placeholder="Email">
<input name="username" autocomplete="username" placeholder="User">
<input name="password" type="password" autocomplete="current-password" placeholder="Password">
<button>Sign in</button>
</form>
<p id="permissions">Permissions: checking</p>
<script>
Promise.all(["geolocation", "notifications", "camera", "microphone", "clipboard-read"].map(
  name => navigator.permissions.query({{name}}).then(
    status => name + "=" + status.state, () => name + "=?")))
  .then(states => document.getElementById("permissions").textContent =
    "Permissions: " + states.join(" "));
</script>
</body></html>
""".encode()
        self.respond(body)

    def respond(self, body, kind="text/html; charset=utf-8"):
        self.send_response(200)
        self.send_header("Content-Type", kind)
        if self.path.startswith("/set"):
            self.send_header("Set-Cookie", "agent-page=signed-in; Path=/; SameSite=Lax")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *arguments):
        pass


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Pages)
(directory / "port").write_text(f"{server.server_address[1]}\n")
server.serve_forever()
