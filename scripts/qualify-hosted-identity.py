#!/usr/bin/python3
"""Exercise inherited process identity with private Unix socket peers."""
import argparse
from contextlib import ExitStack, closing, contextmanager, suppress
import ctypes
import errno
import hmac
import json
import os
from pathlib import Path
import plistlib
import secrets
import select
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import uuid

MACOS = sys.platform == "darwin"
TIMEOUT = 15
SO_PEERPIDFD = 77
SOL_LOCAL = 0
LOCAL_PEERPID = 2
PROC_PIDCOALITIONINFO = 20
STARTUP_TOKEN = "CAGENTS_IDENTITY_PROBE_STARTUP_TOKEN"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def wait_for(predicate, description):
    deadline = time.monotonic() + TIMEOUT
    while not predicate():
        require(time.monotonic() < deadline, f"timed out waiting for {description}")
        time.sleep(0.02)


def fixture(*args):
    return [sys.executable, "-I", "-B", str(Path(__file__).resolve()), *map(str, args)]


def run(args, **kwargs):
    return subprocess.run(args, check=True, timeout=TIMEOUT, **kwargs)


def proc_values(path, field):
    prefix = field + ":"
    return next(line.removeprefix(prefix).split() for line in path.read_text().splitlines()
                if line.startswith(prefix))


@contextmanager
def linux_peer(peer):
    require(os.readlink("/proc/self") == str(os.getpid()),
            "procfs is not in the caller's PID namespace")
    pid, uid, _ = struct.unpack("iII", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    # SO_PEERPIDFD names the connecting task even if its numeric PID is reused.
    fd, = struct.unpack("i", peer.getsockopt(socket.SOL_SOCKET, SO_PEERPIDFD, 4))
    try:
        watch = select.poll()
        watch.register(fd, select.POLLIN)
        require(pid > 0 and not watch.poll(0), "Linux socket peer is not visible and live")
        yield pid, uid, fd
        require(not watch.poll(0), "Linux socket peer exited during the query")
    finally:
        os.close(fd)


def linux_identity(peer):
    with linux_peer(peer) as (pid, uid, _):
        process = Path("/proc") / str(pid)
        cgroup = next(line[3:] for line in (process / "cgroup").read_text().splitlines()
                      if line.startswith("0::"))
        parent, = proc_values(process / "status", "PPid")
        return pid, uid, int(parent), cgroup


def linux_scope_environment():
    runtime = Path(f"/run/user/{os.geteuid()}")
    path = runtime / "systemd/private"
    require(path.resolve() == path, "systemd manager socket uses a symlink")
    # systemd-run can fall back to sending numeric PIDs to the manager. Require
    # the same namespace before allowing any scope launch.
    with socket.socket(socket.AF_UNIX) as manager:
        manager.settimeout(TIMEOUT)
        manager.connect(str(path))
        with linux_peer(manager) as (pid, uid, fd):
            require(uid == os.geteuid()
                    and proc_values(Path("/proc/self/status"), "NSpid") == [str(os.getpid())]
                    and proc_values(Path(f"/proc/self/fdinfo/{fd}"), "NSpid") == [str(pid)],
                    "user manager PID namespace not verified")
    env = os.environ.copy()
    env["XDG_RUNTIME_DIR"] = str(runtime)
    env.pop("DBUS_SESSION_BUS_ADDRESS", None)
    return env


def macos_identity(peer):
    lib = ctypes.CDLL("/usr/lib/libproc.dylib", use_errno=True)
    # Watch the numeric candidate through the query. This does not bind the
    # candidate to connect or to bytes already queued in the socket.
    pid = peer.getsockopt(SOL_LOCAL, LOCAL_PEERPID)
    uid, gid = ctypes.c_uint(), ctypes.c_uint()
    if lib.getpeereid(peer.fileno(), ctypes.byref(uid), ctypes.byref(gid)) != 0:
        raise OSError(ctypes.get_errno(), "getpeereid")
    query = lib.proc_pidinfo
    query.argtypes = (ctypes.c_int, ctypes.c_int, ctypes.c_uint64, ctypes.c_void_p, ctypes.c_int)
    # XNU's proc_pidcoalitioninfo has resource, jetsam and three reserved IDs.
    coalitions = (ctypes.c_uint64 * 5)()
    with closing(select.kqueue()) as watch:
        watch.control([select.kevent(pid, filter=select.KQ_FILTER_PROC,
                                     flags=select.KQ_EV_ADD, fflags=select.KQ_NOTE_EXIT)], 0, 0)
        size = ctypes.sizeof(coalitions)
        written = query(pid, PROC_PIDCOALITIONINFO, 0, coalitions, size)
        require(written == size and coalitions[0] != 0,
                f"resource coalition query failed (bytes={written}, errno={ctypes.get_errno()})")
        parent = int(run(["/bin/ps", "-o", "ppid=", "-p", str(pid)], capture_output=True).stdout)
        require(not watch.control(None, 1, 0) and peer.getsockopt(SOL_LOCAL, LOCAL_PEERPID) == pid,
                "macOS socket peer changed during the query")
    return pid, uid.value, parent, coalitions[0]


def boot_id():
    result = run(["/usr/sbin/sysctl", "-n", "kern.bootsessionuuid"], capture_output=True, text=True)
    return str(uuid.UUID(result.stdout.strip()))


def publish_coalition(root, boot, coalition):
    pending = root / "coalition.pending"
    pending.write_text(json.dumps(dict(boot=boot, coalition=coalition)))
    pending.replace(root / "coalition.json")


def recover_coalition(root, boot):
    record = json.loads((root / "coalition.json").read_text())
    require(isinstance(record, dict) and record.get("boot") == boot,
            "coalition record is not from this boot")
    coalition = record.get("coalition")
    require(type(coalition) is int and 0 < coalition < 2**64, "invalid resource coalition")
    return coalition


def observe_transfer(root, peer, stream, external, owner):
    sender_pid, uid, _, coalition = macos_identity(peer)
    require(uid == os.geteuid() and coalition == external["identity"],
            "the socket did not start with an external peer")
    peer.sendall(b"x")
    wait_for((root / "sender-exited").exists, "external sender exit")
    require(peer.getsockopt(SOL_LOCAL, LOCAL_PEERPID) == sender_pid,
            "the idle transferred socket did not keep the exited sender's PID")
    try:
        macos_identity(peer)
    except ProcessLookupError as error:
        require(error.errno == errno.ESRCH, "unexpected stale peer error")
    else:
        raise RuntimeError("an exited socket peer passed the lifetime check")
    (root / "sender-inspected").touch()
    wait_for((root / "holder-wrote").exists, "write from the holder")
    require(stream.readline(32) == b"external\n", "the external request was not first")
    holder_pid, uid, _, coalition = macos_identity(peer)
    require(uid == os.geteuid() and holder_pid == owner["pid"] and coalition == owner["identity"],
            "the socket peer did not change to the job that wrote last")
    require(stream.readline(32) == b"holder\n", "the holder's request was not second")
    (root / "transfer-observed").touch()
    return dict(exited_sender=sender_pid, last_writer=holder_pid, last_writer_coalition=coalition)


def observe(root, phase, mode):
    names = ({"owner", "child", "external"} if phase == "first"
             else {"owner", "retained", "detached", "external"})
    launchd = mode in {"gui", "user"}
    starting = launchd and phase == "first"
    startup_token = os.environ.pop(STARTUP_TOKEN).encode() if starting else b""
    boot = boot_id() if launchd else None
    coalition = recover_coalition(root, boot) if launchd and phase == "second" else None
    if starting:
        require(startup_token, "missing startup proof")
        names.add("transfer")
    path = root / "peer.sock"
    report = {}
    transfer = None
    refused_startups = 0
    with socket.socket(socket.AF_UNIX) as listener:
        listener.settimeout(TIMEOUT)
        listener.bind(str(path))
        listener.listen()
        (root / (phase + "-ready")).touch()
        while names:
            peer, _ = listener.accept()
            with peer:
                peer.settimeout(TIMEOUT)
                with peer.makefile("rb") as stream:
                    role, _, proof = stream.readline(96).rstrip(b"\n").partition(b" ")
                    name = role.decode("ascii")
                    if starting and name == "owner":
                        if not startup_token or not hmac.compare_digest(startup_token, proof):
                            refused_startups += 1
                            peer.sendall(b"n")
                            continue
                        startup_token = b""
                    require(name in names, f"unexpected peer: {name!r}")
                    if name == "transfer":
                        transfer = observe_transfer(root, peer, stream, report["external"], report["owner"])
                        names.remove(name)
                        continue
                pid, uid, parent, identity = (macos_identity if MACOS else linux_identity)(peer)
                require(uid == os.geteuid(), f"unexpected peer uid {uid}")
                if launchd:
                    if starting and name == "owner":
                        require(parent == 1 and identity != report["external"]["identity"],
                                "startup peer is outside the isolated launchd job")
                        publish_coalition(root, boot, identity)
                        coalition = identity
                    elif coalition is not None:
                        require((identity == coalition) == (name != "external"),
                                f"the boot-scoped record misclassified {name}")
                report[name] = dict(pid=pid, parent=parent, identity=identity)
                peer.sendall(b"x")
                names.remove(name)
            if name in {"owner", "retained"} and {"owner", "retained"} <= report.keys():
                (root / "release-owner").touch()
    path.unlink()
    result = dict(observer=os.getpid(), peers=report)
    if launchd:
        result["coalition_record"] = coalition
    if transfer is not None:
        result.update(transfer=transfer, refused_startups=refused_startups)
    print(json.dumps(result))


def connect(root, phase, request, expected=b"x"):
    wait_for((root / (phase + "-ready")).exists, phase + " observer")
    with socket.socket(socket.AF_UNIX) as peer:
        peer.settimeout(TIMEOUT)
        peer.connect(str(root / "peer.sock"))
        peer.sendall((request + "\n").encode())
        require(peer.recv(1) == expected, f"{phase} observer replied unexpectedly")


def send_peer(root):
    with socket.socket(socket.AF_UNIX) as peer, socket.socket(socket.AF_UNIX) as control:
        peer.settimeout(TIMEOUT)
        control.settimeout(TIMEOUT)
        peer.connect(str(root / "peer.sock"))
        peer.sendall(b"transfer\n")
        require(peer.recv(1) == b"x", "observer did not see the external sender")
        # Queue the request after the observer reads the handshake and blocks.
        peer.sendall(b"external\n")
        control.connect(str(root / "transfer.sock"))
        require(socket.send_fds(control, [b"x"], [peer.fileno()]) == 1,
                "could not transfer the socket")
        require(control.recv(1) == b"x", "holder did not receive the socket")


def use_transferred_peer(root):
    with ExitStack() as stack:
        with socket.socket(socket.AF_UNIX) as listener:
            listener.settimeout(TIMEOUT)
            listener.bind(str(root / "transfer.sock"))
            listener.listen(1)
            (root / "transfer-ready").touch()
            control, _ = listener.accept()
            with control:
                control.settimeout(TIMEOUT)
                message, fds, flags, _ = socket.recv_fds(control, 1, 1)
                for fd in fds:
                    stack.callback(os.close, fd)
                require(message == b"x" and len(fds) == 1 and not flags & socket.MSG_CTRUNC,
                        "expected one transferred socket")
                control.sendall(b"x")
        with socket.fromfd(fds[0], socket.AF_UNIX, socket.SOCK_STREAM) as peer:
            peer.settimeout(TIMEOUT)
            wait_for((root / "sender-inspected").exists, "inspection of the exited sender")
            peer.sendall(b"holder\n")
            (root / "holder-wrote").touch()
            wait_for((root / "transfer-observed").exists, "inspection of the transferred socket")


def scope_command(unit, args):
    return ["/usr/bin/systemd-run", "--user", "--scope", "--quiet", "--collect",
            "--unit", unit, *args]


def owner(root, late_unit):
    token = os.environ.pop(STARTUP_TOKEN, "") if MACOS else ""
    connect(root, "first", f"owner {token}" if token else "owner")
    if token:
        use_transferred_peer(root)
    # Create a new session and exec the payload. Give detached work its own
    # deadline so it exits even if the controller or a socket observer fails.
    subprocess.Popen(fixture("child", root, os.getpid()), start_new_session=True,
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
    wait_for((root / "second-ready").exists, "replacement observer")
    if late_unit:
        # The scope launcher enrolls itself and execs in place. The controller
        # never submits another process's numeric PID to the user manager.
        command = scope_command(late_unit, fixture("retained-owner", root))
        os.execve(command[0], command, linux_scope_environment())
    retained_owner(root)


def retained_owner(root):
    connect(root, "second", "owner")
    wait_for((root / "release-owner").exists, "owner release")


def child(root, owner_pid):
    connect(root, "first", "child")
    connect(root, "second", "retained")
    wait_for(lambda: os.getppid() != owner_pid, "reparenting")
    connect(root, "second", "detached")


def stop_process(process):
    if process.poll() is None:
        process.kill()
    process.communicate(timeout=TIMEOUT)


def run_observer(stack, root, phase, mode, token=None):
    env = os.environ | {STARTUP_TOKEN: token} if token is not None else None
    process = subprocess.Popen(fixture("observe", root, phase, mode), stdout=subprocess.PIPE, env=env)
    stack.callback(stop_process, process)
    return process


def read_report(process):
    output, _ = process.communicate(timeout=TIMEOUT)
    require(process.returncode == 0, f"observer exited {process.returncode}")
    return json.loads(output)


def external(root, phase):
    # Start from an ordinary shell independent of the owner and its scope/job.
    run(["/bin/sh", "-c", '"$@"; exit $?', "sh", *fixture("external", root, phase)])


def start_owner(stack, root, mode, unit, token):
    args = fixture("owner", root, unit if mode == "late" else "")
    if token is not None:
        domain = f"{mode}/{os.getuid()}"
        job = root / "owner.plist"
        job.write_bytes(plistlib.dumps({
            "Label": unit, "ProgramArguments": args, "RunAtLoad": True,
            "AbandonProcessGroup": True, "StandardErrorPath": str(root / "owner.err"),
            "LimitLoadToSessionType": "Aqua" if mode == "gui" else "Background",
            "EnvironmentVariables": {STARTUP_TOKEN: token},
        }))
        loaded = False

        def bootout(exception_type, _exception, _traceback):
            try:
                run(["/bin/launchctl", "bootout", f"{domain}/{unit}"], capture_output=True)
            except (subprocess.SubprocessError, OSError) as error:
                # A refused bootstrap did not necessarily load anything. Keep
                # the original failure if cleanup cannot resolve the job.
                if loaded and exception_type is None:
                    raise
                if loaded or not isinstance(error, subprocess.CalledProcessError):
                    print(f"launchd job cleanup failed: {error}", file=sys.stderr)
            if exception_type is not None:
                with suppress(OSError):
                    print((root / "owner.err").read_text(errors="replace"), file=sys.stderr, end="")

        stack.push(bootout)
        run(["/bin/launchctl", "bootstrap", domain, str(job)])
        loaded = True
        return None
    env = None
    if mode != "fallback":
        env = linux_scope_environment()
        stack.callback(subprocess.run, ["/usr/bin/systemctl", "--user", "stop", unit],
                       timeout=TIMEOUT, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    if mode == "early":
        args = scope_command(unit, args)
    process = subprocess.Popen(args, stdin=subprocess.DEVNULL, env=env)
    stack.callback(stop_process, process)
    return process


def qualify(root, mode):
    unit = "cagents-session-" + uuid.uuid4().hex + ("" if MACOS else ".scope")
    token = secrets.token_hex(32) if mode in {"gui", "user"} else None
    with ExitStack() as stack:
        initial = run_observer(stack, root, "first", mode, token)
        external(root, "first")
        if token is not None:
            connect(root, "first", "owner incorrect-proof", expected=b"n")
            require(not (root / "coalition.json").exists(), "invalid proof published a coalition")
        original = start_owner(stack, root, mode, unit, token)
        if token is not None:
            wait_for((root / "transfer-ready").exists, "authenticated launchd startup")
            connect(root, "first", f"owner {token}", expected=b"n")
            run(fixture("transfer", root))
            (root / "sender-exited").touch()
        first = read_report(initial)
        if mode == "early":
            marker = root / "unexpected-exec"
            refused = subprocess.run(scope_command(unit, ["/usr/bin/touch", str(marker)]),
                                     capture_output=True, timeout=TIMEOUT,
                                     env=linux_scope_environment())
            require(refused.returncode != 0 and not marker.exists(),
                    "payload ran when an existing unit made enrollment fail")
        replacement = run_observer(stack, root, "second", mode)
        external(root, "second")
        second = read_report(replacement)
        if original is not None:
            require(original.wait(timeout=TIMEOUT) == 0, "owner exited unsuccessfully")
    hosted, later = first["peers"], second["peers"]
    owner_pid = hosted["owner"]["pid"]
    report = dict(mode=mode, first=first, replacement=second)
    if mode == "early":
        report["required_enrollment_refused_payload"] = True
    print(json.dumps(report, indent=2, sort_keys=True))
    if token is not None:
        require(first["refused_startups"] == 2, "the observer did not reject wrong and replayed proofs")
        require(second["coalition_record"] == first["coalition_record"] == hosted["owner"]["identity"],
                "the replacement did not recover the recorded coalition")
    require(first["observer"] != second["observer"], "observer process was not replaced")
    payload = hosted["child"]
    require(payload["parent"] == later["retained"]["parent"] == later["owner"]["pid"] == owner_pid,
            "the owner was absent before the detached case")
    require(later["detached"]["parent"] != owner_pid, "payload did not reparent")
    require(later["retained"]["pid"] == later["detached"]["pid"] == payload["pid"],
            "observations did not follow the same payload")
    require(payload["identity"] == later["retained"]["identity"] == later["detached"]["identity"],
            "payload identity changed after exec or reparenting")
    require(hosted["external"]["identity"] == later["external"]["identity"],
            "external identity changed during the probe")
    if mode in ("late", "fallback"):
        require(payload["identity"] == hosted["owner"]["identity"] == hosted["external"]["identity"],
                "unenrolled owner or payload unexpectedly had an isolated identity")
    else:
        require(payload["identity"] == hosted["owner"]["identity"] != hosted["external"]["identity"],
                "payload did not inherit the owner's separate launch identity")
    if mode in ("early", "late"):
        require(later["owner"]["identity"].endswith("/" + unit), "owner missed its assigned unit")
    else:
        require(later["owner"]["identity"] == hosted["owner"]["identity"],
                "owner identity changed before release")
    if mode == "early":
        require(payload["identity"].endswith("/" + unit), "payload missed its assigned unit")
    if not MACOS:
        require("/cagents-session-" not in hosted["external"]["identity"],
                "external peer belongs to a Cagents session scope")


def interrupted(signum, _frame):
    raise SystemExit(128 + signum)


def main():
    if len(sys.argv) > 1:
        role = sys.argv[1]
        if role == "observe":
            return observe(Path(sys.argv[2]), sys.argv[3], sys.argv[4])
        if role == "owner":
            return owner(Path(sys.argv[2]), sys.argv[3])
        if role == "retained-owner":
            return retained_owner(Path(sys.argv[2]))
        if role == "child":
            return child(Path(sys.argv[2]), int(sys.argv[3]))
        if role == "external":
            return connect(Path(sys.argv[2]), sys.argv[3], "external")
        if role == "transfer":
            return send_peer(Path(sys.argv[2]))
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--domain", choices=("gui", "user"), default="gui",
                        help="macOS launchd domain to qualify (default: gui)")
    parser.add_argument("--require-no-gui", action="store_true",
                        help="require a macOS Background session without a GUI login")
    args = parser.parse_args()
    if sys.platform not in ("darwin", "linux") or os.geteuid() == 0:
        parser.error("run from a Linux or macOS non-root user session")
    if "CAGENTS_AGENT_AUTHORITY" in os.environ:
        parser.error("use an external user session so the control peer is outside Cagents custody")
    if args.require_no_gui and (not MACOS or args.domain != "user"):
        parser.error("--require-no-gui needs macOS and --domain user")
    for signum in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(signum, interrupted)
    if MACOS:
        gui = subprocess.run(["/bin/launchctl", "print", f"gui/{os.getuid()}"],
                             capture_output=True, timeout=TIMEOUT).returncode == 0
        console_uid = Path("/dev/console").stat().st_uid
        if args.require_no_gui and (gui or console_uid != 0):
            parser.error("a GUI login is present")
        release = run(["/usr/bin/sw_vers", "-productVersion"], capture_output=True, text=True).stdout.strip()
        build = run(["/usr/bin/sw_vers", "-buildVersion"], capture_output=True, text=True).stdout.strip()
        print(json.dumps(dict(release=release, build=build, gui_domain=gui, console_login=console_uid != 0)),
              flush=True)
    for mode in (args.domain, "fallback") if MACOS else ("early", "late", "fallback"):
        with tempfile.TemporaryDirectory(prefix="cagents-identity-", dir="/var/tmp") as directory:
            qualify(Path(directory), mode)


if __name__ == "__main__":
    main()
