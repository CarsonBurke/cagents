"""Bounded byte relay for the offline SSH fixture and mux tests."""

from collections import deque
import math
import os
from pathlib import Path
from queue import SimpleQueue
import select
import signal
import struct
import subprocess
import sys
from threading import Thread
import time
import zlib


BUFFER_LIMIT = 256 * 1024
READ_SIZE = 64 * 1024


class LinkLost(Exception):
    """The stream ended before its peer did."""


class Direction:
    def __init__(self, rate, delay, started, compressed):
        self.rate = rate
        self.delay = delay
        self.started = started
        self.sent = 0
        self.size = 0
        # When, what, and how many bytes of the link each byte of it takes.
        self.chunks = deque()
        self.compressor = zlib.compressobj(6) if rate and compressed else None

    def append(self, chunk, now):
        if chunk:
            taken = 1
            if self.compressor:
                packed = self.compressor.compress(chunk) + self.compressor.flush(zlib.Z_PARTIAL_FLUSH)
                taken = len(packed) / len(chunk)
            self.chunks.append((now + self.delay, memoryview(chunk), taken))
            self.size += len(chunk)

    def clear(self):
        self.chunks.clear()
        self.size = 0

    def allowance(self, now):
        """Bytes in the first chunk eligible to send, and when to check again."""
        if not self.chunks:
            return 0, 200
        ready_at, chunk, taken = self.chunks[0]
        if now < ready_at:
            return 0, math.ceil((ready_at - now) * 1000)
        if not self.rate:
            return len(chunk), 200
        # Bank a second of bandwidth, or enough to send one byte if
        # compression makes even that take longer.
        earned = (now - self.started) * self.rate
        bank = min(earned - self.sent, max(self.rate, taken))
        self.sent = earned - bank
        available = int(bank / taken)
        return min(len(chunk), available), 20 if available <= 0 else 200

    def write(self, fd, allowance):
        ready_at, chunk, taken = self.chunks[0]
        sent = os.write(fd, chunk[:allowance])
        self.size -= sent
        self.sent += sent * taken
        if sent == len(chunk):
            self.chunks.popleft()
        else:
            self.chunks[0] = (ready_at, chunk[sent:], taken)
        return sent


def number(path, *, minimum=1):
    if not path.is_file():
        return None
    try:
        value = path.read_text().strip()
    except FileNotFoundError:
        return None
    if not value.isascii() or not value.isdecimal() or int(value) < minimum:
        raise ValueError(f"{path.name} must be a whole number of at least {minimum}")
    return int(value)


def claim_loss(device):
    # Rename before reading so simultaneous logins cannot claim the same fault.
    marker = device / "blackhole-next-after-bytes"
    if not marker.is_file():
        return None
    claimed = device / f".{marker.name}.{os.getpid()}"
    try:
        marker.rename(claimed)
    except FileNotFoundError:
        return None
    try:
        return number(claimed, minimum=0)
    finally:
        claimed.unlink()


def written(path):
    """What tells one writing of a marker from the next, or None without it."""
    try:
        return path.stat().st_mtime_ns
    except FileNotFoundError:
        return None


class Recording:
    """What a link carried, as the window's end saw it: a clock reading, the
    direction (0 to the device, 1 from it), a length and that many bytes for
    each piece. `scripts/device-traffic` reads it. A thread of its own writes
    it, so that the link never waits for the disk."""

    PIECE = struct.Struct(">dBI")

    def __init__(self, device):
        self.file = self.writer = None
        self.pieces = SimpleQueue()
        directory = device / "link-recordings"
        if directory.is_dir():
            name = f"{time.time_ns()}-{os.getpid()}"
            self.file = open(directory / name, "xb", buffering=0)

    def write(self):
        while piece := self.pieces.get():
            self.file.write(piece)

    def add(self, direction, data):
        if not self.file or not data:
            return
        if not self.writer:
            # Not any sooner: starting the link's command forks.
            self.writer = Thread(target=self.write, daemon=True)
            self.writer.start()
        self.pieces.put(self.PIECE.pack(time.time(), direction, len(data)) + bytes(data))

    def close(self):
        if self.writer:
            self.pieces.put(None)
            self.writer.join()


class DeviceLink:
    def __init__(self, device, host, compressed=False):
        self.device = device
        self.recording = Recording(device)
        self.host = host
        self.compressed = compressed
        self.silence = device / "silence-open"
        self.silence_before = written(self.silence)
        self.delay = (number(device / "link-delay-ms") or 0) / 1000
        self.up_rate = number(device / "link-bytes-per-second") or 0
        self.down_rate = number(device / "download-bytes-per-second") or 0
        self.reply_prefix = claim_loss(device)
        self.publish_fault = device / "drop-after-published-file"
        self.publish_path = self.expected_text = None
        try:
            with self.publish_fault.open("rb") as marker:
                path, self.expected_text = marker.read(16385).split(b"\n", 1)
            self.publish_path = (device / os.fsdecode(path)).resolve()
            if not self.expected_text or len(self.expected_text) > 8192 or device not in self.publish_path.parents:
                raise ValueError("expected a device-relative file path and 1 to 8192 bytes of text")
        except FileNotFoundError:
            pass
        except ValueError as error:
            raise ValueError(f"invalid drop-after-published-file: {error}") from error
        self.write_seen, self.recent_request = False, b""

    def inspect_request(self, chunk):
        if self.expected_text is not None and not self.write_seen:
            inspected = self.recent_request + chunk
            self.write_seen = self.expected_text in inspected
            self.recent_request = inspected[-len(self.expected_text):]

    def drop_published_reply(self):
        if not self.write_seen or not self.publish_fault.exists():
            return
        try:
            with self.publish_path.open("rb") as published:
                if published.read(len(self.expected_text) + 1) != self.expected_text:
                    return
            self.publish_fault.unlink()
        except FileNotFoundError:
            return
        raise LinkLost(f"Connection to {self.host} closed by remote host.")

    def relay(self, to_device, from_device, close_device_input):
        for fd in (0, 1, to_device, from_device):
            os.set_blocking(fd, False)

        started = time.monotonic()
        outbound = Direction(self.up_rate, self.delay, started, self.compressed)
        inbound = Direction(self.down_rate, self.delay, started, self.compressed)
        reading = answering = device_input_open = True
        silenced = False
        while answering or inbound.size:
            if (self.device / "drop").exists():
                raise LinkLost(f"Connection to {self.host} closed by remote host.")
            # Written while this link was open, the marker ends what it
            # carries for good, and later links are not affected.
            silenced = silenced or written(self.silence) not in (None, self.silence_before)
            frozen = silenced or (self.device / "freeze").exists()
            poller = select.poll()
            down = 0
            timeout = 200
            if not frozen:
                now = time.monotonic()
                up, up_wait = outbound.allowance(now)
                down, down_wait = inbound.allowance(now)
                if self.reply_prefix is not None:
                    down = min(down, self.reply_prefix)
                if reading and outbound.size < BUFFER_LIMIT:
                    poller.register(0, select.POLLIN)
                if up > 0:
                    poller.register(to_device, select.POLLOUT)
                if answering and inbound.size < BUFFER_LIMIT:
                    poller.register(from_device, select.POLLIN)
                timeout = min(timeout, up_wait, down_wait)
            # Even during a freeze or blackhole, notice when the caller leaves.
            poller.register(1, select.POLLOUT if down > 0 else 0)
            for fd, events in poller.poll(timeout):
                if fd == 1 and events & (select.POLLERR | select.POLLHUP):
                    raise LinkLost("SSH caller closed the stream.")
                try:
                    if fd == 0:
                        chunk = os.read(0, min(READ_SIZE, BUFFER_LIMIT - outbound.size))
                        outbound.append(chunk, time.monotonic())
                        reading = bool(chunk)
                        self.recording.add(0, chunk)
                        self.inspect_request(chunk)
                    elif fd == to_device:
                        outbound.write(to_device, up)
                    elif fd == from_device:
                        chunk = os.read(from_device, min(READ_SIZE, BUFFER_LIMIT - inbound.size))
                        answering = bool(chunk)
                        if chunk:
                            self.drop_published_reply()
                            if self.reply_prefix != 0:
                                inbound.append(chunk, time.monotonic())
                    elif fd == 1:
                        piece = inbound.chunks[0][1][:down]
                        sent = inbound.write(1, down)
                        self.recording.add(1, piece[:sent])
                        if self.reply_prefix is not None:
                            self.reply_prefix -= sent
                            if self.reply_prefix == 0:
                                inbound.clear()
                except BlockingIOError:
                    pass
                except (BrokenPipeError, ConnectionResetError):
                    if fd != to_device:
                        raise LinkLost("SSH caller closed the stream.") from None
                    reading = False
                    outbound.clear()
            if not reading and not outbound.size and device_input_open:
                close_device_input()
                device_input_open = False


def _spawn_detached(command):
    """Run `command` detached from the caller's process tree, as remote sshd does.

    When a local daemon starts fixture-ssh (for example to relay device mail),
    a direct child inherits the daemon as an ancestor and the target fixture
    daemon rejects it as a hosted process. Double-forking reparents the
    supervisor outside the caller's tree while keeping pipes and process-group
    cleanup intact so no remote command leaks when the relay ends.
    """
    in_r, in_w = os.pipe()
    out_r, out_w = os.pipe()
    pid_r, pid_w = os.pipe()
    status_r, status_w = os.pipe()

    launcher = os.fork()
    if launcher == 0:
        for fd in (in_w, out_r, pid_r, status_r):
            os.close(fd)
        supervisor = os.fork()
        if supervisor != 0:
            os._exit(0)
        try:
            os.setsid()
            # Keep the supervisor alive to reap `command` when SIGHUP ends it.
            signal.signal(signal.SIGHUP, signal.SIG_IGN)
            os.write(pid_w, f"{os.getpid()}\n".encode())
            os.close(pid_w)
            try:
                proc = subprocess.Popen(
                    command,
                    stdin=in_r,
                    stdout=out_w,
                    close_fds=True,
                )
            except OSError as error:
                print(f"fixture-ssh: {error}", file=sys.stderr, flush=True)
                os.close(in_r)
                os.close(out_w)
                os.write(status_w, b"127\n")
                os.close(status_w)
                os._exit(0)
            os.close(in_r)
            os.close(out_w)
            code = proc.wait()
            os.write(status_w, f"{code}\n".encode())
            os.close(status_w)
        except BaseException:
            pass
        os._exit(0)

    for fd in (in_r, out_w, pid_w, status_w):
        os.close(fd)
    os.waitpid(launcher, 0)
    pid_bytes = b""
    while True:
        chunk = os.read(pid_r, 64)
        if not chunk:
            break
        pid_bytes += chunk
    os.close(pid_r)
    if not pid_bytes.strip():
        for fd in (in_w, out_r, status_r):
            os.close(fd)
        raise OSError("failed to start detached fixture SSH command")
    return int(pid_bytes.strip()), in_w, out_r, status_r


def _read_exit_code(status_r, timeout=None):
    if timeout is not None:
        poller = select.poll()
        poller.register(status_r, select.POLLIN | select.POLLHUP)
        if not poller.poll(int(timeout * 1000)):
            return None
    data = b""
    while True:
        chunk = os.read(status_r, 64)
        if not chunk:
            break
        data += chunk
    text = data.strip()
    return int(text) if text else 255


def relay_command(device, host, command, compressed):
    """Relay a command after the SSH fixture has validated the login paths."""
    try:
        link = DeviceLink(Path(device), host, compressed)
    except (ValueError, OverflowError) as error:
        print(f"fixture-ssh: {error}", file=sys.stderr)
        return 255
    pgid, in_w, out_r, status_r = _spawn_detached(command)
    in_open = True
    out_open = True

    def close_in():
        nonlocal in_open
        if in_open:
            in_open = False
            os.close(in_w)

    def close_out():
        nonlocal out_open
        if out_open:
            out_open = False
            os.close(out_r)

    code = 255
    exited = False
    try:
        link.relay(in_w, out_r, close_in)
        close_in()
        close_out()
        code = _read_exit_code(status_r)
        exited = True
    except LinkLost as error:
        print(error, file=sys.stderr)
        code = 255
    finally:
        close_in()
        close_out()
        link.recording.close()
        if not exited:
            try:
                os.killpg(pgid, signal.SIGHUP)
            except ProcessLookupError:
                pass
            if _read_exit_code(status_r, timeout=1.0) is None:
                try:
                    os.killpg(pgid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                _read_exit_code(status_r, timeout=0.5)
        os.close(status_r)
    return code if code is not None and code >= 0 else 255
