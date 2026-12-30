"""github.com, as far as an update needs it, for `scripts/prove-update --install`.

A published release reads no other feed than GitHub's, whatever its environment says, and
so does the version it updates to, which asks once more before it takes over. Both go
through a proxy and take the system's certificates though, as company networks need. So
this is such a proxy: it answers for github.com from a feed of files, over HTTPS with
redirects and ranges as GitHub does, and lets nothing else through."""

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
import re
import shutil
import ssl
import subprocess
import threading

RELEASES = "/CarsonBurke/cagents/releases/"
FILE = re.compile(r"[A-Za-z0-9_][A-Za-z0-9._+-]*")
RANGE = re.compile(r"bytes=([0-9]+)-([0-9]*)")
CERTIFICATES = """[req]
distinguished_name = name
[name]
[authority]
basicConstraints = critical, CA:TRUE
keyUsage = critical, keyCertSign
subjectKeyIdentifier = hash
[site]
basicConstraints = critical, CA:FALSE
subjectAltName = DNS:github.com
extendedKeyUsage = serverAuth
authorityKeyIdentifier = keyid
"""


def make_certificates(folder):
    """An authority nobody else trusts, and its certificate for github.com with the key."""
    folder.mkdir(mode=0o700)
    (folder / "openssl.cnf").write_text(CERTIFICATES)
    for name, *signed_by in (("authority",), ("site", "-CA", "authority.pem", "-CAkey", "authority.key")):
        subprocess.run(["openssl", "req", "-x509", "-config", "openssl.cnf", "-extensions", name, "-days", "2",
                        "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes",
                        "-subj", f"/CN=cagents update proof {name}", *signed_by,
                        "-keyout", f"{name}.key", "-out", f"{name}.pem"],
                       cwd=folder, check=True, stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
    return folder / "authority.pem", folder / "site.pem", folder / "site.key"


class Answers(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    timeout = 60

    def do_CONNECT(self):
        if self.path != "github.com:443":
            self.close_connection = True
            return self.send_error(403, "Only github.com is here")
        self.send_response_only(200)
        self.end_headers()
        try:
            self.connection = self.server.tls.wrap_socket(self.connection, server_side=True)
        except OSError:  # a client tries the certificates it brings along first
            self.close_connection = True
            return None
        self.rfile, self.wfile = self.connection.makefile("rb"), self.connection.makefile("wb", 0)
        self.close_connection = False
        return None

    def finish(self):
        super().finish()
        self.connection.close()

    def do_GET(self):
        github = self.server.github
        kind, _, name = self.path.removeprefix(RELEASES).rpartition("/")
        if not isinstance(self.connection, ssl.SSLSocket) or not self.path.startswith(RELEASES) \
                or not FILE.fullmatch(name):
            return self.answer(404)
        if kind == "latest/download":
            where = f"https://github.com{RELEASES}download/v{github.latest()}/{name}"
            return self.answer(302, Location=where)
        folder, _, tag = kind.partition("/")
        if folder != "download" or not FILE.fullmatch(tag):
            return self.answer(404)
        try:
            file = (github.feed / "download" / tag / name).open("rb")
        except OSError:
            return self.answer(404)
        with file:
            size = file.seek(0, 2)
            start, end, status, headers = 0, size, 200, {}
            if wanted := RANGE.fullmatch(self.headers.get("Range", "")):
                start, end = int(wanted[1]), min(size, int(wanted[2] or size) + 1)
                if start >= end:
                    return self.answer(416, **{"Content-Range": f"bytes */{size}"})
                status, headers = 206, {"Content-Range": f"bytes {start}-{end - 1}/{size}"}
            self.answer(status, end - start, **headers)
            file.seek(start)
            left = end - start
            while left and (piece := file.read(min(left, 1 << 20))):
                self.wfile.write(piece)
                left -= len(piece)
                github.sent(tag, name, len(piece))
        return None

    def answer(self, status, length=0, **headers):
        self.send_response_only(status)
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header("Content-Length", str(length))
        self.end_headers()

    def log_message(self, *_):
        pass


class Server(ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, client_address):
        pass  # a client that went away: it says itself what it missed


class GitHub:
    """Answers from the feed in the directory `feed`, whose newest version `latest` tells, until it is closed."""

    def __init__(self, feed, latest, folder):
        self.feed, self.latest, self.folder = Path(feed), latest, Path(folder)
        self.authority, site, key = make_certificates(self.folder)
        self.server = Server(("127.0.0.1", 0), Answers)
        self.server.github = self
        self.server.tls = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        self.server.tls.load_cert_chain(site, key)
        self.proxy = f"http://127.0.0.1:{self.server.server_port}"
        self.bytes, self.counting = 0, threading.Lock()
        self.assets = set()
        threading.Thread(target=self.server.serve_forever, name="github", daemon=True).start()

    @property
    def environment(self):
        return {"HTTPS_PROXY": self.proxy, "SSL_CERT_FILE": str(self.authority)}

    def sent(self, tag, name, count):
        with self.counting:
            self.bytes += count
            self.assets.add((tag, name))

    def served(self, tag, name):
        """Whether this proxy sent any bytes of that release asset."""
        with self.counting:
            return (tag, name) in self.assets

    def close(self):
        self.server.shutdown()
        self.server.server_close()
        shutil.rmtree(self.folder, ignore_errors=True)
