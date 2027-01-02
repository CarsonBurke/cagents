"""What a person does with the app once it is updated, for `scripts/prove-update --app`.

Each part does something and looks at what became of it: in the service's answers, in
what the offline provider noted (its ledger), on disk and in the window. The parts in
`IN_WINDOW` press the window's own controls with the pointer, never through a command or
a shortcut that does the same. A part that fails says so and the next one goes on. They
work on chats, bots and worktrees of their own, after the counts of the update itself are
closed.

A rehearsal takes this file from the commit it rehearses, whose names for the controls it
knows, and the rest from a newer one: it imports nothing of the repository's.
`tests/prove_update_controls.py` holds the names against the window's source."""

import contextlib
import difflib
import json
import re
import subprocess
import time
import uuid

PATIENCE = 30.0
# An empty place of the bar at the bottom of the window: no tooltip, and no pane that pointing at it selects.
ASIDE = "500,788"


class Unexpected(Exception):
    """The app did something else than it should."""


# What a part that doesn't get to its end raises.
FAILED = (Unexpected, KeyError, OSError, RuntimeError, ValueError, subprocess.SubprocessError)


def expect(truth, said):
    if not truth:
        raise Unexpected(said() if callable(said) else said)


def until(look, said, patience=PATIENCE):
    """What `look` finds once it finds something."""
    deadline = time.monotonic() + patience
    while True:
        if found := look():
            return found
        expect(time.monotonic() < deadline, said)
        time.sleep(0.2)


def count(events, event, token):
    return sum(1 for row in events if row.get("event") == event and row.get("token") == token)


def ran_once(events, *tokens):
    return all(count(events, "prompt_start", token) == count(events, "prompt_done", token) == 1 for token in tokens)


class App:
    def __init__(self, proof, kill):
        self.proof = proof
        self.kill = kill  # kills a process of the private user's by its pid, and says whether it did
        self.did = []
        self.closing = False  # whether the window may be gone, as its Close was pressed
        self.spoilt_by = None  # the first part that failed in the window, which may have left it as no other expects

    def ask(self, *command, timeout=60.0):
        """What the service answers to a command that has to go well."""
        status, answer, _, error = self.proof.cli(*command, check=False, timeout=timeout)
        expect(status == 0 and answer and answer.get("ok"), f"`{' '.join(command[:3])}` failed: {error.strip()[-400:]}")
        return answer["data"]

    def refused(self, *command):
        """The reason a command gives for doing nothing."""
        status, answer, said, error = self.proof.cli(*command, check=False)
        expect(status != 0, f"`{' '.join(command[:3])}` wasn't refused: {said.strip()[-400:]}")
        return (error or said).strip()

    def events(self):
        return self.proof._read_ledger()

    def start(self, name, prompt):
        token = self.proof.next_token(name)
        self.ask("agent", "spawn", *self.proof.chat_choice(1), "--surface", "chat", "--project", str(self.proof.project),
                 "--name", name, "--idempotency-key", f"ik-{token}", f"Begin [torture-prompt: {token} {prompt}]")
        return token

    def send(self, name, prompt):
        token = self.proof.next_token(name)
        self.ask("agent", "send", name, "--idempotency-key", f"ik-{token}", f"Go on [torture-prompt: {token} {prompt}]")
        return token

    def agent(self, name):
        rows = [row for row in self.ask("agent", "list")["agents"] if row.get("name") == name]
        expect(rows, f"{name} is no longer listed")
        return rows[0]

    def begun(self, token):
        return until(lambda: next((row for row in self.events()
                                   if row.get("event") == "prompt_start" and row.get("token") == token), None),
                     f"the provider never got {token}")

    def finished(self, name, *tokens):
        """Waits until `name` has done all `tokens`. Nobody waits for that in the app: it only has to happen, and
        the stand-in provider saves each step to a disk that others use too, so each turn gets time of its own."""
        until(lambda: ran_once(self.events(), *tokens) and self.agent(name)["state"] == "succeeded",
              lambda: f"{name} is {self.agent(name)['state']} and ran {[(token, count(self.events(), 'prompt_start', token)) for token in tokens]}",
              PATIENCE * len(tokens))

    # The parts.

    def bot(self):
        """A bot is made, runs when told to, and is paused."""
        token = self.proof.next_token("bot")
        definition = self.proof.work_dir / "app-bot.json"
        where = str(self.proof.project)
        definition.write_text(json.dumps({
            "name": "Harbour watch", "prompt": f"Look around [torture-sched: {token} steps=1 sleep=0.2]",
            "agent": {"provider": "claude", "surface": "chat", "model": "haiku", "permission_mode": "bypassPermissions",
                      "target": {"repository": where, "directory": where}},
            "schedule": {"pattern": {"cron": {"expression": "0 0 1 1 *"}}, "timezone": "UTC"},
            "session_mode": "fresh", "visibility": "headless"}))
        made = self.ask("automation", "create", "--definition", str(definition))["automation"]
        expect(not made["enabled"], "a bot is on before anybody turned it on")
        on = self.ask("automation", "enable", made["id"], "--revision", str(made["revision"]), "--confirm")["automation"]
        firing = self.ask("automation", "run-now", made["id"], "--execution-revision", str(on["execution_revision"]),
                          "--request-id", str(uuid.uuid4()), "--confirm")["firing"]["id"]

        def ended():
            rows = self.ask("automation", "history", made["id"], "--limit", "10")["history"]["firings"]
            expect([row["id"] for row in rows] == [firing], f"its history is {rows}, not its one run")
            return rows[0]["state"] in ("succeeded", "failed", "interrupted", "skipped", "cancelled") and rows[0]

        state = until(ended, "the bot's run doesn't end")["state"]
        expect(state == "succeeded", f"the bot's run {state}")
        expect(count(self.events(), "sched_done", token) == 1, "the bot's prompt didn't run exactly once")
        paused = self.ask("automation", "disable", made["id"], "--revision", str(on["revision"]))["automation"]
        shown = self.ask("automation", "show", made["id"])["automation"]
        expect(not paused["enabled"] and not shown["enabled"], "the paused bot is still on")

    def order(self):
        """A message goes in at the next step of the turn that runs, before prompts that wait for its end."""
        name = "app-order"
        turn = self.start(name, "steps=24 sleep=0.5")  # room for three commands on a busy computer
        self.begun(turn)
        waiting = [self.send(name, "steps=1 sleep=0.2") for _ in range(2)]
        message = self.proof.next_token(name)
        self.ask("send", name, f"By the way [torture-mail: {message}]")
        self.finished(name, turn, *waiting)
        noted = [(row["event"], row["token"]) for row in self.events()
                 if (row.get("event"), row.get("token")) in {("mail_received", message),
                                                             *(("prompt_start", token) for token in waiting)}]
        expect(noted == [("mail_received", message), *(("prompt_start", token) for token in waiting)],
               f"the message and the prompts sent before it reached the provider as {noted}")

    def worktree(self):
        """A worktree isn't deleted while a terminal is open in it, and is once that is closed."""
        project, branch = self.proof.project, "app-pass"
        folder = project.parent / "app-pass-worktree"
        subprocess.run(["git", "-C", project, "worktree", "add", "-q", "-b", branch, folder], check=True,
                       env=self.proof.env(), stdin=subprocess.DEVNULL, capture_output=True, timeout=30)
        terminal = self.ask("terminal", "spawn", "--cwd", str(folder), "--", "/bin/sh", "-c",
                            "echo here; exec sleep 600")["terminal"]["session"]["id"]
        self.ask("terminal", "wait", terminal, "--text", "here")
        self.ask("work", "--project", str(project), "--fresh")  # nobody told the board about a worktree Git made
        why = self.refused("work", "rm", str(folder), "--yes")
        expect("terminal" in why.lower(), f"it was kept for another reason than its terminal: {why[-400:]}")
        expect(folder.is_dir(), "the worktree went although its terminal is open")
        expect(any(row["id"] == terminal for row in self.ask("terminal", "list", "--all", "--limit", "0")["terminals"]),
               "the terminal ended when the deletion was refused")
        self.ask("terminal", "close", terminal)
        self.ask("work", "rm", str(folder), "--yes")
        expect(not folder.exists(), "the deleted worktree's folder is still there")
        kept = subprocess.run(["git", "-C", project, "branch", "--list", branch], env=self.proof.env(),
                              stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=30).stdout
        expect(branch in kept, "the branch went with its worktree")

    def stop(self):
        """Stop ends the turn and takes back what waits, and the chat goes on."""
        busy = self.start("app-stop", "steps=60 sleep=0.5")
        self.begun(busy)
        waiting = self.send("app-stop", "steps=1 sleep=0.2")
        self.ask("agent", "interrupt", "app-stop")
        until(lambda: self.agent("app-stop")["state"] == "cancelled",
              lambda: f"the stopped chat is {self.agent('app-stop')['state']}")
        after = self.send("app-stop", "steps=1 sleep=0.2")
        self.finished("app-stop", after)
        events = self.events()
        expect(not count(events, "prompt_done", busy), "the stopped turn went on to its end")
        expect(not count(events, "prompt_start", waiting), "a prompt that was taken back ran")

    def killed(self):
        """A chat whose provider is killed in the middle of a turn is reopened with its conversation."""
        first = self.start("app-killed", "steps=1 sleep=0.2")
        self.finished("app-killed", first)
        cut = self.send("app-killed", "steps=60 sleep=0.5")
        provider = self.begun(cut)["ppid"]
        expect(self.kill(provider), f"its provider {provider} is gone already")
        until(lambda: self.agent("app-killed")["state"] not in ("running", "starting", "queued"),
              lambda: f"the killed chat is {self.agent('app-killed')['state']}")
        self.ask("resume", "app-killed")
        after = self.send("app-killed", "steps=1 sleep=0.2")
        self.finished("app-killed", after)
        events = self.events()
        expect(count(events, "prompt_start", first) == 1, "an answered prompt ran again")
        expect(len({row["session"] for row in events
                    if row.get("event") == "prompt_start" and row.get("token") in (first, after)}) == 1,
               "the reopened chat is another conversation")

    # In the window.

    def named(self):
        """The names in the window, and whether they are all of them: while a tooltip or a menu is open the app names
        nothing else. A tooltip goes once the pointer does."""
        for left in (1, 0):
            controls = self.proof.named()
            # On a busy computer the names may also have been read only up to somewhere.
            if whole := any(control["text"] == "New tab" for control in controls) and not self.proof.unread:
                break
            if left:
                self.proof.drive("hover", ASIDE)
        return controls, whole

    def controls(self, called):
        return [control for control in self.named()[0] if re.fullmatch(called, control["text"], re.DOTALL)]

    def instead(self, called):
        """What a control not found may be called, or why it may not have been found."""
        if self.proof.unread:
            return f": {self.proof.unread}"
        names = {control["text"] for control in self.named()[0]}
        near = difflib.get_close_matches(called, names, 3, 0.4)
        return f", but {', '.join(map(repr, near))}" if near else ""

    def shown(self, called):
        return until(lambda: self.controls(called), lambda: f"the window shows no {called!r}{self.instead(called)}")

    def gone(self, called, said):
        def away():
            controls, whole = self.named()
            return whole and not any(re.fullmatch(called, control["text"], re.DOTALL) for control in controls)
        until(away, said)

    def find(self, called, role=None):
        """Where the one control of this name is drawn."""
        found = []

        def still():
            before = found[:]
            found[:] = [control for control in self.controls(called) if role in (None, control["role"])]
            places = [[control[side] for side in ("x", "y", "width", "height")] for control in (*before, *found)]
            return len(before) == len(found) == 1 and places[0] == places[1]
        # Tabs keep their width while the pointer is over them, as in browsers, and every press here comes from
        # a new mouse: the app would see the pointer leave, and move them, just before it.
        self.proof.drive("hover", ASIDE)
        until(still, lambda: f"the window shows {len(found)} controls called {called!r}, not one that stands still"
                             f"{'' if found else self.instead(called)}")
        at = found[0]
        return f"{at['x'] + at['width'] // 2},{at['y'] + at['height'] // 2}"

    def click(self, called, role=None):
        """Press it with the left button."""
        self.proof.drive("click", self.find(called, role))

    def choose(self, called):
        """Press an entry of the open menu. A menu is a surface of its own and says only where its entries are in that.
        So the picture tells where the menu is, by any two entries that can be read in it: the text behind the menu
        makes some of them unreadable."""
        def middle(of):
            return of["y"] + of["height"] / 2

        def place():
            entries = {control["text"]: control for control in self.named()[0]}
            if called not in entries:
                return None
            read = [(middle(run) - middle(entries[run["text"]]), run) for run in self.proof.look() if run["text"] in entries]
            for top, run in read:
                if len({other["text"] for its_top, other in read if abs(its_top - top) <= 6}) > 1:
                    return f"{run['x'] + run['width'] // 2},{round(top + middle(entries[called]))}"
            return None
        self.proof.drive("click", until(place, f"no menu with {called!r} is found in the window"))

    def tabs(self):
        """Buttons open panes, a tab's title focuses its pane, and its x closes it, whether it is focused or not."""
        for name in ("Settings", "Candidates"):
            self.click(name)
            self.shown(rf"{name} pane .*, focused.*")
        for name in ("Settings", "Candidates"):
            self.click(rf"{name} pane .*, not focused.*")
            self.shown(rf"{name} pane .*, focused.*")
        self.click("Close Settings pane .*")
        self.gone("Settings pane .*", "the x of a tab that isn't focused doesn't close it")
        self.shown("Candidates pane .*, focused.*")
        self.click("Close Candidates pane .*")
        self.gone("Candidates pane .*", "the x of the focused tab doesn't close it")

    def sidebar(self):
        """The sidebar makes room and comes back, and a project in it folds and unfolds."""
        project = re.escape(self.proof.project.name)
        self.click("Hide Projects sidebar")
        self.gone(f"New channel for {project}", "the hidden sidebar still shows the project")
        self.click("Show Projects sidebar")
        self.shown(f"New channel for {project}")
        # Channels of other folders stay.
        channels = len(self.shown("Open channel .*"))
        self.click(f"Collapse {project} project")
        self.shown(f"Expand {project} project")
        until(lambda: len(self.controls("Open channel .*")) < channels, "a collapsed project still lists its channels")
        self.click(f"Expand {project} project")
        until(lambda: len(self.controls("Open channel .*")) == channels, "an expanded project doesn't list its channels")

    def search(self):
        """The sidebar's search shows what matches and hides the rest, and everything once it is closed."""
        for title in ("Copper lighthouse", "Velvet orchard"):
            self.ask("channel", "spawn", "--repository", str(self.proof.project), "--title", title)

        def shows(*titles):
            listed = " ".join(control["text"] for control in self.controls("Open channel .*"))
            return tuple(title for title in ("lighthouse", "orchard") if title in listed) == titles

        until(lambda: shows("lighthouse", "orchard"), "the sidebar doesn't show two new channels")
        self.click("Search projects", role="toggle button")
        self.proof.drive("type", "lighthouse")
        until(lambda: shows("lighthouse"), "searching for one of two channels doesn't leave just that one")
        self.click("Search projects", role="toggle button")
        until(lambda: shows("lighthouse", "orchard"), "the sidebar stays filtered once the search is closed")

    def write(self, prompt):
        """Write a prompt into the chat in the window and press Send."""
        token = self.proof.next_token("app-writes")
        self.click("Message", role="entry")
        self.proof.drive("type", f"Go on [torture-prompt: {token} {prompt}]")
        self.click("Send message")
        return token

    def chat(self):
        """A new chat takes what is written to it, stops, changes its permissions and closes, each by its button."""
        self.click(f"New channel for {re.escape(self.proof.project.name)}")
        self.shown("Chat pane New chat, .*, focused.*")
        first = self.write("steps=1 sleep=0.2")
        until(lambda: ran_once(self.events(), first), "a prompt sent from the window didn't run exactly once")
        busy = self.write("steps=120 sleep=0.5")
        self.begun(busy)
        self.click("Stop the turn")
        self.gone("Stop the turn", "the window still offers to stop the turn it stopped")
        self.click("Choose permissions, now .*")
        self.click("Plan")
        self.shown("Choose permissions, now Plan")
        # It would wait for longer than anybody here does if the turn went on.
        after = self.write("steps=1 sleep=0.2")
        until(lambda: ran_once(self.events(), after), "a prompt sent after Stop didn't run exactly once")
        mode = self.begun(after).get("mode")
        expect(mode == "plan", f"the window says Plan, and the provider ran the next prompt in {mode}")
        expect(not count(self.events(), "prompt_done", busy), "the stopped turn went on to its end")
        self.click("Close Chat pane .*")
        self.gone("Chat pane .*", "the x of the chat's tab doesn't close it")
        self.proof.open_chat(self.proof.opened)

    def terminal(self):
        """The + of the tabs opens a terminal beside the chat, and its x closes it once the question is answered."""
        self.proof.open_chat(self.proof.opened)
        self.click("New tab")
        self.shown("Resume chat")
        self.choose("Terminal")
        self.shown("Terminal pane .*, focused.*")
        # A new shell may be busy setting itself up, and then the app asks before it closes it. This one always is.
        self.proof.drive("type", "sleep 600")
        self.proof.drive("key", "Return")
        self.click("Close Terminal pane .*")
        self.shown("Cancel")
        self.click("Close")
        self.gone("Terminal pane .*", "the x of the terminal's tab doesn't close it")
        self.shown("Chat pane .*, focused.*")

    def permission(self):
        """A chat that asks is answered with its button in the window."""
        name = "app-asks-1"
        token = self.proof.next_token("app-asks")
        self.ask("agent", "spawn", *self.proof.chat_choice(1), "--surface", "chat", "--project", str(self.proof.project),
                 "--name", name, "--idempotency-key", f"ik-{token}",
                 f"Initial check for {name} [torture-prompt: {token} steps=1 sleep=0.2 approve=bash]")

        def asked():
            # Until its provider has started, that is refused.
            status, answer, _, said = self.proof.cli("agent", "requests", name, check=False)
            expect(status == 0 or "no live provider" in said, f"`agent requests` failed: {said.strip()[-400:]}")
            return status == 0 and answer["data"]["requests"]
        until(asked, f"{name}'s question isn't listed")
        self.proof.open_chat(name)
        self.shown("Allow once.*")
        expect(not count(self.events(), "approval_answered", token), "it was answered before anybody did")
        self.click("Allow once.*")
        self.finished(name, token)
        answers = [row.get("behavior") for row in self.events()
                   if row.get("event") == "approval_answered" and row.get("token") == token]
        expect(answers == ["allow"], f"the provider heard {answers}")
        self.gone("Allow once.*", "the answered question stays in the window")
        self.proof.open_chat(self.proof.opened)

    def window(self):
        """The window grows, goes back and closes by its buttons, and the service stays for the others."""
        before = len(self.proof.windows.now())
        # The button is called after what the compositor last said of the window, not after what was asked of it. Its
        # size says nothing here: a window fills this desktop as it is, and has to for the names' places to be known.
        self.click("Maximize")
        self.click("Restore")
        self.shown("Maximize")
        at = self.find("Close")
        self.closing = True
        self.proof.drive("click", at)
        self.proof.windows.wait_for(lambda titles: len(titles) == before - 1, "end of the window its button closes")
        expect(self.proof.serves_again(), "the service went with the window")
        if before == 1:
            self.open_window()
        self.proof.open_chat(self.proof.opened)

    def open_window(self):
        self.proof.rehearse("launch", "main")
        self.proof.windows.wait_for(bool, "window opened again")
        self.closing = False

    PARTS = ("bot", "order", "worktree", "stop", "killed")
    IN_WINDOW = ("tabs", "sidebar", "search", "chat", "terminal", "permission", "window")

    def tidy(self, name):
        """After a part that failed, put the window back to where the next one begins, as far as that works. A window
        that went by itself is no slip of this walk's, which one more try could excuse, so it is a failure of its own."""
        if not self.proof.windows.now():
            if not self.closing:
                self.proof.record_failure("window_gone", "windows", f"nothing closed it, and after {name} there is none")
            self.open_window()  # what is checked after the walk needs one too
        if not self.named()[1]:  # an open menu or question
            self.proof.drive("key", "Escape")
        if self.controls("Show Projects sidebar"):
            self.click("Show Projects sidebar")
        if len(self.controls("Search projects")) > 1:  # its field too
            self.click("Search projects", role="toggle button")
        self.proof.open_chat(self.proof.opened)

    # Not a part: it has to begin right after the update, while nobody else uses the window.

    def settings(self):
        """What the bar under the chat in the window says of its model and permissions."""
        return [control["text"] for found in (self.shown("Choose a model, now .*"), self.shown("Choose permissions, now .*"))
                for control in found]

    def stopped(self, chats, wrong):
        """Chats whose agent had stopped before the update open as any other: with their messages and settings, and a
        message goes on in the same conversation, with one agent, which may start once the chat is open. Puts what is
        wrong into `wrong`, by chat, as it is found."""
        # A new service puts away what ended before it within a minute, so each is opened before any is written to.
        for part in (self.opens_stopped, self.continues_stopped):
            for name, chat in chats.items():
                try:
                    part(name, chat)
                except FAILED as error:
                    said = str(error) if isinstance(error, Unexpected) else repr(error)
                    self.proof.picture(f"{part.__name__.replace('_', '-')}-{name}", None)
                    wrong[name] = f"{wrong[name]}; then {said}" if name in wrong else said

    @staticmethod
    def _normalized_setting(text):
        """Normalize a stopped Codex chat's model label (e.g. plain ID 'offline-mini · High' vs 'Offline Mini · High')."""
        prefix = "Choose a model, now "
        if not text.startswith(prefix):
            return text
        model, *rest = text[len(prefix):].split(" · ")
        normalized = re.sub(r"[^a-z0-9]+", " ", model.casefold()).strip()
        if normalized == "fixture mini":
            normalized = "fixture codex"
        return prefix + " · ".join([normalized, *rest])

    @classmethod
    def _same_stopped_settings(cls, actual, chat):
        expected = chat["settings"]
        if actual == expected:
            return True
        if chat.get("stopped_settings") and actual == chat["stopped_settings"]:
            return True
        if chat.get("provider") != "codex" or len(actual) != len(expected):
            return False
        return all(
            a == b or cls._normalized_setting(a) == cls._normalized_setting(b)
            for a, b in zip(actual, expected)
        )

    def opens_stopped(self, name, chat):
        self.proof.open_chat(name)
        seen = []

        def has_settings():
            seen[:] = self.settings()
            return self._same_stopped_settings(seen, chat)

        until(has_settings, lambda: f"its settings were {chat['settings']} and are {seen}")
        until(lambda: "Completed prompt" in self.proof.in_chat(), "it shows no message of before")

    def continues_stopped(self, name, chat):
        self.proof.open_chat(name)
        token = self.write("steps=1 sleep=0.2")
        until(lambda: ran_once(self.proof.whole_ledger(), token), "a message sent in it didn't run exactly once")
        ran = next(row for row in self.proof.whole_ledger() if row.get("token") == token)
        expect(ran["session"] == chat["session"], "the message went to another conversation")
        changed = self.proof.went_on_with(chat, ran)
        expect(not changed, changed)
        # One that was started twice may come a moment later.
        time.sleep(1.0)
        agents = self.proof.resumed(chat)
        expect(agents == 1, f"{agents} agents were started for it")

    def carry_out(self):
        for name in (*self.PARTS, *(self.IN_WINDOW if self.proof.has_desktop else ())):
            began = time.monotonic()
            try:
                getattr(self, name)()
            except FAILED as error:
                said = str(error) if isinstance(error, Unexpected) else repr(error)
                in_window = name in self.IN_WINDOW
                if in_window and self.spoilt_by:
                    said = f"after {self.spoilt_by} failed: {said}"
                self.proof.record_failure(f"app_{name}", "windows" if in_window else "app", said)
                if in_window:
                    self.spoilt_by = self.spoilt_by or name
                    self.proof.picture(f"app-{name}", None)
                    with contextlib.suppress(*FAILED):
                        self.tidy(name)
            self.did.append({"part": name, "ms": round((time.monotonic() - began) * 1000.0)})
        return self.did
