#!/usr/bin/env python3
"""Static inspector mockups, rendered over a native capture of origin/main.

Run from the repository root of a checkout:

    /usr/bin/python3 -I mockups/inspector/src/build.py

It writes mockups/inspector/*.webp. Every value below comes from the code at
cf92059d6a: sizes from src/design.rs, src/design/{space,list,typography}.rs,
colors from src/design/color.rs over the cosmic-dark palette (sampled from the
native capture where the code mixes them), icons from
crates/cagents-ui-kit/src/icons. Nothing here is product code.
"""

import pathlib
import subprocess
import sys
import tempfile

HERE = pathlib.Path(__file__).resolve().parent
OUT = HERE.parent
ROOT = HERE.parents[2]
ICONS = ROOT / "crates/cagents-ui-kit/src/icons"
CHROME = "/usr/bin/chromium"

# The native capture: 1500x900, Dark theme. The inspector occupies
# x 1110..1499 (its rule at 1110), y 45..874 (between the pane header's rule
# and the status bar's).
PANEL = dict(left=1110, top=45, width=388, height=830)


def icon(name, size=16, color="currentColor", cls=""):
    svg = (ICONS / f"{name}.svg").read_text().strip()
    if "<mask" in svg:
        # The mask's own black and white must stay; the shape takes its fill
        # from the root.
        svg = svg.replace("<svg ", f'<svg fill="{color}" ', 1)
    else:
        svg = svg.replace('stroke="black"', f'stroke="{color}"').replace(
            'fill="black"', f'fill="{color}"'
        )
    svg = svg.replace('<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" ', '<svg xmlns="http://www.w3.org/2000/svg" ', 1)
    svg = svg.replace("<svg ", f'<svg class="ic {cls}" width="{size}" height="{size}" ', 1)
    return svg


# Colors: cosmic-dark, as the app paints them (src/design/color.rs).
CSS_VARS = """
:root {
  --base: #1b1b1b;            /* design::base: the pane */
  --primary: #282828;         /* Container::Primary: Projects' surface */
  --on: #e6e6e6;              /* container.on */
  --muted: rgba(230,230,230,.88);   /* muted_color: on at 0.88 */
  --icon: #b0b0b0;            /* muted_icon_color: mix(base, on, 0.72) */
  --faint: #9a9a9a;           /* faint_color: mix(base, on, 0.62) */
  --rule: #3e3e3e;            /* design::rule */
  --hair: #2f2f2f;            /* hairline: mix(base, on, 0.096) */
  --hair-p: #363636;          /* hairline on the primary surface */
  --selected: #2f2f2f;        /* a selected row on the pane */
  --selected-p: #373737;      /* a selected row on the primary surface */
  --hover-p: #303030;
  --pill: #343434;            /* count_badge, neutral */
  --pill-p: #3a3a3a;
  --sunken: #131313;          /* a field */
  --accent: #63d0df;
  --success: #92cf9c;
  --danger: #fda1a0;
  --warning: #f7e062;
  --merged: #a371f7;
}
"""

BASE_CSS = CSS_VARS + """
* { box-sizing: border-box; margin: 0; padding: 0; }
html, body { width: 1500px; height: 900px; overflow: hidden; background: #000; }
body { font-family: "Open Sans", sans-serif; font-size: 13px; line-height: 18px;
       color: var(--on); -webkit-font-smoothing: antialiased; position: relative; }
.ic { display: block; flex: none; }
.backdrop { position: absolute; inset: 0; width: 1500px; height: 900px; }
.panel { position: absolute; left: %(left)dpx; top: %(top)dpx; width: %(width)dpx;
         height: %(height)dpx; overflow: hidden; }
.label { color: var(--on); white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.caption { font-size: 11px; line-height: 14px; color: var(--muted); white-space: nowrap; }
.faint { color: var(--faint); }
.sechead { font-size: 12px; line-height: 16px; font-weight: 600; color: var(--muted); }
.pill { display: inline-flex; align-items: center; justify-content: center; min-width: 16px;
        height: 16px; padding: 0 5px; border-radius: 8px; background: var(--pill);
        font-size: 10.5px; font-weight: 600; color: var(--muted); line-height: 16px; }
.num { font-variant-numeric: tabular-nums; }
.add { color: var(--success); } .del { color: var(--danger); }

/* The MOCKUP tag and caption, drawn over the transcript's empty area. */
.tag { position: absolute; left: 326px; top: 430px; width: 720px; padding: 18px 20px;
       border-radius: 14px; background: rgba(255, 196, 0, .08);
       border: 1.5px dashed rgba(255, 196, 0, .65); color: #f2e6c4; }
.tag b.m { display: inline-block; font-size: 13px; letter-spacing: .14em; font-weight: 800;
           color: #1b1b1b; background: #ffc400; border-radius: 5px; padding: 2px 8px;
           margin-right: 10px; }
.tag h1 { font-size: 18px; line-height: 26px; font-weight: 700; display: inline; color: #fff; }
.tag p { margin-top: 10px; font-size: 13px; line-height: 19px; color: #d9d2bf; }
.tag ul { margin: 8px 0 0 18px; font-size: 12.5px; line-height: 19px; color: #d9d2bf; }
.tag .src { margin-top: 10px; font-size: 11px; color: #a79f8a; }
""" % PANEL


def page(body, css=""):
    return f"""<!doctype html><html><head><meta charset="utf-8"><style>{BASE_CSS}{css}</style>
</head><body>{body}</body></html>"""


def tag(title, lines, note=""):
    items = "".join(f"<li>{line}</li>" for line in lines)
    src = f'<div class="src">{note}</div>' if note else ""
    return f"""<div class="tag"><b class="m">MOCKUP</b><h1>{title}</h1>
<ul>{items}</ul>{src}</div>"""


# Shared fixture data: tests/fixtures/conversation-work.py, as the native
# capture shows it.
WORK = [
    # (kind, title, number, state, marks, uncommitted)
    ("worktree", "docs/locale-notes", None, None, [], True),
    ("pr", "Key the response cache by locale", 41, "open", ["failed", "review"], True),
    ("pr", "Count cache misses per locale", 44, "merged", [], False),
    ("pr", "Bound the retry budget", 38, "open", ["passed", "approved"], False),
    ("pr", "Drop the legacy cache flag", 35, "merged", [], False),
]
MENTIONED = [
    ("pr", "Read the locale from Accept-Language", 29, "closed", [], False),
    ("pr", "Fall back to the default locale", 12, "merged", [], False),
]


def state_glyph(state, size=16):
    return {
        "open": icon("pull-request", size, "var(--success)"),
        "merged": icon("merged-pull-request", size, "var(--merged)"),
        "closed": icon("closed-pull-request", size, "var(--danger)"),
        "draft": icon("draft-pull-request", size, "var(--icon)"),
    }[state]


def marks(names, size=12):
    out = []
    for name in names:
        if name == "failed":
            out.append(icon("error", size, "var(--danger)"))
        elif name == "passed":
            out.append(icon("check", size, "var(--success)"))
        elif name == "running":
            out.append(icon("check-running", size, "var(--accent)"))
        elif name == "approved":
            out.append(icon("review-approved", size, "var(--success)"))
        elif name == "review":
            out.append(icon("comment", size, "var(--icon)"))
    return "".join(out)


def uncommitted_mark(size=12):
    return icon("changes", size, "var(--icon)")


# ---------------------------------------------------------------------------
# Direction A: borderless. Same sections and rows; the rules go, the panel
# takes Projects' surface, sections separate by air.
# ---------------------------------------------------------------------------

A_CSS = """
.a { background: var(--primary); }
.a .activity { height: 43px; display: flex; align-items: center; padding: 0 8px 0 16px; gap: 8px; }
.a .activity .text { flex: 1; min-width: 0; }
.a .toggle { width: 30px; height: 30px; border-radius: 6px; display: grid; place-items: center;
             background: rgba(99,208,223,.14); }
.a .sec { padding: 0 8px; }
.a .sec + .sec { margin-top: 12px; }
.a .head { height: 28px; margin: 2px 0; display: flex; align-items: center; gap: 8px; padding: 0 8px; }
.a .head .grow { flex: 1; display: flex; align-items: center; gap: 4px; }
.a .row { display: flex; align-items: center; gap: 8px; padding: 0 8px; border-radius: 6px; height: 32px; }
.a .row.two { height: 44px; }
.a .row.sel { background: var(--selected-p); }
.a .row .txt { flex: 1; min-width: 0; }
.a .row .end { display: flex; gap: 4px; align-items: center; }
.a .seg { display: flex; gap: 2px; background: var(--pill-p); border-radius: 6px; padding: 2px; }
.a .seg > span { width: 20px; height: 20px; border-radius: 4px; display: grid; place-items: center; }
.a .seg > span.on { background: #4a4a4a; }
.a .tabs { display: flex; gap: 4px; padding: 6px 8px 4px; }
.a .tabs > span { padding: 3px 10px; border-radius: 6px; color: var(--muted); display: flex; gap: 6px; align-items: center; }
.a .tabs > span.on { background: var(--selected-p); color: var(--on); }
.a .commit { position: absolute; left: 0; right: 0; bottom: 0; padding: 8px; display: flex; flex-direction: column; gap: 8px; }
.a .field { height: 30px; border-radius: 6px; background: var(--sunken); color: var(--faint); padding: 6px 10px; }
.a .btnrow { display: flex; justify-content: space-between; align-items: center; }
.a .btn { height: 28px; padding: 0 30px; border-radius: 6px; background: #303030; color: var(--faint);
          display: flex; gap: 6px; align-items: center; }
"""


def a_row(item, selected=False):
    kind, title, number, state, mk, unc = item
    if kind == "worktree":
        glyph = icon("worktree", 16, "var(--icon)")
        txt = f'<div class="label">{title}</div>'
        cls = "row"
    else:
        glyph = state_glyph(state)
        second = f"#{number}" + (" · Merged" if state == "merged" else " · Closed" if state == "closed" else "")
        txt = f'<div class="label">{title}</div><div class="caption">{second}</div>'
        cls = "row two"
    end = marks(mk) + (uncommitted_mark() if unc else "")
    sel = " sel" if selected else ""
    return f'<div class="{cls}{sel}">{glyph}<div class="txt">{txt}</div><div class="end">{end}</div></div>'


def a_head(title, count=None, open_=True, extra=""):
    chev = icon("chevron-down" if open_ else "chevron-right", 12, "var(--icon)")
    pill = f'<span class="pill">{count}</span>' if count is not None else ""
    return (f'<div class="head"><span style="width:16px;display:grid;place-items:center">{chev}</span>'
            f'<div class="grow"><span class="sechead">{title}</span>{pill}</div>{extra}</div>')


def direction_a():
    work = "".join(a_row(item, item[2] == 41) for item in WORK)
    mentioned = "".join(a_row(item) for item in MENTIONED)
    seg = (f'<div class="seg"><span class="on">{icon("changes", 12, "var(--on)")}</span>'
           f'<span>{icon("folder", 12, "var(--icon)")}</span></div>')
    sc = f"""
      <div class="row" style="height:32px">{icon("branch", 16, "var(--icon)")}<div class="txt"><div class="label">fix/cache-key</div></div>
        <div class="end">{icon("changes", 16, "var(--icon)")}{icon("list", 16, "var(--icon)")}</div></div>
      <div class="tabs"><span class="on">Changes <span class="pill">1</span></span><span>Branch <span class="pill">1</span></span><span>History</span></div>
      {a_head("Unstaged", 1)}
      <div class="row" style="height:28px">{icon("open-folder", 16, "#e5b567")}<div class="txt"><div class="label">src</div></div></div>
      <div class="row" style="height:28px;padding-left:24px">{icon("text-file", 16, "#e09a5c")}<div class="txt"><div class="label">cache.rs</div></div>
        <div class="end"><span class="caption faint">M</span><span class="caption add">+8</span></div></div>
    """
    panel = f"""
    <div class="panel a">
      <div class="activity">{icon("check", 16, "var(--icon)")}
        <div class="text"><div class="label">Finished</div><div class="caption" style="color:var(--faint)">main · project</div></div>
        <div class="toggle">{icon("split-panel", 16, "var(--accent)")}</div></div>
      <div class="sec">{a_head("Work", 5)}{work}</div>
      <div class="sec">{a_head("Mentioned", 2)}{mentioned}</div>
      <div class="sec">{a_head("Source control", 1, True, seg)}{sc}</div>
      <div class="commit"><div class="field">Commit subject</div>
        <div class="btnrow"><div class="btn">{icon("commit", 14, "var(--faint)")}Commit</div>
        <div class="caption" style="display:flex;gap:6px;align-items:center"><span style="width:14px;height:14px;border:1.5px solid var(--faint);border-radius:3px;display:inline-block"></span>Amend</div></div></div>
    </div>"""
    return panel


# ---------------------------------------------------------------------------
# Direction B: a floating card. Same sections, denser one-line rows, one
# header per section, hairlines inset to the label column.
# ---------------------------------------------------------------------------

B_CSS = """
.b { background: var(--base); padding: 8px 8px 8px 4px; }
.b .card { position: relative; height: 100%; border-radius: 10px; background: var(--primary);
           box-shadow: 0 2px 10px rgba(0,0,0,.35), 0 0 0 1px rgba(255,255,255,.035); overflow: hidden; }
.b .top { display: flex; align-items: center; gap: 8px; padding: 10px 6px 8px 14px; }
.b .top .text { flex: 1; min-width: 0; }
.b .toggle { width: 30px; height: 30px; border-radius: 6px; display: grid; place-items: center; background: rgba(99,208,223,.14); }
.b .sec { padding: 4px 6px 6px; }
.b .sep { height: 1px; background: var(--hair-p); margin: 2px 14px 2px 38px; }
.b .head { height: 28px; display: flex; align-items: center; gap: 6px; padding: 0 8px; }
.b .head .grow { flex: 1; display: flex; align-items: center; gap: 6px; }
.b .head .link { font-size: 12px; color: var(--faint); display: flex; align-items: center; gap: 2px; }
.b .row { display: flex; align-items: center; gap: 8px; padding: 0 8px; border-radius: 6px; height: 28px; }
.b .row.sel { background: var(--selected-p); }
.b .row .txt { flex: 1; min-width: 0; display: flex; align-items: baseline; gap: 6px; }
.b .row .txt .label { flex: 0 1 auto; }
.b .row .end { display: flex; gap: 5px; align-items: center; }
.b .seg { display: flex; gap: 2px; background: var(--pill-p); border-radius: 6px; padding: 2px; }
.b .seg > span { padding: 0 8px; height: 20px; border-radius: 4px; display: flex; align-items: center; gap: 4px; font-size: 11.5px; color: var(--muted); }
.b .seg > span.on { background: #4a4a4a; color: var(--on); }
.b .commit { position: absolute; left: 0; right: 0; bottom: 0; padding: 10px; display: flex; gap: 8px; align-items: center; }
.b .field { flex: 1; height: 30px; border-radius: 6px; background: #1f1f1f; color: var(--faint); padding: 6px 10px; }
.b .btn { height: 30px; padding: 0 12px; border-radius: 6px; background: #333; color: var(--faint); display: flex; gap: 6px; align-items: center; }
"""


def b_row(item, selected=False, show_state_word=True):
    kind, title, number, state, mk, unc = item
    if kind == "worktree":
        glyph = icon("worktree", 16, "var(--icon)")
        meta = '<span class="caption faint">1 uncommitted</span>'
    else:
        glyph = state_glyph(state)
        word = {"merged": " Merged", "closed": " Closed"}.get(state, "") if show_state_word else ""
        meta = f'<span class="caption faint num">#{number}{word}</span>'
    end = marks(mk) + (uncommitted_mark() if unc and kind != "worktree" else "")
    sel = " sel" if selected else ""
    return (f'<div class="row{sel}">{glyph}<div class="txt"><span class="label">{title}</span>{meta}</div>'
            f'<div class="end">{end}</div></div>')


def b_head(title, count=None, right=""):
    pill = f'<span class="pill" style="background:var(--pill-p)">{count}</span>' if count is not None else ""
    return f'<div class="head"><div class="grow"><span class="sechead">{title}</span>{pill}</div>{right}</div>'


def direction_b():
    work = "".join(b_row(item, item[2] == 41) for item in WORK)
    chev = icon("chevron-right", 12, "var(--faint)")
    seg = (f'<div class="seg"><span class="on">{icon("changes", 12, "var(--on)")}Changes</span>'
           f'<span>{icon("folder", 12, "var(--icon)")}Files</span></div>')
    card = f"""
    <div class="panel b"><div class="card">
      <div class="top">{icon("check", 16, "var(--icon)")}
        <div class="text"><div class="label">Finished</div><div class="caption" style="color:var(--faint)">main · project</div></div>
        <div class="toggle">{icon("split-panel", 16, "var(--accent)")}</div></div>
      <div class="sec">{b_head("Work", 5)}{work}</div>
      <div class="sep"></div>
      <div class="sec">{b_head("Mentioned", 2, f'<span class="link">Show{chev}</span>')}</div>
      <div class="sep"></div>
      <div class="sec">{b_head("fix/cache-key", None, seg)}
        <div class="row" style="gap:6px;padding-left:8px">
          <span class="pill" style="background:#4a4a4a;color:var(--on)">Uncommitted 1</span>
          <span class="pill" style="background:transparent">Branch 1</span>
          <span class="pill" style="background:transparent">History</span></div>
        <div class="row">{icon("text-file", 16, "#e09a5c")}<div class="txt"><span class="label">cache.rs</span><span class="caption faint">src</span></div>
          <div class="end"><span class="caption faint">M</span><span class="caption add num">+8</span></div></div>
      </div>
      <div class="commit"><div class="field">Commit subject</div><div class="btn">{icon("commit", 14, "var(--faint)")}Commit</div></div>
    </div></div>"""
    return card


# ---------------------------------------------------------------------------
# Direction C: Overview + counted sections, with drill-in pages.
# ---------------------------------------------------------------------------

C_CSS = """
.c { background: var(--base); padding: 8px 8px 8px 4px; }
.c .card { position: relative; height: 100%; border-radius: 14px; background: var(--primary);
           box-shadow: 0 2px 12px rgba(0,0,0,.38), 0 0 0 1px rgba(255,255,255,.035); overflow: hidden; }
.c .top { display: flex; align-items: center; gap: 8px; padding: 12px 8px 6px 16px; }
.c .top .text { flex: 1; min-width: 0; }
.c .toggle { width: 30px; height: 30px; border-radius: 6px; display: grid; place-items: center; background: rgba(99,208,223,.14); }
.c .sec { padding: 6px 8px 4px; }
.c .head { height: 28px; display: flex; align-items: center; gap: 6px; padding: 0 8px; }
.c .head .grow { flex: 1; display: flex; align-items: center; gap: 6px; }
.c .head .link { font-size: 12px; color: var(--faint); }
.c .group { background: #2f2f2f; border-radius: 10px; padding: 2px 0; }
.c .group .row { border-radius: 0; }
.c .group .row + .row { box-shadow: inset 0 1px 0 #393939; }
.c .row { display: flex; align-items: center; gap: 8px; padding: 0 10px; border-radius: 6px; height: 32px; }
.c .row.sel { background: var(--selected-p); }
.c .row .txt { flex: 1; min-width: 0; display: flex; align-items: baseline; gap: 8px; }
.c .row .end { display: flex; gap: 6px; align-items: center; color: var(--faint); }
.c .row .n { width: 26px; flex: none; text-align: right; font-size: 12px; color: var(--faint); }
.c .sep { height: 1px; background: var(--hair-p); margin: 4px 16px; }
.c .spin { width: 12px; height: 12px; border-radius: 50%; border: 2px solid rgba(99,208,223,.25);
           border-top-color: var(--accent); border-right-color: var(--accent); }
.c .back { display: flex; align-items: center; gap: 4px; color: var(--muted); font-size: 12px; }
.c .seg { display: flex; gap: 2px; background: #2f2f2f; border-radius: 8px; padding: 3px; margin: 2px 8px 6px; }
.c .seg > span { flex: 1; height: 24px; border-radius: 6px; display: flex; align-items: center; justify-content: center;
               gap: 6px; font-size: 12px; color: var(--muted); }
.c .seg > span.on { background: #474747; color: var(--on); }
.c .commit { position: absolute; left: 0; right: 0; bottom: 0; padding: 10px; display: flex; gap: 8px; align-items: center;
             box-shadow: 0 -1px 0 var(--hair-p); background: var(--primary); }
.c .field { flex: 1; height: 30px; border-radius: 8px; background: #1f1f1f; color: var(--faint); padding: 6px 10px; }
.c .btn { height: 30px; padding: 0 12px; border-radius: 8px; background: #333; color: var(--faint); display: flex; gap: 6px; align-items: center; }
.c .diffbar { display: inline-flex; gap: 1px; }
.c .diffbar i { width: 5px; height: 8px; border-radius: 1px; background: #474747; display: inline-block; }
.c .diffbar i.g { background: var(--success); }
"""


def c_top(title, caption, glyph):
    return (f'<div class="top">{glyph}<div class="text"><div class="label">{title}</div>'
            f'<div class="caption" style="color:var(--faint)">{caption}</div></div>'
            f'<div class="toggle">{icon("split-panel", 16, "var(--accent)")}</div></div>')


def c_head(title, count=None, right=""):
    pill = f'<span class="pill" style="background:var(--pill-p)">{count}</span>' if count is not None else ""
    return f'<div class="head"><div class="grow"><span class="sechead">{title}</span>{pill}</div>{right}</div>'


def c_pr(item, selected=False):
    kind, title, number, state, mk, unc = item
    sel = " sel" if selected else ""
    end = marks(mk) + (uncommitted_mark() if unc else "")
    word = {"merged": "Merged", "closed": "Closed"}.get(state)
    if word:
        end = f'<span class="caption faint">{word}</span>' + end
    return (f'<div class="row{sel}">{state_glyph(state)}<span class="n num">{number}</span>'
            f'<div class="txt"><span class="label">{title}</span></div><div class="end">{end}</div></div>')


def direction_c_overview():
    chev = icon("chevron-right", 12, "var(--faint)")
    diffbar = '<span class="diffbar"><i class="g"></i><i class="g"></i><i class="g"></i><i></i><i></i></span>'
    overview = f"""
      <div class="group">
        <div class="row">{icon("changes", 16, "var(--icon)")}<div class="txt"><span class="label">Changes</span></div>
          <div class="end"><span class="caption add num">+8</span><span class="caption del num">−0</span>{diffbar}{chev}</div></div>
        <div class="row">{icon("branch", 16, "var(--icon)")}<div class="txt"><span class="label">Branch</span></div>
          <div class="end"><span class="caption">1 commit ahead</span>{chev}</div></div>
        <div class="row">{icon("folder", 16, "var(--icon)")}<div class="txt"><span class="label">Files</span></div>
          <div class="end">{chev}</div></div>
        <div class="row">{icon("agent", 16, "var(--icon)")}<div class="txt"><span class="label">Subagents</span></div>
          <div class="end"><div class="spin"></div><span class="caption">1 running · 2 done</span>{chev}</div></div>
      </div>"""
    prs = [item for item in WORK if item[0] == "pr"]
    pr_rows = "".join(c_pr(item, item[2] == 41) for item in prs)
    worktree = WORK[0]
    wt_row = (f'<div class="row">{icon("worktree", 16, "var(--icon)")}<div class="txt"><span class="label">{worktree[1]}</span>'
              f'<span class="caption faint">1 uncommitted</span></div><div class="end">{uncommitted_mark()}</div></div>')
    mentioned = "".join(c_pr(item) for item in MENTIONED)
    card = f"""
    <div class="panel c"><div class="card">
      {c_top("Finished", "fix/cache-key · project", icon("check", 16, "var(--icon)"))}
      <div class="sec">{c_head("Overview")}{overview}</div>
      <div class="sec">{c_head("Pull requests", 4, '<span class="link">See all</span>')}{pr_rows}</div>
      <div class="sep"></div>
      <div class="sec">{c_head("Worktrees", 1)}{wt_row}</div>
      <div class="sep"></div>
      <div class="sec">{c_head("Mentioned", 2)}{mentioned}</div>
    </div></div>"""
    return card


def direction_c_changes():
    back = f'<span class="back">{icon("chevron-left", 12, "var(--muted)")}Overview</span>'
    files = [
        ("cache.rs", "src", "M", 8, 0),
    ]
    branch_files = [
        ("cache.rs", "src", "M", 31, 6),
        ("locale.rs", "src", "M", 12, 2),
        ("cache_key.rs", "tests", "A", 44, 0),
    ]

    def frow(name, folder, status, add, dele):
        return (f'<div class="row">{icon("text-file", 16, "#e09a5c")}<div class="txt"><span class="label">{name}</span>'
                f'<span class="caption faint">{folder}</span></div><div class="end"><span class="caption faint">{status}</span>'
                f'<span class="caption add num">+{add}</span>' + (f'<span class="caption del num">−{dele}</span>' if dele else "") + "</div></div>")

    card = f"""
    <div class="panel c"><div class="card">
      <div class="top" style="padding-bottom:2px">{back}<div style="flex:1"></div>
        <div class="toggle">{icon("split-panel", 16, "var(--accent)")}</div></div>
      <div class="top" style="padding-top:0">{icon("branch", 16, "var(--icon)")}<div class="text">
        <div class="label" style="font-weight:600">Changes</div><div class="caption" style="color:var(--faint)">fix/cache-key · for #41</div></div>
        <span class="caption add num">+8</span><span class="caption del num" style="margin-right:6px">−0</span></div>
      <div class="seg"><span class="on">Uncommitted <span class="pill" style="background:#5a5a5a">1</span></span>
        <span>Branch <span class="pill" style="background:#3c3c3c">1</span></span><span>History</span></div>
      <div class="sec">{c_head("Unstaged", 1, '<span class="link">Stage all</span>')}{"".join(frow(*f) for f in files)}</div>
      <div class="commit"><div class="field">Commit subject</div><div class="btn">{icon("commit", 14, "var(--faint)")}Commit</div></div>
    </div></div>"""
    _ = branch_files
    return card


def render(html, out_png, width=1500, height=900):
    with tempfile.NamedTemporaryFile("w", suffix=".html", dir=OUT, delete=False) as handle:
        handle.write(html)
        path = pathlib.Path(handle.name)
    try:
        subprocess.run(
            [CHROME, "--headless=new", "--disable-gpu", "--hide-scrollbars", "--force-device-scale-factor=1",
             f"--window-size={width},{height}", f"--screenshot={out_png}", "--allow-file-access-from-files",
             path.as_uri()],
            check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
    finally:
        path.unlink()


def webp(png, name):
    subprocess.run(["magick", str(png), "-quality", "92", str(OUT / f"{name}.webp")], check=True)


def composite(backdrop, panel_html, css, title, lines, note):
    body = (f'<img class="backdrop" src="{backdrop}">' + panel_html + tag(title, lines, note))
    return page(body, css)


DIRECTIONS = {
    "mockup-a-borderless": (
        "current-dark-expanded.webp", A_CSS, direction_a,
        "A · Borderless",
        [
            "No rule against the chat and none between sections: the inspector takes Projects' own surface "
            "(Container::Primary), so the window reads sidebar · content · inspector.",
            "Sections separate by a 12 px gap; headers, rows, counts and controls are unchanged.",
            "Work lists every row it has room for instead of clipping at 3.5 rows.",
        ],
        "Data: tests/fixtures/conversation-work.py, as captured natively on origin/main cf92059d6a.",
    ),
    "mockup-b-floating-card": (
        "current-dark-expanded.webp", B_CSS, direction_b,
        "B · Floating card, denser rows",
        [
            "The inspector floats as a rounded card on the pane, like a popover at rest; no full-height rules.",
            "Work rows go to one line (28 px): title, then #number and Merged/Closed in faint text; marks at the end.",
            "Source control loses two header levels: the branch names the section, Uncommitted/Branch/History are pills, "
            "files list flat with their folder as a caption. Mentioned folds to one line.",
        ],
        "Data: tests/fixtures/conversation-work.py, as captured natively on origin/main cf92059d6a.",
    ),
    "mockup-c-overview": (
        "current-dark-expanded.webp", C_CSS, direction_c_overview,
        "C · Overview and counted sections",
        [
            "An Overview group of drill-in rows (Changes +8 −0, Branch 1 commit ahead, Files, Subagents) replaces the "
            "stacked Source control/Files section.",
            "Counted sections, never collapsed and scrolled as one page: Pull requests 4 (state, number, title, checks), "
            "Worktrees 1, Mentioned 2. See all opens the Work board.",
            "The header names the work the inspector shows (fix/cache-key), not only where the pane runs.",
        ],
        "PRs, worktree and diff are the fixture's. The Subagents row is illustrative: that fixture has no subagents.",
    ),
    "mockup-c-changes-page": (
        "current-dark-expanded.webp", C_CSS, direction_c_changes,
        "C · A drilled-in page: Changes",
        [
            "Pressing Changes in Overview replaces the card's content with source control for the shown work; "
            "‹ Overview (or Escape) returns.",
            "Uncommitted / Branch / History are one segmented control; the commit field stays pinned to the card's foot.",
            "Only one tall list is ever on screen, so nothing scrolls inside a fixed-height box.",
        ],
        "Data: the fixture worktree fix/cache-key with src/cache.rs modified (+8), as captured natively.",
    ),
}


SHEET = [
    ("current-dark-expanded.webp", "CURRENT", "Native capture, origin/main cf92059d6a"),
    ("mockup-a-borderless.webp", "MOCKUP", "A · Borderless"),
    ("mockup-b-floating-card.webp", "MOCKUP", "B · Floating card"),
    ("mockup-c-overview.webp", "MOCKUP", "C · Overview"),
    ("mockup-c-changes-page.webp", "MOCKUP", "C · Changes page"),
]
# The crop: from just left of the inspector's rule to the window's edge, and
# the window header's last rows above it for context.
CROP = dict(x=1096, y=30, w=404, h=850)


def sheet():
    gap = 20
    width = len(SHEET) * CROP["w"] + (len(SHEET) + 1) * gap
    height = CROP["h"] + 84
    cells = []
    for index, (image, kind, title) in enumerate(SHEET):
        left = gap + index * (CROP["w"] + gap)
        badge = ("background:#ffc400;color:#1b1b1b" if kind == "MOCKUP"
                 else "background:#63d0df;color:#1b1b1b")
        cells.append(
            f'<div style="position:absolute;left:{left}px;top:18px;display:flex;gap:10px;align-items:center">'
            f'<b style="{badge};font-size:12px;letter-spacing:.12em;font-weight:800;padding:2px 8px;border-radius:5px">{kind}</b>'
            f'<span style="font-size:15px;font-weight:700;color:#eee">{title}</span></div>'
            f'<div style="position:absolute;left:{left}px;top:56px;width:{CROP["w"]}px;height:{CROP["h"]}px;'
            f'border-radius:8px;overflow:hidden;box-shadow:0 0 0 1px #444;'
            f'background:url({image}) -{CROP["x"]}px -{CROP["y"]}px no-repeat"></div>')
    body = "".join(cells)
    css = f"html, body {{ width: {width}px; height: {height}px; background: #101010; }}"
    return page(body, css), width, height


def main():
    with tempfile.TemporaryDirectory(dir="/var/tmp") as scratch:
        scratch = pathlib.Path(scratch)
        for name, (backdrop, css, build, title, lines, note) in DIRECTIONS.items():
            if len(sys.argv) > 1 and name not in sys.argv[1:]:
                continue
            png = scratch / f"{name}.png"
            render(composite(backdrop, build(), css, title, lines, note), png)
            webp(png, name)
            print(OUT / f"{name}.webp")
        html, width, height = sheet()
        png = scratch / "sheet.png"
        render(html, png, width, height)
        webp(png, "comparison-current-vs-mockups")
        print(OUT / "comparison-current-vs-mockups.webp")


if __name__ == "__main__":
    main()
