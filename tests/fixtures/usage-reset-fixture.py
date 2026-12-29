#!/usr/bin/python3
"""Invented reset inventory and a loopback-only Claude reset service.

All state is under an owned private fixture root. No real provider executable,
credential store or network service is used. Run `seed ROOT`, then `serve ROOT`.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
for _fixture_parent in Path(__file__).resolve().parents:
    if (_fixture_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_fixture_parent / "scripts"))
        break
from fixture_home import require_fixture_home

import argparse
import contextlib
import copy
import fcntl
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import pwd
import socket
import stat
import time
import uuid

FAKE_TOKEN = "cagents-fixture-only"
ORGANIZATION = "00000000-0000-4000-8000-000000000001"
EXPIRY = "2030-01-01T00:00:00Z"
# Always ahead, since what has reset can't be used: noon, three days from now.
RESET_AT_SECONDS = (int(time.time()) // 86_400 + 3) * 86_400 + 43_200
RESET_AT = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(RESET_AT_SECONDS))
RESET_AT_TEXT = time.strftime("%b %-d, 12pm (UTC)", time.gmtime(RESET_AT_SECONDS))
# Max tier IDs mirror cached Claude Code metadata. Ultra mirrors a read-only
# profile response; only Horizon's tier/type IDs are deliberately invented.
PLAN_VARIANTS = {
    "pro": ("pro", "Pro", None, "claude_pro"),
    "max5x": ("max", "Max", "default_claude_max_5x", "claude_max"),
    "max20x": ("max", "Max", "default_claude_max_20x", "claude_max"),
    "ultra": ("max", "Ultra", "default_claude_max_20x", "claude_max"),
    "unknown": ("max", "Fixture Horizon", "fixture_horizon_unknown_tier", "fixture_horizon_type"),
}


def profile_seed():
    return {"account": {"email": "fixture@example.test"},
            "organization": {"uuid": ORGANIZATION, "plan_display_name": "Max"}}


def plan_marker(state, marker):
    marker = dict(marker)
    marker["subscription_type"] = state["usage"]["subscription_type"]
    tier = state.get("profile", profile_seed())["organization"].get("rate_limit_tier")
    if tier is None:
        marker.pop("rate_limit_tier", None)
    else:
        marker["rate_limit_tier"] = tier
    return marker


def private_directory(path):
    path = Path(path)
    metadata = path.lstat()
    if (not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != os.getuid()
            or metadata.st_mode & 0o077 or path.resolve() != path.absolute()):
        raise ValueError("usage reset fixture requires an owned private physical directory")
    return path.resolve(strict=True)


def write_text(path, value):
    temporary = path.with_name(f".{path.name}-{uuid.uuid4()}.tmp")
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        with os.fdopen(descriptor, "w") as stream:
            stream.write(value)
        temporary.replace(path)
    finally:
        temporary.unlink(missing_ok=True)


def write_json(path, value):
    write_text(path, json.dumps(value, indent=2) + "\n")


@contextlib.contextmanager
def state_file(home, *, readonly=False):
    require_fixture_home("CODEX_HOME" if Path(home).name == ".codex" else "CLAUDE_CONFIG_DIR", home)
    home = private_directory(home)
    lock = os.open(home / "fixture-reset.lock", os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        fcntl.flock(lock, fcntl.LOCK_SH if readonly else fcntl.LOCK_EX)
        descriptor = os.open(home / "fixture-reset-state.json", os.O_RDONLY | os.O_NOFOLLOW)
        with os.fdopen(descriptor) as stream:
            state = json.load(stream)
        if state.get("fixture") != FAKE_TOKEN:
            raise ValueError("refusing non-fixture reset state")
        yield state
        if not readonly:
            write_json(home / "fixture-reset-state.json", state)
            if "usage" in state:
                write_json(home / "fixture-usage.json", state["usage"])
                write_claude_frames(home, state)
    finally:
        os.close(lock)


def grant(identifier, windows, count=2):
    return {"id": identifier, "label": "Fixture reset", "resets_total": count,
            "resets_left": count, "starts_at": None, "ends_at": EXPIRY,
            "clears": windows, "paused": False, "usable_now": True,
            "use_requires_limit": False, "percent_used": {}, "blocking": []}


def claude_seed():
    return {"fixture": FAKE_TOKEN, "claims": {}, "consume_count": 0, "mode": "success",
            "profile": profile_seed(),
            "usage": {"subscription_type": "max", "rate_limits_available": True,
                      "rate_limits": {
                          "five_hour": {"utilization": 82, "resets_at": RESET_AT},
                          "seven_day": {"utilization": 96, "resets_at": RESET_AT},
                          "model_scoped": [{"display_name": "Fable", "utilization": 100,
                                            "resets_at": RESET_AT}],
                          "juniper_tide": {"eligible": True, "arm": "reset", "available": True,
                                           "resets_per_week": 2, "weekly_resets_at": RESET_AT,
                                           "next_available_at": None},
                          "cedar_ember": {"eligible": True, "at_limit": True,
                                          "exhausted": ["seven_day_overage_included"],
                                          "next_grant_id": "fable-fixture",
                                          "weekly_resets_at": RESET_AT, "cooldown_until": None,
                                          "grants": [grant("fable-fixture", ["seven_day_overage_included"]),
                                                     grant("account-fixture", ["five_hour", "seven_day"], 1)]}}}}


def codex_seed():
    return {"fixture": FAKE_TOKEN, "claims": {}, "consume_count": 0, "mode": "success",
            "limits": {"ordinaryUsageAllowed": False,
                       "rateLimits": {"limitId": "codex", "planType": "plus",
                                      "primary": {"usedPercent": 90, "windowDurationMins": 300,
                                                  "resetsAt": RESET_AT_SECONDS},
                                      "secondary": {"usedPercent": 100, "windowDurationMins": 10080,
                                                    "resetsAt": RESET_AT_SECONDS}},
                       "rateLimitResetCredits": {"availableCount": 2, "credits": [
                           {"id": f"00000000-0000-4000-8000-00000000000{number}",
                            "grantedAt": 1794000000, "expiresAt": 1893456000,
                            "resetType": "codexRateLimits", "status": "available"}
                           for number in (2, 3)]}}}


def owned_fixture_directory(path, make_private=False):
    descriptor = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        metadata = os.fstat(descriptor)
        if metadata.st_uid != os.getuid() or path.resolve() != path.absolute():
            raise ValueError("fixture home must be owned and must not traverse symlinks")
        if make_private:
            os.fchmod(descriptor, 0o700)
    finally:
        os.close(descriptor)


def seed(root):
    require_fixture_home("CLAUDE_CONFIG_DIR", Path(root) / "home/.claude")
    require_fixture_home("CODEX_HOME", Path(root) / "home/.codex")
    root = private_directory(root)
    real_home = Path(pwd.getpwuid(os.getuid()).pw_dir).resolve()
    if root == real_home:
        raise ValueError("never seed resets in the real account home")
    (root / ".cagents-reset-fixture").touch(mode=0o600, exist_ok=True)
    base = root / "home"
    base.mkdir(mode=0o700, exist_ok=True)
    owned_fixture_directory(base)
    for provider, value in (("claude", claude_seed()), ("codex", codex_seed())):
        home = base / f".{provider}"
        home.mkdir(mode=0o700, exist_ok=True)
        # native-evidence creates these under its already-private root with
        # the ordinary umask. Tighten only a proved owned, physical child.
        owned_fixture_directory(home, make_private=True)
        private_directory(home)
        if (home / "fixture-reset-state.json").exists():
            raise ValueError("reset fixture already exists; restore the saved seed to restart")
        write_json(home / "fixture-reset-state.json", value)
        if provider == "claude":
            write_json(home / "fixture-usage.json", value["usage"])
            write_json(home / "fixture-models.json", {"models": [
                {"value": "default", "displayName": "Default (recommended)"},
                {"value": "fable", "displayName": "Fable 5.2"}]})
            write_claude_frames(home, value)


def write_claude_frames(home, state):
    limits = state["usage"]["rate_limits"]
    fable = next(model["utilization"] for model in limits["model_scoped"]
                 if model["display_name"] == "Fable")
    limited = fable >= 100
    windows = {key: {"utilization": limits[key]["utilization"] / 100,
                     "resetsAt": RESET_AT_SECONDS} for key in ("five_hour", "seven_day")}
    windows["seven_day_overage_included"] = {"utilization": fable / 100, "resetsAt": RESET_AT_SECONDS}
    frames = [{"type": "rate_limit_event", "rate_limit_info": {
        "status": "rejected" if limited else "allowed",
        "rateLimitType": "seven_day_overage_included", "resetsAt": RESET_AT_SECONDS,
        "utilization": fable / 100, "unifiedWindows": windows}}]
    result = {"type": "result", "subtype": "error_during_execution" if limited else "success",
              "is_error": limited}
    if limited:
        result["errors"] = [f"You've hit your Fable limit · resets {RESET_AT_TEXT}"]
    else:
        frames.append({"type": "assistant", "uuid": "fixture-reset-answer-@TURN@",
                       "message": {"id": "fixture-reset-answer-@TURN@", "role": "assistant",
                                   "content": [{"type": "text", "text": "The fixture task can continue."}]}})
    frames.extend([result, {"_end": True}])
    write_text(home / "fixture-frames.jsonl", "".join(json.dumps(frame) + "\n" for frame in frames))


def served_usage(limits, user_agent):
    """The usage read as Claude's service answers it.

    Reset programs are offered only to Claude Code's own CLI surface; any
    other agent reads them as ineligible with no grants. Each grant reports
    how much of every limit it clears is used, as the service does.
    """
    limits = copy.deepcopy(limits)
    if not (user_agent or "").startswith("claude-cli/"):
        if isinstance(limits.get("cedar_ember"), dict):
            limits["cedar_ember"] = {"eligible": False, "ineligible_reason": "surface",
                                     "at_limit": False, "exhausted": [], "grants": [],
                                     "next_grant_id": None, "weekly_resets_at": None,
                                     "cooldown_until": None, "event_props": None}
        if isinstance(limits.get("juniper_tide"), dict):
            limits["juniper_tide"] = {"eligible": False, "ineligible_reason": "surface",
                                      "in_experiment": False, "arm": None, "available": False,
                                      "next_available_at": None, "weekly_resets_at": None,
                                      "resets_per_week": 1, "event_props": None}
        return limits
    used = {key: limits[key]["utilization"] for key in ("five_hour", "seven_day")
            if isinstance(limits.get(key), dict)}
    fable = next((model for model in limits.get("model_scoped") or []
                  if model.get("display_name") == "Fable"), None)
    if fable is not None:
        used["seven_day_overage_included"] = fable["utilization"]
    for item in (limits.get("cedar_ember") or {}).get("grants", []):
        item["percent_used"] = {window: used[window] for window in item["clears"] if window in used}
    return limits


def consume_claude(home, body):
    if not isinstance(body, dict):
        return 400, {"error": "fixture request must be an object"}, False
    if body.get("program") == "juniper_tide":
        return consume_session(home)
    key, identifier = body.get("request_id"), body.get("grant_id")
    if body.get("program") != "cedar_ember" or not isinstance(key, str) or not key:
        return 400, {"error": "fixture requires cedar_ember, grant_id and request_id"}, False
    with state_file(home) as state:
        state["grant_post_count"] = state.get("grant_post_count", 0) + 1
        if key in state["claims"]:
            claim = state["claims"][key]
            if claim["grant_id"] != identifier:
                return 409, {"error": "idempotency key belongs to another fixture grant"}, False
            return 200, claim["response"], False
        if state["mode"] == "error":
            return 503, {"result": "unavailable"}, False
        limits = state["usage"]["rate_limits"]
        program = limits["cedar_ember"]
        item = next((item for item in program["grants"] if item["id"] == identifier), None)
        if item is None or item["resets_left"] == 0:
            return 200, {"result": "already_used", "resets_left": 0, "cleared": []}, False
        if not item.get("usable_now") or item.get("paused"):
            return 200, {"result": "ineligible", "reason": "not_usable"}, False
        item["resets_left"] -= 1
        state["consume_count"] += 1
        for window in item["clears"]:
            if window == "seven_day_overage_included":
                for model in limits["model_scoped"]:
                    if model["display_name"] == "Fable":
                        model["utilization"] = 0
            elif window in limits:
                limits[window]["utilization"] = 0
        response = {"result": "reset", "resets_left": item["resets_left"],
                    "cleared": item["clears"], "weekly_resets_at": RESET_AT}
        replay_response = {**response, "result": "already_used"} if state["mode"] == "unconfirmed" else response
        state["claims"][key] = {"grant_id": identifier, "response": replay_response}
        if item["resets_left"] == 0:
            item["usable_now"] = False
            program["next_grant_id"] = next((item["id"] for item in program["grants"]
                                              if item["resets_left"]), None)
        if state["mode"] == "unconfirmed":
            return 200, {"result": "unavailable", "reason": "reset_unconfirmed"}, False
        return 200, response, state["mode"] == "disconnect"


def consume_session(home):
    # Deliberately has no server-side idempotency. Its caller must retain
    # local uncertainty and never resubmit an unsettled request.
    with state_file(home) as state:
        state["session_post_count"] = state.get("session_post_count", 0) + 1
        if state["mode"] == "error":
            return 503, {"result": "unavailable"}, False
        limits = state["usage"]["rate_limits"]
        program = limits.get("juniper_tide")
        if not program or not program.get("eligible") or program.get("arm") != "reset":
            return 200, {"result": "ineligible"}, False
        if not program.get("available"):
            return 200, {"result": "already_used", "next_available_at": program.get("next_available_at")}, False
        program["available"] = False
        program["next_available_at"] = RESET_AT
        limits["five_hour"]["utilization"] = 0
        state["consume_count"] += 1
        return 200, {"result": "reset", "next_available_at": RESET_AT,
                     "weekly_resets_at": program.get("weekly_resets_at")}, state["mode"] == "disconnect"


def consume_codex(home, params):
    key = params.get("idempotencyKey")
    if not isinstance(key, str) or not key:
        raise ValueError("fixture consume requires idempotencyKey")
    with state_file(home) as state:
        credit_id = params.get("creditId")
        if key in state["claims"]:
            prior = state["claims"][key]
            if prior["credit_id"] != credit_id:
                raise ValueError("idempotency key belongs to another fixture credit")
            return prior["response"], False
        if state["mode"] == "error":
            raise ValueError("fixture consume unavailable")
        inventory = state["limits"]["rateLimitResetCredits"]
        credit = next((credit for credit in inventory["credits"] if credit["status"] == "available"
                       and (credit_id is None or credit["id"] == credit_id)), None)
        if credit is None:
            return {"outcome": "noCredit"}, False
        credit["status"] = "redeemed"
        inventory["availableCount"] -= 1
        state["consume_count"] += 1
        state["limits"]["ordinaryUsageAllowed"] = True
        for window in ("primary", "secondary"):
            state["limits"]["rateLimits"][window]["usedPercent"] = 0
        response = {"outcome": "reset"}
        state["claims"][key] = {"credit_id": credit_id, "response": response}
        return response, state["mode"] == "disconnect"


def server(root):
    require_fixture_home("CLAUDE_CONFIG_DIR", Path(root) / "home/.claude")
    require_fixture_home("CODEX_HOME", Path(root) / "home/.codex")
    root = private_directory(root)
    if not (root / ".cagents-reset-fixture").is_file():
        raise ValueError("reset service requires the fixture root marker")
    home = private_directory(root / "home/.claude")
    if home == Path(pwd.getpwuid(os.getuid()).pw_dir).resolve() / ".claude":
        raise ValueError("never serve the real Claude home")

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *_args):
            pass

        def response(self, code, body):
            data = json.dumps(body).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)

        def authorized(self):
            if self.headers.get("Authorization") != f"Bearer {FAKE_TOKEN}":
                self.response(401, {"error": "fixture accepts only its literal fake bearer"})
                return False
            return True

        def do_GET(self):
            if not self.authorized():
                return
            if self.path == "/api/oauth/profile":
                with state_file(home, readonly=True) as state:
                    profile = copy.deepcopy(state.get("profile", profile_seed()))
                    refused = "profile" in state.get("refused_reads", ())
                if refused:
                    self.response(429, {"error": "fixture is limiting this read"})
                    return
                self.response(200, profile)
                return
            if self.path.split("?", 1)[0] != "/api/oauth/usage":
                self.response(404, {})
                return
            with state_file(home, readonly=True) as state:
                refused = any(f"{read}=1" in self.path for read in state.get("refused_reads", ()))
                usage = state["usage"]["rate_limits"]
                if "anytime_grants" in state and self.path.endswith("?cedar_ember=1&skip_spend=1"):
                    usage = copy.deepcopy(usage)
                    usage["cedar_ember"]["grants"] = state["anytime_grants"]
                    usage["cedar_ember"]["at_limit"] = False
                limits = served_usage(usage, self.headers.get("User-Agent"))
            if refused:
                self.response(429, {"error": "fixture is limiting this read"})
                return
            self.response(200, limits)

        def do_POST(self):
            if not self.authorized():
                return
            if self.path != f"/api/organizations/{ORGANIZATION}/reset_rate_limits":
                self.response(404, {})
                return
            size = int(self.headers.get("Content-Length", "0"))
            if size <= 0 or size > 8192:
                self.response(400, {})
                return
            if not (self.headers.get("User-Agent") or "").startswith("claude-cli/"):
                self.response(200, {"result": "ineligible", "reason": "surface"})
                return
            try:
                body = json.loads(self.rfile.read(size))
                code, result, disconnect = consume_claude(home, body)
            except (ValueError, KeyError):
                self.response(400, {})
                return
            if disconnect:
                self.close_connection = True
                self.connection.shutdown(socket.SHUT_RDWR)
                return
            self.response(code, result)

    http = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    with state_file(home, readonly=True) as state:
        marker = plan_marker(state, {"base_url": f"http://127.0.0.1:{http.server_port}", "fixture": True})
    write_json(home / "fixture-reset-api.json", marker)
    return http


def configure(root, provider, mode):
    usage_modes = ("depleted", "limited", "fable-unused", "availability", "weekly-fable",
                   "many-limits")
    # Modes for a reset inventory that can't be read, wholly or in part.
    refused_reads = {"unread": ["cedar_ember", "at_wall"], "partly-unread": ["cedar_ember"]}
    if provider not in ("claude", "codex") or mode not in (
            "success", "error", "disconnect", "unconfirmed", *usage_modes, *refused_reads):
        raise ValueError("unknown reset fixture provider or mode")
    if mode in ("unconfirmed", "fable-unused", "availability", "weekly-fable", "many-limits",
                *refused_reads) and provider != "claude":
        raise ValueError(f"{mode} is a Claude-only mode")
    root = private_directory(root)
    marker = root / ".cagents-reset-fixture"
    if not marker.is_file() or marker.is_symlink():
        raise ValueError("reset mode requires the private fixture marker")
    with state_file(root / "home" / ("." + provider)) as state:
        state["refused_reads"] = refused_reads.get(mode, [])
        if mode in refused_reads:
            return
        state["mode"] = "success" if mode in usage_modes else mode
        if mode in ("fable-unused", "availability"):
            # Fable unused: its reset has nothing to refill and is held.
            limits = state["usage"]["rate_limits"]
            for model in limits["model_scoped"]:
                if model["display_name"] == "Fable":
                    model["utilization"] = 0
            program = limits["cedar_ember"]
            program["at_limit"] = False
            program["exhausted"] = []
            if mode == "availability":
                fable = ["seven_day_overage_included"]
                extra = [
                    dict(grant("fixture-paused", fable, 1), paused=True, usable_now=False),
                    dict(grant("fixture-future", fable, 1),
                         starts_at=RESET_AT, usable_now=False),
                    dict(grant("fixture-limit", fable, 1),
                         use_requires_limit=True, usable_now=False),
                    dict(grant("fixture-declined", fable, 1), usable_now=False),
                    grant("fixture-unknown", ["unknown_fixture_window"], 1),
                ]
                extra_ids = {item["id"] for item in extra}
                program["grants"] = [item for item in program["grants"]
                                     if item["id"] not in extra_ids] + extra
            return
        if mode not in ("depleted", "limited", "weekly-fable", "many-limits"):
            return
        if provider == "claude":
            limits = state["usage"]["rate_limits"]
            for model in limits["model_scoped"]:
                if model["display_name"] == "Fable":
                    model["utilization"] = 100
            program = limits["cedar_ember"]
            program["at_limit"] = True
            program["exhausted"] = ["seven_day_overage_included"]
            if mode == "weekly-fable":
                account = next(item for item in program["grants"] if item["id"] == "account-fixture")
                account["clears"] = ["seven_day", "seven_day_overage_included"]
                return
            if mode == "many-limits":
                # One reset clearing every weekly limit, on an account out of usage.
                limits["seven_day"]["utilization"] = 100
                account = next(item for item in program["grants"] if item["id"] == "account-fixture")
                account["clears"] = ["seven_day", "seven_day_cowork", "seven_day_overage_included",
                                     "seven_day_oauth_apps"]
                program["grants"] = [account]
                program["next_grant_id"] = account["id"]
                program["exhausted"] = ["seven_day", "seven_day_overage_included"]
                limits.pop("juniper_tide", None)
                return
            if mode == "limited":
                return
            for item in program["grants"]:
                item["resets_left"] = 0
                item["usable_now"] = False
            program["next_grant_id"] = None
            limits["juniper_tide"]["available"] = False
            limits["juniper_tide"]["next_available_at"] = RESET_AT
        else:
            limits = state["limits"]
            limits["ordinaryUsageAllowed"] = False
            for window in ("primary", "secondary"):
                limits["rateLimits"][window]["usedPercent"] = 100
            if mode == "limited":
                return
            limits["rateLimitResetCredits"]["availableCount"] = 0
            for credit in limits["rateLimitResetCredits"]["credits"]:
                credit["status"] = "redeemed"


def configure_next_grant(root, name):
    identifiers = {"fable": "fable-fixture", "account": "account-fixture"}
    if name not in identifiers:
        raise ValueError("unknown next fixture grant: use fable or account")
    root = private_directory(root)
    marker = root / ".cagents-reset-fixture"
    if not marker.is_file() or marker.is_symlink():
        raise ValueError("grant selection requires the private fixture marker")
    with state_file(root / "home/.claude") as state:
        program = state["usage"]["rate_limits"]["cedar_ember"]
        item = next((item for item in program["grants"] if item["id"] == identifiers[name]), None)
        if (not program.get("eligible") or item is None or item["resets_left"] <= 0
                or not item.get("usable_now") or item.get("paused")):
            raise ValueError("selected fixture grant is unavailable")
        program["next_grant_id"] = item["id"]


def configure_plan(root, name):
    if name not in PLAN_VARIANTS:
        raise ValueError("unknown fixture plan: use pro, max5x, max20x, ultra or unknown")
    root = private_directory(root)
    root_marker = root / ".cagents-reset-fixture"
    if not root_marker.is_file() or root_marker.is_symlink():
        raise ValueError("plan switch requires the private fixture marker")
    home = private_directory(root / "home/.claude")
    marker_path = home / "fixture-reset-api.json"
    marker = None
    if marker_path.exists() or marker_path.is_symlink():
        descriptor = os.open(marker_path, os.O_RDONLY | os.O_NOFOLLOW)
        with os.fdopen(descriptor) as stream:
            marker = json.load(stream)
        if not isinstance(marker, dict) or marker.get("fixture") is not True:
            raise ValueError("plan switch refuses an invalid fake service marker")
    subscription, label, tier, organization_type = PLAN_VARIANTS[name]
    with state_file(home) as state:
        profile = state.setdefault("profile", profile_seed())
        organization = profile["organization"]
        organization["plan_display_name"] = label
        organization["organization_type"] = organization_type
        if name == "ultra":
            organization["seat_tier"] = None
        else:
            organization.pop("seat_tier", None)
        if tier is None:
            organization.pop("rate_limit_tier", None)
        else:
            organization["rate_limit_tier"] = tier
        state["usage"]["subscription_type"] = subscription
        if marker is not None:
            write_json(marker_path, plan_marker(state, marker))


def configure_login(root, email):
    # Only reserved example domains (RFC 2606), so a capture never shows a real account.
    local, at, domain = email.partition("@") if isinstance(email, str) else ("", "", "")
    reserved = domain in ("example.com", "example.net", "example.org") or domain.endswith(
        (".test", ".example", ".invalid"))
    if not local or not at or not reserved or any(c.isspace() or c == "@" for c in local + domain):
        raise ValueError("fixture login requires an address at a reserved example domain, "
                         "such as other@example.com or fixture@example.test")
    root = private_directory(root)
    root_marker = root / ".cagents-reset-fixture"
    if not root_marker.is_file() or root_marker.is_symlink():
        raise ValueError("login switch requires the private fixture marker")
    home = private_directory(root / "home/.claude")
    marker_path = home / "fixture-reset-api.json"
    marker = None
    if marker_path.exists() or marker_path.is_symlink():
        descriptor = os.open(marker_path, os.O_RDONLY | os.O_NOFOLLOW)
        with os.fdopen(descriptor) as stream:
            marker = json.load(stream)
        if not isinstance(marker, dict) or marker.get("fixture") is not True:
            raise ValueError("login switch refuses an invalid fake service marker")
    with state_file(home) as state:
        auth_path = home / "fixture-auth-status.json"
        if auth_path.exists() or auth_path.is_symlink():
            descriptor = os.open(auth_path, os.O_RDONLY | os.O_NOFOLLOW)
            with os.fdopen(descriptor) as stream:
                auth = json.load(stream)
            if not isinstance(auth, dict):
                raise ValueError("login switch refuses an invalid fake auth status")
        else:
            # Match chat-composer-claude.sh's existing auth-status fallback.
            auth = {"loggedIn": True, "subscriptionType": "pro"}
        profile = state.setdefault("profile", profile_seed())
        profile["account"]["email"] = email
        auth["email"] = email
        write_json(auth_path, auth)
        if marker is not None and "email" in marker:
            marker["email"] = email
            write_json(marker_path, marker)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("command", choices=("seed", "serve", "mode", "plan", "login", "next-grant"))
    parser.add_argument("root", type=Path)
    parser.add_argument("provider", nargs="?")
    parser.add_argument("mode", nargs="?")
    args = parser.parse_args()
    if args.command == "seed":
        seed(args.root)
    elif args.command == "mode":
        configure(args.root, args.provider, args.mode)
    elif args.command == "plan":
        configure_plan(args.root, args.provider)
    elif args.command == "login":
        configure_login(args.root, args.provider)
    elif args.command == "next-grant":
        configure_next_grant(args.root, args.provider)
    else:
        http = server(args.root)
        print(json.dumps({"url": f"http://127.0.0.1:{http.server_port}",
                          "token": FAKE_TOKEN, "organization": ORGANIZATION}), flush=True)
        http.serve_forever()


if __name__ == "__main__":
    main()
