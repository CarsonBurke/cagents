# Daemon and upgrades

- [How the daemon runs](#how-the-daemon-runs)
- [Control CLI](#control-cli)
- [Compatible upgrades](#compatible-upgrades)
- [Full daemon upgrades](#full-daemon-upgrades)
- [Recovering after a daemon change](#recovering-after-a-daemon-change)
- [Debian packages](#debian-packages)
- [Development instance](#development-instance)

## How the daemon runs

Terminals and native agent chats are owned by `cagentsd`, a per-user daemon
that runs independently of the UI so sessions survive window and UI-process
restarts. There is no system daemon. The standard production installation
starts the daemon immediately and registers it for graphical-login autostart.
That entry runs only when someone logs in to a desktop, so a machine you reach
over SSH, or one that rebooted with no one at its screen, needs
[the boot unit](#starting-at-boot). While the daemon runs, cagents shows a system-tray
item that opens the UI and can stop the daemon. Its menu leads with the
daemon's state, or an action's result for a few seconds, and how many hosted
agents are working or waiting for you. Stopping a daemon that still hosts
terminals or agent work asks for a counted confirmation first.

The daemon starts with the `PATH` from your login shell, so terminals can
find tools such as those in `~/.local/bin`, and Homebrew's `gh` on macOS, even
after a desktop or SSH launch with a shorter `PATH`. A window opened from the
application menu, or from the Dock or Finder on macOS, does the same, starting
from what the shell told the window before it. On Linux the menu entry, and an
AppImage opened without a terminal, set `CAGENTS_FROM_MENU=1` to ask for this;
a window opened any other way keeps the `PATH` it was given. [Devices](devices.md) describes how
startup combines the two paths.

Accounts and new native provider processes read login and interactive shell
startup. A new chat can find a provider installed while the daemon was
running. A chat handed off from a running terminal uses that terminal's
captured environment.

### Starting at boot

On Linux, `cagents daemon boot enable` installs and enables a systemd user unit,
`dev.cagents.Cagents.Daemon.service`, that runs `cagents daemon start` when the
user manager starts. The user manager starts at boot, before anyone logs in,
only for a user with lingering enabled; `enable` and `status` say when it is
off and how to turn it on:

```sh
cagents daemon boot enable --resume-sessions
sudo loginctl enable-linger "$USER"   # once, if enable reports linger is off
cagents daemon boot status
```

`--resume-sessions` also turns on that computer's **Reopen chats and agents**
setting (`resume_sessions_after_reboot` in its
`settings.toml`), so the daemon reopens stopped chats and agents after a
restart without waiting for a window; `--no-resume-sessions` turns it off, and
leaving both out keeps it as it is. It changes only that setting, which takes
effect from the next restart, and `disable` leaves it as it is. **Settings**
in the app sets it only on the computer the window runs on, so this flag is how
to set it on another, such as a headless one over SSH. `status` says whether it
is on, and `enable` says how to turn it on when it is off.

The unit coexists with the autostart entry, a window's own start, and an
update's handover: whichever starts first owns the daemon's lock, and the others
find it running. Stopping the unit with `systemctl --user stop` stops nothing:
systemd signals only the unit's start command, which has already exited, so
`cagents daemon stop` remains the way to stop the daemon. After
`cagents daemon stop`, the unit still reads "active (exited)", so start the
daemon again with `cagents daemon start`, or through the unit with
`systemctl --user restart dev.cagents.Cagents.Daemon.service`; `systemctl
--user start` does nothing while the unit is active.

A daemon started at boot has no graphical session's display or agents yet.
When you later log in to a desktop that exports its environment to the systemd
user manager, as GNOME, KDE Plasma and most Wayland compositors do, each
terminal the daemon launches takes `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`,
`SSH_AUTH_SOCK`, `XDG_CURRENT_DESKTOP`, `XDG_SESSION_TYPE`,
`XDG_SESSION_DESKTOP`, `DESKTOP_SESSION` and the compositor's IPC socket
(`NIRI_SOCKET`, `SWAYSOCK`, `I3SOCK` or `HYPRLAND_INSTANCE_SIGNATURE`) from
the user manager as they are at that moment. A variable the user manager
doesn't have keeps the daemon's own value, and one a session's launch sets
itself is never replaced. Terminals already running keep the environment they
started with. Every daemon that
replaces it does the same, such as one an update starts, even when
`cagents daemon stop` and a new `daemon start` come between, until the user
manager stops: the next boot with lingering, or your last logout without it.
`cagents daemon boot disable` ends that for daemons started afterwards. A
daemon already running when you run `enable` keeps its own environment; the
unit takes effect from the next boot. A desktop that does not export these
variables leaves terminals without them;
`systemctl --user import-environment DISPLAY WAYLAND_DISPLAY SSH_AUTH_SOCK` in
its startup exports them.

Native agents receive the same variables, first from the app that starts or
resumes one, then, for a daemon started at boot, from the user manager as
terminals do, then from the daemon's own environment. A variable the conversation's launch sets or
unsets itself is never replaced, and one started from a terminal keeps that
terminal's. A conversation never saves them: resumed, it takes the session
current then, so a socket from an earlier login is not handed on.

The unit runs the installation's stable `cagents`: an `install.sh`
installation's `current/bin/cagents`, whatever its `--prefix`, which every
update repoints, or a package's own. `cagents daemon boot disable` removes the
unit, and so does uninstalling an `install.sh` installation. Removing a Debian
package leaves the unit in your user directory, since a package touches no
user's files, but systemd skips it once the program it runs is gone; `cagents
daemon boot disable` before removing the package, or deleting
`~/.config/systemd/user/dev.cagents.Cagents.Daemon.service` afterwards, removes
it. `enable` and `disable` leave alone a unit of that name that cagents did not
write. To manage another machine, run the command there, for example
`ssh HOST cagents daemon boot enable`.

After a restart, agents cut off in a task they were given go on by themselves
([Results and retries](agent-execution.md#results-and-retries)). The daemon
reopens other stopped chats and agents by itself only
when the computer's **Reopen chats and agents** setting is on, as `cagents daemon boot enable --resume-sessions` turns it on; otherwise,
resume them with `cagents resume`. A session that could not resume is reported
in notifications, which a computer with no window never shows, so there run
`cagents resume`: it lists whatever is still stopped, and counts the chats only
the app can resume (see
[Resume a saved chat](user-guide.md#resume-a-saved-chat)).

Production builds share one daemon socket (`$XDG_RUNTIME_DIR/cagents/`) and
one session store. IPC protocol changes
deliberately keep that socket namespace, so a newer daemon cannot start as a
second owner while an incompatible older daemon is still running. The
handshake rejects incompatible clients without terminating their PTYs.
Upgrade the three companion executables (`cagents`, `cagents-ui`, `cagentsd`)
together, with the dictation helper `cagents-dictate` that ships beside them.

When a daemon takes the runtime lease, it points `bin` in its runtime
directory at its own matched CLI. That runtime directory is
`$XDG_RUNTIME_DIR/cagents` in production, or the development instance's
directory. The sessions it launches find `cagents` there first, so a later
update gives them the new daemon's CLI. A daemon without a matched CLI removes
the link instead.

The runtime lease excludes a second daemon only within one runtime directory,
but two sessions can name different runtime directories while sharing one data
directory: a nested compositor session, for one, gives itself a private
`XDG_RUNTIME_DIR` and keeps your `HOME`. So a daemon also claims the saved data,
with a lock file in `claims/` under the data directory that records the
runtime lease it serves from. A daemon from another runtime directory refuses to
start while that lease is held, before it restores or saves anything, and its
error names the serving daemon's process and runtime directory. A window that
would have started such a daemon shows that error instead. An update keeps the
claim for its successor without handing over another descriptor: the updater
holds the outgoing daemon's lease, and the successor inherits it. A daemon that
can't take the claim for any other reason, such as a read-only data directory,
starts without it and logs a warning.

A claim that can't be read refuses every start, because nothing then says
whether another daemon, update or maintenance has the data. The error names the
file. Moving it aside frees the data, so do that only when none of them runs on
any computer that shares the data directory. A claim is rewritten in place, in
one write that keeps the file's length, and synced. That makes a record cut
short unlikely, though a power failure can still tear the write.

The claim also records a fingerprint of the computer, which is hashed for this
use alone and appears nowhere else, and the boot and computer that served the
data before. A start that fails, a refused daemon and offline maintenance pass
that earlier entry on; a daemon drops it once it serves. It is how a later start
tells its own computer's restart from another computer that shares the data
directory. A daemon whose restore failed keeps the entry, though it may stay up
for the sessions it already holds.

A window claims its own saved window the same way, so a window in another
session cannot open it twice; a new window there takes the next free one.
Closed fresh device windows can be [archived during offline
maintenance](persistence.md#retiring-closed-device-windows).

Each window holds an exclusive slot lease and its own session database, and a
shared compatibility fence excludes older single-window UIs. Startup rejects an
older running UI or Debian peer package that predates the lease marker; upgrade
that peer before switching variants.

Where the daemon keeps its state is listed in
[Configuration](configuration.md#files-and-directories).

On Linux with a systemd user manager, the daemon and each hosted session use
separate user scopes. Native and terminal holders enter their session scope
before spawning providers or PTYs; direct providers enter theirs before the
first prompt. Later tool processes inherit that session's scope, so a memory
pressure kill of one session does not select the UI, daemon, or another session
as part of the same unit. Enrollment is bounded and verified. If it fails,
launch continues through the existing process path and logs degraded isolation;
direct providers also report any startup children created before enrollment.

## Control CLI

The `cagents` CLI prints human-readable output by default and stable JSON
envelopes with `--json`. Run `cagents --help`, or `--help` on any subcommand,
for the complete reference.

```sh
cagents daemon status
cagents terminal list
cagents terminal spawn -- bash -lc 'printf "hello from cagents\\n"'
cagents --json terminal list
cagents daemon stop --require-empty
cagents daemon stop --confirm
```

| Command | Purpose |
| --- | --- |
| `ui [--new-window \| --window NAME]` | Launch the UI, open another window, or open a named window |
| `daemon start` | Start the background service if it is not already running; one that is still closing is waited for, up to 30 seconds |
| `daemon status` | Report whether the background service runs, or is about to start again, with `cli_version` and `daemon_version` |
| `daemon boot enable [--resume-sessions \| --no-resume-sessions]`, `disable`, `status` | Start the background service at boot through a systemd user unit, and optionally resume stopped chats and agents when this computer starts (Linux; see [Starting at boot](#starting-at-boot)) |
| `update [VERSION \| --back]` | Update to the newest release, or to a newer VERSION, without asking whether to, and wait for completion. An installed version that the service doesn't run yet goes first. `--back` returns to the version this computer ran before |
| `daemon upgrade [--yes] [--wait-for-idle]` | Review a staged installation, save windows, replace the service when needed, and wait for completion |
| `daemon stop` | Stop the background service and wait for exit (see below) |
| `daemon restart [--check \| --confirm DAEMON]` | Stop the background service and start it again, even when it doesn't answer (see below) |
| `daemon preflight` | Print a short-lived shutdown capability for `daemon stop --confirm` |
| `daemon prepare-upgrade --yes` | Save resumable chats and terminals and stop for a full upgrade |
| `daemon abandon-upgrade --yes` | Set an interrupted update aside, so that cagents starts without it; refuses if it finds agents left running in chats, or can't tell, unless given `--ignore-running-agents` |
| `daemon protocol-version` | Print this executable's wire protocol version without contacting a daemon |
| `daemon store-schema` | Print the shared workspace store's schema on disk, or nothing if there is none; refuses while a daemon runs |
| `daemon downgrade-store SCHEMA` | Convert the shared workspace store back to an older schema for an older release; refuses while a daemon runs |
| `terminal list`, `spawn`, `write`, `close`, `snapshot`, `wait` | Inspect and drive daemon-hosted terminals |
| `project open`, `list`, `close` | Manage the projects every window shares, with or without a window running |
| `channel spawn`, `list`, `close` | Manage the channels every window shares. Commands take a channel by its title, its ID or at least four characters of that; one that fits several names them and does nothing |
| `channel move [PANE_OR_SESSION_OR_AGENT] (--to CHANNEL \| --new TITLE [--project PATH])` | Move a live pane to a channel of any open project without restarting its session, into an existing channel or a new one titled `TITLE`, made in the project the pane is shown in or the one `--project` (also `--repository`) names. A chat or terminal no pane shows, such as one from `terminal spawn`, opens its pane there. The pane keeps working in its own checkout, and the reply says so when that is another project; a file or pull request view stays among its project's channels; accepts a pane's full ID, a session's or an agent's full ID or unique ID prefix, or an agent's unique name, and says where the pane now is. From a cagents terminal, leaving out the pane moves that terminal's own; see [Hosted agent execution](agent-execution.md#finding-other-sessions) |
| `sessions [--project PATH \| --all \| --channel [CHANNEL] [--all]]` (alias `ls`), `whoami` | List live chats and agents in terminals in this project or everyone in a channel, or identify the caller and its peers; see [Hosted agent execution](agent-execution.md#finding-other-sessions) |
| `transcript SESSION [-n N] [--before CURSOR] [--tools] [--full]` (alias `history`) | Read one page of a chat from its provider's saved history; see [Reading your channel](agent-execution.md#reading-your-channel) |
| `resume [SESSION... \| --channel [CHANNEL] \| --project PATH \| --all] [--list]` | Reopen chats whose agent stopped, as each pane's Resume does in the app, for example on a headless machine after a reboot; exits 4 when one could not resume, saying why. With nothing named, or `--list`, lists what can be resumed and why each stopped; see [Resume a saved chat](user-guide.md#resume-a-saved-chat) |
| `work [--project PATH \| --all] [--column COLUMN] [--limit N] [--fresh]`, `work show PR_OR_CARD`, `work pin ITEM COLUMN`, `work unpin ITEM` | Show the worktrees and branches in progress in this project, or every open project with `--all`, newest activity first; one pull request or card and [who holds it](user-guide.md#who-holds-a-card); or override a card's column; see [Work board](user-guide.md#work-board). Hosted sessions may read the board but not pin |
| `send SESSION`, `ask`, `reply MESSAGE_ID`, `inbox` | Message another live agent, wait for its reply, answer a message, or read the messages left for you; see [Hosted agent execution](agent-execution.md#messages-between-sessions) |

- An agent handle moves its authenticated main pane and fails if that pane
  is missing or replaced. If the same session also
  has a separate console pane, use that pane's full ID to move the console;
  the agent's saved location follows its main pane. A session ID shared by
  several panes is ambiguous and requires an explicit pane ID.
- `daemon status` reads `daemon_version` from the running daemon; it is null
  when no daemon can report its build.
- `daemon stop --require-empty` atomically rejects both established terminals
  and in-flight spawn reservations. `--expected-generation N` additionally
  rejects an inventory that changed since a preflight check.
- `daemon stop --confirm` ends the counted chats and terminals. Bare, it
  shows the exact count and asks you to type `yes`, so it needs an interactive
  terminal. A script or service passes the capability printed by
  `cagents daemon preflight` instead: `--confirm "$(cagents daemon preflight)"`.
  Either way the confirmation is bound to that daemon and inventory and is
  valid for 60 seconds; inventory changes require a new one.
- `daemon restart` says how many chats and terminals close and asks first. It
  finds the background service through its lock rather than its replies, so it
  also works on one that hangs; the counts are then unknown, and it says so. The
  service gets five seconds to exit before that same process is killed.
  `--check` reports without changing anything, and names the service's `daemon`
  for a script to pass to `--confirm`; if another has started since, nothing is
  stopped.
- A daemon that is still reconnecting the chats and terminals an earlier one
  left refuses to stop. `daemon stop` and `daemon preflight` then ask again for
  up to 30 seconds and say so on stderr, except under `--json`. If it still
  isn't done, they fail with its refusal and nothing was stopped.
- After shutdown is accepted, `daemon stop` waits up to 30 seconds for that
  daemon process to exit, so `cagents daemon stop && cagents daemon start` can
  restart it after its listener and inventory lease drain. A timeout fails
  with `shutdown_timeout`; the daemon may still be draining. Check
  `cagents daemon status` before restarting. `--no-wait` returns at acceptance
  instead, without confirming completion. If the daemon process cannot be
  identified from its lease (for example, an older daemon's metadata), stop
  still requests shutdown. After acceptance it succeeds with `stopped: null`
  and explains why it could not wait; exit has not been confirmed.
  Plain `daemon stop` without the confirmation or empty-inventory flags
  requests a force stop.
- Stopping the daemon ends each agent's provider process and any turn in
  progress, but does not close the agent. The agent keeps its ID, and its card
  stays in its channel, where its saved conversation can be resumed. A turn
  the stop cut short is never resent. Only closing an agent removes it.
- Stopping the daemon also stops the jobs of each terminal it hosts, not only
  its shell. The shell and every process still in its session or started from
  it, `nohup` and disowned jobs included, get a hangup and half a second to
  exit before they are killed. A process started from the terminal keeps
  running only once it has left the session with `setsid` and the process that
  launched it has exited. Otherwise it ends with the terminal along with
  everything it started, so another cagents instance launched from the terminal
  ends with its own terminals and chats. The stopping daemon never treats
  itself as a job of a terminal it was started from. If a job outlives a shell
  that had already exited, or the stop cannot confirm that the terminal's
  processes ended, its holder stays running for the next daemon to adopt, as
  after a crash, and the stopping daemon reports the error instead of a clean
  stop.
- `terminal spawn` without a command starts the default shell described in
  [Configuration](configuration.md#default-shell); `--cwd` sets its directory.
  Its latest output is kept, as in a window, and shown again when the terminal
  is started again after a restart of the computer.
- `terminal write ID 'npm test' --enter` types a line and submits it; without `--enter` or a line break it is only typed. `--enter` alone presses Enter, `--` passes text beginning with `-`, and `-` or `--file FILE` gives longer text. The text arrives once even if the background service is replaced meanwhile; where nobody can tell whether it arrived, the command says so and types nothing again.
- Inside a hosted session, `terminal write` and `close` reach only the
  terminals that session controls, unless it has Full permission: then `close`
  reaches any, and `terminal write` those that agents run in; see
  [Hosted agent execution](agent-execution.md#finding-other-sessions).
- `project close` asks for `--yes` before deleting the channels a project
  still holds, since closing a project removes them in every window, and before
  stopping a terminal or a chat that isn't idle. It stops the project's chats and
  terminals first, and keeps the project if one can't be stopped. If
  another window creates a channel while the command runs, the project is not
  closed without `--yes`, and the refusal names the new channel. With `--yes`,
  the output lists every channel that was deleted.
- `project close` and `channel list --repository` accept the key `project
  list` prints after the project's checkout was deleted from disk. On this
  computer, the directory of a deleted checkout that held the project's `.git`
  works too, even through `..`.

## Compatible upgrades

On Linux, `install.sh` updates an older cagents that is running: it puts the new
version beside it and runs that version's `cagents update`, which closes the
windows, replaces the daemon and opens the windows again. What follows is for a
downgrade, `--restart-daemon` and installing over the same version.

By default, `install.sh` verifies the staged CLI against the running daemon
before switching the `current` symlink. Compatible upgrades keep the daemon PID,
session proof, and PTYs. An incompatible default upgrade stages the new matched
set and keeps the running daemon and its matching UI alive. Finish the update
with the button in the app or with `cagents update`. The
coordinator retains the running daemon's own CLI, including across successive
staged installs, so a protocol change does not require manually composing shell
commands. Unknown ownership refuses the switch. If publishing launchers fails, the installer
restores the previous version without stopping compatible sessions. A successful
install keeps the previous version for rollback and preserves versions still
used by running processes. [Installed version retention](installation.md#withdraw-or-re-select-a-staged-build)

Explicit `install.sh --stage-only` also preserves unsaved windows and never
prepares, closes or reopens them. Before publishing the candidate, it records the
validated running owner. While that owner's protocol is incompatible, ordinary
CLI commands and desktop launches use its matching executables. Compatible
candidates can attach to the preserved daemon, so reviewed reopening adopts the
new UI without replacing a compatible daemon. The application handoff remains a
separate reviewed operation, including its save checks. `--select VERSION
--stage-only` withdraws or restores a staged build under the same checks; it
keeps the recorded owner, so re-selecting restores the same routing (see
[Installation](installation.md#withdraw-or-re-select-a-staged-build)).

If that incompatible daemon crashes while its old UI survives, the public
launcher verifies each window's exact kernel flock, process lifetime and matched
installation before restoring the old daemon. Recovery holds the launch fence
against an update handoff and verifies the restored daemon before routing the
command. A marker alone never authorizes recovery; once no window or daemon owns
the old runtime, the candidate may start normally. Ambiguous or legacy window
ownership refuses recovery instead of selecting an incompatible host. Status,
preflight and stop commands route to the old CLI without starting a stopped
daemon. Unsaved windows are neither closed nor rewritten by this recovery.

A window that receives an explicitly incompatible daemon protocol says so for
as long as it lasts, and asks to be closed and opened again, which keeps the
chats and terminals. **Restart background service** opens the same ownership-verified confirmation used for an unresponsive
daemon; it never restarts automatically. Confirmation stops only the pinned
daemon and starts the selected version, or this window's own when it shares no
protocol with the selected one. Active hosted work can stop, as the confirmation
explains. Connection loss does not erase the mismatch; a compatible reply clears
it. An undecodable frame does not establish a protocol version. Public
staged-install routing remains the preferred recovery path; direct daemon startup
admission across surviving versions remains tracked in
[#956](https://github.com/CarsonBurke/cagents/issues/956).

The application shows available updates above the workspace. Dismissing the
notice moves it into the notices popover; it remains available there. Release
downloads are checksum verified before the candidate's own CLI reports its
protocol. Locally installed builds use the same flow with a verified matched
set of executables.

Before replacing a daemon, the confirmation names each affected session and
whether it continues, resumes, waits for idle, or is blocked. Chats under a
[helper](#helpers-of-other-versions) keep their process, active turn, and
approvals, and so do Codex chats whose server has stated its version. By default the update interrupts the turns of the
others and resumes their saved conversations on the new daemon. The update first
records the exact agent run it stops, then interrupts it without withdrawing
anything queued behind it. Whichever daemon serves next carries that run on as the same run once the
update ends: it asks the conversation to check what it had done and continue
from where the update stopped it, and the run's result is the continuation's.
This needs no acknowledgment, even when the old daemon exits before the
provider reports the stop. The daemon then sends the agent's queued prompts and
messages in order, once each. A run whose process the update stops carries on
the same way. A run of an automation, or of an agent a person took over, ends
as stopped for the update instead, as does one whose conversation cannot be
reopened; the run says why, and the queue behind it still goes. A run whose
turn goes on through the update without a way to record its end is settled as
the update's, and its queue goes too. A prompt or message the daemon had begun
to send when the update stopped the agent's turns, but which its provider had
not started, goes back to its place in the queue when the daemon is lost before
the provider says whether it got it, and is sent after the update as the same
run. An interrupt from the agent's owner, from a person at its console, or from a prompt sent with `--interrupt` still stops
the turn for good, whether it comes as the update stops the turn or while the
run waits to carry it on: the run ends as stopped by the update, and an owner's
interrupt withdraws the prompts they queued, as it always does. An
interruption the update did not record still needs acknowledgment. Updating
from a daemon before protocol 257 instead interrupts the run as its owner
would; where the provider's interrupt also stops its background agents, as
Claude's does, that withdraws the prompts the owner queued behind it, unsent,
and the review says so for each such run. Messages from other agents are still
delivered after the update. Choosing to wait instead lets each turn finish
first. From confirmation, new turns are held rather
than started: prompts sent to a conversation the update replaces wait in its
queue, and agent follow-ups wait in their agent's queue; new agent launches are
refused until the update ends. Once the update starts saving windows and
installing, the daemon accepts no new agent prompts, and `agent send` says to
try again when the update finishes. Automations finish the firings they have
already claimed, since the update waits for their prechecks and runs, but start
no new firing, scheduled or manual, until the update ends; a firing waiting for
an agent slot keeps waiting. A prompt sent to an agent an automation created
is not held.
Held work starts once, in order, on whichever daemon serves next, including the
current one when the update fails or is cancelled. Accepted agent launches and
automation prechecks must settle first. While anything blocks the
update, the application offers no way to confirm it: the update becomes
available once the blockers clear. Only `daemon upgrade` in a terminal can
confirm stopping blocked work, and the application's review names the exact
command for that. Its stop list names what ends and, when the terminal service
keeps running, which kept conversations have their current turn interrupted.
Nothing is interrupted before that list is confirmed, so cancelling it leaves
every turn running. A service stop ends the listed turns with the service
rather than interrupting them first. Changed ownership or impact requires a fresh
confirmation. The final check also waits behind previously
accepted provider commands, so a queued prompt cannot masquerade as idle.

`daemon upgrade` uses the served candidate's worker and this same confirmation.
The candidate uses a frozen set of lifecycle requests to update from the
matched current protocol and from the builds pinned in `RELEASED_SOURCES`
(`src/update/source.rs`). Record the protocol and reason for a retired build in
`RETIRED_SOURCES`. `scripts/check-update-sources` requires a decision for each
historical protocol recorded since live-update qualification began. `release
cut` (before it tags), `release publish` (before it pushes the tag), the release
workflow's admission and publication check the release source against earlier
published releases that can read signed updates, and refuse a release that
drops one of their daemon protocols. Script contracts run the same check on every change
(`scripts/release-actions require-live-sources`) against every published
release, so retiring a published release's protocol fails before it merges.
`OLDER_CLIENTS` records the separate set of older CLIs the daemon can serve.
Every other source protocol, including 160, 165, 174, 176, the candidate
line's 128, and the intermediate protocols 180 to 186 (superseded without
qualified installed update sources), is refused before preparation, shutdown or checkpoint changes. Use a cold installation instead: finish and close
every chat and terminal, quit every window, then use the installed build's matching CLI
to run `cagents --no-start daemon stop --require-empty`. Confirm that its
`cagents --no-start daemon status` reports stopped, run the verified installer
without `--restart-daemon`, and reopen the application. For a newer service,
choose a newer release. The update is never handed to an older build's worker.
`--yes` skips the
interactive prompt and accepts the default, which interrupts active native
turns and resumes them; `--wait-for-idle` waits for them to finish instead.
Saved panes that cannot reconnect reopen stopped, with a reason and a recovery
action in the review. A changed inventory requires another review.
Window work that the next process couldn't bring back blocks replacement, and
failures remain visible in the application's update state. A compatible update
closes and reopens windows without replacing the daemon or recovering sessions.

Recovery windows first attach saved panes to existing work or display retained
history, without starting replacement providers. Once startup finishes, new
terminals and later reconnects use ordinary daemon startup behavior. Initial
restores already in progress retain their attachment-only intent.

## Older clients across an update

An update replaces the daemon first. Windows, commands that wait, the tool
servers of running chats and linked computers change over later. From
`OLDEST_PROTOCOL` (`src/terminal/ipc.rs`) on, the daemon serves each of them in
full, in the protocol it opened its connection with, including the optional
requests both know by name. It refuses such a client only the requests that
prepare it for an update, which belong to the version that installs it.

Going back to an earlier version leaves clients that are newer than the daemon.
The newer side always speaks the older one's protocol: the daemon refuses the
first greeting in its own protocol, and the client greets it again in that one
on the same connection.

What a session starts keeps calling the `cagents` it began with, for as long as
the session lives. An update can leave the two without a protocol they share, so
an installed CLI first asks the daemon which protocols it reads. If this CLI
speaks none of them, the CLI of the version that serves takes its place,
with the same arguments, input and environment. A session's hooks and its
scheduling tools do the same. Commands that start, stop, update or describe the
daemon stay with the CLI they were given to.

A session carried across an update may also keep running a `cagents` CLI from
before that. The daemon still serves it when its protocol is listed as
an older client: currently protocols 128, the 0.1.3+local.c68275e94 line, and
318, release 0.2.19. Only
a peer running the `cagents` executable is served this way, and not one
running `cagents daemon bridge`, which relays a remote device's window. A
window or daemon from before the range is still refused at its handshake, which is how a stale window learns
that an update superseded it. The daemon answers that CLI in its protocol's
version. It refuses requests to stop, update or hand off the daemon, and requests whose
reply the CLI couldn't read, such as `automation history`, `automation run` and
`automation run-now` on protocols before 156. It also refuses `channel work`, which
protocol 185 retired; the Work board (`cagents work`) tracks pull requests. It withholds notifications the CLI couldn't read.
What a later protocol only added detail to is sent as the CLI knew it: on
protocols before 166, a subagent waiting on its own background work reads as
running, on protocols before 199, an agent waiting for approval or for
an answer reads as waiting, and on protocols before 201, a conversation's
usage leaves out where it auto-compacts. On protocols before 258, a plan an agent proposes is sent as an approval with the same actions. On protocols before 261, a sent message's receipt leaves out how the live conversation it was handed to took it, which that CLI tells by the message's state and the recipient's: it is sent a steer as delivered to a working recipient, a prompt as delivered to an idle one, and a hand-over the conversation has yet to confirm as still waiting. On protocols before 262, an agent waiting for its plan to be reviewed reads as waiting for approval, and so does its notification. On protocols before 324, an agent that waits for its own background work reads as working, and one that finished and left a command running or has a turn scheduled reads as idle, without what goes on. On protocols before 263, a pull request leaves out when and as whom GitHub was read. On protocols before 327, a pull request leaves out when its checks were read. On protocols before 326, an approval leaves out the parts its card is drawn from; its description says the same. On protocols before 329, a run the steward queue started reads as one started by hand. On protocols before 328, a terminal's snapshot leaves out how many rows its history has dropped, and what a program copies to the clipboard is not sent. A snapshot sent before protocol 225 also
leaves out its count of the history outside the loaded window, and one sent
before protocol 300 whether the provider is compacting the conversation.
An admitted CLI from before protocol 179 receives store contention as a
retryable `Internal` error so it can decode the reply. One from before protocol 188
receives a refusal that came before anything changed (`not_admitted`) as
`invalid_request`, with the same message. It keeps the response
timeouts of its original executable.
The postcard recordings in `tests/fixtures/wire-formats/` cover the current
protocol, qualified live-update sources, and older-client proofs. When bumping
the protocol, record the new format and remove the previous recording if no
proof still reads it. A test checks that every listed older protocol
encodes the same way, except for what is refused, withheld or restated. It checks
encoding, not meaning, and not JSON carried as text inside a message.

## Full daemon upgrades

A full upgrade replaces the daemon without ending its terminals: each one is
carried across, processes, screen and scrollback intact. Native chats, and
terminals a chat owns, are resumed in new processes. `cagents daemon upgrade` works this
way, and saves and closes the windows first. The verified installer's `--restart-daemon`
does it at once, without a review.

The app's button and `cagents update` normally go another way: they start the new version
beside the daemon that runs, and terminals and chats go on in the processes they have (see
[Updating](installation.md#updating)). `cagents update` still replaces the daemon as
described here from a version the installer put beside the running one, or if the daemon
can't be replaced while it runs.

Given `--restart-daemon`, the installer first checks, before switching any executable,
that the old installed CLI advertises `daemon prepare-upgrade`, calls it with
`--json daemon prepare-upgrade --yes`, and waits for the old daemon to report
that it has stopped. Preparation is daemon-owned: it validates recovery
authority, freezes mutations, durably checkpoints supported sessions, and only
then requests shutdown. Unsupported sessions, in-flight reservations, or stale
authorization reject preparation rather than terminating sessions. The
installer never builds a checkpoint from `terminal list` and never falls back to
an ordinary `daemon stop`.

`cagents daemon prepare-upgrade --yes` can also be run directly; without
`--yes` it refuses before contacting the daemon. Its JSON success command is
`daemon.prepare_upgrade`, with `terminals` and `chats` checkpoint counts.
Success means the checkpoint was persisted and shutdown requested, so callers
must still wait for `daemon status` to report stopped. Prefer `cagents update`
when replacing an installed release.

A terminal is carried by handing it to its holder process, which keeps its
processes running and waits for the next daemon to adopt it. Carried terminals
are never frozen, so their jobs do not block an upgrade.
The next daemon adopts them before relaunching any other terminal. If a
terminal cannot be carried, the old daemon checkpoints it the way it
checkpoints the terminals it restarts, and one whose running job a restart
would lose ends with the old daemon. If a terminal cannot be adopted, the new
daemon restarts it from its safe recipe once nothing of it survives; otherwise
it is logged and not restarted beside its surviving processes. Legacy anonymous
holders expire after 15 minutes. Carrying needs the old daemon to support it, so an upgrade
from a build without it restarts every terminal.

New holders register a private endpoint before the daemon acknowledges terminal
creation. After an unexpected daemon exit, a replacement from the same installation
and boot can authenticate and adopt the original PTY and processes. Live terminals
and completed results remain available until restored and explicitly closed; there
is no timeout that silently kills a running job or discards a completed result.
Each detached holder buffers at most 1 MiB of output, then applies PTY backpressure.
This retains one small holder process per terminal until cleanup. A completed
worker also retains its final screen (at most 8 MiB) in the holder, so another
daemon crash cannot turn a completed command into a new execution. Closing its
card or removing its owning project explicitly releases that retained result.
Retained native/terminal pairs bind the terminal holder's exact process incarnation,
not only a reusable session ID. Private release receipts allow an interrupted
Close to finish after daemon restart. A terminal receipt proves its root and PTY
owner were released (active close also stops the inspected terminal family); it
makes no claim about previously disowned processes outside that family. Native
provider holders separately reap all owned provider/tool descendants before
confirming their release. While they run, native holders and chat helpers also
reap tool processes that their provider left behind and that have exited,
without signalling any process that is still running. They reap when a child
exits, read from a signalfd, rather than on a timer, so an idle helper does not
wake.
On Linux, a registered terminal holder keeps a shared 1 MiB ring of PTY
output and a baseline: the emulator's screens and up to 128 KiB of its newest
scrollback, formatted at a point in that output, plus a bounded list of the
emulator resizes and scrollback clears since. After each 512 KiB of output,
once the parser has caught up and is between escape sequences, the daemon
formats a new baseline, so the ring only has to hold the output since the last
one. It formats a copy of the emulator, because reading the screen a
full-screen program covers means leaving that program's own. A planned handover
makes the carried screen the baseline. The replacement daemon draws the
baseline and replays the ring without repeating replies or bells, then
processes the bytes the holder read while detached and resumes reading the same
PTY. The shared history lives only as long as the holder. If the daemon dies
after parsing a terminal query but before writing its reply, recovery does not
resend that reply, since the child may already have received it.

A baseline keeps what a planned handover carries; images drawn with an image
protocol are not kept. While a long escape sequence such as an image is
arriving, no baseline is taken, and none is kept of screens that take more than
1 MiB to draw; once 1 MiB of output has gone by since the last one, the history
cannot be replayed until the next. The pane then marks the missing output after
reattachment. The same fallback covers an interrupted PTY read and holders
without shared history. The UI also warns once for that
pane and requests a redraw from foreground programs. The redraw temporarily toggles one pixel-size
bit and restores the exact rows, columns, and pixel dimensions.

The rest of this section concerns the sessions that are restarted.

An identified agent with no exact resume identity is relaunched into its
provider's resume picker by default (`claude --resume`, `codex resume` or
`omp --resume` with its original options), or as a fresh conversation when its
provider reports it had none yet: the checkpoint records the choice and its
pane says **Relaunched after upgrade**. Turning off **Update even if an
agent has to be reopened by hand** in Settings → About (`relaunch_agents_on_upgrade = false` in `settings.toml`) makes the
upgrade refuse instead and list every blocker. `daemon prepare-upgrade` reads
that setting unless `--relaunch-agents` or `--no-relaunch-agents` chooses for
one invocation; a settings file it cannot read is an error rather than the
default. Unrelated shell jobs always block the upgrade. The installer passes
`--relaunch-agents` only to an installed CLI that can record the acceptance;
without either option it leaves the choice to the installed CLI.

### What is restored

Carried terminals keep their processes, so they lose nothing. For everything
else, the replacement daemon restores supported shell launches and the same
provider-backed agent conversations, including native chats, only after proving
that the previous writers are gone. These are **new processes and PTYs**: shell
memory, foreground jobs, and arbitrary commands are not preserved. Unknown
conversation identity, unsupported command recipes, and surviving or ambiguous
owners block recovery; the durable checkpoint stays available instead of
inventing a fresh conversation or replaying commands. Keep the matching
provider session storage.

Process arguments or environment can be empty during `exec`, so recovery
requires inspectable evidence before restarting sessions. An intentionally empty
environment is accepted only when Linux exposes its initialized zero-length
address range; missing or redacted ranges cannot authorize a duplicate writer.

Daemon startup waiting scales with the checkpoint inventory, including a
provider-confirmation allowance for each native chat. A missing listening socket
does not mean shutdown is complete while the daemon still holds its inventory
lease.

### While the daemon is away

A daemon that is replaced is back within a moment, so whoever loses it asks
again for up to 15 seconds instead of failing: a command, an agent's tool call,
a terminal's hook or a bridge whose connection ends, or that is told that the
daemon is stopping. One that finds no daemon waits only while another process
holds the daemon's lock or an update is under way. Otherwise none is on its way,
and a command that starts none says so at once. What only reads is simply asked
again. What changes something is sent again only where the daemon refused it
because it was stopping, or recognizes it from the first time. Otherwise the
command says that it may have been carried out. A
change that never left whole goes to the next daemon without a word, and is
reported as not done if there is none. None of them starts a daemon while
another process holds the daemon's lock.

A daemon that leaves says so on each connection, `host_shutting_down`, also in
place of the greeting on a new one. It says that first and then finishes what it
has begun, so a change it hasn't answered may still be made. While a supervisor
is about to start a daemon that ended unasked, `cagents daemon status` says so
instead of waiting for an answer, and has `restarting` in its JSON.

A window says nothing of it for 10 seconds. Its chats and terminals show what
they last knew while it attaches them again, and a message written in the
meantime goes once its chat is back. Keys typed into a terminal arrive once and
in order when it is back. Only an older daemon, which keeps no record of them,
can leave open whether those typed just before arrived: they are then reported
lost, with what followed them until the next pause. A daemon that stays away
longer is named in the window. One that the window knew to be stopping is named
at once, and one that nobody is bringing back, as after `cagents daemon stop`,
after 2 seconds. A daemon that goes away again within a minute has only what is
left of the 10 seconds. One on another device is named at once.

### When the daemon stops without an upgrade

On Linux, a daemon that crashes or is killed is started again at once. Once it
serves, it starts a small supervisor process, `cagents-keeper`, and hands it
copies of its listening socket and its lease. They outlast the daemon, so
clients that connect meanwhile wait for the next daemon instead of being
refused, and no other daemon can take the place. The supervisor starts the same
program again, waiting longer each time daemons in a row end within a minute of
their start, up to a minute, or five seconds once a client waits. From the third
in a row, the next daemon says so in its answer to `status`. The supervisor gives
up after three in a row that ended before their start was finished, though they
may have answered clients by then, and whoever starts the next daemon then learns
why it fails. Between two daemons the
lease names the supervisor, so `SIGTERM` to the process it names and `cagents
daemon stop-for-rebuild` then stop the supervisor instead, and none comes back.
`cagents daemon stop` asks a daemon that serves, so it works again with the next
one. If the supervisor ends while a daemon serves, the daemon starts another.

The supervisor also puts another version in the place of a running daemon, when
a client sends it the `update` question with that version's folder. It starts
the new version beside the old one, which goes on serving until the new one is
ready, then answers the requests it has in hand, lets go and ends. If the
supervisor ends meanwhile, the new one goes on by itself. Before the new one
says that it is ready, it asks for at most two seconds whether its release was
taken back since it was offered. If so, the old one goes on, and
`update_failed` says why; without an answer the update goes on. The new one is
on trial for a minute: everything the old one had in hand has to go on, and every
window that still runs has to connect again. Only then does the installation
select it. If it ends, or something doesn't go on, the supervisor starts the old
version again, and `status` says why in `update_failed`. If the old version can't
go on either, the new one does after all, and `status` says so in `trouble`. With
a store that only the new one can use, the installation selects it once it has
run for a minute. If the old one just ended three times during its start, the
next ordinary start tries it again.

While an installation or another update is at work, no daemon takes another's
place. `update` then answers that it can be asked again, and an update that was
already preparing is dropped: the old daemon goes on, `updating` and
`update_failed` are both empty, and nothing is held against that version.

A daemon that is meant to stop says so to its supervisor first: from the signal
handler on `SIGTERM`, `SIGINT` and `SIGHUP`, before an update takes over, and
when a client asks it to stop. The supervisor then lets go of the lease and the
socket and ends. `CAGENTS_DAEMON_SUPERVISOR=off` starts a daemon without a
supervisor, for a test that kills it and looks at what is left.

A daemon that crashes or is killed first restores authenticated same-boot
holders as described above. After a reboot, or for older sessions without a
surviving holder, the application recovers each terminal card from its saved
record instead. The daemon keeps that record current for every terminal,
including ones not on screen, by observing the foreground agent periodically.
A reboot during an update is no different. No agent can have survived it, so
the daemon replays nothing: it keeps the update's checkpoint in
`daemon-upgrade/` as `daemon-upgrade.abandoned.json`, or as
`daemon-upgrade.abandoned.ID.json` beside an earlier one, and starts. It then
saves the conversation IDs and terminal resume hints that only the checkpoint
recorded to the cards still showing those exact sessions. Archives are read
newest first, by the time saved in them, and one from a version that recorded no
time comes last. `daemon-upgrade.set-aside.json` lists each update that a reboot
ended or a person abandoned until all of that is saved and reported, so a start
that ends in between leaves the rest to the next. `cagents daemon status` names
each chat whose ID could not be saved, until the next daemon start.

The checkpoint of an update that had finished is archived the same way, but not
listed, as cards have moved on since. The recovery record beside it shows that.

The daemon does this only when its claim on the saved data shows that this
computer ran the boot that saved the checkpoint. If the claim shows another
computer, that one could still be updating, so the daemon refuses to start
unless the update is recorded as finished. A Linux computer whose hostname
changed counts as another one. If nothing recorded the computer, because a
version that doesn't record it had the data last or an unreadable claim was
moved aside, restore decides from the checkpoint alone, as it does without a
reboot. The daemon refuses to start before that only if a checkpoint ready to
restore carries a terminal that the reboot ended and restore may not start
again, as the update could be another computer's.

Opening cagents then says that an update was interrupted. If another computer
uses the same data folder, close cagents there first, as it may still be
updating. **Open cagents** first looks for agent programs that were left
running in chats, and names any it finds instead of starting. Then it sets the
update aside and starts, and the daemon saves the conversation IDs as described
above. It sets aside only the update it told you about: if that has changed
since, starting cagents says what it finds. Terminals that were running need to
be started again. Agents that were cut off [go on by
themselves](agent-execution.md#results-and-retries), but not one whose chat you
have written in, and none after an update from 0.2.19: that version didn't
record whether someone had asked an agent to stop. Continue those yourself.
Other chats reopen by
themselves only if **Reopen chats and agents** is on
([`resume_sessions_after_reboot`](configuration.md)). You find your chats under
**Resume chat** in the new tab (+) menu.

Setting an update aside changes nothing while a daemon serves the data, also
from another runtime directory or on another computer, while an update on this
computer is running, or if the ownership record of the data can't be read. That
refusal names the file, and says when it is safe to move it. What a crash or a
restart of the computer leaves behind doesn't refuse. Between two daemons of an
update on another computer, nothing here shows that update: close cagents there
first.

Without a window, the refusal names the command that does this,
`cagents daemon abandon-upgrade --yes`. It checks what the button checks. As for
the button, agent programs on another computer can't be seen, so run it only
when no other computer that uses the data folder is running or updating cagents.

Cleanup reads the archives too, for the sessions they name. One that this
version can't decode is skipped with a warning, once per daemon. While it is
there, cleanup removes no ended conversation's receipts or ownership records,
as it may name any of them. Nor does it remove any update's capture, as the
archive may be of that update; checkpoints of finished updates still expire. An
archive that can't be listed or read stops that pass, which tries again later.

The daemon also stops itself rather than stay wedged. Everything it hosts
serializes on one internal lock; if a single hold keeps another thread waiting
for two minutes, the daemon aborts immediately, leaving
a core dump (`coredumpctl info cagentsd`) that names the thread holding it. The
application then starts a replacement, which recovers as described here. Native
conversations go on through this under their [helpers](#native-provider-continuity).
Only a Codex one without durable continuity loses its running turn and resumes
from disk. A
thread that tries to take that lock twice panics on its own instead, which is
recorded as a payload-free typed panic in [private diagnostics](diagnostics.md)
and ends that thread's work rather than the daemon's. Raw tracing and backtraces
require an explicit local debug capture.

| Saved record | Recovery |
|--------------|----------|
| An exact agent conversation | Resumes that conversation |
| An agent recognised without an exact conversation (for example mid-`/clear`) | Opens the provider's resume picker in the same directory with the original options |
| A plain login shell | Starts a new shell |
| Any other command | Waits for **Try again**; it is never replayed automatically |

Private production evidence is available through `cagents diagnostics`; it records
closed lifecycle and failure categories without terminal commands or working
directories. Detailed checkpoint and card-recovery tracing requires explicit
local debug capture; see [private diagnostics](diagnostics.md).

### Trying a version on what is saved

Whether another version can use what is saved here, and whether the one that
runs could go on after it, is found out on copies before an update is offered:

1. The new version's `cagentsd --try-out DIR` copies the databases, opens the
   copies as a start would, and reads what a start and the windows read. It also
   saves a copy of the accounts. Then a daemon of that version starts on the
   copies, twice, and has to serve a window each time. The daemon that runs goes
   on; its files are only read.
2. The installed version's `cagentsd --try-out DIR --back` then opens what the
   new one left there, reads it, tries its own changes on further copies of it,
   and starts on it in the same way.

A daemon on the copies is `cagentsd --start-in DIR`. The copies name helpers,
schedules, mail and computers that are real, so it takes no notice of them: what
would act on them isn't built there. It is killed as soon as it has served. If
the path of its socket would be too long, it isn't started, which counts against
no version.

Three databases in the data directory aren't tried:
`pull-request-memory.sqlite3`, `update-resume.sqlite3`, and the
`permission-review.sqlite3` that versions before 0.2.13 left.

`DIR` must be empty, private to it from then on, on a disk with several times
the room the databases take, and apart from the data directory. It holds:

| Path | What |
|------|------|
| `DIR/data` | The copies, laid out as in the data directory, and `accounts.toml` from the settings as the version that tried it last saves it. That file is missing if the new version can't read the accounts |
| `DIR/run` | The runtime directory of a daemon on the copies |
| `DIR/try-out.json` | Empty until the new version has tried the copies to the end; then its version, the databases it copied (`stores`), those of them it can't open (`unopened`), and the rows its lists leave out because it can't read them, by table and id (`left_out`) |

`--back` needs that file complete and every database it lists. It refuses a new
version that can't open a database or read a row which the installed one can,
and one that leaves either so that the installed one no longer can. What the
installed version can't read, open or change anyway is no reason, so in doubt
`--back` looks at a fresh copy of the original. The new version can't tell, so
it only notes what it can't use itself. The workspace store is the exception:
nothing starts without it, so both refuse if they can't open it.

Later versions may add fields to the file, which older ones ignore, but never
change or drop one. A file without `unopened` says that all were opened.

Neither deletes the copies: whoever asked deletes `DIR`, also when no answer
came. They keep the standard input open while they wait, since both end at once
when it closes. Neither changes anything outside `DIR`, though reading a
database that nobody has open can leave an empty `-wal` and a `-shm` file beside
it. Each prints one line of JSON within three minutes, and exits with 0 if it
can and with 1 if it can't:

```json
{"ok":true,"store":{"before":73,"after":73}}
{"ok":false,"reason":"cagents 0.2.21 can't open candidates, which cagents 0.2.20 can.","passing":false}
```

`passing` says that the version isn't at fault, as with a full or failing disk
or a `DIR` that isn't empty, so that it is worth trying again soon. `store` is
the shared workspace store's number before and after. An installed version can
take a store back only if the number stayed. A damaged database counts against
no version. Each copy is checked for damage before it is opened: a damaged one
is left out, and if it is the workspace store, the answer is a passing no. No
answer, log or file here holds what a person saved, other than the copies.

### Failure and rollback

If publication fails after checkpointing, the installer restores the previous
version and starts its daemon against the durable handoff. A replacement startup
failure rolls back only when its status proves it stopped; if startup state is
ambiguous, the installer keeps the new installation and recovery state rather
than risk a second writer. Inspect `cagents daemon status` before retrying.

A replacement daemon that started may already have converted the shared
workspace store (`workspace-model.sqlite3`) to a newer schema, which the
previous daemon refuses to open. Once the previous daemon has stopped and
before the replacement starts, the installer records the store's schema with
the replacement's `cagents daemon store-schema`; that is the schema the
previous daemon reads. A rollback then runs the replacement's
`cagents daemon downgrade-store <schema>` (schema 22 for a store the
replacement created), which converts the store back in one transaction,
keeping every view, pane, retired id and applied pane change. Both commands
run the matched `cagentsd --stored-schema` or `--downgrade-store`, and both
refuse while a daemon runs.

`daemon downgrade-store` also protects captured chat pages from older daemons
that prune history for closed conversations. It saves the pages before
converting the store. A newer daemon restores them on startup so a closed
conversation can still show its captured history after you upgrade again.

It also restores this boot's native close receipts in the flat format older
daemons use to verify an exact predecessor before resuming its saved pane.

The installer only asks through the replacement's command line, and only when
its `--help` shows these commands. It never gives a daemon an option it may
not know: released daemons through v0.1.3 ignore their arguments and would start
serving. A replacement without the commands predates every store downgrade a
release ships, so the installer neither records the schema nor converts
anything back.

Returning to an older release on purpose is not a rollback: its daemon cannot
open a store a newer release converted, and runs without the shared model
until the newer release is back. To keep the store, close the windows, stop
the daemon with `cagents daemon stop`, and run the newer release's `cagents
--no-start daemon downgrade-store SCHEMA` with the schema the older release
reads (22 for releases before the conversion). Then serve the older release:
if it is still installed, as the version before the last update is, run the
newer release's installer with `--select VERSION --stage-only`; otherwise
install it. If the schema cannot be read, the installation is not changed; if the
conversion fails, the installer keeps the new installation, which reads the
store, rather than restore a daemon that cannot.

Before returning to 0.2.26 or an earlier release, send or clear what is unsent
in OpenCode and Mistral Vibe chats, and close their drafts. Those releases don't
know these agents, and a window that kept such a draft opens there without its
chats and channels until you update again.

Before returning to 0.2.19 from a later release, send or copy any unsent text
you want to keep. 0.2.19 opens the same windows, but erases text it has no
place for:

- Unsent text of closed chats, except the 32 most recent in each window.
- Unsent text in the box beneath a pull request's description, once you open
  that pull request again.
- Unsent text in an extra window of another computer that has been closed for
  an hour, the next time a window opens.

Updating again doesn't bring it back. A Claude, OMP or Antigravity chat that
was recently sent a message in the middle of a turn may also refuse to reopen
in the older release, with an error naming `Steer`. The conversation is still
saved: it opens after a restart of the computer, or after updating again.

Neither 0.2.19, which reads schema 65, nor 0.2.22, which needs no conversion,
knows what 0.2.23 added to bots and pull requests:

- A bot started from outside or by a command doesn't run, and isn't listed. Once
  you update again it is back with its settings, and on if it was on, unless its
  project was closed meanwhile. A run of it that hadn't started when you went
  back to 0.2.19 doesn't start later. After 30 days on 0.2.19, the history of its
  runs is deleted.
- 0.2.22 can't close a project that such a bot belongs to. While such a bot has
  a run under way, 0.2.22 can't remove any worktree either. Let its runs end,
  then remove the bot or move it to another project, before you go back.
- A bot on a schedule runs on that schedule alone. Once it runs on 0.2.19, or
  you change it there, it is no longer pinned. If you edit more than its name
  there, or turn it on or off, it also forgets its other triggers and that it
  belongs to no project. 0.2.22 keeps all of these.
- Both turn off a scheduled bot of no project when it comes due. Turn it on
  again once you update.
- Both forget comments on a pull request that weren't sent. Copy those you want
  to keep.

Releases that don't offer `automation.images.v1`, 0.2.27 among them, don't know that a
bot's instructions can have images. Its runs there get the text alone, which still says
`[Image 1]`. The images stay with the bot through what those releases save of it, edits
included, and later releases give them to its runs again. Their window and `cagents`
can't approve a request with images in its instructions, and refuse an exported file
that has them. Their background service can: a request made by a later release and
approved there becomes a bot without its images.

Releases before this one start a bot by its first trigger, and from 0.2.23 on also by
its other schedules, commands and outside triggers. If its first trigger is one of
those, its other triggers for permission requests, merges and the steward queue start
nothing until you update again; they aren't lost, unless you change the bot's
settings on 0.2.19.

A retained native conversation that its provider refuses to reattach, for
example because Codex no longer finds the thread's rollout in its account
storage, does not fail the restore. The replacement daemon still starts and
adopts every carried terminal and other session; nothing is started or resent
for that conversation, including a paired terminal view the checkpoint would
otherwise relaunch, and its provider holder keeps running. The exact checkpoint
entries and the provider's reason are recorded in
`daemon-upgrade/daemon-upgrade.unattached.json`, `cagents daemon start` and
`cagents daemon status` warn about each such conversation (JSON output carries
them under `upgrade_attention`), and while its holder remains its card shows
the reason when reopened. Each later daemon start tries again to reattach the
retained holder; the record is cleared once the conversation is reattached or
explicitly closed, or at the next daemon start after its holder is gone (for
example after a reboot), when only the log names it for manual recovery from
provider storage. A carried terminal that ended before its new daemon adopted
it, because the computer restarted or because its holder and its program are
both recorded as gone, is not run again: startup goes on without it, archives
the checkpoint as `daemon-upgrade.lost-terminal.<id>.json`, and its card
recovers from its saved record. Conversation IDs that only that archive holds
are saved from it, as from an abandoned update's. Failures that concern the
checkpoint itself still stop startup and keep it replayable.

A process that can't be read, as when the daemon is out of file descriptors,
doesn't count as gone. If another user's process now has a dead holder's ID, the
holder counts as gone, since a holder never changes user. The program it ran may
have, as `sudo` does. So if another user's process has that program's ID and
macOS, or Linux with `/proc` mounted `hidepid=1`, won't describe it, the
terminal is treated as possibly running until that process exits.

Within the boot that saved it, an interrupted checkpoint is never blindly
replayed or skipped. Opening cagents then says
that an update was interrupted, and its **Open cagents** button starts without
the checkpoint. You then find your chats under **Resume chat** in the new tab
(+) menu. The button first looks for agent programs the stopped daemon
left running in chats, and names any it finds instead of starting. It doesn't
look for agents in terminals, or for programs that the next daemon takes over.

`cagents daemon abandon-upgrade --yes` does the same from a terminal: it
archives the retained checkpoint without resuming any process. It requires a
stopped daemon and leaves every earlier archive in place. Like the button, it
first looks for agent programs still running in chats, names any it finds and
changes nothing; `--yes` doesn't answer for those. Stop them and run it again.
An agent program whose environment can't be read could be one of them, also
after a restart of the computer. If you are sure that no agent is still working
in any of your chats, add `--ignore-running-agents`. It goes on regardless, and
opening the chat of an agent that is still at work then puts two agents in one
chat. No agent carries on by itself in a chat whose old program still runs. One
that was cut off tries a few times in the first minutes; if the old program
still runs after that, it says that it couldn't go on, and waits for you to
resume it. The command runs in the version it is called from, so a refusal gives
its path if `cagents` in a terminal is another version. A provider may have
named a conversation's thread only after its pane was saved, leaving the
checkpoint as the only record of that ID; the command lists those
conversations, and the next daemon start saves each ID to the agent and pane
still showing that exact chat, also if starts that failed had restarted it. A
chat that another conversation was started in keeps that one. `cagents daemon
status` names each chat whose ID could not be saved, until the next daemon
start. Reopen those conversations with **Resume chat** in the new tab (+) menu,
which lists saved conversations by title and folder; do not delete checkpoint
evidence just to get past an ownership error.

### Legacy installations

Installations whose CLI lacks `daemon prepare-upgrade` cannot perform this
handoff, and `--restart-daemon` refuses without changing the active
installation or stopping sessions. For the one-time bootstrap, finish those
sessions or explicitly terminate only disposable ones with the installed CLI,
wait for its daemon to exit, then install the new release normally. This
bootstrap does **not** preserve legacy PTYs or manufacture conversation
recovery.

Closed windows keep their recovery lineage across successive full upgrades;
they do not need to be opened for every release.

## Native provider continuity

What a chat's provider does doesn't depend on the daemon. Claude, Antigravity,
Muse and Oh My Pi each run under a [helper](#helpers-of-other-versions) that
also holds the turn, its approvals and the messages waiting in it. Codex keeps
those in its own server.

A newly owned native Codex server runs under a small dedicated holder. Once
durable continuity is confirmed for it, as described below, the holder remains
alive when its daemon connection disappears; a holder without that confirmation
ends its server with the connection. The holder owns only the provider
process tree and bounded private control metadata; it does not run the UI,
terminal emulator, transcript store, or a second protocol actor. It never sends
a prompt or answers an approval. Explicit close terminates and reaps the entire
owned process tree, including tools that changed their process group, before
acknowledging cleanup. A private cleanup receipt records only the exact process
and daemon identities after every descendant is reaped. If the Release reply is
lost, a later close verifies that receipt; a missing socket or process alone is
never treated as proof. Explicit chat close retains the minimal authenticated
receipt for exact disk resume; other transport teardown consumes it. A paired
terminal must also acknowledge teardown before that receipt authorizes resume.
Across a kernel boot change, the old process tree is necessarily gone, so an
exact saved conversation can resume without the ephemeral runtime receipt.

A retained chat without any ownership record in this boot, such as one closed in
a window on another computer or started from another state directory, resumes
once no process of this user may still write to it. A process may when it runs
the chat's provider and names the conversation, or was given the chat's agent
authority. A provider whose environment can't be read may too, and so may one
in the chat's folder whose authority belongs to no known chat. The daemon
refuses the resume while such a process runs, while one can't be read, and
where the chat had a paired terminal. It can't see a provider on another
computer or in a container that shares the account home.

Each owned Codex server listens at `cagents-codex-<conversation>/control.sock`
under `codex/` in the daemon's runtime directory (`$XDG_RUNTIME_DIR/cagents`
for the production instance), which the system's temporary-file cleaner does
not age. Earlier releases allocated it in the daemon's `TMPDIR`, and a
runtime directory too long for a Unix socket address (some development
instances) still does. A conversation allocated there keeps that path, also
when its server is started again, because the recipe every window was issued
names it. While its server runs, the daemon refreshes the timestamps of the
entry and its private directory at startup and every six hours, so
`systemd-tmpfiles` does not remove the published symlink from a server that is
still running.

Durable continuity is enabled once the actual server confirms its exact
thread, account directory, process identity, and version. Any version will do.
There used to be a list of tested ones, and every Codex update left it behind:
a conversation on a newer Codex lost its turn, its running commands and its
approvals with the daemon, though that Codex would have kept them. A daemon
doesn't compare a holder's version with those it knows either, as a later
release may have left that holder with a Codex newer than this build.

A server that doesn't say its version can't be recognized later, so its holder
ends its process tree when the daemon crashes, is killed, or aborts itself; the
conversation then returns by resuming from disk. With explicit local debug
capture enabled, the daemon emits a foreground warning naming such a
conversation, once.

Releases up to 0.2.19 ran Antigravity, Muse and Oh My Pi in the daemon itself,
and their turns ended with it. A chat that such a daemon left behind resumes
from disk. A prompt to its agent first makes sure that the provider's own
process has ended: the one that leads its own group and carries the authority
that this chat was given. A command it left running doesn't count. It is told
apart by the session it runs in, and Antigravity's also by a variable that
Antigravity sets for them. One of Muse or Oh My Pi that leads its own group, as
`timeout` does, and has outlived its session's leader can't be told apart. It
holds the chat back until it ends too.

Codex **0.157.1**, **0.160.1**, **0.161.0**, **0.162.0**, **0.172.0**, and
**0.177.1** have passed the qualification below. Run it against the native
Codex executable of a new version; a failure is something to handle in
cagents, not a reason to leave that version out:

```sh
CAGENTS_QUALIFY_CODEX=/path/to/native/codex cargo test --locked \
    --no-default-features -p cagents-host --features qualification \
    --test codex_continuity_qualification -- --include-ignored --test-threads=1
```

Ordinary test runs leave this target out; only the `qualification` feature
builds it.

It hosts that executable in an isolated daemon, with a local stand-in for the
Responses API, and kills the daemon with `SIGKILL` during a long-running
command, during a poll of a yielded command, and while an approval is pending.
Each case passes only if the replacement daemon reattaches the same server
process and thread, the turn finishes there, the model endpoint received each
prompt once and no request it did not need, and the approval stayed unanswered
until a client answered it. A killed daemon is how a server meets connection
loss in practice, so there is no separate connection-loss case.

A replacement daemon must hold the installation's exclusive lease and match
the private holder's boot, process identities, and exact issued descriptor
lineage. Removed account storage does not invalidate the proved server's process
identity, but successful attachment still requires that server to confirm the
thread. Codex 0.157.1 can return metadata for an unloaded thread or a live turn
waiting on approval while refusing to attach because its rollout is missing,
even when no history page is requested. That failure preserves the holder
and reports unavailable history; metadata alone is not live continuity. This
exception cannot authorize a new process or recreate the removed directory.
A missing, exited, or mismatched holder refuses automatic
recipe execution. Failed local actor installation preserves the retained server
for another authenticated attempt. Paired terminal views must independently
recover their own holder before the native pair is published.

When unavailable history prevents attachment, Close still authenticates the
exact retained owner and tears it down without loading history. The card keeps
its descriptor until cleanup is confirmed. Private teardown receipts retain
hashes of issued descriptors, allowing a lost close response to be retried after
a daemon restart without interpreting a missing process as successful cleanup.

Execution consoles retain their exact daemon-issued recipe in the native
holder, independently of the provider listener. The holder acknowledges pair
changes before they become visible. Adoption advances the retained execution
capability and agent descriptor together; uncertain accepted runs remain
interrupted and are never resent. A scheduler's held working-directory file
descriptor reaches the provider launch through the holder. After recovery,
read-only attachment and cancellation remain available if that path changed,
while new work and approvals still require the saved directory identity.

### Helpers of other versions

The provider of a Claude, Antigravity, Muse or Oh My Pi chat runs under a helper
process, `cagents-native --cagents-native-actor`, which holds the turn, its
approvals and the outcomes the daemon hasn't stored yet. The helper outlives the
daemon, and an update doesn't replace it: it keeps the version it started with
until its chat closes or is put to rest. Any daemon can therefore meet a helper
of any other version, older or, after going back to an earlier release, newer.
The same goes for a terminal's holder and a Codex server's.

If you change what a helper answers or is asked:

- Leave the protocol numbers alone: 2 for chat helpers, 3 for Codex holders and
  5 for terminal holders. A daemon refuses a number it doesn't know, and with
  it everything running behind it.
- A terminal whose `HISTORY_VERSION` differs is still taken over, and a planned
  handover keeps its screen and scrollback. After a daemon crash its output
  can't be replayed: the pane marks it as missing and asks the program to
  redraw.
- Add a new method, or an optional field whose absence means what helpers did
  before. Ask for it only when the helper names the capability. A helper refuses
  a request it can't read instead of doing part of it.
- A new word in an existing answer, such as another kind of item, state or
  request, costs an older daemon only the part that says it. `reading.rs` in
  `retained_actor` leaves that part out or shows that something is there; read
  new kinds of answers through it too.
- Who a helper is and what it owns has no such leeway. Those fields are
  compared exactly, and a new `NativeContinuity` value makes earlier versions
  treat the chat as one they can't keep.

The answers of released helpers are kept in `released/VERSION.json` beside
`reading.rs`, and `every_released_helper_is_read_whole` reads each of them. Add
a release that changed them, from a shell outside cagents:

```sh
scripts/record-helper-answers BIN_DIR OUTPUT.json
```

`BIN_DIR` holds that release's `cagents` and `cagentsd`. Name the file in
`RELEASED` in `reading_tests.rs`. When the test fails, the code has stopped
reading a helper that people still have running; recording it again would only
hide that.

### Switching between terminal and chat

The handoff keeps the source process's provider account, environment, and trust
store paths. If credentials or provider settings cannot be transferred safely,
the switch refuses before stopping the terminal; it never substitutes the
daemon's account. GUI-only credentials and authenticated proxy settings travel
through an execution-only channel, not the saved session descriptor, and stay
in daemon memory when you switch to the terminal and back. A full daemon upgrade
refuses before shutdown if its recovery path cannot reproduce the same
execution environment; it never serializes credentials into the upgrade
checkpoint or silently chooses another account. A completed stop-and-resume
handoff keeps a lightweight replay receipt until the terminal replacement is
durably saved, including across restarts; unresolved handoffs block a full
upgrade.

## Recovering after a daemon change

When the daemon incarnation changes, cagents authenticates the replacement and
checks for surviving owners before recovering safe shell or exact agent
launches. Unknown or orphaned processes block recovery rather than risk
duplicate writers. **Try again** explicitly authorizes saved launch recipes that
cannot be replayed automatically. Transcripts remain available; recovery starts
or adopts a proven replacement, not the old terminal process. Activity evidence
never authorizes conversation recovery.

### Git locks left by a crash

A computer that loses power while Git writes leaves Git's lock file behind, such
as `.git/index.lock`, `.git/config.lock`, `.git/packed-refs.lock` or an empty
`.git/objects/maintenance.lock`, and Git then refuses to commit, fetch or push
with "File exists", or skips automatic maintenance for good. On Linux, the
daemon removes such a lock when it first reads a project, if the lock was made
before the computer last started, is on a local disk, no running process may
hold it, and it is still the same file right before removal; if a process may
hold it, the daemon looks again later. If the clock is set while the daemon
runs, it goes by the earliest start it has reckoned. The daemon's log names each
one. Before it removes an empty `.git/objects/maintenance.lock`, the daemon
packs the whole repository in the background without pruning unreachable commits
(`git repack -a -d -l -k`). Git's maintenance then keeps commits held only by a
lost branch for at least two more weeks instead of deleting them at once. Git
before 2.50 can report success and still leave such objects loose, so the daemon
checks that none older than the packing is, packs once more if one is, and keeps
the lock if that didn't help, as where every pack has a `.keep` file. Packing
writes a second copy of the repository's objects for a while: where the disk
hasn't the room for it and 1 GiB more, the lock stays and the log says why. A
repack that fails or is cut short leaves the lock too, and the daemon deletes
what it had written unless another process may be using it. A repository that
borrows objects from another (`.git/objects/info/alternates`, as after `git
clone --shared`) is never packed and keeps its lock, as packing could delete the
last copy of an object once the other repository prunes. The lock also stays if
the clock was set by more than a day during the packing, as what was packed
could then look old enough to delete. After a failure the daemon tries again
when it next starts, or while it runs once its clock shows a day later. If other
computers use the repository over the network, one of them may still hold a lock
that the daemon removes. The file that was being written keeps its last whole
contents. cagents leaves any other lock alone; when Git fails on a lock that is
hours old, its error names the file, its age and what to check before deleting
it.

## Debian packages

APT leaves the running daemon and windows as they are. The first window opened
afterwards, or the first `cagents` command that talks to the daemon, finds that a
newer version took the place of their programs. A process of its own then has the
windows save themselves and close, kills the daemon, starts the new one and opens
the windows again. Terminals and chats go on as in an update from the app. If a
window can't close, as with an unsaved file in it, nothing changes and cagents says
why. A command that an agent runs never does this.

There is no way back to the earlier version by itself, since APT has removed it. If
the new daemon doesn't start, cagents says where it keeps a copy of what the earlier
one had saved. Whatever stopped it, the next window or command goes on from there.
A daemon older than 0.2.19, or newer than the package, is left running.

APT removes the package only once no daemon runs from it. Stop it first with
`cagents daemon stop`.

The upgrade policies are covered by repeatable checks described in
[Development](development.md#installer-and-package-checks).

## Development instance

Cargo debug builds, and builds with the explicit `development` feature, use a
separate daemon, session store, application lease, and runtime namespace
(`cagents-development` in place of `cagents`). The development daemon shows a
badged tray item with its own name, so it can run beside the installed
production application. It does not register an autostart entry. Release builds
without that feature are production builds.

Manual sidebar order is stored by the selected device daemon and shared across windows, including a device window viewing that daemon. Drag a project by its grip, or use the project menu's **Move project up** and **Move project down**, to arrange projects; a project opened since is listed after the arranged ones, by path, and `cagents project list` answers in the same order. A window that arranged its projects before the order was shared (wire protocol 211) carries its order over the first time it connects, unless another window has arranged them already. Drag worktree or channel titles within a project to arrange them; once you have, its menu's **Reset this project's order** brings back the automatic order. Missing worktree paths retain their position if they reappear. The registry bounds each retained order at 4096 entries; resetting also discards obsolete paths. Navigation changes require a matched CLI, UI and daemon (wire protocol 56).

### Merged worktree notices

Settings → Notifications → **Tell me when a merged worktree still has my files** is disabled by default. When enabled, sidebar PR refreshes look for GitHub worktrees whose exact branch and current commit were merged, one at a time, and show a notice naming what deleting each would discard, such as uncommitted changes or an ignored `.env`. The notice keeps the worktree, its catalog entry and its branch: an inventory cannot exclude files another program writes later, so a worktree goes only by a confirmed **Delete worktree**, by `cagents work rm`, or once a person has turned on [Delete finished worktrees](user-guide.md#delete-finished-worktrees-by-themselves). Each one that goes by that setting is first written, with its path, branch and last commit, in `${XDG_STATE_HOME:-$HOME/.local/state}/cagents/deleted-worktrees.log`, and stays if that fails. The daemon refuses automatic-removal requests from older clients. See [Merged worktree notices and ignored files](configuration.md#merged-worktree-notices-and-ignored-files).

Directory protection covers both the pathname and a held directory identity. Moving an open checkout with `git worktree move` preserves its protection, and replacing its old pathname does not bypass the original path lease.

Use matched CLI, UI, daemon, and ceditor builds when enabling this option (wire protocol 66).

### Direct daemon admission

A direct `cagentsd` start holds the existing update launch fence before it
takes mutable daemon ownership, so no update runs and no window opens until its
listener is ready. No open window keeps it from starting: compatible windows
reconnect, and a window that speaks another protocol is told so when it
connects.

A daemon that takes the fence itself declares it as an admission until its
listener is ready, and so does a worktree removal that briefly checks the
running windows. A window opened meanwhile waits for that admission instead of
reporting an update, then opens normally. If the wait passes two seconds it
shows a **Starting cagents** notice, which closes when the workspace opens;
launches that wait together share one notice. A
daemon that dies during admission releases the waiting window at once, and
that window starts a daemon itself. The wait is bounded by the daemon's own
startup allowance plus ten seconds; past that, the window reports that the
daemon is still starting and offers **Try again**. An exclusive holder without the
declaration is treated as an update: the reviewed update coordinator, an
installer's inherited guard, a daemon admitted under one of those, and builds
that predate the declaration. An update that takes the fence while a window
is waiting therefore still opens the update progress window. A standalone
editor does not wait: while a daemon is starting it opens without its folders
and says they cannot be opened safely yet.

Public staged-owner routing and explicit reviewed update handoffs keep their
own checks of the open windows; admission does not stop windows or hosted
terminals.

## Explicit daemon endpoints

Resolve the device at the start of an operation and pass its
`DeviceEndpoint` into the worker. The status-bar stats subscription gets its
endpoint from `device::registry().primary()`. Every reconnect uses that same
endpoint's `existing_socket_path()` so the watch can wait for the daemon
without starting it. As channels gain device assignments, resolve the channel's
device at the same boundary and carry that endpoint through each request.
