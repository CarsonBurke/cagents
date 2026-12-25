#!/usr/bin/python3 -I
"""ssh between the computers of scripts/prove-update: every host is another private user here.

Installed as ROOT/bin/ssh. ROOT/computers.json names each host's environment, and a file
ROOT/asleep/HOST makes that one unreachable. The command runs in place of this process, whose
ID and start time ROOT/ssh.log keeps, so that a connection can be cut from outside.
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
    computers = json.loads((root / "computers.json").read_text(encoding="utf-8"))
    if host not in computers:
        refuse(f"Could not resolve hostname {host}: Name or service not known")
    if (root / "asleep" / host).exists():
        refuse(f"connect to host {host} port 22: No route to host")
    if "-O" in options:
        sys.exit(0)  # there is no shared connection to look after
    if "-W" in options or not words:
        refuse("this one only runs a command")
    there = Path(computers[host]["CAGENTS_REHEARSAL_ROOT"]).resolve()
    if not (there / MARKER).is_file() or there.parent != root.parent:
        refuse(f"{there} is no private user beside this one")
    started = Path("/proc/self/stat").read_text().rpartition(")")[2].split()[19]
    with open(root / "ssh.log", "a", encoding="utf-8") as log:
        log.write(f"{host} {os.getpid()} {started}\n")
    os.chdir(computers[host]["HOME"])
    os.execve("/bin/sh", ["/bin/sh", "-c", " ".join(words)], computers[host])


if __name__ == "__main__":
    main()
