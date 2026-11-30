"""Pages for agent browser panes to load, served on the loopback interface.

Run by tests/fixtures/agent-browser-scene.sh inside a native-evidence fixture:

    python3 -I agent-browser-pages.py DIRECTORY

It listens on a free loopback port, writes the port to DIRECTORY/port, and
appends one line per request to DIRECTORY/requests.log: the path and the
cookies the request carried. That shows whose browser profile a page ran in.
A page at /set gives its browser a cookie; every page shows the cookies it
was sent, links to /check, and has a link and a button that open /popup in a
new window. It serves nothing but these invented pages.
"""

import html
import http.server
import pathlib
import sys

directory = pathlib.Path(sys.argv[1])
log = directory / "requests.log"


class Pages(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        cookie = self.headers.get("Cookie", "")
        with log.open("a") as requests:
            requests.write(f"{self.path} cookie={cookie!r}\n")
        path = html.escape(self.path)
        body = f"""<!doctype html>
<html><head><title>{path}</title></head>
<body style="font: 28px sans-serif; margin: 24px">
<p>Page {path}</p>
<p>Cookies sent: [{html.escape(cookie)}]</p>
<p><a href="/check">Check cookies</a> &middot;
<a href="/popup" target="_blank">Open a popup</a></p>
<button onclick="window.open('/popup')">Open a popup from script</button>
<p><input placeholder="Type here"></p>
</body></html>
""".encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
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
