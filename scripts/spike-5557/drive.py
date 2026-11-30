"""Q5-Q7: sessions, input, screenshots by pane state, createTarget.
Usage: drive.py BINARY WORKDIR"""

import base64
import io
import os
import sys
import time
import urllib.parse

from PIL import Image

sys.path.insert(0, os.path.dirname(__file__))
from spikelib import Cdp, Host, log  # noqa: E402

binary, work = sys.argv[1:3]
sock = os.path.join(work, "cdp-drive.sock")
host = Host(binary, os.path.join(work, "profile-drive"), sock,
            {"CAGENTS_SPIKE_PAINTS": "1"}, ["--remote-debugging-pipe"])


def page(name, rgb):
    html = (f"<title>{name}</title><body style='margin:0;background:rgb{rgb}'>"
            "<input id=i style='position:absolute;left:10px;top:10px;width:200px;height:30px'>"
            "<div id=c style='position:absolute;left:300px;top:300px;width:200px;height:200px;background:black'></div>"
            "<script>window.clicks=[];document.addEventListener('click',e=>clicks.push([e.clientX,e.clientY,e.isTrusted]));"
            "window.raf=0;(function f(){raf++;requestAnimationFrame(f)})();</script>")
    return "data:text/html," + urllib.parse.quote(html)


panes = {1: ("person-1", (255, 0, 0), None), 2: ("agentA-2", (0, 255, 0), "lineage-a"),
         3: ("agentA-3", (0, 0, 255), "lineage-a"), 4: ("agentB-4", (255, 255, 0), "lineage-b")}
for pane, (name, rgb, profile) in panes.items():
    host.open(pane, page(name, rgb), profile)
for pane in panes:
    host.wait_event(lambda e, p=pane: e["type"] == "loading" and e["pane"] == p and not e["loading"], 30)
time.sleep(1)
cdp = Cdp(sock)
cdp.print_events = False
infos = cdp.call("Target.getTargets", show=False)["result"]["targetInfos"]
tid = {i["title"]: i["targetId"] for i in infos if i["type"] == "page"}
log("targets by title:", tid)


def attach(title):
    r = cdp.call("Target.attachToTarget", {"targetId": tid[title], "flatten": True})
    return r["result"]["sessionId"]


def ev(session, expr, show=True):
    r = cdp.call("Runtime.evaluate", {"expression": expr, "returnByValue": True}, session, show=False)
    value = r and r.get("result", {}).get("result", {}).get("value")
    if show:
        log(f"  eval@{session[:8]} {expr[:60]!r} =", value if r else "TIMEOUT")
    return value


def shot(session, label, timeout=8):
    start = time.monotonic()
    r = cdp.call("Page.captureScreenshot", {"format": "png"}, session, timeout=timeout, show=False)
    took = time.monotonic() - start
    if r is None:
        log(f"  SHOT {label}: no answer within {timeout}s")
        return None
    if "error" in r:
        log(f"  SHOT {label}: error {r['error']} after {took:.2f}s")
        return None
    image = Image.open(io.BytesIO(base64.b64decode(r["result"]["data"]))).convert("RGB")
    log(f"  SHOT {label}: {took:.2f}s size={image.size} px(100,100)={image.getpixel((100, 100))} px(400,400)={image.getpixel((400, 400)) if image.size[0] > 400 and image.size[1] > 400 else None}")
    return image


def count(method, session, since):
    return sum(1 for e in cdp.events[since:] if e.get("method") == method and e.get("sessionId") == session)


log("===== Q5: two flat sessions on agentA-2")
s1, s2 = attach("agentA-2"), attach("agentA-2")
log("s1", s1, "s2", s2)
mark = len(cdp.events)
cdp.call("Runtime.enable", session=s1, show=False)
ev(s2, "console.log('from-s2'), 1")
time.sleep(0.3)
log("consoleAPICalled: s1", count("Runtime.consoleAPICalled", s1, mark), "s2", count("Runtime.consoleAPICalled", s2, mark))
mark = len(cdp.events)
cdp.call("Network.enable", session=s1)
cdp.call("Page.enable", session=s2)
cdp.call("Page.navigate", {"url": page("agentA-2", (0, 255, 0))}, session=s2)
cdp.wait_event("Page.loadEventFired", s2, 10, mark)
time.sleep(0.3)
log("requestWillBeSent: s1", count("Network.requestWillBeSent", s1, mark), "s2", count("Network.requestWillBeSent", s2, mark),
    "| loadEventFired: s1", count("Page.loadEventFired", s1, mark), "s2", count("Page.loadEventFired", s2, mark))
ev(s1, "innerWidth+'x'+innerHeight")
cdp.call("Emulation.setDeviceMetricsOverride", {"width": 400, "height": 300, "deviceScaleFactor": 1, "mobile": False}, s1)
ev(s1, "innerWidth+'x'+innerHeight")
ev(s2, "innerWidth+'x'+innerHeight")
shot(s2, "s2 while s1 emulates 400x300")
cdp.call("Target.detachFromTarget", {"sessionId": s1})
time.sleep(0.3)
ev(s2, "innerWidth+'x'+innerHeight")
log("--- input via s2")
for kind in ("mouseMoved", "mousePressed", "mouseReleased"):
    cdp.call("Input.dispatchMouseEvent", {"type": kind, "x": 350, "y": 350, "button": "left", "clickCount": 1}, s2, show=False)
ev(s2, "JSON.stringify(clicks)")
for kind in ("mousePressed", "mouseReleased"):
    cdp.call("Input.dispatchMouseEvent", {"type": kind, "x": 50, "y": 20, "button": "left", "clickCount": 1}, s2, show=False)
ev(s2, "document.activeElement.id")
cdp.call("Input.dispatchKeyEvent", {"type": "keyDown", "key": "x", "code": "KeyX", "text": "x", "windowsVirtualKeyCode": 88}, s2, show=False)
cdp.call("Input.dispatchKeyEvent", {"type": "keyUp", "key": "x", "code": "KeyX", "windowsVirtualKeyCode": 88}, s2, show=False)
cdp.call("Input.insertText", {"text": "yz"}, s2, show=False)
ev(s2, "document.getElementById('i').value")
shot(s2, "agentA-2 (expect green)")

log("===== Q6: screenshots of agentA-3 by state")
s3 = attach("agentA-3")
cdp.call("Page.enable", session=s3, show=False)
shot(s3, "(a) shown, frames released (expect blue)")
host.auto_release[3] = False
time.sleep(1)
ev(s3, "document.body.style.background='rgb(0,128,128)'; raf")
time.sleep(0.5)
shot(s3, "(b) not hidden, UI never releases frames (expect teal)")
log("  frames sent to UI so far:", host.frames)
time.sleep(1.5)
ev(s3, "raf")
host.hide(3, True)
time.sleep(1)
ev(s3, "document.body.style.background='rgb(128,0,128)'; raf")
time.sleep(1)
ev(s3, "raf")
pending = cdp.send("Page.captureScreenshot", {"format": "png"}, s3)
t_hidden = time.monotonic()
time.sleep(8)
log(f"  (c) hidden: screenshot answered within 8s? {pending in cdp.results}")
log("--- unhide agentA-3")
host.auto_release[3] = True
host.hide(3, False)
deadline = time.monotonic() + 10
while pending not in cdp.results and time.monotonic() < deadline:
    time.sleep(0.1)
if pending in cdp.results:
    r = cdp.results.pop(pending)
    if "result" in r:
        image = Image.open(io.BytesIO(base64.b64decode(r["result"]["data"]))).convert("RGB")
        log(f"  (c) hidden shot answered {time.monotonic() - t_hidden:.2f}s after request (after unhide): px={image.getpixel((100, 100))} (purple=128,0,128)")
    else:
        log("  (c) hidden shot answered with", r)
else:
    log("  (c) hidden shot still unanswered 10s after unhide")
shot(s3, "after unhide (expect purple)")
log("--- (d) host size 800x600 instead of 1280x800")
host.resize(3, 800, 600)
time.sleep(1)
ev(s3, "innerWidth+'x'+innerHeight")
shot(s3, "(d) resized 800x600")
log("--- Q6/Q8: hidden panes, attached (agentA-3) vs not (agentB-4)")
host.hide(3, True)
host.hide(4, True)
time.sleep(1)
r0 = (ev(s3, "raf", False),)
time.sleep(3)
log("  agentA-3 raf over 3s hidden+attached:", r0[0], "->", ev(s3, "raf", False))
cdp.call("Page.startScreencast", {"format": "png", "everyNthFrame": 1}, s3)
time.sleep(2)
log("  screencastFrame events while hidden:", count("Page.screencastFrame", s3, 0))
cdp.call("Page.stopScreencast", session=s3)
host.hide(3, False)
host.hide(4, False)
time.sleep(1)
log("  other panes' pixels check:")
for title in ("person-1", "agentB-4"):
    s = attach(title)
    shot(s, title)
    cdp.call("Target.detachFromTarget", {"sessionId": s}, show=False)

log("===== Q7: createTarget / closeTarget")
cdp.print_events = True
cdp.call("Target.setDiscoverTargets", {"discover": True}, show=False)
time.sleep(0.3)
contexts = {i["title"]: i["browserContextId"] for i in infos if i["type"] == "page"}
r = cdp.call("Target.createTarget", {"url": "about:blank"}, timeout=10)
time.sleep(2)
r2 = cdp.call("Target.createTarget", {"url": "about:blank", "browserContextId": contexts["agentA-3"]}, timeout=10)
time.sleep(2)
r3 = cdp.call("Target.createBrowserContext", timeout=10)
if r3 and "result" in r3:
    cdp.call("Target.createTarget", {"url": "about:blank", "browserContextId": r3["result"]["browserContextId"]}, timeout=10)
    time.sleep(2)
cdp.print_events = False
for i in cdp.call("Target.getTargets", show=False)["result"]["targetInfos"]:
    log("  target:", i["targetId"], i["type"], i.get("browserContextId"), i["title"][:40], i["url"][:40])
cdp.print_events = True
for result in (r, r2):
    if result and "result" in result:
        cdp.call("Target.closeTarget", {"targetId": result["result"]["targetId"]})
time.sleep(1)
log("--- closeTarget on pane 4 (agentB-4)")
cdp.call("Target.closeTarget", {"targetId": tid["agentB-4"]})
time.sleep(2)
log("host events for pane 4 since:", [e["type"] for e in host.events if e.get("pane") == 4][-5:])
cdp.print_events = False
host.quit()
