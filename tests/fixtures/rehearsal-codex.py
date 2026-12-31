#!/usr/bin/python3
"""Run the offline Codex peer with both installed-build socket conventions.

Older cagents builds allocate their app-server socket under an owned 0700
/tmp/cagents-codex-UUID directory. Accept that exact convention in addition to
sockets below the private runtime; the shared native-evidence peer stays strict.
Every launch, request and failure is recorded beneath the rehearsal root.
"""

import sys
from pathlib import Path

sys.dont_write_bytecode = True
for _fixture_parent in Path(__file__).resolve().parents:
    if (_fixture_parent / "scripts/fixture_home.py").is_file():
        sys.path.insert(0, str(_fixture_parent / "scripts"))
        break
from fixture_home import require_fixture_home

import copy
import hashlib
import importlib.util
import json
import os
import socket
import stat
import threading
import time
import types
import uuid

sys.dont_write_bytecode = True

FIXTURE_VERSION = "0.162.0"


# What a client asks the agent to work with, by the names Codex gives it.
SETTINGS = ("model", "modelProvider", "effort", "approvalPolicy", "approvalsReviewer", "sandbox", "sandboxPolicy",
            "permissions", "config")

def private_directory(path):
    """Validate the named directory itself, rather than following a symlink."""
    metadata = path.lstat()
    if not stat.S_ISDIR(metadata.st_mode) or metadata.st_uid != os.getuid() or metadata.st_mode & 0o077:
        raise ValueError(f"fixture requires an owned private directory: {path}")
    return path.resolve(strict=True)


def configure_peer(root):
    """Restore fixture settings after native launches filter CAGENTS_* values."""
    path = root / "codex-fixture.json"
    if not path.exists() and not path.is_symlink():
        return False
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(descriptor) as stream:
        settings = json.load(stream)
    names = {"pause": "CAGENTS_TOOL_ROWS_PAUSE",
             "never_confirm_interrupt": "CAGENTS_TOOL_ROWS_NEVER_CONFIRM_INTERRUPT",
             "never_confirm_close": "CAGENTS_TOOL_ROWS_NEVER_CONFIRM_CLOSE",
             "history": "CAGENTS_TOOL_ROWS_HISTORY"}
    if not isinstance(settings, dict) or settings.keys() - (names.keys() | {"retained"}):
        raise ValueError("unknown Codex fixture setting")
    retained = settings.pop("retained", False)
    if type(retained) is not bool:
        raise ValueError("Codex fixture retained setting must be boolean")
    for key, value in settings.items():
        if key == "pause":
            if type(value) not in (int, float) or not 0 < value <= 300:
                raise ValueError("Codex fixture pause must be between 0 and 300 seconds")
            os.environ[names[key]] = str(value)
        elif key == "history":
            if (type(value) is not list or len(value) != 2
                    or any(type(part) is not int or part < 0 for part in value)):
                raise ValueError("Codex fixture history must be [COUNT, BYTES]")
            os.environ[names[key]] = f"{value[0]} {value[1]}"
        else:
            if type(value) is not bool:
                raise ValueError("Codex fixture confirmation settings must be boolean")
            os.environ[names[key]] = "1" if value else "0"
    return retained


class RetainedNotifications:
    """The app-server continues producing turn events across client reconnects."""
    def __init__(self):
        self._clients = set()
        self._lock = threading.Lock()

    def subscribe(self, send):
        with self._lock:
            self._clients.add(send)

    def unsubscribe(self, send):
        with self._lock:
            self._clients.discard(send)

    def publish(self, response):
        with self._lock:
            clients = tuple(self._clients)
        for send in clients:
            try:
                send(response)
            except OSError:
                # Losing a client cannot cancel provider-side playback or its
                # delivery to an already initialized replacement connection.
                self.unsubscribe(send)


def listener_path(args, runtime):
    address = next((arg.split("=", 1)[1] for arg in args if arg.startswith("--listen=")), None)
    if "--listen" in args:
        address = args[args.index("--listen") + 1]
    if not address or not address.startswith("unix://"):
        raise ValueError("fixture requires --listen unix://PATH")
    path = Path(address[len("unix://"):])
    if not path.is_absolute() or path.name != "control.sock":
        raise ValueError("fixture requires an absolute control.sock path")
    parent = private_directory(path.parent)
    legacy_root = Path("/private/var/tmp" if sys.platform == "darwin" else "/tmp")
    darwin_system_alias = (sys.platform == "darwin"
                           and path.parent.parent == Path("/var/tmp")
                           and parent == legacy_root / path.parent.name)
    if parent != path.parent and not darwin_system_alias:
        raise ValueError("fixture socket directory must not traverse symlinks")
    if not parent.is_relative_to(runtime):
        # Do not accept arbitrary /tmp sockets or use a fake XDG_RUNTIME_DIR:
        # this is the old build's exact per-conversation, owned private shape.
        prefix = "cagents-codex-"
        identifier = parent.name.removeprefix(prefix)
        if (parent.parent != legacy_root or not parent.name.startswith(prefix)
                or str(uuid.UUID(identifier)) != identifier):
            raise ValueError(f"fixture socket must be beneath its private runtime or {legacy_root}/cagents-codex-UUID")
    if path.exists() or path.is_symlink():
        raise ValueError("fixture never replaces an existing socket")
    return path



def scenario_class(peer, storage, listener):
    """Persist app-server state only; this does not manufacture Codex rollouts.

    Listener indexes isolate independent account probes and conversations.
    Thread indexes let a successor listener resume an explicitly named thread.
    """
    storage.mkdir(mode=0o700, exist_ok=True)
    private_directory(storage)
    listener_key = hashlib.sha256(str(listener).encode()).hexdigest()
    index = storage / f"listener-{listener_key}.json"

    def thread_path(identifier):
        if str(uuid.UUID(identifier)) != identifier:
            raise ValueError("fixture thread identity must be a canonical UUID")
        return storage / f"thread-{identifier}.json"

    class RecordedScenario(peer.Scenario):
        def __init__(self):
            super().__init__()
            self.saved = {}
            if index.exists() or index.is_symlink():
                self.load(index)

        def load(self, path):
            descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
            with os.fdopen(descriptor) as stream:
                state = json.load(stream)
            if (not isinstance(state, dict)
                    or not {"thread", "child", "latest"} <= set(state)
                    or set(state) - {"thread", "child", "grandchild", "second", "latest",
                                     "child_latest", "second_latest", "child_turns", "earlier", "interrupting",
                                     "model", "reasoning", "permissions", "goal", "goal_turns"}):
                raise ValueError("invalid persisted rehearsal app-server state")
            model = state.get("model", "fixture-mini")
            reasoning = state.get("reasoning")
            if not isinstance(model, str) or not model:
                raise ValueError("invalid persisted rehearsal model")
            if reasoning is not None and (not isinstance(reasoning, str) or not reasoning):
                raise ValueError("invalid persisted rehearsal reasoning effort")
            permissions = state.get("permissions", {})
            # The peer keeps whichever of these a request named.
            settings = {"approvalPolicy": str, "approvalsReviewer": str, "sandbox": dict,
                        "activePermissionProfile": (dict, type(None))}
            if not isinstance(permissions, dict) or not all(
                    name in settings and isinstance(value, settings[name])
                    for name, value in permissions.items()):
                raise ValueError("invalid persisted rehearsal permissions")
            thread_path(state["thread"])
            thread_path(state["child"])
            for thread in ("grandchild", "second"):
                if thread in state:
                    thread_path(state[thread])
            for turn in (state["latest"], state.get("child_latest"), state.get("second_latest")):
                if turn is not None and not isinstance(turn, dict):
                    raise ValueError("invalid persisted rehearsal turn")
            child_turns = state.get("child_turns", {})
            if not isinstance(child_turns, dict) or not all(
                    isinstance(turns, list) and all(isinstance(turn, dict) for turn in turns)
                    for turns in child_turns.values()):
                raise ValueError("invalid persisted rehearsal subagent turns")
            for thread in child_turns:
                thread_path(thread)
            earlier = state.get("earlier", [])
            if not isinstance(earlier, list) or not all(isinstance(turn, dict) for turn in earlier):
                raise ValueError("invalid persisted rehearsal earlier turns")
            goal, goal_turns = state.get("goal"), state.get("goal_turns", 0)
            if (goal is not None and not isinstance(goal, dict)) or type(goal_turns) is not int:
                raise ValueError("invalid persisted rehearsal goal")
            self.restore(state)

        def save(self):
            # Every request ends here, and a long thread's state is large.
            state = json.dumps(self.state(), sort_keys=True) + "\n"
            for path in (index, thread_path(self.thread), thread_path(self.child)):
                if self.saved.get(path) == state:
                    continue
                temporary = storage / f".state-{uuid.uuid4()}.tmp"
                descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
                try:
                    with os.fdopen(descriptor, "w") as stream:
                        stream.write(state)
                        stream.flush()
                        # Codex goes on from a rollout alone, which the daemon
                        # flushes. This stands in for what is read from that.
                        os.fsync(stream.fileno())
                    temporary.replace(path)
                    self.saved[path] = state
                    folder = os.open(storage, os.O_RDONLY | os.O_DIRECTORY)
                    try:
                        os.fsync(folder)
                    finally:
                        os.close(folder)
                finally:
                    temporary.unlink(missing_ok=True)

        def observe(self, notification, generations=None):
            accepted = super().observe(notification, generations)
            if accepted and notification.get("method") in (
                    "turn/started", "turn/completed", "item/started", "item/completed"):
                self.save()
            return accepted

        def request(self, frame, codex_home):
            # Codex also tells the goal of a saved thread that it hasn't loaded,
            # which cagents asks for before it resumes one.
            asks_goal = str(frame.get("method")).startswith("thread/goal/")
            if asks_goal or frame.get("method") == "thread/resume":
                requested = frame.get("params", {}).get("threadId")
                if requested not in (self.thread, self.child):
                    path = thread_path(requested)
                    if path.exists() or path.is_symlink():
                        self.load(path)
                        self.unresumed = asks_goal
            responses = super().request(frame, codex_home)
            if frame.get("method") == "thread/start":
                # The peer reports the same permissions whatever a thread was started with.
                params = frame.get("params", {})
                self.permissions.update({name: params[name] for name in ("approvalPolicy", "approvalsReviewer")
                                         if params.get(name)})
                if params.get("sandbox"):
                    self.permissions["sandbox"] = peer.resumed_sandbox(params, {})
                for response in responses:
                    if response.get("id") == frame.get("id") and "result" in response:
                        response["result"].update(copy.deepcopy(self.permissions))
            self.save()
            return responses

    return RecordedScenario



def load_fixture(name, filename):
    spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(filename))
    loaded = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(loaded)
    return loaded


# A prompt containing this asks to run the tests and waits on the approval,
# for the Permission reviewer to answer (--permission-reviewer).
PERMISSION_PROMPT = "Permission rehearsal"


def answering_peer(review):
    """The tool-rows peer, except where the Permission reviewer is involved.

    The reviewer's own turns, which its thread's instructions or their start tell, get
    codex-permission-review.py's verdicts, and a prompt naming
    PERMISSION_PROMPT asks to run the tests and waits on the approval. Every
    other conversation plays the tool rows exactly as before.
    """
    base = review.peer

    class Scenario(review.Scenario):
        def __init__(self):
            base.Scenario.__init__(self)
            self.approval = None

        def _request(self, frame, codex_home):
            method, identifier = frame.get("method"), frame.get("id")
            self.note_instructions(frame)
            if method is None and identifier is not None:
                if self.approval is not None and identifier == self.approval[0]:
                    return self._answered(identifier, frame)
            elif method == "turn/interrupt":
                return review.Scenario._request(self, frame, codex_home)
            elif method == "turn/start":
                text = review.prompt_text(frame.get("params") or {})
                if self.answers(text) or PERMISSION_PROMPT in text:
                    return review.Scenario._request(self, frame, codex_home)
            return base.Scenario._request(self, frame, codex_home)

    return types.SimpleNamespace(Scenario=Scenario, serve=base.serve, resumed_sandbox=base.resumed_sandbox)


def serve_stdio(peer, home, record, incoming, outgoing):
    """Answer account probes without a listener or conversation persistence."""
    scenario = peer.Scenario()
    for line in incoming:
        frame = json.loads(line)
        if frame.get("method") == "account/rateLimits/read" and frame.get("id") is not None:
            # Explicitly synthetic allowance, never read from a real account.
            responses = [{"id": frame["id"], "result": {
                "ordinaryUsageAllowed": True,
                "rateLimits": {"limitId": "codex", "planType": "free",
                               "primary": {"usedPercent": 0, "windowDurationMins": 300}}}}]
        else:
            responses = scenario.request(frame, str(home))
        record("probe-request", method=frame.get("method"), request_id=frame.get("id"),
               errors=[response["error"] for response in responses if "error" in response])
        for response in responses:
            if "_sleep" in response:
                time.sleep(response["_sleep"])
            else:
                outgoing.write(json.dumps(response) + "\n")
                outgoing.flush()


def main():
    home = require_fixture_home("CODEX_HOME")
    if "--version" in sys.argv:
        print(f"codex-cli {FIXTURE_VERSION} (offline update rehearsal fixture)")
        return
    root = private_directory(Path(os.environ["CAGENTS_TOOL_ROWS_FIXTURE_ROOT"]))
    require_fixture_home("HOME", root)
    if not home.is_dir() or home.stat().st_uid != os.getuid():
        raise ValueError("fixture CODEX_HOME must be an owned directory")
    if not home.is_relative_to(root):
        raise ValueError("fixture CODEX_HOME must be beneath its private root")
    retained = configure_peer(root)
    logs = root / "logs"
    logs.mkdir(mode=0o700, exist_ok=True)
    # The harness may create logs with its ordinary umask; ROOT itself is 0700.
    if logs.is_symlink() or not logs.is_dir() or logs.stat().st_uid != os.getuid():
        raise ValueError("fixture logs must be an owned directory beneath its private root")
    log = logs / "codex-provider.jsonl"
    log_lock = threading.Lock()

    def record(event, **fields):
        value = {"event": event, "pid": os.getpid(), "time": time.time(), **fields}
        with log_lock:
            descriptor = os.open(log, os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW, 0o600)
            with os.fdopen(descriptor, "a") as stream:
                stream.write(json.dumps(value, sort_keys=True) + "\n")

    record("launch", argv=sys.argv[1:], codex_home=os.environ.get("CODEX_HOME"),
           runtime=os.environ.get("XDG_RUNTIME_DIR"))
    try:
        runtime = private_directory(Path(os.environ["XDG_RUNTIME_DIR"]))
        peer = answering_peer(load_fixture("rehearsal_codex_review", "codex-permission-review.py"))
        args = sys.argv[1:]
        if not any(arg == "--listen" or arg.startswith("--listen=") for arg in args):
            if "app-server" not in args:
                raise ValueError("fixture requires app-server or --version")
            serve_stdio(peer, home, record, sys.stdin, sys.stdout)
            return
        path = listener_path(args, runtime)

        class LoggedScenario(scenario_class(peer, home / "rehearsal-app-server", path)):
            def observe(self, notification, generations=None):
                accepted = super().observe(notification, generations)
                if accepted and notification.get("method") in ("turn/started", "turn/completed"):
                    params = notification["params"]
                    record("notification", method=notification["method"], socket=str(path),
                           thread_id=params["threadId"], turn_id=params["turn"]["id"],
                           status=params["turn"]["status"], parent=params["threadId"] == self.thread)
                return accepted

            def request(self, frame, codex_home):
                responses = super().request(frame, codex_home)
                if retained and frame.get("method") == "initialize":
                    # As Codex does, name the client that asks. It is another
                    # version of cagents once an update takes the chat over.
                    client = (frame.get("params") or {}).get("clientInfo") or {}
                    for response in responses:
                        if "result" in response:
                            response["result"]["userAgent"] = (
                                f"cagents/{FIXTURE_VERSION} (offline rehearsal) unknown "
                                f"({client.get('name')}; {client.get('version')})")
                params = frame.get("params") or {}
                record("request", method=frame.get("method"), request_id=frame.get("id"),
                       socket=str(path), parent=params.get("threadId") == self.thread,
                       thread_id=params.get("threadId"), turn_id=params.get("turnId"),
                       settings={name: params[name] for name in SETTINGS if name in params},
                       errors=[response["error"] for response in responses if "error" in response])
                return responses

        listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        listener.bind(str(path))
        listener.listen()
        record("listening", socket=str(path))
        scenario, request_lock = LoggedScenario(), threading.Lock()
        notifications = RetainedNotifications() if retained else None
        while True:
            connection, _ = listener.accept()

            def worker(connection=connection):
                try:
                    peer.serve(connection, str(home), scenario, request_lock, notifications)
                except (EOFError, ConnectionError):
                    record("disconnected")
                except Exception as error:
                    record("connection-error", error=str(error), exception=type(error).__name__)
                    print(f"rehearsal codex: {error}", file=sys.stderr, flush=True)
                finally:
                    connection.close()

            threading.Thread(target=worker, daemon=True).start()
    except Exception as error:
        record("failure", error=str(error), exception=type(error).__name__)
        raise


if __name__ == "__main__":
    main()
