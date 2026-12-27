#!/usr/bin/python3 -I
"""Memory and idle CPU of every process an app runs from BENCH_DIR/apps/APP.

Memory is PSS plus its share of swap, so memory that processes share counts
once. Shells and the commands in terminals aren't the app's, so they are left
out; what the graphics driver holds for the app is reported apart."""
import argparse
import json
import os
import re
import time


def read(path):
    try:
        with open(path, "rb") as file:
            return file.read().decode("utf-8", "replace")
    except OSError:
        return ""


def processes(prefix):
    """The CPU ticks used so far by each process whose program is under PREFIX."""
    found = {}
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            program = os.readlink(f"/proc/{pid}/exe")
        except OSError:
            continue
        fields = read(f"/proc/{pid}/stat").rpartition(")")[2].split()
        if program.startswith(prefix) and fields:
            found[pid] = int(fields[11]) + int(fields[12])
    return found


def memory(pid):
    fields = re.findall(r"^(\w+):\s+(\d+) kB$", read(f"/proc/{pid}/smaps_rollup"), re.M)
    return {name: int(size) for name, size in fields}


def graphics(pid):
    """Each of the process's graphics clients, with the KiB it holds."""
    clients = {}
    try:
        descriptors = os.listdir(f"/proc/{pid}/fdinfo")
    except OSError:
        return clients
    for descriptor in descriptors:
        fields = dict(line.split(":", 1) for line in read(f"/proc/{pid}/fdinfo/{descriptor}").splitlines()
                      if ":" in line)
        if "drm-client-id" in fields:
            clients[fields.get("drm-pdev"), fields["drm-client-id"]] = sum(
                int(fields[name].split()[0]) for name in ("drm-memory-vram", "drm-memory-gtt") if name in fields)
    return clients


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("bench")
    parser.add_argument("app")
    parser.add_argument("--seconds", type=float, default=30, help="how long to count CPU time")
    parser.add_argument("--label", default="")
    parser.add_argument("--round", type=int, default=1)
    options = parser.parse_args()
    prefix = os.path.join(os.path.realpath(options.bench), "apps", options.app, "")

    before, started = processes(prefix), time.monotonic()
    sizes = [memory(pid) for pid in before]
    clients = {}
    for pid in before:
        clients.update(graphics(pid))
    time.sleep(options.seconds)
    ticks = sum(used - before.get(pid, 0) for pid, used in processes(prefix).items())
    elapsed = time.monotonic() - started

    def mebibytes(name):
        return round(sum(size.get(name, 0) for size in sizes) / 1024)

    print(json.dumps({
        "round": options.round, "step": options.label, "app": options.app, "processes": len(before),
        "pss_mib": mebibytes("Pss"), "swap_mib": mebibytes("SwapPss"), "graphics_mib": round(sum(clients.values()) / 1024),
        "cpu_percent_of_core": round(100 * ticks / os.sysconf("SC_CLK_TCK") / elapsed, 2)}))


if __name__ == "__main__":
    main()
