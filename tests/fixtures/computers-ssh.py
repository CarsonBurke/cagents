#!/usr/bin/python3 -I
"""ssh between the computers of scripts/prove-update: every host is another private user here.

Installed as ROOT/bin/ssh. ROOT/computers.json names each host's environment, and a file
ROOT/asleep/HOST makes that one unreachable. The command runs in place of this process, whose
ID and start time ROOT/ssh.log keeps, so that a connection can be cut from outside.

With a file ROOT/apart it runs below the user's service manager instead, as it would below sshd:
a background service takes what descends from another one for an agent's program.
"""
import json
import os
from pathlib import Path
import sys

WITH_VALUE = {"-o", "-p", "-l", "-i", "-F", "-E", "-O", "-W", "-S"}
MARKER = ".cagents-fixture-root"


def refuse(why):
    print(f"ssh: {why}", file=sys.stderr)
    sys.exit(255)


def main():
    root = Path(__file__).resolve().parent.parent
    computers = json.loads((root / "computers.json").read_text(encoding="utf-8"))
    if sys.argv[1:2] == ["--there"]:
        host, command = sys.argv[2:]
        run(root, host, computers[host], command)
    words, options = sys.argv[1:], {}
    while words and words[0].startswith("-"):
        option = words.pop(0)
        if option == "--":
            break
        if option in WITH_VALUE and words:
            options[option] = words.pop(0)
    if not words:
        refuse("usage: ssh [options] [--] host [command]")
    host = words.pop(0)
    if host not in computers:
        refuse(f"Could not resolve hostname {host}: Name or service not known")
    refuse_if_asleep(root, host)
    if "-O" in options:
        sys.exit(0)  # there is no shared connection to look after
    if "-W" in options or not words:
        refuse("this one only runs a command")
    there = Path(computers[host]["CAGENTS_REHEARSAL_ROOT"]).resolve()
    if not (there / MARKER).is_file() or there.parent != root.parent:
        refuse(f"{there} is no private user beside this one")
    if (root / "apart").exists():
        manager = {"PATH": "/usr/bin:/bin", "XDG_RUNTIME_DIR": f"/run/user/{os.getuid()}"}
        os.execve("/usr/bin/systemd-run", ["systemd-run", "--user", "--quiet", "--collect", "--wait", "--pipe",
                                           "--expand-environment=no", "--", str(Path(__file__).resolve()),
                                           "--there", host, " ".join(words)], manager)
    run(root, host, computers[host], " ".join(words))


def refuse_if_asleep(root, host):
    if (root / "asleep" / host).exists():
        refuse(f"connect to host {host} port 22: No route to host")


def run(root, host, computer, command):
    started = Path("/proc/self/stat").read_text().rpartition(")")[2].split()[19]
    with open(root / "ssh.log", "a", encoding="utf-8") as log:
        log.write(f"{host} {os.getpid()} {started}\n")
    # Whoever put it to sleep meanwhile may have read the log before this line was there.
    refuse_if_asleep(root, host)
    os.chdir(computer["HOME"])
    os.execve("/bin/sh", ["/bin/sh", "-c", command], computer)


if __name__ == "__main__":
    main()
