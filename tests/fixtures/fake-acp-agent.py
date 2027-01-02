#!/usr/bin/python3
"""Offline Agent Client Protocol (v1) agent for cagents' ACP chat adapter.

It answers over stdio like `agy acp` or `muse acp`, without network access,
credentials or a model, and never touches the real agents' data. Its replies
copy the shapes of Antigravity 1.5.15's and Muse 1.4.23's `initialize` and
`session/new` answers: by default Antigravity's, Muse's when it is run as
`muse` or `muse-upstream` or with FAKE_ACP_SHAPE=muse. ACP arguments such as
`acp --disable-telemetry` are accepted and ignored, but for Antigravity's
`--app-data-dir DIR`, which keeps that process's conversations apart from
the ones it lists otherwise, as `agy` keeps them in ~/.gemini/DIR rather
than ~/.gemini/antigravity-cli, and `--cli_dir_name DIR`, the private
settings it was started with: without them it exits at once.

Each conversation is saved under the explicitly supplied FAKE_ACP_STATE
inside a marked fixture home as the session updates it sent, so
`session/load` replays it and `session/list` lists it, newest first.

The prompt chooses the turn, by the first of these words it contains as a
word:

  thoughts    short streamed thoughts, one of several paragraphs, between three
              shell commands, then an answer
  tools       a plan, a shell command, a file edit with its diff, then an answer
  work        replays the Claude Code turn in FAKE_ACP_WORK as ACP messages,
              shell commands and edits: the conversation-work fixture's
              pull requests and worktrees
  edits       one edit across several files (a two-hunk change, a new file and
              a deleted one), then a long rewrite of a single file
  permission  an edit that asks for approval first; refusing fails the edit,
              stopping the turn cancels it. Muse in allowAll doesn't ask
  hold        thinks until the turn is stopped (at most 60 seconds)
  background  starts a command in the background and waits, silent, for it
              to finish (FAKE_ACP_BACKGROUND_SECONDS, default 20); stopping
              the turn fails the command
  foreground  runs a command in the foreground and waits for it
              (FAKE_ACP_FOREGROUND_SECONDS, default 8, or until
              `release-foreground` exists under FAKE_ACP_STATE, which it then
              removes), reading what is sent meanwhile only once it returns;
              stopping the turn fails the command
  status      starts a subagent, then streams a long Markdown status reply;
              the subagent's usage arrives mid-reply, mid-code-span. A
              message sent meanwhile is read after the whole reply
              (FAKE_ACP_STATUS_CHUNK_SECONDS per 12 characters, default
              0.08; FAKE_ACP_STATUS_HOLD_SECONDS to wait mid-reply for one)
  subagent    starts a subagent, which asks to run `make check`; refusing
              it leaves the checks unrun, stopping the turn fails it. Add
              "recorded" for two invocations whose child link is on disk,
              or "idle approval"/"idle question" for a child request after
              the parent prompt has replied
  fleet       (Antigravity) starts FAKE_ACP_FLEET subagents (default 26), each
              with its own conversation on disk; all but the last three
              report back within seconds and one of those fails, while the
              parent keeps the turn open for FAKE_ACP_FLEET_SECONDS (default
              600), as a parent steered for hours does
  garbage     prints a line that is not JSON in the middle of its answer
  files       asks the client to read a file and reports what it was told
  mode        switches its own mode and reports its new config options
  title       names the conversation
  question    asks one question with `ask_question`, as Antigravity 1.5.20
              does: a form (`elicitation/create`) to a client that offers
              forms, otherwise numbered prose in the chat, ending the turn;
              `questions` adds a second one that takes any of its answers;
              `late question` sends the form only after Stop
  form        asks for a plain MCP form: one of fixed choices, and yes or
              no, neither of which takes typed text
  refuse      ends the turn with the `refusal` stop reason
  cron        sets a repeating job with `schedule`, whose turns never come;
              `end cron` ends it with `manage_task`
  auth        refuses the prompt until the user signs in
  allowance   refuses the prompt as a login with no usage allowance
  long        thinks and runs two commands, round after round, for a
              long live turn (FAKE_ACP_LONG_STEPS rounds, default 160)
  /compact    answers as a compaction command

A line "File candidate: TITLE", after the prompt's first, runs `cagents
candidates create` in the session's directory, so the candidate's author is
this session at this turn; the lines after it are the description.

Anything else is answered with a short thought and a streamed reply.

The exact prompt "Reproduce a broken ACP pipe." waits for "release-broken-pipe"
under FAKE_ACP_STATE. It then closes stdin before settling the turn, so an
already queued follow-up encounters a broken pipe.
The "hold-broken-pipe-exit" marker holds the process after the reply until
removed, allowing the fixture test to observe the closed input before exit.

A prompt sent while a turn runs is answered as Antigravity 1.5.17 answers
one: the running prompt ends at once with `end_turn`, and the turn goes on
under the new prompt, answering it before the turn's own reply. As Antigravity
1.5.25 does, it echoes nothing of the new prompt, and reads it only at its
next model response: once the running step's tools return, after reporting
the usage of the response it was writing. Stopping the turn first forgets
it. Muse's shape refuses it as a prompt already running.

For a failed first prompt followed by a successful steer in Antigravity,
send "Wait for a steer after a prompt failure", then steer with
"Continue after the first prompt fails".

While a turn waits for an answer, a prompt sent into it is refused as
Antigravity refuses one. An "unshown" prompt's turn waits so for an answer
it asked nobody for, until it is stopped.

Environment switches:
  FAKE_ACP_SHAPE=agy|muse   which agent's replies to copy
  FAKE_ACP_STATE=DIR        where conversations are saved
  FAKE_ACP_AUTH=initialize|new|load|list|prompt
                            refuse that request as signed out (-32000)
  FAKE_ACP_NO_LOAD=1        do not offer session/load
  FAKE_ACP_NOISE=1          print a line that is not JSON before answering
                            `initialize`
  FAKE_ACP_REPLAY=N         a loaded conversation starts with N extra
                            exchanges, for long histories
  FAKE_ACP_LOG=FILE         append every frame received, one per line
  FAKE_ACP_BACKGROUND_SECONDS=N
                            how long the `background` turn's command runs
  FAKE_ACP_FOREGROUND_SECONDS=N
                            how long the `foreground` turn's command runs
  FAKE_ACP_LONG_STEPS=N     how many rounds the `long` turn runs
  FAKE_ACP_WORK=FILE        Claude Code transcript lines the `work` turn
                            replays, as tests/fixtures/conversation-work.py
                            writes them
  FAKE_ACP_LOGIN_SECONDS=N  how long `login` waits before signing in
  FAKE_ACP_VERSION=V        the version `initialize` reports (default
                            `1.5.22` for Antigravity, `fixture` for Muse)
  FAKE_ACP_CANCEL_SECONDS=N how long a stopped turn takes to end after
                            `session/cancel`, as an agent that winds down
                            its work first (default 0)
  FAKE_ACP_LIST_PAGE=N      list N conversations a page, each page after
                            the first by the `nextCursor` of the one before
  FAKE_ACP_LIST_ORDER=oldest  list the oldest conversation first (default the
                            newest)
  FAKE_ACP_PRESENCE=1       hold the lock the agent holds on a conversation
                            while it has it open, under $HOME as the real
                            agent does: Antigravity's
                            ~/.gemini/antigravity-cli/presence/ID.lock, which
                            it leaves behind, and Muse's
                            $XDG_DATA_HOME/muse/sessions/YYYY/MM/DD/ID/.session.lock.
                            Beside its lock Muse also keeps the conversation's
                            session.jsonl, which here records only its names,
                            each automatic or the person's, and its prompts.
                            Only for a $HOME that is the fixture's own.
  FAKE_ACP_AUTH_FILE=FILE   the agent's sign-in record: `login` writes it and
                            `logout` removes it, as Muse's auth.json. Point it
                            only at a fixture's own file.

Files under FAKE_ACP_STATE switch states that last across processes:
  signed-out      every new or loaded session and every prompt is refused as
                  signed out; Muse's `logout` writes it and `login` removes it
  exit-after-auth-refusal  close the provider cleanly after refusing a prompt
                  for sign-in
  no-allowance    every prompt is refused as a login with no usage allowance,
                  and Muse's `usage --json` reports no allowance
  hang-probe      a session opened by a probe (`--app-data-dir`) never answers
  slow-list       wait 12 seconds before answering session/list
  keyring-locked  Antigravity's sign-in is in a locked desktop keyring: every
                  new or loaded session and every prompt is refused as signed
                  out, unless AGY_CLI_FORCE_FILE_TOKEN_STORAGE keeps it in a
                  file and the reported version (1.5.18 or later) honours it
  keyring-only    Antigravity's sign-in is in the desktop keyring alone, as
                  before cagents kept it in a file: an `agy` that keeps it in
                  a file is refused as signed out until it signs in again
  version         Antigravity's `initialize` reports this version
  initial-mode    starts a new session in the named mode
  permission-follows-settings  let Antigravity's edit fixture proceed without
                  asking when the launch switch or its settings allow it
  permission-follows-switch  let it proceed without asking only when the
                  process was launched with --dangerously-skip-permissions,
                  without reading its settings
  permission-lasts  ask permission with no way to allow it only once
  permission-options.json  use this array of ACP options instead of the
              defaults, including their agent-chosen IDs and labels
  organisation-account  ask before the edit even with that switch or setting,
                  unless the session's mode is accept-edits
  launches        when this file exists, each Antigravity process appends
                  its command-line arguments to it as one JSON line
  unavailable-mode omits the named mode from the advertised choices
  no-images       advertises no inline images; files still go as links
  reject-mode     rejects a request to set the mode
  ignore-mode     returns its current config without changing mode
  hold-mode       never answers a request to set the mode
  legacy-models   Muse advertises models through the dedicated model setter
  model-reply     reject, ignore, or empty: refuses, keeps its model, or
                  returns an empty settings response
  reasoning-reply reject, ignore, or empty: refuses, keeps its effort, or
                  returns an empty settings response
  quota-unavailable  Antigravity's `/usage` reports no summary for the account
  quota-hangs        Antigravity's `/usage` stalls until the probe times out
  quota-gemini-exhausted      Antigravity's Gemini pool has reached its limit
  quota-third-party-exhausted Antigravity's Claude and GPT pool has reached its limit
  quota-usage.json   custom Antigravity `/usage` groups JSON (buckets may pass
                     `remaining` and `reset_in` seconds relative to now)
  child-command-seconds  hold an approved subagent command for 0 to 30 seconds
                         (default 2), to capture its live state

Run with `--app-data-dir DIR`, as cagents' Antigravity probe runs `agy acp`,
it saves each new session's files under ~/.gemini/DIR the way agy does
(`conversations/ID.db`, `brain/ID/`, `annotations/ID.pbtxt` and
`implicit/ID.pb`), so a probe can be checked for leaving them behind.

In the Muse shape, `usage [--json]`, `login` and `logout` answer like Muse's
account commands. In the Antigravity shape, `--print /usage --output-format json`
reports two model pools with five-hour and weekly quota windows.
"""
import difflib
import fcntl
import json
import os
from pathlib import Path
import queue
import re
import sqlite3
import subprocess
import sys
import threading
import time
import uuid

sys.dont_write_bytecode = True
for _fixture_parent in Path(__file__).resolve().parents:
    if (_fixture_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_fixture_parent / "scripts"))
        break
from fixture_home import (
    atomic_fixture_write,
    open_fixture_write,
    require_fixture_home,
    require_fixture_write_target,
    unlink_fixture_file,
)

# The tokens Antigravity reports in each prompt's reply.
USAGE = {"totalTokens": 30, "inputTokens": 20, "outputTokens": 10}
BROKEN_PIPE_PROMPT = [{"type": "text", "text": "Reproduce a broken ACP pipe."}]
# A prompt with a line beginning so files the session's work as a candidate:
# the rest of that line is its title, and the lines after it the description.
CANDIDATE_PROMPT = "\nFile candidate:"
BROKEN_PIPE_RELEASE = "release-broken-pipe"
BROKEN_PIPE_HOLD_EXIT = "hold-broken-pipe-exit"
BROKEN_PIPE_WAIT_SECONDS = 180

AGY_MODES = [
    ("default", "Default", "Ask before edits and commands, per your permission settings."),
    ("accept-edits", "Accept edits", "Approve file edits in the workspace without asking."),
    ("auto", "Auto", "Approve edits and safe commands; ask before irreversible actions."),
    ("plan", "Plan", "Plan carefully before executing a task."),
]
# Real identifiers, which routing and levels key on, under names that say
# they are the fixture's.
AGY_MODELS = [
    ("gemini-3.8-flash", "Fixture Flash"),
    ("gemini-4-neon", "Fixture Neon"),
    ("gemini-pro-orchestrator-neon", "Fixture Orchestrator"),
    ("gpt-oss-120b-medium", "Fixture GPT-OSS"),
]
AGY_LEVELS = [("low", "Low"), ("medium", "Medium"), ("high", "High"), ("xhigh", "Extra")]
# As agy 1.x lists them: its thinking option names every level, but each
# model offers its own, which its `models` state spells as combined
# identifiers. Flash has no Extra, and some models take no level at all.
AGY_MODEL_LEVELS = {
    "gemini-3.8-flash": ["low", "medium", "high"],
    "gemini-4-neon": ["low", "medium", "high", "xhigh"],
}
MUSE_MODES = [
    ("allowAll", "Allow all", "Run every action without asking for approval"),
    ("promptUnmatched", "Ask before unmatched actions",
     "Ask for approval when no permission rule covers the action"),
    ("onRequest", "Ask on request", "Ask for approval only when the action requires it"),
    ("denyUnmatched", "Deny unmatched actions", "Refuse any action no permission rule covers"),
]
MUSE_MODELS = [("muse-spark-1.2", "Fixture Spark"),
               ("muse-spark-1.2-contributor", "Fixture Spark Contributor"),
               ("muse-wonder-1.0", "Fixture Wonder")]
# Muse 1.4.24 offers a reasoning option only for some models, listing just
# the tiers its catalog describes, with the description as the name.
MUSE_LEVELS = {
    "muse-spark-1.2": [("xhigh", "Use this for deepest analysis and complex fixes.")],
    "muse-spark-1.2-contributor": [("xhigh", "Use this for deepest analysis and complex fixes.")],
}
# Muse names a new session with two random words before it is asked anything.
MUSE_NAMES = ["cyan-wezen", "quiet-heron", "weathered-planetesimal"]
OPENCODE_MODES = [
    ("build", "Build", "Default interactive coding agent"),
    ("plan", "Plan", "Read-only exploration and planning mode"),
]
OPENCODE_MODELS = [
    ("opencode/big-pickle", "Fixture Big Pickle"),
    ("openai/gpt-5", "Fixture GPT-5"),
]
# Matches OpenCode 1.17.13: `effort` is omitted for models without variants
# (`opencode/big-pickle`) and dynamically appears when selecting `openai/gpt-5`.
OPENCODE_LEVELS = {
    "openai/gpt-5": [
        ("minimal", "Minimal"),
        ("low", "Low"),
        ("medium", "Medium"),
        ("high", "High"),
    ],
}
# Mistral Vibe 3.2.10 lists `smart-approve` too, only where it is rolled out.
VIBE_MODES = [
    ("ask", "Ask", "Requires approval for tool executions"),
    ("accept-edits", "Accept Edits", "Auto-approves file edits only"),
    ("auto-approve", "Auto Approve", "Auto-approves all tool executions"),
]
VIBE_MODELS = [
    ("devstral-2", "Fixture Devstral 2"),
    ("mistral-large-latest", "Fixture Mistral Large"),
]
VIBE_LEVELS = {
    "devstral-2": [("off", "Off"), ("low", "Low"), ("medium", "Medium"), ("high", "High"), ("xhigh", "Extra High")],
    "mistral-large-latest": [("off", "Off"), ("low", "Low"), ("medium", "Medium"), ("high", "High")],
}
# The agent's own commands, then the skills it can be asked for, which ACP
# lists alike: Antigravity lists its commands first, Muse 1.4.24 marks those
# taking an argument with an input hint. Antigravity's are 1.6.4's.
OWN_COMMANDS = {
    "agy": [
        {"name": "goal", "description": "Run until the specified goal is completely finished."},
        {"name": "compact", "description": "Summarize the conversation to free context"},
        {"name": "schedule",
         "description": "Run an instruction on a recurring schedule or as a one-time timer."},
        {"name": "browser", "description": "Invoke a browser agent for web tasks."},
        {"name": "plan", "description": "Plan carefully before executing a task."},
        {"name": "grill-me", "description": "Interview me to align on a plan."},
        {"name": "teamwork",
         "description": "Invoke a team of agents to autonomously tackle large projects."},
        {"name": "boost",
         "description": "Invoke the Boost multi-agent orchestrator for complex tasks."},
        {"name": "usage", "description": "Show session token usage and account quota"},
    ],
    "muse": [
        {"name": "compact", "description": "Summarize the conversation to free context"},
        {"name": "review", "description": "Review the current changes",
         "input": {"hint": "what to review"}},
    ],
    "opencode": [
        {"name": "init", "description": "Initialize project instructions"},
        {"name": "review", "description": "Review current changes"},
        {"name": "compact", "description": "Compact conversation history"},
    ],
    # Those of `vibe-acp` 3.2.10 that work in any session.
    "vibe": [
        {"name": "help", "description": "Show available commands and keyboard shortcuts"},
        {"name": "compact",
         "description": "Compact conversation history by summarizing. Optionally pass instructions to guide the summary",
         "input": {"hint": "Optional instructions to guide the compaction summary"}},
        {"name": "reload",
         "description": "Reload configuration, agent instructions, and skills from disk"},
        {"name": "log", "description": "Show path to current session log directory"},
        {"name": "usage", "description": "Show Vibe plan usage and when it resets"},
    ],
}
SHARED_SKILLS = [
    {"name": "commits", "description": "Create Conventional Commit commit(s) from all current changes."},
    {"name": "solve-task", "description": "Solve a discrete ticket."},
    {"name": "writing-copy", "description": "Use when writing prose that people will read."},
]

# Declarative per-provider ACP fixture shapes. Adding a new ACP provider
# (such as OpenCode or Mistral Vibe) adds one entry here with its modes,
# models, reasoning configOption id/levels, commands, and capabilities.
SHAPES = {
    "agy": {
        "program_prefixes": ("agy",),
        "agent_name": "Antigravity ACP Server",
        "default_version": "1.5.22",
        "auth_methods": [{"id": "oauth-personal", "name": "Log in with Google"}],
        "signed_out_message": "Authentication required: sign in to the fake agent",
        "modes": AGY_MODES,
        "default_mode": "default",
        "models": AGY_MODELS,
        "default_model": "gemini-3.8-flash",
        "default_level": "low",
        "reasoning_option_id": "thought_level",
        "reasoning_option_name": "Thinking Level",
        "all_levels": AGY_LEVELS,
        "model_levels": AGY_MODEL_LEVELS,
        "combined_models": True,
        "resets_level_on_model_change": False,
        "steers": True,
        "auto_approve_modes": set(),
        "own_commands": OWN_COMMANDS["agy"],
        "session_meta": {"antigravity": {"tier": {"name": "Google AI Pro", "id": "g1-pro-tier"}}},
        "usage": {"used": 1200, "size": 200000},
        "prompt_usage": USAGE,
        "picks_names": False,
    },
    "muse": {
        "program_prefixes": ("muse",),
        "agent_name": "muse",
        "default_version": "fixture",
        "auth_methods": [{"id": "muse-login", "name": "Log in to Muse"}],
        "signed_out_message": "log in to Muse before opening a session",
        "modes": MUSE_MODES,
        "default_mode": "onRequest",
        "models": MUSE_MODELS,
        "default_model": "muse-spark-1.2",
        "default_level": None,
        "reasoning_option_id": "thought_level",
        "reasoning_option_name": "Reasoning effort",
        "all_levels": None,
        "model_levels": MUSE_LEVELS,
        "combined_models": False,
        "resets_level_on_model_change": True,
        "steers": False,
        "auto_approve_modes": {"allowAll"},
        "own_commands": OWN_COMMANDS["muse"],
        "session_meta": None,
        "usage": {"used": 0, "size": 0, "_meta": {"dev.muse": {"contextSizeUnknown": True}}},
        "prompt_usage": None,
        "picks_names": True,
    },
    "opencode": {
        "program_prefixes": ("opencode",),
        "agent_name": "OpenCode",
        "default_version": "1.17.13",
        "auth_methods": [
            {
                "id": "opencode-login",
                "name": "Login with opencode",
                "description": "Run `opencode auth login` in the terminal",
            }
        ],
        "signed_out_message": "Authentication required: run `opencode auth login`",
        "modes": OPENCODE_MODES,
        "default_mode": "build",
        "models": OPENCODE_MODELS,
        "default_model": "opencode/big-pickle",
        "default_level": None,
        "reasoning_option_id": "effort",
        "reasoning_option_name": "Effort",
        "all_levels": None,
        "model_levels": OPENCODE_LEVELS,
        "combined_models": False,
        "resets_level_on_model_change": True,
        "steers": False,
        "auto_approve_modes": set(),
        "own_commands": OWN_COMMANDS["opencode"],
        "session_meta": None,
        "session_capabilities": {"close": {}, "fork": {}, "list": {}, "resume": {}},
        "usage": {"used": 1400, "size": 200000},
        "prompt_usage": None,
        "picks_names": False,
    },
    "vibe": {
        "program_prefixes": ("vibe",),
        "agent_name": "@mistralai/mistral-vibe",
        "agent_title": "Mistral Vibe",
        "default_version": "3.2.10",
        "auth_methods": [
            {
                "id": "vibe-setup",
                "name": "Run Mistral Vibe setup",
                "description": "Run `vibe --setup` in the terminal",
                "type": "terminal",
                "args": ["--setup"],
            }
        ],
        "signed_out_message": "Authentication required: run `vibe --setup` to sign in to Mistral Vibe",
        "modes": VIBE_MODES,
        "default_mode": "accept-edits",
        "models": VIBE_MODELS,
        "default_model": "devstral-2",
        "default_level": "medium",
        "reasoning_option_id": "thinking",
        "reasoning_option_name": "Thinking",
        "all_levels": None,
        "model_levels": VIBE_LEVELS,
        "combined_models": False,
        "resets_level_on_model_change": False,
        "steers": False,
        "auto_approve_modes": {"auto-approve"},
        "own_commands": OWN_COMMANDS["vibe"],
        "session_meta": None,
        "session_capabilities": {
            "close": {},
            "delete": {},
            "list": {},
            "fork": {},
            "resume": {},
            "title": {},
        },
        "usage": {
            "used": 1800,
            "size": 256000,
            "cost": {"amount": 0.0042, "currency": "USD"},
        },
        "prompt_usage": None,
        "picks_names": False,
    },
}


def detect_shape():
    if explicit := os.environ.get("FAKE_ACP_SHAPE"):
        return explicit if explicit in SHAPES else "agy"
    program = os.path.basename(sys.argv[0])
    for name, spec in SHAPES.items():
        if any(program.startswith(prefix) for prefix in spec["program_prefixes"]):
            return name
    return "agy"


SHAPE = detect_shape()
PROFILE = SHAPES[SHAPE]
COMMANDS = PROFILE["own_commands"] + SHARED_SKILLS

ARGS = sys.argv[1:]
AGY_HOME = None
if SHAPE == "agy":
    for index, argument in enumerate(ARGS):
        flag, separator, value = argument.partition("=")
        if flag in ("--gemini_dir", "--gemini-dir"):
            AGY_HOME = value if separator else ARGS[index + 1]
            del ARGS[index:index + (1 if separator else 2)]
            break
STATE = os.path.join(AGY_HOME, "fixture") if AGY_HOME else os.environ.get("FAKE_ACP_STATE", "")
if SHAPE == "vibe" and not STATE and os.environ.get("VIBE_HOME"):
    STATE = os.path.join(os.environ["VIBE_HOME"], "fixture")
# Sign-in and switches are shared by this account's ACP and usage processes.
MARKS = STATE
APP_DATA = "antigravity-cli"
if SHAPE == "agy":
    for index, argument in enumerate(ARGS):
        if argument == "--app-data-dir" and index + 1 < len(ARGS):
            APP_DATA = ARGS[index + 1]
        elif argument.startswith("--app-data-dir="):
            APP_DATA = argument.split("=", 1)[1]
if APP_DATA != "antigravity-cli":
    STATE = os.path.join(STATE, "app-data", APP_DATA.replace("/", "_"))
AUTH = os.environ.get("FAKE_ACP_AUTH", "")
LOG = os.path.join(MARKS, "frames.log") if AGY_HOME else os.environ.get("FAKE_ACP_LOG")
WORK = os.environ.get("FAKE_ACP_WORK")
AGY_DATA = (Path(AGY_HOME) if AGY_HOME else Path.home() / ".gemini") / APP_DATA
# A probe adds mock session files to the directory it uses for scratch data.
PROBE_DATA = AGY_DATA if APP_DATA != "antigravity-cli" else None

out_lock = threading.Lock()


def send(value):
    with out_lock:
        sys.stdout.write(json.dumps(value) + "\n")
        sys.stdout.flush()


def keep(stream):
    """Has the disk keep a record as Muse does. The daemon does so for the database
    that Antigravity writes, which these files stand in for."""
    stream.flush()
    os.fsync(stream.fileno())


def noise(text):
    with out_lock:
        sys.stdout.write(text + "\n")
        sys.stdout.flush()


def reply(id, result):
    send({"jsonrpc": "2.0", "id": id, "result": result})


def fail(id, code, message):
    send({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})


def signed_out(id):
    fail(id, -32000, PROFILE["signed_out_message"])


def logged_out():
    """Signed out until `login`: the state's marker, written by `logout`, or,
    for Antigravity, a sign-in kept in a desktop keyring that is locked."""
    if AGY_HOME and not (Path(AGY_HOME) / APP_DATA / "antigravity-oauth-token").is_file():
        return True
    return marked("signed-out") or keyring_locked() or keyring_only()


def version():
    """The version `initialize` reports: Antigravity's `version` state file,
    else FAKE_ACP_VERSION, else a current version for the fixture's shape."""
    current = PROFILE["default_version"]
    if SHAPE == "agy" and marked("version"):
        with open(os.path.join(MARKS, "version")) as recorded:
            return recorded.read().strip() or current
    return os.environ.get("FAKE_ACP_VERSION") or current


def keyring_locked():
    """While Antigravity's `keyring-locked` state is marked, as after a boot
    with no graphical login, its sign-in is out of reach unless it keeps it
    in a file: AGY_CLI_FORCE_FILE_TOKEN_STORAGE is set, and it is 1.5.18 or
    later, the first version known to honour that."""
    if SHAPE != "agy" or not marked("keyring-locked"):
        return False
    return not keeps_sign_in_in_file()


def keeps_sign_in_in_file():
    """Whether this Antigravity reads its sign-in from a file:
    AGY_CLI_FORCE_FILE_TOKEN_STORAGE is set and it is 1.5.18 or later."""
    if not os.environ.get("AGY_CLI_FORCE_FILE_TOKEN_STORAGE"):
        return False
    numbers = re.findall(r"\d+", version())[:3]
    return len(numbers) != 3 or tuple(map(int, numbers)) >= (1, 5, 18)


def keyring_only():
    """While Antigravity's `keyring-only` state is marked, its sign-in is in
    the keyring alone, so one that reads it from a file has none."""
    return SHAPE == "agy" and marked("keyring-only") and keeps_sign_in_in_file()


def marked(name):
    return os.path.exists(os.path.join(MARKS, name))


def wait_for_pipe_marker(path, present):
    deadline = time.monotonic() + BROKEN_PIPE_WAIT_SECONDS
    while path.is_file() != present:
        if time.monotonic() >= deadline:
            return False
        time.sleep(0.1)
    return True


def agy_settings_path():
    """The settings this process was started to read: the account's, or the
    private ones `--cli_dir_name` names. What real agy does without the
    latter is not recorded. This one stops, so that a chat whose pinned
    settings got lost fails instead of appearing to ask as it should."""
    name = None
    for index, argument in enumerate(ARGS):
        if argument == "--cli_dir_name" and index + 1 < len(ARGS):
            name = ARGS[index + 1]
        elif argument.startswith("--cli_dir_name="):
            name = argument.split("=", 1)[1]
    if name is None:
        return AGY_DATA / "settings.json"
    # agy cleans the joined path by its text, before any link in it counts.
    settings = Path(os.path.normpath(AGY_DATA / name)) / "settings.json"
    if not settings.is_file():
        print("agy (fixture): the private settings named at launch are missing",
              file=sys.stderr, flush=True)
        raise SystemExit(1)
    return settings


def agy_proceeds_without_asking():
    if "--dangerously-skip-permissions" in ARGS:
        return True
    settings = require_fixture_home("HOME", agy_settings_path())
    try:
        return json.loads(settings.read_text()).get("toolPermission") == "always-proceed"
    except FileNotFoundError:
        return False


STATUS_REPLY = (
    "Status update:\n\n"
    "1. **Release build (`v2.4.0-rc1`):** green on all three lanes.\n"
    "   - **Packaging (`44d950fb`):** cancelled the redundant `43137` run and folding `uint8",
    "` `unpack_bits`, `smiles_score` formal charge, `batch.py` `heads>0`, and per-adduct "
    "`iso_delta` before `v10-f0` trains.\n"
    "   - **Docs (`9fdc30a4`):** the migration guide is in review; screenshots are current.\n"
    "2. **Release checks:** the subagent is running `make check`; the last run passed all "
    "214 checks.\n\n"
    "Next: tag `v2.4.0-rc1` once the checks report back.",
)


def child_command_seconds():
    path = Path(MARKS) / "child-command-seconds"
    if not path.is_file():
        return 2
    try:
        path = require_fixture_home("subagent command duration", path)
        with path.open() as duration:
            seconds = int(duration.read(16))
    except (OSError, ValueError):
        return 2
    return max(0, min(30, seconds))


def setting_reply(setting):
    path = Path(MARKS) / f"{setting}-reply"
    return path.read_text().strip() if path.is_file() else None


def no_allowance(id):
    """A prompt refused as Muse refuses one from a login with no subscription
    allowance. Muse's own reply was not captured: its service answered 402
    Payment Required, and this carries that reason in the error's data the
    way ACP agents report a failed model request."""
    send({"jsonrpc": "2.0", "id": id, "error": {
        "code": -32603, "message": "Internal error",
        "data": {"message": "model request failed: 402 Payment Required: "
                            "this login has no subscription allowance"}}})


def varint(value):
    if value < 128:
        return bytes([value])
    return bytes([(value & 127) | 128]) + varint(value >> 7)


def field(number, value):
    """A field of agy's protobuf messages: a count, text or a message."""
    if isinstance(value, int):
        return varint(number << 3) + varint(value)
    value = value.encode() if isinstance(value, str) else value
    return varint((number << 3) | 2) + varint(len(value)) + value


def open_steps(conversation):
    """The database agy keeps of a conversation, with a row for each step."""
    root = require_fixture_home("Antigravity data", AGY_DATA)
    path = root / "conversations" / f"{conversation}.db"
    for suffix in ("", "-wal", "-shm", "-journal"):
        require_fixture_write_target("Antigravity database", f"{path}{suffix}")
    path.parent.mkdir(parents=True, exist_ok=True)
    db = sqlite3.connect(path)
    db.execute("PRAGMA journal_mode=WAL")
    db.execute("CREATE TABLE IF NOT EXISTS steps (idx INTEGER PRIMARY KEY, "
               "step_type INTEGER NOT NULL DEFAULT 0, status INTEGER NOT NULL DEFAULT 0, "
               "metadata BLOB, step_payload BLOB, step_format INTEGER NOT NULL DEFAULT 0)")
    return db


class Steps:
    """Saves what a session's updates say as agy 1.6.6 saves its steps."""

    def __init__(self, conversation):
        self.db = open_steps(conversation)
        self.said = None  # the kind of the text being streamed, and it
        self.calls = {}
        self.under_way = {}  # the row of each call saved before it ended

    def wait(self, call):
        """Saves a call that waits for approval, which agy does before it asks."""
        self.flush()
        self.under_way[call["toolCallId"]] = self.insert(132, 9, self.call(call))

    def add(self, update):
        kind = update["sessionUpdate"]
        if kind.endswith("_chunk"):
            text = update["content"].get("text")
            if text is not None:
                if self.said and self.said[0] != kind:
                    self.flush()
                self.said = (kind, (self.said[1] if self.said else "") + text)
        elif kind.startswith("tool_call"):
            self.flush()
            call = self.calls.setdefault(update["toolCallId"], {})
            call.update(update)
            if call.get("status") in ("completed", "failed"):
                self.insert(132, 3 if call["status"] == "completed" else 7,
                            self.call(self.calls.pop(update["toolCallId"])),
                            self.under_way.pop(update["toolCallId"], None))

    def write(self, text):
        self.add({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}})

    def flush(self):
        if self.said is None:
            return
        (kind, text), self.said = self.said, None
        if kind == "user_message_chunk":
            self.insert(14, 3, field(19, field(3, field(1, text))))
        else:
            self.insert(15, 3, field(20, field(3 if kind == "agent_thought_chunk" else 1, text)))

    def insert(self, kind, status, payload, row=None):
        """Saves a step, over the one in `row` if it was saved before."""
        with self.db:
            return self.db.execute(
                "INSERT OR REPLACE INTO steps (idx, step_type, status, step_payload) "
                "VALUES (?, ?, ?, ?)", (row, kind, status, field(4, status) + payload)).lastrowid

    @staticmethod
    def call(call):
        given, output = call.get("rawInput") or {}, call.get("rawOutput") or {}
        diff = next((part for part in call.get("content") or [] if part.get("type") == "diff"), None)
        if diff:
            name, given = "edit_file", {"Path": diff["path"]}
            lines = [line for line in difflib.ndiff((diff.get("oldText") or "").splitlines(),
                                                    diff["newText"].splitlines()) if line[0] != "?"]
            change = field(2, diff["path"]) + field(3, b"".join(
                field(3, field(1, line[2:]) + field(2, {"+": 1, "-": 2}.get(line[0], 0)))
                for line in lines))
            if diff.get("oldText") is None:
                change = field(1, 1) + change
            result = field(6, field(2, change))
        elif "CommandLine" in given:
            name = "run_command"
            result = (field(1, output.get("output") or "") +
                      field(6, field(2, field(1, output.get("exit_code") or 0))))
        else:
            name, result = call.get("name") or call.get("title") or "tool", b""
        asked = field(1, call["toolCallId"]) + field(2, name) + field(3, json.dumps(given))
        return field(5, field(4, asked)) + field(140, field(2, result))

    def close(self):
        self.flush()
        self.db.close()


class Session:
    def __init__(self, id, cwd):
        self.id = id
        self.steps = None
        self.cwd = cwd
        self.mode = PROFILE["default_mode"]
        self.model = PROFILE["default_model"]
        self.level = PROFILE["default_level"]
        if SHAPE != "agy" and marked("initial-model"):
            self.model = (Path(MARKS) / "initial-model").read_text().strip()
        if marked("initial-mode"):
            self.mode = (Path(MARKS) / "initial-mode").read_text().strip()
        self.title = None
        self.lock = None
        # A model response is streaming: written of since its last usage.
        self.streaming = False

    def muse_folder(self):
        """Where Muse keeps the conversation, by the day it was started."""
        data = os.environ.get("XDG_DATA_HOME") or os.path.join(
            os.environ["HOME"], ".local", "share")
        sessions = Path(data) / "muse" / "sessions"
        return next(sessions.glob(f"*/*/*/{self.id}"),
                    sessions / time.strftime("%Y/%m/%d") / self.id)

    def log_muse(self, payload_type, payload):
        """Adds a record to the log Muse keeps of the conversation."""
        if not os.environ.get("FAKE_ACP_PRESENCE") or SHAPE != "muse":
            return
        record = {"schema_version": 1, "stream": {"kind": "session", "id": self.id},
                  "record_type": "event", "durability": "durable",
                  "recorded_at": time.time_ns() // 1000,
                  "payload_type": payload_type, "payload_schema_version": 1,
                  "payload": payload}
        with open_fixture_write("session log", self.muse_folder() / "session.jsonl", "a") as log:
            log.write(json.dumps(record) + "\n")
            keep(log)

    def hold_presence(self):
        """Locks the conversation as the agent does while it has it open."""
        if not os.environ.get("FAKE_ACP_PRESENCE") or self.lock is not None:
            return
        if SHAPE == "muse":
            path = self.muse_folder() / ".session.lock"
        elif SHAPE == "agy":
            path = AGY_DATA / "presence" / (self.id + ".lock")
        else:
            return
        self.lock = open_fixture_write("presence lock", path, "a")
        fcntl.flock(self.lock, fcntl.LOCK_EX)

    def release_presence(self):
        if self.lock is not None:
            self.lock.close()
            self.lock = None
        if self.steps is not None:
            self.steps.close()
            self.steps = None

    def save_step(self, update):
        """Saves it where agy does, which reads a conversation back from there."""
        if not os.environ.get("FAKE_ACP_PRESENCE") or SHAPE != "agy":
            return
        if self.steps is None:
            self.steps = Steps(self.id)
        self.steps.add(update)

    def path(self):
        return Path(STATE) / "sessions" / (self.id + ".jsonl")

    def update(self, update, record=True, live=True):
        path = None
        if record and update["sessionUpdate"] in (
                "user_message_chunk", "agent_message_chunk", "agent_thought_chunk",
                "tool_call", "tool_call_update", "plan"):
            path = self.path()
            require_fixture_write_target("FAKE_ACP_STATE", path)
        if live:
            send({"jsonrpc": "2.0", "method": "session/update",
                  "params": {"sessionId": self.id, "update": update}})
            if update["sessionUpdate"] in ("agent_message_chunk", "agent_thought_chunk"):
                self.streaming = True
            elif update["sessionUpdate"] == "usage_update":
                self.streaming = False
        if path is not None:
            with open_fixture_write("FAKE_ACP_STATE", path, "a") as saved:
                saved.write(json.dumps(update) + "\n")
                keep(saved)
            self.save_step(update)

    def modes(self):
        modes = PROFILE["modes"]
        if marked("unavailable-mode"):
            omitted = (Path(MARKS) / "unavailable-mode").read_text().strip()
            return [mode for mode in modes if mode[0] != omitted]
        return modes

    def config_options(self):
        mode = {"id": "mode", "name": "Mode", "category": "mode", "type": "select",
                "currentValue": self.mode,
                "options": [{"value": v, "name": n, "description": d} for v, n, d in self.modes()]}
        models = PROFILE["models"]
        model = {"id": "model", "name": "Model", "category": "model", "type": "select",
                 "currentValue": self.model,
                 "options": [{"value": v, "name": n} for v, n in models]}
        reasoning_id = PROFILE["reasoning_option_id"]
        reasoning_name = PROFILE["reasoning_option_name"]
        if PROFILE["all_levels"] is None:
            options = [mode] if marked("legacy-models") else [mode, model]
            levels = PROFILE["model_levels"].get(self.model)
            if not levels:
                return options
            if self.model == "muse-spark-1.2" and marked("spark-low-reasoning"):
                levels = [("low", "Use this for quick replies."), *levels]
            if self.level not in [v for v, _ in levels]:
                self.level = levels[0][0]
            return [*options, {"id": reasoning_id, "name": reasoning_name,
                     "category": "thought_level", "type": "select", "currentValue": self.level,
                     "options": [{"value": v, "name": n} for v, n in levels]}]
        level = {"id": reasoning_id, "name": reasoning_name, "category": "thought_level",
                 "type": "select", "currentValue": self.level,
                 "options": [{"value": v, "name": n} for v, n in PROFILE["all_levels"]]}
        return [model, level, mode]

    def agy_combined_models(self):
        names = dict(PROFILE["all_levels"])
        combined = []
        for v, n in PROFILE["models"]:
            levels = PROFILE["model_levels"].get(v)
            if not levels:
                combined.append({"modelId": v, "name": n})
            combined.extend({"modelId": f"{v}-{level}", "name": f"{n} ({names[level]})"}
                            for level in levels or [])
        return combined

    def setup(self, session_id=True):
        result = {
            "modes": {"currentModeId": self.mode,
                      "availableModes": [{"id": v, "name": n, "description": d}
                                         for v, n, d in self.modes()]},
            "configOptions": self.config_options(),
        }
        if PROFILE["combined_models"]:
            result["models"] = {
                "availableModels": self.agy_combined_models(),
                "currentModelId": (f"{self.model}-{self.level}"
                                   if self.level in PROFILE["model_levels"].get(self.model, [])
                                   else self.model),
            }
        elif marked("legacy-models"):
            result["models"] = {
                "currentModelId": self.model,
                "availableModels": [{"modelId": v, "name": n} for v, n in PROFILE["models"]],
            }
        if PROFILE["session_meta"]:
            result["_meta"] = PROFILE["session_meta"]
        if session_id:
            result["sessionId"] = self.id
        return result


class Agent:
    def __init__(self):
        self.inbox = queue.Queue()
        self.sessions = {}
        self.next_request = 0
        self.responses = {}
        self.cancelled = set()
        # By session: the prompt the running turn answers last, and the
        # messages sent into the turn that it has yet to answer.
        self.owed = {}
        self.steered = {}
        # The conversations whose turn waits for an answer, which take no
        # message meanwhile.
        self.awaiting = set()
        self.prompt_pipe_closed = threading.Event()
        self.broken_pipe_exit_gate = None
        # Whether the client offered form elicitation in `initialize`.
        self.forms = False

    def read(self):
        # Whatever ends the input, the agent hears that it ended and exits.
        end = None
        try:
            for line in sys.stdin:
                line = line.strip()
                if not line:
                    continue
                if LOG:
                    with open_fixture_write("FAKE_ACP_LOG", LOG, "a") as log:
                        log.write(line + "\n")
                try:
                    frame = json.loads(line)
                except ValueError:
                    continue
                if isinstance(frame, dict):
                    if (frame.get("method") == "session/prompt"
                            and (frame.get("params") or {}).get("prompt") == BROKEN_PIPE_PROMPT):
                        state = Path(os.environ.get("FAKE_ACP_STATE") or MARKS)
                        release = require_fixture_home("FAKE_ACP_STATE", state / BROKEN_PIPE_RELEASE)
                        self.broken_pipe_exit_gate = require_fixture_home(
                            "FAKE_ACP_STATE", state / BROKEN_PIPE_HOLD_EXIT
                        )
                        self.inbox.put(frame)
                        if wait_for_pipe_marker(release, True):
                            # Closing from the reader leaves no blocked read
                            # on the pipe when the turn settles.
                            os.close(sys.stdin.fileno())
                            self.prompt_pipe_closed.set()
                        return
                    self.inbox.put(frame)
        except SystemExit as refusal:
            end = refusal
        finally:
            self.inbox.put(end)

    def receive(self, timeout=None):
        frame = self.inbox.get(timeout=timeout)
        if isinstance(frame, SystemExit):
            raise frame
        return frame

    def call(self, method, params):
        self.next_request += 1
        id = f"agent-{self.next_request}"
        send({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
        return id

    def pump(self, timeout):
        """Handles one incoming frame within `timeout` seconds; a prompt
        waiting on the client keeps answering everything else meanwhile."""
        try:
            frame = self.receive(timeout)
        except queue.Empty:
            return True
        if frame is None:
            raise SystemExit
        self.dispatch(frame, in_turn=True)
        return True

    def wait_response(self, id, session, deadline=60):
        end = time.time() + deadline
        self.awaiting.add(session.id)
        while id not in self.responses and time.time() < end:
            self.pump(0.1)
        self.awaiting.discard(session.id)
        return self.responses.pop(id, None)

    def pause(self, seconds, session):
        end = time.time() + seconds
        while time.time() < end and session.id not in self.cancelled:
            self.pump(max(0.0, min(0.05, end - time.time())))
        return session.id in self.cancelled

    def run(self):
        threading.Thread(target=self.read, daemon=True).start()
        while True:
            frame = self.receive()
            if frame is None:
                return
            self.dispatch(frame, in_turn=False)

    def dispatch(self, frame, in_turn):
        method = frame.get("method")
        id = frame.get("id")
        params = frame.get("params") or {}
        if method is None:
            if id is not None:
                self.responses[id] = frame
            return
        if method == "session/cancel":
            self.cancelled.add(params.get("sessionId"))
            return
        if id is None:
            return
        handler = getattr(self, "on_" + method.replace("/", "_"), None)
        if handler is None:
            return fail(id, -32601, f"Method not found: {method}")
        if method == "session/prompt" and in_turn and params.get("sessionId") in self.owed:
            return self.steer(id, params)
        handler(id, params)

    def steer(self, id, params):
        """A prompt sent into the running turn: Antigravity answers the
        prompt it was running and carries on under this one."""
        session = self.sessions.get(params.get("sessionId"))
        if not PROFILE["steers"] or session is None or session.id not in self.owed:
            return fail(id, -32600, "A prompt is already running")
        if session.id in self.awaiting:
            return fail(id, -32603, f"Can't add this prompt to session {session.id}: the running "
                        "prompt is waiting for a permission or question answer; answer it or "
                        "send session/cancel, then send this prompt again")
        blocks = params.get("prompt") or []
        text = " ".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        if text.strip() == "Continue after the first prompt fails":
            fail(self.owed[session.id], -32603, "The first prompt failed its offline check.")
        else:
            reply(self.owed[session.id], {"stopReason": "end_turn", "usage": USAGE})
        self.owed[session.id] = id
        self.steered.setdefault(session.id, []).append((text, blocks))

    def answer_steered(self, session):
        """Answers each message sent into the turn with a response of its
        own. A response still streaming ends first, reporting its usage: the
        model reads a message only as its next response begins, and only then
        records it, unechoed, for a later load to replay. A stop forgets it."""
        if self.steered.get(session.id) and session.streaming:
            self.usage(session)
        for text, blocks in self.steered.pop(session.id, []):
            for block in blocks:
                session.update({"sessionUpdate": "user_message_chunk", "content": block},
                               live=False)
            self.say(session, "Fake answer to: " + (text.strip().splitlines() or [""])[0][:200])
            self.usage(session)

    def usage(self, session):
        session.update({"sessionUpdate": "usage_update", **PROFILE["usage"]}, record=False)

    def on_initialize(self, id, params):
        elicitation = (params.get("clientCapabilities") or {}).get("elicitation") or {}
        self.forms = isinstance(elicitation, dict) and "form" in elicitation
        if os.environ.get("FAKE_ACP_NOISE"):
            noise("fake-acp-agent: starting up (this line is not JSON)")
        if AUTH == "initialize":
            return signed_out(id)
        load = not os.environ.get("FAKE_ACP_NO_LOAD")
        capabilities = {
            "loadSession": load,
            "promptCapabilities": {"image": not marked("no-images"), "audio": False,
                                   "embeddedContext": True},
            "sessionCapabilities": PROFILE.get(
                "session_capabilities", {"list": {}, "resume": {}, "close": {}}
            ),
        }
        agent_info = {"name": PROFILE["agent_name"], "version": version()}
        if "agent_title" in PROFILE:
            agent_info["title"] = PROFILE["agent_title"]
        reply(id, {"protocolVersion": 1, "agentCapabilities": capabilities,
                   "agentInfo": agent_info,
                   "authMethods": PROFILE["auth_methods"]})

    def on_session_new(self, id, params):
        if AUTH == "new" or logged_out():
            return signed_out(id)
        session = Session(str(uuid.uuid4()), params.get("cwd", ""))
        self.sessions[session.id] = session
        session.hold_presence()
        self.remember(session)
        if PROBE_DATA:
            # What agy keeps of every session it opens, a probe's included.
            brain = require_fixture_home("HOME", Path(PROBE_DATA) / "brain" / session.id)
            brain.mkdir(parents=True, exist_ok=True)
            for store, suffix in (("conversations", ".db"), ("annotations", ".pbtxt"), ("implicit", ".pb")):
                path = Path(PROBE_DATA) / store / (session.id + suffix)
                with open_fixture_write("HOME", path, "wb"):
                    pass
            if marked("hang-probe"):
                # A probe that never hears back, as one that timed out.
                while self.receive() is not None:
                    pass
                raise SystemExit
        reply(id, session.setup())
        session.update({"sessionUpdate": "available_commands_update",
                        "availableCommands": COMMANDS}, record=False)
        if SHAPE == "muse":
            session.title = MUSE_NAMES[int(session.id[:8], 16) % len(MUSE_NAMES)]
            session.log_muse("session.name.changed",
                             {"source": "automatic", "new_name": session.title})
            self.remember(session)
            session.update({"sessionUpdate": "session_info_update", "title": session.title},
                           record=False)

    def on_session_load(self, id, params):
        if AUTH == "load" or logged_out():
            return signed_out(id)
        session = Session(params["sessionId"], params.get("cwd", ""))
        path = require_fixture_home("FAKE_ACP_STATE", session.path())
        if not path.exists():
            return fail(id, -32002, f"Session {session.id} not found")
        session.title = self.index().get(session.id, {}).get("title")
        self.sessions[session.id] = session
        session.hold_presence()
        for index in range(int(os.environ.get("FAKE_ACP_REPLAY") or 0)):
            session.update({"sessionUpdate": "user_message_chunk",
                            "content": {"type": "text", "text": f"Earlier question {index}"}},
                           record=False)
            session.update({"sessionUpdate": "agent_message_chunk",
                            "content": {"type": "text", "text": f"Earlier answer {index}"}},
                           record=False)
        with path.open() as saved:
            for line in saved:
                session.update(json.loads(line), record=False)
        reply(id, session.setup(session_id=False))
        session.update({"sessionUpdate": "available_commands_update",
                        "availableCommands": COMMANDS}, record=False)

    def on_session_list(self, id, params):
        if AUTH == "list":
            return signed_out(id)
        if not params.get("cursor") and marked("slow-list"):
            time.sleep(12)
        index = self.index()
        sessions = [
            {"sessionId": sid, "cwd": entry["cwd"], "title": entry.get("title"),
             "updatedAt": entry["updatedAt"]}
            for sid, entry in sorted(index.items(), key=lambda kv: kv[1]["updatedAt"],
                                     reverse=os.environ.get("FAKE_ACP_LIST_ORDER") != "oldest")
            if not params.get("cwd") or entry["cwd"] == params["cwd"]]
        page = int(os.environ.get("FAKE_ACP_LIST_PAGE") or 0)
        if page <= 0:
            return reply(id, {"sessions": sessions})
        start = int(params.get("cursor") or 0)
        result = {"sessions": sessions[start:start + page]}
        if start + page < len(sessions):
            result["nextCursor"] = str(start + page)
        reply(id, result)

    def on_session_close(self, id, params):
        session = self.sessions.pop(params.get("sessionId"), None)
        if session is not None:
            session.release_presence()
        reply(id, {})

    def on_session_delete(self, id, params):
        sid = params.get("sessionId")
        session = self.sessions.pop(sid, None)
        if session is not None:
            session.release_presence()
        if sid:
            index = self.index()
            if sid in index:
                index.pop(sid, None)
                with atomic_fixture_write("FAKE_ACP_STATE", Path(STATE) / "index.json") as saved:
                    json.dump(index, saved)
                    keep(saved)
            session_file = Path(STATE) / "sessions" / f"{sid}.jsonl"
            if session_file.exists():
                unlink_fixture_file("FAKE_ACP_STATE", session_file)
        reply(id, {})

    def on_session_set_config_option(self, id, params):
        session = self.sessions.get(params.get("sessionId"))
        if session is None:
            return fail(id, -32002, "Unknown session")
        option, value = params.get("configId"), params.get("value")
        known = {o["id"]: [c["value"] for c in o["options"]] for o in session.config_options()}
        if option not in known or value not in known[option]:
            return fail(id, -32602, f"Invalid value {value!r} for {option!r}")
        setting = {
            "model": "model",
            PROFILE["reasoning_option_id"]: "reasoning",
            "thought_level": "reasoning",
            "effort": "reasoning",
            "thinking": "reasoning",
        }.get(option)
        if setting:
            behavior = setting_reply(setting)
            if behavior == "reject":
                return fail(id, -32603, f"{setting.capitalize()} change refused by fixture")
            if behavior == "ignore":
                return reply(id, {"configOptions": session.config_options()})
            if behavior == "empty":
                return reply(id, {})
        if option == "mode":
            if marked("hold-mode"):
                return
            if marked("reject-mode"):
                return fail(id, -32603, "Mode change refused by fixture")
            if not marked("ignore-mode"):
                session.mode = value
        elif option == "model":
            session.model = value
        else:
            session.level = value
        if PROFILE["resets_level_on_model_change"] and option == "model":
            # The options a model offers change with it.
            session.level = None
        reply(id, {"configOptions": session.config_options()})

    def on_session_set_model(self, id, params):
        session = self.sessions.get(params.get("sessionId"))
        if session is None:
            return fail(id, -32002, "Unknown session")
        value = params["modelId"]
        if PROFILE["combined_models"] or not marked("legacy-models") or value not in dict(PROFILE["models"]):
            return fail(id, -32602, f"Invalid legacy model {value!r}")
        behavior = setting_reply("model")
        if behavior == "reject":
            return fail(id, -32603, "Model change refused by fixture")
        if behavior == "ignore":
            return reply(id, {"models": {"currentModelId": session.model}})
        session.model, session.level = value, None
        if behavior == "empty":
            return reply(id, {})
        reply(id, {"configOptions": session.config_options()})

    def on_session_set_mode(self, id, params):
        session = self.sessions.get(params.get("sessionId"))
        if session is None:
            return fail(id, -32002, "Unknown session")
        if marked("hold-mode"):
            return
        session.mode = params["modeId"]
        reply(id, {})
        session.update({"sessionUpdate": "current_mode_update", "currentModeId": session.mode},
                       record=False)

    def on_session_prompt(self, id, params):
        session = self.sessions.get(params.get("sessionId"))
        if session is None:
            return fail(id, -32002, "Unknown session")
        if AUTH == "prompt" or logged_out():
            signed_out(id)
            if marked("exit-after-auth-refusal"):
                # The reply is flushed. Exit without waiting on the stdin reader.
                os._exit(0)
            return
        if marked("no-allowance"):
            return no_allowance(id)
        self.cancelled.discard(session.id)
        self.owed[session.id] = id
        try:
            after = self.turn(session, params)
        finally:
            self.owed.pop(session.id, None)
            self.steered.pop(session.id, None)
        if after is not None:
            after()

    def leave_broken_pipe(self):
        if self.broken_pipe_exit_gate.is_file():
            wait_for_pipe_marker(self.broken_pipe_exit_gate, False)
        else:
            # Give the client time to attempt its queued write.
            time.sleep(1)

    def turn(self, session, params):
        id = self.owed[session.id]
        blocks = params.get("prompt") or []
        text = " ".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        for block in blocks:
            session.update({"sessionUpdate": "user_message_chunk", "content": block}, record=True)
        if session.title is None:
            session.title = text.strip().splitlines()[0][:60] if text.strip() else None
        session.log_muse("runtime.session", {
            "kind": "run", "run_id": str(uuid.uuid4()),
            "event": {"kind": "started", "prompt": text}})
        self.remember(session)
        if SHAPE == "agy" and text.strip() == "Wait for a steer after a prompt failure":
            return self.wait_for_steer(session, id)
        words = set(re.findall(r"[a-z]+", text.lower()))
        stop = "end_turn"
        after = None
        if "auth" in words:
            return signed_out(id)
        if "allowance" in words:
            return no_allowance(id)
        if blocks == BROKEN_PIPE_PROMPT:
            session.update({"sessionUpdate": "agent_message_chunk",
                            "messageId": str(uuid.uuid4()),
                            "content": {"type": "text", "text": "Ready for a queued follow-up."}})
            if not self.prompt_pipe_closed.wait(BROKEN_PIPE_WAIT_SECONDS):
                return fail(id, -32000, "The broken-pipe fixture was not released")
            after = self.leave_broken_pipe
        elif CANDIDATE_PROMPT in text:
            stop = self.file_candidate(session, text.split(CANDIDATE_PROMPT, 1)[1])
        elif text.strip().startswith("/compact"):
            self.say(session, "Compacted the conversation.")
        elif "thoughts" in words:
            stop = self.thoughts(session)
        elif "tools" in words:
            stop = self.tools(session)
        elif "work" in words:
            stop = self.work(session)
        elif "edits" in words:
            stop = self.edits(session)
        elif "permission" in words:
            stop = self.permission(session)
        elif "hold" in words:
            stop = self.hold(session)
        elif "long" in words:
            stop = self.long(session)
        elif "background" in words:
            stop = self.background(session)
        elif "foreground" in words:
            stop = self.foreground(session)
            if stop == "signed_out":
                return signed_out(self.owed[session.id])
        elif "status" in words and SHAPE == "agy":
            stop = self.status(session)
        elif SHAPE == "agy" and {"subagent", "idle"} <= words:
            child = self.start_idle_child(session)
            if "question" in words:
                after = lambda: self.question(session, child=child)
            else:
                after = lambda: self.subagent_command(
                    session, "make check", "All checks passed.\n", child=child,
                )
        elif SHAPE == "agy" and "fleet" in words:
            stop = self.fleet(session)
        elif "subagent" in words:
            stop = self.subagent(session, parallel="parallel" in words,
                                 late_identity="late" in words,
                                 recorded_identity="recorded" in words and SHAPE == "agy")
        elif "garbage" in words:
            self.say(session, "Before the stray line. ")
            noise("fake-acp-agent: a diagnostic line that is not JSON")
            self.say(session, "After the stray line.")
        elif "files" in words:
            asked = self.call("fs/read_text_file",
                              {"sessionId": session.id, "path": os.path.join(session.cwd, "README")})
            answer = self.wait_response(asked, session) or {}
            code = (answer.get("error") or {}).get("code")
            self.say(session, f"The client answered fs/read_text_file with error {code}.")
        elif "mode" in words:
            modes = [m[0] for m in session.modes()]
            session.mode = modes[(modes.index(session.mode) + 1) % len(modes)]
            session.update({"sessionUpdate": "current_mode_update",
                            "currentModeId": session.mode}, record=False)
            session.update({"sessionUpdate": "config_option_update",
                            "configOptions": session.config_options()}, record=False)
            self.say(session, f"Switched to {session.mode}.")
        elif "unshown" in words:
            self.say(session, "Working on that.")
            self.awaiting.add(session.id)
            self.pause(600, session)
            self.awaiting.discard(session.id)
        elif "form" in words:
            stop = self.form(session)
        elif "question" in words or "questions" in words:
            stop = self.question(session, both="questions" in words, late="late" in words)
        elif "title" in words:
            session.title = "Fixture conversation title"
            session.log_muse("session.name.changed",
                             {"source": "user", "new_name": session.title})
            self.remember(session)
            session.update({"sessionUpdate": "session_info_update", "title": session.title},
                           record=False)
            self.say(session, "Named the conversation.")
        elif "cron" in words:
            self.cron(session, end="end" in words)
        elif "refuse" in words:
            self.say(session, "I will not do that.")
            stop = "refusal"
        else:
            self.think(session, "Considering the question.")
            self.say(session, "Fake answer to: " + text.strip().splitlines()[0][:200]
                     if text.strip() else "Fake answer.")
        if session.id not in self.cancelled:
            self.answer_steered(session)
        self.usage(session)
        if session.id in self.cancelled:
            stop = "cancelled"
        if stop == "cancelled":
            if SHAPE == "muse" and marked("deny-unmatched-on-cancel"):
                session.mode = "denyUnmatched"
                session.update({"sessionUpdate": "current_mode_update",
                                "currentModeId": session.mode}, record=False)
            time.sleep(float(os.environ.get("FAKE_ACP_CANCEL_SECONDS") or 0))
        if session.steps is not None:
            session.steps.flush()
        result = {"stopReason": stop}
        if PROFILE["prompt_usage"] is not None:
            result["usage"] = PROFILE["prompt_usage"]
        reply(self.owed[session.id], result)
        return after if stop == "end_turn" else None

    def wait_for_steer(self, session, first):
        self.say(session, "Waiting for the next message.")
        deadline = time.monotonic() + 60
        while (time.monotonic() < deadline and session.id not in self.cancelled
               and self.owed[session.id] == first):
            self.pump(0.25)
        if session.id in self.cancelled:
            reply(self.owed[session.id], {"stopReason": "cancelled"})
        else:
            self.answer_steered(session)
            reply(self.owed[session.id], {"stopReason": "end_turn", "usage": USAGE})

    def say(self, session, text, message=None):
        message = message or str(uuid.uuid4())
        for start in range(0, len(text), 12):
            session.update({"sessionUpdate": "agent_message_chunk", "messageId": message,
                            "content": {"type": "text", "text": text[start:start + 12]}})

    def think(self, session, text):
        session.update({"sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": text}})

    def stream_thought(self, session, text):
        """A thought streamed in pieces, as the agent writes it."""
        message = str(uuid.uuid4())
        for start in range(0, len(text), 24):
            session.update({"sessionUpdate": "agent_thought_chunk", "messageId": message,
                            "content": {"type": "text", "text": text[start:start + 24]}})

    def thoughts(self, session):
        """Antigravity's short progress notes between its tool calls, one of
        them several paragraphs long, then its answer."""
        def run(title, command, output):
            call = "call-" + uuid.uuid4().hex[:8]
            session.update({"sessionUpdate": "tool_call", "toolCallId": call, "title": title,
                            "kind": "execute", "status": "in_progress",
                            "rawInput": {"command": command, "cwd": session.cwd}})
            session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                            "status": "completed", "rawOutput": {"exitCode": 0},
                            "content": [{"type": "content",
                                         "content": {"type": "text", "text": output}}]})
        self.stream_thought(session, "Looking for a prebuilt PyTorch wheel that targets ROCm 7.1 "
                                     "before building one from source.")
        run("Search the package index", "pip index versions torch --index-url "
            "https://download.example.test/whl/rocm7.1", "torch (2.9.1+rocm7.1)")
        self.stream_thought(session, "Discovered an available build targeting ROCm 7.1 in the "
                                     "repository index. Need to verify whether it supports "
                                     "this GPU's architecture.")
        run("Read the GPU architecture", "rocminfo | grep -m1 gfx", "  Name: gfx1151")
        self.stream_thought(session, "The GPU reports gfx1151, which the 2.9 wheels list among "
                                     "their targets.\n\nThe remaining risk is the system's own "
                                     "HIP runtime: the wheel bundles its own, so a mismatch would "
                                     "only show at import.\n\nInstalling it into a fresh "
                                     "environment keeps the existing one as a fallback.")
        run("Install the wheel", "uv pip install torch==2.9.1+rocm7.1",
            "Installed 1 package in 3.2s")
        self.say(session, "Installed torch 2.9.1 built for ROCm 7.1. It supports gfx1151, "
                          "so no source build is needed.")
        return "end_turn"

    def tools(self, session):
        plan = [{"content": "Inspect the project", "priority": "high", "status": "in_progress"},
                {"content": "Edit the notes", "priority": "medium", "status": "pending"}]
        session.update({"sessionUpdate": "plan", "entries": plan})
        self.think(session, "Listing the files first.")
        call = "call-" + uuid.uuid4().hex[:8]
        session.update({"sessionUpdate": "tool_call", "toolCallId": call, "title": "List files",
                        "kind": "execute", "status": "pending",
                        "rawInput": {"command": "ls -1", "cwd": session.cwd}})
        session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                        "status": "in_progress"})
        session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                        "status": "completed", "rawOutput": {"exitCode": 0},
                        "content": [{"type": "content",
                                     "content": {"type": "text", "text": "README\nnotes.md"}}]})
        plan[0]["status"], plan[1]["status"] = "completed", "in_progress"
        session.update({"sessionUpdate": "plan", "entries": plan})
        edit = "call-" + uuid.uuid4().hex[:8]
        path = os.path.join(session.cwd, "notes.md")
        session.update({"sessionUpdate": "tool_call", "toolCallId": edit, "title": "Edit notes.md",
                        "kind": "edit", "status": "in_progress",
                        "locations": [{"path": path, "line": 1}]})
        session.update({"sessionUpdate": "tool_call_update", "toolCallId": edit,
                        "status": "completed",
                        "content": [{"type": "diff", "path": path, "oldText": "# Notes\nold line\n",
                                     "newText": "# Notes\nnew line\n"}]})
        plan[1]["status"] = "completed"
        session.update({"sessionUpdate": "plan", "entries": plan})
        self.say(session, "Listed the files and updated notes.md.")
        return "end_turn"

    def file_candidate(self, session, request):
        """Edits a file, then files the work in the session's directory as a
        candidate with the cagents CLI on the fixture's PATH, as an agent
        would, under the session's own authority. The request's first line
        is its title and the rest its description."""
        title, _, description = request.strip().partition("\n")
        title = title.strip() or "Fixture candidate"
        # The work it files: an edit in its checkout, which lists the checkout
        # as this conversation's work. The file is left as it is.
        edit = "call-" + uuid.uuid4().hex[:8]
        path = os.path.join(session.cwd, "src", "cache.rs")
        session.update({"sessionUpdate": "tool_call", "toolCallId": edit, "title": "Edit src/cache.rs",
                        "kind": "edit", "status": "in_progress",
                        "locations": [{"path": path, "line": 1}]})
        session.update({"sessionUpdate": "tool_call_update", "toolCallId": edit, "status": "completed",
                        "content": [{"type": "diff", "path": path, "oldText": "pub fn key(path: &str)\n",
                                     "newText": "pub fn key(path: &str, locale: &str)\n"}]})
        command = ["cagents", "candidates", "create", title, "--base-branch", "main",
                   "--description", description.strip() or title]
        call = "call-" + uuid.uuid4().hex[:8]
        session.update({"sessionUpdate": "tool_call", "toolCallId": call, "title": " ".join(command[:3]),
                        "kind": "execute", "status": "in_progress",
                        "rawInput": {"command": " ".join(command[:3]) + f" {title!r}",
                                     "cwd": session.cwd}})
        try:
            ran = subprocess.run(command, cwd=session.cwd, capture_output=True, text=True, timeout=60)
            status, output = ("completed" if ran.returncode == 0 else "failed"), (ran.stdout + ran.stderr).strip()
        except (OSError, subprocess.SubprocessError) as error:
            status, output = "failed", str(error)
        session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                        "status": status, "rawOutput": {"exitCode": 0 if status == "completed" else 1},
                        "content": [{"type": "content", "content": {"type": "text", "text": output}}]})
        self.say(session, "I filed this work as a candidate for your review." if status == "completed"
                 else "I could not file the candidate.")
        return "end_turn"

    def work(self, session):
        """The Claude Code turn in FAKE_ACP_WORK, as an ACP agent reports
        the same work: its text as messages, `Bash` calls as shell commands
        with their output, `Edit`, `MultiEdit` and `Write` calls as diffs,
        `Read` calls as reads, and any other tool by its name."""
        try:
            with open(WORK or "") as saved:
                lines = [json.loads(line) for line in saved if line.strip()]
        except (OSError, ValueError) as error:
            self.say(session, f"No work to replay: {error}")
            return "end_turn"
        calls = {}
        for line in lines:
            if line.get("type") not in ("assistant", "user"):
                continue
            content = (line.get("message") or {}).get("content")
            if not isinstance(content, list):
                continue
            for block in content:
                kind = block.get("type")
                if kind == "text" and line["type"] == "assistant":
                    self.say(session, block.get("text", ""))
                elif kind == "tool_use":
                    call = "call-" + uuid.uuid4().hex[:8]
                    calls[block.get("id")] = (call, block.get("name", ""), block.get("input") or {})
                    session.update(work_call(call, block.get("name", ""),
                                             block.get("input") or {}, session.cwd))
                elif kind == "tool_result" and block.get("tool_use_id") in calls:
                    call, name, arguments = calls.pop(block["tool_use_id"])
                    output = block.get("content")
                    if isinstance(output, list):
                        output = "\n".join(part.get("text", "") for part in output
                                           if isinstance(part, dict))
                    session.update(work_result(call, name, arguments, output or "",
                                               bool(block.get("is_error"))))
        return "end_turn"

    def edits(self, session):
        """Edits shaped like a real change: several files in one call, then a
        long one, so a transcript shows multi-file, added, deleted and
        oversized patches."""
        def edit(title, diffs):
            call = "call-" + uuid.uuid4().hex[:8]
            session.update({"sessionUpdate": "tool_call", "toolCallId": call, "title": title,
                            "kind": "edit", "status": "in_progress",
                            "locations": [{"path": diffs[0]["path"], "line": 1}]})
            session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                            "status": "completed", "content": diffs})
        here = lambda *parts: os.path.join(session.cwd, *parts)
        context = "".join(f"    let step_{n} = config.step({n});\n" for n in range(1, 13))
        before = ("use std::path::Path;\n\npub fn load(path: &Path) -> Config {\n"
                  "    let text = std::fs::read_to_string(path).unwrap();\n"
                  + context + "    Config::parse(&text)\n}\n")
        after = ("use std::path::Path;\n\npub fn load(path: &Path) -> Result<Config, Error> {\n"
                 "    let text = std::fs::read_to_string(path)?;\n"
                 + context + "    Config::parse(&text).map_err(Error::Parse)\n}\n")
        edit("Edit 3 files", [
            {"type": "diff", "path": here("src", "config.rs"), "oldText": before, "newText": after},
            {"type": "diff", "path": here("src", "error.rs"), "oldText": None,
             "newText": "#[derive(Debug)]\npub enum Error {\n    Io(std::io::Error),\n"
                        "    Parse(String),\n}\n"},
            {"type": "diff", "path": here("docs", "legacy-config.md"),
             "oldText": "# Legacy config\n\nThis format is no longer read.\n", "newText": ""},
        ])
        old = "".join(f"fn handler_{n}(request: &Request) -> Response {{\n    Response::ok()\n}}\n\n"
                      for n in range(40))
        new = "".join(f"fn handler_{n}(request: &Request) -> Response {{\n"
                      f"    tracing::debug!(id = {n}, \"handled\");\n    Response::ok()\n}}\n\n"
                      for n in range(40))
        edit("Edit handlers.rs", [{"type": "diff", "path": here("src", "handlers.rs"),
                                   "oldText": old, "newText": new}])
        self.say(session, "Made loading fallible and traced every handler.")
        return "end_turn"

    def permission(self, session):
        edit = "call-" + uuid.uuid4().hex[:8]
        path = os.path.join(session.cwd, "config.toml")
        diff = [{"type": "diff", "path": path, "oldText": "debug = false\n",
                 "newText": "debug = true\n"}]
        session.update({"sessionUpdate": "tool_call", "toolCallId": edit,
                        "title": "Edit config.toml", "kind": "edit", "status": "pending",
                        "content": diff, "locations": [{"path": path}]})
        if SHAPE == "muse" and (session.mode == "denyUnmatched" or "--disable-write" in ARGS):
            reason = ("Writes are disabled in this session"
                      if "--disable-write" in ARGS
                      else "Denied by denyUnmatched mode")
            session.update({"sessionUpdate": "tool_call_update", "toolCallId": edit,
                            "status": "failed",
                            "content": [{"type": "content",
                                         "content": {"type": "text", "text": reason}}]})
            self.say(session, f"Could not edit config.toml ({reason}).")
            return "end_turn"
        if session.mode in PROFILE["auto_approve_modes"] or SHAPE == "agy" and (
            marked("permission-follows-switch") and "--dangerously-skip-permissions" in ARGS
            or marked("permission-follows-settings") and agy_proceeds_without_asking()
        ) and (session.mode == "accept-edits" or not marked("organisation-account")):
            session.update({"sessionUpdate": "tool_call_update", "toolCallId": edit,
                            "status": "completed"})
            self.say(session, "Turned on debugging in config.toml.")
            return "end_turn"
        options = [
            {"optionId": "proceed_once", "name": "Allow", "kind": "allow_once"},
            {"optionId": "proceed_always", "name": "Always allow", "kind": "allow_always"},
            {"optionId": "cancel", "name": "Reject", "kind": "reject_once"},
        ]
        custom = Path(MARKS) / "permission-options.json"
        if custom.is_file():
            options = json.loads(require_fixture_home("FAKE_ACP_STATE", custom).read_text())
        elif marked("permission-lasts"):
            del options[0]
        asked = self.call("session/request_permission", {
            "sessionId": session.id,
            "toolCall": {"toolCallId": edit, "title": "Edit config.toml", "kind": "edit",
                         "status": "pending", "content": diff},
            "options": options})
        answer = self.wait_response(asked, session)
        outcome = ((answer or {}).get("result") or {}).get("outcome") or {}
        # ACP IDs are opaque. Even "deny" can be the ID of an allowance.
        if outcome.get("outcome") == "selected" and any(
            option["optionId"] == outcome.get("optionId")
            and option["kind"] in ("allow_once", "allow_always") for option in options
        ):
            session.update({"sessionUpdate": "tool_call_update", "toolCallId": edit,
                            "status": "completed"})
            self.say(session, "Turned on debugging in config.toml.")
            return "end_turn"
        if outcome.get("outcome") == "cancelled" or session.id in self.cancelled:
            session.update({"sessionUpdate": "tool_call_update", "toolCallId": edit,
                            "status": "failed"})
            return "cancelled"
        session.update({"sessionUpdate": "tool_call_update", "toolCallId": edit,
                        "status": "failed",
                        "content": [{"type": "content",
                                     "content": {"type": "text", "text": "Refused by the user"}}]})
        self.say(session, "Left config.toml unchanged.")
        return "end_turn"

    def question(self, session, both=False, late=False, child=None):
        """Antigravity 1.5.20's `ask_question`, as recorded with
        gemini-3.8-flash: the call, then a form to a client that offers
        forms, otherwise the questions as numbered prose and the end of the
        turn, the reader's next message taken for the answer."""
        questions = [{"question": "The 5-minute bars aren't in data/bars on this machine. "
                                  "Where should I get them from?",
                      "is_multi_select": False,
                      "options": ["(Recommended) Download them again from the market data API",
                                  "Copy them from the build host over SSH",
                                  "They're on a backup disk; I'll mount it",
                                  "Use the 1-minute bars and resample them"]}]
        if late or child:
            questions = [{"question": "Which color should the logo use?",
                          "is_multi_select": False,
                          "options": ["Green", "Red", "Blue"]}]
        elif both:
            questions.append({"question": "Which symbols should I check first?",
                              "is_multi_select": True,
                              "options": ["SPY", "QQQ", "IWM"]})
        call = "call_" + uuid.uuid4().hex[:16]
        if child:
            call = f"{child}:{call}"
        args = {"questions": questions}
        for status in ("in_progress", "pending"):
            session.update({"sessionUpdate": "tool_call" if status == "in_progress" else "tool_call_update",
                            "toolCallId": call, "name": "ask_question", "args": args,
                            "status": status, "kind": "other", "title": "Run ask_question",
                            "rawInput": args}, record=child is None)
        if late and not self.pause(60, session):
            session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                            "status": "failed"})
            return "end_turn"
        if not self.forms:
            self.say(session, "\n" + "\n".join(
                q["question"] + "\n" + "".join(f"- [{n}] {o}\n" for n, o in enumerate(q["options"], 1))
                for q in questions))
            return "end_turn"
        properties = {}
        for index, q in enumerate(questions, 1):
            options = [{"const": str(n), "title": o} for n, o in enumerate(q["options"], 1)]
            properties[f"q{index}"] = (
                {"type": "array", "title": q["question"], "items": {"anyOf": options}}
                if q["is_multi_select"] else
                {"type": "string", "title": q["question"], "oneOf": options})
            properties[f"q{index}_other"] = {
                "type": "string", "title": "Other",
                "description": "Optional free-form answer to: " + q["question"]}
        count = "a question" if len(questions) == 1 else f"{len(questions)} questions"
        asked = self.call("elicitation/create", {
            "sessionId": session.id, "toolCallId": call, "mode": "form",
            "message": f"The agent has {count}.",
            "requestedSchema": {"type": "object", "properties": properties}})
        answer = self.wait_response(asked, session, deadline=600) or {}
        result = answer.get("result") or {}
        if session.id in self.cancelled or result.get("action") == "cancel":
            session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                            "status": "failed"}, record=child is None)
            return "cancelled"
        session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                        "status": "completed"}, record=child is None)
        if result.get("action") != "accept":
            self.say(session, "You skipped the question, so I'll stop here.")
            return "end_turn"
        content = result.get("content") or {}
        chosen = []
        for index, q in enumerate(questions, 1):
            picked = content.get(f"q{index}")
            picked = [picked] if isinstance(picked, str) else picked or []
            words = [q["options"][int(n) - 1] for n in picked if n.isdigit() and 0 < int(n) <= len(q["options"])]
            if content.get(f"q{index}_other"):
                words.append(content[f"q{index}_other"])
            chosen.append(", ".join(words) or "no answer")
        self.say(session, "You chose: " + "; ".join(chosen) + ".")
        return "end_turn"

    def form(self, session):
        """A plain MCP form, as an agent passes on from a server: fixed
        choices and a yes/no, with no field to type an answer of one's own."""
        if not self.forms:
            self.say(session, "I need a form to ask where to deploy.")
            return "end_turn"
        asked = self.call("elicitation/create", {
            "sessionId": session.id, "mode": "form",
            "message": "Choose where the build goes.",
            "requestedSchema": {"type": "object", "required": ["target"], "properties": {
                "target": {"type": "string", "title": "Environment",
                           "description": "Where should I deploy the build?",
                           "oneOf": [{"const": "staging", "title": "Staging"},
                                     {"const": "production", "title": "Production"}]},
                "migrate": {"type": "boolean", "title": "Migrations",
                            "description": "Run the database migrations first?",
                            "default": True}}}})
        answer = self.wait_response(asked, session, deadline=600) or {}
        result = answer.get("result") or {}
        if session.id in self.cancelled or result.get("action") == "cancel":
            return "cancelled"
        if result.get("action") != "accept":
            self.say(session, "You skipped the form, so I won't deploy.")
            return "end_turn"
        content = result.get("content") or {}
        self.say(session, f"Deploying to {content.get('target')}"
                          + (", after the migrations." if content.get("migrate") else ", without migrations."))
        return "end_turn"

    def hold(self, session):
        call = "call-" + uuid.uuid4().hex[:8]
        session.update({"sessionUpdate": "tool_call", "toolCallId": call,
                        "title": "Wait for a long build", "kind": "execute",
                        "status": "in_progress", "rawInput": {"command": "sleep 60"}})
        for _ in range(300):
            self.think(session, "Still working. ")
            if self.pause(0.2, session):
                return "cancelled"
            self.answer_steered(session)
        self.say(session, "Finished holding.")
        return "end_turn"

    def long(self, session):
        """A long live turn as Antigravity streams one: a titled thought,
        then two commands, again and again, faster than a reader scrolls,
        until it has run FAKE_ACP_LONG_STEPS rounds (default 160)."""
        rounds = int(os.environ.get("FAKE_ACP_LONG_STEPS") or 160)
        for round in range(1, rounds + 1):
            thought = (f"**Evaluating Current State and Improvement {round}**\n\n"
                       f"Round {round} checks what the last two commands showed "
                       "before deciding what to run next.")
            for start in range(0, len(thought), 16):
                session.update({"sessionUpdate": "agent_thought_chunk",
                                "content": {"type": "text", "text": thought[start:start + 16]}})
            # Antigravity reports a response's usage before its tool calls.
            self.usage(session)
            for line in (f"git status --short # round {round}",
                         f"cargo check --quiet # round {round}"):
                call = "call_" + uuid.uuid4().hex[:12]
                session.update({"sessionUpdate": "tool_call", "toolCallId": call, "title": line,
                                "kind": "execute", "status": "in_progress",
                                "rawInput": {"CommandLine": line, "Cwd": session.cwd}})
                session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                                "status": "completed",
                                "rawOutput": {"output": f"ok {round}\n", "exit_code": 0}})
            if self.pause(0.15, session):
                return "cancelled"
            self.answer_steered(session)
        self.say(session, f"Finished {rounds} rounds.")
        return "end_turn"

    def background(self, session):
        """Antigravity 1.5.17's `run_command` past its `WaitMsBeforeAsync`:
        the model says it will wait, reports its usage and is silent until
        the command ends, but to answer what is sent into the turn."""
        seconds = float(os.environ.get("FAKE_ACP_BACKGROUND_SECONDS", "20"))
        line = f"sleep {seconds:g} && echo built"
        self.usage(session)
        call = "call_" + str(uuid.uuid4().int)[:19]
        session.update({"sessionUpdate": "tool_call", "toolCallId": call, "title": line,
                        "kind": "execute", "status": "in_progress",
                        "rawInput": {"CommandLine": line, "Cwd": session.cwd,
                                     "NotificationTimeoutSeconds": 120,
                                     "WaitMsBeforeAsync": 500}})
        self.say(session, "I started the build in the background. Waiting for it to complete.")
        self.usage(session)
        end = time.time() + seconds
        while time.time() < end:
            if self.pause(min(0.2, max(0.0, end - time.time())), session):
                session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                                "status": "failed"})
                return "cancelled"
            self.answer_steered(session)
        session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                        "status": "completed",
                        "rawOutput": {"output": "built\n", "exit_code": 0}})
        self.say(session, "The build finished.")
        return "end_turn"

    def cron(self, session, end):
        """Antigravity 1.6.4's `schedule` and `manage_task`, as recorded from
        its ACP server: the call that sets a job goes on for as long as the
        job, and neither call reports an output."""
        def report(kind, call, name, arguments, status):
            session.update({"sessionUpdate": kind, "toolCallId": call, "name": name,
                            "title": f"Run {name}", "kind": "other", "status": status,
                            "args": arguments, "rawInput": arguments})
        if end:
            call = str(uuid.uuid4())
            arguments = {"Action": "kill", "TaskId": f"{session.id}/task-7"}
            report("tool_call", call, "manage_task", arguments, "in_progress")
            report("tool_call_update", call, "manage_task", arguments, "completed")
            job, arguments = self.job
            report("tool_call_update", job, "schedule", arguments, "completed")
        else:
            self.job = (str(uuid.uuid4()), {"CronExpression": "*/20 * * * *",
                                            "Prompt": "Look at the build again."})
            report("tool_call", self.job[0], "schedule", self.job[1], "in_progress")
        self.say(session, "Ended it." if end else "Set it.")

    def foreground(self, session):
        """Antigravity's `run_command` within its `WaitMsBeforeAsync`: the
        model waits for the command, so what is sent into the turn meanwhile
        is read only in the response after it returns."""
        seconds = float(os.environ.get("FAKE_ACP_FOREGROUND_SECONDS", "8"))
        line = "cargo test --quiet"
        self.think(session, "Running the tests before answering.")
        self.usage(session)
        call = "call_" + str(uuid.uuid4().int)[:19]
        session.update({"sessionUpdate": "tool_call", "toolCallId": call, "title": line,
                        "kind": "execute", "status": "in_progress",
                        "rawInput": {"CommandLine": line, "Cwd": session.cwd,
                                     "WaitMsBeforeAsync": 600000}})
        end = time.time() + seconds
        while time.time() < end and not marked("release-foreground"):
            if self.pause(0.1, session):
                session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                                "status": "failed"})
                return "cancelled"
        # A release ends this command only: the next one waits for another.
        unlink_fixture_file("FAKE_ACP_STATE", Path(MARKS) / "release-foreground")
        if logged_out():
            session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                            "status": "failed"})
            return "signed_out"
        session.update({"sessionUpdate": "tool_call_update", "toolCallId": call,
                        "status": "completed",
                        "rawOutput": {"output": "test result: ok. 214 passed\n", "exit_code": 0}})
        self.answer_steered(session)
        self.say(session, "The tests pass.")
        return "end_turn"

    def status(self, session):
        """A long status reply streamed while a subagent works, as the
        Antigravity conversation that split a reply around a steer did. The
        subagent's usage arrives mid-reply, on the parent's session. A
        message sent meanwhile is read only by the response after the reply.
        The reply can wait just after that usage, mid-code-span, until a
        message arrives (FAKE_ACP_STATUS_HOLD_SECONDS, default 0)."""
        self.think(session, "Checking the release work before reporting.")
        self.invoke_subagent(session, "Release Checker", "Run the release checks and report.")
        self.usage(session)
        message = "step-" + str(uuid.uuid4().int)[:6]
        pace = float(os.environ.get("FAKE_ACP_STATUS_CHUNK_SECONDS", "0.08"))
        for part, text in enumerate(STATUS_REPLY):
            for start in range(0, len(text), 12):
                session.update({"sessionUpdate": "agent_message_chunk", "messageId": message,
                                "content": {"type": "text", "text": text[start:start + 12]}})
                if self.pause(pace, session):
                    return "cancelled"
            if part == 0:
                # The subagent's usage: not the end of the parent's reply.
                streaming = session.streaming
                self.usage(session)
                session.streaming = streaming
                end = time.time() + float(os.environ.get("FAKE_ACP_STATUS_HOLD_SECONDS", "0"))
                while time.time() < end and not self.steered.get(session.id):
                    if self.pause(0.05, session):
                        return "cancelled"
        return "end_turn"

    def start_idle_child(self, session):
        """Establish the child session before the parent returns end_turn."""
        child = str(uuid.uuid4())
        self.invoke_subagent(session, "Release Checker", "Check the release configuration.")
        session.update({"sessionUpdate": "tool_call", "toolCallId": f"{child}:call_prepare",
                        "kind": "execute", "title": "git diff --stat", "status": "completed"},
                       record=False)
        self.say(session, "Release Checker is handling the release checks.")
        return child

    def subagent(self, session, parallel, late_identity, recorded_identity):
        """Antigravity 1.5.17 completes the invocation when the child starts.
        Only steps needing approval reach the parent, with a child session
        prefix on the tool call ID. Loading replays only the invocations.
        In Muse shape, uses Muse 1.5.5's `subagent_spawn` + pushed
        `subagent_result` report delivery."""
        if SHAPE == "muse":
            return self.muse_subagent(session)
        two_agents = parallel or late_identity or recorded_identity
        if two_agents:
            self.invoke_subagent(session, "Diff Reviewer", "Review the changes and report.")
        task = ("Check whether the release is ready." if recorded_identity else
                "Run `make check` in the project and report whether it passes.")
        invoke = self.invoke_subagent(session, "Release Checker", task)
        child = str(uuid.uuid4())
        own = None
        if recorded_identity or not two_agents:
            self.record_subagent(session, child, invoke)
        if not two_agents:
            # What it does without asking is only in its own conversation.
            own = Steps(child)
            own.add({"sessionUpdate": "agent_thought_chunk", "content": {
                "type": "text", "text": "I'll see what the checks run before I run them."}})
            own.add({"sessionUpdate": "tool_call", "toolCallId": "call_read",
                     "status": "completed", "rawInput": {"CommandLine": "cat Makefile"},
                     "rawOutput": {"output": "check:\n\tcargo test --workspace\n"}})
            own.write("`make check` runs the whole workspace's tests.")
            own.flush()
        self.say(session, "I asked two subagents to work." if two_agents else
                 "I asked a subagent to run the checks. Waiting for its report.")
        self.usage(session)
        if parallel:
            review = self.subagent_command(session, "git diff --stat", "Three files changed.\n")
            if review == "cancelled":
                return review
        checks = self.subagent_command(session, "make check", "All 214 checks passed.\n",
                                       sparse=late_identity, child=child, own=own)
        if own is not None:
            if checks == "allowed":
                own.write("`make check` passes: all 214 checks.")
            own.close()
        if checks == "cancelled":
            return checks
        if checks == "allowed":
            self.usage(session)
            self.say(session, "\n\nThe subagent reports that `make check` passes: all 214 checks.")
        else:
            self.say(session, "\n\nThe subagent was not allowed to run the checks.")
        return "end_turn"

    def invoke_subagent(self, session, role, prompt):
        invoke = {"toolCallId": "call_" + str(uuid.uuid4().int)[:19], "name": "invoke_subagent",
                  "kind": "other", "title": "Run invoke_subagent",
                  "rawInput": {"Role": role, "TypeName": "self", "Model": "inherit",
                               "Prompt": prompt}}
        session.update({"sessionUpdate": "tool_call", **invoke, "status": "in_progress"},
                       record=False)
        session.update({"sessionUpdate": "tool_call", **invoke, "status": "completed"})
        return invoke["toolCallId"]

    def muse_subagent(self, session):
        """Muse 1.5.5 subagent lifecycle: `subagent_spawn` returning
        `subagent_id`/`agent_path`, child step prefixed with `<subagent_id>:`,
        and pushed `<subagent_result>` report delivery."""
        child = str(uuid.uuid4())
        spawn_id = "call_" + uuid.uuid4().hex[:16]
        args = {
            "task_name": "release-checker",
            "subagent_type": "reviewer",
            "objective": "Run `make check` in the project and report whether it passes.",
        }
        session.update({
            "sessionUpdate": "tool_call",
            "toolCallId": spawn_id,
            "name": "subagent_spawn",
            "kind": "other",
            "title": "Run subagent_spawn",
            "status": "in_progress",
            "rawInput": args,
        }, record=False)
        session.update({
            "sessionUpdate": "tool_call_update",
            "toolCallId": spawn_id,
            "name": "subagent_spawn",
            "status": "completed",
            "rawInput": args,
            "rawOutput": {"subagent_id": child, "agent_path": "/root/release-checker"},
        })
        self.say(session, "Started release-checker to run `make check`.")
        session.update({
            "sessionUpdate": "tool_call",
            "toolCallId": f"{child}:call_check",
            "name": "bash",
            "kind": "execute",
            "title": "make check",
            "status": "completed",
            "rawInput": {"command": "make check"},
            "rawOutput": {"exit_code": 0, "output": "All 214 checks passed.\n"},
        }, record=False)
        session.update({
            "sessionUpdate": "user_message_chunk",
            "content": {
                "type": "text",
                "text": (
                    f'<subagent_result subagent_id="{child}" task_name="release-checker">'
                    "<summary>All 214 checks passed</summary>"
                    "<result>make check passed with 0 failures.</result>"
                    "</subagent_result>"
                ),
            },
            "_meta": {"dev.muse": {"source": "subagent_result", "subagent_id": child}},
        })
        session.log_muse("runtime.session", {
            "kind": "run",
            "run_id": str(uuid.uuid4()),
            "event": {
                "kind": "model_completed",
                "usage": {
                    "input_tokens": 2400,
                    "output_tokens": 180,
                    "cached_tokens": 1200,
                    "reasoning_tokens": 40,
                },
                "duration_ms": 120,
            },
        })
        self.say(session, "\n\nThe subagent reports that `make check` passes: all 214 checks.")
        return "end_turn"

    def record_subagent(self, session, child, call):
        """Write agy 1.5.22's child snapshot and generic invocation result."""
        root = require_fixture_home("Antigravity data", AGY_DATA)
        # Use a separate step each time the fixture runs in this session.
        metadata = field(4, field(1, call.encode()) + field(2, b"invoke_subagent"))
        title = field(9, field(1, b"Started ")) + field(9, field(5, field(1, child.encode())))
        payload = field(5, metadata) + field(140, field(2, field(3, title)))
        db = open_steps(session.id)
        try:
            with db:
                idx = db.execute(
                    "INSERT INTO steps (step_type, step_format, step_payload) VALUES (132, 0, ?)",
                    (payload,),
                ).lastrowid
        finally:
            db.close()
        subagents = root / "brain" / session.id / ".system_generated" / "subagents"
        with open_fixture_write("Antigravity child", subagents / f"{child}.json", "w") as record:
            json.dump({
                "conversationId": child, "spawnStepIndex": idx, "state": "ALIVE",
                "subagentDescriptor": {"role": "Release Checker", "typeName": "self"},
                "workspaceUris": [],
            }, record)

    def child_steps(self, child, steps):
        """Writes a child conversation's steps, each its type and status, as
        agy's database keeps them. agy reports none of this over ACP."""
        db = open_steps(child)
        try:
            with db:
                db.execute("DELETE FROM steps")
                db.executemany("INSERT INTO steps (idx, step_type, status) VALUES (?, ?, ?)",
                               [(idx, kind, status) for idx, (kind, status) in enumerate(steps)])
        finally:
            db.close()

    def fleet(self, session):
        # agy's step types (user input 14, model reply 15, error message 17,
        # tool 132) and statuses (done 3, generating 8). A run that failed,
        # such as one its model's provider had no capacity for, ends on an
        # error message.
        count = int(os.environ.get("FAKE_ACP_FLEET") or 26)
        children = []
        for index in range(count):
            call = self.invoke_subagent(session, "Track Checker",
                                        f"Check track {index + 1} and report back.")
            child = str(uuid.uuid4())
            self.record_subagent(session, child, call)
            self.child_steps(child, [(14, 3), (15, 8)])
            children.append(child)
        self.say(session, f"Started {count} subagents to check the tracks.")
        for index, child in enumerate(children[:max(count - 3, 0)]):
            if self.pause(0.2, session):
                return "cancelled"
            last = (17, 3) if index == 5 else (15, 3)
            self.child_steps(child, [(14, 3), (15, 3), (132, 3), last])
        for _ in range(int(float(os.environ.get("FAKE_ACP_FLEET_SECONDS") or 600) / 0.5)):
            if self.pause(0.5, session):
                return "cancelled"
            self.answer_steered(session)
        self.say(session, "Every track has reported back.")
        return "end_turn"

    def subagent_command(self, session, line, output, sparse=False, child=None, own=None):
        """`own` is the child's conversation, which has the command as well."""
        call = f"call_{str(uuid.uuid4().int)[:19]}"
        command = {"toolCallId": f"{child or uuid.uuid4()}:{call}",
                   "name": "run_command", "kind": "execute", "title": line,
                   "rawInput": {"CommandLine": line, "Cwd": session.cwd,
                                "WaitMsBeforeAsync": 5000}}

        def ended(status, **result):
            session.update({"sessionUpdate": "tool_call_update", **command, "status": status,
                            **result}, record=False)
            if own is not None:
                own.add({"sessionUpdate": "tool_call", **command, "toolCallId": call,
                         "status": status, **result})

        if own is not None:
            own.wait({**command, "toolCallId": call})
        if sparse:
            session.update({"sessionUpdate": "tool_call_update", "toolCallId": command["toolCallId"],
                            "status": "pending"}, record=False)
        else:
            session.update({"sessionUpdate": "tool_call", **command, "status": "pending"},
                           record=False)
        asked = self.call("session/request_permission", {
            "sessionId": session.id,
            "toolCall": {"sessionUpdate": "tool_call", **command, "status": "pending"},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "deny", "name": "Deny", "kind": "reject_once"}]})
        answer = self.wait_response(asked, session)
        outcome = ((answer or {}).get("result") or {}).get("outcome") or {}
        if session.id in self.cancelled or outcome.get("outcome") == "cancelled":
            ended("failed")
            return "cancelled"
        if outcome.get("optionId") != "allow":
            ended("failed", rawOutput={"output": "Refused by the user"})
            return "denied"
        session.update({"sessionUpdate": "tool_call_update", **command, "status": "in_progress"},
                       record=False)
        if self.pause(child_command_seconds(), session):
            ended("failed")
            return "cancelled"
        ended("completed", rawOutput={"output": output, "exit_code": 0})
        return "allowed"

    def index(self):
        path = require_fixture_home("FAKE_ACP_STATE", Path(STATE) / "index.json")
        try:
            with path.open() as saved:
                return json.load(saved)
        except (OSError, ValueError):
            return {}

    def remember(self, session):
        index = self.index()
        index[session.id] = {"cwd": session.cwd, "title": session.title,
                             "updatedAt": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())}
        with atomic_fixture_write("FAKE_ACP_STATE", Path(STATE) / "index.json") as saved:
            json.dump(index, saved)
            keep(saved)


def work_diffs(name, arguments):
    """The diffs a Claude Code edit made, as ACP diff content."""
    path = arguments.get("file_path", "")
    if name == "Write":
        return [{"type": "diff", "path": path, "oldText": None,
                 "newText": arguments.get("content", "")}]
    edits = arguments.get("edits") if name == "MultiEdit" else [arguments]
    return [{"type": "diff", "path": path, "oldText": edit.get("old_string", ""),
             "newText": edit.get("new_string", "")} for edit in edits or []]


def work_call(call, name, arguments, cwd):
    """The ACP `tool_call` for a Claude Code tool call."""
    update = {"sessionUpdate": "tool_call", "toolCallId": call, "status": "in_progress"}
    path = arguments.get("file_path")
    if name in ("Edit", "MultiEdit", "Write"):
        update.update(title=f"Edit {os.path.basename(path or '')}", kind="edit",
                      locations=[{"path": path}] if path else [])
    elif name == "Bash":
        update.update(title=arguments.get("description") or "Run", kind="execute",
                      rawInput={"command": arguments.get("command", ""), "cwd": cwd})
    elif name == "Read":
        update.update(title=f"Read {os.path.basename(path or '')}", kind="read",
                      locations=[{"path": path}] if path else [], rawInput=arguments)
    else:
        update.update(title=name or "Tool", kind="other", rawInput=arguments)
    return update


def work_result(call, name, arguments, output, failed):
    """The ACP `tool_call_update` that finishes a Claude Code tool call."""
    update = {"sessionUpdate": "tool_call_update", "toolCallId": call,
              "status": "failed" if failed else "completed"}
    if name in ("Edit", "MultiEdit", "Write") and not failed:
        update["content"] = work_diffs(name, arguments)
    else:
        update["content"] = [{"type": "content", "content": {"type": "text", "text": output}}]
        if name == "Bash":
            update["rawOutput"] = {"exitCode": 1 if failed else 0}
    return update


def antigravity_usage():
    if logged_out():
        print("Sign in to Antigravity to see usage.", file=sys.stderr)
        return 1
    if marked("quota-unavailable"):
        send({"status": "ERROR", "error": "/usage failed: no quota summary is available for this account"})
        return 1
    if marked("quota-hangs"):
        time.sleep(30)

    now = time.time()

    # Shaped as Antigravity 1.5.20 prints it: the week before the five
    # hours, named as Antigravity names them, and an allowance nobody has
    # drawn on reported to reset at the Unix epoch.
    def bucket(pool, window, remaining, reset_in):
        name = {"5h": "Five Hour Limit Remaining", "weekly": "Weekly Limit Remaining"}[window]
        reset = now + reset_in if remaining < 1 else 0
        return {"id": f"{pool}-{window}", "name": name, "window": window,
                "remaining_fraction": remaining,
                "reset_time": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(reset))}

    custom = Path(MARKS) / "quota-usage.json"
    if custom.is_file():
        spec = json.loads(custom.read_text())
        names = {"5h": "Five Hour Limit Remaining", "weekly": "Weekly Limit Remaining"}
        groups = []
        for group in spec.get("groups", []):
            buckets = []
            for entry in group.get("buckets", []):
                window = entry["window"]
                remaining = float(entry.get("remaining_fraction", entry.get("remaining", 1.0)))
                if "reset_time" in entry:
                    reset_time = entry["reset_time"]
                else:
                    reset_in = float(entry.get("reset_in", 0))
                    reset = now + reset_in if remaining < 1 else 0
                    reset_time = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(reset))
                buckets.append({
                    "id": entry["id"],
                    "name": entry.get("name") or names.get(window, window),
                    "window": window,
                    "remaining_fraction": remaining,
                    "reset_time": reset_time,
                })
            groups.append({"name": group["name"], "buckets": buckets})
    else:
        gemini = 0.0 if marked("quota-gemini-exhausted") else 0.81
        third_party = 0.0 if marked("quota-third-party-exhausted") else 0.42
        groups = [
            {"name": "Gemini Models", "buckets": [
                bucket("gemini", "weekly", gemini, 4 * 86400),
                bucket("gemini", "5h", 0.65, 2 * 3600),
            ]},
            {"name": "Claude and GPT models", "buckets": [
                bucket("3p", "weekly", third_party, 5 * 86400),
                bucket("3p", "5h", 0.14, 3 * 3600),
            ]},
        ]
    send({"status": "SUCCESS", "command": {"name": "usage", "data": {"groups": groups}}})
    return 0


def signed_in_as():
    """Who is signed in, invented: the state's `sign-in-address`, or a name of
    the fixture's own."""
    if marked("sign-in-address"):
        return (Path(MARKS) / "sign-in-address").read_text().strip()
    return f"reader@{SHAPE}.example"


def antigravity_sign_in():
    """`agy login --status`, as Antigravity 1.6.7 prints it. Each time it is
    asked adds a line to the state's `status-asked`, where there is one."""
    asked = Path(MARKS) / "status-asked"
    if asked.exists():
        with open_fixture_write("FAKE_ACP_STATE", asked, "a") as count:
            count.write("asked\n")
    if AUTH or logged_out():
        print("Error: not signed in; run 'agy login' to sign in", file=sys.stderr)
        return 1
    if marked("status-fails"):
        print("Error: could not verify saved credentials: offline", file=sys.stderr)
        return 1
    address = signed_in_as()
    print(f"Signed in as {address} (Google OAuth)." if address else "Signed in (Google OAuth).")
    return 0


def muse_server():
    """`muse serve`, as far as Muse 1.5.5 says who is signed in over it."""
    for line in sys.stdin:
        request = json.loads(line)
        if request.get("method") == "initialize":
            reply(request["id"], {"serverInfo": {"name": "muse", "version": version()}})
        elif request.get("method") == "account/read":
            if AUTH or marked("signed-out"):
                reply(request["id"], {"state": "loggedOut"})
            else:
                reply(request["id"], {"state": "accountLogin", "label": signed_in_as(),
                                      "credentialRequired": True})
        elif "id" in request:
            fail(request["id"], -32601, "Method not found")
    return 0


def opencode_logins(signed_out):
    """`opencode auth list`, as OpenCode 1.17 prints it: the services that the
    state's `services` names, one to a line, or two of them."""
    services = ["Anthropic", "OpenAI"]
    if signed_out:
        services = []
    elif marked("services"):
        services = (Path(MARKS) / "services").read_text().splitlines()
    print("┌  Credentials \x1b[90m~/fixture\n│")
    for service in services:
        print(f"●  {service} \x1b[90moauth\n│")
    print(f"└  {len(services)} credentials")
    return 0


def command_line(arguments):
    """Answer the agent's account commands; anything else serves ACP."""
    if SHAPE == "agy":
        if arguments == ["--version"]:
            print(version())
            return 0
        if AGY_HOME and arguments[:1] == ["acp"] and "--login" in arguments:
            unlink_fixture_file("FAKE_ACP_STATE", Path(MARKS) / "signed-out")
            with open_fixture_write("FAKE_ACP_STATE", Path(AGY_HOME) / "antigravity-cli/antigravity-oauth-token", "w") as token:
                token.write("{}")
            print("Signed in to Antigravity (fixture).")
            return 0
        if arguments == ["login", "--status"]:
            return antigravity_sign_in()
        if arguments[:2] in (["--print", "/usage"], ["-p", "/usage"]):
            if arguments[2:4] != ["--output-format", "json"]:
                print("Pass --output-format json to read the quota fixture.", file=sys.stderr)
                return 1
            if "--disable-slash-commands=false" not in arguments:
                print("Enable slash commands explicitly for the quota probe.", file=sys.stderr)
                return 1
            settings = arguments[arguments.index("--settings") + 1] if "--settings" in arguments else "{}"
            if json.loads(settings).get("disableSlashCommands") is not False:
                print("Override disabled slash commands in the quota probe settings.", file=sys.stderr)
                return 1
            return antigravity_usage()
        return None
    if SHAPE == "opencode":
        if arguments in (["--version"], ["-v"]):
            print(version())
            return 0
        marker = Path(STATE) / "signed-out"
        if arguments[:2] == ["auth", "login"]:
            require_fixture_home("FAKE_ACP_STATE", marker)
            unlink_fixture_file("FAKE_ACP_STATE", marker)
            print("Logged in to OpenCode (fixture).")
            return 0
        if arguments[:2] == ["auth", "logout"]:
            with open_fixture_write("FAKE_ACP_STATE", marker, "wb"):
                pass
            print("Logged out of OpenCode.")
            return 0
        if arguments[:2] in (["auth", "list"], ["auth", "ls"]):
            return opencode_logins(AUTH or marker.exists())
        return None
    if SHAPE == "vibe":
        if arguments in (["--version"], ["-v"]):
            print(f"{os.path.basename(sys.argv[0])} {version()}")
            return 0
        marker = Path(STATE) / "signed-out"
        if "--setup" in arguments:
            require_fixture_home("FAKE_ACP_STATE", marker)
            unlink_fixture_file("FAKE_ACP_STATE", marker)
            vibe_home = Path(os.environ.get("VIBE_HOME") or (Path.home() / ".vibe"))
            auth_marker = vibe_home / "auth_mechanism.json"
            with open_fixture_write("HOME", auth_marker, "w") as saved:
                json.dump({"mechanism": "fixture"}, saved)
            print("Signed in to Mistral Vibe (fixture).")
            return 0
        if arguments[:1] == ["logout"]:
            with open_fixture_write("FAKE_ACP_STATE", marker, "wb"):
                pass
            print("Logged out of Mistral Vibe.")
            return 0
        return None
    if SHAPE != "muse" or not arguments or arguments[0] not in ("usage", "login", "logout", "serve"):
        return None
    if arguments[0] == "serve":
        return muse_server()
    marker = Path(STATE) / "signed-out"
    record = os.environ.get("FAKE_ACP_AUTH_FILE")
    if arguments[0] == "logout":
        if record:
            require_fixture_home("FAKE_ACP_AUTH_FILE", record)
        with open_fixture_write("FAKE_ACP_STATE", marker, "wb"):
            pass
        if record:
            unlink_fixture_file("FAKE_ACP_AUTH_FILE", record)
        print("Logged out of Muse.")
        return 0
    if arguments[0] == "login":
        print("To log in, open https://example.invalid/device and enter the code FAKE-CODE.")
        sys.stdout.flush()
        time.sleep(float(os.environ.get("FAKE_ACP_LOGIN_SECONDS") or 2))
        require_fixture_home("FAKE_ACP_STATE", marker)
        if record:
            with open_fixture_write("FAKE_ACP_AUTH_FILE", record, "w") as saved:
                json.dump({"fixture": True, "signedInAt": time.time()}, saved)
        unlink_fixture_file("FAKE_ACP_STATE", marker)
        print("Logged in to Muse.")
        return 0
    if AUTH or os.path.exists(marker):
        print("muse usage: not logged in: run `muse login` first", file=sys.stderr)
        return 1
    if marked("no-allowance"):
        report = {"allowance": None, "hint": None, "reason": "no_allowance", "schemaVersion": 1}
        text = "No subscription allowance."
    else:
        # The fields Muse 1.4.24's report names; their meaning is not
        # published, so cagents reads only that an allowance is there.
        resets = int((time.time() + 3 * 3600) * 1000)
        report = {"allowance": {"usedPercent": 12.0, "resetsAtMs": resets,
                                "asOfMs": int(time.time() * 1000)},
                  "hint": None, "reason": None, "schemaVersion": 1}
        text = "Subscription allowance: 12% used."
    print(json.dumps(report) if "--json" in arguments else text)
    return 0


if __name__ == "__main__":
    require_fixture_home("HOME")
    MARKS = require_fixture_home("FAKE_ACP_STATE", MARKS)
    STATE = require_fixture_home("FAKE_ACP_STATE", STATE)
    if PROBE_DATA:
        for store in ("brain", "conversations", "annotations", "implicit"):
            require_fixture_home("HOME", Path(PROBE_DATA) / store)
    if auth_file := os.environ.get("FAKE_ACP_AUTH_FILE"):
        require_fixture_home("FAKE_ACP_AUTH_FILE", auth_file)
    if LOG:
        require_fixture_home("FAKE_ACP_LOG", LOG)
    status = command_line(ARGS)
    if status is not None:
        sys.exit(status)
    if SHAPE == "agy" and marked("launches"):
        with open_fixture_write("FAKE_ACP_STATE", Path(MARKS) / "launches", "a") as launches:
            launches.write(json.dumps(sys.argv[1:]) + "\n")
    if SHAPE == "agy":
        agy_settings_path()
    try:
        Agent().run()
    except (BrokenPipeError, KeyboardInterrupt):
        pass
