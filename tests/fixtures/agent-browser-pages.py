"""Pages for agent browser panes to load, served on the loopback interface.

Run by tests/fixtures/agent-browser-scene.sh inside a native-evidence fixture:

    python3 -I agent-browser-pages.py DIRECTORY

It listens on a free loopback port, writes the port to DIRECTORY/port, and
appends one line per request to DIRECTORY/requests.log: the path and the
cookies the request carried. That shows whose browser profile a page ran in.
A page at /set gives its browser a cookie; every page shows the cookies it
was sent and the state of the permissions a site may be granted, links to
/check, and has a link and a button that open /popup in a new window, and a
form for autofill and saved passwords to fill. A page at /pane/N fills the
pane with its number on a colour of its own and links, in a new window, to
/pane/N+1, so a chain of panes shows at a glance which page each pane draws.
The page at /clipboard has text fields to copy, cut and paste between: on the
page itself and in two sandboxed frames that run no scripts.
A page that /plant.js is planted in by a script, or by the service worker at
/sw.js, reports each change to its text fields as /seen?WHERE=TEXT, which
the log records, and shows it as the page's title.
It serves nothing but these invented pages.
"""

import html
import http.server
import pathlib
import sys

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


class Pages(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        cookie = self.headers.get("Cookie", "")
        with log.open("a") as requests:
            requests.write(f"{self.path} cookie={cookie!r}\n")
        number = self.path.removeprefix("/pane/")
        if number != self.path and number.isdigit() and 0 < int(number) < 1000:
            self.respond(numbered_pane(int(number)).encode())
            return
        if self.path == "/clipboard":
            self.respond(CLIPBOARD_PAGE.encode())
            return
        if self.path in ("/plant.js", "/sw.js"):
            script = PLANT if self.path == "/plant.js" else SERVICE_WORKER
            self.respond(script.encode(), "text/javascript")
            return
        if self.path.startswith("/seen?"):
            self.respond(b"", "image/gif")
            return
        path = html.escape(self.path)
        body = f"""<!doctype html>
<html><head><title>{path}</title></head>
<body style="font: 28px sans-serif; margin: 24px">
<p>Page {path}</p>
<p>Cookies sent: [{html.escape(cookie)}]</p>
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
