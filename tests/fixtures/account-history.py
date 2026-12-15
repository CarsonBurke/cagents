#!/usr/bin/python3
"""Invented usage history behind the figures an instance's usage cache holds.

`account-history.py CACHE_DIR [--days N] [--seed N]` reads the instance's
`account-usage.json` in CACHE_DIR, a directory inside a marked fixture root,
and writes `account-usage-history.bin` beside it: for every window of every
cached account, N days (default 10) of bursty use that rises through working
hours, idles at night and on weekends, resets where the window's reset falls,
and arrives at the figure the cache holds now. Nights and some evenings go
unobserved, as they do when no window is focused. The file is written in
the format `src/account/history.rs` reads, which
`tests/account_history_fixture.py` pins.

Run it after the app has read the accounts once, so the cache holds them,
and before it next opens the accounts pane.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
for _fixture_parent in Path(__file__).resolve().parents:
    if (_fixture_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_fixture_parent / "scripts"))
        break
from fixture_home import atomic_fixture_write, require_fixture_home

import argparse
import fcntl
import json
import math
import os
import random
import time

CACHE_NAME = "account-usage.json"
# The lock src/account/cache.rs holds while it reads and writes both files.
LOCK_NAME = "account-usage.lock"
HISTORY_NAME = "account-usage-history.bin"
VERSION = 1
# src/account/history.rs: MAX_POINTS, SAME_USED and GAP, and
# RESET_TOLERANCE in src/account.rs.
MAX_POINTS = 1024
SAME_USED = 5
GAP = 45 * 60
RESET_TOLERANCE = 3600
KINDS = ("Session", "Weekly", "Scoped", "Other")
DEFAULT_SPAN = {"Session": 5 * 3600}
WEEK = 7 * 86400
# Readings arrive this often while something watches the account.
CADENCE = 15 * 60
STEP = 5 * 60


# Postcard, as serde writes these types: unsigned integers as LEB128
# varints, signed ones zigzagged first, an option as a 0 or 1 byte before
# its value, a sequence or map as its length before its items, a unit enum
# variant as its index, and a struct as its fields in order.
def varint(value):
    out = bytearray()
    while True:
        byte = value & 0x7F
        value >>= 7
        if value:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return bytes(out)


def signed(value):
    return varint(((value << 1) ^ (value >> 63)) & ((1 << 64) - 1))


def text(value):
    data = value.encode()
    return varint(len(data)) + data


def option(value, encode):
    return b"\x00" if value is None else b"\x01" + encode(value)


def encode(history):
    """`history` is {key: {"login": str|None, "windows": {key: window}}},
    each window {"kind", "label", "span_secs", "points": [(from, until,
    used, resets_at)]}, with keys in the byte order a BTreeMap keeps."""
    out = bytearray(varint(VERSION))
    out += varint(len(history))
    for key in sorted(history, key=str.encode):
        account = history[key]
        out += text(key) + option(account["login"], text)
        out += varint(len(account["windows"]))
        for window_key in sorted(account["windows"], key=str.encode):
            window = account["windows"][window_key]
            out += text(window_key) + varint(KINDS.index(window["kind"]))
            out += text(window["label"]) + option(window["span_secs"], varint)
            out += varint(len(window["points"]))
            for start, until, used, resets_at in window["points"]:
                out += varint(start) + varint(until) + varint(used)
                out += option(resets_at, signed)
    return bytes(out)


def login(identity):
    if not identity or identity.get("disputed_by"):
        return None
    email = (identity.get("email") or "").strip()
    if not email:
        return None
    organization = (identity.get("organization") or "").strip()
    return f"{email.lower()}\n{organization.lower()}"


def same_reset(left, right):
    if left is None or right is None:
        return left is right
    return abs(left - right) <= RESET_TOLERANCE


def runs(readings):
    """Readings (at, used, resets_at) as history.rs records them: a figure
    equal to the last extends its run, unless a gap separates them."""
    points = []
    for at, used, resets_at in readings:
        last = points[-1] if points else None
        if last and at <= last[1]:
            continue
        if (last and at - last[1] <= GAP and abs(last[2] - used) <= SAME_USED
                and same_reset(last[3], resets_at)):
            points[-1] = (last[0], at, last[2], last[3])
        else:
            points.append((at, at, used, resets_at))
    return points


def activity(at, rng_day):
    """How hard the account's agents work at `at`, from 0, by local hour."""
    moment = time.localtime(at)
    hour = moment.tm_hour + moment.tm_min / 60
    weekend = moment.tm_wday >= 5
    if 9 <= hour < 12.5 or 13.5 <= hour < 18.5:
        level = 1.0
    elif 18.5 <= hour < 23:
        level = 0.35
    elif 7 <= hour < 9 or 12.5 <= hour < 13.5:
        level = 0.2
    else:
        level = 0.0
    return level * (0.3 if weekend else 1.0) * rng_day


def observed(at):
    """Whether a window was watching: not between 1 and 7 at night, nor on
    every third evening, when the app sat unfocused while agents ran."""
    moment = time.localtime(at)
    evening = moment.tm_yday % 3 == 0 and 19 <= moment.tm_hour < 23
    return not (1 <= moment.tm_hour < 7 or evening)


def window_history(window, observed_at, start, rng):
    kind = window.get("kind", "Other")
    span = window.get("span_secs") or DEFAULT_SPAN.get(kind, WEEK)
    announced = window.get("resets_at")
    now_used = max(0.0, float(window["used"]))
    # A window that names no reset still resets; its readings name none.
    reset = observed_at + span if announced is None else announced
    # The reset periods, latest last, from the one before `start`.
    periods = []
    end = reset
    while end - span > start - span:
        periods.append((end - span, end))
        end -= span
    periods.reverse()
    days = {}

    def day_level(at):
        day = at // 86400
        if day not in days:
            days[day] = rng.uniform(0.4, 1.6)
        return days[day]

    readings = []
    for period_start, period_end in periods:
        current = period_start <= observed_at < period_end
        stop = observed_at if current else min(period_end, observed_at)
        first = max(period_start, start)
        if first >= stop:
            continue
        steps = list(range(first, stop, STEP))
        weights = []
        for at in steps:
            burst = rng.random() < 0.25
            weights.append(activity(at, day_level(at)) * (rng.uniform(1.5, 3.0) if burst else
                                                          rng.uniform(0.2, 1.0)))
        total = sum(weights) or 1.0
        if current:
            target = now_used
        elif kind == "Session":
            target = rng.uniform(0.05, 1.05)
        else:
            target = rng.uniform(0.45, 1.05)
        # A period that began before `start` had already used some.
        before = (first - period_start) / span * target * rng.uniform(0.6, 1.0)
        used = min(before, target)
        last_reading = None
        for at, weight in zip(steps, weights):
            used += (target - before) * weight / total
            figure = min(used, target, 1.0) if not current else min(used, target)
            if observed(at) and (last_reading is None or at - last_reading >= CADENCE):
                readings.append((at, round(figure * 100) * 100,
                                 None if announced is None else period_end))
                last_reading = at
    readings.append((observed_at, round(now_used * 10_000), announced))
    points = runs(readings)
    if len(points) > MAX_POINTS:
        points = points[-MAX_POINTS:]
    return {"kind": kind, "label": window.get("label", ""), "span_secs": window.get("span_secs"),
            "points": points}


def window_observed_at(snapshot, key):
    partial = snapshot.get("codex_partial_observations") or {}
    stamp = (partial.get("windows") or {}).get(key) or partial.get("baseline") \
        or snapshot.get("observed_at", 0)
    return stamp // 1000


def seed(cache_dir, days=10, seed=7):
    cache_dir = require_fixture_home("CAGENTS_ACCOUNT_CACHE", cache_dir)
    # Under the cache's own lock, so a reading published meanwhile neither
    # lands between this read and write nor writes back the history this
    # replaces.
    lock = os.open(cache_dir / LOCK_NAME, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_CLOEXEC,
                   0o600)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX)
        return seed_locked(cache_dir, days, seed)
    finally:
        os.close(lock)


def seed_locked(cache_dir, days, seed):
    document = json.loads((cache_dir / CACHE_NAME).read_text())
    history = {}
    for index, (key, entry) in enumerate(sorted(document.get("entries", {}).items())):
        snapshot = entry.get("snapshot") or {}
        windows = {}
        for window in snapshot.get("windows") or []:
            at = window_observed_at(snapshot, window["key"])
            used = window.get("used")
            # serde writes a NaN figure as null.
            if not at or not isinstance(used, (int, float)) or not math.isfinite(used):
                continue
            rng = random.Random(f"{seed}:{index}:{window['key']}")
            windows[window["key"]] = window_history(window, at, at - days * 86400, rng)
        if windows:
            history[key] = {"login": login(entry.get("identity")), "windows": windows}
    data = encode(history)
    with atomic_fixture_write("CAGENTS_ACCOUNT_CACHE", cache_dir / HISTORY_NAME, mode="wb") as stream:
        Path(stream.name).chmod(0o600)
        stream.write(data)
    return {key: {window: len(value["points"]) for window, value in account["windows"].items()}
            for key, account in history.items()}


def prepare_codex_homes(home_dir, count=10, run_out=True, seed=7, now=None):
    """Create `count` isolated Codex fixture homes under `home_dir` with `.test`
    identities and staggered rate limits. With `run_out=True` (default), weekly
    usage and reset offsets are chosen so the pooled weekly forecast runs out
    within ~1-2 days, inside both the 3-day and 7-day chart spans.

    Returns the list of HOME-relative linked home directory names (excluding
    `.codex`, which is the system home).
    """
    if count < 1:
        raise ValueError("count must be at least 1")
    home_dir = require_fixture_home("HOME", home_dir)
    now = int(time.time()) if now is None else int(now)
    rng = random.Random(f"codex-homes:{seed}:{count}:{run_out}")
    linked = []
    for index in range(count):
        rel = ".codex" if index == 0 else f"scale-codex-{index + 1:02d}"
        if index > 0:
            linked.append(rel)
        target = home_dir / rel
        target.mkdir(parents=True, exist_ok=True)
        target.chmod(0o700)
        email = f"account-{index + 1:02d}@scale.test"
        with atomic_fixture_write("CODEX_HOME", target / "fixture-account-email") as stream:
            stream.write(f"{email}\n")
        session_used = int(round(rng.uniform(15, 92)))
        session_reset = now + int(round(rng.uniform(1.5, 4.5) * 3600))
        if run_out:
            # 68-86% spent with 4.2-5.4 days still left in the 7-day window ->
            # recent burn rate drains every account ~0.5-1.5 days ahead of now.
            weekly_used = int(round(rng.uniform(68, 86)))
            weekly_reset = now + int(round(rng.uniform(4.2, 5.4) * 86400))
        else:
            weekly_used = int(round(rng.uniform(15, 55)))
            weekly_reset = now + int(round(rng.uniform(3.0, 6.0) * 86400))
        payload = {
            "ordinaryUsageAllowed": True,
            "rateLimits": {
                "limitId": "codex",
                "planType": "plus",
                "primary": {
                    "usedPercent": session_used,
                    "windowDurationMins": 300,
                    "resetsAt": session_reset,
                },
                "secondary": {
                    "usedPercent": weekly_used,
                    "windowDurationMins": 10080,
                    "resetsAt": weekly_reset,
                },
            },
        }
        with atomic_fixture_write("CODEX_HOME", target / "fixture-rate-limits.json") as stream:
            json.dump(payload, stream)
            stream.write("\n")
    return linked


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("cache_dir", type=Path, nargs="?")
    parser.add_argument("--days", type=int, default=10)
    parser.add_argument("--seed", type=int, default=7)
    parser.add_argument("--prepare-codex-homes", type=int, default=None, metavar="COUNT",
                        help="Prepare COUNT isolated Codex fixture homes under --home")
    parser.add_argument("--home", type=Path, default=None,
                        help="Fixture HOME directory for --prepare-codex-homes")
    parser.add_argument("--no-run-out", action="store_true",
                        help="Seed moderate usage instead of a pool that runs out before reset")
    arguments = parser.parse_args()
    if arguments.prepare_codex_homes is None and arguments.cache_dir is None:
        parser.error("provide CACHE_DIR, --prepare-codex-homes, or both")
    if arguments.prepare_codex_homes is not None:
        home = arguments.home or Path(os.environ.get("HOME", ""))
        for rel in prepare_codex_homes(
            home,
            count=arguments.prepare_codex_homes,
            run_out=not arguments.no_run_out,
            seed=arguments.seed,
        ):
            print(rel)
    if arguments.cache_dir is not None:
        for key, windows in seed(arguments.cache_dir, arguments.days, arguments.seed).items():
            print(key, " ".join(f"{window}={count}" for window, count in sorted(windows.items())))


if __name__ == "__main__":
    main()
