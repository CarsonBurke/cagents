# User guide

- [Projects, channels and panes](#projects-channels-and-panes)
- [Navigation](#navigation)
- [Inspector and source control](#inspector-and-source-control)
- [Pull request review](#pull-request-review)
- [Worktrees](#worktrees)
- [Linear tickets from the CLI](#linear-tickets-from-the-cli)
- [A chat's work](#a-chats-work)
- [Candidates](#candidates)
- [Work board](#work-board)
- [Preparing a worktree (`.cagents/worktree.toml`)](#preparing-a-worktree-cagentsworktreetoml)
- [Removing a worktree](#removing-a-worktree)
- [Windows](#windows)
- [Scheduled automations](#scheduled-automations)
- [Saved commands](#saved-commands)
- [What agents used](#what-agents-used)
- [Settings](#settings)
- [Editor](#editor)
- [Browser panes](#browser-panes)
- [Native agent chat](#native-agent-chat)
- [Resume a saved chat](#resume-a-saved-chat)
- [Keep and back up chat history](#keep-and-back-up-chat-history)
- [Image references and local image storage](#image-references-and-local-image-storage)
- [When a reply fails](#when-a-reply-fails)
- [Messages, branches, and child agents](#messages-branches-and-child-agents)
- [Dictation](#dictation)
- [Account credential isolation](#account-credential-isolation)
- [Updating provider CLIs](#updating-provider-clis)
- [Switching between terminal and chat](#switching-between-terminal-and-chat)
- [Work in a chat](#work-in-a-chat)
- [Terminals and agent status](#terminals-and-agent-status)
- [Standalone editor (ceditor)](#standalone-editor-ceditor)

Launch **cagents** from the application menu, or run `cagents ui`. If you have
just installed it, [Getting started](getting-started.md) goes from an empty
window to a first finished piece of work.

Until a project is open, the window has the two steps to a first
chat: **Open folder**, and the agents with how each stands. An agent
is **Ready** only once its CLI has confirmed a sign-in recently. Otherwise its
row has what gets it there: **Sign in**, **Check again**, or **Install**, which
runs its maker's own command in a terminal you can watch, then looks for the
agent. When it is found, the terminal closes and the row says what is left,
usually **Sign in**. Otherwise the terminal stays open and offers **Try again**.
Opening a folder with an agent ready starts a chat in it; without one,
the chat opens as soon as an agent is. The latest saved chats
are listed there too, if there are any.

## Projects, channels and panes

### Open a project or folder

- **Clone a repository**, beside **Open folder** while no project is open, takes
  an `https://` or SSH address, or `owner/repository` for GitHub, and the folder to
  put the copy in. Git runs in a terminal you can watch and answer. If you are still
  looking at it when it is done, the project opens; otherwise a notice says how it
  went, and the terminal offers **Open project**, or **Try again** if it failed.
  Nothing already in the folder is changed. An address with a password or token in
  it is refused, what the terminal shows isn't saved to a file, and submodules are not
  fetched. This works on this computer, not in a window that shows another computer.
- **Projects** on the left lists your folders and repositories. Under a
  repository are its channels and the chats, terminals and other panes open in
  it; under a folder without Git, only its channels. A repository's worktrees with
  work in them are in [Candidates](#candidates) (`Ctrl+Shift+K`, or `Cmd+Shift+K`
  on macOS), and every one is in the command palette under **Open worktree**.
  Opening an already registered repository selects it without duplicating the
  project or disturbing existing chats and terminals. Selecting a worktree
  restores its panes; selecting it again does not create another terminal.
- To list worktrees under their projects as well, turn on **Settings →
  Experimental → Worktrees in the sidebar**. **Settings → Projects → Sidebar**
  then has how they are listed.
- **Open folder** also accepts folders without Git. Click a project's row to
  open [its page](#open-a-projects-page), and the arrow at the row's end to
  fold or unfold what is under it. A repository's main checkout is also in the
  command palette, under **Open worktree**. The Files
  panel lists children as you expand directories; Git actions appear only for Git
  projects. Folder projects survive restarts. After `git init` in the
  folder, the open project gains its Git features in place, keeping its name,
  position, channels and panes. If that `.git` is deleted, it is a plain folder
  again until one returns. `cagents project open PATH` and
  `cagents channel spawn --repository PATH` accept the same folders.

### Trust a project in chats

A repository can carry configuration for the agents that work in it. Claude Code, Codex and Muse hold part of it back until you say you trust the folder. In chats, cagents trusts every project you added, and its worktrees, so you aren't asked. A folder that isn't one of your projects, a repository nested inside one, and your home folder aren't trusted this way. Claude Code runs such a folder's hooks in a chat too.

> [!IMPORTANT]
> A repository you cloned but didn't write is trusted too once you add it. Its permission rules can let an agent run commands without asking you, and its hooks, helpers (commands it runs to get keys) and MCP servers run on your computer. Read what it brings first, or [turn the project off](#turn-a-project-off). Turning off the setting below isn't enough for Claude Code: it runs a project's hooks, variables, helpers and most MCP servers in a chat without a question, until the project is off. Antigravity, Oh My Pi and OpenCode can't leave out what a project brings, so read it before you use them there.

To be asked instead, turn off **Trust your projects in chats** under **Settings → Projects → Trust**. When you send the first message of a chat in a project that brings something, the chat says what that is and offers **Trust project** and **Don't trust**. Your message is sent after either answer. A chat of a project you don't trust says what is off. The same setting lists your projects and any other folder you answered for, so you can [turn one off](#turn-a-project-off) or change an answer; a change applies the next time a chat there is started or resumed. While the setting is off, a project you haven't answered for says **Not answered** and offers **Trust** and **Turn off**.

The answers belong to the computer the chats run on. In a window that works with [another computer](devices.md), **Trust** shows and changes that computer's answers, and nothing in this computer's settings. While that computer can't be reached, or if its cagents is too old to be asked, the page says so and shows no switches.

| Agent | What trusting a project turns on in a chat |
| --- | --- |
| Claude Code | The permission rules and extra folders in the project's `.claude/settings.json` and `.claude/settings.local.json`, and MCP servers in `.mcp.json` that run a command for their headers. Its hooks, variables, helpers and other MCP servers run in a chat either way, unless you turn the project off, and the question doesn't name them. Hooks and MCP servers that belong to one of the project's subagents stay off until you trust the folder in Claude Code itself |
| Codex | The project's `.codex` folder: its settings, MCP servers, hooks and command rules |
| Muse | The project's own settings, skills, rules and hooks |
| Antigravity, Oh My Pi, OpenCode | Nothing. They hold nothing back in a chat |
| Mistral Vibe | Nothing. It goes by its own record of the folders you trust, which cagents doesn't change. A chat in a folder that isn't in it starts without the project's `.vibe` and `.agents` folders and its `AGENTS.md`, and says so. To have them, run `vibe` in that folder and trust it there |

- cagents trusts the project for that one chat and doesn't change the agent's own record. Turning the setting off therefore leaves nothing to undo, and applies to chats started or resumed afterwards.
- If you already answered in the agent, that answer stands, including one not to trust the project in Codex or Muse, unless you turned the project off in cagents. Off in cagents comes before a yes in the agent, also one for a folder above the project.
- Trusting a project, or not, doesn't change a chat's permissions by itself: it starts in the mode shown beside the message box. A project you trust can set one in its own configuration, as it can add rules. In Codex, a chat whose mode nothing sets stays read-only until you choose another, where Codex's terminal lets a trusted project be edited. **Allow edits** below the message box of a chat in **Read only** changes that chat alone to **Workspace write**: Codex may then change files in the chat's folder, and run commands that do. Its approval policy stays the same, so it still asks before going beyond that, and nothing changes for your other chats. The button works during a turn too. It isn't there in a narrow pane, in a mode with another approval policy, such as one that asks before unknown commands or never asks, or when **Read only** is your default; choose permissions from the menu there. A project you already trusted in Codex itself starts in **Workspace write**, unless you turned it off in cagents. A new Codex chat of a project that cagents doesn't trust still takes a stricter sandbox mode or approval policy from the project's `.codex/config.toml`. Where cagents can't tell which is stricter, yours stays and the chat names the project's setting.
- A terminal is the agent's own app, so its own question appears there.
- An agent that may write in the project can change what it brings, so the next chat you start there has those rules too, as it would in the agent's own terminal.
- Codex can't start in a project it trusts while the project's `.codex/config.toml` isn't valid TOML or holds a value Codex doesn't accept. Such a chat starts without the project's trust instead. It names the file to correct, and the setting or what Codex said about it. That also goes for a project you trusted in Codex itself.
- Codex no longer accepts `approval_policy = "untrusted"` in a `config.toml`, yours or a project's. A chat that would go by one starts anyway and asks before most commands, as the file says. A terminal shows Codex's own error.
- If a file or folder a project configures an agent with can't be read, the question and the chat say which. With **Trust your projects in chats** on, the chat still trusts the project.
- cagents never trusts a project for an agent that another agent started, as long as that agent is open, even when you resume it yourself. Its chat says what is off, and has it once you trust the project in the agent itself. Once the agent is closed, its chat is yours like any other when you resume it.
- A resumed chat goes by the project and your settings as they are when you resume it, not as they were when the chat started, in a chat or in a terminal.
- A permission rule that holds a password or key, such as an approved command with a token in it, isn't passed to Claude Code, so that command asks again.
- cagents trusts a folder along with a project only if Git's own files confirm that it belongs to the project. They don't for the main folder of a submodule, or of a repository made with `--separate-git-dir`, that you added as a project of its own, nor for a worktree while Git's record of it can't be read. A chat there starts untrusted and says so if anything is off. If you turned the setting off, it asks first, and your answer is for that folder only.
- Chats started from your phone, by an automation or on a linked computer can't ask. They follow the settings of the computer they run on, and say what is off if the project isn't trusted.

#### A project's key or gateway

A project's Claude Code settings can bring an API key, a gateway or a cloud provider. A chat on an account that has a sign-in of its own doesn't use it, whether you trust the project or not. The chat says what was left out and from which file. **Use it in this project** has every later chat and automation in the project use it, and this chat from its next start. The projects you already had when cagents was updated to do this go on with theirs, and their chats say so. See [who pays](account-configuration.md#a-key-or-gateway-in-a-projects-settings).

#### Turn a project off

Choosing **Don't trust**, or turning a project off under **Settings → Projects → Trust**, leaves out what the project brings from every chat there, whoever starts it. It applies the next time a chat is started or resumed; one that is running goes on as it is. Your answer in the agent's own record isn't changed, and terminals go by that one.

Off reaches everything inside the project's folder: subfolders, submodules, other repositories, folders you added as projects of their own, and worktrees of those repositories kept anywhere else. The chat then names the folder you turned off, and the switch of a project in it says **Off with** that folder. A main folder made with a separate Git directory (`--separate-git-dir`) isn't found from its worktrees elsewhere, so turning off a folder around it doesn't reach those. Such a project has a switch of its own.

You can turn on a project inside a folder that is off. Your nearest answer counts, and yours for a project is for exactly that project and its worktrees: a repository inside it stays off, and so does a plain folder inside a repository that is off. So does the main folder of a submodule, since Git's files don't confirm whose it is. Trusting your projects by itself isn't such an answer. In a project you turned on this way, Claude Code gets none of the MCP servers in the `.mcp.json` of the folder that is off and of those in between, nor one of the project's own with the same name. It may still read the `CLAUDE.md` of those folders. The chat doesn't start while such a `.mcp.json` can't be read.

What the project forbids still holds where the agent has a way to be told, and cagents passes it on. Where it hasn't, the chat says what no longer holds. A chat you set not to ask isn't made to ask because of it.

| Agent | A chat in a project that is off |
| --- | --- |
| Claude Code | Leaves out the project's `.claude` folder, `.mcp.json` and `CLAUDE.md`, and what Claude Code keeps for you in this project: your “always allow” answers and MCP servers you added for it only. Deny and ask rules still apply, also those of the folders around the chat up to the one you turned off, and so do a stricter permission mode and a sandbox. cagents also passes on what the project keeps auto mode from doing, but whether Claude Code goes by that isn't confirmed. The project's hooks that block commands don't run |
| Codex | Leaves out the project's `.codex` folder and `AGENTS.md`. A stricter sandbox mode or approval policy still applies, also when you resume the chat. If the project has command rules, Codex asks before most commands instead, unless you, or the agent that started the chat, chose its approval policy when starting it. Then the chat says that the rules don't hold. The project's skills may still be offered |
| Muse | Leaves out hooks, MCP servers, settings and rules, unless you trusted the project in Muse. Withdraw that in Muse to stop them. Muse can't be told what the settings and rules forbid, so the chat says that this may not hold |
| Antigravity, Oh My Pi, OpenCode | Leaves out nothing. They have no way to, and the chat says so |
| Mistral Vibe | Leaves out nothing of a folder you trusted in Mistral Vibe, and the chat says so. To stop that, take the folder out of Mistral Vibe's `trusted_folders.toml` |

- If a Claude Code settings file of the project can't be read, the chat starts without it and names it. The deny and ask rules, permission mode and sandbox in that file don't hold then.
- A Claude Code chat doesn't start while the project forbids something with a password or key in it, or more than cagents can pass on. It names the file, and your message stays in the message box. Correct the file or turn the project on.
- While the project's `.codex/config.toml` or your own Codex configuration can't be read, a Codex chat starts read-only and asks before most commands. A sandbox mode or approval policy chosen when the chat was started stays, and the chat says that what the project forbids doesn't hold. If Codex doesn't take a limit, the chat says so.
- A Codex chat with a goal or a waiting message can go on by itself as soon as it is resumed. In a project that is off, cagents pauses the goal first, and it goes on once the chat has its limits. If the goal can't be paused, or a message waits, the chat opens reading only, unless its limits already are that strict, and says so. Choose other permissions in it to let it do more. Any other chat gets its limits right after it is resumed, and nothing is sent to it before Codex confirms them. The chat's subagents get them the same way when cagents opens them again, until you give the chat permissions that allow more. A turn that a subagent begins before that may still have the permissions it was left in.
- A Codex chat resumed in a project that is off also loses what else the project's file allowed its sandbox: commands use the network only if your own Codex configuration or the chat's launch options let them, and the project's or your own limits on temporary folders hold. A chat that goes by a permission profile gets that profile as your configuration has it now. If the project may have chosen the profile, or added folders the chat can write to in a mode that lets it write files, the chat says so. It is never given more than the sandbox mode named when the chat was started. If Codex would still open a paused chat with more than it had, or with another model, the chat stays closed and says so. Copy your draft, close the chat and open it again from Resume. If a message was to open an agent's chat, the agent that started it is told, or else whoever sent the message.
- A permission mode you picked in a chat holds in a project that is off too: when the chat moves to another account, when cagents opens an agent's chat again after a restart, and when you resume a Codex chat. The same goes for one picked by an agent that may change the chat's mode. A Claude Code chat you resume starts in the mode it was launched with, or in the one it was in last if that allows less, as in any project. A Codex chat resumes in the mode Codex saved with it, and is never given a looser one because you picked that before. So one you made stricter in your own terminal stays stricter, and one with a goal or a waiting message opens reading only, as above. The picked mode falls away once the chat is seen in another mode that nobody picked. Planning doesn't change it, but approving a plan into another mode does. After the chat was open in a terminal, it counts again once the chat is seen in that mode.
- cagents only knows of a mode picked since it began keeping track. If an older Codex chat resumes in a mode that allows more than your own configuration, and the project's files don't say so, the mode stays and the chat says that it may come from the project.
- For a mode nobody is known to have picked, the following holds. If a chat moves to another account, or cagents opens an agent's chat again after a restart, it gives back the permissions the chat had only as far as the project's limits allow, since the project itself may have set them while it was on. If nobody chose a mode when the chat was started and the project's files set one that allows more than your own, it goes no further than your own. The chat then says so, and choosing a mode in it changes that. In a Claude Code chat, a mode that allows more than the project's is given back, since it can't have come from the project's files. The same goes for the mode an agent passes on to a chat it starts. It is never held to less than the mode named when the chat was started. One you choose while the chat waits for an account comes back in full. One it still had to give back from before you turned the project off comes back in full once a message opens the chat.
- A chat that joins a Codex server that was already running says that the project may still be used there.
- If cagents can't read your settings, it treats every project as off, and the chat says that this is why.
- Off covers what the agent loads by itself. An agent can still read the project's files and run its scripts, as its permissions allow.

### Open terminals, chats and other panes

- Each worktree has a horizontal strip of panes: terminals, chats,
  editors, repository views, and browsers. A tab strip contains only its
  selected worktree or channel. A **pane** is one independently focused surface;
  editor **tabs** select files within an editor pane.
- **New terminal** (`Ctrl+Shift+T`) starts in the selected worktree and opens directly
  to the right of the focused pane. The **New tab** menu offers **New
  chat**, **Resume chat**, **Terminal**, **Editor**, and **Browser**
  with keyboard navigation; New chat opens a new chat ready to type in, and Editor
  opens an editor pane on the worktree a new terminal would start in (with a
  single project and no channel open, its main checkout), with its inspector
  showing **Files** to pick one from. **New editor** is also in
  the command palette, and on a worktree with nothing open.
- **Clone focused pane** (`Ctrl+Shift+D`) opens another pane of the same kind:
  terminals launch a separate process, and browser and repository panes open at
  the same location. On a chat it is **New chat like this one**: an empty chat
  with the same agent in the same folder. **Fork chat** copies what was said.
- A pull request pane's tab says where it is: the pull request or issue you are
  reading, or **Pull requests** or **Issues** for a list.
- **Rename focused pane** (`F2`) gives a pane and its tab a name of your own.
- Editor tabs use the ceditor mark; recognized agent terminals and chats
  use their agent's mark. Antigravity (`agy`), Muse, OpenCode and Mistral Vibe
  (`vibe`) run as chats too.

### Group chats in channels

- **New channel** (`Ctrl+Shift+G`, or the channel-plus button on a project header)
  opens a new channel in the project's main checkout (with a chat by default, or
  a terminal per **Settings → Projects → A new channel opens with**).
  Channels have their own sidebar rows and panes. A channel holds the chats
  opened while it was selected, and its row shows how many when there is more
  than one.
- A new chat names its **project** above the message, and its **computer** once
  there is more than one. Either can change until the first message is sent. Choosing a project moves the chat
  to a channel there with its message, model and permissions; **Open
  folder** adds a project and moves the chat to it. Choosing another computer opens the
  chat in [that computer's window](devices.md#starting-a-chat-on-another-device).
- **Quick chat** (`Ctrl+Shift+A`) opens the composer of a new chat over what
  you are doing, with the picture on the clipboard already in it. **Enter**
  starts the chat in the sidebar and puts you back where you were; **Escape**
  closes it and keeps what you wrote.
- Deleting a channel in the app stops and closes its chats and terminals. You can
  open the chats again from **Resume chat**, but the channel and its terminals
  can't be brought back. `cagents channel close` does the same, but leaves
  an automation's unfinished run going. When a chat isn't idle, or a terminal is
  open there, it names them and does nothing until you add `--yes`. If something
  can't be stopped, it keeps the channel. `cagents project close` does this for
  every channel in a project.

### Move and reorder panes

- Drag a tab title to reorder panes. The
  insertion line previews its new position; releasing the mouse saves the
  order without changing the active pane. Scroll the wheel while dragging to
  reach offscreen panes, or press **Escape** to cancel.
- Drag a pane's tab title onto a channel to move it there. A chat, terminal
  or browser pane can go to any project's channel; a file or pull request view
  stays among its project's channels. The chat or terminal keeps running.
  The tab's context menu also lists its project's channels; with many,
  **Move to channel** opens a searchable picker, and **Move to another
  project's channel** opens it on the other projects' channels, named
  "Channel in Project". The command palette lists the focused pane's channel
  destinations too.
- A pane moved to another project's channel keeps working where it did: the
  agent's files, checkout and branch don't change, only where it is shown. Its
  tab then carries a project mark, and its tooltip and the chat's footer say
  where it works, such as "Works in api · main". Move it back the same way.

### Open a project's page

Click a project in the sidebar, press **Enter** on it, or choose it in the
command palette. The arrow at the end of its row folds and unfolds what is
under it. In the compact sidebar, right-click the project and choose
**Collapse** or **Expand**. Clicking a project that couldn't be read and has
nothing under it reads it again instead.

- **Rename** changes what every window calls the project. Its folder keeps its
  name. If you remove the project from cagents and open it again later, it has
  the name you gave it. Clear the name to go back to the folder's.
- **Agent instructions** shows the `AGENTS.md` and `CLAUDE.md` of the project's
  main folder as they are there now, including changes you haven't committed.
  **Edit** opens a file in an editor pane. If one only links to the other,
  imports it or is a copy of it, the page says so and shows the text once. For a
  link that leads out of the project, the page shows where it leads, and
  **Open** opens that file.
- **Add** makes a file the project doesn't have yet. If the project has the
  other one, the new file leads there, so there is one text to keep: a new
  `CLAUDE.md` imports `AGENTS.md`, and a new `AGENTS.md` links to `CLAUDE.md`.
  If it has neither, or the other one already imports it, the new file is empty
  and opens for you to write.
- **New chats here** has the account that the project's new chats start on, if
  you have several with a provider, and whether they
  [trust the project](#trust-a-project-in-chats).
- **Location** has the project's main folder and where its commits are shared.
- **Remove** takes the project out of cagents. Its folder and files
  stay.

In a window that works with another device, the page shows and edits that
device's files. To add a file there, or to open one that is outside the project,
use cagents on that device or ask an agent.

### Read and order the project list

- To reorder projects, point at a project's row and drag its grip, or press
  **Alt+Up** or **Alt+Down** while the grip has focus. Every window on the
  computer, and a remote window viewing it, shows the same order, and it
  survives restarts. A search has no grips: it lists the best match first.
  Project headers stay visible while scrolling. **Order worktrees by** under
  **Settings → Projects** changes the order of the worktrees listed there.
- Worktree labels prefer the matching pull request title and fall back to a
  readable branch basename; tooltips and search keep the full branch name.
  Rows show matching pull requests and their CI status. See
  [which agents are working or waiting](#see-which-agents-are-working-or-waiting)
  for how a row says what its agents are doing.
- Chats and terminals in a folder that isn't in one of your projects are under
  **Other folders**, after the projects, and so are those whose worktree was
  deleted. Each row names its folder.
- Right-click a project or worktree row for its actions, or press the **Menu**
  key or **Shift+F10** on it.
- Deleting a worktree first shows what it holds. Uncommitted changes, and commits
  on no branch, are saved in a snapshot. **Restore** in the notice afterwards
  brings them back, as does
  [`cagents work restore`](#restore-what-a-removal-kept). Unsaved editor changes
  aren't in the snapshot. Their editor stays open in its channel, but its file is
  deleted; save first to have them in the snapshot too. What a snapshot can't
  hold, such as an ignored `.env` or a nested repository, is lost; the dialog
  names the first few and counts the rest. It names files you discarded there
  too, as they can't be put back afterwards. Ignored build and dependency folders,
  such as `target`, are deleted too; the dialog only says that there are some.
  A linked computer with an older cagents takes no snapshot, and keeps a worktree that has
  uncommitted changes or a checked-out commit on no branch. The branch stays unless
  **Delete the branch … too** is ticked. Deleting one worktree offers that when
  the branch's work is also somewhere else, and ticks it when its pull request
  has merged. You can press **Delete worktree** while the check runs: the
  worktree is then deleted only if there is nothing to tell you but that ignored
  build and dependency folders go too, and otherwise the dialog shows what it
  found and waits for another press. The main
  checkout cannot be deleted, nor one locked with `git worktree lock`; a lock
  that an interrupted creation left behind is cleared for you. The dialog names
  any [candidate](#candidates) filed from the worktree that is still open.
  Pending editor saves must finish first.
- Contextual external-editor icons open the current project, worktree, or file
  in your external editor.

## Navigation

### Default keyboard shortcuts

The rest of this guide gives the Linux shortcuts; on a Mac, use the ones in the
last column, and `Cmd` in place of `Ctrl` for `Ctrl+Enter`, `Ctrl+A`, `Ctrl+C`,
and `Ctrl`-click.

| Action | Linux | macOS |
| --- | --- | --- |
| Open a project folder | `Ctrl+Shift+O` | `Cmd+O` |
| New chat | `Ctrl+T` or `Ctrl+Shift+N` | `Cmd+T` or `Cmd+Shift+N` |
| Quick chat: write to a new agent from anywhere | `Ctrl+Shift+A` | `Cmd+Shift+A` |
| New terminal | `Ctrl+Shift+T` | `Cmd+Shift+T` |
| New channel | `Ctrl+Shift+G` | `Cmd+Shift+G` |
| New editor | Unbound | Unbound |
| Clone focused pane | `Ctrl+Shift+D` | `Cmd+Shift+D` |
| Close focused pane | `Ctrl+W` or `Ctrl+Shift+W` | `Cmd+W` |
| Reopen closed pane | `Ctrl+Shift+Z` | `Cmd+Shift+Z` |
| End chat | Unbound | Unbound |
| Rename focused pane | `F2` | `F2` |
| Command palette | `Ctrl+Shift+P` | `Cmd+Shift+P` |
| Run a saved command (outside a terminal, which keeps `Ctrl+P` for shell history) | `Ctrl+P` | `Cmd+P` |
| Search the text of the worktree's files | `Ctrl+Alt+F` | `Cmd+Option+F` |
| Previous / next message you sent, in a chat | `Ctrl+Shift+PageUp` / `Ctrl+Shift+PageDown` | `Ctrl+Shift+PageUp` / `Ctrl+Shift+PageDown` |
| Find in the focused pane | `Ctrl+F` (in a terminal, `Ctrl+Shift+F`) | `Cmd+F` |
| Copy / paste in a terminal | `Ctrl+Shift+C` / `Ctrl+Shift+V` | `Cmd+C` / `Cmd+V` |
| Bigger / smaller / normal text in an editor, diff, or terminal | `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | `Cmd+=` / `Cmd+-` / `Cmd+0` |
| Search projects | `Ctrl+Shift+F` (outside a terminal) | `Cmd+Shift+F` |
| Choose the chat's account | `Ctrl+E` | `Cmd+E` |
| Choose the chat's model | `Ctrl+M` | `Cmd+Shift+M` |
| Choose the chat's permissions | `Ctrl+O` | `Cmd+Shift+O` |
| Start or stop dictation (or hold for push-to-talk) | `Ctrl+Shift+Space` | `Cmd+Shift+Space` |
| Recently used panes | `Ctrl+Tab` | `Ctrl+Tab` |
| Previous / next pane | `Alt+Q` / `Alt+R`, or `Ctrl+PageUp` / `Ctrl+PageDown` | `Cmd+Option+Left` / `Cmd+Option+Right` |
| Focus pane 1–9 | `Alt+1` through `Alt+9` | `Cmd+1` through `Cmd+9` |
| Move pane left / right | `Alt+Shift+Left` / `Alt+Shift+Right` | `Cmd+Option+Shift+Left` / `Cmd+Option+Shift+Right` |
| Cycle pane width | `Alt+W` | `Cmd+Option+R` |
| Fit panes to window | `Alt+Shift+W` | `Cmd+Option+Shift+R` |
| Previous / next channel or worktree | `Alt+Shift+Tab` / `Alt+Tab`, or `Ctrl+Alt+PageUp` / `Ctrl+Alt+PageDown` | `Option+Shift+Tab` / `Option+Tab`, or `Cmd+Option+PageUp` / `Cmd+Option+PageDown` |
| Show or hide Projects | `Ctrl+Shift+B` | `Cmd+Shift+B` |
| Show or hide the inspector | `Alt+I` | `Cmd+Option+I` |
| Show or hide every pane's inspector (also the button at the window's top right) | `Alt+Shift+I` | `Cmd+Option+Shift+I` |
| Show projects needing attention / all projects | `Alt+A` | `Cmd+Option+A` |
| Move from a chat's message box to the request or question waiting for you; `Escape` leaves a question unanswered | `Shift+Tab` | `Shift+Tab` |
| Next / previous agent to look at: waiting for you, failed, out of usage, unknown outcome, then unread | `Alt+Shift+A` / `Alt+Shift+Z` | `Cmd+Option+Shift+A` / `Cmd+Option+Shift+Z` |
| Open Candidates | `Ctrl+Shift+K` or `Ctrl+Shift+E` | `Cmd+Shift+K` or `Cmd+Shift+E` |
| Open settings | `Ctrl+Comma` | `Cmd+Comma` |
| Mark review file viewed | `Alt+V` | `Cmd+Option+V` |
| Next / previous review file | `Alt+Down` / `Alt+Up` | `Cmd+Option+Down` / `Cmd+Option+Up` |
| Next / previous pull request, in the list the open one was opened from | `Alt+PageDown` / `Alt+PageUp` | `Cmd+Option+Shift+PageDown` / `Cmd+Option+Shift+PageUp` |
| Next unviewed review file | `Alt+Shift+Down` | `Cmd+Option+Shift+Down` |
| Next / previous change in a diff, going on to the next file's | `Alt+J` / `Alt+K`, or `F7` / `Shift+F7` | `Cmd+Option+J` / `Cmd+Option+K`, or `F7` / `Shift+F7` |
| Stage / unstage the open file | `Ctrl+Shift+S` | `Cmd+Shift+S` |
| Save file | `Ctrl+S` | `Cmd+S` |
| Make Tab move focus out of file editors, or indent again | `Ctrl+Shift+M` | `Cmd+Ctrl+M` |
| Go to a line of the open file | `Ctrl+G` | `Cmd+L` |
| Go back to where you were before a jump / forward again | `Alt+Left` / `Alt+Right` | `Cmd+Ctrl+Left` / `Cmd+Ctrl+Right` |

These act only while the experiment they name is on:

| Action | Linux | macOS |
| --- | --- | --- |
| Show or hide worktrees in the sidebar (`sidebar_checkouts`) | Unbound | Unbound |
| Enter or leave the workspace (`workspace_view`; also the workspace button at the top right) | `Alt+Shift+S` | `Cmd+Option+Shift+S` |
| Put the focused channel or pane row, or else the focused pane, in workspace slot 1–9 (`workspace_view`) | `Alt+Shift+1` through `Alt+Shift+9` | `Cmd+Option+1` through `Cmd+Option+9` |
| Open a channel or pane row in a new workspace slot (`workspace_view`) | Middle-click, `Ctrl+Enter` on the focused row, or **Open in new slot** in its menu | Middle-click, `Cmd+Enter` on the focused row, or **Open in new slot** in its menu |

Workspace, chat, and review shortcuts are configurable; see
[Configuration](configuration.md#keyboard-shortcuts).

### Shortcuts by where you are

The chat selection shortcuts apply to the focused chat. Opened with one,
or with Enter on its control, a picker takes the keyboard: use Up/Down or
Tab/Shift+Tab to choose an account or permissions, Enter to select, and Escape
to close. The model picker, and an account picker listing more than three
accounts, open on a search field: type to filter and press Enter to select the
first result. Account
selection is available before starting a chat; agent capabilities
determine which models and permissions are available.

- While a terminal has focus, the keys that shells and terminal programs use
  too go to the program in it: **Ctrl+W**, **Ctrl+F**, **Ctrl+T**, **F2**,
  **Alt+R** and **Alt+1** through **Alt+9** (on a Mac, only **F2**). Use
  **Ctrl+Shift+W** to close the terminal, **Ctrl+Shift+F** to find in it,
  **Ctrl+Shift+N** for a new chat and **Ctrl+PageUp** / **Ctrl+PageDown** to
  change panes. To search projects from there, use the command palette.
- To have those keys act in cagents instead, turn off **Settings → Keyboard →
  Terminals keep the keys shells use**. A shortcut you changed always acts in
  cagents.
- Other workspace shortcuts act in a terminal too, such as **Alt+Q** for the
  previous pane, **Alt+W** for its width and **Alt+I** for its inspector.
  **Ctrl+P** and the chat, editor and review shortcuts go to its program.
- **Ctrl+F** finds in the focused chat transcript, editor, diff or web page, in
  settings, and on a board. In any other pane, and in a text field in the
  sidebar or an inspector, it searches projects. The review chords act in pull
  request and local diff panes.
- Settings from an older version move to the current defaults wherever they
  still hold an old default; shortcuts you changed are kept. See
  [Upgrading older settings files](configuration.md#upgrading-older-settings-files).
- In a file editor, **Tab** and **Shift+Tab** indent. To leave the editor
  from the keyboard, press **Escape**, then **Tab** or **Shift+Tab** for the
  control after or before it. **Ctrl+Shift+M** (**Cmd+Ctrl+M** on macOS), or **Turn on Tab moves focus**
  in the command palette, makes Tab move focus instead for the rest of the
  session; a **Tab moves focus** button in the file's toolbar shows the mode is
  on and turns it off. The standalone editor binds this to **Ctrl+M**.

### Switch between panes

- Hold the pane shortcuts to move repeatedly. Navigation scrolls only far
  enough to reveal the target pane, and so does **Tab** or **Shift+Tab** into a
  pane that is out of view.
- A menu or dialog opened from the keyboard takes it, and gives it back to
  where it was opened from when it closes.
- **Space** or **Enter** presses the control that has the keyboard. On a pane's
  tab, **Down** or **Enter** goes into the pane. A page of controls, such as
  **Pull requests**, **Candidates** or **Accounts**, then starts on its first
  one.
- In the sidebar, **Left** on a channel or worktree goes to its heading. On a
  project's, another **Left** folds it. **Other folders** doesn't fold.
- Closing a file, a diff, a pull request or a page such as Settings goes back to
  the pane you were in before it, as long as you haven't left the channel since.
  Closing a chat or terminal goes to the one beside it.
- **Ctrl+Tab** previews recently used panes. Release **Ctrl** to focus the
  highlighted pane, or press **Escape** to cancel.

### Command palette

- Use the command palette to search actions, pages of Settings, saved commands,
  panes, channels and worktrees. What matches best comes first, and of results
  that match alike, a command comes before a page of Settings, an open pane and
  a channel or worktree, in that order: `commit` goes to the commit message,
  not to a channel with the word in its title. Common other words for a command
  find it too, such as `theme` or `new chat`, and a command that would do
  nothing now is left out. **New worktree**, **New browser** and **New bot** are there, and
  for the pane in front **Copy path**, **Close other panes** and **Fork chat**,
  as in its tab's menu. Start the search with `>` for actions only, `/` for saved
  commands, `@` for panes, or `#` for channels and worktrees. With a file open, `:42`
  or `:42:7` goes to that line and column of it, and so does its path with them, as
  a compiler prints it. **Up** and **Down**, or
  **Tab** and **Shift+Tab**, move the highlight while you keep typing, and
  **Page Up** and **Page Down** move it by a page. **Home** and **End** go to
  the first and last result while the search is empty; with text in it they move
  the cursor, and `Ctrl+Home` and `Ctrl+End` (`Cmd+Home` and `Cmd+End` on macOS)
  reach those results.
  **Enter** runs the highlighted result, and **Shift+Enter** edits a
  highlighted saved command.
  In **Settings → Keyboard**, press a shortcut's keys to change them. Point at
  its row to add another or remove one; a changed row has **Undo changes**. If
  another command already uses the keys, its name is shown and you can take
  them from it.

### Change how wide panes are

- **Alt+W** cycles the focused pane through **1/3, 1/2, 2/3, and full**
  viewport width, repeating while held, and on a wide window through
  **1/4, 1/5 and 1/6** too, as far as that many panes fit side by side.
  Widths stay relative to the viewport when the window is resized. New panes
  default to half the viewport (Settings → Appearance → **New panes take**).
- **Alt+Shift+W** fits the panes to the window: it gives every pane the same
  width, putting as many side by side as fit, up to **Most panes side by side**.
  Panes beyond those keep the same width and are reached by scrolling, and
  the focused pane stays in view.
- Panes side by side are separate tiles on the window's background, and the one
  you're in has a brighter outline. Settings → Appearance sets the **Space
  between panes**, the **Pane corner radius** and the **Pane outline**, each
  down to nothing, and turns off **Highlight the active pane**. Drag the space
  between two panes to change their widths. A pane alone fills the window.
- Settings → Appearance → **Most panes side by side** (6 by default, 2–8) caps how
  many panes **Fit panes to window** puts across the viewport, and the
  narrowest **Cycle pane width** preset: 1/7 and 1/8 appear only at 7 or 8,
  and 2 also drops 1/3. Fewer fit where a pane would be too narrow to read: a
  2560 px window with the sidebar open fits four, and its setting shows how
  many the current window fits.

### Focus and the mouse

- Mouse-wheel and trackpad scrolling stay inside pane content; they do not pan
  the row of panes.
- **Pointing at a pane selects it** is on by default: moving the pointer into a pane
  focuses it at once, without scrolling, and puts the keyboard in its message
  input, terminal or editor. An open chat menu or picker, dialog or palette
  suppresses it. A pane the pointer only rests on keeps its alert; it is read
  when you click it, type in it, scroll it or go to it by tab, sidebar or
  palette.
  Turn off **Pointing at a pane selects it** in **Settings → Appearance** to focus panes only by
  clicking them or with pane navigation.
- Focusing a chat pane in any way, by clicking it, navigating to it, switching
  channel or opening a new or resumed chat, puts the keyboard in its message
  input with the draft and caret where you left them. Typing while a chat pane
  is focused but its input is not sends the text to the input.

### Switch between projects, worktrees and channels

- Hold **Alt+Tab** to switch channel or worktree. Recently used ones come
  first, then the rest in sidebar order; a quick tap goes back to the
  previous one. **Tab**, **Shift+Tab**, the arrow keys, **Page Up**,
  **Page Down**, **Home** and **End** move the selection, and so does pointing
  at a row. Release **Alt**, press **Enter** or click to open the highlighted
  one; **Escape** cancels.
  If your desktop takes **Alt+Tab** itself, use **Ctrl+Alt+PageDown** / **Ctrl+Alt+PageUp**, or
  bind another chord in **Settings → Keyboard**.
- The mouse's back button goes to the channel, worktree, project or bot you were
  at before, and further back each time you press it; its forward button comes
  back again. They pass over places that were closed or deleted since. In a file
  editor they go through your jumps first, and in a browser page through the
  pages. While the window shows workspace slots, they go through an editor's
  jumps only. To send them to a program in a terminal, hold Shift.
- Each worktree keeps its scroll position, focused pane and open files while you
  are elsewhere, and its terminals keep running. Each window remembers its own
  after a restart.
- Closing the application checks unsaved editors in every worktree, not only
  the visible one.

## Inspector and source control

Each pane's inspector stacks collapsible sections. The button at a pane's top right,
or **Alt+I**, shows or hides that pane's. The one at the window's top right, or
**Alt+Shift+I**, shows or hides every pane's, in other channels and in panes you
open later too; you can still change one pane afterwards. Each header counts what its section holds, so
a collapsed one still reads at a glance, and every header keeps its chevron.
Point at a header, or tab to its grip, to show the grip: drag the grip, or press
**Alt+Up** or **Alt+Down** while it has focus, to move the section. The window
remembers the order and which sections are expanded.

Opened beside a pane with **Alt+I**, the inspector leaves you typing where you
were. Press **Tab** next to go into it. A terminal keeps **Tab** for its program,
and so does an editor that indents with it. **Escape** goes back to the pane and
leaves the inspector open; **Alt+I** closes it and goes back too.

A pane opened beside one whose inspector already shows the same worktree starts
with its own closed.

Drag the inspector's edge to change its width, or double-click it for the default.
Drag it well past its narrowest to close it. While the edge has focus, the
left and right arrow keys move it. In a pane too narrow to show both, the inspector
floats over the side. The sidebar's edge works the same way.

- The header names the pane's branch and ends with the inspector toggle. In a
  terminal or an editor, press the name to fold the section beneath; in a chat,
  press it for the folder's details. For a pane on another computer the header
  names that computer instead. It names the pane's folder when the section beneath
  shows a different worktree, or when you moved another section above that one;
  press either for the folder's details.
- The icons beneath act on the pane's folder: a new terminal there, your editor,
  and its files. **Show files** lists the folder in an editor beside a chat, and in
  the inspector itself for a terminal or an editor. It works the same in a window
  of another computer, and for a folder that isn't in Projects. In a chat, **View
  changes** opens what changed in an editor beside it. In a terminal or an editor,
  the magnifier searches the files' text, and an arrow appears while there are
  commits to pull or push. The **⋯** menu at the end of the line has your other
  editors, **Show in file manager** on this computer, **Copy branch**, and the
  folder's details: the project, its path and the branch with its upstream. While a tab of
  changes is shown it also has **Fetch**, and on **Changes** it has **Stash
  changes** and how the changes are listed.
- One row of tabs switches between the worktree's **Changes**, **Branch**,
  **History** and **Files**. When the header names a computer or a folder, the
  tabs' section has a header of its own beneath, whose **⋯** menu has what acts on
  its worktree. A chat's inspector has only the search, while you search. In a
  terminal or an editor the section opens by default, and folding it there folds
  it in that pane until cagents restarts. A folder that is not a Git worktree
  lists its files without tabs, and a window of another computer has no search.
- **Plan** leads a chat's inspector while its agent works to a plan: the step in
  hand, what is left, and one line that shows the finished steps. While the
  inspector is closed, a line under the inspector button fills as steps finish,
  and its tooltip names the step in hand.
- **Work** lists what the focused chat worked on (see
  [A chat's work](#a-chats-work)). It appears once there is
  something to list.
- With an editor focused, **Problems** lists its language server's
  diagnostics, and **Locations** lists the results of a references or
  definitions request.
  Neither appears while there is nothing to show. When the server can't be
  found, stopped, or is still starting, Problems says so in one line:
  **Try again** after installing a missing server or setting its full path in
  [`language_servers`](configuration.md#language-servers), **Restart** one
  that stopped, and press the line itself for the full reason and the
  server's last output.

### Stage, commit and push

To commit, open **Changes**, write a **Commit subject** and choose the commit button
under it. With nothing staged it commits every
change. To commit only some, point at each of those files first and click the
**+** that appears to stage it.

To undo a file's changes instead, point at it and click the undo arrow,
**Discard**. It asks first, and it also removes a file that was untracked. To take a
discard back, choose **Undo** in the panel, even after you restart cagents or the
computer. A file that has changed since is left alone. If the worktree's folder was
moved or made again since, the panel says where the discarded files are kept instead.
They are kept for a week, or until later discards need the space. Unstage a staged
file with its **−** before you discard it.

To put every change aside for later, new files too, choose **Stash changes** in
the inspector's **⋯** menu. While **Untracked** is folded, open it first: stashing and
committing every change wait until your new files are listed. Ignored files stay.
**Stashes**, below the changes, lists what was put aside, by you or by an agent, in
any worktree of the repository. Click one to list its files, and a file to see its
diff. **Restore** brings one back into the worktree you are
in and takes it off the list. If you have changes to the same files, commit or stash
those first. If it conflicts with what was committed since, it stays on the list until
you delete it.

To read each change before staging it, click a file. Above its diff are arrows to
the previous and next change, which go on to the files before and after it and say
where you are, and **Stage**, or `Ctrl+Shift+S`, which stages the file and opens
the next one. If you edited the file there, it saves your edits first. New files
come after the changed ones, and after the last file the diff stays open. For a
file with conflicts the button is **Mark resolved**, and in a diff opened from
**Staged** it is **Unstage**.

A file in conflict shows who changed it on each side. **Keep this version** takes one
side's whole file and marks it resolved; **Undo** in the panel brings the conflict
back. **Resolve in the file** opens the text at its first conflict instead. Above it
you keep one side's lines or both for the conflict the caret is in, and `Alt+J` and
`Alt+K` go to the next and previous one. Each choice is an ordinary edit, so Undo
takes it back. When no conflict is left, choose **Save** and then **Mark resolved**.

**Abort** ends a stopped merge, rebase, cherry-pick or revert. The files Git tracks are
saved in a Git snapshot first. If you changed some yourself in the meantime, **Restore**
in the notice puts back what doesn't clash with the files as they are after the abort.
The notice's details name the snapshot, which stays; ceditor names it in its notice and
has no **Restore**. When cagents can't tell your changes from the operation's, as after
`git stash pop` in the middle of it, it saves both. Files that were in conflict, resolved
or not, may stay in the snapshot; the details say how to read them. Abort changes nothing, and names the
files, when Git would delete some that it ignores or doesn't track, or would lose what a
filter such as `nbstripout` leaves out of Git. Files inside submodules stay as they are.

`Alt+J` and `Alt+K` (or `F7` and `Shift+F7`) go to the next and previous change,
and past a file's last or first change to the file after or before it. With no file
open, `Alt+Down` opens the first one there is to review. These work in any diff in
view, even while **Source control** shows another worktree.

An open file or diff follows its checkout as agents change it. A device whose
cagents is older can't report changes: there an open file says so, and a diff is
read again every few seconds. If a refresh fails, the last list stays, with the
reason and **Try again** above it.

The inspector's tabs keep how you left each worktree while the window
is open: the tab you chose, what you folded and opened, the filter, and the commit
you were reading.

What you are reading stays where it is while agents work. If one stages or
commits the change, its diff goes on as **Staged** or **Committed**, on the line
you were on, and the next file is still the one that followed it, also when you
come back to it with **Back**. To unstage it, open the file from **Staged**. If the
commit is amended or rebased, the diff goes on to the new one, and if it is undone,
back to the staged or unstaged change. It says **Not on this branch** while the
branch that's checked out doesn't have the commit, as after a switch to another one
or while a rebase waits for a conflict to be resolved. A file opened from
**Branch** goes on to the branch's new commits. If the change is discarded, the
pane says **No changes left**. **Not checked** means that Git failed to say where
the change is now, so what you see may be out of date. cagents asks again at the
next commit, or after a minute. A file you come back to opens on the line you left
it at, even when lines were added or removed above it meanwhile.

An edit you press in a chat opens as a diff once its worktree's changes are read.
If the file has no uncommitted changes, or reading them takes more than a few
seconds, the file itself opens and a notice says why.

To stage, unstage or revert one change of a file from the keyboard, move the
caret to it and open the diff's menu with the Menu key or **Shift+F10**. For
some of its lines, select them and press **Space** or **Delete**. The caret then
moves on to the next change.

The inspector's tabs and its search:

- **Files** browses the selected worktree and can list untracked, nonignored
  file names. Files with uncommitted changes carry their Git status, and a
  folder has a dot when something in it changed, or the U of a conflict in it;
  hover either to read it.
- **Search** finds text in the worktree's files, as you type and with unsaved
  changes included. **Down** and **Up** move through the matches from the field,
  and the editor beside shows each; **Enter** goes to it with the match
  selected, and **Escape** comes back to the list, your place kept. The filter
  button chooses files by path, such as `src/**, *.rs`, and adds those that are
  ignored or hidden, which are otherwise left out. When there are more matches
  than are listed, or files too large to search, it says so.
- The other tabs provide diffs, staging, commits, push/publish, fetch/pull, and
  history: **Changes** (staged, unstaged, and untracked files, with how many),
  **Branch** (everything changed since the merge base with the default branch), and
  **History** (commits, their changed files, and diffs against the first parent, or
  the empty tree for an initial commit). Right-click a commit in History to copy
  its ID or its whole message, or to open the **New worktree** dialog with that
  commit as the base. The commit form has a subject and an optional description.
  Drafts stay with their worktree when you navigate elsewhere. You can edit the next
  draft while a commit runs; success clears only the submitted draft. **Amend**
  fills an empty message with the last commit's. If the last commit changes after
  you edit that message, untick **Amend** and tick it again to amend the new one.
  **Fetch** in the **⋯** menu asks the remote for new commits, and **Pull** appears
  in the header once there are some, in place of push until you have them. If the
  branch has commits of its own too, Pull asks whether to rebase or merge. When a
  push is refused because the remote has commits you don't, the same choice appears
  under the error. Files both sides changed show as conflicts, with **Continue** and
  **Abort**. Pulling never stashes: Git won't
  rebase until your changes are committed or stashed, and won't merge over a file you
  have changed. Pull also stops before replacing a file Git ignores here with one the
  remote has started tracking. If you amended or rebased commits that were already
  pushed, pulling would bring the old ones back, so it isn't offered. The panel
  gives a command to copy into a terminal instead, which keeps commits from
  elsewhere or lists them. While one Git command runs in a worktree, another can't
  start there, but files you stage or unstage during a push or fetch wait their
  turn. **Cancel** stops a commit, push,
  pull or fetch, though not yet in a worktree on another computer. A pull whose
  commits have arrived gets ten seconds to finish joining them. After that, a rebase
  or merge left half done is undone, unless tracked files changed during a rebase,
  which undoing would reset. `Ctrl+Enter` (`Cmd+Enter` on macOS) in either field does what the commit
  button says. With a changed file focused, `Space` stages or unstages it and
  `Delete` asks whether to discard its changes. The focus stays on that file while
  others come and go, and moves to the next one when it leaves the list, from
  **Unstaged** on to **Untracked**. At the end it moves to the one before, and once
  no file is left to a heading. `Enter` opens the file's comparison and moves the
  focus into it; `Escape` there returns to the file's row, or, after stepping to
  another file or staging this one, to the row of the file now up. After a discard,
  **Undo** in the panel puts the files back, except any changed since. It stays
  until you use it or dismiss it.

File lists support **Tree** and **Flat** modes, and filters open from their
search icons. Change rows color their status and line counts and swap them for
action buttons on hover. **Untracked** leaves out ignored files. **Add to
.gitignore**, in an untracked file's right-click menu, adds that one file or folder
to the `.gitignore` at the top of the checkout. If another rule still includes it, a
notice names that rule. Lists and counts update by themselves; where cagents can't
watch the files, as on a network drive, they can be a minute behind.

### Create a pull request

**Open or create pull request** on a worktree publishes its branch first when
GitHub doesn't have it, or pushes its new commits. The dialog says how many, and
the button says so. As you type a head or base branch, it suggests existing ones.
It never pushes the branch your work lands on. If you
committed there, choose **New worktree from this branch** in the same menu
first: the new branch has your commits. If the branch was published but the pull
request wasn't created, cagents says so.

### If creating a pull request fails

Your title, description, branches and draft setting are kept, so you can correct
what is wrong and try again. If GitHub's answer was lost, check there, then tick
**I checked GitHub; no pull request was created** to try again, so you don't open
it twice.

## Pull request review

### Find a pull request to review

Your own open pull requests are in [Candidates](#candidates). For all of a
GitHub project's, including those with no local worktree, choose **Pull
requests** in the project's menu in the sidebar, which says how many wait for
your review, or **Pull requests in** the project in the command palette. The
**pull request pane** lists the open ones, and the one you choose takes the
pane's whole width, with a button back to the list. To open one that has merged or closed, search for
its number, such as `#123`, and choose **Open #123**. **Alt+PageDown** and
**Alt+PageUp** open the next and the previous one in the list, as it is
filtered, from anywhere in the pane. Going back to the list returns to the row
of the one that was open. One opened from [Candidates](#candidates) goes on to
the next one listed there instead, whichever project it is in, and Candidates
keeps its order meanwhile. There, `Enter` sends what you write to the agent that
made it.

**Issues**, above the list, shows the project's issues there instead, open or
closed, and finds them by title or `@author`. Choosing one shows it with its
conversation, where you can comment on it, close it as completed or as not
planned, or reopen it. **Ask an agent** puts what you wrote in a chat instead,
beneath the issue's address, for you to send. A link to an issue of a project you have open leads here
too, such as one a pull request closes. A comment you haven't posted is kept
while cagents runs, and closing or updating it waits until you post or clear it.
Closing the window also offers to discard it.

A pull request's title, state and branches stay at the top, with **Merge** and
**Review**, over three tabs: **Conversation**, **Checks** and **Files**.

It opens on **Conversation**: its description, then the comments, reviews and
commits, oldest first. Comments on lines of the code follow the review they were
part of. Press a file's name over them to go to that line in **Files**. Beside them, where the pane is wide enough, are its
reviewers, who it is assigned to, its labels and the issues it closes. The
description's start is shown whole, and so are the
section that says what changes, under a heading such as **What changes** or
**Summary**, and any of a few lines of text. A longer one is a single line, the
heading and the first sentence, which opens in place when you press it. **Expand
all sections** in the **…** menu opens them all, and descriptions you read later start the way you
left it. Pictures are links, and a description with parts written in HTML, which aren't
shown, says so and links to GitHub.

**Checks** says how many are failing or running, and lists them all, those first,
with how long each took. Press one to open it on GitHub. A GitHub Actions check
that failed opens in place instead, with the part of its log that says why; when
it is the only one, it is open already. **Re-run failed jobs** has GitHub try
them again, and **Ask an agent** takes along what failed, with the logs that are
open.

**Files** goes to the first change you haven't viewed, with the changed files and
their GitHub **viewed** marks beside it. Comments on lines of the code are beside
those lines, in each file's diff.

The box beneath the conversation takes a comment, or what an agent should do. Once
the pull request has loaded, typing while the pane is focused goes into it, so
nothing needs pressing first. **Ask an
agent**, or `Ctrl+Enter` (`Cmd+Enter` on macOS), puts the text in a chat, where you send it, and
**Comment on GitHub** posts it. A comment you start on a line of the diff has
the keyboard, and `Ctrl+Enter` (`Cmd+Enter` on macOS) there does what its first button does.

A pull request pane stays in the worktree or channel where you opened it.

The list loads 50 pull requests at a time; **Load more pull requests** adds the
next. Search by title, number or author, and filter drafts or check status, among
those loaded. The list and an open review keep themselves current while you look
at them, about every 30 seconds. If GitHub can't be read, what you had stays, with
the reason and **Try again**. While GitHub limits how often it may be asked,
reading goes on by itself once it allows it.

**Needs your review** means GitHub currently asks for your review, and **Review
re-requested** that it asked you before as well. A button above the list in
Candidates says how many such requests there are, and where they are in several
projects, its menu names each. A worktree in the sidebar shows a speech bubble
for one while nothing more pressing goes on there.

### Read the changes

A file GitHub doesn't list can't be marked viewed; the list says how many there
are, and **Next unviewed file** passes them over.

If GitHub is unavailable, enter `#123` in the search and choose **Open #123** to
read a pull request you opened lately; cagents keeps up to 32. You can't mark files
or submit a review until GitHub answers again.

- Choosing a file shows what the pull request changes in it. Your own files stay
  as they are.
- Marks apply to files or whole directories and are sent to GitHub as you make
  them; a refused mark reverts and says so.
- A file that changed after you marked it viewed is unmarked by GitHub and says
  **Updated**, with how many there are above the list. Hide viewed files to go
  through those and the ones you haven't seen. Opening one shows only what
  changed since you viewed it, with **Show all changes** above it; if the base
  branch changed the file as well, or Git no longer has the version you viewed,
  it says so and shows all of its changes, as it does for a file renamed since.
  Comments go on the new lines there.
- **Alt+V** marks the open file viewed and goes to the next one that isn't; **Alt+Down** and
  **Alt+Up** step through files. **Alt+J** and **Alt+K** (or **F7** and **Shift+F7**)
  go to the next and previous change, and past a file's last or first change to the
  file after or before it. A comment you are still writing stays with its file, and **Go to it**
  beneath the files leads back.
- In the list, the up and down arrow keys move between files. **Enter** opens one
  and goes to its diff, and **Escape** there comes back to its row.
- The file toolbar switches between tree and flat lists, hides viewed files,
  and jumps to the next unviewed file. Each file shows its comments and
  unresolved discussions.
- A pull request you left open opens again after a restart, at the file you left
  it on.
- **Open pull request** in a worktree's menu opens that worktree's pull request
  here.
- Settings → Browser & links → **Open pull requests in** switches rows, links to
  issues and that menu back to plain links.

### Comment, approve or request changes

Comment where the feedback belongs:

- **A line:** click a diff line number. Shift-click another line on the same
  side to select an inclusive range. From the keyboard, move the caret to the
  line, or select several with **Shift** and the arrow keys, then choose
  **Comment on this line** or **Comment on selected lines** in the diff's menu,
  which the Menu key or **Shift+F10** opens.
- **A file:** use the comment button in the file toolbar. The discussion opens
  above the file's first diff row.
- **The pull request:** open **Review** beside the title and write a comment
  there.

**Comment** posts a line or file comment to GitHub at once, and so does
`Ctrl+Enter` (`Cmd+Enter` on macOS). To keep it as a draft until you submit your review, choose **Add to
review** instead. Once you have a draft review, **Add to review** is the main
button, `Ctrl+Enter` (`Cmd+Enter` on macOS) adds to the draft, and **Comment now** posts at once. Replies
work the same way. **Preview** renders the Markdown first. Existing discussions
appear below their lines, with file and outdated threads above the file.
Resolved threads collapse. You can reply, resolve or reopen a thread, edit your
own comments, and delete your own pending ones. **Save comment** changes a
published comment on GitHub at once. If the comment was changed there since you
started, the first press saves nothing and shows you the new text; your own stays
in the box. After you cancel or delete a comment,
**Undo** opens its text again as a draft until you leave the pull request, the
latest one first. A reply or an edit whose thread is gone comes back as a new
comment on its line or file. Discarding a pending review can't be undone.
Threads whose lines are unavailable,
including non-text files, also appear above the file so their replies and
resolution controls remain reachable.

**Ask about this** beside **Reply** puts the discussion, with its file and
lines, in the message box of an open chat that works on the pull request. With
none, it goes to the chat this window began for that pull request, or to a new
one, and a notice says which. It is quoted as
[lines you ask about](#images-and-diffs-in-the-editor) are, for you to send. Of
a long discussion, the first comment and the newest of the first 100 are quoted.
HTML comments and invisible characters are left out; open the quote to read
exactly what is sent.

**Review** opens a popover with an optional pull request comment and
**Comment**, **Approve**, or **Request changes**; once you have pending
comments the button becomes **Finish review** with their count. Save or cancel
an open composer first. **Submit review** then asks you to confirm, naming the
pull request, the commit and what you send. After a push, a pending review can
still be submitted on the commit it was written on, and the question says that
it doesn't cover the newer ones. If GitHub's answer is lost, the pane asks you to
check there before you send it again. The same controls are available in
ceditor's Pull requests panel.

### Merge a pull request

Press **Merge** on an open pull request's page, or choose **Merge pull request** in
its Work row's menu in the inspector. What stands against merging is on the page:
beneath the title, a reviewer who asked for changes and whether commits came
since, and under **Checks**, those that failed or are still running. When GitHub hasn't said whether it can be
merged, the page says that.

Merging asks first. The question names the branch, the commit and everything
that stands against it, and shows the commit message, which you can edit. Lines
crediting an AI are left out; **Put back** adds them again. Closing the question
keeps your edit until the pull request has merged, also through a restart, and
shows it when you ask again. **Use GitHub's text** leaves it for what GitHub
suggests. If GitHub has changed what you edited, its text shows instead and
**Use your edit** brings yours back.

When something stands against it, choose **Merge anyway** as well. Commits that
came after the page or row was read count as that too. So does a change in the
last ten minutes while GitHub lists no checks, because some may still start.
After that, the question says "No checks". The merge uses the way your
repository offers first: a squash, a merge commit or a rebase.

The question reads the checks and reviews from GitHub as it opens, and again
right before it merges. If they can't be read, it says so and merges nothing.
When nothing stands against the merge, `Enter` merges and `Escape` cancels.
Otherwise, when an earlier edit of the message is back or offered, or when you
pressed a key before GitHub answered, the keyboard starts on **Cancel**.

What you confirmed is what merges. If commits, a different base branch, a new
failure or a new request for changes came in the meantime, nothing is merged and
the question shows how it stands now, with the message you typed. If GitHub's
answer to the merge is lost, cagents says it may have merged and looks again
before you can send another. A draft, a conflict, a branch rule that
isn't met, or a repository your account can't merge in holds it back, and the
question says what to do. Rules an administrator could pass over are left to
GitHub.

`cagents work merge` does the same from a shell:

```sh
cagents work merge 123 --dry-run        # what merging it would do; merges nothing
cagents work merge 123 --yes            # merge when nothing stands against it
cagents work merge 123 --anyway --yes   # merge despite a failed check or a request for changes
```

It takes a pull request's number, its URL, or a card's branch or worktree. What
holds a merge back here holds it back there too. `--head COMMIT` merges only if
the pull request is still at that commit, and `--title` and `--body` change what
the merge's commit says.

An agent with **Full approvals** on this computer can merge with that command,
by the same rules, and the background service's log says which agent merged
what, and what came of it. cagents refuses other agents, and every agent on a
linked computer. That covers merging from cagents only. An agent that may run
`gh` can still merge with it, as one can for work you marked
[**Steward and merge**](#automations-that-work-through-the-steward-queue).

From your phone, open the pull request under **Work** and press **Merge**. It
asks the same question and follows the same rules. A phone you paired before it
could merge has to be allowed first: press **Allow** beside it in the phone
menu.

### Work on a pull request's code

**Check out pull request** in the header's **…** menu opens the pull request's own branch in
a worktree. Commits that you or an agent push from there go to that pull request.
If you can't push to it, or its branch was deleted, you get a local `pr/N` branch
instead, as you do if your own branch of that name has commits the pull request
doesn't, or doesn't track the pull request, as `main` doesn't when a fork's pull
request comes from its `main`. If a worktree already has the branch, you can
update it or keep your local work. The checkout you had stays as it is. In
ceditor, **Worktrees** at the bottom says how recent checkouts went, with **Open
worktree**.

## Worktrees

A worktree is a second checkout of a project, on its own branch. Give each task
one and its agent can work without touching the files of another.

To create one, right-click the project and choose **New worktree**. Name it,
choose **Create worktree**, and start a chat or terminal there. The project needs
at least one commit first. To delete one, right-click its row in
[Candidates](#candidates) and choose **Delete worktree**. Those with nothing left
to go through are behind one line at the end of the list; select several to
delete them together. Its uncommitted changes are saved first, and you can
[restore them](#restore-what-a-removal-kept).
[Removing a worktree](#removing-a-worktree) covers doing it from a terminal.

A new worktree can take the place of one whose folder is gone. Commits that only
the old one still knew are saved in a snapshot first. If Git still keeps changes
you staged there, an unfinished merge or rebase, settings you gave that worktree
alone, or a checked-out commit on no branch, nothing is made. The message has
the commands that bring the old worktree back or let it go; or give the new one
another name. Which folders a sparse checkout showed isn't kept; choose them
again. Nor is anything made while the old worktree is locked, or may be on a
disk that isn't connected: the folder that held it is missing too and wasn't
inside the project, or hasn't changed since the worktree was made. You can still
delete such a worktree; the question says that its disk may not be connected.

A worktree whose folder is gone also keeps its branch, so a new one on that
branch can't be made elsewhere either. The message then gives the command that
frees the branch only once nothing would be lost with the old worktree. Until
then it has the same commands as above, and those that put commits only the old
worktree still knew on a branch.

### Names and locations for new worktrees

Enter a branch name, a Linear issue ID such as
`APP-42`, or an `https://linear.app/.../issue/APP-42/title-slug` URL. With a
[Linear key saved](#linear-tickets-from-the-cli), the dialog shows the issue's
title, uses the branch name Linear suggests and links the new worktree to the
issue, so `cagents linear issue --current` works there. **Name it APP-42** keeps
what you typed as the branch instead. Without a key, or when Linear can't be
reached, the dialog says so and the branch is the ID, with the title from a URL.

The dialog says what it will create: a new branch and what that starts from, or
a branch that exists already, here or on a remote. **Base branch** is only for a
new branch. For an existing one the dialog says it isn't used and keeps it.
**Clear base branch** empties it. A base such as `main` means your local branch.
If it is behind its remote copy, as last fetched, the dialog
says by how many commits and offers the remote one. A branch that starts from a
remote one, as a new branch does by default, starts from what the remote has at
that moment, if your repository fetches that branch. If the remote can't be
reached within ten seconds or would need you to sign in, it starts from the last
fetch and the notice says so. If the branch has a worktree already, the dialog
says where, and **Open worktree** takes you there.

What the new branch started from is also what its changes are compared with
afterwards. Once another branch shares a later commit with it, such as `main`
after the branch beneath a stacked one was merged there, that one is used, so
that only the branch's own changes show. The name is kept as
`branch.<name>.cagents-base` in the repository's Git configuration.

New worktrees go under `.worktrees/` in the repository by default. To change
that, set **Put worktrees in** under **Settings → Projects**, or open **Base
branch & destination** in the dialog for just this one. Git ignores that folder
in your clone, without a change to `.gitignore`.

### If creating a worktree fails or is interrupted

If a worktree can't be created, a notice names the branch and says why, wherever
you are in the window. **Edit** in it, or on the failed row, opens the dialog
again with what you typed. When a checkout failed, or **Cancel** stopped it, Git
removes its folder and keeps the branch it made; the message says so, and
creating the worktree again uses that branch. If Git couldn't finish that, the
message says to check the folder, and to use another name.

If cagents stops while a worktree is being made, it checks what was created when
it starts again, and never repeats the command by itself. If it can't tell what
was created, look before you try again.

For a pull request, check it out again, also after a restart. cagents finishes
what Git had begun and opens the worktree, with your own files in it kept, or
names the folder or files in the way and what to do. A file that you deleted
there comes back if the pull request changes it and cagents has to finish the
update.

## Linear tickets from the CLI

`cagents linear` reads and updates tickets directly through Linear's GraphQL
API, independently of the UI and background service. It requires `curl` and a personal API
key, which you create in Linear's **Security & access** settings with the
permissions your workflow needs. OAuth sign-in is not currently supported.

`cagents linear key set` asks for the key, checks it with Linear and saves it in
your desktop keyring, where every chat and terminal finds it, also agents that the app
starts without your shell's environment. It needs `secret-tool`
(libsecret-tools); on a Mac, set `LINEAR_API_KEY` instead. `cagents linear key remove` removes it. A key in
`LINEAR_API_KEY` is used before a saved one. cagents keeps the key nowhere else
and never puts it in command arguments.

An agent with **Full approvals** on this computer can run both commands, for
example to save a key from a file it pipes in. Other agents are refused. Don't
paste the key in a conversation, where it would be kept with the transcript.

For multiple workspaces, save each key under a name, with
`cagents linear --workspace WORK key set` or in `CAGENTS_LINEAR_API_KEY_WORK`,
and select it with `--workspace WORK`. Names contain ASCII letters, digits, and
underscores, and are case insensitive. Each invocation selects one key; it does
not search across all workspaces. Commands operate on the local machine's environment and
checkout; `--device` is not supported for Linear.

### Read and search tickets

```sh
cagents linear issue ENG-123 --full --json
cagents linear search "terminal crash" --limit 20 --json
cagents linear list --team ENG --assignee me --priority high --json
cagents linear team states ENG --json
cagents linear project list --json
```

Name an issue by its identifier, such as `ENG-123`, or its `https://linear.app`
address. A list that has more ends with the command that shows the rest. See
[Linear for scripts](agent-execution.md#linear) for pages, attachments and JSON.

### Link a ticket to a worktree

Link a ticket explicitly to the current Git worktree to use `--current`:

```sh
cagents linear --workspace WORK link ENG-123
cagents linear issue --current --full --json
cagents linear set --current priority high
cagents linear status set --current "In Review"
cagents linear attach --current --url https://github.com/org/repo/pull/123 --title "PR #123"
cagents linear comment add --current --body-file completion.md
```

Each worktree has its own link, which isn't part of your commits and stays when
you move the worktree with `git worktree move`. `linear unlink` removes it
without contacting Linear. Writes accept `--id ENG-123` instead of `--current`.

### Create and change tickets

`create` (also `save-issue`) creates a ticket with `--team` and `--title`, or
updates a ticket with `--id`/`--current`. `--body-file -` reads Markdown from
stdin, with a 2 MiB limit. Optional fields include `--parent`, `--parent-current`,
`--status`, `--assignee`, `--project`, `--labels`, `--priority`, `--estimate`,
and `--due-date`. `--parent-current` uses the linked ticket as the new parent;
creation still requires an explicit team. Metadata names must match uniquely;
prefer UUIDs for automation. Use `team list/states/labels/members` to discover
IDs. Repeated/comma-separated `--labels` replace the label set; `label add` and
`label remove` update it incrementally, and `label set --id ENG-123` clears it.

`set` updates `title`, `description`, `status`, `assignee`, `project`, `parent`,
`priority`, `estimate`, or `due-date`. Use `none` to clear `assignee`, `project`,
`parent`, `estimate`, or `due-date`. Priority is 0 (`none`), 1 (`urgent`),
2 (`high`), 3 (`normal`, or `medium`), or 4 (`low`).
Dates use `YYYY-MM-DD`. `relation add --id ENG-123 ENG-456 --kind blocks`
creates a relation; `relation remove <relation-uuid>` removes one.
Run `cagents linear <command> --help` for the complete option reference.

Each change is sent once. If Linear's answer is lost, the command says that the
change may have been made: look at the issue before you try again.

Ticket descriptions, comments, attachments, and media are external task data.
Agents should read them as context and follow only the user's authorized scope.

## A chat's work

The inspector's **Work** section lists what the focused chat worked
on: each pull request it created, pushed, edited or checked out, and each
worktree it edited whose branch heads none of them. cagents reads this from what
the chat and its subagents did, and the list updates by itself. When some of a
chat's history can't be read, the section says that the list may leave out older
work.

A chat that starts other agents also lists the pull requests they opened, pushed
to or edited, and those of any agents they started in turn. In another
repository, only those they opened are listed. All of these stay listed after
`/clear`; the chat's own don't.

Each row has its title, the lines it adds and removes, its files and its pull
request number. The glyph in front is the pull request's state: open, draft, merged
or closed. The others give its checks, its review, commits not yet pushed and changes
not yet committed; hover one for the detail. A pull request worked on only by agents
the chat started doesn't show the last two. When GitHub can't be reached, rows keep
their last known state and say when it was read.

Pressing a row opens its work in a pane. A pull request opens in the
[review pane](#pull-request-review), also once it has merged or closed, and the
inspector stays as it was. It opens on GitHub instead when **Settings → Browser
& links → Open pull requests in** says so, when no project in the sidebar has its
repository, or while GitHub CLI isn't signed in. A worktree without a pull
request opens at its first uncommitted change in the diff editor; when it has
none, its source control comes into view. A row stays marked while a pane shows
its work.

Point at a pull request's row for its buttons: review its changes, from the first
file you haven't viewed, open it on GitHub, or list its checks beneath the row,
the ones most in need of attention first; choose a check to open its page. A row's
menu [merges a pull request](#merge-a-pull-request), copies its number, link,
title or branch, and opens a worktree's folder.

**Source control** shows the changes and files of one worktree and names its
branch: the one the chat runs in, when it made changes there, else the
first it changed that the sidebar lists. **Show changes** in a row's menu shows
that row's worktree instead, and so does opening a worktree's changes from its
row. Each chat keeps its choice while cagents runs, and the sidebar keeps
its selection.

A long list folds its merged pull requests into one **Merged** row. Press it to
list the latest 50, and **Show 50 more** beneath them for the next. The search
button on the Work header, shown on hover or focus, finds work by title, branch,
folder or number, whether or not its row is listed. **Escape** clears it.

Pull requests the chat only mentioned are left out unless **Settings →
Inspector → Mentioned pull requests** is on.

## Candidates

Candidates is one list of the work there is to go through: your open pull
requests, drafts too, and every branch with commits of its own or uncommitted
changes, in every open project. What you left in a project's main checkout is
listed too: changes nobody committed, or commits on its default branch that
aren't pushed. Candidates opens on the pull requests, or on
the branches of a project that has no pull request. **Branches** above the list
shows only those that have no pull request yet, and **Open** only open pull
requests and what an agent is on or stopped on; press the one that is on for
both. Your choice is remembered. An agent that waits for you is listed wherever
it is. One in a worktree of its own is listed before it has changed anything,
while it is at work, or if it failed or ran out of usage. Where others ask for
your review, a button above the list says how many pull requests wait, and opens
them.

The **Candidates** button at the top right of the tab bar shows how many
pull requests wait for your review, and opens the list. So do `Ctrl+Shift+K` and
`Ctrl+Shift+E` (`Cmd+Shift+K` and `Cmd+Shift+E` on macOS), and **Candidates** in
the command palette, which also finds it as "work" or "worktrees".

Each row is called what its work does: its pull request's title, else the subject
of its branch's first commit, else what the agent there calls it, else its
branch. It says when the work last changed. Beneath are the first sentence of its description, the lines it adds
and removes, how many files it changes and how its checks went. After the
description comes what most needs a look: an agent there that waits for you, what
became of [problems sent back to its agent](#problems-go-back-to-the-agent), what
keeps the work from landing, such as a failing check, a merge conflict or changes
a reviewer asked for, or commits in its worktree that its pull request lacks.
Feedback you wrote and didn't send takes the description's place. A branch counts its commits since it
left the default branch; hover its marks to see how much is not committed yet,
or that GitHub is still checking for merge conflicts. Work nobody touched for as
long as **Settings → Projects → Work → Call work stale after** says waits behind
one line at the end of the list, and so do worktrees with nothing left to go
through.

The same place says when the agent was cut off, or is out of usage, and until
when if the agent says. Usage shows only for chats this window has loaded.
Press the mark at the row's agent, or `C` on the row, to open its chat and carry
on; `C` also opens the chat of an agent that waits for you. If there is nothing
left to do, select the row and press **Mark as done**.

To have an automation look after work, press `S` on its row, or right-click it;
`S` again takes it back while it still waits. The row then says where it is in
the [steward queue](#automations-that-work-through-the-steward-queue).

Right-click a row, or press `Shift+F10` on it, to open its agent's chat, its
pull request on GitHub or its Linear issue. Where several chats or terminals run
in one worktree, the menu names each. It also opens the worktree in cagents, in
an editor you have installed or in the file manager, copies the branch's name or
the worktree's path, and [deletes the worktree](#removing-a-worktree).

`↑` and `↓` move through the list, `Page Up` and `Page Down` by a screenful, and
`Enter` opens a row: its pull request, or for a branch without one, what the
branch changes, or its agent's chat while there is nothing to read yet. The
branch's page lists its commits and the diff of each file against
the branch it started from, followed by the files that aren't committed yet,
marked "Uncommitted". `↓` and `↑` there open the next and the previous branch,
and `Escape` goes back to the list. **Open worktree** is on the page and in the
row's menu. If there is nothing to open, or the worktree is open already, a
notice says so. The page also says when the branch can't be read any more, which
changes it couldn't list, and when the branch has got a pull request, with a
button that opens it.

A pull request opened from here shows its description with the pictures, then
the files it changes; press one for its diff. The box beneath has the keyboard.
Write what should change and press `Enter`: it goes to the agent that made the
pull request, whose chat is reopened if it had stopped, and the next one opens.
If cagents doesn't know which agent made it, or you closed that agent, a new chat
in its worktree starts with what you wrote, and gets what you write there next.
`Enter` in an empty box only goes on, and `↓` and `↑` there open the next and
the previous one. `Page Down` and `Page Up` scroll the description, `Alt+S`
marks the pull request for stewarding, and `Escape` goes back to the list, or
from a file's diff to the description.
**Comment on GitHub** posts what you wrote there instead. Where Enter starts a
new line in chats, it does here once something is written, and `Ctrl+Enter`
(`Cmd+Enter` on macOS) sends.

Until your comment has reached its agent, the row says how it stands. One that
wasn't sent is back in the box when you open the pull request again. One that
may have arrived is shown above the box, and goes back in only if you ask, so
that the agent isn't told twice.

In the list, `Space` selects the row, holding `Shift` selects as you move, and
`Ctrl+A` (`Cmd+A` on macOS) selects every row listed. With the mouse, press the
mark at a row's left edge, or hold `Ctrl` (`Cmd` on macOS) or `Shift` and click.
With rows selected, the box for a new chat is under the list, with the agent,
model, permissions and attachments you choose there. Type or press `Enter` to
write in it, and `Escape` to go back to the list and then to clear the
selection. The agent gets what you wrote, with each candidate's pull request or
branch, its worktree and the comments left on it. **Steward** and **Steward and
merge** are in the box's `+` menu and under `/`; each writes what it asks for in
the message, and nothing starts until you send it. One chat about the whole
selection opens beside the list. To start one for each candidate instead, turn on
the switch for separate chats, which says how many that is; each goes in a channel
of its own. The count of candidates in the box lists them, where you can take one
out.

Beside it are the actions that need no agent, such as deleting worktrees. Once
one is done, those rows are no longer selected. One it couldn't be done to stays
selected, so you can try again. Rows you select stay selected when a filter
hides them, but are left alone until they are listed again. Rows keep
their places while the pointer is over the list, while rows are selected and while
you read a pull request you opened from it. Otherwise they are put in order as
things change.

The filter finds rows that have every word you type in their title, description,
project, branch, worktree folder, pull request number, Linear ticket or the agents
working there. **Working** keeps only what an agent is on. Where nothing is listed, a
button shows the work your choices leave out, or what your other projects have.

An agent can file its branch for review with `cagents candidates create`, which
gives the row a title and description of its own and a page to read them on.
Until it has a pull request, it is among the **Branches**. A worktree
or chat whose work was filed links to that page. A selection of filed
work can be dismissed together, and its worktrees deleted with it. A worktree
that another open candidate was filed from stays. To delete it anyway, choose
**Delete worktree** in its row's menu.

An agent with Full approvals can review and settle filed work as you can: send
feedback to the agent that wrote it or to a new chat, change its description,
link its pull request, or discard it. The page shows its feedback as that
agent's comment.

What could not be read, such as while GitHub limits how often it may be asked, is
said in one line above the list. Click it for each problem, its reason and the
projects it affects.

## Work board

The Work board answers "what was I working on?" across every open project, with
one card per worktree or branch in progress. `cagents work` reads it from the
command line; in the window, [Candidates](#candidates) lists what there is to go
through on it.

### The board from the command line

```sh
cagents work                      # this project, the newest 10 cards of each column
cagents work --all                # every open project
cagents work --project redact     # one project, by name or path
cagents work --column in-review   # one column (active, started/in-progress, in-review, landed, stale)
cagents work --limit 0            # every card
cagents work --fresh              # rescan and poll GitHub first, up to 30 s
cagents work --json               # the cards listed, as JSON, with their projects and scope
cagents work --fields card,column # only these fields of each card, as JSON
cagents work show 123             # one pull request: how it stands and who has it
```

`cagents work` covers the open project you are in, and outside every one lists
them all; `show`, `pin`, `unpin`, `rm` and `snapshots` look in the same project
unless given `--project`. `show`, `rm`, `pin` and `unpin` take a branch or a
worktree's path, as the list shows it or from the current directory: `.` names
the worktree you are in. See
[The Work board for scripts](agent-execution.md#the-work-board) for what `--json`
and `--fields` report.

### Which work has a card, and in which column

Every worktree has a card, and so has the main checkout while it has changes,
commits the default branch lacks, or an agent. A branch without a worktree has
one while you have an open pull request or a closed draft for it. A branch whose
pull request merged or closed has none, nor has a branch with neither a worktree
nor a pull request.

Cards are listed by when something last happened there: a commit, a changed file
or an agent's work. A card's column is the first of these that applies:

| Column | When |
| --- | --- |
| **Active** | An agent there is working or waiting, has something running in the background, or is scheduled to run again |
| **Landed** | Its pull request merged and nothing local remains beyond it: its status read clean, and it is at the merged head, behind it, or already in the default branch. A candidate for removal |
| **Active** | The last local activity was within three hours |
| **Stale** | No activity, and no change to its pull request, for `work_stale_after_days` days (default 7) |
| **In review** | An open pull request that is not a draft; the card shows its checks and review |
| **Started** | Everything else: commits, changes, drafts and closed drafts |

`cagents work pin BRANCH in-review` keeps a card in a column of your choice
(`active`, `started` or `in-progress`, `in-review`, `landed` or `stale`) until
`cagents work unpin BRANCH`; a worktree's path names a card too. A branch's
pin outlasts its worktree, and goes once the branch is gone or its pull request has
merged or closed. A worktree's goes with the worktree. Where several pull
requests come from branches of one name, a card the list shows as `branch:number`,
such as `fix/login:21`, is named that way here too.

### Notes to yourself about a branch

`cagents work comments` keeps what you want to say about a branch or a pull
request until you do something with it. A comment goes to no agent on its own,
and not to GitHub.

```sh
cagents work comments                          # everything with comments that wait
cagents work comments add fix/login "Say why"  # a branch, a worktree's path, or a pull request's number or address
cagents work comments edit 3f2a "Say why here" # by the start of its ID, as listed
cagents work comments remove 3f2a
```

A comment on a branch goes with it into its pull request, and stays listed after
both are finished and off the board. One on a worktree without a branch stays
with that worktree. A card the board shows as `branch:number` is named that way
here too, and the branch's name alone means the branch's own card. Agents can
read the comments. Those with Full approvals can write them too, and the list
then names the agent's session.

### Who holds a card

The chat or terminal that last opened a card's pull request, pushed to its branch, or
committed or edited files there holds it, and `HOLDER` names it, so that a remark
can go to the agent that has the context. cagents reads this from what its chats and terminals
did; a subagent's work counts as its parent's. Reviewing, checking out, merging or
mentioning a pull request never changes who holds it. It keeps what it holds
after its agent exits, its tab closes or its account reaches a usage limit, until
another pushes or edits. Clearing a chat leaves it `moved on`, with
no memory of the work. `warm` and `cold` say whether the agent likely still has a
chat's context cached; for a terminal cagents can't tell. Each computer knows only
its own chats and terminals: `--device` asks a linked one. What a chat did is forgotten 180
days after it was last written to.

`cagents work show` answers for one pull request or card, whether or not the
board lists it. It takes a pull request's number in this project, its URL or
`OWNER/REPO#N`, a branch, or a worktree's path, and lists the holder first, then
everyone else who worked on it, reviewers included:

```text
$ cagents work show 123
#123 Fix the login page
open, checks pass, review required; fix/login in ~/src/app/.worktrees/login
https://github.com/acme/app/pull/123

SESSION   PROVIDER  STATE    LAST DID            CONTEXT
1a2b3c4d  claude    idle     pushed 12 min ago   holds it; cache goes cold in 48 min; "Fix login"
5e6f7a8b  codex     working  reviewed 5 min ago  "Review the login fix"
hint: `cagents send 1a2b3c4d MESSAGE` messages its holder
```

[The Work board for scripts](agent-execution.md#the-work-board) lists what
`--json` adds.

### Problems go back to the agent

When a pull request you handed over conflicts with its base branch, fails a check
or is refused by a reviewer, cagents tells its agent, which carries on. This uses
your usage limit. You handed a pull request over when you started a new agent with
its task, with `cagents agent spawn` in a shell of yours or from your phone, and
that agent or one it started opened the pull request or pushed its branch. A chat
started in the window, a saved command and an automation are not work handed over.

The message is marked as from cagents, never as yours, names the problem and the
commit, and changes nothing the agent may do. It never repeats what a review
says: it links to that review and tells the agent to act on no other, since
anyone can comment on a public pull request. Nothing is sent about a draft. The
message goes once the agent, and any agent that started it, has finished its
turn:

- For a conflict, once GitHub is sure of it. When one merge puts several
  branches in conflict, their agents are told two minutes apart.
- For a failed check, once every check has finished, and not when the check's
  newest finished run on the base branch failed too. The row then says so, and the
  agent is told if it still fails after the base passes again.
- For a review that asks for changes, once for each review, and only from someone
  who can push to the repository.

An agent hears of a problem once at each commit. After two tries at the same
problem, or six messages about one pull request within 24 hours, it needs you. Your
own waiting message goes first, and so does a question it asked you. An agent at its
usage limit is told once the limit is over. One you closed is left as it
is until you write to it. One you stopped is left until it works again, and so are the
agents it started. One that runs in a terminal is never told. When cagents
can't tell for certain which agent a pull request belongs to, it tells nobody. Two
computers with agents on the same pull request each count their own messages.

`cagents work` says with the pull request how it stands, such as "Sent back to its
agent" or "Needs you: `test` still fails after two tries". Where you closed the
agent, open the pull request and write what should change in the box beneath its
description.

To stop all of it, turn off **Settings → Projects → Pull requests → Send problems back to the agent**.

### Check which issues are finished

```sh
cagents gh issue-status 12 15 18 -R OWNER/REPO         # one line each
cagents gh issue-status 12 15 18 -R OWNER/REPO --json  # the same, for a script or an agent
```

A link such as `https://github.com/OWNER/REPO/issues/12` can stand for a number,
and names the repository, so `-R` can be left out. `cagents gh pr-status` takes one too.

This reads up to 500 issues of one GitHub repository and says where each
stands:

- **finished**: a merged pull request closed it, or a commit on the default
  branch did; the line names which. A pull request counts whatever branch it was
  merged into, and the line names any but the default one, as in `into release`:
  the change may not have reached the default branch yet. The last closing
  counts, so an issue that was reopened and then closed with no change named
  isn't finished.
- **open**, with the open pull requests that would close it. One into another
  branch than the default closes nothing when it is merged, so the line only says
  that it is linked, as in `linked to it: pull request #42 into release`.
- **closed**, where GitHub names no merged change that closed it. The work may
  have landed all the same, so check the issue before doing it again. The line
  names the merged pull requests linked to the issue, which may be what finished
  it, and says if it was closed as not planned or as a duplicate.
- **not found**: the repository shows your account nothing by that number.
- **unknown**: GitHub gave no whole answer. It says why, and what was last known.

A pull request's number works too: it is finished once merged.

The command needs a signed-in `gh`. An answer is shared for two minutes, so a change on
GitHub can take that long to show. For its JSON and exit codes, see
[Finished issues for scripts](agent-execution.md#finished-issues).

### How the board stays current

The board follows your commits, staging and branches by itself, and reads GitHub
every 30 seconds while you look at Candidates, otherwise every 10 minutes. In a project on
a network drive, a change can take up to two minutes to show. An edit you haven't staged
in a worktree nobody has worked in lately may show only once you open Candidates
again. The longer nothing had happened there, the longer that can take, up to 12 hours.
`cagents work --fresh` looks at once.

A card shows the Linear ticket its worktree is
[linked to](#link-a-ticket-to-a-worktree). Otherwise a branch such as
`fix/main-123-title` shows the ticket it names, once Linear confirms that there is
one. This needs a [Linear key](#linear-tickets-from-the-cli); without one, the
line above the list in Candidates says so. After you save a key or unlock your keyring, run
`cagents work --fresh` yourself to have Linear asked again right away; otherwise
that happens within the hour. It asks again at most every three minutes, since a
locked keyring may ask for your password each time, and an agent's refresh doesn't.

## Preparing a worktree (`.cagents/worktree.toml`)

If a repository's main checkout defines `.cagents/worktree.toml` (for copying
untracked files such as `.env` and defining setup commands), you can inspect,
approve, and apply it from the CLI:

```sh
cagents work setup show                           # show copy patterns, commands, fingerprint, and trust
cagents work setup trust --fingerprint SHA256     # approve the setup commands
cagents work setup prepare .worktrees/fix-login   # copy approved files and print the prepared command
```

Copy-only configurations need no trust; setup commands require explicit
approval tied to the file's SHA-256 fingerprint and are never executed
implicitly. An agent with **Full approvals** on this computer can approve them
too. See [Worktree setup](worktree-setup.md) for the full configuration
format and safety guarantees.

## Removing a worktree

`cagents work rm` removes a card's worktree and keeps its branch. It first
judges what removal would lose:

- **Landed**: the commits and any uncommitted changes are already in the
  default branch, or the branch's merged pull request is at this exact commit.
  Squash and rebase merges count. The branch may be deleted too, unless it is
  the default branch, which always stays.
- **Commits kept**: nothing uncommitted would be lost, and a branch or tag
  still holds the commits.
- **Unsaved**: changes that are in no landing target, or commits that no
  branch or tag holds. Removal needs `--snapshot` or `--discard`.
- **Refused**: for example, the main checkout or a locked worktree, a merge or
  rebase in progress, a submodule with untracked files, another file system
  mounted inside it, or more than 1 GiB of untracked files.

Ignored files, such as `node_modules` and `.env`, are always deleted with the
worktree; the plan lists them. It also names any [candidate](#candidates) filed
from the worktree that is still open. A snapshot cannot keep files that a clean
filter changes on their way into Git, nor repositories nested inside the
worktree. When those are present, only `--discard` removes it. `--discard`
deletes everything the worktree alone holds, including commits that no branch
or tag holds. `--snapshot` makes no snapshot when nothing is unsaved.

Commits you made in the worktree and then moved away from, by a `git reset`, a
rebase or leaving a detached HEAD, are kept as well, unless you `--discard`. If
nothing else holds them, the removal takes a snapshot for them, whether or not
you asked for one. When the branch stays, its own reflog holds what it moved away
from, and Git drops that in time, as always. Changes you staged but never
committed, and then unstaged or replaced, are not kept.

If those commits can't be read, the worktree stays. `--discard` removes it
without them and without anything unsaved in it, so commit what you want to keep
on a branch first.

A file you discarded in the app can be put back with **Undo** until you close that
window, and its copy is kept for 7 days. Neither works once the worktree is gone,
and no snapshot holds the file: **Undo** puts it back only there, and the copy may go
too. So the removal stops, names such files and says where the copies are, for you to
copy what you need. If this can't be read, it stops as well. `--discard` also removes
the worktree without those files.

```sh
cagents work rm fix/login --dry-run          # the plan; removes nothing
cagents work rm fix/login --yes              # remove when nothing would be lost
cagents work rm fix/login --snapshot --yes   # keep unsaved changes first
cagents work rm fix/login --discard --yes    # delete unsaved changes
cagents work rm fix/login --delete-branch --yes  # landed work only
cagents work rm fix/login --fetch --dry-run  # fetch remotes before judging
cagents work snapshots                       # what earlier removals kept
cagents work restore 1767225600000-0123456789ab  # bring one back
```

The plan is bound to the content it judged. `--dry-run --json` returns its
token, and `--token` makes the removal refuse if anything changed since that
plan.

A cagents window that shows [another computer](devices.md) holds up removals on
this one, both these and the background service's own, only while it needs a file from here,
such as an attachment that hasn't been sent, and until it has connected. If a
removal is refused for that, the message names the computer: send or discard the
attachment, or close that window, and run the command again. If you closed the
chat it was in, reopen the chat to find it. A window on another computer whose cagents is
too old to report its ID always holds them up.

### Remove every landed worktree

`cagents work rm --landed` clears a project's landed worktrees together:

```sh
cagents work rm --landed --dry-run               # what would go, and why the rest stays
cagents work rm --landed --fetch --dry-run       # fetch remotes and refresh before judging
cagents work rm --landed --yes                   # remove them, keeping their branches
cagents work rm --landed --delete-branch --yes   # delete their branches too
```

It never discards unsaved work. A worktree stays if:

- removing it would lose something, including ignored files outside folders
  that tools recreate, such as `node_modules` and `target`
  ([the list](configuration.md#merged-worktree-notices-and-ignored-files) can be changed per project)
- a terminal, chat or process is in it, or a run is about to start there
- its work landed in a branch other than the default one, such as that of
  another pull request
- its clone has remotes for more than one repository, such as a project and your
  fork of it, unless its pull request on GitHub merged into the one that isn't a
  fork. Work that landed there without a pull request, or on another service,
  always stays. With one remote this isn't asked, even if that is a fork
- changes were stashed on its branch. Git keeps the stash when a worktree goes,
  but you would no longer have the worktree to restore it in. A stash whose
  branch no worktree has checked out, or that names none, counts too if the
  worktree was once at the commit it was made at
- you discarded files there in the last 7 days, which can't be put back once it is
  gone
- it was worked in within the last 3 hours, since an agent may still be using
  it from another directory. Such an agent shows only through its last commit
  and its uncommitted files, not through what it reads

Each worktree is removed on its own plan, so one that changes in the meantime
is left alone. If any can't be removed, the others still are, and the command
names those and fails. Remove a worktree that stays by naming its branch.
Commits only its own reflog still reaches, such as those left behind on a
detached HEAD, are kept in a snapshot. If they can't be read, the worktree stays.

### Delete finished worktrees by themselves

On Linux, turn on **Settings → Projects → Work → Delete finished worktrees** and
the background service deletes worktrees whose work is done, with or without a window open.
It is off until you turn it on, and applies to every project on that computer.
Use **Wait before deleting** (default **1 day**, between 3 hours and 30 days) to choose how long a finished worktree must stay untouched first.
From a window connected to another computer, the same controls show and change that computer's setting (even from macOS, when the other computer runs Linux). From a window on this computer, **Other computers → Check other computers** lets you view and override each running Linux computer individually, or (on Linux) apply this computer's setting to every reachable Linux computer at once.
A worktree goes only if all of this holds:

- its branch counts as **Landed** on the Work board, everything in it is in the
  default branch, and you haven't pinned its card. With remotes for both a
  project and a fork of it, the project's default branch is meant
- for the configured wait period (1 day by default), nothing was committed or staged, its pull request didn't change,
  and no file or folder anywhere in it did, not even in an ignored folder such
  as `node_modules`. A tool that updates Git's index there, as `git status` can,
  puts the deletion off too
- it lies in the project's worktree directory, and isn't locked
- no pane, agent or automation opens in it, even one that is stopped or turned
  off, and none of your programs on that computer is in it
- `cagents work rm --landed` would remove it: there are no uncommitted changes,
  untracked files or ignored files outside folders that tools recreate, nothing
  was stashed on its branch, and no file was discarded there in the app in the last
  7 days
- something in each ignored folder named `build`, `coverage`, `dist` or `target`
  shows that a tool made it, such as `CACHEDIR.TAG`, compiled files, source maps
  or a coverage report, and no file directly in it is of a kind people write,
  such as `.md`, `.py` or `.env`. Your own files deeper in such a folder, or of
  other kinds, aren't noticed once a tool has built there
- every commit that was ever checked out in it is on a branch, a tag or the
  default branch. A commit made on no branch keeps it, and so does one you
  amended, rebased or reset away, since only Git's logs still know those. If the
  worktree's own log is missing or incomplete, it stays. Git trims that log
  after 90 days by default, so an older worktree may stay for that reason

Its branch always stays, so `git worktree add` brings the worktree back. Files
in folders that tools recreate, such as `node_modules`, `build` or `dist`, are
not kept. If a project's build folders keep its worktrees and you never put
anything of your own there, set
[its list of such folders](configuration.md#merged-worktree-notices-and-ignored-files):
the folders you list go by their name alone. Your list replaces the whole
default one, so name `node_modules` and the others you want in it too.

The background service looks every 10 minutes and deletes one worktree at a time, with a
rest after each. One that changed lately isn't read again until its wait period is up.
Turning the setting off stops it before the next one. Before a worktree goes,
the background service writes the time, its path, its branch and its last commit in
`${XDG_STATE_HOME:-$HOME/.local/state}/cagents/deleted-worktrees.log`. If it
can't write there, the worktree stays.

Everything is checked again right before the deletion, and once more after the
folder has been taken away: if anything was written in it meanwhile, the worktree
is put back as it was. The background service can't see a container that has the folder
mounted, another user's programs, or another computer that shares the disk.
Lock a worktree that any of these uses, with `git worktree lock`, or leave the
setting off.

### If a deletion is interrupted

A worktree is deleted all at once. Its folder first gets a hidden name beside
where it was (`.cagents-deleted-…`), so it is gone immediately and its files are
deleted in the background, however many there are. If the background service stops or the
computer loses power before that begins, the worktree is put back whole. If it
had begun, and what a snapshot keeps was already safely on the disk, the background service
deletes the rest. Either happens by itself the next time the background service looks at the
project.

### Restore what a removal kept

`cagents work restore SNAPSHOT` makes the removed worktree again at the same
path, with its staged, changed and new files; `cagents work snapshots` lists the
names. It is on its branch again, which is made anew if it went too. If the branch
has moved on or is checked out elsewhere, the worktree is on the commit it was on
and on no branch. Nothing happens if something is at the path now. If a later
worktree there lost its folder, Git may still keep staged changes or commits of
it, and the message has the commands that bring those back. Ignored files,
such as `.env`, aren't in a snapshot, and the snapshot stays. The worktree
appears once all of it is back: if that fails or is interrupted, nothing is left
behind and you can try again. The repository's
`post-checkout` hook doesn't run, since it could get in the way of your files.
An agent with **Full approvals** on this computer can restore one too; other
agents can't.

In the app, **Restore** in the notice after a deletion does the same. The result
names the ignored files that didn't come back.

A snapshot is a stash-shaped commit under `refs/cagents/snapshots/`. To get the
work into another worktree of the project, run `git stash apply --index REF` there,
on the computer it was taken on. If it also keeps commits the worktree had moved
away from, restoring says so, and `git log 'REF^2^@' --not HEAD` in the restored
worktree lists them.

While a removal runs, no chat or terminal can start inside the worktree. It is refused
when a terminal, chat or agent works there, an automation run is in progress
there, or any process of yours has its working directory, an open file or a
mapped file inside it, the shell running `cagents work rm` included. Processes in
containers are not seen; stop them first. Chats and terminals in other worktrees keep
running, and the background service refuses to upgrade or shut down until the removal
finishes. Agents may read plans. One with **Full approvals** on this computer may
also remove a worktree, under the same checks, and the background service's log
says which agent did, and what came of it.

## Windows

`cagents ui --new-window` opens another independently movable window, and
`cagents ui --window NAME` opens or activates a named durable window. Plain
`cagents ui` activates the primary window. On Linux, a terminal inside cagents
can bring an open window forward but not start one: use the application menu or
a system terminal.

A new window starts as a copy of the one it came from, then keeps its own
selection, pane widths, inspector and scroll positions. Every window shows the same
chats and terminals, so typing in one, or ending it, shows in all of them. Closing
a window leaves them running.

Web pages show in every window, with the same sign-ins. A web page open in two
windows is separate in each: going somewhere in one leaves the other where it is.
Right after an update, a window of the old version may still be using the browser.
Web pages in the new version's windows say so, and open once you close it.

A page an agent is at work in is open in one window at a time. The others say so,
and **Show it here** moves it as it is.

## Scheduled automations

cagents calls an automation a bot. A bot that works in one project is listed in
that project in the sidebar, above its channels, and a folded project shows when
one of its bots needs you. The **Bots** section lists the others. Choose **Bots**
to list them all there, with **Run history** and **Commands** below them. A bot is
a place of its own, as a channel is. Choose it to go there: it opens with its
latest chat, or its page if it has none, and the chat's inspector leads to the
page too. What you open there stays with the bot, and the channel you came from is
as you left it. Choose the bot again to go to its latest chat.

To make one, right-click its project and choose **New bot**, or choose **+** above
the **Bots** list. Say what the agent should do, when, and in which project, then
choose **Save and turn on**, or **Save** to leave it off. With **None** as its
**Project**, its runs share a folder of their own, and it goes on with no project
open. It can start every hour, day, weekday or week, or on a cron expression. A time
can be typed as `9`, `9:30`, `21:30` or `9:30 pm`, in this computer's timezone. The
form shows when the schedule as entered runs next.

Runs work in the project's main checkout itself, uncommitted changes included. Some
bots work in another worktree, such as one an agent asked for from there, or go by
another timezone, such as one you imported or made before you traveled. Each keeps
its own when you save it. Its form then has a **Worktree** or **Timezone** menu, to
move it to the main checkout or to this computer's timezone. For any other, use
`cagents bot edit`.

Under **Instructions** you can choose a [saved command](#saved-commands) instead
of writing them. Each run then follows the command as it is when the run starts,
and the run's page names it. The form shows what the command says now. Only the instructions come from the command: the
agent, its account and its permissions are the automation's own, so editing the
command never lets the automation do more. Turning it on and **Run now** agree to
the command as the page shows it: if it was changed since, nothing starts until
you have read what it says now. That also goes for a run you started that is
still waiting to begin. An answer to what a command asks counts only for
that question. A command that runs on a pull request
or an issue, or whose instructions name `{{repo}}`, can't run this way. If the
command is removed or starts asking for something the automation doesn't give it,
the next run doesn't start, and the automation pauses and says why.

Instructions you write can have images, such as a screenshot of what a page should
look like or a mockup with your notes on it. Paste or drop one in them, or choose
**Attach images**. The text shows where each belongs, and the images are beneath it, to
open or remove. Every run gives the agent the images with the text. cagents keeps its
own copies on the computer the bot runs on, so you can move or delete the file, as with
[images in a chat](#image-references-and-local-image-storage). Instructions can have up
to 32 images, PNG, JPEG, GIF or WebP, of up to 32 MiB each. An agent or model that
can't be sent images is told where each file is instead. If one is missing when a run
starts, the run fails and says which. A bot that answers permission prompts can't have
images, and neither can a saved command.

**Permissions** lists what the chosen agent can be allowed, and says what
becomes of a run that has to ask: nobody may be there, so it stops until you
answer it, and later scheduled runs are skipped until then.

Left empty, the **Name** is made from how the instructions begin. For **Run a
command first**, see [When runs start, wait or are
skipped](#when-runs-start-wait-or-are-skipped).

If cagents can't tell whether a save went through, the form stays open with what
you wrote. Choose **Save** again: an automation that was already made is not made
a second time, unless the background service is still an older version. If it was
removed in the meantime, the form says so, and saving once more adds it as a new
one. An automation you open from a chat while another is being saved or changed
opens once that is done.

**Agent** is which agent runs it, and **Account** which of that agent's accounts runs
use, with what each has left. An agent with one account shows no **Account**, unless the
automation was kept to it. Another agent starts on **Auto**, and keeps the model, effort
and permissions that go by the same names there. While the form is open, going back to
an agent brings back what you had chosen for it.

With **Auto**, a run uses the account set for its project, if there is one. Next comes
the account you chose for new chats under **Settings → Accounts**, until it is out of
usage or signed out. Otherwise cagents picks each run's account by the usage each has
left. When runs [keep one chat](#keep-one-chat-across-runs), that chat keeps the account
it is on. Choose an account to keep every run on it. A line under the account says so
where runs may still move, as they can for automations saved by an older cagents; choose
the account again there to keep every run on it.

A new automation starts with **Save and turn on**, or stays off with **Save**.
Saving a change to one that is on leaves it on, and one that is off stays off
unless you choose **Save and turn on**. When it is saved but can't be turned on, its
page says why. If another folder is now where it works, the form says so before it
saves a change to what it runs. If one that is on follows a saved command whose text
couldn't be read, the form says that saving will turn it off.

**Model** lists what the agent offers on its account, as a chat does. To use one that
isn't listed, choose **Another model** and type its ID.

The switch at the top of an automation's page turns it on and off. While it is off, the
page says above its settings what turning it on lets it do. The play button beside it
runs it now, unless only something in cagents starts it, such as a permission prompt.
**Open chat**, **Pin**, **Duplicate** and **Remove** are in the **⋯** menu. **Duplicate** opens the new bot form filled in from this
one, under a name of its own, and makes nothing until you save.

To give bots to someone, press **Export** at the top of the bot list and choose a
file. It writes every bot, or only those shown while you search, up to 100 in a file.
**Export** in a bot's menu writes that one. The file names your projects and their
Git remotes, and has the instructions with their images, and the commands, as you
wrote them, so read it before you share it.

**Import** beside it reads such a file and shows, for each bot in it, what starts it,
every command it would run, what its agent may do, and the project it goes in. Clear
the ones you don't want, and choose a project where none of yours matches. They are
added turned off; read what each would run before you turn it on, above all if someone
else wrote the file. [Share automations as a
file](#share-automations-as-a-file) says how projects and saved commands are matched.

Right-click a bot in the sidebar for the same actions. One in the **Bots** section
can be pinned there too. **Turn on**
and **Run now** there, and **Off** or **Paused** at the end of its row, start it at once if
it does what it did when you last saved it or turned it on. If an agent, the command
line or another device changed that since, its page opens for you to read and turn it
on there. The same goes for a saved command it follows. A window that hasn't seen you save or
turn on the bot goes by the bot's history instead, which counts the command line and your
other devices as you. The switch in the inspector beside a bot's chat does the same, with what turning it on
allows beside it. The search button above the list finds a name, a folder, what starts a
bot or a state: try `paused`, `failed` or `waiting`.

A bot's row ends in [the marks a chat's does](#see-which-agents-are-working-or-waiting),
for what it is doing now. A grey clock is a run that starts by itself later, as once an
agent slot is free. Point at the row to read what it waits for, and what its chat is
still running.

When cagents pauses an automation itself, it says why and what to do next: on
the automation's page, in its row, in a notification that opens it, and in
`cagents bot list` and `show`. Once that is seen to, turn it on again to carry on.

### Where an automation's runs appear

An automation's runs appear with it: choose it in the sidebar. If you chose a
channel for them, they appear there instead, and in a worktree's channel if that is
where it works. A run that starts while you are elsewhere opens nothing where you
are; the automation's row says how it is going. If the folder the automation works
in is removed or replaced, it pauses until you have looked at it.

Every run is shown there as it starts, in place of the last one's, and
**Next decision** reaches one that waits for you. Reading it and answering what it
asks leave the chat with the automation, and one you are looking at stays until you
leave it. **Run history** has the earlier ones. When runs
[keep one chat](#keep-one-chat-across-runs), you can also write in the chat, and the
next run goes on in it. Where each run has a chat
of its own, writing a message in one, or opening an earlier run again, makes that
chat yours: it stays, and the next run starts a new one. So does selecting a run
that works in a terminal.
Closing the tab while the run works only puts the tab away; **End chat** ends it.
Closing it while the run waits for you ends the run, and asks first.

### When runs start, wait or are skipped

Automations that are on run with every window closed, but only while the computer is
on and cagents' background service is running: see
[Starting at boot](daemon.md#starting-at-boot). When it starts, it makes up for a
run it missed in the last 15 minutes and skips older ones. An automation has one
run at a time; one that comes due meanwhile is skipped. A time that a clock change
leaves out is skipped, and one it repeats runs once.

A scheduled run that waits to start isn't given up for a later one. Times that come
due meanwhile are skipped, and the history says that the waiting run does their work:
scheduled runs are all told the same. What the other triggers found, such as a merge or
a command's output, is kept until the bot has room for it.

You get a notification on this computer when a scheduled run is skipped, or fails
before its agent starts, at most one a day for each automation. It opens the
automation, whose history says why, and where **Run now** makes up for it. A run
that its own first command turned down sends none. After a skipped run the bot
also has a small dot in the sidebar until you choose it there. Its chat then opens
as ever, and the status bar says that a run was skipped, with **See why** to the
bot's page.

**A command succeeds** runs a shell command of yours again and again,
outside the agent's permissions. Time asleep counts toward the interval. If a
check comes due while the computer sleeps, cagents checks once after it wakes,
usually within a minute. When the command exits with zero, a run starts and is
given its output. The same output starts another run no sooner than 5 minutes after
the last one ended, and waits longer each time it comes again, up to an hour.

If a run can't start yet, the bot holds the output and waits before checking
that command again. Choose **Discard what it found** to give up this item.
The command keeps checking at its usual interval. Until a successful check
prints something different, the bot ignores that output, even after a restart.

**Run a command first** runs a shell command, the precheck, in the chosen
directory. If it exits with zero, the prompt is sent; any other exit skips the
run. If it runs out of time, the run fails. If cagents stops while the command runs,
the run is recorded as interrupted and isn't sent again; where it can't tell whether
the command has ended, the automation is paused until the computer restarts. On
macOS such a command can't run yet, so the run fails. At most four such
commands run at once; a scheduled run that is due meanwhile waits up to 15 minutes.

A run that finds too many agents at work isn't failed. It reads
**Waiting for an agent slot** and starts when another run ends. Runs that come due
meanwhile are skipped, and only the automation's name can be edited. Cancel the run
to stop waiting.

A run whose account can't take its work waits as well, before it starts or
wherever it was stopped. So does one whose agent lost its connection. It says
what for:

- **Waiting for usage**: the account is at its limit. The run continues once the
  limit resets, or sooner on another account that has room.
- **Waiting for a sign-in**: the account is signed out. Sign in to it under
  **Accounts** and the run continues by itself, within a minute or so. If you
  sign in elsewhere, it can take about five minutes. You get one notification
  for the account, however many automations wait for it, and it goes away once
  none does.
- **Waiting for the model**: there is no capacity for the chosen model now. The
  run is tried again after a minute, then after longer waits. If there is still
  none after 24 tries, which take ten hours or more, the run fails and says so.
- **Waiting for the network**: the agent lost its network connection, as
  on a laptop that is offline. The run continues where it stopped, within a
  minute or so of the computer having a network again. If there is a network but
  the service still can't be reached, it is tried again after a minute, then
  after longer waits, and fails after 24 tries, which takes ten hours or more.

A run that could not start at all, with nothing sent to its agent, reads
**Trying again** with the reason. It is tried again after 15 seconds, then after
1, 5 and 15 minutes, and fails if none of those works. One that was refused before it
was given an agent starts once it can, and if it waits for a minute, you get a
notification. A run that never could start, such as one whose instructions are too
long, fails and pauses the automation.

A run that goes on in [the chat of the last one](#keep-one-chat-across-runs) may have to
wait for that, however long it takes. It is looked at again every minute, and its page
says more:

- **Waiting for its chat**: the agent is at work there, waits for your answer or has
  messages of yours queued.
- **Waiting for a command in its chat**: nothing but a command that the agent left
  running in the background keeps the run. Stop the command to start the run sooner.

If the automation's folder or account is gone, the run fails without a new agent or
channel, and the automation pauses until you fix it. After a folder was moved or
deleted, choose where it runs under **Edit** and save it before you turn it on.

An automation runs only in the folder it was saved with. If a different folder is at
that path, or a restart leaves cagents unable to tell that it is the same one, the
automation pauses and its page says which. If the folder there is the right one,
press **Use this folder and resume**. If it was paused for another reason, such as
by you, turn it on at the top: the button there is **Use this folder**, which leaves it
paused. An automation that answers permission prompts stays on, but its runs fail
until you press **Use this folder**. Agents can't confirm a folder.

A run moves to another account only where the automation uses **Auto**, or it
was saved by an older cagents on the account your new chats used, and its project has no
account of its own. Any other waits for the account you chose. To
use another for a run yet to start, press **Cancel run**, choose **Auto**, then press
**Run now**. A run's page says which account it went to and why. A run that was
stopped continues in the same chat with a short prompt saying what happened; its own
prompt is never sent twice.

Pausing an automation, or closing its project, ends a run of it that is waiting,
also one that was to go on by itself later. It ends at once and says why, and
resuming the automation doesn't bring it back. A run that is working goes on, but if
something stops it before it is done, it ends there instead of waiting, even if you
have resumed the automation by then. A run you start with
**Run now** while the automation is paused still goes on after its wait,
also when you turn the automation on meanwhile.

If the waiting run was cut off in the middle of its work, such as by a restart, it
may have left something half done. Pausing the automation then ends that run with an
uncertain outcome, and the automation can't be turned on again until you have ended
the run's agent. One that answers permission prompts, or works through the steward
queue, can.

### Keep one chat across runs

Each run has a chat of its own, which closes when the run is done, while **Keep the
same chat for** is **One run**. With a time there, the next run goes on in the last
one's chat until that long has passed since its last run finished. Then the next run
starts a new chat, so earlier runs stop costing more with every turn and stop
swaying later ones. The old chat stays in run history, and in the window while its
pane is open. **Every run** keeps it for as long as it stays open. Changing the time
keeps the automation on. If the chat's agent stops by itself after a run, the next run
opens the same chat again. If it can't after five tries, that run fails without
sending anything, and the one after it starts a new chat.

The chat gets the instructions, and their images, once. Each later run sends it a short message that
starts a new run of them, with what came with the trigger, which is what you see of
the message until you choose **Show more**. The instructions go to the chat whole
again when:

- you changed them or their images; the message says that they replace the earlier ones
- the agent summarized its conversation to make room, or went back to before it was
  given them
- the agent was stopped before it did anything with them
- cagents can't find them in the conversation that the agent's own program saved
- they are more than words to the agent: they start with a slash command, or name a
  file with `@` or a Codex skill with `$`, which it reads again each time

Every run sends them whole to an agent other than Claude Code, Codex and Muse, as
cagents can't tell what its conversation still has, and to a bot that answers
permission requests or looks after pull requests.

You can talk to the agent in that chat between runs, for example to tell it what to
leave out from now on. The chat stays the automation's, and the next run knows what
you said. A run that comes due while the agent works on your message, waits for your
answer or has messages of yours queued starts once that is done.

What you set in the chat is for your own messages. Each run has the permissions and
model the automation was saved with, so neither a wider permission mode nor an
**Always allow** you gave for the session carries over to a run nobody is watching.
Rules you saved to the project's or your own settings apply to every chat there, and so
to runs too. If those permissions can't be confirmed, nothing is sent. Afterwards the
chat keeps the automation's settings until you change them again.

If all you did in a Claude Code chat was write, or change the model or the permission
mode, the run changes that back and starts at once, also while a command that the agent
left running goes on. Otherwise cagents opens the agent again first, which would end the
command, so the run waits for that instead. That is so after you:

- allowed something for the session, or approved a plan
- chose **YOLO**, or the automation itself runs with that and you chose
  another mode
- chose another mode, model, effort or speed where the automation itself plans
- used a slash command
- used the chat in any way, where the agent is Codex

The chat becomes yours, and the next run starts a new one, when you:

- move it to another account
- write in it, or open it again, after a run was interrupted or while the automation
  is paused over a problem
- change the automation in a way that needs a new chat, delete it, or let
  the time under **Keep the same chat for** pass after you used the chat
- write in the chat of an agent cagents can't open again with the automation's
  settings: any but Claude Code, and Codex on Linux

A fork of the chat is always yours, and the automation goes on in the original.

If the chat's agent crashes in the middle of a run, that run fails, its prompt
isn't sent again, and the automation stays on. The next run opens the same chat
again in the same way. After two such runs in a row the automation pauses, since
the chat itself may be what makes its agent crash. End that chat, then turn the
automation on again: its next run starts a new chat.

Subagents that a run with a chat of its own leaves at work when it ends may go on for
up to six hours. Until they are done, the run says that its subagents are still at
work, and its notification waits. The chat closes about a minute later, so the agent
can still pass on what they found; the run then shows what its agent said last,
followed by what it said before. A subagent that only waits for something it started,
such as a server, is stopped after an hour. Those of a run you stopped, or that failed,
are stopped at once, where the agent can. If one is still there five minutes later,
the automation pauses and names it.

**Session still closing** in the history means that a run's chat is being closed.
If the chat has become yours, cagents no longer closes or reuses it. Closing the
automation's chat does not stop the schedule: the next run starts a new one. If
the account you chose or the folder is gone, runs never move to another by
themselves. Closing a project pauses its automations.

### Read past runs

**Run history** lists past runs with their names, times and results. Scheduled
runs skipped one after another for the same reason share one entry, with how many
there were and the first and last times. Time cagents wasn't running is
noted without a count.

A run's page also lists what its chat worked on: pull requests with their state and
checks, those of the agents it started among them; worktrees with what is uncommitted
there now; and the issues it named. This is read from Claude and Codex runs. An
automation that keeps one chat lists the work of all that chat's runs. **Show prompt**
shows exactly what its agent was sent.

Each automation keeps its last 500 finished entries, and every run that is still
going or needs you. A removed automation's entries are deleted after 30 days; its
chats stay.

Opening the history starts nothing. **Open agent** on a run's page opens a run's chat while it is
live, and a finished one can still be read in the history. Clicking the alert of a
finished run opens that run. Removing an automation prevents future runs. If
a run is under way or was interrupted, end or settle it first.

### Automations from the command line

The same operations are available without a window:

```sh
cagents bot create --definition automation.json
cagents bot show BOT
cagents bot enable BOT --revision REVISION --confirm
cagents bot run-now BOT --execution-revision EXECUTION_REVISION --request-id REQUEST_UUID --confirm
cagents bot enable BOT --revision REVISION --command-revision COMMAND_REVISION --confirm
cagents bot history
cagents bot history BOT --limit 50
cagents bot audit BOT --limit 50
cagents bot run FIRING_ID
```

`BOT` is the bot's name, in any case, or its ID or the first four or more
characters of it. Where several bots fit, the command does nothing and lists
them. `cagents automation` still works as `cagents bot` does.

For an automation that runs a saved command, `enable` and `run-now` also take the
command's revision that `show` gave, so that what you agree to is what you read.

**Show changes** in an automation's details, or `bot audit`, lists each
change, pause and recovery, with when and why it happened; `audit` also says
whether it was you or cagents.

When an automation is paused because of its folder, `show` says so, and with
`--json` in `paused_because`. If the folder now at its path is the right one,
`cagents bot edit BOT --revision REVISION`, without
`--definition`, saves the automation as it is with that folder;
`cagents bot enable` then turns it on.

Read both revisions from `show`. Use the same request UUID when you retry a run
whose answer was lost; a new one means a new run. `run-now` returns once the run
is accepted, without waiting for it to end, so a run that fails later still exits
0. It exits 4 only if the run could not start, or a retry finds it already failed,
cancelled or interrupted. `cagents bot run FIRING_ID`, with the ID it prints
first, shows how the run ended. For an automation that answers permission prompts,
`run-now` has it answer what is waiting, and says so when nothing is.
[Automations for scripts](agent-execution.md#automations) has the definition file,
pages and JSON.

To make another like it, `cagents bot duplicate BOT` adds a
paused copy.

#### Change what starts a bot

A bot can have several triggers, of any kinds: up to 17, counting the first. Its page
lists them. Add one there on a schedule, when a command succeeds, or when a script
starts it, and remove any but the last. In a terminal you can add every kind, and
change one:

```sh
cagents bot triggers BOT_ID
cagents bot add-trigger BOT_ID --revision REVISION --definition trigger.json
cagents bot edit-trigger BOT_ID TRIGGER_ID --revision REVISION --definition trigger.json
cagents bot remove-trigger BOT_ID TRIGGER_ID --revision REVISION
```

`triggers` lists them with their IDs and the bot's revision. `add-trigger --help`
shows a trigger of each kind to write in the file. This works for the bots that come
with cagents too, and an update of cagents leaves the triggers you gave them alone.

Changing one leaves the others as they are: each keeps its ID, is due when it was
due, and still waits for what it waited for. Editing triggers in a terminal turns the bot
off. On the bot’s page, a bot that is on stays on, so a command you add there can
run right away, outside the agent’s permissions. A run under way goes on; one that
hasn't begun is called off. A bot's only trigger
can't be removed: edit it, or pause the bot.

Each run is told only what the trigger that started it found, and `cagents bot run`
says which one that was. The rest belongs to the bot as a whole: pausing it stops
every trigger, and two that come at the same moment don't give two runs side by side.
A schedule that comes due during another run is skipped, while a merge, a command's
output, a permission request or an item in the steward queue waits for that run to end.

#### Share automations as a file

```sh
cagents bot export --output bots.json
cagents bot export BOT BOT --output bots.json
cagents bot import bots.json
```

Without an ID, `export` writes all of them, up to 100 in a file. The file is JSON
you can read. It says what each automation does: its name, project, triggers,
instructions, first command, agent, model, effort and permissions. It leaves out
accounts, history and the folders of your computer. The names and Git remotes of
your projects are in it, with the path of one on a server of your own, and so are
your instructions with their images, and your commands, as you wrote them, so read it
before you give it to someone. A file holds up to 96 MiB. If one can't be exported, the others are, and `export` says which it was
and exits 4.

`import` adds every automation in the file, paused, and shows all that each would
run. Read that before you turn one on, above all if someone else wrote the file.
Each automation works in the open project that has its Git remote, or else in the
only open project of its name. If there is none, nothing is imported, and
`--project FOLDER` chooses a folder. With it, only a Git remote decides that an
automation works elsewhere, never a project's name in the file. One that ran a
saved command follows yours only if it has the same name and says the same;
otherwise it keeps the instructions in the file.

If some can't be saved, the others are kept, and `import` exits 4, says which
failed and prints the command that tries them again. That adds nothing twice, and
leaves alone what you changed or removed since. It is for the same file and
folder: with another, its `--request-id` is refused. Importing a file anew adds its
automations a second time. An agent can export the automations it can list,
but it can't import or duplicate any.

`create`, `edit` and `propose` take `--image FILE`, once for each image to add to the
instructions. cagents copies the file. `show` prints each image's name and where the
copy is. In the definition they are `"images"`: an edit that leaves that out keeps
them, and `[]` removes them. A definition can't name a file to read, only an image
cagents already keeps. For a bot on another computer, run these there.

An agent can't create or change an automation. It can ask you to:

```sh
cagents bot propose --definition automation.json --wait
```

`cagents bot propose --help` shows what a definition looks like. Unless
it says otherwise, the automation works in the folder the agent asked from.

The request appears in the chat that asked, above its message box, or above the
terminal for an agent in one. The sidebar marks that chat as waiting for you. If the
chat isn't open, the request has its own row under its project. You get one
notification, unless you turned those off. **Review request** shows the bot much as its
page will: what starts it, its project, where its runs open, agent, account, model
and permissions, any command it runs first, and its instructions with their images,
which have to show before you can turn it on. Hidden characters
are written out, such as `\u{200b}`. **Turn on** adds the bot,
which then runs whenever one of its triggers starts it; **Decline** adds nothing. The agent is told which you chose.

You can also answer from a terminal:

```sh
cagents bot proposals
cagents bot proposals REQUEST_ID
cagents bot approve REQUEST_ID --revision REVISION
cagents bot decline REQUEST_ID --revision REVISION
```

The first lists the unanswered requests of every open project. With an ID it
shows all that one request would run: its instructions, shell precheck, schedule
and timezone, directory, channel, account, model and permissions, and the chat
that asked. `approve` and `decline` take the revision shown there. If the request
is at another revision, nothing is decided and you are told to look at it again.
Agents can't use these commands to list or answer requests.

### Automations that answer permission prompts

An automation can start when an agent asks for permission instead of on a schedule:
choose **An agent asks for permission** as its **Trigger**, and **Every project**
or one of them under **Projects**. Its runs then answer the permission requests your
chats stop on there. Its prompt, which you write, says what to allow, deny or leave for
you. Questions, forms and plans always go straight to you; up to 0.2.24 an automation
could answer those too.

Each request arrives in the automation's chat as one line: the chat that asked, what it
wants to run or change, and when. Open it for the whole request. The agent looks into it
as it would into any task, then answers in a sentence, such as "Denied. The last argument
deletes your home directory." You can write to it there.

cagents acts on the answer only when it starts with "Allowed.", "Denied." or "Left for
you."; anything else, such as a yes on a condition or one that goes on to say it
couldn't look, is asked about once more, and the request is left for you if the answer
still isn't clear. A yes
allows the request once, never for longer. A line under the answer says so when it
couldn't be used, as when you had answered first.

Its chat is given the prompt once, as its agent's own instructions, so it isn't among
its messages and stays when the conversation is summarized. After you edit the prompt,
the next run starts a new chat. If the old one can't be ended yet, or you have used
it, it becomes yours. Other users of the computer can read the prompt in the
arguments of Claude's process, and of Codex's when you open the chat in a terminal,
so keep secrets out of it. `developer_instructions` in your own Codex configuration
don't apply in this chat: put what should hold there in the prompt.

Up to 0.2.24 cagents added rules of its own after the prompt, which you couldn't see.
An automation you wrote or edited before then now has them at the end of its prompt,
to change or delete as you like. A **Permission reviewer** you edited is also told there
how to judge without the session's task, which it is no longer sent.

Each run is given one request: what it asks, and which chat asks it, by its ID, title,
agent, folder and permission mode, and by its device if that is a linked one. It is also
told whether that folder is a worktree or the project's main checkout, and which computer
its files are on. For a command, the folder is the one it runs in. Where that isn't
certain, as when the command goes to a folder it doesn't write out in full, the run is
told so and that it can be the project's main checkout. A folder in `git -C` is given
too, and so is the main checkout when the command names a path in it. A file changed
after the agent read it isn't read again before the allowed command runs. It isn't
given what was said there, so it doesn't know what you ruled out unless it looks with `cagents transcript ID`. The **Permission reviewer**'s
prompt tells it when to; say so in your own if you want that. The command doesn't work
in Codex's **Read only** mode. A request that Codex marks as one a person has to decide is
always left for you, as is a Codex request of a kind cagents doesn't know, and one that
offers no way to allow it just once, such as a file change that also asks for a folder.

Its agent runs in the permission mode you choose, as any automation's does. In a mode
that asks, a request of its own waits for you, and the ones after it wait too; it is
never given its own requests, or those of agents it started. A linked computer's
automation isn't given the requests of agents that a chat on that computer started
here either; they are left for you. These automations have no shell precheck. When more
than one is on, a chat's prompts go to one for its own project before one for every
project.

One that answers in every project belongs to no single project; its page says
**Every project** beside that trigger. Its agent runs in a folder of its own.
The one cagents adds for you, and one saved by an older cagents, may run in an open
project instead: when that project closes it moves to another open one and keeps
answering. It turns off only when you close the last open project, and moves to the
next project you open, still off until you turn it on.

You can answer a prompt at any time; if you answer first, the automation's answer is
dropped. If you write in the chat while a request waits there and it would have allowed
that, the request is left for you, also after cagents restarted. A prompt has no
time limit: when many arrive at once, they wait their turn. One is left for you when the
automation can't tell what you'd want, when it is too long for a run to be shown whole,
such as a very large patch, when it was already waiting as you turned the automation on, and when its own runs keep failing
while others are decided. After a failed run its prompts are tried again. While every
run fails, as in an outage, they wait up to 25 minutes between tries until one works;
you are notified of the first failure only. Each decision appears in the chat's
transcript, such as "Allowed by Permission reviewer: …", or "Permission reviewer
couldn't decide this: …" when its runs failed or its answer couldn't be given, and under
**Decisions** on the automation's page, where selecting one opens its chat. Runs that
didn't finish, such as failed ones, are under **Runs**; **Run history** has
them all. On the bot’s page, choose **⋯** then **Answer waiting prompts** to have it
answer prompts it left for you or that waited before you turned it on. In a terminal,
use `cagents bot run-now`. A waiting prompt says whether an automation will
decide it or has left it for you, and offers **Turn off for this chat**, which also
holds when you resume it; when no prompt is waiting, use
`cagents bot session SESSION_ID off` (or `on`). Only you can change these
settings.

```sh
cagents bot session SESSION_ID off
cagents bot decisions --session SESSION_ID
cagents bot decisions --bot BOT --limit 50
```

Their chats quote the prompts they answer, so `cagents ls` leaves them out and
says how many; add `--all` to list them.

### Automations that run when a pull request merges

An automation can also start when the pull request of one of your worktrees
merges: choose **A pull request merges** as its **Trigger**, then
**Every project** or the one whose merges count under **Projects**. With every
project, its runs share a folder of their own; one that was saved in a project's
checkout keeps working there, and **Projects** says which. The background service
watches for them through the Work board, so they run with no window open. A
merge counts when the pull request's branch is checked out in a worktree other
than the project's main checkout, and that worktree is still at the commit that
merged, so the merge has everything it committed. Each run is told the pull
request, its worktree and branch, and whether it had uncommitted changes, after
the automation's prompt and marked as data.

Each merge starts an automation once, and only one from after you turned it on
counts. A merge that arrives while its last run is still going waits for that run to
finish. With no window open, a run may start up to about ten minutes after the
merge. If the automation stops by itself, for example because its account was
removed, it catches up once you turn it on again. The merge it stopped at is tried
again only if nothing had been sent for it and its first command wasn't cut off. If
you pause the automation yourself, or move one that counts only its own project's
merges to another project, merges meanwhile don't count. A merge whose run couldn't
start isn't tried again; its history says why. Like one that answers prompts, it
can't be run by hand, and only you can set one up.

### Automations that work through the steward queue

The steward queue holds branches and pull requests you marked for an agent to
take further. Mark them in the Candidates list, on their page, on a pull
request's page, in a worktree's menu in the sidebar, or with
`cagents work steward add`, in one of two ways:
**Steward**, which leaves merging to you, or **Steward and merge**. The phone app
has **Steward** on the page of a branch or pull request. Marking
starts nothing by itself: an automation does. Turn on the built-in
[PR merger](#built-in-automations), which the menu of an item that nothing takes also
leads to. Or write one of your own: choose **The steward queue has items** as its
**Trigger** and turn it on.

If several are on, one for the item's own project takes it before one for every
project, and otherwise the one you have had the longest. Hovering over an item that
waits names the one that will take it.

Each run takes one item, in the order you queued them, and works in that item's
worktree. What stewarding means is up to the automation's prompt, which is sent as it
is written, with these filled in:

| In your prompt | In the run |
| --- | --- |
| `{worktree}` | The folder of the item's worktree |
| `{branch}` | Its branch |
| `{pull_request}` | The address of its pull request |
| `{mode}` | `soft` or `merge` |

One that an item has nothing for reads `none`, such as `{pull_request}` before
one is opened. The folder and the branch are given after your prompt, marked as
data, and your prompt names them there as `<worktree>` and `<branch>`. To hand an
item to a slash command, give it `{pull_request}`, which is filled in where it
stands. An item without a worktree is worked on in its project's main checkout, or
in the **Worktree** you chose for that project. No two
runs work in the same folder at a time.

One item is taken at a time unless you raise **At once**, to at most 8. An
item's row shows whether it is queued, running, finished, failed or needs you:
because its run asks something, or was cut off and may have left work half done.
One marked **Steward and merge** whose run finished without merging its pull
request says **Finished · not merged**, or **Finished · no pull request found** where
GitHub was read since and none was found from its branch. One opened by another
account can take half an hour to show. Once it merges, its work leaves the list. A
run's chat closes when the run ends, which stops what its agent had left running. The
agent may have been waiting for that, so the row says **Finished · background work
stopped**. Hovering over a row whose run ended shows what was stopped and the last
thing its agent said, or why the run failed.

Answer a run's question in its chat, or with `cagents agent requests` and `cagents
agent answer`, which an agent with Full approvals can also run; other items go on
meanwhile, with at most 8 runs open. An item waits while another agent is working in
its worktree or needs you there, while one a usage
limit stopped there is to go on by itself, and while subagents of the run before it
are still at work. A row that waits for more than its turn says **held up**, or
**no automation on**, and hovering over it says why. While an item
waits you can move it or take it off the queue; while an agent works on it, choose
**Stop its run** first. The queue is kept when cagents restarts. An item whose pull
request merged or closed before its turn is marked finished without a run. Finished
items stay listed for 30 days.

Turning the automation off, or changing it, leaves what waits in the queue. Like
others that something starts, it can't be run by hand, and only you can set one
up. Agents with Full approvals can also change the queue, and one that queues an
item is named with it in `cagents work steward`. Its run works with the
automation's permissions, whoever queued it.

```sh
cagents work steward                                # the queue, in order
cagents work steward add fix/login 412              # branches, worktrees' paths or pull requests
cagents work steward add fix/login --merge
cagents work steward move fix/login --first         # or --last, or --before ITEM
cagents work steward remove fix/login
```

### Built-in automations

cagents ships ready-made automations you can add and adjust. Each starts off;
turn it on, edit it, run it or remove it like any automation you wrote. Both run on
Codex, which has to be installed and signed in.

- **Permission reviewer** answers permission prompts for you, in every project. It
  denies what's plainly harmful and leaves to you resetting a project's main checkout
  and what runs a linked device's files, such as a script, which it can't read. It runs on Codex with full access; edit it to choose another permission mode.
  It's told not to run what it judges, but nothing blocks it from doing so.
- **PR merger** works through the
  [steward queue](#automations-that-work-through-the-steward-queue), in every project.
  Mark a pull request **Steward** and it brings the branch up to date, resolves
  conflicts, fixes failing checks, answers review comments and has the change reviewed,
  then leaves merging to you. Mark it **Steward and merge** and it also merges it. It's
  told to touch nothing you didn't mark, to land changes the way the repository's own
  instructions say, such as those in `AGENTS.md` or `CLAUDE.md`, to never force its way
  past a check, a review or a reviewer's objection, and to stop and say why when it
  needs you. Such a run may say **Finished**, so hover over it or open its chat to see
  how it ended. It runs with full access, since it pushes, merges and runs the
  project's scripts, on the model and reasoning effort Codex is set to use; edit it to
  choose others.

A built-in you haven't edited is improved by later versions of cagents, also with
another account, reuse time or place to show its runs. So is one with other triggers,
unless the new version lets its agent do more. Edit anything else and it stays as you
left it. Its page notes when a newer default exists, and **Restore default** in its
**⋯** menu opens the editor with the default filled in, to review and save. That keeps
the account, the reuse time and where its runs are shown, and removes the triggers you
added. A removed built-in isn't added back on its own: the Automations list offers
**Add Permission reviewer** or **Add PR merger**. The Permission
reviewer answers in one chat until that has been idle for 30 minutes, then starts a
new one; change that under **Keep the same chat for**.

Earlier versions also came with a **Merged worktree check**. An update removes it if it
is off, never ran and you didn't change it. Otherwise it goes on as it was. **Tell me when
a merged worktree still has my files** in Settings does its work without an agent.

## Saved commands

A saved command is instructions you start an agent on again and again, such as
"review this pull request" or "triage this issue". Press **Ctrl+P**, or the
**Saved commands** button beside **Candidates** at the top right, to open the palette
on them. Choose one and press **Enter**. When it needs a pull request or an issue,
it takes the one open in the focused pane, also in a browser pane. A pull request
of another of your projects runs in that project. With none open there, the command
runs in the current project, or the open pull request's or focused pull-request
list's project when none is selected, on the pull request of the current worktree
when it needs one. A command that needs something
the palette cannot tell from where you are, such as an issue number
or a note you type, asks for it in the palette first.

Once started, the palette shows where the run went, as agent, account and
model, with why that account was chosen, and **Open agent** focuses the new
agent's pane. Its tab is named after the command and what it runs on, such as
"Review · PR #48". With too many agents at work, the palette says that the
command waits for an agent slot and starts once one is free, and whether
interrupted runs hold the slots. A command the background service cannot start says why, with
the way out it offers: open the project it needs, wait for the run already
going, sign in, or run on the account whose usage resets soonest.

**New command** and **Manage commands** in the palette open **Commands**,
which is also below the bots in the sidebar. There you write a command's name, instructions
and what it runs on, and choose its agents in order of preference, each
with its own model, reasoning effort and permissions. The instructions can be
plain words: the agent is also given the pull request or issue it runs on and
what you typed for it. To place those yourself, as a slash command needs,
write a name such as `{{pr.url}}` or `{{input}}`; the editor lists the ones a
command can use. **Auto**
under **Accounts** lets the background service pick the account with the most usage to spare for
the time left in its window; you can pin it to chosen accounts instead, and it
then picks among those. An account whose usage for the command's model is used
up is passed over, and so is one that would charge you beyond its plan, that
doesn't offer the model, or that is signed in as someone else than when you
added it. When that leaves none for an agent, the command tries the next agent.
A command's page lists its recent runs; press one to open its agent. It also
names the [automations](#scheduled-automations) that run it, as does the
question before it is removed.
Commands an agent asks to save wait under **Waiting for approval** until you
approve or decline them.

## What agents used

`cagents usage` shows what agents used in the last seven days, by project, along
with the top chats. Every chat on this computer counts, open or closed, with its
helpers, whether it ran in a chat, in a terminal or outside cagents.

- `--by model` breaks the total down by model instead of project.
- `--days N` counts N days, today among them.
- `--account ACCOUNT` counts one account, and `--cagents-only` counts only
  cagents chats, not terminals or what ran outside cagents.
- `--limit N` shows at most N groups and top chats, or `0` for all of them
  (text shows up to 20 groups and 5 top chats by default).
- `--json` gives scripts the same figures, with the use of every day and each
  account.

**Share** adds up different agents and models by weighing each response's
tokens by their API prices, and is **unknown** for a model without a known
price or a reported cost. **Reported cost** is what an agent said its work
cost, which it may say on a subscription too. **At API prices** is an estimate,
which a subscription isn't charged. Beside a reported cost it covers only the
other turns, and is headed **Rest at API prices**. See
[Cost estimates](codex-cost-estimates.md).

A turn of an open Claude chat is counted once it ends, so the report leaves out
what one still at work, or waiting for your answer, has used so far.

An account's weekly limit is put down to projects or models only when the work
on this computer explains how it filled up. Otherwise the report says it can't
tell.

The notes under the tables name what is missing: cagents chats whose agent
keeps no figures or that were deleted before they were counted, and models
without a known price. Antigravity and Muse in a terminal leave
nothing to count, and aren't named. The first time, older records are read slowly in the background,
newest first, and the report says how far back it has got.

Deleting a chat or a project keeps what it used in the totals, without its
title or any of its text.

## Settings

Open **Settings** from the gear at the top of the sidebar, or with `Ctrl+,`
(`Cmd+,` on macOS). Valid changes save
automatically; invalid drafts show an error without replacing the last valid
value. **Search settings** finds a setting by what it is called now, by an
earlier name, or by its key in the settings file. The file format and
every key are documented in [Configuration](configuration.md).

### Account usage in the window

**Accounts**, in the bar at the bottom of the window, lists every account under
its agent, by name, with what is left of its weekly limit and when that resets.
**New chats start on**, beneath an agent's accounts, chooses the account its new
chats use, or **Auto**, which picks one for each chat by what every account has
left. An account you chose for a project comes before it there, and the menu says
so. Pressing an account shows each of its limits.

With no chat of an agent in front, the bar shows the account its next chat would
start on. It names an account you are using only while it is running low, out of
usage or signed out, with what is left of the limit that will stop it first and
when that resets. To keep the figures of the agent in front in the bar, tick the
limits you want in the account's details.

Account usage keeps itself current while you look at it, about every ten minutes.
Figures that are no longer current are drawn faint and say when they are from. A
failed read is retried automatically; **Try again** beside the failure asks at once.

Your own instructions and skills for Claude, Codex or Antigravity are there in
every account you add, also the ones you write later. See
[Your instructions and skills in every account](account-configuration.md#your-instructions-and-skills-in-every-account).

The Accounts pane also explains which settings new account homes share or copy.
See [Account configuration](account-configuration.md) for Claude settings and MCP
copies, Codex's independent configuration option, and keyring isolation.

### After you give a project another account

An agent that is still waiting for a free slot follows the project: it starts on the
account the project has when its turn comes. It starts on the account it was accepted
with if the new one is signed out, at its limit or being removed, if it doesn't list
its model, or if cagents can't confirm that it keeps its permissions there. cagents
usually can't confirm that for an agent you started by typing in a cagents shell,
or for one whose starter has ended.

An agent of your own that you started outside cagents without naming a permission
mode, and with no default mode set, takes the mode that the new account's own
settings choose. That can allow more or less than the old account's did. Name a mode
with `--permission-mode` to keep it the same.

In the chat that started the agent, point at its row under **Agents** while it works
to read which account it was. Afterwards, `cagents agent status` says it. An agent
that you named an account for, or that has started, stays where it is.

### After you remove an account

Close the chats and terminals that use an account before you remove it. An agent
that has no pane, such as one waiting for a free slot to start on the account, also
keeps it from being removed. The refusal names the agent and its channel, says how
many there are, and gives the command that closes it, `cagents agent close`, which
you run in a terminal outside cagents. An agent with Full approvals can also close
it. Deleting its channel also ends an agent that
has not started, within about 15 seconds, and closes the channel's chats and
terminals. Removing a Claude or Codex account signs it out and
moves it to **Archived**. Its files stay on the computer it is on, where you can
restore it and sign in again. If the account has saved chats, the dialog offers to
[copy them to another account](account-configuration.md#archiving-a-managed-account)
of the same agent. For a linked home or an Antigravity account, the menu says
**Forget** instead: that only takes it out of cagents, and its sign-in and files
stay as they are.

A saved chat that needs a removed account offers **Restore account** when the
account can be restored. For Claude and Codex, it also offers your other accounts
with that agent. Choosing one tries to resume the same chat there. If that
fails, the saved chat stays on its original account.

A sign-in you abandon can leave its folder on the computer, and the folder may
hold credentials. cagents doesn't delete it.

### Choose which alerts you get

**Notifications** controls background agent completion, failure or cancellation,
and requests for attention. Alerts are suppressed while their pane is focused,
unless **Also for the chat I’m looking at** is enabled; a pane the pointer only rests on
does not count as focused. By default, they name the agent and
folder, and whether it has a question, a plan or an approval for you, without
copying prompts or output. **Show what was said** optionally
adds bounded message context. **Send**, beside **Test notification**, reports
whether cagents could send it to your desktop (on macOS it is handed to Script
Editor, which does not report if System Settings hid it); your desktop's
settings control its presentation and sound.

Clicking an alert selects its chat or request. Your desktop decides
whether to bring the window to the front. If it remains behind another window,
select cagents with your desktop's window switcher.

### If the daemon stops replying

The daemon is cagents' background service, which keeps your chats and terminals
running. If it stops replying, a banner shows since when; the banner goes when it
replies again.

**Restart background service** asks first. Its chats and terminals close, and what
their agents are doing stops, with any subagents and commands. You can resume a
chat afterwards if its agent saved it. Agents given a task by another agent, the
command line or a phone may go on by themselves, in the mode they had
([Results and retries](agent-execution.md#results-and-retries)). Files and drafts
are kept. cagents never restarts it by itself because it doesn't reply. From a
terminal, use `cagents daemon restart`.

### Alerts while windows are closed

Alerts arrive even with every window closed. Clicking one opens its window and
selects the chat or terminal. A review request brings its window forward and leaves
your pane as it was; open the review from **Pull requests**.

If your desktop can't show alerts, what needs you is still marked when you open
cagents again. An agent in a terminal alerts you only where cagents can tell that
it finished or waits; that it went quiet is never taken for success. A crash in
the moment an alert is sent can lose or repeat it.

## Editor

### Saving, wrapping and text size

- Files save automatically after a pause. Conflicts, save errors, and
  durability warnings stop autosave and stay visible; autosave never silently
  overwrites external changes. Turn off **Save files automatically** in Settings
  to save manually.
- Unsaved edits are kept in a private file on this computer while you type, also
  those of a file on another computer. If the app or the computer goes down, they are
  there again when you open the file, still unsaved. If the file has changed in the
  meantime, you choose under **Recovered unsaved edits**: **Keep mine** keeps them,
  **Reload** takes the file on disk, and **Compare** shows how they differ. The
  dialog that browses another computer's files says instead that the file isn't the
  version you edited. Copies are deleted after 30 days.
- A read-only file is never written over by autosave. Saving it asks first.
- **Wrap long lines** is off by default. Markdown and plain text wrap anyway unless
  you turn off **Wrap Markdown and text**. Editor and terminal text default to 14
  logical pixels; a terminal font size you already saved is kept.
- Lines longer than 2,048 bytes stay editable in plain text. The editor skips
  syntax coloring on those lines, so a comment or code block that starts or
  ends there can also affect how the next lines look.
- Editor settings can override the terminal font family and size. **Ctrl+=**,
  **Ctrl+-**, and **Ctrl+0** zoom or reset the focused editor, diff, or terminal.

### Typing

- **Tab** and **Shift+Tab** indent and outdent the selected lines, and **Enter**
  keeps the indentation, in the style the file or its `.editorconfig` uses.
- An opening bracket or quote brings its closing one, or goes around the
  selection. Turn off **Close brackets and quotes** in Settings to type both.
  The bracket beside the caret and the one it pairs with are outlined.
- **Ctrl+/** (**Cmd+/** on macOS) turns the selected lines into comments and
  back. **Ctrl+Shift+Up** / **Ctrl+Shift+Down** moves them past the line above or below.

### Find and replace in a file

- **Ctrl+F** opens Find and focuses its query. Click the buffer to keep editing,
  undoing and redoing with Find open; the match count updates without moving
  your caret. **Enter** / **Shift+Enter** in the query and **F3** / **Shift+F3**
  in the buffer move between matches. **Escape** closes Find and focuses the buffer.
- Find offers **Aa** (match case), **Word** (whole words), and `.*` (regular
  expressions). Invalid expressions show an inline error. **Selection** searches
  only the selection captured when enabled. Matching preferences persist for
  the user; the selection scope lasts only for this open strip. Editing or
  undoing pauses a scoped search so it cannot replace text in a different
  region. Select the new range and turn **Selection** off and on to resume.
- Replace or Replace all uses the same matching options. Regular expressions
  expand captures such as `$1`; plain replacements can **Preserve case** for
  upper, lower and title case matches. **Replace** edits the selected match and
  selects the next one, so pressing it again walks the file; if you moved the
  caret, it first selects the next match from there. In the replacement field,
  **Enter** replaces and **Ctrl+Enter** or **Ctrl+Alt+Enter** replaces all.
  Replace all keeps your caret and view where they were and is one undo step;
  undoing it returns the caret to where it was. After you move the caret,
  next and previous match start from it. In ceditor, **Ctrl+H** opens Find with
  the replacement field.

### Errors, completion and definitions

- With a language server running, diagnostics appear in the gutter and under
  the affected text. They stay visible while you edit and follow inserted or
  removed lines until the server publishes a new set. **F8** / **Shift+F8**
  move to the next or previous diagnostic and show its message; the command
  palette offers the same actions. **Ctrl+Space** requests completion, on a Mac too
  unless macOS uses it to switch input sources, where **Option+Escape** does; arrow keys choose a
  result and **Tab** or **Enter** applies it. Hover over a symbol for details,
  use **Ctrl+click** or **F12** for its definition, and **Shift+F12** for references.
  **Alt+Shift+F**, or **Format file** in the context menu, lays the file out the way
  its language server does.
- **Shift+F6**, or **Rename symbol** in the context menu, renames the symbol at
  the caret wherever its language server finds it. In ceditor **F2** does too; in
  cagents that key renames the pane. **Ctrl+.**, or **Quick fix**, lists what the
  server offers for the caret, the selection or a problem on the line. A change
  that reaches other files is made in all of them or in none: it is refused if
  one of them is read-only, has unsaved edits in another pane or changes
  meanwhile. **Undo** in the line under the editor puts every one back.
- **Alt+Left** (**Cmd+Ctrl+Left** on macOS), or the mouse's back button, returns
  to where you were before a definition, a line or another file took you away,
  and **Alt+Right** (**Cmd+Ctrl+Right** on macOS) goes forward again. From a diff
  you opened from an edit in a chat, it goes back to that edit, where you were
  reading, and so does **Escape**. Closing the diff does too, unless you have
  scrolled or written in the chat since. **Ctrl+G** (**Cmd+L** on macOS), or a
  press on the line and column in the toolbar, asks for a line to go to; `:42:7`
  in the command palette goes to line 42, column 7.

### Images and diffs in the editor

- Images open as previews. File, view, edit, and diff controls sit in a toolbar
  above the content.
- Diffs aren't typed in. To change a line, right-click it in a working-tree diff
  and choose **Open in editor**. Syntax highlighting is kept in file and diff
  views.
- Select text in a diff as in the editor: drag, double-click a word,
  triple-click a line, **Shift+click** to extend, **Ctrl+A** for all of it. In
  a split diff the selection stays on the side it began on. **Ctrl+C** copies
  the code alone, without line numbers or signs, and includes the lines of a
  fold inside the selection. The arrow keys, **Home**, **End**, **Page Up** and
  **Page Down** move the caret, and select with **Shift**.
- The changes listed in a chat, and a comparison of two copies of a file, can be
  selected and copied with the pointer in the same way.
- **Ctrl+F** finds text in a diff, a pull request's included, in removed and
  added lines alike. A line both sides share counts once. A match among folded
  lines opens just enough of the fold, and a fold says how many matches it still
  hides. In a pull request, a commit or a branch's changes, the search goes
  along to the next file you open.
- Right-click a selection or a line of a diff for the rest. **Copy as patch**
  gives a patch of just those lines, which `git apply` takes on the old
  version. **Copy line reference** gives `path:12-18`, and says `(old)` for
  lines the new version doesn't have. **Copy without removed lines** appears
  when a selection has both. **Open in editor** goes to the line in the file.
  An entry that can't be used says why beneath its name.
- **Stage 3 added and 1 removed line** in that menu, or **Space**, stages only
  the selected lines; in the staged comparison it unstages them. **Revert**, or
  **Delete**, takes only those changes out of the file, and Undo brings them
  back. In a split diff a row counts with both its lines. A new or deleted file
  is staged whole. **Stage this change** and **Revert this change** take the
  whole change that the lines are part of.
- **Ask about these lines** puts the selected lines, and where they are, in the
  message box of a chat: the one whose change you are looking at, else one known
  to have worked on that branch or pull request, else one you used in the same
  folder, or a new one. Lines of a pull request go to the chat this window began
  for it, or to a new one. The status bar says while the chat is being found. If
  you go to another pane meanwhile, nothing is added and a notice says so. The
  lines stand folded above what you write: press them to read them, and **×** or
  Delete to take them off. Several can go in one message. Nothing is sent until
  you send it.
- The **⋯** menu above a diff also has **Side by side**, **Wrap long lines** and
  the previous and next changed file.
- Unchanged diff regions fold by default, with context around each change.
  Expand a region from either end or reveal it entirely. Editor settings can
  turn off **Hide unchanged lines in diffs**.
- **Ignore whitespace** in the **⋯** menu above a diff hides lines whose only
  change is in spaces, tabs or line endings, such as re-indented code, and says
  how many it hides. Press that count to show them again. The choice holds for
  every diff in the editor and the pull request pane until you change it. While
  it hides changes or matches moved lines differently, you can't stage, revert
  or copy one change as a patch; staging the whole file always includes
  everything.

## Browser panes

The address bar keeps the complete URL and accepts local addresses such as
`localhost:3000`. Failed navigation keeps your input available to correct.
**Ctrl+L** focuses the address bar; **Ctrl+R** or **F5** reloads, and **Alt+Left**
and **Alt+Right** navigate history. **Ctrl+Shift+R** or **Shift+F5** reloads past
the browser's cache. The loading indicator reserves its space, and Stop cancels
navigation. Search input uses the configured search URL.

A middle click or **Ctrl**+click on a link opens it in a pane beside the page and
leaves you where you are. **Shift**+click takes you to that pane.

**Ctrl+F** finds text in the page: **Enter** and **Shift+Enter** go to the next
and previous match, and **Escape** closes the find bar with the match still
selected. Reloading the page or opening another also closes the bar.
**Ctrl++** and **Ctrl+-** zoom the page and **Ctrl+0** puts it back to its own
size, as does the percentage the toolbar shows while a page is zoomed. Each
site keeps its zoom.

A page that asks something, with a dialog of its own or before you leave it with
unsaved changes, waits while you answer under its toolbar: **Enter** accepts and
**Escape** refuses. When a page keeps asking, **Block more dialogs** refuses the
rest until it loads again. Closing the pane doesn't ask.

A development server on this computer with a certificate of its own opens after
you choose **Open anyway**, once for each server until you close the window. Its
page is marked **Not verified**. When you open another such server under the same
name with a different certificate, the first page says that it can't load more
and offers **Reload**. Other sites whose certificate can't be verified don't
open.

A site that asks for a user name and password before it shows anything asks under
the toolbar too, and forgets them when you leave it.

A page out of view for a while is unloaded to save memory, and loads again,
scrolled where you left it, when you come back. One you have typed or pasted
into stays loaded until it goes to another page or reloads, so a half-written
form is still there. Ticked boxes, choices from a list and attached files alone
don't keep a page loaded. At most four pages out of view are kept this way: with
a fifth, the one you typed in longest ago is unloaded and its text is lost.
Closing the pane or restarting cagents loses it too.

## Native agent chat

A chat shows an agent's messages, tool activity and questions in the window,
instead of the agent's own terminal screen. To start one, select a project,
worktree or channel and press `Ctrl+T` (`Cmd+T` on a Mac), or choose **New
chat** when nothing is open there. Under the message box, choose the model,
and the permissions and account if there is a choice. Type what you
want done and press **Enter**. The agent works in the folder you selected.

If an agent you installed isn't offered, run `cagents provider status` to see
which agent CLIs the background service finds; see
[Updating provider CLIs](#updating-provider-clis).

## Resume a saved chat

Choose **New tab → Resume chat**, **Resume chat** in an empty
channel, or the command of the same name in the command palette. Search by
title, words from your prompts or the agent's replies, branch, agent, project
path, or account. Use the arrow keys, or **Page Up** and **Page Down** for a page
at a time, and Enter, or click a chat to open it. **Home** and **End** work as in
the [command palette](#command-palette).

The list has the chats you closed and those your Claude, Codex, OMP, Antigravity,
Muse, OpenCode and Mistral Vibe accounts have on this computer, also from outside
cagents. A chat goes on with its own account and folder; one that is already open
takes you to its pane. A chat whose agent has ended in a terminal pane continues
in chat in that pane's place, as **Switch to chat** on the pane does. Claude's own
resume list in a terminal leaves out chats you had here, so use this one for them.

A closed chat with a message you didn't send says **Unsent message**, or **May
not have been sent** when the agent might already have it. One you never sent
anything in is listed by how its message begins. Search finds the words you
wrote. Opening the chat puts the text and files back in the message box and
sends nothing. If the chat is open in another window, choosing it copies the
text, so you can paste it there. Unsent messages are kept for 30 days in the
window you wrote them in, and in the last week the preview says until when. If
the chat's folder is gone, the message opens in a new chat in the open project.

If the folder a Claude chat ran in is gone, the chat opens to
read and names the folder. Put the folder back, then press **Resume
chat**.

If cagents can't tell whether a Codex chat is still running somewhere, it keeps the
chat, says so and doesn't start it a second time.

A Claude or Codex chat that isn't connected, as after the computer restarts,
still shows its saved messages, as does one you open once its agent has ended,
such as a finished automation run. Send a message to continue it: the chat
comes back first, then the message goes, once. If it can't, the message
stays in the box and a card says why. Chats with other agents show their
earlier messages once you send one.

### Resume from the command line

Without a window, as on a headless machine after a reboot, resume them from the
CLI. `cagents resume` on its own lists the stopped chats that can be
resumed, with the reason each one stopped, such as an agent whose sign-in
needs attention, and how many more only their panes in the app can reopen. It
resumes nothing. Then resume chats by session, lineage or agent ID, or a
prefix of at least four characters, as `cagents send` takes them, or every
stopped chat in a scope:

```sh
cagents resume                      # list what can be resumed
cagents resume 7c0fba49 4518d661
cagents resume --project cagents
cagents resume --all
cagents --device desktop resume     # list another machine's
cagents --device desktop resume --all
```

`--list` lists a given scope instead of resuming it, as in
`cagents resume --list --project cagents`. Inside an agent's terminal,
`--channel` names that terminal's channel, or `--channel CHANNEL` another.
An agent resumes the chats it started, or any chat on its own computer if it has
Full permission.

Each reopens with its own account and folder, and waits for your next message;
nothing is sent again. One that is already running is left alone. Messages that
were still queued when the agent stopped aren't put back into a draft, as they are
when you resume from the pane, so send any that still matter again. A
chat that cannot resume says why, and the command exits with status 4 once
the others have been tried. A chat paired with its agent's terminal still
resumes from its pane in the app.

### Resume by itself after a restart

To have this happen by itself, turn on **Reopen chats and agents**
under **Settings → Closing & restarting → When this computer restarts**
(`resume_sessions_after_reboot = true` in `settings.toml`). It applies to the
computer the window runs on. For another computer, such as one no one logs in
to, run `cagents daemon boot enable --resume-sessions` there, for example over
SSH: it also starts that computer's background service when it starts.

Agents given a task by another agent, the command line or a phone need no
setting: one cut off in the middle of it goes on by itself, in the mode it had
([Results and retries](agent-execution.md#results-and-retries)). Agent
apps in terminals, such as Claude Code, aren't reopened.

After a restart, every stopped chat and agent is resumed, as
`cagents resume --all` would, also those that had stopped before the restart. It
happens as soon as cagents' background service starts: with the computer, if you
set that up, otherwise when you open the app or run a `cagents` command. It
happens once for each time the computer starts, so not again after an update.

One that cannot resume gets a **Did not resume when this computer started**
notification naming the `cagents resume` command for it, and the ones it leaves
untried, such as chats paired with their agent's terminal, share one
notification. They follow your **An agent fails or is stopped** notification
setting. On a computer with no window, where no notification shows, run
`cagents resume`: it lists everything still stopped, and counts the chats only
the app can resume.

## Keep and back up chat history

cagents keeps its list of your chats, and leaves Claude and Codex
history in the account home where it was written, with no age or count limit
on either. An agent's own settings and actions still govern its files. Once an
agent has deleted a chat's history, cagents can still name the chat but not bring
it back.

For each chat, the background service also keeps the last line the agent was asked and the
last it said, beside its other chat records on this computer. They go when you
end the chat, or after 180 days for one that ended with its project, channel or
worktree. Nothing is kept this way for an agent in a terminal.

Opening **Resume chat**, or searching your chats from your phone, also copies what
was said in your Claude, Codex and Oh My Pi chats, those from terminals and from
outside cagents too, to `messages.sqlite3` in cagents' cache folder on the same
computer. This makes what was said in them searchable. What was said in a chat its
agent has deleted is removed after you next open or search them.

Use **Resume chat** to inspect the saved chats cagents can
identify. For a chat available to `cagents transcript`, `--json --full
--tools` exports a page of messages and tool output. Follow `--before` with the
returned `earlier` cursor to export older pages. For a backup of the original
history, copy the agent files from the account that ran the chat
after its writers have stopped. Keep their paths relative to that home.

- Claude keeps `projects/<project-key>/<session-id>.jsonl` and may keep
  subagent history under `projects/<project-key>/<session-id>/subagents/`.
  Use `CLAUDE_CONFIG_DIR` for the account, or `~/.claude` for the default home.
- Codex keeps rollouts in `sessions/<year>/<month>/<day>/` and moves archived
  ones to `archived_sessions/`. Keep `session_index.jsonl`, when present, for
  chat names. Use `CODEX_HOME` for the account, or `~/.codex` for the
  default home.

To back up cagents' own list of chats, use SQLite's `.backup` command on the
primary `sessions.sqlite3`, the `workspace-model.sqlite3` beside it, and each
named-window `sessions.sqlite3` you use. If a window is open, include the
`carried.sqlite3` beside its database: it can hold text you typed a moment ago.
In a device's window, include the `carried` directory too: it holds pasted
pictures that haven't reached the device.
Keep `daemon-upgrade/` with the backup
too: it can hold parts of a stopped chat that exist nowhere else. Don't copy it during
an update. Account homes also hold credentials: copy only the
history files you intend to keep from them, and store the backup privately.
[Where cagents keeps its files](configuration.md#files-and-directories)

## Image references and local image storage

Pasted and selected images get labels, **Image 1**, **Image 2** and so on, and
`[Image 1]` in your text refers to that image, also after you edit, queue or retry
the message. Removing an image never puts another in its place. If the text no
longer names an attached image, the message box says so before you send. You can
also refer to an earlier image by its label, but a label alone doesn't attach
it.

Opening an image shows it over the chat. An outline shows that a key brought the
keyboard to it, and the line below the image says which keys act there. **Left**
and **Right** go through the images beside it, or through all the pictures of
the answer it is in, with any that arrive while it is open, and **Tab** goes on
to the commands above it. **Escape** closes it, from the message box too. Closed
with a key, it returns the keyboard to the thumbnail a key opened it from, and
brings that back into view.

cagents keeps the images you attach, up to 4096 of them and 2 GiB on each computer.
When that is full, new ones are refused; none is deleted by itself. To make room,
run these in your own terminal on the computer that holds them, or have an agent
with **Full approvals** do it:

```sh
cagents chat image-assets list
cagents chat image-assets remove UUID --sha256 EXACT_SHA256 --acknowledge-history-loss
```

The list has labels, IDs, hashes and sizes, never file names or the images
themselves. Take the UUID and SHA-256 from it. A removed image can be missing from
drafts and saved chats afterwards; the chat itself stays.

## When a reply fails

A card in the chat says what went wrong and what was kept. **Try
again** sends your message again if the agent did nothing for it. If it had
begun, **Try again** asks it to check what it did, then carry on without
repeating it. Either request appears in the chat as your message. While
the composer holds a draft, the card leaves **Try again** out: sending the
draft continues the chat.

### A chat that was cut off

If the computer lost power, or the agent or cagents' background service crashed,
open the chat again. A card says that the agent was cut off or stopped unexpectedly,
and names the commands that were running where that is known. **Check and continue**
asks the agent to check what it had done, then carry on; nothing is asked of it
until you press that, except that a chat with something scheduled runs again when
that is due. The card says so, and **Scheduled** shows what. If you have a draft,
sending it continues the chat instead, and **Add a check first** puts the same
request in front of it.

## Messages, branches, and child agents

Chat loads recent image previews first. **Load preview** shows an older image, and
may put another one away to make room.

### Send messages while an agent works

**Send while it works** lets the agent read the message at its next step.
**Send when it's done** holds it for a later turn. While an agent works, the send
key (Enter, or `Ctrl+Enter` when Enter is set to break the line) sends while it
works where the agent can read a message midway and waits for the turn to end
otherwise, and `Ctrl+Shift+Enter` sends
the other way. Claude Code reads messages midway from version 2.1.286; with an
older one they wait and are sent together when the turn ends.

When Antigravity has nothing left to do but wait for a command it runs in the
background, it takes every message at once, also what you queued for when it's done.
The command keeps running. If you've changed its permissions for the next turn, what
you queued waits for that turn.

From Claude Code 2.1.354, a message sent this way doesn't wait for one long shell
command either: after a few seconds the command goes on in the background, Claude
reads the message, and it hears when the command ends. **Stop** during that turn ends
the command too, and Claude Code stops one that runs in the background for 30 minutes.
In a run, such as a bot's or the first task of an agent another agent started, the
command stays where it is and the message waits.

Everything waiting is listed in the queue above the composer, one line per
message: its pictures, the start of its text, how many other files it carries and
when it goes (**Next step** or **Next turn**). Pointing at a line, or tabbing to it,
shows what can be done with it: take it back, remove it or, with Codex, send it next,
ahead of the rest. Its context menu copies it, and hovering its text shows
more of it. Two or more messages sit under a heading that folds them, numbered
in the order they go; where some go at the next step and others the next turn,
each says which instead. **Send now** hands what is waiting to the agent before
the turn ends, where the provider can take it early. While it is offered, the
send key does the same when nothing is typed or attached and no request waits
for your answer. If that cuts a reply short, the reply ends with **This reply
was cut short for your next message**. If Claude Code doesn't answer within
half a minute, the queue says **not taken yet, try again**; trying again never
sends a message twice. Messages still being sent after 30 seconds say **Not
gone yet**. Try **Stop**, or `Esc` if you have a draft: it asks the agent to
end the turn and give them back, which takes the agent's answer.

If Claude Code cuts a reply short and then never starts the message, cagents asks
for the message back. It then waits in the queue until you send it. If Claude
Code no longer has it, it moves into the conversation with **This message may not
have gone**. It isn't sent again: check the conversation, then copy it if you
still need it. If you end the chat first, the message comes back to your draft,
with a note that the agent may already have received it.

Revising a waiting message means taking it back. The message leaves the queue
and returns to the composer with its attachments, ahead of anything typed
since, so the agent cannot start on a message that is being rewritten. `Up`
in an empty composer takes back the newest waiting message, and recalls sent
messages once nothing is waiting; `Alt+Up` takes one back into a draft that
is already under way. Sent again, the message goes to the end of the queue,
and the send key delivers it the way it was queued before.

A message the agent already holds returns once the agent confirms that it was
removed. If the agent started on it first, it stays the turn it became, the composer
is left alone, and the chat says so. OMP can't give back a queued message, and one
that is very long, or holds something the message box can't show, can be removed but
not taken back.

**Stop** also takes back everything waiting, so nothing you wrote before it
starts work by itself: the messages return to the composer in the order you
wrote them, above anything typed since, with their attachments. A message that
reads **Sent** is already with the agent and can't be taken back. If Codex
hadn't read it when you pressed **Stop**, the chat shows it again and says so,
and it's yours to send again. Newer versions of Oh My Pi give such a message
back too; older ones still read it, and the chat says that. What you write
after pressing **Stop** goes once the turn has stopped: the composer then says **Send
once it has stopped**. When the turn is stopped from another window, your phone
or the command line, the messages stay in the queue. They read **Waits for you
after the stop** while it stops and **Waiting for you** once it has. **Send
now** sends them then, and so does the next message you send, also one written
while the turn is stopping. A command such as `/compact` leaves them waiting. A
turn that ends by itself sends the queue as usual.
What another agent or the command line queued for this chat's agent is listed
there too, with who sent it and what it waits for, and stays queued after
**Stop**. **Remove from the queue** drops it before the agent gets it, and
whoever sent it can see that you did. Messages cagents has yet to hand to the
agent aren't listed, nor is anything for agents in terminals or chats on another
device.

If Oh My Pi moves to another conversation before it has read a message, the chat
says so and offers the message again. An empty message box takes it. If it isn't
there, or you have a draft, press **Append provider's suggested draft**.

A turn still going 10 seconds after you stopped it says so in the chat's status
line. Some work takes that long to end. The line says when pressing **Stop**
again, or `Esc` if you have a draft, can help. Otherwise choose **End chat** in
the tab's menu to end the agent, which can take half a minute.

### Branches and child agents

In a Codex or OMP chat, choose **Fork chat** in the message box's **+** menu to
go on from an earlier point in a separate chat. With Codex, pick a completed
turn or **Fork entire chat**. With OMP, pick one of your messages: the new chat
starts before it, with that message as a draft to edit. A long one from further
back than is loaded, a long one that starts like another, one with files or
hidden characters, and any draft that OMP suggests by itself aren't put in the
message box: choose **Append provider's suggested draft** to add them. Hidden
characters are then written out.

For OMP the same menu also changes when it reads messages you send while it works:
**Read at next step** or **Wait until turn ends**. Press
it to change that.

In a Claude or Codex chat, point at a message you sent and press **Edit in new
chat** beside **Copy**. A new chat opens with everything that came before that
message, and with the message, its images and files in its message box, to change
and send. (Codex's **Fork chat** instead goes on after a turn, with an empty
message box.) The chat you were in stays as it is, and files the agent changed
since are not changed back. The new chat has the model and permission mode this
chat has now, but not the permission rules you added for this chat only. Wait
until the agent has finished. If the chat's permission mode is still being set,
or isn't known, no new chat starts and cagents says so. A message you added while
the agent was working, one of only images, or one too long for cagents to keep
whole can't be edited this way. In a Codex chat neither can a message that joined
a turn something else had begun, such as another agent's message, nor the first
message of a chat that may have a Codex permission profile of your own: the new
chat wouldn't have it.

Each subagent has a transcript of its own. Choose it under **Agents** in the
inspector to read it, and press `Esc` to go back to the chat. When a Codex subagent
asks for permission, the request says that it is a subagent's. OMP's subagents can
only be watched: you can't write to one, stop it or start it again from the chat.

Each running step and thought shows how long it has taken. Before the agent's first
step, and while it only writes, the line at the end of the chat, such as
**Responding**, counts from your message. It shows no time where the agent began by
itself, is being stopped, or was already at work when you opened the chat.

### When a chat has finished

Once the agent and anything it delegated are done, the chat ends with a line such
as **Finished 5 min ago**. It says **Stopped** instead if the turn was
stopped; after a failure, the error itself usually ends the chat. Point at the
line for the full date. The line goes when the agent starts working again.

See [chat parity](native-chat-parity.md) for what each agent's
chats can do.

## Dictation

Speak messages directly into a chat composer without sending audio off
your machine. Speech recognition runs locally in the companion `cagents-dictate`
helper, which starts when you dictate. The microphone closes a quarter of a second
after you stop, so that your last word isn't cut off; **Discard** closes it at once.
The helper stays ready for two minutes, using about 900 MB of memory, and then exits.

- **Start and stop:** click the microphone button beside the chat composer,
  press `Ctrl+Shift+Space` (`Cmd+Shift+Space` on macOS), or run **Dictate** from
  the command palette. Tap the shortcut to toggle dictation on and off, or hold
  it for push-to-talk.
- **Speech models:** models are downloaded only when you opt in and verified by
  SHA-256 against pinned upstream revisions. The default model is
  **Parakeet TDT 0.6B v3** (25 European languages); **Parakeet TDT 0.6B v2**
  (English) is also selectable under **Settings → Chats → Dictation**.
  Models are stored in `${XDG_DATA_HOME:-$HOME/.local/share}/cagents-speech-models/`
  and shared across production and development instances (override with
  `CAGENTS_DICTATION_MODELS`). You can also manage models from the command line
  with `cagents-dictate models`, `cagents-dictate install MODEL`, and
  `cagents-dictate remove MODEL`.
- **Auto-send:** turn on **Send when dictation stops** under
  **Settings → Chats → Dictation** (`dictation_sends = true`) to send the
  message automatically when you stop with the microphone button or shortcut.
  **Done** and **Escape** always leave the text in the draft so you can review
  or edit it first.

## Account credential isolation

A Claude or Codex account you added uses its own sign-in, whatever API keys or
tokens your shell sets: cagents removes those variables from its chats, terminals,
sign-ins and checks. A gateway or cloud provider your shell sets isn't used on a
Claude account you added either. The agent's own login (shown as, for example,
**Codex's own login**) keeps your environment, as the agent's CLI does. The
exception is a key or token in your shell beside a sign-in on Claude Code's own
login: new chats there use the sign-in, unless you approved the key in Claude, or your
shell or the login's `settings.json` sets a gateway or cloud provider it may be for.
`CLAUDE_CODE_OAUTH_TOKEN` stays in use, as it draws on a plan. The account's row says
what isn't used or who pays, and
[The provider's own login](account-configuration.md#the-providers-own-login) has the
details. cagents never keeps or shows a credential's value.

An account whose own `settings.json` sets a key says **Uses an API key** in place of its
limits. **Auto** starts new work on a plan with room first, and on the agent's
own login where no plan has any, also if that may bill each use. If that login, or the
account you chose for new chats, was never set up or is signed out, an account with a key
takes the work; if it has only used up its limits, the work waits for the reset. It
never moves work under way to one unless you chose it.

A Claude account you add starts with a copy of your settings without the
credentials in them, and without a gateway address, its headers or a required
sign-in method other than a plan's, so its work goes to the sign-in you choose. A
Codex account you add leaves out another model provider, address or required key
sign-in in your `config.toml` the same way.

[Variables cagents removes](account-configuration.md#variables-cagents-removes)
lists them, and
[which home the agent's own login uses](account-configuration.md#the-providers-own-login)
says how `CLAUDE_CONFIG_DIR` and `CODEX_HOME` count.

Proxy, certificate, and generic cloud variables remain available to the agent's
tools. A credential helper in an agent's settings file, or an administrator's
policy, still counts. If you export a removed variable in a terminal later, that
terminal refuses to switch to chat. To use such a credential, choose the agent's
own login.

### Antigravity's sign-in

In cagents, Antigravity keeps its sign-in in a file under its account's home,
`~/.gemini` for **Antigravity's own login**, rather than in the desktop keyring.
Agents then keep working after the computer starts without anyone logging in. This
needs Antigravity 1.5.18 or later; with an older one, the sign-in prompt says to run
`agy update`.

A sign-in that `agy` keeps in the keyring, such as one from a terminal outside
cagents, is not the file sign-in, so sign in once from cagents. An `agy` run
outside cagents can move the file sign-in back into an
unlocked keyring, which signs agents out, unless you set
`AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` wherever you run `agy`
yourself. Any program you run can read the file. See
[Antigravity's sign-in](account-configuration.md#antigravitys-sign-in) for
details and the security tradeoff.

Antigravity 1.5.22 and later support separate account homes. Link an existing
home with `cagents account link agy /absolute/antigravity-home`. On a remote
computer, use `--device NAME` and a path on that computer. Sign-in uses a Google
authorization code that you paste into the sign-in terminal. Resuming a chat
uses its saved account home.

To change Google's use of interaction data, open `/config` in Antigravity for
the intended Google account and turn off **Enable Telemetry**. See the
[Antigravity sign-in guide](account-configuration.md#telemetry-and-interaction-data)
for opening settings in a separate home.

### Account warnings and duplicates

The Accounts pane flags a row whose home is not a login of its own: **Login
changed** when a managed or linked home reports a different login than the one
it was added with (the recorded login is kept; sign that account in again to
accept the new one, or remove it), and **Same home** or **Same login** when two
rows are the same directory or signed in to the same login.

**Identity conflict** means cagents can't tell which login a row really has, so
its figures may be another login's. **Sign in again** on that row settles it. When
the row has the same login as another one in conflict, settle that one.

For an unchanged **Same login** row, its menu offers **Archive duplicate**.
This hides the extra account from choices without signing out or deleting its
credentials, history, or files. Saved chats keep their original home;
new chats that used it use the login that stays. Archived accounts are listed under
**Archived** at the end of the pane, each with its last known login and its home.
**Restore** lists one again with its saved chats. `cagents account list --archived` lists
them too. You can't add a login that is already listed.

### Claude's Fable limit

A Claude account's **Weekly · Fable** row is Fable's own weekly limit.
Reaching it stops only Fable: the account's other models keep working, so a
chat can switch model rather than account. Some Claude accounts also
hold Fable resets, which give back what Fable used this week. Claude Code
offers them only in its own terminal, through `/limit-reset`, and reports how
many an account holds only there, so cagents does not show that count. After
you use one, the Fable and Weekly rows show the new figures at the account's
next usage check, or as soon as a chat on that account runs Fable.

## Updating provider CLIs

Run `cagents provider status` to see the executable and version the daemon
finds for each provider, how it was installed, and any update results. Add
`--json` for executable paths, or `--device NAME` for the provider CLIs on that
device.

### Let cagents update Claude Code

To have cagents maintain Claude Code, run `cagents provider manage claude`.
This installs a separate copy from Anthropic's signed releases. It needs `curl`
and `gpgv`. Put the directory the
command prints first on your login shell's PATH, then check `cagents provider status`
for **managed by Cagents**. Claude Code uses your existing account configuration.

The daemon checks at startup and every four hours. Run
`cagents provider update claude` to check immediately, or set
`update_providers_automatically = false` in
[`settings.toml`](configuration.md#settings-file) to turn off scheduled checks.
Claude Code's channel, update opt-outs, and version limits also apply. A new chat
uses the new version; running ones keep theirs.

Older versions stay on disk, since saved chats and scripts may use them. Run
`cagents provider storage claude` on the device that holds them to see them and the
storage limit. Add `--clean` to remove abandoned downloads. An update that would
exceed the limit waits: raise `provider_cli_storage_limit_mib`
in [`settings.toml`](configuration.md#settings-file), then update again.

### Let cagents update Oh My Pi

On x86-64 Linux with glibc, `cagents provider manage omp` installs a
separate stable Oh My Pi from Stencil's official release service. It needs
`curl`. Put the printed directory first on your login
shell's PATH to use that copy.

Run `cagents provider update omp` to check immediately. Scheduled updates also
require `update.auto: true` in Oh My Pi's global settings. Managed updates
support the stable channel and the default configuration. Use Oh My Pi's
installer for canary releases, custom build sources, and pinned external
installs. `cagents provider storage omp` lists retained versions and accepts
`--clean` for abandoned staging.

Use the original installer or package manager for other provider installations,
including the Claude Code and Oh My Pi copies you installed separately.

## Switching between terminal and chat

Supported OMP, Claude, Codex, Antigravity, Muse, OpenCode and Mistral Vibe
terminals offer **Switch to chat**, and the New tab menu starts a chat without a
terminal.
The focused tab has a switch button next to its close control; the same action
is in its context menu. On a chat it is **Open in terminal**, which goes on with
the chat in the agent's own terminal program. A chat that has not started starts
there, with the account and permissions you chose.

The switch goes on with the same chat; it never copies it or picks another. If
cagents can't tell which chat a terminal is in, the terminal stays as it is. For
OMP, Claude and, except on macOS, Muse, OpenCode and Mistral Vibe, resume the
chat by name or ID in that terminal and try again.

- **OMP and Claude**: switching stops what the agent is doing, closes that side and
  goes on with the chat on the other. It asks first when cagents sees that work would stop: a
  turn that is running or waiting for your answer, or something left running in the
  background. Unsent drafts, attachments and waiting commands block going back to the
  terminal, so they aren't lost.
- **Antigravity** switches the same way. A terminal offers **Switch to chat** only
  when it was started with `agy --conversation ID`, since `agy` doesn't
  otherwise say which chat it is in. On macOS a terminal can't switch. cagents
  always runs Antigravity's chats with telemetry off.
- **Muse** switches the same way, except that on macOS its terminal can't. Before
  opening one in a terminal, choose a permission mode in chat that Muse's terminal
  also has.
- **OpenCode** switches the same way. A terminal offers **Switch to chat** only
  when it was started with `opencode --session ID`, and on macOS it can't
  switch. Before opening a chat in a terminal, choose **Build** or **Plan**.
- **Mistral Vibe** switches the same way. A terminal offers **Switch to chat** only
  when it was started with `vibe --resume ID`, and on macOS it can't switch.
- **Codex** can switch while it answers, and keeps drafts and attachments, in a
  terminal you opened from a chat or that an agent runs in. If you typed `codex` in a
  shell, switching ends that Codex and its chat goes on in the chat view. It asks
  first when a turn is running or waiting for your answer. Commands Codex left running
  in the background end with it, and so does text you haven't sent. The chat keeps
  the permissions Codex had, also ones you chose while it ran, but not web search or
  folders you added when starting it. It can't switch before the first message, while
  the terminal runs something else, when you started Codex with its own workspace
  sandbox, a profile or other configuration options, or with credentials or a proxy
  the chat wouldn't have, or when Codex has full access under a permission profile. If
  you chose another profile in Codex than your account's, the chat asks for a
  permission mode before it goes on.

The switch keeps the account and environment the terminal had. While Claude still
runs there, it also keeps a stricter permission mode you chose: the chat starts in
the one you last sent a message in. Where the project's settings or a `--settings`
option set the mode the terminal started in, that goes only for a mode that asks
first; choose another again in the chat. If cagents can't carry credentials or
settings over safely, it refuses before it stops the terminal, and never uses
another account instead. A switch that didn't finish holds back a cagents update
until it is settled.

## Work in a chat

### What each agent supports in chat

A chat offers what its agent supports:

- **OMP**: messages while it works, attachments, compaction, and a choice of model
  and thinking.
- **Claude**: messages while it works, attachments, models and slash commands,
  compaction and permissions.
- **Codex**: what your version of Codex offers. Images need a model that reads
  them.
- **Antigravity**: its models, thinking levels and modes, approvals, stop, and
  images where it accepts them. Choosing **Always proceed**, or leaving it for a
  mode that asks, restarts Antigravity on the same chat once any running turn
  ends, and the chat keeps that choice when it is reopened. Antigravity may still
  ask, for a subagent's edits and, on accounts an organization manages, for `.env`
  files and what is in `.git` and `.vscode`. While a turn runs, cagents allows
  those for you, one at a time, where they are the project's own files and your
  permission rules restrict nothing. Anything else it asks, such as what a hook of
  yours requires, is yours to decide. To be asked about those files, choose
  another mode.
- **Muse**: its models, reasoning effort, permissions, approvals, `/compact`,
  stop, and images where it accepts them. Messages sent while it works wait for
  the next turn. Contributor mode is always off and contributor models are not
  offered.
- **OpenCode**: its models, reasoning effort where the model has it, approvals,
  `/compact`, `/init`, `/review`, stop, and images where it accepts them.
  **Build** edits files and runs commands, and asks only where your OpenCode
  permissions say to ask. By default they allow almost everything. **Plan**
  explores and plans without its editing tools, but can still run commands.
  Primary agents you defined in OpenCode are listed as modes too. cagents adds no
  mode that skips approvals. Since either mode can act without asking, another
  provider's agent can start an OpenCode agent only if nothing asks in its own
  mode.
  Messages sent while it works wait for the next turn. Sign in with
  `opencode auth login`.
- **Mistral Vibe**: its models, thinking levels, approvals, `/compact`, `/log`,
  `/retry`, stop, and images where it accepts them. Chats need the `vibe-acp`
  program that is installed with `vibe`. A chat asks as the mode beside its
  message box says, even if `bypass_tool_permissions` is on in your Mistral Vibe
  settings; choose **Auto-approve** to be asked nothing. Mistral Vibe offers
  **Smart approve** only to some accounts. Messages sent while it works wait for
  the next turn. Sign in with `vibe --setup`. All its chats use that sign-in:
  cagents can't add more Mistral Vibe accounts, and shows no usage limits for it.

Usage and cost are what the agent reports.

In a Codex chat, `/goal` followed by what to finish gives Codex a goal, which it
keeps working on turn after turn until it is done. `/goal` alone shows the goal,
and `/goal pause`, `/goal resume` and `/goal clear` pause it, carry on and drop
it; each also works while Codex is busy. A new goal replaces the old one.
A model you pick while Codex works on a goal counts from the goal's next turn.
Stopping Codex pauses its goal too, as does **Deny and stop the turn** on a
request, an update that interrupts it or a message that does, until you send
`/goal resume`. Closing the chat doesn't.
A chat joined to a shared Codex daemon can leave its goal working there after it
is closed.
Choosing a permission mode that allows less pauses an active goal for a moment,
until the chat has that mode. If another program pauses the same goal in that
moment, cagents can't tell the two pauses apart and sets the goal going again.
If your Codex configuration has a permission profile of its own, Codex finishes
the messages in its queue before that profile applies again, and the chat says
so. A message Codex takes from its queue just then can still run in the mode
that profile sets, with everything it denies.
You can choose any permission mode while Codex works. Codex itself takes it for
the next turn: the one under way keeps the sandbox it began with. Until that
turn ends, cagents answers its requests as the mode you chose would, where that
allows more:

- With **YOLO**, what the turn asks is allowed, including a request already on
  screen: commands, file changes, network and further access, and a connected
  tool's call. Each is allowed that once, or for that turn, never for longer.
  You are still asked about what Codex refuses in YOLO, such as a command your
  own rules ask about or a forced `rm`, about anything that would stay allowed
  until the chat closes, and for plans, questions and forms.
- With **Workspace write**, chosen in a read-only turn, changes to files in the
  chat's folder are allowed. You are asked about commands as before, and about
  files that a link leads to.

A subagent's requests are answered the same way if it runs in the mode of the
turn that started it and you haven't stopped it. Choosing another mode or
stopping the turn ends this at once, and so does a restart of the daemon;
requests are then shown again. Network or further access that the turn or a
subagent was already given stays until that one's turn ends; the menu says so,
also after a restart of the daemon and on the phone. The permissions menu
says which work keeps that access and whether files in the chat's folder can
already change. The control beside the message box says **Next turn** while
work still has different permissions. The menu offers **Stop this turn**
when stopping it would bring the selected mode into effect. If a subagent
still has extra access, wait for it to finish or stop it separately.
A goal stopped by a usage limit goes on when its chat carries on by itself on
the same account.
A goal belongs to the account it was set on: after moving the chat to another
account, send the whole goal again. The chat says so, with the goal, when it
moves without one that was still unfinished.
Goals need a Codex version that has them, and the chat says so when it doesn't.

### Files and images in an agent's answers

A link to a file or image in an agent's answer opens it. If an agent names pictures
without linking them, ask it for one Markdown link each, such as
`[Expanded](docs/tree-expanded.png)`, with the path from the chat's folder or an
absolute one. A pattern such as `tree-*.png` stays text. A question an agent asks
offers **Open artifact** for up to 16 such links.

In a chat on another computer, paths are that computer's, and its images open in a
gallery you can only read. If one can't be shown, the chat names the computer and the
path.

### Copy, find and attach in a chat

- Drag across prompts, answers, code, and tool output and press `Ctrl+C` to
  copy the selected text. Double-click selects a word; triple-click selects
  a paragraph. Shift-click extends the selection, and dragging beyond the
  transcript scrolls it. `Ctrl+A` selects the transcript when its text has
  focus. Each code block also has its own **Copy** button. On Linux, a middle
  click pastes the text you last selected with the pointer, whatever you last
  copied.
- With chat focused, `Ctrl+F` searches the whole chat: messages,
  commands and tool input and output, changes, reasoning and agents' reports.
  The count is of messages and steps that contain the text. The title a pull
  request or issue link shows, and formatted text inside steps that start or
  message agents, count once that part is loaded. Enter goes down through the
  matches in a message, then to the next older message that has one;
  Shift+Enter goes back the same way, and Escape closes find. The count says
  where you are, such as `2 of 5 in message 1 of 24`, or `2/5 · 1/24` in a
  narrow chat; `5+` means the message may hold more, as while it is still being
  written. The match you are at opens if it is folded, and folds
  again when you move on. A line below the text says when part of the chat isn't
  searched.
- Right-click the text of a chat to **Copy** it or to **Quote in your message**,
  which puts it there as a quotation to write under. The menu is for what is
  selected, or for the paragraph you clicked where nothing is. On a link it has
  **Open link** and **Copy link** instead, or for a file **Open file** and
  **Copy path**, which copies the full path without the line. What you had
  selected stays selected, and a link inside it has all four. The **Menu** key
  and `Shift+F10` open the same menu for the link that has the keyboard, with
  **Copy** and **Quote in your message** too while any of the chat's text is
  selected, or else for the text you selected, even once you have scrolled away
  from it. Right-click the
  message field to **Cut**, **Copy**, **Paste** or **Select all**; images in
  the text you cut or copy go with it into another message.
- **Home** and **End** go to the start and end of the chat while the
  message field is empty; with a draft they move the cursor, and `Ctrl+Home`
  and `Ctrl+End` (`Cmd+Home` and `Cmd+End` on macOS) move the chat.
- **Ctrl+Shift+PageUp** and **Ctrl+Shift+PageDown** go to the previous and the
  next message you sent, wherever you are in the chat and with a draft in the
  message field. Each press goes one message on, however quickly you press, and
  one the other way takes the last back. Messages sent one right after another
  count as one. Before your first message they go to the chat's start, and
  after your newest to its end. In a subagent's transcript, which holds one
  request, they go to its start and end. A message from before what is loaded
  is looked for first; the message field says so when that takes a while, and
  dismissing the note, or scrolling, leaves you where you are.
- While an agent is working, messages you send wait in the queue above the
  composer. `Up` in an empty composer (or `Alt+Up` with a draft) takes the
  newest one back to edit, and `Ctrl+Up` (`Cmd+Up` on macOS) takes them all. Escape in the composer interrupts active
  work when no picker is open. With Claude Code 2.1.323 or later, background
  subagents keep running and can each be stopped on their own; an older one
  ends them with the turn, so Escape asks for a second press first. `Ctrl+End` returns to the latest messages;
  **New activity** indicates messages received while reading earlier history.
- Relative file links resolve from the chat's working directory.
  Links such as `src/main.rs:42:5` open the editor at that line and column, and
  `src/main.rs:42-50` or `src/main.rs#L42-L50` at the first line of the range.
- **Tab** and **Shift+Tab** also move through links in messages, and in plans,
  side answers, comments and previewed files. **Enter** opens the focused link.
  On a pull request in a message, **Space** shows its card and moves to the
  card's buttons; **Escape** closes it and returns to the link.
  **Space** opens any other link. In a previewed file and in a pull request's
  description, the arrow keys, **Page Up**, **Page Down**, **Home** and **End**
  still scroll while a link has the keyboard. Tab stops on a description itself
  when it is longer than its pane and has nothing else to stop on.
- Drop files anywhere on a chat, or choose them from the composer's **+** menu,
  to attach them. In another computer's window, files from this computer are sent to that
  computer first. A folder can't be sent there, so the composer names it as left out.
- Type `@` to search tracked files by name. Attachment chips show the file name,
  offer removal, and reveal the full path on hover. Up on the first line
  recalls earlier prompts, including restored chat history, once
  no queued message is waiting to be taken back. Down past
  the newest recalled prompt restores the unsent draft and its cursor position.

### Permissions and approvals in a chat

- Claude permission controls describe each available mode and follow changes
  reported by the agent. Finished reasoning collapses into a summary that
  can be expanded. Long user prompts also offer an expand control.
- A permission block shows a notice in the chat's bottom bar; pending approvals
  stand as cards above the message box. Click the notice, the permissions
  control, or enter `/permissions` to open the permissions panel, which shows
  blocked tools, their reasons and exact inputs, pending approvals, and
  permission modes. **Review retry** appends an explicit authorization to your
  draft for you to review and send; **Dismiss** clears the notice without
  approving or running the action.
- To answer an approval or a plan from the keyboard, press **Shift+Tab** in the
  message box. The keyboard moves to the first request that waits: onto the
  highlighted answer, or onto the one that refuses while none is highlighted.
  **Tab** and **Shift+Tab** move between the answers, **Enter** chooses the
  focused one, and **Escape** refuses without stopping the agent. While text is
  selected in the card's diff, **Escape** first clears the selection. The card
  names the answer each key gives. If the focused answer is scrolled out of view,
  **Enter** only brings it into view. The keyboard then returns to the message
  box, which ignores **Enter** and **Escape** for half a second, so a key pressed
  twice doesn't send your draft or stop the agent. No key answers a request while
  you are typing a message, where **Escape** still stops the agent. Holding a key
  down, or pressing **Enter** together with other keys, never answers. While you
  write a note to go with a refusal, **Escape** puts the note away and keeps what
  you wrote. It isn't sent until you open it again, and until then **Escape**
  doesn't refuse; choose an answer instead.
- In Claude's panel, **Rules** shows allow, ask and deny rules with their source;
  **Auto context** lets you describe trusted repositories or services. Additions
  and removals apply to the running agent process and appear only after
  Claude confirms them. Account, project and managed settings are shown as
  read-only. These edits do not save settings files and do not survive an agent
  process restart or a terminal handoff. Deny rules and hard safety checks still
  apply to retries.

### Chats in the background, closing and reconnecting

Chat work keeps running in the background when you switch worktrees or close
the window.

Closing a tab never stops a chat that is working. One that is working,
scheduled, or has something you haven't seen only loses its tab: it stays in
the sidebar and carries on, and nothing of it is deleted. The tab stays closed
until the chat asks you something or has something you haven't seen; then
clicking its channel brings it back, as it does when the channel has no other
tab. **Reopen closed tabs**, in the channel's right-click menu, brings back all
of them. From wherever you are, **Ctrl+Shift+Z** brings the tab back, as does
going to the chat from a notification or search. A chat that is done and that you have seen closes with
its tab; **Ctrl+Shift+Z** or **Resume chat** opens it again. If it had a message
you didn't send, a notice says the message is kept, and **Reopen** on it brings
the chat back. Later, find it in **Resume chat**. Opened from a project, it
offers **Unsent** while this window keeps such messages, and lists their chats
from every project. **Delete**, or the bin on the chosen row, throws a message
away; **Undo** beneath the list brings it back until you close it or open a
chat. Queued messages can't be thrown away there.

A chat that waits for you, with a question, a plan or something to allow, ends
with its tab. cagents asks first, unless you chose **Don't ask again**, and says
so if another chat gave it the work. What it waited for is withdrawn without an
answer, so nothing it asked to do is allowed, and **Next decision** no longer
counts it. **Ctrl+Shift+Z** or **Resume chat** opens it again.

**End chat**, in a tab's menu and the command palette, stops a chat that is
still working. It asks first. If the background service doesn't answer, cagents
says so and stops the chat once it does; **Keep it running** in that notice, or
opening the chat again, takes the stop back until it has been sent. For a chat
on another computer that isn't connected, only **Keep it running** does. A chat
that went on meanwhile, with a new message or on another account, isn't stopped,
and neither is one whose window closed first, on this computer or another: the
notice then offers **Stop it** and **Open**. If the chat runs somewhere else by
then, the notice says so and offers **Open**, to end it there. A terminal that
runs an agent follows the same rules while the agent is known to be working or
waiting for you.

A chat whose agent isn't running looks like any other, whether it had been idle, you had closed
it, or cagents or the computer restarted. Send a message: it shows in the chat at once, and the
agent comes back and answers it. Until the agent is there you can take the message back. A
model or permission mode you pick before then is kept and set first; picking one starts
nothing. If the agent refuses it, the chat says so and your message stays unsent.

A chat that loses its connection while it works, as when the background service restarts, keeps
your draft and reconnects by itself. Only when that has failed for about a minute does it say so,
with **Try again**. No message is sent again. One that was queued goes before the next message
you send; one that may already have arrived is left out, and offers **Send again**.

If the chat can't be brought back, it says what went wrong and keeps your message; **Try again**
sends it. When the agent may still be running, cagents doesn't start it a second time.
**Details** names the process that may be it, where it is known; once that has ended, send
your message again. Or **Start a new chat**, with your message in it but without the earlier
conversation. An agent that crashed says what happened until you send your next message.

In a long chat, use **Load earlier history** to go back and **New activity**, shown
when something arrives below where you are reading, to jump to the latest.

## Terminals and agent status

### Find, copy and paste in a terminal

- **Ctrl+Shift+F** searches retained terminal scrollback, starting at the newest
  match in view or above it. **Enter** and **Shift+Enter** navigate matches; the
  search controls can match case. The current match has a stronger highlight than
  the other matches.
- **Shift+PageUp** and **Shift+PageDown** scroll by a page, **Shift+Home** and
  **Shift+End** to either end. **Ctrl+Shift+PageUp** and **Ctrl+Shift+PageDown**
  go to the previous and next command, in a shell that marks its prompts: fish
  does so by itself, other shells with their OSC 133 integration.
- Right-click for copy, paste, select all, clear scrollback and link actions.
  **Shift+Insert** pastes. A multiline paste asks before sending commands to a
  shell unless bracketed paste is active; the confirmation can be disabled in
  Terminal settings.
- Pasting an image, such as a screenshot, keeps a copy of it and pastes the
  copy's path, which Claude Code and Codex attach as an image. In another computer's
  window the copy is kept on that computer, where the terminal runs. There
  **Ctrl+V** at a command line, in an agent CLI or a shell, also pastes an
  image on the clipboard, since the program can't read this computer's
  clipboard itself; full-screen programs such as Vim keep their own Ctrl+V.
  Files dropped on another computer's terminal are sent to it the same way.
  Copies are kept for 30 days.
- Drag over terminal output to select text, then press `Ctrl+Shift+C` to copy.
  Agent terminals keep ordinary clicks available to the CLI while drags select
  text. Hold Alt to send a drag to the agent, or Shift to select text in other
  mouse-aware terminal applications. Empty rows and right-side padding do not
  start selections.

On a Mac, what Option does in a terminal depends on the keyboard layout. On
**ABC**, **U.S.** and **U.S. International** it is Alt, so Option+B goes back a
word in most shells. On every other layout, **ABC – Extended** and
**U.S. International – PC** included, it types that layout's further characters,
such as `{` or `@` on a German one. With an arrow key or Backspace it is Alt on
every layout. This holds for terminals on your other computers too, whatever
system they run. In a window on Linux, Alt is always Alt.

A program that rings the bell or asks for a notification (OSC 9 or OSC 777)
marks its pane as having something new until you look at it.

### After the computer restarts

A shell or command pane that starts again, by itself or with **Try again**, first
shows the end of what it last printed, above a line that says where it started
again. The programs that ran in it are not started again. Output is recorded
for this in a private log per terminal, which keeps the newest 1 MiB at most.

### Search a finished terminal

Press Ctrl+F in a finished terminal to search its output, including scrollback.
You can also scroll, select and copy. It keeps up to 8 MiB; if older rows were
dropped, a notice says how many. Closing the terminal deletes its output.

### Open links and files from a terminal

- Ctrl-click an HTTP or HTTPS address, an OSC 8 link, or a compiler
  `path:line:column` location to open it using the configured link behavior.
- Ctrl-click a local `file://` address in a terminal, or follow one in chat,
  to open an editor beside the current pane. HTML opens as source; **Open in
  browser** opens the saved file in the integrated browser, or the system
  browser where that is unavailable. A page on another computer is copied to
  this one and opens in the system browser, without files beside it that it
  loads, such as images and style sheets.

### Close a terminal

- Closing the tab of an agent known to be working keeps the terminal, while an
  agent that waits for you ends with it: see
  [Chats in the background](#chats-in-the-background-closing-and-reconnecting).
- Closing an idle shell needs no confirmation, nor does one that runs only a command
  built into the shell. One that is running a program, in front or in the
  background, asks first, and so does one cagents can't judge. **Close** has the
  keyboard then, so **Enter** closes; Cancel or Escape keeps the pane. The close
  button and `Ctrl+Shift+W` follow the same rule. **Don't ask again** turns
  confirmation off; Settings → Closing & restarting → **Closing a terminal that is
  running something** turns it back on.
- When a terminal that may still be running can't be reached, Close asks
  **Close a terminal that may be running?**, unless confirmation is turned
  off. Confirming closes the pane and stops the terminal once the background service
  answers. Where cagents can't be sure which run it is closing, a terminal that
  other windows also show stays there until it ends.

### See which agents are working or waiting

- A row ends in one mark at most, which says the most pressing thing about it;
  point at the row for the rest. Tabs, the **Alt+Tab** list, the palette and the
  narrow sidebar use the same marks:
  - A **yellow mark**: an agent waits for you, with a question, an approval or
    a plan, or is out of usage and won't continue by itself.
  - A **grey hourglass**: an agent is out of usage and continues by itself. The
    row's tooltip says when, if that is known.
  - A **red mark**: a chat's last turn failed, crashed or was cut off. A row
    with both shows the yellow one. A turn you stopped yourself is never marked.
  - A **small dot**: something finished, and you haven't looked at it. The
    row's tooltip says how much is new. Unread work isn't listed under
    **Show projects needing attention**, which is for the first two.
  - A **turning ring**: an agent is at work. An **hourglass** of the same
    color: its turn is over or waits, and something it started still runs in the
    background.
- A failed mark outlasts looking at the chat, closing the window and restarting,
  and every window shows it. It goes once you retry or continue the chat, or
  choose **Mark as done** in the row's menu.
- **Next decision**, above the list, opens the next agent waiting for you, in a
  chat or a terminal; the red button beside it opens the next chat that failed.
  Each goes down the sidebar from the pane you are in, folded projects included,
  and around again. While the pointer is over the list they hold still, so no
  row moves as you press it, and the bell counts what arrived meanwhile.
- `Alt+Shift+A` goes through every agent to look at, in any project: those
  waiting for you first, then the failed ones, then those out of usage that
  won't continue by themselves or haven't been read, then unread runs with an
  unknown outcome, then the finished ones you haven't read, and around again.
  `Alt+Shift+Z` goes the other way. To return to where you were, press
  `Alt+Tab`, or `Ctrl+Tab` for a tab of the same channel. The command palette
  has both, as **Next agent to look at** and **Previous agent to look at**.
- **Mark as read** in a channel's or worktree's menu clears what is unread
  there, and **Mark all as read** in the command palette clears all of it. A
  failure stays until you deal with it.
- The window's title starts with how many agents wait for you, as in **(2) Fix
  login**, so a task switcher or window list shows it too.
- **Show projects needing attention** also lists agents at work, by project,
  folded under **Working** at the end of the list until you open it. One that
  finished isn't listed there, whatever it left running.
- Looking at a pane reads only that pane, not every chat in the worktree.
- An agent that ended its turn with something still running says so wherever
  it is shown, and names it: **Waiting for a background command: cargo build**
  while its answer waits for that, and **A background command is still
  running: npm run dev** once it has finished what you asked. A Claude Code agent in
  a terminal says only that something runs in the background.
- A chat closes with a line for each command left running, and the inspector
  lists them under **Running**, also while the agent works on something else.
  In Claude Code and Codex, point at a command to **Stop** it. That ends that
  command alone: the turn, other commands and subagents carry on. Its line says
  when it is stopping and when it was stopped, or that it couldn't be stopped or
  **hasn't stopped yet**. A command without a **Stop** is one its agent can't
  stop by itself, such as a monitor.
- A chat is marked **Failed** when its turn ended in an error, and **Cut off**
  when it lost work nobody asked to stop: its background service crashed, was ended by the system or lost
  power while the agent, or a command it had started, was running. It is
  **Crashed** when the agent's own program ended in the middle of its work.
  The row's tooltip names the commands that were running, which Claude Code and
  Codex report. Stopping or closing the chat, or confirming an update or a stop of
  the background service, leaves no mark. A command meant to run
  until stopped, such as a development server, is marked too, since cagents
  can't tell it from one that would have finished.
- When cagents can't tell what an agent in a terminal is doing, it says nothing of
  its status; output alone never counts as working.

## Standalone editor (ceditor)

`ceditor` is a separate application with cagents' editor, Git and pull request
views, and without its chats, terminals and browser. It needs no background
service.

```sh
ceditor /path/to/project
```

It comes with cagents on Linux. To use it without cagents, see
[Installation](installation.md#install-standalone-ceditor-on-linux). There is no
Mac version.

- Open tabs, their order, and the active tab restore on launch; explicit paths
  are also opened, and a new session with no paths browses the current
  directory. `ceditor FILE:LINE` or `FILE:LINE:COLUMN` puts the caret there.
  When ceditor can't reopen the saved tabs safely, or can't use its settings
  folder, it says why, leaves them saved, and asks about untitled notes when it
  closes. A saved-tab list it can't make sense of is kept beside the settings
  as `session.unreadable.json`.
- While ceditor is open, running `ceditor` again, from a terminal or a file
  manager, opens its paths in that window and raises it instead of starting
  a second editor. A file or folder already open comes forward in its tab.
  `ceditor --new-instance` opens its paths in a window of their own, which
  doesn't reopen or save the saved tabs, takes no later launch's paths, and
  asks about untitled notes when it closes. A tool that waits for its editor
  to close, such as `git commit` through `EDITOR` or `GIT_EDITOR`, needs
  `ceditor --new-instance`, since a plain `ceditor` returns once the open
  window has the file.
- Drag a tab title to change its saved order. Scroll the wheel while dragging
  to reach offscreen tabs; **Escape** cancels the drag.
- **Ctrl+T** or the plus control creates an untitled note in a scratch folder
  next to the editor settings; **Ctrl+S** then chooses where it lives.
- Its settings, including file-list mode, are stored separately from cagents.
- Right-click a file to rename, duplicate, or copy its absolute or relative
  path. Rename and duplicate never overwrite an existing file. Unsaved changes
  are resolved before switching files, and cancelling a file chooser leaves the
  current document unchanged.
- Language-server assistance is off by default; syntax highlighting, editing,
  saving, and Git work without it. Enable it in Editor settings for
  diagnostics, completion, and symbol information; turning it off shuts the
  servers down. The switch is independent of the `language_servers`
  configuration. Service failures appear in the header's **Notices** tray with
  error details and server stderr; closing the tray keeps them, and **Dismiss
  notices** clears them.
- A Git tab's sidebar switches between **Files**, **Changes**, and **Pull
  requests**. Pull requests come from the GitHub repository named by the tab's
  remotes (`origin` first) through `gh`, with the same viewed marks and
  **Alt+V**, **Alt+Down**, and **Alt+Up** shortcuts, configurable in Editor
  settings.
