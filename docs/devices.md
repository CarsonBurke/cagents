# Device windows

A cagents window on this computer can work on another one, a *device*, over SSH.
Terminals, chats and Git run there, with its files and its sign-ins, and the
device does not need a display. Each device has its own saved windows; opening
another device does not move or stop the existing jobs.

- [Connect to a device](#connect-to-a-device)
- [Keep work running after you disconnect](#keep-work-running-after-you-disconnect)
- [When the connection is lost](#when-the-connection-is-lost)
- [Switch a window to another computer](#switch-a-window-to-another-computer)
- [Files, Git and worktrees](#files-git-and-worktrees)
- [Send images and files to a device](#send-images-and-files-to-a-device)
- [Links to a device's localhost](#links-to-a-devices-localhost)
- [Settings, accounts and saved chats](#settings-accounts-and-saved-chats)
- [Starting a chat on another device](#starting-a-chat-on-another-device)
- [Several computers in one window](#several-computers-in-one-window)
- [Updating a device](#updating-a-device)
- [Agents on a device](#agents-on-a-device)
- [Saved devices and commands](#saved-devices-and-commands)
- [How cagents connects](#how-cagents-connects)

## Connect to a device

Install cagents on this computer first. The device can be an x86-64 Linux
computer with glibc or an Apple Silicon Mac.

1. In a terminal here, check that SSH reaches the device without asking anything:

   ```console
   ssh build-host hostname
   ```

   Accept its host key there, and use a key instead of a password.
2. Open the menu of the current device at the bottom right of the status bar and
   choose **Connect to a device…**. Enter the device's SSH address, which is
   `user@host` or a host alias from your SSH configuration, and a name to list it
   by. **Location of cagents on that device** stays `~/.local/bin/cagents`, where
   the installer links it, unless it was installed somewhere else. Then choose
   **Connect**.
3. If the device has no cagents, or one that this computer can't work with, the
   window offers to install or update it there. When it can't be done from here,
   it says what to do instead; see [Updating a device](#updating-a-device).
4. In the device's window, choose **Open folder on NAME…** to open a project. The
   agents there are the device's own: **Agents on NAME** lists them, to install or
   sign in to.
5. On Linux, see that the device
   [keeps your work running](#keep-work-running-after-you-disconnect) after you
   disconnect.

To verify the host key, compare the fingerprint `ssh` shows with the one
`ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` prints, or the file of the
key type `ssh` names. Run that at the device itself or over a connection you
already trust.

SSH host aliases, ProxyCommand, Tailscale, keys, host verification, and agent
configuration remain under your SSH configuration. cagents uses noninteractive
SSH (`BatchMode=yes`). When SSH would have asked for a password or about a host
key, the error names which and the command to run in a terminal. cagents does
not open a network port on the device or copy provider credential files to this
computer.

### Change or remove a device

The pencil beside a device changes its address, for example after it got another
one, or the location of cagents on it. It stays the same device: cagents refuses
to connect if another computer answers there. A window that is on the device uses
the new address once you close it and open it again. **Remove…** on the same page
takes the device off the list and ends its link, so agents here can no longer use
it. Nothing on the device changes. Its name stays with that computer, so you can
connect to it again and find its windows as they were; give another computer
another name. A device can't be removed from a window that is on it.

## Keep work running after you disconnect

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

When a window can't reconnect because versions differ, its screen also says
whether the device stops its terminals and chats soon after you disconnect.
Where it does, **Let them keep running** runs that command there for your
account. A device that wants an administrator for that refuses, and the screen
gives the command for one to run. This doesn't start the background service with
the computer; for that, see [starting at boot](daemon.md#starting-at-boot).

## When the connection is lost

A banner says so when the connection is lost, as when this computer sleeps or
changes network, and open terminals and chats reconnect by themselves once the
device answers. Chats and terminals rejoin only what still runs there; otherwise
a chat keeps **Reconnect** and a terminal **Retry**. When this computer wakes, a
window asks the device at once whether their connection still works, and tries
another after three seconds without an answer. One that does answer is kept,
with everything under way on it.

When SSH itself cannot reach the device (no answer within its 15-second connect
timeout, a name that does not resolve, a refused login), the window or command
says so after that one attempt, with SSH's reason. A device still silent when
the 30-second connection deadline passes, as behind a jump host or a slow name
lookup, is reported the same way. A device that SSH reached but that said
nothing within those 30 seconds is reported apart from one it could not reach:
the message says whether cagents started there and its background service did
not answer, or nothing came back after the login, as with a shell profile or
home directory that hangs.

With `--json`, the error's kind is `device_unreachable` for the first, with the
device and its host in `details`, and SSH's reason too when a command, not a
window, failed. For the second it is `device_unresponsive`, and a command's
`details` add `reached`, either `bridge_started` or `logged_in`. cagents sets no
`ConnectionAttempts`, so SSH's default single attempt applies unless your SSH
configuration asks for more.

A device that hears nothing from a window for two and a half minutes, as when
the window's computer went to sleep, ends that window's connections itself. The
person then no longer counts as reading there, and other windows can size its
terminals.

### When the device's background service doesn't answer

The banner's **Restart background service** asks the device over SSH what is
running there, says how many chats and terminals would close, and restarts the
service once you confirm. If the service is too stuck to say, so does the
dialog. The device stops only the service you confirmed, never one started
since. This runs `cagents daemon restart` there, which a device with an older
cagents doesn't have; the dialog then gives the command to run on the device. While a device's
background service reopens its chats and terminals, the window says so rather
than that panes failed to reconnect.

## Switch a window to another computer

Choose a device from the menu at the bottom right to switch the current window.
The new window connects before the current one closes; the control says
**Switching to NAME…** meanwhile. The terminals and agents you
leave go on as they do when you [close the
window](#keep-work-running-after-you-disconnect). Save or discard editor changes
and automation drafts before switching. If you have unsaved work when the
connection finishes, the device opens in a separate window, which says that the
original one is still open and why, with **Show it** to go there. Save your work
and select **Finish switching** in the original window, or choose **Keep both
windows**. If you delete a channel and that hasn't reached the device you leave,
cagents asks before the switch loses it, as it does when you close the window or
update. It keeps the names and order you gave the sidebar, and sends them when
the window next opens on that device, unless someone changed the same thing
there meanwhile. An extra window on this computer, which doesn't open again by
itself, asks about those too. Each device row also has an open-in-a-new-window
button for opening a device alongside your current window.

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

Windows on the same device that show the same channel or worktree share its
panes, their order, titles and widths, and the terminals and chats in them.
Creating, moving or closing a pane updates the other windows live. Focus,
scrolling and unsent drafts belong to each window. When another window removes a
pane with local unsaved work, that work stays available here until it is saved
or discarded.

## Files, Git and worktrees

### Open and edit files

Files and Git work in a device window as they do on this computer: a file opens
in an editor tab, which edits text up to 8 MiB, and **Source control** commits,
pulls and pushes on the device. **Browse device files…** in the device menu
browses any folder there, in a project or not: choosing a file closes it and
opens the file in an editor tab, and choosing an image shows it over the window.
A linked file can't be chosen there; open the folder it points to. An entry's
menu copies its path on the device. `Alt+Up` (`Cmd+Up` on macOS) goes to the
folder this one is in, unless a path is being typed in **Directory**, and typing
the start of a name goes to it. **Browse folder on NAME** in the menu of a file
in **Files** opens its folder there with the keyboard on the file.

**Browse device files…** also runs Git status, unstaged/staged diff, stage,
unstage, and commit, lists worktrees, and removes a clean one without forcing
deletion. A commit there waits for its hooks and can be cancelled as in **Source
control**.

An open file, **Changes** and **Files** follow the device: when an agent there
edits a file, the window shows it as a window on that computer would, and an
edit you have not saved stays yours to keep or give up. The window holds one
request open for everything it shows and the device's background service answers
it when something happens, so nothing is asked over the link while nothing does.
After a lost connection it asks what changed meanwhile. The filter of a folder
project's **Files** is searched by the device's background service, which honors
the same ignore files as on this computer, stops when you change the filter, and
says when it left something out. A device whose cagents predates this says so
under an open file, has **Changes** and **Files** read again every few seconds
instead, and has a filter search at most its first 500 folders.

**Search** finds text in the files of the device's worktree as it does on this
computer: the device's background service reads the files, and unsaved changes
in this window are searched as you see them. Its matches are listed together
once the device has looked through everything, rather than as each is found. A
device whose cagents can't do this yet says so there, with the command that
updates it.

If a file changes on the device while you have unsaved edits, its editor tab
offers **Reload**, **Compare** and **Keep mine**. If the replacement is
published but syncing its directory fails, the editor reports that the file was
saved with unconfirmed durability. The new content becomes the saved baseline;
the warning means crash durability could not be confirmed. File operations
refuse symlink traversal outside their chosen directory.

**Open in this computer's app** copies a file of any size here, while this
computer's disk has room, and opens it in its usual app. It is in a file's menu
in **Files**, **Changes** and Device files, among a tab's **More file actions**,
and in a tab whose file is binary, too large or damaged. A tab that couldn't read
its file, or won't follow a link, doesn't offer it.
A file opened in this computer's app, whether text, an image, a document or
anything larger, saves back to the device over the version it was opened from; a
file changed there meanwhile asks which version to keep. A device on an older
cagents takes back only UTF-8 text up to 512 KiB. A save the device doesn't
answer, as when the connection drops, goes again once the device is back.
Edits not yet sent when a window closes are picked up by another window on that
device, open now or later. A SQLite database can't be saved back this way; your
edits stay in this computer's copy.

VS Code, VSCodium, Cursor and Zed on this computer open the device's files and
folders over SSH, from the same menus and buttons as in a local window. The
editor makes its own SSH connection to the destination cagents uses, and sets
up its own server on the device the first time. VS Code and Cursor need
their Remote - SSH extension, and VSCodium needs Open Remote - SSH.

A file on a device has no language server yet.

### Commit, push and review

**Cancel** in **Source control** stops a commit, push, pull or fetch on the
device as it does here, hooks included. Only the window that started one can
cancel it. If the connection goes before the device says what became of it, the
panel says that it may or may not have finished and reads the checkout again.
Closing the window or losing the connection by itself cancels nothing. A device
on an older cagents runs each to its end, and the window offers no **Cancel**.

A push on the device can take 90 seconds, and a commit and most other changes a
little under two minutes, hooks included; one that takes longer is stopped. A
save waits only for another save of the same file, not for a commit or push.

A window waits up to two minutes for a change of a checkout on the device, such
as a discard. The device doesn't start one that its window may have given up on,
however long the connection, another change or sleep held it up, and says so
where it can. A device on an older cagents may still make the change later; the
panel then says that it may or may not have finished.

The device's `gh` reads each project's GitHub repository and pull requests, so
the sidebar shows a checkout's pull request and checks as a local window does,
and **Open or create pull request…** creates one with the device's `gh`.
Reviewing one reads it with the device's `gh` and Git. Review requests are the
ones for the account signed in to the device's `gh`, looked for about every five
minutes. A device whose cagents predates this says to update it. Every
checkout's row shows its changes and its commits ahead and behind. They are read
again with the project, less often when the device takes long to read them.

Leaving a pull request's review stops fetching its commits on the device, and
the fetch may take four minutes, as here. It holds nothing else on the device
up. Stopping or updating cagents there, or removing the worktree, ends it: the
review says so, and after a stop or an update **Try again** fetches again.
On an older cagents the fetch gets a minute and runs on when you leave.

**Cancel checkout** stops checking a pull request out into a worktree that the
device already has, as it does here. A new push to the pull request stops it
too. The worktree and its branch are left as they were. A checkout that has
already begun to update the worktree finishes first, and the review says so. If
the connection goes first, the review says that the checkout may or may not have
finished. The device doesn't stop or update cagents while a checkout runs. A
device on an older cagents runs each to its end, and the review says so.

### Worktrees and project folders

**New worktree** and **New worktree from this branch** open the same dialog as
on this computer. The device checks the branch, base and destination, puts the
worktree where its own `managed_worktree_directory` setting says, and runs the
[worktree setup](worktree-setup.md) it trusts. The creation runs in the device's
background service, so it carries on when the window or the connection goes: its
row says the connection was lost, follows it again once the device answers, and
shows how it ended. A creation another window started on the device appears as a
row here too, within a minute or so of the project next being read. If the
window that started a creation closes first, the next one that sees it finish
runs the worktree setup, once. **Check out pull request** in a device window's
review makes or opens the pull request's worktree on the device the same way. A
device too old for this opens its own simpler worktree tools instead, and says
to run `cagents device update NAME`. **Open project folder** (the sidebar's
Projects **+** or the command palette; **Open folder on NAME…** in an empty
window) chooses a folder on the device: pick it, or type its path, and choose
the **Open** button, which names the folder. It starts in the folder that holds
the last project in the sidebar, or in your home folder there. The project opens
on the device and the window enters its checkout, as a local open does. In the
file browser, the folder button beside the path does the same for the folder
being browsed.

## Send images and files to a device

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

## Links to a device's localhost

In a device's window, `http://localhost:5173`, `http://0.0.0.0:5173` or another
loopback address means the device, where the server that printed it runs,
whether it is a link in a chat, an address you type in a browser pane, or a link
you open from a page into a new pane, a new window or the system browser.
Opening one makes that port listen on this computer too, on its loopback
addresses only, and each connection goes to the device through SSH. The same
port is used where it is free here; otherwise the link opens on another, and a
notice says which.

Only opening such an address does this, for that port alone. The port stays open
to programs on this computer until the window closes. A browser pane saves the
device's own address, so when it is restored, reopened or duplicated the port
of the page it shows opens here again. The port of a page in its history opens
once you go back or forward to it. A link that a page opens in its own pane,
and what a page fetches by itself, still mean this computer unless the port is
open already. To see a server on this computer, use a window of this computer.
The device's SSH server must allow forwarding (`AllowTcpForwarding`), which it
does by default.

A program on the device that signs you in through a browser, such as a cloud
provider's CLI, waits for the browser to come back to a `localhost` port of its
own. Click the sign-in link in that device's terminal or chat, and cagents opens
that same port here before the page opens, so signing in ends in the program
that asked. A notice names the port. It closes 10 seconds after the program
answers the browser, or 5 minutes after you click the link; click it again for
another 5 minutes. If a program on this computer uses that port already, the
page doesn't open and a notice says so. This works only when the link itself
names the port, in its `redirect_uri`.

## Settings, accounts and saved chats

Settings such as Appearance, Editor, and Keyboard are saved on this computer.
Under **Settings → Accounts**, provider switches and usage display are also
local preferences. Provider availability, default accounts, sign-ins, and
adding, linking or removing an account belong to the device named in the window.
**Open Accounts** shows that device's accounts. Codex uses device authentication
so its callback need not be forwarded.

Saved chats on the device are listed and resumed as in a local window.

### The device's notifications

They appear on the computer you are at, starting with the device's name; see
[Notifications from another computer](notifications.md#notifications-from-another-computer).

### The device's processor, memory and disk

Beside the control, the status bar shows the window's device's processor, memory
and disk use, each as a ring and a percentage, read on that device by its
background service. A figure is grey until it is high: amber at 80% and red at
90%, where the disk reads **Disk 92% full**. In a window narrower than 1200
pixels the bar shows only the high ones; the device menu then shows all three.
Processor use is smoothed over a few seconds, and disk use is the file system
holding the device user's home directory. Hover for cores and load average,
memory and swap in gigabytes, and disk use of its capacity. A device that isn't
reporting shows empty rings and a dash. The background service reads these only
while a window is watching, every two seconds, and sends a reading only when a
shown figure changes.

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

**Connect to a device…** in the same list saves a device, then opens the chat
on it. The first one is saved from the device menu in the status bar, or from
this list while the status bar is hidden.

Choosing a device for a new chat keeps both windows open. Choosing again from
the device's window brings forward the window you came from, or, in a device
window you opened on its own, the one its first choice opened.

## Several computers in one window

With **Settings → Experimental → Show several computers in one window**, which
is off unless you turn it on, the sidebar also lists the projects and channels
of your other computers, after this window's own. Each project names its
computer, and each channel shows whether an agent in it works, waits for you or
finished unread. Two computers with the same folder have two projects, unless
you show them as one.

To show another computer's project with one of this window's, right-click its
header, open **Show with a project here** and choose the project. Its channels
are then listed under that project, after this window's own, each with its
computer's name. If you close that project here, the other computers' copies
share a header that names their computers. **List NAME's copy separately** in
the header's menu gives the copy its own row again, and the notice that says so
offers **Undo**. A joined project can be left as the only one listed, for
example when the other was closed. Its menu then has **Separate from projects
not listed now**. cagents joins nothing by itself.

This changes only the list. Files, channels and agents stay on their own
computers, and everything else in the header's menu acts on this window's copy,
as the menu says at its top. A shortcut that would make, close, move or rename a
pane or channel here, or dictate into one, does nothing while another computer's
row has the keyboard, and a message says where that row is. A project has at most
one copy from each computer. A project joined or separated in another window
moves only once your pointer has left the list.

What you joined is kept on this computer, in `project-locations.json` beside
`devices.json`, by each computer's ID and the project's folder. Your other
computers don't know of it. If the folder is moved there, or the project closed
for good, join the project's new row in its place: the old one gives way. A
computer whose cagents is too old to report an ID is listed as before, but its
projects can't be joined.

Pressing a channel goes to it in that computer's own window, which opens if
it's closed. Searching the sidebar finds these channels too. A computer that
stops answering keeps its rows, dimmed, with what it had last. Its agents'
state isn't shown until it answers again. The same goes for a computer whose
cagents version this window can't talk to. cagents looks again by itself and
never starts the background service of another computer only to list it. A
computer appears once this window has reached it.

A row belongs to the computer it was listed for, not to its name. If the name
is another computer's in the meantime, or its host, user or command was
changed, pressing the row opens nothing and says why. That holds even if the
change is only another way to the same computer. Reopen the window to list
the device as it is saved now. An offer to update a computer whose row you
pressed is checked the same way when you accept it.

What cagents compares is what is saved for the device: how it connects, and
the ID its background service gave when it last answered. Two cases go by less:

- A computer whose cagents is too old to report an ID has only its saved
  connection to go by.
- If your SSH configuration now takes the same host name to another computer,
  the saved device looks unchanged. cagents finds out once SSH has reached
  that computer. No window opens on it if its ID differs, but its background
  service may have been started, and if it lacks a cagents this computer can
  use, you may be offered to install or update it there.

## Updating a device

When this computer can't work with the device's cagents, or it has none, the
window says which side is older and offers **Update NAME** (or **Install on
NAME**), which runs `cagents device update NAME --yes` with its progress shown
and reconnects when it finishes. A device window shows this in place of its
connection banner; a switch or new window that failed shows it in the window you
started from, one device at a time. When this computer cannot update the device,
such as one whose cagents was not installed with `install.sh`, the banner says
why instead of offering to.

A device this computer can already use is updated too when it runs an older
release; a different build of the same release stays as it is. Its window offers
that update above the workspace, and works without it.

Updating needs an installed cagents on this computer: x86-64 Linux to update a
Linux device, or either that or an Apple Silicon Mac to update an Apple Silicon
Mac. A cagents already on a Linux device must have been installed with
`install.sh`. Linux on other processors and Intel Macs can't be updated from
here. If the device's cagents is newer than this computer can work with, update
this computer before reconnecting.

From a terminal, the same update is:

```console
cagents device update build-host
```

For an x86-64 Linux device, the command sends this computer's installed Linux
build over SSH and checks that it arrived intact before staging it beside the
current version. The device's glibc must meet that build's requirements.

For an Apple Silicon Mac, the command verifies the published macOS release for
this computer's version. The Mac downloads the signed release and uses its own
updater, keeping its app bundle and login item. If it needs the installer first,
`--check` gives the command to run on the Mac.

Both paths use the device's update review. Terminals keep their processes.
Other work can wait until idle or require a decision. Run the command in a
terminal to review it, or pass `--yes` to accept it; active turns are then
interrupted and resumed after the update. Add `--wait-for-idle` to let them
finish first. `--check` reports what would happen
without changing the device. It succeeds also when it finds that an install or
update can't be done from here, so a script must check with `--json` that
`blocked` is null. Otherwise `blocked` is the reason, and `install_command` is what
to run on a Mac that needs the installer first.

If the device's cagents is too old to be updated from here, the window says to
stop its background service and update cagents on the device itself. The window
doesn't start that service again by itself. Starting or reconnecting a chat or
terminal in it still does, and so does opening the device again.

An update started from a window can be cancelled while it checks, sends and
unpacks. The device keeps running its old version, and the temporary folder is
removed, or named when it can't be. A new version that was already unpacked
stays beside the old one, so the next update needn't send it. Closing the
window cancels too. Once the device takes over, or a first install starts to
unpack, the update can't be cancelled, and goes on if you close the window.

From the handover on, the device installs the update by itself. If the
connection is lost then, cagents looks for the device for up to two minutes and
says how the update ended. When it can't be reached, or is already being updated,
the window offers **Check again**, which only looks and starts nothing. A device
that can be reached but whose cagents is too old to say offers **Try again**. It
refuses a second update while one is running.

## Agents on a device

An agent running in cagents on this computer can start and drive agents on a
saved device, once you allow it. Link the device and allow agents from a system
terminal outside cagents:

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
or run. Without either, it is looked up on this computer only.

On the device, the session has a session's scope: it may start, message, wait
for and close its own agents and terminals there, and message other sessions.
Like a session on the device, it can also read every terminal's screen and every
chat there, including your own, so allow agents only on a device whose contents
you would show them. Through cagents it may not change accounts, the background
service, installations or device links, and, as on this computer, it may only
use a project already open on the device. Its agents there are its children:
they belong to the session that started them, not to the device's own sessions.
It is held to the permission ceiling it has here, as of its connection's latest
proof: the agents it starts on the device with `agent spawn` get no more than it
could give them here, and it may approve their tool requests there only if it
could here. A terminal it starts with `terminal spawn` runs any command on the
device as you, and, as on this computer, the permission ceiling does not cover a
provider CLI it starts that way. Allowing agents on a device therefore lets
sessions here run commands there as you. An agent it starts on the device is a
session of that device, so it may use the device's own links to further devices
if a person there allowed them.

Mail comes back on its own. The replies a session gets from the device's
agents and sessions, and the `send parent` messages its agents there send it,
arrive in the session here as soon as they are sent, as messages from this
computer's own sessions do: in a chat as its next prompt, or in a
terminal through its hook or `cagents inbox`. A chat sees each marked
`sent from build-host`. The session answers with `cagents reply`, as it would
anything else, and its reply goes to the device at once. `cagents reply
--wait` waits for the answer as it does between sessions here, and an agent on
the device can wait for this session's answer while this computer is
connected. A reply whose answer was lost on the way is sent again, and the
device keeps it once. When the device cannot be reached, the reply fails with
the reason; send it again once the device is back.

This computer's background service keeps a connection open to each device that
allows agents here, and the device sends the mail down it as it arrives. It
reaches the device over SSH as cagents does for you, and never starts the
background service there. Mail sent while the device is out of reach waits there
and arrives once the connection is made again: after a pause that grows while
the device stays out of reach, at once when you link or allow it again, and
within seconds of this computer waking from sleep. Denying agents or unlinking
the device ends the connection; a computer the device forgets can no longer
collect its mail there.

| Command | What it does |
| --- | --- |
| `cagents device list` | Saved devices, whether each is linked, whether agents here may use it, and each mail relay's link state (`connected`, `connecting`, `backing off (<reason>)`, or `waiting for update`). |
| `cagents device link NAME [--allow-agents]` | Links a saved device. Linking again replaces its key; the agents sessions here started on the device stay theirs. |
| `cagents device allow-agents NAME` | Lets sessions on this computer use a linked device. |
| `cagents device deny-agents NAME` | Stops them. Agents they already started there keep running. |
| `cagents device unlink NAME` | Forgets the link here and on the device. |

Only a person may link, allow, deny or unlink: the CLI refuses these commands
in a cagents session, so an agent cannot grant itself a device through cagents.
Like every session scope, this is cagents' own interface, not an
operating-system sandbox: an agent with a shell and your SSH keys can already
act as you on the device. A session that tries a device it may not use is told
so, with the command a person can run, rather than a connection error.

Linking stores a random key in `device-trust.json`, readable only by you, in
cagents' data directory on each computer. A session's own capability never
leaves this computer, and SSH never carries it. For each connection, the device
asks for a fresh challenge to be signed; this computer's background service
signs it only for a live session and only while agents are allowed. The
signature covers the session's lineage and its permission ceiling, so nothing
relaying it can raise either. The key guards against relaying, not against a
process running as you, which can read it. The device then issues a capability
for that connection, which lapses after 30 seconds unless the connection proves
itself again; `cagents` does so before its next request once 15 seconds have
passed, so a command that polls, such as `agent wait`, keeps its connection.
Each time, this computer's background service vouches for the session as it is
then, so denying agents, unlinking, ending the session or changing its mode
reaches a connection that is already open within 30 seconds: the device closes
it, or holds it to the session's new permission ceiling. A request the device
already accepted still finishes, and agents the session started there keep
running with the ceiling they started with. When `unlink` reaches the device,
the device closes that computer's connections at once, as it does when a device
is linked again with a new key. Unlinking deletes the key here at once, so no
connection can be proved again even when the device cannot be reached to forget
it.

## Saved devices and commands

Saved devices are stored in `devices.json` beside `settings.toml` in this
computer's cagents configuration directory (`~/.config/cagents/devices.json` on
Linux; the development instance uses its own configuration directory):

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
name keeps its connection: connecting to a new device under a name already saved
with another host or executable is refused. The file holds at most 64 devices and 64 KiB, and a save that would
exceed either is refused. Windows saving at the same time each keep their device.

A profile can also have a `carrier`, whose `kind` says what the connection runs
over. Without one, or with `{"kind": "ssh"}`, it is SSH to `host`. SSH is the only
kind this version connects with: a profile a newer version saved for another kind
stays in the file and the list, and connecting to it asks you to update cagents
rather than trying SSH.

A device saved with the command `cagents` looks on the device's SSH PATH first,
then tries `~/.local/bin/cagents`. Set an explicit path to use a particular
installation.

```console
cagents ui
cagents --device build-host ui
cagents --device build-host ui --window work
cagents --device build-host daemon status
cagents --device build-host terminal list
cagents --device build-host terminal spawn --cwd /home/user/projects/example
```

`daemon status` and `daemon stop` never start the device's background service;
status reports a stopped one as stopped. Other commands start it unless you pass
`--no-start`.

Named windows are scoped to their device; the internal `device-` namespace is
reserved.

## How cagents connects

You don't need this to use a device. It is here for when a connection behaves in
a way you didn't expect.

### The device's runtime folder and `PATH`

On Linux, an SSH login without `XDG_RUNTIME_DIR` uses the existing
`/run/user/<uid>` directory when it belongs to the current user and has mode
0700. The background service still checks one that is set. A headless host
without that login runtime directory must configure an owned private
`XDG_RUNTIME_DIR` for its background service and SSH bridge command.

On Linux, SSH runs the bridge command without your login startup files, such as
`~/.profile`, so its `PATH` can lack directories they add, such as
`~/.local/bin`. Every background service reads your login shell once at startup,
as `ssh build-host` would start it, allowing 5 seconds for its startup files,
unless the one that started it already did. It then uses that shell's `PATH`,
after any directories only the `PATH` it was given names, such as a script's
own, so terminals, provider CLIs and chats on the device find the same programs
an SSH login does, in the same order, whether a device window, the desktop or
its autostart entry started it. If the shell does not answer in time, it keeps
the `PATH` it was given.

A phone runs `cagents daemon bridge --mobile` instead, which speaks the
stable, versioned [mobile API](mobile-api.md) rather than the background
service's internal protocol.

### One SSH connection for every window

A window or command carries its connections to a device over one SSH session,
and the sessions of all your windows and commands of a cagents instance ride
one OpenSSH connection per device, so only the first pays the SSH handshake.
Its control socket is in `ssh/` in cagents' private runtime directory, which
cagents uses only while no other user can enter it. A window starts the shared
connection when none is open, on Linux in a systemd user scope of its own so
that it outlives the window; where no such scope can be had, and for commands
and windows started in a cagents terminal or by an agent, cagents only joins a
connection that is open and otherwise connects on its own. Nothing stops the
shared connection: it ends 3 minutes after its last session, or once its
keepalives find the device gone. When a session through it stops answering,
or does not reach the device within 8 seconds, new sessions start a fresh
shared connection, and the old one ends by itself. If your SSH configuration
sets `ControlPath` for the device, as `ssh -G` resolves it, and your own shared
connection is open there, new sessions go through that instead. They never
start it, since closing a window would then end your own SSH sessions over it;
while it is closed they use cagents' shared connection.
The shared connection carries as many sessions as the device's sshd allows
(`MaxSessions`, 10 by default); each window holds one or two and each command
one while it runs. A session beyond that limit is refused by the connection
and SSH connects it on its own, as before; raise `MaxSessions` on the device
to share more.

This covers the connection to the device itself. With `ProxyJump`, SSH
connects to the jump host in a process of its own, by your configuration for
that host, and cagents' options don't reach it: with `ControlMaster auto`
there, that connection can still become your shared one to the jump host.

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

### When a device is down

When a dial finds a device unreachable over the network (the connection timed
out or was refused, no route, or a name that does not resolve), every window
and command of the instance learns it. Background reconnects then fail at once
with SSH's reason rather than dial again, for 15 seconds, then 30, then a
minute after further failures, or from 2 seconds doubling when the dial failed
at once. A connection you start yourself still dials, unless it was waiting
for a dial begun after it that found the device down. While a window starts
the shared connection, or while a device may still be down, one dial goes at a
time: the others wait up to 16 seconds for it to log in, or for what it finds,
rather than dial beside it. Otherwise commands, and windows that do not start
the shared connection, connect side by side.
A refused login or an unknown host key is not shared, since another process
may have the key or agent this one lacked. Nor is a network failure of a dial
that began before another session reached the device.

### Reads that are ready early

A window keeps up to three connections to its device's background service for
the next things it reads, such as a diff, a folder or a file, so each read
after the first waits for one round trip rather than three. Reads made at once
each have a connection of their own. One unused for a minute is closed, and all
unused ones are when the link to the device stops answering or ends. If one
turns out to have died while the read has time left, the read is made once more
on a new connection. A change always has a new connection and is never sent
twice this way, and a window opened in an agent's session keeps none: it proves
the session on each connection. The person's reads go without saying who asks,
since the background service checks the process at the other end of the
connection for each request whatever it says of itself. A change still says so
first: a service about to stop holds the first request it gets, and a window
that gives up while that one is held has not sent the change.

In a pull request, a branch or a commit, the window also reads the next file's
diff once the one on screen has been there for half a second, one at a time and
only in the pane in use. It leaves a kept connection free for what the person
does next, and reads nothing ahead when none is kept. A step to that file
before its diff is here waits for the same read, once the device has been
asked, and asks again only if the read gives nothing, all within the time one
read has. Before that, the step asks at once on the free connection. A step to
another file ends the read, but up to 256 KB the device had already queued may
still arrive first, and its Git runs to its end. One diff is held for each pane
until the person goes to another file or closes the pane; the device sends at
most 2 MB for each side. Uncommitted changes aren't read ahead, since they can
change before they are shown.
