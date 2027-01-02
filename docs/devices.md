# Device windows

A cagents window can connect to a daemon on another computer while the window
runs on your desktop. Terminals, native chats, account probes, and the
**Device files** tools execute on the selected device. Each device has its own
saved windows; opening another device does not move or stop the existing jobs.

Install cagents on your desktop. Connecting to a device without cagents, or
with a version this one can't work with, offers to install or update it there
(see [Updating a device](#updating-a-device)). The remote machine does not need a
display. Set up ordinary SSH access first:

```console
ssh build-host hostname
```

SSH host aliases, ProxyCommand, Tailscale, keys, host verification, and agent
configuration remain under your SSH configuration. cagents uses noninteractive
SSH (`BatchMode=yes`); authenticate and accept the verified host key with SSH
before opening a device window. It does not expose a TCP daemon listener or copy
provider credential files to your desktop.

Use the current-device control at the bottom right of the status bar. Its menu
lists **This computer** and your saved devices, with a check beside the one this
window works on. Choose **Connect to a device** below the list to
enter its SSH address, which is `user@host` or a host alias from your SSH
configuration, and a name to list it by. **Location of cagents on that device**
stays `~/.local/bin/cagents`, where the installer links it, unless it was
installed somewhere else. Then choose **Connect**. When SSH would have asked
for a password or about a host key, the error names which and the command to
run in a terminal.
The profiles are stored in `devices.json` beside `settings.toml` in the desktop's cagents configuration
directory (`~/.config/cagents/devices.json` on Linux; the development instance uses
its own configuration directory):

```json
{
  "devices": [
    {
      "name": "build-host",
      "host": "build-host",
      "executable": "~/.local/bin/cagents"
    }
  ]
}
```

`executable` defaults to `cagents` and names the remote CLI, not a shell script
body. It is quoted as one executable name; a leading `~/` is the device user's
home, read by the device's shell. Device names contain 1–16 letters,
digits, hyphens, or underscores. `local` is reserved for this computer. A saved
name keeps its connection: saving the same name with another host or executable
is refused. The file holds at most 64 devices and 64 KiB, and a save that would
exceed either is refused. Windows saving at the same time each keep their device.

Once a device has connected, its ID is saved with its profile as `device_id`, and
also in `device-bindings.json` in the same directory, so that another computer
answering at the same address is refused. When the two files give a device
different IDs, as after editing or syncing only one of them, that device is
refused until they agree. It stays in the list, your other devices work as
before, and cagents changes neither ID. Give the device the same ID in both
files, or remove its name from both and connect to it again as a new device.

A mistake in one device's entry costs only that device: a missing or unusable
`host`, `executable` or `device_id`, or an ID in `device-bindings.json` that
isn't one or is there twice. The device stays in the list and is refused with
what is wrong and which file to correct, and `cagents device list` shows the
same. Saving other devices keeps what you typed. When the mistake can't be put
down to one device, none can be used until it is corrected: a file that can't be
read, a name in either file that can't be used, a device without a name, or two
devices with the same name in `devices.json`. The message says where it is.

A profile can also have a `carrier`, whose `kind` says what the connection runs
over. Without one, or with `{"kind": "ssh"}`, it is SSH to `host`. SSH is the only
kind this version connects with: a profile a newer version saved for another kind
stays in the file and the list, and connecting to it asks you to update cagents
rather than trying SSH.

```console
cagents ui
cagents --device build-host ui
cagents --device build-host ui --window work
cagents --device build-host daemon status
cagents --device build-host terminal list
cagents --device build-host terminal spawn --cwd /home/user/projects/example
```

`daemon status` and `daemon stop` never start the device's daemon; status
reports a stopped one as stopped. Other commands start it unless you pass
`--no-start`. One that is being replaced is [waited for](daemon.md#while-the-daemon-is-away)
either way.

Choosing a device from the status-bar menu switches the current client after the
new connection is ready; the control says **Switching to NAME…** meanwhile. Its
hosted jobs continue. Each device row also has an open-in-a-new-window button for
keeping local and remote clients open together.

Beside the control, the status bar shows the window's device's processor,
memory and disk use, each as a ring and a percentage, read on that device by
its daemon. A figure is grey until it is high: amber at 80% and red at 90%,
where the disk reads **Disk 92% full**. In a window narrower than 1200 pixels
the bar shows only the high ones; the device menu then shows
all three.
Processor use is
smoothed over a few seconds, and disk use is the file system holding the
device user's home directory. Hover for cores and load average, memory and swap
in gigabytes, and disk use of its capacity. A device that isn't reporting shows
empty rings and a dash. The daemon reads these only while a window is
watching, every two seconds, and sends a reading only when a shown figure
changes. A window stops watching while its status bar is off, or while the
desktop reports the window hidden, such as when it is minimized; not every
desktop reports that. Back in view, it shows its last figures until new ones
arrive, and only then says whether the disk filled up meanwhile.
Named windows are scoped to their device; the internal `device-` namespace is reserved.

Settings such as Appearance, Editor, and Keyboard are saved on this computer.
What the device's own daemon goes by is the device's, and this window shows and
changes it there, each setting saying **Saved on DEVICE**: where new worktrees
go, when work is stale, crediting cagents, sending problems back, reopening
chats and agents, and the notice about a merged worktree that still has your
files. So are which projects the device's chats [trust](user-guide.md#trust-a-project-in-chats)
and whether that Linux computer [deletes finished worktrees](user-guide.md#delete-finished-worktrees-by-themselves) and how long it waits.
This computer's own are changed in a window that works with this computer, and
a reset here leaves both alone. If
the device can't be reached, the setting says so. Where it runs a cagents too
old to be asked, the setting says **Chosen on DEVICE**, and is changed in cagents
there or in its [`settings.toml`](configuration.md).
Under **Settings → Accounts**, provider switches and usage display are also
local preferences. Provider availability, the accounts new chats use, and sign-ins
belong to the device named in the window. **Open Accounts** shows that device's
accounts.

Files and Git work in a device window as they do on this computer: a file opens
in an editor tab, which edits text up to 8 MiB, and **Source control** commits,
pulls and pushes on the device. **Browse device files** in the device menu
browses any folder there, opens a file you press in an editor tab, and runs Git
status, unstaged/staged diff, stage, unstage, and commit. It can also list
worktrees and remove a clean one without forcing deletion.

**Open in this computer's app** copies a file of any size here, while this
computer's disk has room, and opens it in its usual app. Choose it from a file's
context menu in Device files or from an editor tab's file menu. A tab that can't
show its file, such as a large archive, has it as a button.
A file opened in this computer's app, whether text, an image, a document or
anything larger, saves back to the device over the version it was opened from; a
file changed there meanwhile asks which version to keep. A device on an older
cagents takes back only UTF-8 text up to 512 KiB.
Edits not yet sent when a window closes are picked up by another window on that
device, open now or later. A SQLite database can't be saved back this way; your
edits stay in this computer's copy.

**New worktree** and **New worktree from this branch** open the same dialog as on
this computer. The device checks the branch, base and destination, puts the
worktree where its own `managed_worktree_directory` setting says, and runs the
[worktree setup](worktree-setup.md) it trusts. The creation runs in the device's
daemon and its journal, so it carries on when the window or the connection goes:
its row says the connection was lost, follows it again once the device answers,
and shows how it ended. A creation another window started on the device appears as
a row here too, within a minute or so of the project next being read. If the window
that started a creation closes first, the next one that sees it finish runs the
worktree setup, once. **Check out pull request** in a device window's review makes or
opens the pull request's worktree on the device the same way. A device too old for
this opens its own simpler worktree tools instead, and says to run
`cagents device update NAME`.
**Open project folder** (the sidebar's Projects **+** or the command palette;
**Open folder on NAME** in an empty window) chooses a folder on the device:
pick it, or type its path, and choose the **Open** button, which names the
folder. The project is published to the remote daemon and the window enters its
checkout, as a local open does. In the file browser, the folder button beside
the path does the same for the folder being browsed.

VS Code, VSCodium, Cursor and Zed on this computer open the device's files and
folders over SSH, from the same menus and buttons as in a local window. The
editor makes its own SSH connection to the destination cagents uses, and sets
up its own server on the device the first time. VS Code and Cursor need
their Remote - SSH extension, and VSCodium needs Open Remote - SSH.

An open file, **Changes** and **Files** follow the device: when an agent there
edits a file, the window shows it as a window on that computer would, and an
edit you have not saved stays yours to keep or give up. The window holds one
request open for everything it shows and the device's daemon answers it when
something happens, so nothing is asked over the link while nothing does. After
a lost connection it asks what changed meanwhile. The filter of a folder
project's **Files** is searched by the device's daemon, which honors the same
ignore files as on this computer, stops when you change the filter, and says
when it left something out. A device whose cagents predates this says so under
an open file, has **Changes** and **Files** read again every few seconds
instead, and has a filter search at most its first 500 folders.

If a file changes on the device while you have unsaved edits, its editor tab
offers **Reload**, **Compare** and **Keep mine**. If the replacement is
published but syncing its directory fails, the editor reports that the file was
saved with unconfirmed durability. The new content becomes the saved baseline;
the warning means crash durability could not be confirmed. File operations
refuse symlink traversal outside their chosen directory.
Git subprocesses have output bounds and time limits: 90 seconds for a push,
because its hooks or its size can take a while, and 30 seconds for most others.
A save waits only for another save of the same file, not for a commit or push.

On Linux, an SSH login without `XDG_RUNTIME_DIR` uses the existing
`/run/user/<uid>` directory when it belongs to the current user and has mode
0700. Explicit runtime values keep the normal daemon validation. A headless
host without that login runtime directory must configure an owned private
`XDG_RUNTIME_DIR` for its daemon and SSH bridge command.

On Linux, SSH runs the bridge command without your login startup files, such
as `~/.profile`, so its `PATH` can lack directories they add, such as
`~/.local/bin`. Every daemon reads your login shell once at startup,
as `ssh build-host` would start it, allowing 5 seconds for its startup files,
unless the daemon that started it already did. It then uses that shell's
`PATH`, after any directories only the `PATH` it was given names, such as a
script's own, so terminals, provider CLIs and chats on the device find
the same programs an SSH login does, in the same order, whether a device
window, the desktop or its autostart entry started the daemon. If the shell
does not answer in time, the daemon keeps the `PATH` it was given.

A phone runs `cagents daemon bridge --mobile` instead, which speaks the
stable, versioned [mobile API](mobile-api.md) rather than the daemon's
internal protocol.

A window or command carries its connections to a device over one SSH session,
and the sessions of all your windows, the background service and commands of a
cagents instance ride one OpenSSH connection per device, so only the first pays
the SSH handshake.
Its control socket is in `ssh/` in cagents' private runtime directory, which
cagents uses only while no other user can enter it. A window or the background
service (`cagentsd`) starts the shared connection when none is open, on Linux
in a systemd user scope of its own so that it outlives the process that started
it; where no such scope can be had, and for commands and processes started in a
cagents terminal or by an agent, cagents only joins a connection that is open
and otherwise connects on its own. Nothing stops the shared connection: it ends
3 minutes after its last session, or once its keepalives find the device gone.
When a session through it stops answering, or does not reach the device within
2 seconds, new sessions start a fresh shared connection using only the
remaining connect-timeout budget so a hung shared connection never makes a
command slower than a direct 15-second connect timeout, and the old one ends by
itself. Each command still proves its own session in memory (never writing a
device capability or proof to disk) and reuses its prepared daemon connection
for the command's own request. If your SSH configuration sets `ControlPath` for
the device, as `ssh -G` resolves it, and your own shared connection is open
there, new sessions go through that instead. They never start it, since closing
a window would then end your own SSH sessions over it; while it is closed they
use cagents' shared connection.
The shared connection carries as many sessions as the device's sshd allows
(`MaxSessions`, 10 by default); each window holds one or two and each command
one while it runs. A session beyond that limit is refused by the connection
and SSH connects it on its own, as before; raise `MaxSessions` on the device
to share more.

What the device sends is compressed, and both ends remember the last 16 MiB of
it, so a chat at work takes little more than what is new in it. This needs
cagents 0.2.25 or later on both computers, and about 18 MB of memory on each for
every session. With an older version at either end only SSH's own compression is
left, which looks back 32 KB.

What a connection says first travels with the request to open it on the device,
so that opening one costs no round trip of its own. This needs 0.2.26 or later
on both. It is a greeting, and while another connection to the device's
background service is open, the answer to it is known here already: the first
request then follows at once instead of a round trip later. The service is
greeted all the same, and should it say anything else, as one does that has
just been replaced, the connection ends and is made again.

A session outlasts an update of the device. Its background service is replaced
behind it, and what the window opens next reaches the new one. The device's end
of the session then becomes the installed cagents too, with its connections
open. It stays the version it was while the installed one can't take a session
over, as 0.2.19 and older can't, and works with either. Such an older end starts
no background service: where none runs, it has the window connect again, which
starts the installed one.

This covers the connection to the device itself. With `ProxyJump`, SSH
connects to the jump host in a process of its own, by your configuration for
that host, and cagents' options don't reach it: with `ControlMaster auto`
there, that connection can still become your shared one to the jump host.

When a dial finds a device unreachable over the network (the connection timed
out or was refused, no route, or a name that does not resolve), every window
and command of the instance learns it. Background reconnects then fail at once
with SSH's reason rather than dial again, for 15 seconds, then 30, then a
minute after further failures, or from 2 seconds doubling when the dial failed
at once. A connection you start yourself still dials, unless it was waiting
for a dial begun after it that found the device down. While a window or the
background service starts the shared connection, or while a device may still be
down, background probes and leading processes wait up to 16 seconds for the
dial under way to log in or record its verdict rather than dial beside it; an
explicit command that does not lead connects on its own right away so a hung
dial cannot make it wait out two connect timeouts. Otherwise commands, and
processes that do not start the shared connection, connect side by side.
A refused login or an unknown host key is not shared, since another process
may have the key or agent this one lacked. Nor is a network failure of a dial
that began before another session reached the device.

A device whose cagents predates multiplexed sessions gets a stream per
connection instead. The streams of one window or command share authenticated
SSH transports through OpenSSH connection multiplexing, so only the first pays
the SSH handshake. cagents keeps these control sockets in its private runtime
directory and sets `ControlMaster`, `ControlPath`, and `ControlPersist` itself
for those connections, over any in your SSH configuration; your own SSH sessions and
control sockets are untouched. It stops the transports when the window or
command exits, and one left behind by a crash ends a minute after its last
stream. Each transport carries eight streams, below sshd's default
`MaxSessions` of 10; a lower server limit still works, with the refused streams
connecting separately. Where SSH cannot share a connection, each stream
connects separately under your own configuration, and again never starts your
shared connection.

Closing the window doesn't stop the device's terminals and agents, but the
device itself may. A Linux computer stops an account's programs, the background
service and its terminals and agents included, soon after the account's last
sign-out: 10 seconds later, unless its `logind.conf` says otherwise. Your
connection ending counts as one when you aren't signed in there some other way,
whether you close your last window on the device or this computer goes to sleep
and the device notices that it is gone. To keep them running, turn lingering on
once for your account, in a terminal on the device:

```sh
loginctl enable-linger
```

If the device refuses, an administrator can run
`sudo loginctl enable-linger NAME` with your account's name there. Your
account's programs then go on while you're signed out, and those set to start
with it start when the computer does. `loginctl show-user "$USER" -p Linger`
says whether it is on, and `loginctl disable-linger` turns it off again.

When the connection is
lost, as when this computer sleeps or changes network, a banner says so, and
open terminals and chats reconnect by themselves once the device answers. Chats
and terminals rejoin only what still runs there; otherwise a chat
comes back with your next message, and a terminal keeps **Retry**. When this computer wakes, a window asks
the device at once whether their connection still works, and tries another
after three seconds without an answer. One that does answer is kept, with
everything under way on it. Startup failures identify the selected device and include
SSH diagnostics. When SSH itself cannot reach the device (no answer within its
15-second connect timeout, a name that does not resolve, a refused login), the
window or command says so after that one attempt, with SSH's reason. A device
still silent when the 30-second connection deadline passes, as behind a jump
host or a slow name lookup, is reported the same way. With `--json`, the
error's kind is `device_unreachable`, with the device and its host in
`details`, and SSH's reason too when a command, not a window, failed. cagents
sets no `ConnectionAttempts`, so SSH's default single attempt applies unless
your SSH configuration asks for more.
A device that SSH reached but that said nothing within those 30 seconds is
reported apart from one it could not reach: the message says whether cagents
started there and its daemon did not answer, or nothing came back after the
login, as with a shell profile or home directory that hangs. Its kind is
`device_unresponsive`, and a command's `details` add `reached`, either
`bridge_started` or `logged_in`. A window waits out that deadline before giving
up, so it shows the device's reason rather than a timeout of its own.
When the device runs another cagents version or none, the
window says which side is older and offers **Update NAME** (or **Install on
NAME**), which runs `cagents device update NAME --yes` with its progress shown
and reconnects when it finishes. A device window shows this in place of its
connection banner; a switch or new window that failed shows it in the window you
started from, one device at a time. When this computer cannot update the
device, such as one whose cagents was not installed with `install.sh`, the
banner says why instead of offering to.

A device that hears nothing from a window for two and a half minutes, as when
the window's computer went to sleep, ends that window's connections itself. The
person then no longer counts as reading there, and other windows can size its
terminals.

## Links to a device's localhost

In a device's window, a link to `http://localhost:5173`, `http://0.0.0.0:5173`
or another loopback address means the device, where the server that printed it
runs. Opening one makes that port listen on this computer too, on its loopback addresses only,
and each connection goes to the device through SSH. The same port is used where
it is free here; otherwise the link opens on another, and a notice says which.

Only opening such a link does this, for that port alone. The port stays open to
programs on this computer until the window closes. An address typed in a
browser pane, or a pane restored after a restart, still means this computer
until the link is opened again. The device's SSH server must allow forwarding
(`AllowTcpForwarding`), which it does by default.

## Starting a chat on another device

Once you have saved another device, the one named above a new chat's message is
the one its window works on. Choose another there and the chat opens in that device's window, which opens if it
isn't open yet. The message, agent, model and permission mode go with it, and
the original closes once the other window has saved it. You can keep the chat
where it is instead while it opens there; if that window already has it, it is in
both. If that window can't take the chat, the original keeps the message and says
why.

The chat opens in the project of the same name on that device. When there is
none, or several share the name, it asks for a project and can't be sent until
you choose one. A device with no project open can't take the chat: open one in
its window first. If the device doesn't have the agent, the chat uses one it
does have, with that agent's own model and permission mode, and says so.
Attached files stay on the device they were attached on, so remove them before
changing device.

**Connect to a device** in the same list saves a device, then opens the chat
on it. The first one is saved from the device menu in the status bar, or from
this list while the status bar is hidden.

### When the device's background service doesn't answer

The banner's **Restart background service** asks the device over SSH what is
running there, says how many chats and terminals would close, and restarts the
service once you confirm. If the service is too stuck to say, so does the
dialog. The device stops only the service you confirmed, never one started
since. This runs `cagents daemon restart` there, which a device with an older
cagents doesn't have; the dialog then gives the command to run on the device. While a device's
background service reopens its chats and terminals, the window says so rather
than that panes failed to reconnect.

### The device's notifications

They appear on the computer you are at, starting with the device's name; see
[Notifications from another computer](notifications.md#notifications-from-another-computer).

## Updating a device

From 0.2.20 on, a device is updated together with this computer. Every computer
gets a new release ready by itself. When you update one, it switches first, and
once the new version works there, it tells the devices linked to it, which then
switch too. A device that is off, asleep or not ready yet follows when it can. A
device you update by itself also brings along the computers that link to it.
Nothing is sent to a device for this: it fetches and checks the release on its
own. A release that isn't offered to everybody yet stays on the computer where
somebody asked for it, and an agent's update reaches only the
[devices that agents may use](#agents-on-a-device).

To keep a device on a version of its own, such as a server you share, add
`"update_together": false` to its entry in `devices.json`.

The rest of this section is for a device with an older cagents, or none. The
desktop and the device's daemon speak an internal protocol that changes
between versions, so after you update cagents on your desktop, a device is
updated to match it:

```console
cagents device update build-host
```

For an x86-64 Linux device, the command sends the desktop's installed Linux
build over SSH and checks that it arrived intact before staging it beside the
current version. The device's glibc must meet the desktop build's requirements.

For an Apple Silicon Mac, the command verifies the published macOS release
for the desktop's version and protocol. The Mac downloads the signed release
and uses its own updater, keeping its app bundle and login item. If it needs
the installer first, `--check` gives the command to run on the Mac.

Both paths use the device's update review. Terminals keep their processes.
Other work can wait until idle or require a decision. Run the command in a
terminal to review it, or pass `--yes` to accept it; active turns are then
interrupted and resumed after the update. Add `--wait-for-idle` to let them
finish first. `--check` reports what would happen
without changing the device.

An update started from a window can be cancelled while it checks, sends and
unpacks. The device keeps running its old version, and the temporary folder is
removed, or named when it can't be. A new version that was already unpacked
stays beside the old one, so the next update needn't send it. Closing the
window cancels too. Once the device takes over, or a first install starts to
unpack, the update can't be cancelled.

From the handover on, the device installs the update by itself. If the
connection is lost then, cagents looks for the device for up to two minutes and
says how the update ended. When it can't be reached, or is already being updated,
the window offers **Check again**, which only looks and starts nothing. A device
that can be reached but whose cagents is too old to say offers **Try again**. It
refuses a second update while one is running.

A device this computer can already use is updated too when it runs an older
release; a different build of the same release stays as it is. Its window
offers that update above the workspace, and works without it. If the device runs a newer protocol,
update the desktop before reconnecting. Updating needs an installed cagents on
this computer: x86-64 Linux to update a Linux device, or either that or an
Apple Silicon Mac to update an Apple Silicon Mac. A cagents already on a Linux
device must have been installed with `install.sh`. Linux on other processors
and Intel Macs can't be updated from here. A profile using the default `cagents`
command looks on the device's SSH PATH first, then tries
`~/.local/bin/cagents`. Set an explicit path to use a particular installation.

The device's `gh` reads each project's GitHub
repository and pull requests, so the sidebar shows a checkout's pull request
and checks as a local window does, and **Open or create pull request**
creates one with the device's `gh`, after publishing the branch with the
device's Git. Reviewing one reads it with the device's `gh` and Git. A device whose cagents predates this says to update it. Every
checkout's row shows its changes and its commits ahead and behind. They are
read again with the project, less often when the device takes long to read them.
Language servers are not remote services yet. Saved chats on the device are
listed and resumed as in a local window. The inspector has no **Search** there
yet, and a commit, push, pull or fetch can't be cancelled once it has started;
see [#688](https://github.com/CarsonBurke/cagents/issues/688). Accounts, native
provider sign-in, and managed account creation, linking, registration, and
removal belong to the selected device.
Codex uses device authentication so its callback need not be forwarded.
Per-pane device switching is tracked separately in [#687](https://github.com/CarsonBurke/cagents/issues/687).

Images you paste, and images and files you drop or attach, in a device window
come from this computer. The window sends each one to the device, showing
**Sending to DEVICE… N%** with **Cancel** beside the composer. If you cancel, or
the connection fails, your message and the file are kept: **Retry** sends the
file again, or **Send again** when your message was waiting for it, and
**Discard** lets the file go. A file can be any size the device's disk has room
for; images have the same limits as in a local chat. The device keeps a sent
file for 30 days; images in a chat stay until you remove them. Folders and empty
files can't be sent. Files you paste or drop into a terminal are sent the same
way, and their paths on the device are pasted. A device running an older cagents can't receive
files; the window says so and names the update that fixes it.

Choose a device from the bottom-right device menu to switch the current window.
The replacement connects successfully before the current client closes; daemon
jobs continue. Save or discard editor changes and automation drafts before
switching. If you have unsaved work when the connection finishes, the device
opens in a separate window, which says that the original one is still open and
why, with **Show it** to go there. Save your work and select **Finish switching**
in the original window, or choose **Keep both windows**. If changes to the sidebar, such
as a channel's new name, haven't reached the device you leave, cagents names them and
asks before it connects: **Switch anyway** loses them, and **Don't switch yet** keeps
the window, which goes on sending them. Each device row also has
an open-in-a-new-window button for opening a device alongside your current window.

Choosing a device for a new chat keeps both windows open. Choosing again from
the device's window brings forward the window you came from, or, in a device
window you opened on its own, the one its first choice opened.

A switched window stays on its device: `cagents ui`, the desktop icon and a
reopen after a cagents update bring it back connected to that device, until you
switch it back to **This computer**. This computer records which device each of
its windows shows in `window-devices.json` in its data directory. When the
device takes more than two seconds to answer, a notice says cagents is
connecting to it. When the window cannot reconnect, a screen says why, and
opens the window by itself once a device that was asleep or off the network can
be reached. It also offers **Try again**, the device's update or install when versions differ, and
**Open on this computer**, which opens the window here and forgets the device.
`cagents --device local ui` opens this computer's window without changing the
record.

Clients on the same device and repository view (channel or worktree) share ordered pane IDs, titles, widths,
and exact terminal/chat sessions. Creating, moving or closing a pane updates the
other clients live. Focus, scrolling and unsent drafts belong to each window.
When another client removes a pane with local unsaved work, that work stays
available here until it is saved or discarded.

## Agents on a device

An agent running in cagents on this computer can start and drive agents on a
saved device, once it is allowed. Link the device and allow agents from a system
terminal outside cagents or, on Linux, a shell you opened in cagents, or ask an
agent with **Full approvals** to:

```console
cagents device link build-host --allow-agents
```

Then a session on this computer uses the device as you would:

```console
cagents --device build-host agent spawn --provider codex --project /home/user/projects/example 'Run the tests'
cagents agent wait build-host:AGENT
cagents agent send build-host:AGENT 'Fix the failure too'
cagents agent close build-host:AGENT
```

`build-host:AGENT` is short for `--device build-host` with `AGENT`, wherever
`send`, `ask`, `transcript`, `compact`, `resume` or `agent` takes a session, agent
or run. Without either, it is looked up on this computer only. If nothing here has
that name or ID, the refusal gives the handle to use for each linked device that
lists it, and a device is never chosen for you.

Allowing agents on a device also gives this computer the list of its sessions:
`cagents ls --all` shows them beside the ones here, each with its device and a
handle such as `build-host:7c0fba49` that those commands take. The device
decides what the list says: each session's ID, provider, state, title, project
name, whether it is a terminal, and whether it is a person's, one of this
computer's agents or somebody else's, but not where it works or whose agent
another computer's is. A title can quote a chat's first prompt. The list leaves
out the agents of automations that answer permission prompts, whose titles
quote other sessions' requests. A plain shell on the device is listed by its
ID alone, as `cagents --device build-host terminal snapshot ID` takes it.

Your own commands need no link. With `--device`, a command acts on the device
as you when you run it in a system terminal outside cagents, or type it in an
interactive shell you opened in cagents with no agent CLI between, as [on this
computer](agent-execution.md). This computer's daemon decides that from the
command's process tree, on Linux only. An agent's command, one from a process
that left the shell's process tree, one the daemon can't confirm, and every
command typed in cagents on macOS count as a session's, and need a link that
allows agents. `send`, `ask`, `reply` and `inbox` are always the session's in a
cagents terminal, since mail comes back to it, and stopping or restarting a
daemon still takes a system terminal.

On the device, the session has a session's scope: it may start, message, wait
for and close its own agents and terminals there, and message other sessions.
Like a session on the device, it can also read every terminal's screen and
every chat there, including your own, so allow agents only on a device
whose contents you would show them. Through cagents it may not change accounts,
the daemon, installations or device links, and, as on this computer, it may
only use a project already open on the device. Its agents there are its
children: they belong to the session that started them, not to the device's own
sessions. It is held to the permission ceiling it has here, as of its
connection's latest proof: the agents it starts on the device with
`agent spawn` get no more than it could give them here, and it may approve
their tool requests there only if it could here. A terminal it starts with
`terminal spawn` runs any command on the device as you, and, as on this
computer, the permission ceiling does not cover a provider CLI it starts that
way. Allowing agents on a device therefore lets sessions here run commands
there as you. An agent it starts on the device is a session of that device, so
it may use the device's own links to further devices if a person there allowed
them.

The task it starts one of those agents with, and a prompt it gives one later
with `agent send`, reach the agent and its chat as that session's message,
`sent from` this computer, never as something you wrote. The device calls this
computer what the link does, and **another computer** once it has forgotten
the link. A chat still run by a background process from an earlier version of
cagents, which could not show that, does not get the prompt: the run fails and
says so. `cagents send` still reaches it, and `agent send` does once the chat
has been reopened. A device whose own cagents is from an earlier version would
show the prompt as yours, so `agent send` from a session here is refused
before anything is sent, until you update it with `cagents device update`.
Such a device still starts an agent a session here asks for, but shows its
first task as yours. What you send yourself from a terminal outside cagents
still goes. A shell you open inside cagents counts as its session here: the
same refusal applies, and an updated device shows what you send from it as
that session's message.

A session here can start an agent on the device with a saved command, but can't
run one on an agent that already exists there: a command's prompt doesn't say
who sent it. `agent send` gives that agent a prompt instead.

Mail comes back on its own. The replies a session gets from the device's
agents and sessions, and the `send parent` messages its agents there send it,
arrive in the session here as soon as they are sent, as messages from this
computer's own sessions do: in a chat as its next prompt, or in a
terminal through its hook or `cagents inbox`. A chat sees each marked
`sent from build-host`, and `cagents inbox` names the device before the
sender's title. The session answers with `cagents reply`, as it would
anything else, and its reply goes to the device at once. `cagents reply --wait` waits for the answer as it does between sessions here,
and an agent on the device can wait for this session's answer while this
computer is connected. If the link to the device drops or goes silent during a
wait (`agent wait`, `terminal wait`, `reply --wait`, `command run --wait`), the
command retries reconnecting until `--timeout` and re-reads the real state if
the device answers again; if the device stays unreachable at `--timeout`, it
fails with a connection error (exit **1**) rather than a stale exit-**3**
timeout. A reply whose answer was lost on the way is sent again, and the
device keeps it once. When the device cannot be reached, the reply fails with
the reason; send it again once the device is back.

This computer's daemon keeps a connection open to each device that allows
agents here, and the device sends the mail down it as it arrives. The
daemon reaches the device over SSH as cagents does for you, and never starts
the daemon there. Mail sent while the device is out of reach waits there and
arrives once the connection is made again: after a pause that grows while the
device stays out of reach, and at once when you link or allow it again. Denying agents or unlinking the device ends
the connection; a computer the device forgets can no longer collect its mail
there.

The list of the device's sessions comes down the same connection as it changes,
at most every two seconds, and only a connection the link's key proved is given
it. This computer's daemon keeps it in memory, never on disk, and drops it as
soon as agents are denied, the device is linked again or unlinked, or the
connection fails; `ls --all` then says which device it could not list. A device
that hangs or loses its network without closing the connection can stay listed
as it last was for two to three minutes, until the connection times out. The
daemon cuts and strips the titles and names it receives, whatever the device
sent, and names the device as its link does. It gives the list to this
computer's own sessions and people. A computer linked to this one can't ask for
it, but an agent its sessions start here is a session of this computer and can,
as it can use the links here. A device whose cagents predates the list still
relays mail, and the listing says to update it.

| Command | What it does |
| --- | --- |
| `cagents device list` | Saved devices, whether each is linked, whether agents here may use it, and each mail relay's link state (`connected`, `connecting`, `backing off (<reason>)`, or `waiting for update`). |
| `cagents device link NAME [--allow-agents]` | Links a saved device; with `--allow-agents`, also does what `allow-agents` does. Linking again replaces its key; the agents sessions here started on the device stay theirs. If a bot here answers every device, it says whether that bot now [answers this one](#answering-a-devices-permission-prompts). |
| `cagents device allow-agents NAME` | Lets sessions on this computer use a linked device and list the sessions running there, whose titles can quote a first prompt. |
| `cagents device deny-agents NAME` | Stops them. Agents they already started there keep running. |
| `cagents device unlink NAME` | Forgets the link here and on the device. |
| `cagents device answering [--stop COMPUTER]` | Run on the device: lists the linked computers whose bots answer the permission prompts there, or stops one. |

In cagents, the CLI takes `link`, `allow-agents`, `deny-agents`, `unlink` and
`update` from a shell where [your own commands](#agents-on-a-device) act as you,
and from an agent with **Full approvals** on this computer, which runs as you
with your SSH keys and nothing asking it. An agent whose approvals are limited is
refused them, except `update --check`, which changes nothing, and so is a
session of a linked computer. A session that tries a device it may not use is
told so, with the command that allows it, rather than a connection error.

Linking stores a random key in `device-trust.json`, readable only by you, in
each daemon's data directory. A session's own capability never leaves this
computer, and SSH never carries it. For each connection, the device asks for a
fresh challenge to be signed; this computer's daemon signs it only for a live
session and only while agents are allowed. The signature covers the session's
lineage and its permission ceiling, so nothing relaying it can raise either.
The key guards against relaying, not against a process running as you, which
can read it. The device then issues a capability for that connection, which
lapses after 30 seconds unless the connection proves itself again; `cagents`
does so before its next request once 15 seconds have passed, so a command that
polls, such as `agent wait`, keeps its connection. Each time, this computer's
daemon vouches for the session as it is then, so denying agents, unlinking,
ending the session or changing its mode reaches a connection that is already
open within 30 seconds: the device closes it, or holds it to the session's new
permission ceiling. A request the device already accepted still finishes, and
agents the session started there keep running with the ceiling they started
with. When `unlink` reaches the device, the device
closes that computer's connections at once, as it does when a device is linked
again with a new key. Unlinking deletes the key here at once, so no connection
can be proved again even when the device cannot be reached to forget it.

## Answering a device's permission prompts

A bot that answers permission prompts in every project, such as **Permission
reviewer**, can also answer those waiting on linked devices. Until you choose a
device for it, nothing about that device's prompts is sent here. Open the bot,
choose **Edit** and tick the devices under **Devices**. The row is there while the
bot answers **Every project** and a device is linked. In a terminal:

```console
cagents bot devices BOT                 # which it answers, and how each stands
cagents bot devices BOT laptop desktop  # exactly these
cagents bot devices BOT --every         # all of them, and any you link later
cagents bot devices BOT --none
```

`BOT` is the ID that `cagents bot list` shows.

Only you can choose, there or in a terminal outside cagents. An agent is refused, whatever
its approvals. If an agent links a device, or you link it in a shell inside
cagents, a bot that answers every device doesn't answer that one until you choose
it.

For each prompt, the device sends this computer the request and which chat asks
it: its title, agent, folder and permission mode. The bot decides it here, with
the permissions it has here. It answers with the same limits as at home: once,
never for good, never with a secret, and never for something outside the sandbox.
The device checks each answer itself. It applies one only to the prompt that was
looked at, and only if that still waits. If you or a bot of the device's own
answered first, that stands. What was already waiting when you chose the device
stays yours to answer.

A device's prompts are decided in a run and a chat of their own, never together
with this computer's or another device's, and after the ones waiting here. If the
connection drops, the prompt keeps waiting on the device, and an answer already
on its way is applied at most once. The bot's history here names the device. Both
computers need a cagents that knows this; one that is too old is shown as needing
an update.

A person at the device can [stop this computer](#stopping-a-computer-on-the-device)
answering there. It is then shown here as stopped on the device, and **Every
device** and `--every` pass over it. Ticking that device chooses it again, also
while **Every device** stays on, or naming it: along with the others the bot
answers, or after `--every`. Unlinking a device, or linking it again, starts fresh
and forgets that it was stopped.

This computer hears of a stop when it next reaches the device for that bot. If
you took the device off the bot before that, and the device was told so, it never
does. Choosing the device again, also with `--every`, then lets the bot answer.

### Stopping a computer on the device

A computer whose bots answer the permission prompts of this one can be stopped
here, without going to it:

```console
cagents device answering                 # who answers here, and with which bots
cagents device answering --stop desktop  # by the name or ID in that list
```

It takes effect at once, also while that computer is off or can't be reached. An
answer on its way is refused. One that is just being given still counts, and the
stop is confirmed only after it. Only you can stop one: an agent is refused,
whatever its approvals. The computer can't turn itself back on. You let it answer
again there, by choosing this device for the bot once more. Prompts that waited
until then stay yours to answer. If you go back to a cagents too old for this, it
can forget the stop.

This says who may answer. It is no protection from a computer you no longer trust,
since a link runs over your SSH login. For that, remove its key from this
computer's `authorized_keys`.
