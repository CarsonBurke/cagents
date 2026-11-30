"""Spike #5557 (throwaway): drive cagents-browser as the UI does, and its
DevTools pipe through the host's relay socket."""

import array
import json
import os
import socket
import subprocess
import sys
import threading
import time

T0 = time.monotonic()


def log(*parts):
    print(f"[{time.monotonic() - T0:7.2f}]", *parts, flush=True)


class Host:
    """The UI's side of the wire protocol (protocol.rs, PROTOCOL_VERSION 4)."""

    def __init__(self, binary, profile, cdp_socket, extra_env=None, args=(), quiet=True):
        ours, theirs = socket.socketpair(socket.AF_UNIX, socket.SOCK_SEQPACKET)
        # Put the host's end on a high fd so it never sits on 3/4.
        fd = os.dup2(theirs.fileno(), 40, inheritable=True)
        env = dict(os.environ)
        env.update({
            "CAGENTS_BROWSER_SOCKET": str(fd),
            "CAGENTS_BROWSER_PROFILE": profile,
        })
        if cdp_socket:
            env["CAGENTS_SPIKE_CDP_SOCKET"] = cdp_socket
        env.update(extra_env or {})
        self.stderr_lines = []
        self.proc = subprocess.Popen(
            [binary, *args], env=env, pass_fds=(fd,), stdin=subprocess.DEVNULL,
            stderr=subprocess.PIPE, text=True, start_new_session=True)
        os.close(fd)
        theirs.close()
        self.sock = ours
        self.events = []
        self.cond = threading.Condition()
        self.frames = {}
        self.auto_release = {}
        self.quiet = quiet
        threading.Thread(target=self._stderr, daemon=True).start()
        threading.Thread(target=self._read, daemon=True).start()
        st = os.stat("/dev/dri/renderD128")
        formats = [{"fourcc": f, "modifier": m}
                   for f in (0x34325241, 0x34325258, 0x34324241, 0x34324258)  # AR24 XR24 AB24 XB24
                   for m in (0, 0x00ffffffffffffff)]
        self.send({"type": "hello", "protocol": 4,
                   "display": {"main_device": st.st_rdev, "formats": formats}})
        self.wait_event(lambda e: e["type"] == "ready", 30)

    def _stderr(self):
        for line in self.proc.stderr:
            line = line.rstrip()
            self.stderr_lines.append(line)
            if "[spike]" in line or not self.quiet or "ERROR" in line:
                log("host:", line[:400])

    def _read(self):
        while True:
            try:
                data, anc, _, _ = self.sock.recvmsg(1 << 20, socket.CMSG_SPACE(16 * 4))
            except OSError:
                return
            if not data:
                log("host socket closed")
                return
            for level, kind, payload in anc:
                if level == socket.SOL_SOCKET and kind == socket.SCM_RIGHTS:
                    fds = array.array("i")
                    fds.frombytes(payload[: len(payload) - len(payload) % fds.itemsize])
                    for fd in fds:
                        os.close(fd)
            event = json.loads(data)
            kind = event["type"]
            if kind == "frame":
                pane = event["pane"]
                self.frames[pane] = self.frames.get(pane, 0) + 1
                if self.auto_release.get(pane, True):
                    self.send({"type": "released", "pane": pane,
                               "pool": event["pool"], "index": event["index"]})
            elif kind not in ("buffer", "cursor", "history", "pong"):
                log("event:", json.dumps(event)[:300])
            with self.cond:
                self.events.append(event)
                self.cond.notify_all()

    def send(self, message):
        self.sock.sendmsg([json.dumps(message).encode()])

    def wait_event(self, pred, timeout=20):
        deadline = time.monotonic() + timeout
        with self.cond:
            index = 0
            while True:
                while index < len(self.events):
                    if pred(self.events[index]):
                        return self.events[index]
                    index += 1
                left = deadline - time.monotonic()
                if left <= 0:
                    raise TimeoutError("host event")
                self.cond.wait(left)

    def open(self, pane, url, profile=None, w=1280, h=800, hidden=False):
        message = {"type": "open", "pane": pane, "url": url,
                   "size": {"width": w, "height": h}, "scale": 1.0,
                   "hidden": hidden, "focused": False}
        if profile:
            message["profile"] = profile
        self.send(message)

    def hide(self, pane, hidden):
        self.send({"type": "set_hidden", "pane": pane, "hidden": hidden})

    def resize(self, pane, w, h):
        self.send({"type": "resize", "pane": pane, "size": {"width": w, "height": h}, "scale": 1.0})

    def close(self, pane):
        self.send({"type": "close", "pane": pane})

    def quit(self):
        try:
            self.sock.shutdown(socket.SHUT_RDWR)
        except OSError:
            pass
        try:
            self.proc.wait(10)
        except subprocess.TimeoutExpired:
            os.killpg(self.proc.pid, 9)


class Cdp:
    """A client of the DevTools pipe: NUL-delimited JSON."""

    def __init__(self, path, timeout=15):
        deadline = time.monotonic() + timeout
        while True:
            try:
                self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                self.sock.connect(path)
                break
            except OSError:
                if time.monotonic() > deadline:
                    raise
                time.sleep(0.2)
        self.next_id = 1
        self.results = {}
        self.events = []
        self.cond = threading.Condition()
        self.print_events = True
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        buffer = b""
        while True:
            data = self.sock.recv(1 << 20)
            if not data:
                log("cdp: closed")
                return
            buffer += data
            while b"\0" in buffer:
                raw, buffer = buffer.split(b"\0", 1)
                message = json.loads(raw)
                with self.cond:
                    if "id" in message:
                        self.results[message["id"]] = message
                    else:
                        self.events.append(message)
                        if self.print_events:
                            log("cdp event:", short(message))
                    self.cond.notify_all()

    def send(self, method, params=None, session=None):
        with self.cond:
            ident = self.next_id
            self.next_id += 1
        message = {"id": ident, "method": method, "params": params or {}}
        if session:
            message["sessionId"] = session
        self.sock.sendall(json.dumps(message).encode() + b"\0")
        return ident

    def call(self, method, params=None, session=None, timeout=10, show=True):
        ident = self.send(method, params, session)
        deadline = time.monotonic() + timeout
        with self.cond:
            while ident not in self.results:
                left = deadline - time.monotonic()
                if left <= 0:
                    log(f"cdp TIMEOUT after {timeout}s: {method}", f"session={session}" if session else "")
                    return None
                self.cond.wait(left)
            result = self.results.pop(ident)
        if show:
            log(f"cdp {method}{' @' + session[:8] if session else ''} ->", short(result))
        return result

    def wait_event(self, method, session=None, timeout=10, since=0):
        deadline = time.monotonic() + timeout
        with self.cond:
            index = since
            while True:
                while index < len(self.events):
                    event = self.events[index]
                    if event.get("method") == method and (session is None or event.get("sessionId") == session):
                        return event
                    index += 1
                left = deadline - time.monotonic()
                if left <= 0:
                    return None
                self.cond.wait(left)


def short(message, limit=600):
    def trim(value):
        if isinstance(value, str) and len(value) > 120:
            return value[:40] + f"...<{len(value)} chars>"
        if isinstance(value, dict):
            return {k: trim(v) for k, v in value.items()}
        if isinstance(value, list):
            return [trim(v) for v in value]
        return value
    text = json.dumps(trim(message))
    return text if len(text) <= limit else text[:limit] + "..."
