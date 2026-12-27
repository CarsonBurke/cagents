# Getting started

This guide takes you from nothing to a first finished piece of work: an agent
changes something in your project, you check it, and you commit it. It works the
same on Linux and macOS apart from installing.

cagents is the window your coding agents work in. The agents themselves are
separate programs from their makers, such as Claude Code and Codex, and use your
own subscription or API account with them.

## Check that your computer can run it

| | Linux | macOS |
| --- | --- | --- |
| Computer | 64-bit Intel or AMD (x86_64) | Apple Silicon (M1 or newer) |
| System | Ubuntu 22.04 or as recent, in a Wayland session | macOS 13 or newer |
| Git | 2.36 or newer | 2.36 or newer |

In a terminal, `git --version` shows your Git. On a Mac without it, run
`xcode-select --install`. Ubuntu 22.04 comes with 2.34, which is too old; its
[newer Git packages](https://git-scm.com/install/linux) replace it.

On Linux, `echo $XDG_SESSION_TYPE` shows `wayland` in a Wayland session. If it
shows `x11`, log out and choose the Wayland session on the login screen.
[Requirements](installation.md#requirements) has the full list.

## Install cagents

### On Linux

1. Download [cagents-x86_64.AppImage](https://github.com/CarsonBurke/cagents/releases/latest/download/cagents-x86_64.AppImage).
2. In your file manager, open the file's properties and allow it to run as a
   program. Or in a terminal, in the folder you downloaded it to:

   ```sh
   chmod +x cagents-x86_64.AppImage
   ```

3. Open it. The first time, it installs cagents for your account and opens it.

From then on, start **cagents** from your application menu. You can delete the
download.

If nothing opens, your system may lack FUSE. Run the file this way instead:

```sh
./cagents-x86_64.AppImage --appimage-extract-and-run
```

There is also a [Debian package](installation.md#debian-packages) and an
[installer that checks its download](installation.md#install-with-the-verified-installer).

### On a Mac

1. Download [Cagents-arm64.dmg](https://github.com/CarsonBurke/cagents/releases/latest/download/Cagents-arm64.dmg)
   and open it.
2. Drag **Cagents** to **Applications**, then open it from Applications, not from
   the disk image.
3. If macOS blocks it, close the message. Open **System Settings → Privacy &
   Security**, scroll to **Security** and click **Open Anyway**, then **Open**.

## Get an agent ready

The window lists the agents and how each stands. You need one that says **Ready**.
If you have signed in to one in a terminal, it usually is: cagents uses the
sign-in it has.

- **Install** runs the maker's own command in a terminal in the window. When the
  agent is found, the terminal closes and its row says what is left, usually
  **Sign in**. Otherwise the terminal stays open and offers **Try again**.
- **Sign in** opens the agent's own sign-in, which continues in your browser.

To install one yourself, follow the instructions for
[Claude Code](https://code.claude.com/docs/en/setup) or
[Codex](https://developers.openai.com/codex/cli/). You can add more accounts later,
in [Accounts](account-configuration.md).

## Open your project

Press `Ctrl+Shift+O`, or `Cmd+O` on a Mac, and choose your project's folder. It
appears under **Projects** on the left.

Choose a Git repository if you can, because cagents shows an agent's changes
through Git. A folder without Git opens too, but without the changes and commit
steps below.

## Ask an agent for something

1. Your project opens on a new chat. If it shows **No agent is ready yet**
   instead, install an agent or sign in to one there, and the chat opens by
   itself. Later, `Ctrl+T`, or `Cmd+T` on a Mac, starts another.
2. Look under the message box. It shows the agent's model and what it may do
   without asking. Click either to change it. For a first try, choose **Ask
   before edits** for Claude Code or **Read only** for Codex. The agent then
   asks you before it changes a file. Oh My Pi has none to choose from.
3. Type something small that you can check, such as:

   ```text
   Read this project and add a short "How to run it" section to the README.
   ```

4. Press **Enter**.

The agent's messages and each thing it does appear as it works. When it wants to
do something that needs your permission, it stops and asks: **Allow once** lets
that one through, and **Deny** refuses it. To stop it altogether, press
**Escape** in the message box. To change its direction, type another message
while it works.

You can switch to other work, or close the window, and it keeps going. The
chat says **Finished** once it is done.

If the agent you want isn't offered, see [If something goes wrong](#if-something-goes-wrong).

## Check the changes and commit them

1. Find the line in the inspector, the column beside the chat, that counts
   what changed, such as **1 file changed**. If you don't see the inspector, press
   `Alt+I`, or `Cmd+Option+I` on a Mac.
2. Click that line to list the files, then click a file to see what changed in it.
   If something isn't right, tell the agent in the chat.
3. Write a line in **Commit subject** and choose the button that appears
   under it, such as **Commit 1 file**.

To commit only some of the files, point at each one and click the **+** that appears.
The button then says **Commit** and takes just those.

That is a finished piece of work. If the project has a remote, such as GitHub,
the up arrow at the top of the same place pushes it.

## What to do next

- **Work on several things at once.** Give each its own worktree, a second copy of
  the project on its own branch, so agents don't edit the same files. Right-click
  the project and choose **New worktree…**. When the work is good,
  right-click its worktree and choose **Open or create pull request…**, which
  publishes the branch for you, or ask the agent to merge it into your main branch
  if you don't use GitHub.
  See [Worktrees](user-guide.md#worktrees).
- **Bring in a chat you already had** in a terminal, from
  [Resume a saved chat](user-guide.md#resume-a-saved-chat).
- **Open and review pull requests.** Install [GitHub's `gh`](https://cli.github.com/)
  and run `gh auth login`, then see
  [Pull request review](user-guide.md#pull-request-review).
- **Hear when an agent finishes or needs you**, on your desktop or phone, with
  [Notifications](notifications.md).
- **Run agents on another computer** over SSH, with
  [Remote devices](devices.md).

## If something goes wrong

**The agent isn't offered, or shows as not installed.** Check that its own command,
`claude` or `codex`, starts in a new terminal. Then see what cagents finds:

```sh
cagents provider status
```

If your terminal doesn't know `cagents`, use `~/.local/bin/cagents` instead.

**The agent says you aren't signed in.** Run its own command in a terminal and
sign in there, or open **Settings → Accounts**, choose **Open Accounts** and sign in
from that list.

**cagents doesn't open.** On Linux, check that you are in a Wayland session. Then
run `cagents ui` in a terminal, which says why it stopped, and see
[Crash reports and logs](diagnostics.md).

**The Mac app says to move it to Applications.** Open the copy in Applications
rather than the one in the disk image.

If none of that helps, [open an issue](https://github.com/CarsonBurke/cagents/issues).
