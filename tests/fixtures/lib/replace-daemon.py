#!/usr/bin/python3
"""Replace a native-evidence session's daemon with one a library stands before.

    python3 -I replace-daemon.py RUNTIME LIBRARY LOG [NAME=VALUE...]

RUNTIME is the session's runtime directory, by which its daemon is known. The
new one runs the same executable in the same environment, with LIBRARY
preloaded and each NAME set, and writes to LOG. Prints `daemon PID`.
"""
import os
import signal
import subprocess
import sys
import time

runtime, library, log, *settings = sys.argv[1:]
wanted = f"XDG_RUNTIME_DIR={runtime}".encode()


def daemon():
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            environ = open(f"/proc/{pid}/environ", "rb").read().split(b"\0")
            exe = os.readlink(f"/proc/{pid}/exe")
            # Its helpers are the same executable with arguments.
            alone = open(f"/proc/{pid}/cmdline", "rb").read().count(b"\0") == 1
            if os.path.basename(exe) == "cagentsd" and alone and wanted in environ:
                return int(pid), environ, exe, os.readlink(f"/proc/{pid}/cwd")
        except OSError:
            continue


pid, environ, exe, cwd = daemon() or sys.exit("no daemon runs in this session")
env = dict(e.split(b"=", 1) for e in environ if b"=" in e)
env[b"LD_PRELOAD"] = library.encode()
env.update(setting.encode().split(b"=", 1) for setting in settings)
# The app starts a daemon of its own as soon as it misses this one.
for attempt in range(8):
    if found := daemon():
        os.kill(found[0], signal.SIGKILL if attempt else signal.SIGTERM)
        for _ in range(6000):
            if not os.path.exists(f"/proc/{found[0]}"):
                break
            time.sleep(.005)
        else:
            sys.exit("the session's daemon didn't stop")
    ours = subprocess.Popen([exe], env=env, cwd=cwd, start_new_session=True, stdin=subprocess.DEVNULL,
                            stdout=open(log, "a"), stderr=subprocess.STDOUT)
    time.sleep(2)
    if ours.poll() is None:
        print("daemon", ours.pid)
        break
else:
    sys.exit("another daemon always came first")
