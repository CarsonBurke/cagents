"""Q6 hidden-screenshot timing and Q8 idle cost. Usage: followup.py BINARY WORKDIR pipe|nopipe"""

import base64
import io
import os
import subprocess
import sys
import time

from PIL import Image

sys.path.insert(0, os.path.dirname(__file__))
from spikelib import Cdp, Host, log  # noqa: E402

binary, work, mode = sys.argv[1:4]
sock = os.path.join(work, f"cdp-follow-{mode}.sock")
host = Host(binary, os.path.join(work, f"profile-follow-{mode}"), sock if mode == "pipe" else None,
            {"CAGENTS_SPIKE_PAINTS": "1"} if mode == "pipe" else {},
            ["--remote-debugging-pipe"] if mode == "pipe" else [])


def page(name, color):
    return f"data:text/html,<title>{name}</title><body style='background:{color}'>{name}"


def tree():
    pids = []
    for entry in os.listdir("/proc"):
        if entry.isdigit():
            try:
                with open(f"/proc/{entry}/stat") as f:
                    fields = f.read().rsplit(")", 1)[1].split()
                if int(fields[2]) == host.proc.pid:  # pgid
                    pids.append(int(entry))
            except OSError:
                pass
    return pids


def cpu_and_pss(seconds):
    def ticks():
        total = 0
        for pid in tree():
            try:
                with open(f"/proc/{pid}/stat") as f:
                    fields = f.read().rsplit(")", 1)[1].split()
                total += int(fields[11]) + int(fields[12])
            except OSError:
                pass
        return total
    start = ticks()
    time.sleep(seconds)
    used = (ticks() - start) / os.sysconf("SC_CLK_TCK")
    pss = 0
    for pid in tree():
        try:
            with open(f"/proc/{pid}/smaps_rollup") as f:
                for line in f:
                    if line.startswith("Pss:"):
                        pss += int(line.split()[1])
        except OSError:
            pass
    return used, pss / 1024, len(tree())


host.open(1, page("p1", "red"), "lineage-a")
host.open(2, page("p2", "green"), "lineage-a")
for pane in (1, 2):
    host.wait_event(lambda e, p=pane: e["type"] == "loading" and e["pane"] == p and not e["loading"], 30)
time.sleep(6)
used, pss, n = cpu_and_pss(10)
log(f"IDLE {mode}, no client: cpu {used:.2f}s over 10s, PSS {pss:.0f} MiB across {n} processes")
if mode != "pipe":
    host.quit()
    sys.exit()

cdp = Cdp(sock)
cdp.print_events = False
tid = {i["title"]: i["targetId"] for i in cdp.call("Target.getTargets", show=False)["result"]["targetInfos"] if i["type"] == "page"}
sessions = {t: cdp.call("Target.attachToTarget", {"targetId": i, "flatten": True}, show=False)["result"]["sessionId"] for t, i in tid.items()}
for s in sessions.values():
    cdp.call("Runtime.enable", session=s, show=False)
    cdp.call("Page.enable", session=s, show=False)
used, pss, n = cpu_and_pss(10)
log(f"IDLE pipe, client attached to both (Runtime+Page enabled): cpu {used:.2f}s over 10s, PSS {pss:.0f} MiB")


def shot(session, label, timeout=15):
    start = time.monotonic()
    r = cdp.call("Page.captureScreenshot", {"format": "png"}, session, timeout=timeout, show=False)
    took = time.monotonic() - start
    if not r or "result" not in r:
        log(f"  SHOT {label}: {r} after {took:.2f}s")
        return
    image = Image.open(io.BytesIO(base64.b64decode(r["result"]["data"]))).convert("RGB")
    log(f"  SHOT {label}: {took:.2f}s size={image.size} px={image.getpixel((50, 50))}")


log("--- hidden pane, content changed while hidden")
host.hide(1, True)
time.sleep(1)
cdp.call("Runtime.evaluate", {"expression": "document.body.style.background='blue'"}, sessions["p1"], show=False)
time.sleep(0.5)
shot(sessions["p1"], "p1 hidden, changed to blue")
shot(sessions["p1"], "p1 hidden, again")
log("--- hidden pane, no change")
host.hide(2, True)
time.sleep(1)
shot(sessions["p2"], "p2 hidden, unchanged (green)")
used, pss, n = cpu_and_pss(10)
log(f"IDLE pipe, both hidden, attached: cpu {used:.2f}s over 10s")
log("--- pane opened hidden, never painted")
host.open(3, page("p3", "orange"), "lineage-b", hidden=True)
host.wait_event(lambda e: e["type"] == "loading" and e["pane"] == 3 and not e["loading"], 30)
time.sleep(1)
infos = cdp.call("Target.getTargets", show=False)["result"]["targetInfos"]
t3 = next(i["targetId"] for i in infos if i["title"] == "p3")
s3 = cdp.call("Target.attachToTarget", {"targetId": t3, "flatten": True}, show=False)["result"]["sessionId"]
shot(s3, "p3 opened hidden")
cdp.call("Runtime.evaluate", {"expression": "document.visibilityState"}, s3)
log("--- createTarget, then the virtual desktop")
cdp.call("Target.createTarget", {"url": page("made-by-cdp", "purple")})
time.sleep(3)
out = os.path.join(work, "desktop-after-createTarget.png")
result = subprocess.run(["timeout", "15", "spectacle", "-b", "-n", "-f", "-o", out], capture_output=True, text=True)
log("spectacle:", result.returncode, result.stderr[-300:])
if os.path.exists(out):
    image = Image.open(out).convert("RGB")
    purple = sum(1 for p in image.getdata() if p == (128, 0, 128))
    log(f"desktop {image.size}: purple pixels {purple}")
host.quit()
