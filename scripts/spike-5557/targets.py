"""Q1-Q4: does the pipe work, which targets and contexts appear, and how a
pane maps to its target. Usage: targets.py BINARY WORKDIR MODE
MODE: argv | switch | none | port"""

import json
import os
import sys
import time
import urllib.request

sys.path.insert(0, os.path.dirname(__file__))
from spikelib import Cdp, Host, log  # noqa: E402

binary, work, mode = sys.argv[1:4]
sock = os.path.join(work, f"cdp-{mode}.sock")
env = {"CAGENTS_SPIKE_PROBE": "1"}
args = []
if mode == "argv":
    args = ["--remote-debugging-pipe"]
elif mode == "switch":
    env["CAGENTS_SPIKE_CDP_SWITCH"] = "remote-debugging-pipe"
elif mode == "port":
    env["CAGENTS_SPIKE_CDP_SWITCH"] = "remote-debugging-port=9555"

host = Host(binary, os.path.join(work, f"profile-{mode}"), sock if mode != "port" else None, env, args)
log("host ready, pid", host.proc.pid)


def page(name):
    return f"data:text/html,<title>{name}</title><h1>{name}</h1>"


host.open(1, page("person-1"))
host.open(2, page("agentA-2"), profile="lineage-a")
host.open(3, page("agentA-3"), profile="lineage-a")
host.open(4, page("agentB-4"), profile="lineage-b")
for pane in (1, 2, 3, 4):
    host.wait_event(lambda e, p=pane: e["type"] == "loading" and e["pane"] == p and not e["loading"], 30)
time.sleep(1)

if mode == "port":
    for path in ("/json/version", "/json/list"):
        try:
            body = urllib.request.urlopen(f"http://127.0.0.1:9555{path}", timeout=5).read().decode()
            log(f"GET {path} ->", body[:1500])
        except Exception as error:  # noqa: BLE001
            log(f"GET {path} failed:", error)
    host.quit()
    sys.exit()

cdp = Cdp(sock)
version = cdp.call("Browser.getVersion", timeout=5)
if version is None:
    log("NO ANSWER on the pipe")
    host.quit()
    sys.exit()
targets = cdp.call("Target.getTargets", show=False)
for info in targets["result"]["targetInfos"]:
    log("target:", json.dumps(info))
cdp.call("Target.getBrowserContexts")
cdp.call("Target.getTargetInfo")
cdp.call("Target.setDiscoverTargets", {"discover": True})
time.sleep(0.5)
# A pane opened after discovery starts, and one closed.
host.open(5, page("agentA-5"), profile="lineage-a")
host.wait_event(lambda e: e["type"] == "loading" and e["pane"] == 5 and not e["loading"], 30)
time.sleep(0.5)
host.close(5)
host.wait_event(lambda e: e["type"] == "closed" and e["pane"] == 5, 10)
time.sleep(0.5)
# Re-list to check stability of ids.
again = cdp.call("Target.getTargets", show=False)
for info in again["result"]["targetInfos"]:
    log("target again:", info["targetId"], info["type"], info.get("browserContextId"), info["title"])
host.quit()
