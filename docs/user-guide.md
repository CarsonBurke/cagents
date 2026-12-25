# User guide

- [Projects, channels and panes](#projects-channels-and-panes)
- [Navigation](#navigation)
- [Inspector and source control](#inspector-and-source-control)
- [Pull request review](#pull-request-review)
- [Worktrees](#worktrees)
- [Linear tickets from the CLI](#linear-tickets-from-the-cli)
- [A chat's work](#a-chats-work)
- [Work board](#work-board)
- [Preparing a worktree (`.cagents/worktree.toml`)](#preparing-a-worktree-cagentsworktreetoml)
- [Removing a worktree](#removing-a-worktree)
- [Windows](#windows)
- [Scheduled automations](#scheduled-automations)
- [Saved commands](#saved-commands)
- [Settings](#settings)
- [Editor](#editor)
- [Browser panes](#browser-panes)
- [Native agent chat](#native-agent-chat)
- [Resume a saved chat](#resume-a-saved-chat)
- [Keep and back up chat history](#keep-and-back-up-chat-history)
- [Image references and local image storage](#image-references-and-local-image-storage)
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
chat: **Open folder…**, and the agents with how each stands. An agent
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

- **Projects** on the left lists your folders and repositories. Under a
  repository are its channels and the chats, terminals and other panes open in
  it; under a folder without Git, only its channels. A repository's worktrees are
  in the Worktrees pane (`Ctrl+Shift+E`, or `Cmd+Shift+E` on macOS). Opening an
  already registered repository selects it without duplicating the project or
  disturbing existing sessions. Selecting a worktree restores its panes;
  selecting it again does not create another terminal.
- **Open folder** also accepts folders without Git. Click a project's row to
  open it. Once something is listed under it, the row folds and unfolds instead:
  a channel or an open pane for a repository, a channel for a folder without Git.
  To open the project itself then, use the Worktrees pane: the row with the house
  for a repository, or **Project folder** for a folder without Git. The Files
  panel lists children as you expand directories; Git actions appear only for Git
  projects. Folder projects survive restarts. If you later run `git init`,
  remove and reopen the project to enable Git features; existing open folder
  projects keep their identity and channels. `cagents project open PATH` and
  `cagents channel spawn --repository PATH` accept the same folders.

### Trust a project in chats

A repository can carry configuration for the agents that work in it. Claude Code, Codex and Muse hold part of it back until you say you trust the folder. In chats, cagents trusts every project you added, and its worktrees, so you aren't asked. A folder that isn't one of your projects, a repository nested inside one, and your home folder aren't trusted this way.

> [!IMPORTANT]
> A repository you cloned but didn't write is trusted too once you add it. Its permission rules can let an agent run commands without asking you, and its hooks and MCP servers run on your computer. Read what it brings first, or turn this off.

To be asked instead, turn off **Trust your projects in chats** under **Settings → Projects → Trust**. When you send the first message of a chat in a project that brings something, the chat says what that is and offers **Trust project** and **Don't trust**. Your message is sent after either answer. A chat of a project you don't trust says what is off. The same setting lists your projects, so you can turn one off or change an answer; a change applies to the project's next chat.

| Provider | What trusting a project turns on in a chat |
| --- | --- |
| Claude Code | The permission rules and extra folders in the project's `.claude/settings.json` and `.claude/settings.local.json`, and MCP servers in `.mcp.json` that run a command for their headers. Its hooks and other MCP servers run in a chat either way. Hooks and MCP servers that belong to one of the project's subagents stay off until you trust the folder in Claude Code itself |
| Codex | The project's `.codex` folder: its settings, MCP servers, hooks and command rules |
| Muse | The project's own settings, skills, rules and hooks |
| Antigravity, Oh My Pi | Nothing. They hold nothing back in a chat |

- cagents trusts the project for that one chat and doesn't change the provider's own record. Turning the setting off therefore leaves nothing to undo, and applies to chats started or resumed afterwards.
- If you already answered in the provider, that answer stands, including one not to trust the project in Codex or Muse, whatever the switch in cagents says.
- Trusting a project, or not, doesn't change a chat's permission mode by itself: it starts in the mode shown beside the message box. A project you trust can set one in its own configuration, as it can add rules. In Codex, a chat whose mode nothing sets stays read-only until you choose another, where Codex's terminal lets a trusted project be edited.
- A terminal is the provider's own app, so its own question appears there.
- An agent that may write in the project can change what it brings, so the next chat you start there has those rules too, as it would in the provider's own terminal.
- Codex can't start in a project it trusts while the project's `.codex/config.toml` isn't valid TOML. Such a chat starts without the project's trust instead, and names the file to correct.
- cagents never trusts a project for an agent that another agent started. Its chat says what is off, and has it once you trust the project in the provider itself. One exception: a conversation such an agent had in a terminal you have since closed is yours like any other when you resume it, because cagents no longer knows who started it.
- A permission rule that holds a password or key, such as an approved command with a token in it, isn't passed to Claude Code, so that command asks again.
- A submodule, or a repository made with `--separate-git-dir`, that you added as a project of its own isn't trusted. The provider starts there as it does without cagents.
- Chats started from your phone, by an automation or on a linked computer can't ask. They follow the settings of the computer they run on, and say what is off if the project isn't trusted.

### Open terminals, chats and other panes

- Each worktree has a horizontal strip of panes: terminals, native chats,
  editors, repository views, and browsers. A tab strip contains only its
  selected worktree or channel. A **pane** is one independently focused surface;
  editor **tabs** select files within an editor pane.
- **New terminal** (`Ctrl+Shift+T`) starts in the selected worktree and opens directly
  to the right of the focused pane. The **New tab** menu offers **New
  chat**, **Resume chat**, **Terminal**, **Editor**, and **Browser**
  with keyboard navigation; New chat opens the model selector, and Editor
  opens an editor pane on the worktree a new terminal would start in (with a
  single project and no channel open, its main checkout), with its inspector
  showing **Files** to pick one from. **New editor** is also in
  the command palette, and on a worktree with nothing open.
- **Clone focused pane** (`Ctrl+Shift+D`) opens another pane of the same kind:
  terminals launch a separate process, native chats start a separate
  chat, and browser and repository panes open at the same location.
  Clones never share the original process or chat.
- **Rename focused pane** (`F2`) gives a pane and its tab a name of your own.
- Editor tabs use the ceditor mark; recognized agent terminals and native chats
  use their provider's mark. Antigravity (`agy`) and Muse run as native chats
  too.

### Group chats in channels

- **New channel** (`Ctrl+Shift+G`, or the channel-plus button on a project header)
  starts an independent native chat in the project's main worktree.
  Channels have their own sidebar rows and panes. A channel holds the chats
  opened while it was selected, and its row shows how many when there is more
  than one.
- A new chat names its **project** above the message, and its **device** once
  there is more than one. Either can change until the first message is sent. Choosing a project moves the chat
  to a channel there with its message, model and permissions; **Open
  folder…** adds a project and moves the chat to it. Choosing a device opens the
  chat in [that device's window](devices.md#starting-a-chat-on-another-device).
- **Quick chat** (`Ctrl+Shift+A`) opens the composer of a new chat over what
  you are doing, with the picture on the clipboard already in it. **Enter**
  starts the chat in the sidebar and puts you back where you were; **Escape**
  closes it and keeps what you wrote.
- Deleting a channel in the app stops and closes its chats and terminals. You can
  open the chats again from **Resume chat**, but the channel and its terminals
  can't be brought back. `cagents channel close` removes the channel without
  stopping them, so close them first.

### Move and reorder panes

- Drag a tab title to reorder panes. The
  insertion line previews its new position; releasing the mouse saves the
  order without changing the active pane. Scroll the wheel while dragging to
  reach offscreen panes, or press **Escape** to cancel.
- Drag a pane's tab title onto a channel to move it there. A chat, terminal
  or browser pane can go to any project's channel; a file or pull request view
  stays among its project's channels.
  Eligible channel rows highlight while dragging. The existing terminal or chat
  session keeps running; opening the destination channel shows the same pane.
  The pane stays in its source until the move succeeds. If the destination no
  longer exists, the source stays open and the app shows the refusal.
  The tab's context menu also lists its project's channels; with many,
  **Move to channel…** opens a searchable picker, and **Move to another
  project's channel…** opens it on the other projects' channels, named
  "Channel in Project". The command palette lists the focused pane's channel
  destinations too.
- A pane moved to another project's channel keeps working where it did: the
  agent's files, checkout and branch don't change, only where it is shown. Its
  tab then carries a project mark, and its tooltip and the chat's footer say
  where it works, such as "Works in api · main". Move it back the same way.

### Read and order the project list

- Drag a project header to reorder projects; every window on the device, and a device window viewing it, shows the same order, and it survives restarts.
  Project headers stay visible while scrolling. The Worktrees pane lists the
  main checkout first, then the newest worktrees. **Order worktrees by** under
  **Settings → Projects** changes the order in the sidebar, not in that pane.
- Worktree labels prefer the matching pull request title and fall back to a
  readable branch basename; tooltips and search keep the full branch name.
  Rows show matching pull requests and their CI status. See
  [which agents are working or waiting](#see-which-agents-are-working-or-waiting)
  for how a row says what its agents are doing.
  The All and Attention views keep separate scroll
  positions.
- Right-click project or worktree rows for their actions. Icon tooltips appear
  after 300 milliseconds.
- Deleting a worktree first shows what it holds. Uncommitted changes, and commits
  on no branch, are saved in a snapshot. **Restore** in the notice afterwards
  brings them back, as does
  [`cagents work restore`](#restore-what-a-removal-kept). Unsaved editor changes
  are lost, and so is what a snapshot can't hold, such as an ignored `.env` or a
  nested repository; the dialog names the first few and counts the rest. A linked
  device with an older cagents takes no snapshot, and keeps a worktree that has
  uncommitted changes or a checked-out commit on no branch. The branch stays unless
  **Delete the branch … too** is ticked. Deleting one worktree offers that when
  the branch's work is also somewhere else, and ticks it when its pull request
  has merged. You can press **Delete worktree** while the check runs: the
  worktree is then deleted only if there is nothing to tell you, and otherwise
  the dialog shows what it found and waits for another press. The primary
  worktree cannot be deleted, nor one locked with `git worktree lock`; a lock
  that an interrupted creation left behind is cleared for you. Pending editor
  saves must finish first. **Delete worktree** in a device's own worktree tools
  asks in the same dialog, so its repository has to be open as a project.
- Contextual external-editor icons open the current project, worktree, or file
  in your external editor.

## Navigation

### Default keyboard shortcuts

The rest of this guide gives the Linux shortcuts; on a Mac, use the ones in the
last column.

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
| Bigger / smaller / normal text in an editor or terminal | `Ctrl+=` / `Ctrl+-` / `Ctrl+0` | `Cmd+=` / `Cmd+-` / `Cmd+0` |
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
| Show or hide every pane's inspector (also the inspectors button at the top right) | `Alt+Shift+I` | `Cmd+Option+Shift+I` |
| Show projects needing attention / all projects | `Alt+A` | `Cmd+Option+A` |
| Move from a chat's message box to the request or question waiting for you; `Escape` leaves a question unanswered | `Shift+Tab` | `Shift+Tab` |
| Next / previous agent to look at: waiting for you, failed, then unread | `Alt+Shift+A` / `Alt+Shift+Z` | `Cmd+Option+Shift+A` / `Cmd+Option+Shift+Z` |
| Open worktrees | `Ctrl+Shift+E` | `Cmd+Shift+E` |
| Open candidates (while **Show candidates** is on) | `Ctrl+Shift+K` | `Cmd+Shift+K` |
| Open settings | `Ctrl+Comma` | `Cmd+Comma` |
| Mark review file viewed | `Alt+V` | `Cmd+Option+V` |
| Next / previous review file | `Alt+Down` / `Alt+Up` | `Cmd+Option+Down` / `Cmd+Option+Up` |
| Next / previous pull request, in the list the open one was opened from | `Alt+PageDown` / `Alt+PageUp` | `Cmd+Option+Shift+PageDown` / `Cmd+Option+Shift+PageUp` |
| Next unviewed review file | `Alt+Shift+Down` | `Cmd+Option+Shift+Down` |
| Next / previous change in a diff, going on to the next file's | `Alt+J` / `Alt+K` | `Cmd+Option+J` / `Cmd+Option+K` |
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
| Open a channel or pane row in a new workspace slot (`workspace_view`) | Middle-click, `Ctrl+Enter` on the focused row, or **Open in new slot** in its menu | Middle-click, or **Open in new slot** in its menu |

Workspace, native chat, and review shortcuts are configurable; see
[Configuration](configuration.md#keyboard-shortcuts).

### Shortcuts by where you are

The chat selection shortcuts apply to the focused native chat. Opened with one,
or with Enter on its control, a picker takes the keyboard: use Up/Down or
Tab/Shift+Tab to choose an account or permissions, Enter to select, and Escape
to close. The model picker, and an account picker listing more than three
accounts, open on a search field: type to filter and press Enter to select the
first result. Account
selection is available before starting a chat; provider capabilities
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
  **Pull requests**, **Worktrees** or **Accounts**, then starts on its first
  one.
- In the sidebar, **Left** on a channel or worktree goes to its heading. On a
  project's, another **Left** folds it.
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
  nothing now is left out. Start the search with `>` for actions only, `/` for saved
  commands, `@` for panes, or `#` for channels and worktrees. With a file open, `:42`
  or `:42:7` goes to that line and column of it, and so does its path with them, as
  a compiler prints it. **Up** and **Down**, or
  **Tab** and **Shift+Tab**, move the highlight while you keep typing;
  **Enter** runs the highlighted result, and **Shift+Enter** edits a
  highlighted saved command.
  Keyboard settings let you record a chord, remove it, or reset a command;
  conflicts name the command that already uses the chord.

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

- Hold **Alt+Tab** to switch channel or worktree. Recently used worktrees and channels
  come first, then the rest in sidebar order; a quick tap goes back to the
  previous one. **Tab**, **Shift+Tab** and the arrow keys move the selection;
  **Home** and **End** choose the first and last row. Hover selects a row,
  and a click opens it. Release **Alt** or press **Enter** to open the
  highlighted one; **Escape**, leaving the window, or releasing on the
  one already open cancels. Keys pressed while the list is open go to it,
  not to the pane underneath, and previewing does not start panes in the
  ones you pass. The 128 most recently visited survive restart.
  If your desktop takes **Alt+Tab** itself, use **Ctrl+Alt+PageDown** / **Ctrl+Alt+PageUp**, or
  bind another chord in **Settings → Keyboard**.
- Switching worktrees remembers each strip's scroll position and focused
  pane. Hidden terminals release their presentation while their PTYs keep
  running, and editor buffers stay intact. Scroll positions, worktree
  selection, and pane focus survive restarts independently in each window.
- Closing the application checks unsaved editors in every worktree, not only
  the visible one. Deleted worktrees disappear from the sidebar without moving
  their panes to another worktree.

## Inspector and source control

Each pane's inspector stacks collapsible sections; the toggle at its top right,
or **Alt+I**, shows or hides it. Each header counts what its section holds, so
a collapsed one still reads at a glance, and every header keeps its chevron.
Point at a header, or tab to its grip, to show the grip: drag the grip, or press
**Alt+Up** or **Alt+Down** while it has focus, to move the section. The window
remembers the order and which sections are expanded. A header short of room in a
narrow inspector has no grip; widen the inspector to move its section.

An inspector takes about 30% of its pane, and less of a wide one. In a pane
too narrow to show both, it floats over the side instead. Drag its edge to
change its width: panes of about that size keep what you chose. Drag it well
past its narrowest to close it, and back out in the same movement to bring it
back; double-click the edge for the default width. While the edge has focus, the
left and right arrow keys move it. The sidebar's edge works the same way, and
closes to its rail.

- **Environment** always heads the inspector. Its header names the device the
  pane works on, or shows only its icon in a narrow inspector, and ends with
  the pane's controls: a new terminal in its folder, open in your editor, show
  in the file manager, and the inspector toggle. Expand it for the project, its folder and the branch with its
  upstream.
- **Source control**, **Files** and **Search** share one section, titled for the view shown,
  behind a switch in its header. In a chat it shows a worktree of the chat's work
  and names its branch, after the number of the pull request in **Work** it
  belongs to. Folding it folds it in every chat in the window. In a
  terminal or an editor, which follows no chat, it opens by default, and
  folding it there folds it in that pane until cagents restarts. A folder that is
  not a Git worktree has no **Source control**, and a window of another device has
  no **Search**.
- **Work** lists what the focused chat worked on (see
  [A chat's work](#a-chats-work)). It appears once there is
  something to list.
- With an editor focused, **Problems** lists its language server's
  diagnostics, and a references or definitions request lists its results.
  Neither appears while there is nothing to show. When the server can't be
  found, stopped, or is still starting, Problems says so in one line:
  **Retry** after installing a missing server or setting its full path in
  [`language_servers`](configuration.md#language-servers), **Restart** one
  that stopped, and press the line itself for the full reason and the
  server's last output.

### Stage, commit and push

To commit, click the line that counts the changed files, write a **Commit
subject** and choose the commit button. With nothing staged it commits every
change. To commit only some, point at each of those files first and click the
**+** that appears to stage it.

To undo a file's changes instead, point at it and click the undo arrow,
**Discard**. It asks first, and it also removes a file that was untracked. To take a
discard back, choose **Undo** in the panel before you close the window. A file that
has changed since is left alone. Unstage a staged file with its **−** before you
discard it.

To put every change aside for later, new files too, choose **Stash changes** at the
top of the panel. Ignored files stay. **Stashes**, below the changes, lists what was
put aside, by you or by an agent, in any worktree of the repository. **Restore**
brings one back into the worktree you are in and takes it off the list. If you have
changes to the same files, commit or stash those first. If it conflicts with what
was committed since, it stays on the list until you delete it.

To read each change before staging it, click a file. Above its diff are where it
is in the list, arrows to the files before and after it, and **Stage file**, or
`Ctrl+Shift+S`, which stages it and opens the next one. If you edited the file
there, the button is **Save and stage**. New files come after the changed ones,
and after the last file the diff stays open. For a file with conflicts the button
is **Mark resolved**, and in a diff opened from **Staged** it is **Unstage file**.

`Alt+J` and `Alt+K` go to the next and previous change, and past a file's last or
first change to the file after or before it. With no file open, `Alt+Down` opens
the first one there is to review.

What you are reading stays where it is while agents work. If one stages or
commits the change, its diff goes on as **Staged** or **Committed**, on the line
you were on, and the next file is still the one that followed it, also when you
come back to it with **Back**. If the commit is amended or rebased, the diff goes
on to the new one, and if it is undone, back to the staged or unstaged change. It
says **Not on this branch** while the branch that's checked out doesn't have the
commit, as after a switch to another one or while a rebase waits for a conflict
to be resolved. A file opened from **Branch** goes on to the branch's new commits.
If the change is discarded, the pane says **No changes left**.

The Source control, Files and Search views:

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
- **Source control** provides diffs, staging, commits, push/publish, fetch/pull, and
  history. Its views are **Uncommitted** (staged, unstaged, and untracked files), **Branch**
  (everything changed since the merge base with the default branch), and
  **History** (commits, their changed files, and diffs against the first
  parent, or the empty tree for an initial commit). Uncommitted and Branch show
  their file counts.
  The commit form has separate subject and optional description fields.
  Drafts stay with their worktree when you navigate elsewhere. You can edit the
  next draft while a commit runs; success clears only the submitted draft.
  **Amend** fills an empty message with the last commit's. If the last commit
  changes after you edit that message, untick **Amend** and tick it again to
  amend the new one.
  Beside push is **Fetch**, which asks the remote for new commits, or **Pull**
  once there are some. If the branch has commits of its own too, Pull asks
  whether to rebase or merge. When a push is refused because the remote has
  commits you don't, the same choice appears under the error. Files both sides
  changed show as conflicts, with **Continue** and **Abort**. Pulling never
  stashes: Git won't rebase until your changes are committed, and won't merge
  over a file you have changed. Pull also stops before replacing a file Git
  ignores here with one the remote has started tracking. If you amended or
  rebased commits that were already pushed, pulling would bring the old ones
  back, so it isn't offered.
  A running Git command keeps its progress and blocks another command in that
  worktree until it finishes, including after leaving and returning. Files you
  stage or unstage during a push or fetch, or while others are being staged,
  wait their turn instead. **Cancel** stops a commit, push or fetch, though not
  yet in a worktree on another device. Cancelling a pull stops its fetch; once
  the commits have arrived, Git has ten seconds to finish joining them. After
  that it is stopped, and a rebase or merge left half done is undone, unless
  tracked files changed during a rebase, which undoing would reset. If only a
  hook that runs after a merge was left, the commits stay.
  `Ctrl+Enter` in either field does what the commit button says.
  With a changed file focused, `Space` stages or unstages it and `Delete` asks
  whether to discard its changes. The focus stays on that file while others come
  and go, and moves to the next one when it leaves the list, from **Unstaged** on
  to **Untracked**. At the end it moves to the one before, and once no file is
  left to a heading. `Enter` opens the file's comparison and moves the focus
  into it; `Escape` there returns to the file's row, or, after stepping to
  another file or staging this one, to the row of the file now up. After a
  discard, **Undo** in the panel puts the files back, except any changed since.
  It stays until you use it, dismiss it or close the window.

File lists support **Tree** and **Flat** modes, and filters open from their
search icons. Change rows color their status and line counts and swap them for
action buttons on hover. **Untracked** starts expanded, excludes ignored files,
and is read-only while expanded; expanded untracked text files show measured
additions, while binary, unsafe, oversized, or budget-limited files keep
unknown counts. Visible repository views refresh automatically while the
application is focused.

### How branch and change counts stay current

Sidebar branch names and tracked-change counts follow local filesystem events,
independently of GitHub's refresh schedule. Changes to one worktree refresh that
worktree; shared Git refs refresh the project's worktrees. If local watching is
unavailable, cagents shows a notice and checks once a minute until watching
recovers. Network filesystems and submodules retain this fallback because their
changes may not produce local filesystem events.

### If creating a pull request fails

If pull-request creation fails, cagents restores the submitted title,
description, branches, and draft setting. If the remote outcome is uncertain,
the form stays editable but another attempt is blocked until you check GitHub
and confirm that no pull request was created. A GitHub refresh immediately
revokes mutation authority: missing CLI, unauthenticated, unassociated, loading,
failed, and ready-empty are distinct states. Pull request rows kept from an
earlier refresh are stale display data, never a target for changes, and only a
matching refresh re-enables creation.

## Pull request review

### Find a pull request to review

In the **Worktrees** pane, a GitHub project's heading has a pull requests
button (its tooltip reads "Pull requests in" and the project's name). It
opens that project's open PRs, including those with no local worktree. The
**pull request pane** shows open pull requests on the left, and the selected
one's changed files with their GitHub **viewed** marks under a header that shows
progress and links to GitHub. To open one that has merged or closed, search for
its number, such as `#123`, and choose **Open #123**. **Alt+PageDown** and
**Alt+PageUp** open the next and the previous one in the list, as it is
filtered, from anywhere in the pane. Going back to the list returns to the row
of the one that was open. One opened from [Candidates](#candidates) goes on to
the next one listed there instead, whichever project it is in, and Candidates
keeps its order meanwhile.

A pull request opens on its description. Its start is shown whole, and so is a
section of a few lines of text. A longer one is a single line, the heading and the first
sentence, which opens in place when you press it. **Expand all sections**, above the description, opens
them all, and descriptions you read later start the way you left it. Choosing a
file shows its diff instead; **Description**, above the files, leads back.
Pictures are links, and a description with parts written in HTML, which aren't
shown, says so and links to GitHub.

The box beneath a description takes a comment, or what an agent should do. Once
the pull request has loaded, typing while the pane is focused goes into it, so
nothing needs pressing first. **Ask an
agent**, or `Ctrl+Enter`, puts the text in a chat, where you send it, and
**Comment on GitHub** posts it. A comment you start on a line of the diff has
the keyboard, and `Ctrl+Enter` there does what its first button does.

A pull request pane stays in the worktree or channel where you opened it.
Worktree discovery and background GitHub refreshes update metadata without
opening reviews in another workspace or moving focus to them.

The shared browser in cagents and ceditor loads 50 PRs at a time. **Load more
pull requests** follows the next cursor with no fixed total limit. Search by
title, number, or author and filter drafts or check status across the loaded
rows; the counts make that scope visible. The list and an open review keep
themselves current, so neither has a refresh button: while on screen in the
focused window they are read again every 30 seconds, and as soon as the window
regains focus or the pane comes back into view once that much time has passed.
Each read waits for GitHub's pacing, so a rate limit or a failure pauses it
until GitHub allows reads again. A read of the review updates its file marks,
discussion, title, checks, review decision, and base branch. While viewed files
are hidden, each read also rechecks the marks of the next page of hidden files
in turn, so a file marked unviewed on GitHub reappears after at most one read
per page of hidden files. When a read
fails, the list or review read earlier stays, and the reason shows with **Try
again**, except while a GitHub rate limit holds reads, which resume on their
own when it lifts.

**Needs your review** means GitHub currently requests the authenticated viewer's
review. **Review re-requested** additionally requires an earlier request for the
same reviewer identity in GitHub's timeline; a previous comment or a branch's
required review policy does not count. If history cannot be read, the current
request still appears without a re-requested label. Background discovery
continues in bounded pages, so these filters eventually include requests beyond
the browser's first 50 rows. Changing the authenticated viewer clears the prior
viewer's request state. Rows in the Worktrees pane show **Review** or **Review
again** for the same requests.

### Read the changes

Large reviews mount only visible file rows and their folder ancestors. Viewed
marks load in pages as you scroll or navigate; unfetched marks stay visibly
unknown and cannot be toggled. **Load more viewed states** also fetches a page
on demand. A failed page can be retried without losing the open diff. A file
GitHub doesn't list can't be marked viewed; the list says how many there are,
and **Next unviewed file** passes them over.

Previously opened reviews retain their file list, viewed marks, and selected
file locally. If GitHub is unavailable, enter `#123` in the browser and choose
**Open #123** to read its cached diff. The header identifies the cached viewer;
viewed changes and review submission stay disabled until a fresh GitHub load
confirms the current account and revision. Unconfirmed viewed changes are
reconciled on refresh. The cache retains up to 32 recent reviews within a
32 MiB payload budget; it does not store pending comment bodies or credentials.

- Choosing a file shows its diff against the fetched merge base without
  touching the working tree, so staging and the diff-basis switch are absent.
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
  **Alt+Up** step through files. **Alt+J** and **Alt+K** go to the next and
  previous change, and past a file's last or first change to the file after or
  before it. If you are writing a comment on the file, they stay there until you
  send or cancel it.
- The file toolbar switches between tree and flat lists, hides viewed files,
  and jumps to the next unviewed file. Navigation reveals collapsed ancestors
  and skips hidden viewed files. Each file shows its comment and unresolved
  discussion counts; the viewed progress stays visible above the list.
- One pane serves each repository, and a restored pane reopens its pull request,
  at the file you left it on, once GitHub has been read.
- **Open pull request** in a worktree's menu opens that worktree's pull request
  here.
- Settings → Browser & links → **Open pull requests in** switches rows and that
  menu back to plain links.

The header names the pull request and holds its whole-PR controls; the title,
author, and branches read in full beneath it, with the viewed progress beside
the review control.

### Comment, approve or request changes

Comment where the feedback belongs:

- **A line:** click a diff line number. Shift-click another line on the same
  side to select an inclusive range.
- **A file:** use the comment button in the file toolbar. The discussion opens
  above the file's first diff row.
- **The pull request:** open **Review** under the title and write a comment
  there.

**Comment** posts a line or file comment to GitHub at once, and so does
`Ctrl+Enter`. To keep it as a draft until you submit your review, choose **Add to
review** instead. Once you have a draft review, **Add to review** is the main
button, `Ctrl+Enter` adds to the draft, and **Comment now** posts at once. Replies
work the same way. **Preview** renders the Markdown first. Existing discussions
appear below their lines, with file and outdated threads above the file.
Resolved threads collapse. You can reply, resolve or reopen a thread, and edit
or delete your own pending comments. After you cancel or delete a comment,
**Undo** opens its text again as a draft until you leave the pull request, the
latest one first. A reply or an edit whose thread is gone comes back as a new
comment on its line or file. Discarding a pending review can't be undone.
Threads whose lines are unavailable,
including non-text files, also appear above the file so their replies and
resolution controls remain reachable.

**Review** opens a popover with an optional pull request comment and
**Comment**, **Approve**, or **Request changes**; once you have pending
comments the button becomes **Finish review** with their count. Save or cancel
an open composer first. **Submit review** then confirms the repository, pull
request, exact commit, event, comment, and pending count. The app rechecks the
repository, signed-in account, commit, and pending comment contents before
sending. After a push, a pending review can still be submitted on the commit it
was written on, and the question says that it doesn't cover the newer ones. If
a request's answer is lost, the pane asks you to check GitHub rather than
silently posting it again. While the pane hides its files, the question and the
review's notices are above the description or the file. The same controls are
available in ceditor's Pull requests panel.

### Merge a pull request

Press **Merge** on an open pull request's page, or on its Work row in the
inspector. The page shows what stands against merging: a reviewer who asked for
changes, and whether commits came since, and checks that failed or are still
running. When GitHub hasn't said whether it can be merged, the page says that.

Merging asks first. The question names the branch, the commit and everything
that stands against it, and shows the commit message, which you can edit. Lines
crediting an AI are left out; **Put back** adds them again. When something
stands against it, choose **Merge anyway** as well. Commits that came after the
page or row was read count as that too. So does a change in the last ten minutes
while GitHub lists no checks, because some may still start. After that, the
question says "No checks". The merge uses the way your repository offers first: a
squash, a merge commit or a rebase.

The question reads the checks and reviews from GitHub as it opens, and again
right before it merges. If they can't be read, it says so and merges nothing.
When nothing stands against the merge, `Enter` merges and `Escape` cancels.
Otherwise, or when you pressed a key before GitHub answered, the keyboard starts
on the way out.

What you confirmed is what merges. If commits, a different base branch, a new
failure or a new request for changes came in the meantime, nothing is merged and
the question shows how it stands now, with the message you typed. If GitHub's
answer to the merge is lost, cagents says it may have merged and looks again
before you can send another. A draft, a conflict, a branch rule that
isn't met, or a repository your account can't merge in holds it back, and the
question says what to do. Rules an administrator could pass over are left to
GitHub.

Only you can merge this way. cagents never merges by itself, and it refuses
agents, whatever their permissions, on this computer and on linked ones.

From your phone, open the pull request under **Work** and press **Merge…**. It
asks the same question and follows the same rules. A phone you paired before it
could merge has to be allowed first: press **Allow…** beside it in the phone
menu.

### Work on a pull request's code

**Check out pull request** in the PR header opens the pull request's own branch in
a worktree. Commits that you or an agent push from there go to that pull request.
If you can't push to it, or its branch was deleted, you get a local `pr/N` branch
instead. If a worktree already has the branch, you can update it or keep your
local work. Cagents uses its regular worktree creation flow;
Ceditor previews the resolved destination, creates the worktree, and offers
**Open worktree**. Both preserve the original checkout and record interrupted
creation for reconciliation instead of silently repeating it.
Ceditor's **Worktrees** footer opens recent operation results, including a
completed worktree recovered after a restart, with an **Open worktree** action.

## Worktrees

A worktree is a second checkout of a project, on its own branch. Give each task
one and its agent can work without touching the files of another.

To create one, right-click the project and choose **New worktree…**, or open the
Worktrees pane with `Ctrl+Shift+E` and choose **New worktree…**. Name it, choose
**Create worktree**, and start a chat or terminal there. To delete one, open the
**⋯** menu on its row in the Worktrees pane and choose **Delete worktree…**.
Its uncommitted changes are saved first, and you can
[restore them](#restore-what-a-removal-kept).
[Removing a worktree](#removing-a-worktree) covers doing it from a terminal.

A worktree locked with `git worktree lock` stays. Its lock badge shows the
reason on hover, and deleting it says the reason and the command that unlocks
it; cagents never lifts a lock you set. It also locks worktrees itself for a
moment while it creates, deletes or restores them, and says so instead.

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
says where, and **Open worktree** takes you there. If that worktree's folder is
gone, **Remove its record** frees the branch, unless Git's record still holds
staged changes or something else that would be lost; the dialog then says what,
with the commands that bring the worktree back or let it go. A worktree that may
be on a disk that isn't connected, by the same signs as above, and one you locked
are left alone, and the dialog says what to do.

What the new branch started from is also what its changes are compared with
afterwards. Once another branch shares a later commit with it, such as `main`
after the branch beneath a stacked one was merged there, that one is used, so
that only the branch's own changes show. The name is kept as
`branch.<name>.cagents-base` in the repository's Git configuration.

New worktrees go under `.worktrees/` in the repository by default. To change
that, set **Put worktrees in** under **Settings → Projects**, or open **Base
branch & destination** in the dialog for just this one. Creation adds a
clone-local Git exclude rule when needed, leaving tracked `.gitignore`
unchanged. Existing worktrees under `worktrees/` stay in place and are excluded
on the next creation. An explicitly configured parent keeps its location.

### If creating a worktree fails or is interrupted

If a worktree can't be created, a notice names the branch and says why, wherever
you are in the window. **Edit…** in it, or on the failed row, opens the dialog
again with what you typed.

Worktree creation is journaled: a versioned request and an exclusive mutation
identity are recorded before any directory or Git effects, and progress stays
visible through validation, base resolution, Git, and reconciliation.
**Cancel** requests termination once; it does not promise rollback. After a
restart, journal records are rehydrated without replaying commands, and
process leases, the branch's Git lock, checkout identity, and completion
evidence are checked. Only a proven **NotCreated** outcome permits a fresh
attempt. When a checkout failed or was cancelled, Git removes its folder and
keeps the branch it made; the message says so, and creating the worktree again
uses that branch. **OutcomeUnknown** requires manual inspection. The Git
ownership lock is held through the durable Created commit, and a failure to
release it is reported rather than hidden.

## Linear tickets from the CLI

`cagents linear` reads and updates tickets directly through Linear's GraphQL
API, independently of the UI and daemon. It requires `curl` and a personal API
key, which you create in Linear's **Security & access** settings with the
permissions your workflow needs. OAuth sign-in is not currently supported.

`cagents linear key set` asks for the key, checks it with Linear and saves it in
your desktop keyring, where every session finds it, also agents that the app
starts without your shell's environment. It needs `secret-tool`
(libsecret-tools). `cagents linear key remove` removes it. A key in
`LINEAR_API_KEY` is used before a saved one. Cagents keeps the key nowhere else
and never puts it in command arguments.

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
cagents linear list --team ENG --assignee me --priority 2 --json
cagents linear team states ENG --json
cagents linear project list --json
```

Issue reads accept an identifier, UUID, or official `https://linear.app` issue
URL. Lists return `nodes` and `pageInfo`; check `hasNextPage` and pass its
`endCursor` as `--cursor` to continue; the text output ends with the whole
command that does. Pages hold 20 rows, or 50 with `--json`, unless given
`--limit`, which goes up to 100. `issue --full` includes the first 100
comments, attachments, children, and relations, each with pagination
information. Use `comments`, `attachments`,
`children`, or `relations` with `--id ENG-123` and `--cursor` to read more.
Descriptions and comment bodies retain Markdown, including media URLs. Linear
file-storage URLs in responses are signed for five minutes; fetch them promptly.

### Link a ticket to a worktree

Link a ticket explicitly to the current Git worktree to use `--current`:

```sh
cagents linear --workspace WORK link ENG-123
cagents linear issue --current --full --json
cagents linear set --current priority 2
cagents linear status set --current "In Review"
cagents linear attach --current --url https://github.com/org/repo/pull/123 --title "PR #123"
cagents linear comment add --current --body-file completion.md
```

The link stores the fetched issue UUID and credential alias in that worktree's
Git administrative directory. Sibling worktrees have independent links; links
survive `git worktree move` and do not enter commits. `linear unlink` removes
the link without contacting Linear. Branch names never select mutation targets.
An explicit workspace conflicting with the saved link is rejected; relink to
change workspace. Writes accept `--id ENG-123` instead of `--current`.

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

`set` updates title, description, status, assignee, project, parent, priority,
estimate, or due date. Use `none` to clear assignee, project, parent, estimate,
or due date. Priority is 0 (none), 1 (urgent), 2 (high), 3 (medium), or 4 (low).
Dates use `YYYY-MM-DD`. `relation add --id ENG-123 ENG-456 --kind blocks`
creates a relation; `relation remove <relation-uuid>` removes one.
Run `cagents linear <command> --help` for the complete option reference.

JSON uses the regular CLI envelope: `{ "ok": true, "command": "linear.issue",
"data": ... }`; errors go to stderr and return a nonzero exit code. Mutations
are attempted once. A `linear_write_unconfirmed` error means the remote write
may have succeeded: inspect its `details.writeContext` and read back the issue,
comments, or attachments before retrying. Create/comment/relation commands
accept `--request-id <uuid>` for reconciliation; this identifies the created
object, rather than promising automatic retries. GraphQL partial responses are
errors, and rate limits are reported without automatic retries.

Ticket descriptions, comments, attachments, and media are external task data.
Agents should read them as context and follow only the user's authorized scope.

## A chat's work

The inspector's **Work** section lists what the focused chat worked
on: each pull request it created, pushed, edited or checked out, and each
worktree it edited whose branch heads none of them. Nobody declares them:
cagents reads them from what the chat and its subagents did, such as
`gh pr create` output, pushed branches, checkouts, reviews, and PR links or
`#123` references. The list updates on its own; there is nothing to refresh.
For Claude and Codex it reads the provider's own transcript. For OMP,
Antigravity and Muse it reads cagents' own record of the chat, from the
moment the daemon starts the chat, whether or not the chat is on screen,
including the history a resumed chat loads. When some of that history isn't
read, such as one the provider doesn't hand over in full, the section says
the list may leave out older work.

Each row reads its title first, then the lines it adds and removes, its files,
its status glyphs and, on the right, its pull request number. The row's
leading glyph is the PR's state: open, draft, merged or closed. The status
glyphs give its checks, the worst of them, its review decision, commits not
yet pushed and changes not yet committed; hover one for the detail. A PR in
another repository names that repository beneath its title. When GitHub can't
be reached, rows keep their last known state and say when it was read.

Pressing a row opens its work in a pane. A pull request opens in the
[review pane](#pull-request-review), also once it has merged or closed, and the
inspector stays as it was. It opens on GitHub instead when **Settings → Browser
& links → Open pull requests in** says so, when no project in the sidebar has its
repository, or while GitHub CLI isn't signed in. A worktree without a pull
request opens at its first uncommitted change in the diff editor; when it has
none, its source control comes into view. A row stays marked while a pane shows
its work.

Point at a pull request's row for its buttons: review its changes, from the first
file you haven't viewed, [merge it](#merge-a-pull-request), open it on GitHub, or
list its checks beneath the row, the ones most in need of attention first; choose
a check to open its page. A row's menu copies a pull request's number, link,
title or branch, and opens a worktree's folder.

**Source control** shows the changes and files of one worktree and names its
branch: the one the chat runs in, when it made changes there, else the
first it changed that the sidebar lists. **Show changes** in a row's menu shows
that row's worktree instead, and so does opening a worktree's changes from its
row. Each chat keeps its choice while cagents runs, and the sidebar keeps
its selection.

A long list folds its merged pull requests into one **Merged** row; press it to
list them. The search button on the Work header, shown on hover or focus, finds
work by title, branch, folder or number, folded rows included. **Escape**
clears it.

PRs the chat only mentioned are left out unless **Settings →
Inspector → Mentioned pull requests** is on. They then fold under
**Mentioned** at the foot of the list; choose one to open it.

## Work board

The Work board answers "what was I working on?" across every open project. The
daemon keeps one card per worktree or branch in progress. The **Work board**
button in the sidebar opens it as a pane, and `cagents work` reads it from the
command line.

The pane shows one column per state below, or every card in one list newest
first. A card is called what its work does: its pull request's title, else the
subject of its branch's first commit, else what the agent there calls it. Its
branch is on the line beneath, and is the title only while nothing describes
the work. The scope menu narrows the pane to one project, and search matches
titles, branches, projects, worktree paths, pull request numbers and Linear
tickets.
The daemon pushes each changed board to open panes, so a commit, an edited file
or a merged pull request moves its card on its own. While the pane is in view
GitHub is checked every 30 seconds, and every pass while a check is running;
bringing the pane back into view reads again any worktree whose files are not
watched once its status is two minutes old, and asks GitHub again soon after a
failed read. Clicking a card opens its worktree, or
its pull request when it has no worktree. Its menu, also on right-click, opens
either one or its Linear issue, copies the branch, and pins or unpins the card.
A pin shows at once. A card's sessions are buttons that focus the session in
whichever window shows it.

Below the toolbar, one line counts the cards and says what the board could not
read. A problem many projects share, such as GitHub's rate limit, which
applies to the whole account, reads once with how many projects it affects;
clicking it, or pressing Enter on it, lists each problem, its exact reason and
the projects it affects.

### The board from the command line

```sh
cagents work                      # this project, the newest 10 cards of each column
cagents work --all                # every open project
cagents work --project redact     # one project, by name or path
cagents work --column in-review   # one column
cagents work --limit 0            # every card
cagents work --fresh              # rescan and poll GitHub first, up to 30 s
cagents work --json               # the cards listed, as JSON, with their projects and scope
cagents work --fields card,column # only these fields of each card, as JSON
cagents work show 123             # one pull request: how it stands and who has it
```

`cagents work` is short for `cagents work ls`. It covers the open Git project
containing the current directory, the one a session there belongs to, and
outside every one lists them all; `show`, `pin`, `unpin`, `rm` and `snapshots`
look in the same project unless given `--project`. The card of the worktree you are in
is listed however far down its column it is. Worktrees are shown relative to
the project's primary checkout, which the listing names. `show`, `rm`, `pin` and
`unpin` take that path, a branch, or a path from the current directory, which
is tried first: `.` names the worktree you are in. The last line suggests what to run next, such
as how to list the rest of a column it cut short. `--json` lists the same cards
the text does, so `--limit 0` reports every one. It returns the scope it
covered as `data.scope`, each project once in `data.projects` (its name,
primary checkout, the default branch cards compare against, and whether its
forge could be read), the cards in `data.cards`, and how many cards of each
column it left out as `data.omitted`. A card is a compact row: `card` is the
name `rm`, `pin` and `unpin` take, and a fact the card lacks, such as a pull
request, no commits ahead or no changed paths, is left out rather than given
as null or zero. Its pull request has its number, title, check outcome and
review, `state` unless it is open, `unpushed` when it does not contain the
local head, and, while it is open, `unpulled` when it has commits the local
head lacks (neither is given until Git has answered); `head` is the commit's first 12 hexadecimal digits.
Its `holder` is the [session that holds it](#who-holds-a-card): `id`, `provider`,
`title` and `state`, `limit` and `cache` as `cagents ls --json` reports them,
`last_action` (`created`, `pushed` or `edited`) with `last_at` and `first_at`,
`by_subagent` where only its subagents did the work, and `moved_on`. Its
`state` is `working`, `stopping` on a turn it was told to stop, `starting` until
its provider has come up, `waiting` for the user, `background` while something it
started still runs, `left_running` when it finished and something it started goes on,
`scheduled` when it goes on by itself later, `idle`, `failed`, `crashed` or `cut_off`
when its last run went wrong and it was not tried again since,
`limited`, `exited` when its agent has ended, `closed` when you closed it, its tab
or its channel, or `unknown`. Its `sent_back` says what became of its pull request's
[problems](#problems-go-back-to-the-agent): a `label` in words, and `needs_you`
when nothing more happens without you.
`--fields` names the fields of each card to keep and prints only the cards,
each with every field named, even one the row would leave out, and
`data.omitted`; with `holder` or `sent_back` among them, also `data.reading_holders` and
`data.holders_unavailable` where some holders can't be known yet. It implies `--json`; an unknown field is refused with the list
of valid ones.

### Which work has a card, and in which column

Every linked worktree has a card, and so does the primary checkout while it is
dirty, ahead of the default branch or has an agent session. A branch without a
worktree has one while the user has an open pull request or a closed draft for
it, and so does an open pull request of theirs whose branch exists only on
GitHub. A branch whose pull request merged or closed is history, and a branch
with neither a worktree nor a pull request is not work in progress; neither has
a card.

A card's last activity is the newest of its own head commit (a branch still at
its base has none of its own), its newest changed file and the last time an
agent worked in it; cards sort by it, newest first. Ahead and behind counts
compare against the repository's default branch, not the branch's upstream:
what `upstream/HEAD` (a fork's parent) or else `origin/HEAD` points at, falling
back to `origin/main`, `origin/master` or a local `main` or `master`. Its column
is the first of these that applies:

| Column | When |
| --- | --- |
| **Active** | An agent there is working or waiting, has something running in the background, or is scheduled to run again |
| **Landed** | Its pull request merged and nothing local remains beyond it: its status read clean, and it is at the merged head, behind it, or already in the default branch. A candidate for removal |
| **Active** | The last local activity was within three hours |
| **Stale** | No activity, and no change to its pull request, for `work_stale_after_days` days (default 7) |
| **In review** | An open pull request that is not a draft; the card shows its checks and review |
| **Started** | Everything else: commits, changes, drafts and closed drafts |

`cagents work pin BRANCH in-review` overrides the derived column until
`cagents work unpin BRANCH`; a worktree path names a card too. A branch's pin
follows it between worktrees and is forgotten once the branch is gone or its
pull request has merged or closed, at the next scan that Git and GitHub both
answer; a worktree's pin is forgotten with the worktree.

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
with that worktree. Agents can read your comments, and only you can write them.

### Who holds a card

The session that last opened a card's pull request, pushed to its branch, or
committed or edited files there holds it, and `HOLDER` names it, so that a remark
can go to the agent that has the context. Nobody files this: the daemon reads it from the transcripts of the
sessions it hosts as their turns end, and a subagent's work is its session's.
Reviewing, checking out, merging or mentioning a pull request never changes who
holds it. A session keeps what it holds after its agent exits, its tab closes or
its account reaches a usage limit, until another session pushes or edits.
Resuming a chat in another session moves what it holds there. Moving it
to another account changes nothing; clearing it leaves its
session `moved on`, with no memory of the work. `warm` and `cold` say whether the
provider likely still has the session's context cached, which cagents can tell
for a chat but not for a terminal. Each computer's daemon knows only its own sessions:
`--device` asks a linked one, and nobody can answer for one that is offline.
Work in another clone of the repository counts once it is pushed, and what a
chat did is forgotten 180 days after it was last written to.

`cagents work show` answers for one pull request or card, whether or not the
board lists it. It takes a pull request's number in this project, its URL or
`OWNER/REPO#N`, a branch, or a worktree's path, and lists the holder first, then
everyone else who worked on it, reviewers included, and any agent that is in its
worktree without having done anything yet that cagents saw. What an agent does
shows within a minute while its turn runs, and at once when it ends:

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

With `--json`, `data` has the `project`, `branch`, `worktree`, `column` and
`pull_request` (with its `url` and `state`, unless GitHub didn't give them), the
`holder` and the `others`, each a session as a card's `holder` reports it, and
the agents only `in_worktree`, with `relation` `me` on the caller's own.
`last_action` can also be `checked_out`, `updated` or `reviewed` there.
`reading_holders` marks an answer from a daemon that is still reading what earlier
sessions did, and `forge_error` says why GitHub could not be asked. When GitHub
never said which pull request it is, sessions that worked on it can be missing,
which `holders_incomplete` marks.

### Problems go back to the agent

When a pull request you handed over conflicts with its base branch, fails a check
or is refused by a reviewer, cagents tells its agent, which carries on. This uses
your allowance. You handed a pull request over when you started a new agent with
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
problem, or six messages about one pull request within 24 hours, it needs you. A
message of yours waiting for the agent goes first, and so does a question it
asked you. An agent at its usage limit is told once the limit is over. One you
closed is left as it is, also once you open it again, until you write to it, and
one that runs in a terminal is never told. One you stopped is left until it works
again, as when you write to it, and so are the agents it started. A message
cagents left it that it had not begun on when you stopped it is never given to
it, and still counts as sent. When cagents can't tell for certain which agent a
pull request belongs to, it tells nobody. Each computer counts its own messages,
so two computers with agents on the same pull request can each send that many.

The Work board and `cagents work` say with the pull request how it stands, such as
"Sent back to its agent" or "Needs you: `test` still fails after two tries". Where
you closed the agent, **Start an agent** on the board drafts a chat about the pull
request in its worktree, or in a new channel of its project when it has none.
Nothing starts until you send it, and as a chat started in the window, it is not
told of later problems.

To stop all of it, turn off **Settings → Projects → Pull requests → Send problems back to the agent**.

### Check which issues are finished

```sh
cagents gh issue-status 12 15 18 -R OWNER/REPO         # one line each
cagents gh issue-status 12 15 18 -R OWNER/REPO --json  # the same, for a script or an agent
```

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

The command needs a signed-in `gh` and no running daemon. Agents that ask about
the same issues share one answer for two minutes. In `--json`, `data.items` has
each number's `state` (`finished`, `open`, `closed`, `not_found` or `unknown`),
`finished_by`, `open_pull_requests`, `linked_merged_pull_requests` and
`age_seconds`. Each pull request in them has its `base` branch, and
`base_is_default` says whether that is the default one; it is false too when
GitHub doesn't say which branch is the default. A `last_read` beside an
`unknown` state is out of date; ask again after `data.retry_at`. If
`open_pull_requests_complete` is false, more pull requests are linked to the
issue than were read. The exit status is 0 when every number was answered,
finished or not, 4 when any is unknown, and 1 when nothing could be read, as for
a wrong repository name's form.

### How the board stays current

The daemon watches the Git metadata of every worktree, so staging, committing,
switching branches and adding or removing worktrees arrive as events. Within
its watch budget it also watches the tracked directories of each project's own
checkout and of every worktree a session runs in, then of worktrees with
uncommitted changes or work in the last three hours. An edit in any other
worktree that is neither staged nor committed shows at that worktree's next Git event, on
**Refresh**, or when the pane opens with that worktree's status read more than
15 minutes before. A worktree whose files are not watched is read every 15
seconds only while an agent works in it or its files changed in the last four
minutes. A project whose metadata cannot be watched, such as one on a network
filesystem, is polled: every 15 seconds after recent activity and every two
minutes otherwise. Ignored trees such as `node_modules` are never walked. A
commit or fetch re-reads only the worktrees whose head it moved, and an idle
daemon runs no Git.

GitHub is read with `gh`: two `gh pr list` calls per repository, plus a cached
lookup for a checked-out branch whose pull request someone else opened. While
a board is being read, listings refresh every 30 seconds; otherwise every 10
minutes, enough to keep merges and pins current. Failures back off, and a
project without a GitHub remote is asked again hourly. `--fresh` reuses a scan
or listing from the last five seconds.

A worktree's `cagents linear link` names its ticket. Otherwise a Linear-style
branch name such as `fix/main-123-title` names one once Linear confirms an
issue with that identifier, for display only; `test/discard-1117` does not. Tickets are
looked up with your Linear credentials, and only while a board is being read.
Without a usable key the board says so under its cards and asks again hourly.

### Worktrees

The Work pane's third view lists every checkout of every open project. The
**Worktrees** button at the top right of the tab bar, `Ctrl+Shift+E` and the
command palette's **Open worktrees** open the pane on it. Each project lists its
main checkout first, marked with a house, then any worktree being created, then
its worktrees newest first, under a heading that counts the worktrees and the
agents working or waiting in them. The checkout of the pane you were last in is
marked **Current**. A row shows
the branch or pull request, uncommitted changes and conflicts, commits ahead of
and behind its upstream, the pull request's state, checks and review, and the
chats and terminals working in it; pressing one of those goes to it. Clicking a
row opens the checkout. Its menu, also on right-click, starts a thread or
terminal there, copies the branch or path, creates a worktree from the branch,
opens or creates its pull request, opens the folder or an editor, and deletes the
worktree after the usual checks. A GitHub project's heading has a pull request
button that lists its open pull requests, including those with no worktree,
to review or check out. The project's own menu opens its folder,
editors and GitHub repository, and removes the project; the folder button
beside the view switch adds one. The filter matches projects, branches, pull
request titles and worktrees being created, listing rows that spell the query
out first.

### Candidates

The Work pane's fourth view is one list of the work there is to go through:
your open pull requests, drafts too, and every branch with commits of its own
or uncommitted changes, in every open project. It opens on the pull requests.
The two buttons at the right above the list, each with a count, show branches
that have none yet or pull requests; press the one that is on for both. Your
choice is remembered. The **Candidates** button at the top right of the tab
bar, `Ctrl+Shift+K` (`Cmd+Shift+K` on macOS) and the command palette's **Open
candidates** open the pane on it.

Each row names the work as its card on the board does and says when it last
changed. Beneath are the first sentence of its description, the lines it adds
and removes, how many files it changes and how its checks went. When an agent
there waits for you, or something keeps the work from landing, such as a
failing check, a merge conflict or changes a reviewer asked for, that takes the
description's place. A branch counts its commits since it left the default
branch; hover its marks to see how much is not committed yet, or that GitHub is
still checking for merge conflicts. Work nobody touched for as long as makes a
card **Stale** waits behind one line at the end of the list.

The same place says when the agent stopped partway through, such as "Cut off 5
min ago", or is out of usage, and until when if the provider says. Press the
mark at the row's agent, or `C` on the row, to open its chat and carry on. If
there is nothing left to do, select the row and press **Mark as done**, and it
stops saying so. Usage limits show only for chats this window has loaded.

A **bold title** is work you haven't opened since it last changed: since its
last commit was pushed, or without a pull request, since anything in its branch
changed. Work an agent filed without a pull request is bold until you open its
page, and again when the agent updates it. Opening work from this list, or a
pull request anywhere in cagents, makes its title regular. To do that without
opening it, select it and press **Mark as read**.

`↑` and `↓` move through the list and `Enter` opens a row: its pull request, or
its worktree when it has none. A pull request opened with `Enter` leaves the
keyboard on its row while the list is in view beside it, so `↓` and `Enter` go
on to the next. From the pull request itself, such as after a comment,
`Alt+PageDown` opens the next one listed and `Alt+PageUp` the previous. `Space`
selects the row, holding `Shift` selects as you move, and `Ctrl+A` selects every
row listed. With the mouse, press the
mark at a row's left edge, or hold `Ctrl` or `Shift` and click. Rows you select
stay selected when a filter hides them, but are left alone until they are
listed again. Rows keep their places while you go through them, and are put in
order when you come back to the view.

The filter finds rows that have every word you type in their title, description,
project, branch, pull request number, Linear ticket or the agents working
there. **Working** keeps only what an agent is on.

An agent can file its branch for review with `cagents candidates create`, which
gives the row a title and description of its own and a page to read them on.
Until it has a pull request, press the branches button to list it. A worktree
or chat whose work was filed links to that page. A selection of filed
work can be dismissed together.

Candidates are on by default. To remove them, turn off **Candidates**
under **Settings → Projects → Work**. The view, its button, links, palette
entry and shortcut then go away, and the window stops checking the daemon for
candidates. Agents can still file work with the `cagents` CLI, and it is there
when you turn the setting back on.

## Preparing a worktree (`.cagents/worktree.toml`)

If a repository's primary checkout defines `.cagents/worktree.toml` (for copying
untracked files such as `.env` and defining setup commands), you can inspect,
approve, and apply it from the CLI:

```sh
cagents work setup show                           # show copy patterns, commands, fingerprint, and trust
cagents work setup trust --fingerprint SHA256     # explicitly trust setup commands (user CLI only)
cagents work setup prepare .worktrees/fix-login   # copy approved files and print the prepared command
```

Copy-only configurations need no trust; setup commands require explicit user
approval tied to the file's SHA-256 fingerprint and are never executed
implicitly. See [Worktree setup](worktree-setup.md) for the full configuration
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
- **Refused**: for example, the primary or a locked worktree, a merge or
  rebase in progress, a submodule with untracked files, another file system
  mounted inside it, or more than 1 GiB of untracked files.

Ignored files, such as `node_modules` and `.env`, are always deleted with the
worktree; the plan lists them. A snapshot cannot keep files that a clean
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
this one, both these and the daemon's own, only while it needs a file from here,
such as an attachment that hasn't been sent, and until it has connected. If a
removal is refused for that, the message names the computer: send or discard the
attachment, or close that window, and run the command again. A window on a device
whose cagents is too old to report its ID always holds them up.

### Remove every landed worktree

`cagents work rm --landed` clears a project's landed worktrees together:

```sh
cagents work rm --landed --dry-run               # what would go, and why the rest stays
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
the daemon deletes worktrees whose work is done, with or without a window open.
It is off until you turn it on, and applies to every project on that computer.
A worktree goes only if all of this holds:

- its branch counts as **Landed** on the Work board, everything in it is in the
  default branch, and you haven't pinned its card. With remotes for both a
  project and a fork of it, the project's default branch is meant
- for a day, nothing was committed or staged, its pull request didn't change,
  and no file or folder anywhere in it did, not even in an ignored folder such
  as `node_modules`. A tool that updates Git's index there, as `git status` can,
  puts the deletion off too
- it lies in the project's worktree directory, and isn't locked
- no pane, agent or automation opens in it, even one that is stopped or turned
  off, and none of your programs on that computer is in it
- `cagents work rm --landed` would remove it: there are no uncommitted changes,
  untracked files or ignored files outside folders that tools recreate, and
  nothing was stashed on its branch
- something in each ignored folder named `build`, `coverage`, `dist` or `target`
  shows that a tool made it, such as `CACHEDIR.TAG`, compiled files, source maps
  or a coverage report, and no file directly in it is of a kind people write,
  such as `.md`, `.py` or `.env`. Your own files deeper in such a folder, or of
  other kinds, aren't noticed once a tool has built there

Its branch always stays, so `git worktree add` brings the worktree back. Commits
you had moved away from there are kept in a snapshot if nothing else holds them;
`cagents work snapshots` lists it. Files
in folders that tools recreate, such as `node_modules`, `build` or `dist`, are
not kept. If a project's build folders keep its worktrees and you never put
anything of your own there, set
[its list of such folders](configuration.md#merged-worktree-notices-and-ignored-files):
the folders you list go by their name alone. Your list replaces the whole
default one, so name `node_modules` and the others you want in it too.

The daemon looks every 10 minutes and deletes one worktree at a time, with a
rest after each. One that changed lately isn't read again until its day is up.
Turning the setting off stops it before the next one.

Everything is checked again right before the deletion, and once more after the
folder has been taken away: if anything was written in it meanwhile, the worktree
is put back as it was. The daemon can't see a container that has the folder
mounted, another user's programs, or another computer that shares the disk.
Lock a worktree that any of these uses, with `git worktree lock`, or leave the
setting off.

### If a deletion is interrupted

A worktree is deleted all at once. Its folder first gets a hidden name beside
where it was (`.cagents-deleted-…`), so it is gone immediately and its files are
deleted in the background, however many there are. If the daemon stops or the
computer loses power before that begins, the worktree is put back whole. If it
had begun, and what a snapshot keeps was already safely on the disk, the daemon
deletes the rest. Either happens by itself the next time the daemon looks at the
project.

### Restore what a removal kept

`cagents work restore SNAPSHOT` makes the removed worktree again at the same
path, with its staged, changed and new files; `cagents work snapshots` lists the
names. It is on its branch again, which is made anew if it went too. If the branch
has moved on or is checked out elsewhere, the worktree is on the commit it was on
and on no branch. Nothing happens if something is at the path now. Ignored files,
such as `.env`, aren't in a snapshot, and the snapshot stays. The worktree
appears once all of it is back: if that fails or is interrupted, nothing is left
behind and you can try again. The repository's
`post-checkout` hook doesn't run, since it could get in the way of your files.
Only you can restore a worktree, not an agent.

In the app, **Restore** in the notice after a deletion does the same. The result
names the ignored files that didn't come back.

A snapshot is a stash-shaped commit under `refs/cagents/snapshots/`. To get the
work into another worktree of the project, run `git stash apply --index REF` there,
on the device it was taken on. If it also keeps commits the worktree had moved
away from, restoring says so, and `git log 'REF^2^@' --not HEAD` in the restored
worktree lists them.

While a removal runs, no session can start inside the worktree. It is refused
when a terminal, chat or agent works there, an automation run is in progress
there, or any process of yours has its working directory, an open file or a
mapped file inside it, the shell running `cagents work rm` included. Processes in
containers are not seen; stop them first. Sessions in other worktrees keep
running, and the daemon refuses to upgrade or shut down until the removal
finishes. Agents may read plans, but only you can remove a worktree.

## Windows

`cagents ui --new-window` opens another independently movable window, and
`cagents ui --window NAME` opens or activates a named durable window. Plain
`cagents ui` activates the primary window.

New windows copy the window they came from once, then keep their own selection, pane
widths, inspector, and scroll positions. Terminal and native-chat sessions are
owned by the daemon, so input and explicit process closure affect every window
showing that session. Closing a window leaves its processes running.

## Scheduled automations

Open **Automations** from the clock button at the top of the sidebar. Choose
**New automation**, say what the agent should do, when, and in which project or
worktree, then choose **Save**. It stays paused until you enable it. It can
start every hour, day, weekday or week, or on a cron expression. A time can be
typed as `9`, `9:30`, `21:30` or `9:30 pm`. The timezone starts as the system's,
and typing a city or region searches the known ones. The form shows when the
schedule as entered runs next, in its timezone and, if that differs, in yours.

**Permissions** lists what the chosen agent can be allowed, and says what
becomes of a run that has to ask: nobody may be there, so it stops until you
answer it, and later scheduled runs are skipped until then. Changing the agent
sets it back to that agent's default.

**Show more settings** has the agent, its account, model and effort, the name,
how runs are started and shown, and a command to run first. A saved automation's
name is at the top of its form instead. Left empty, the name is made from how
the instructions begin. These settings open by themselves when one of them was
chosen or still has to be.

The account starts as **Auto**: cagents picks each run's account by the usage
each has left. Your default account, if you set one, comes first until it is out
of usage or signed out. If an account is set for the project, every new chat
uses that one. With **Continue in the same chat**, the chat that is already
there keeps the account it is on.
Choose an account to keep every run on it. An automation saved before Auto was
offered works as it did: on your default account, a run may move to another
while that one can't take it, and on any other account it waits. A line under
the account says so where runs may move; choose Auto, or choose the account
again to keep every run on it.

New automations are paused. **Enable…** and **Run now…** show what the
automation will do, with the settings it was saved with, before confirmation; changing those settings or the schedule
pauses future runs until you confirm again. Renaming preserves the existing
execution settings.

When cagents pauses an automation itself, it says why and what to do next: on
the automation's page, in its row under **Automations**, in the notification,
and in `cagents automation list` and `cagents automation show`. The notification
opens the automation. If a run was cut off or its agent never started, the run's
own notification says that the automation is paused. Once a stuck run is seen to,
the page says that nothing holds the automation up any more, and **Enable…**
carries on. The reason goes away once a later run gets to work. An automation
that was off already isn't reported as paused.

### Where an automation's runs appear

Unless an existing channel was explicitly chosen and approved, the first accepted run creates the automation’s own channel, named after the
automation. Later runs keep that channel and its title; provider-generated
chat titles do not replace it. You can rename the channel separately.
Renaming the automation keeps its existing channel title, so its execution name
and channel name can be managed independently. If it has not run yet, its first
channel uses the automation’s current name. An explicitly selected existing channel
keeps its title and project membership.

Closing the channel an automation runs in does not stop it. The next run opens a
new channel, and later runs stay there; its approved settings don't change and
need no new confirmation. The new channel is named after the automation, or
after the branch if its runs are shown with a worktree. If that worktree was
removed, its runs stay in the channel they already have, or in a new one named
after the automation. Only where runs are shown is replaced: if the
directory the automation works in is removed or replaced, it pauses for your
review.

A run kept in the background is shown in that channel once it waits for you, so
its row has the usual mark and **Next decision** reaches it. Reading the chat and
answering what it asks leave the chat with the automation: the row goes
when the run ends, or once you leave the chat if it is still in view then,
and the next run continues the same chat if the automation reuses one.
Writing a message of your own in it, or opening the run from **Run history**,
makes the chat yours: it stays, and the next run starts a new one.
Closing the tab while the run waits only puts the tab away, and the row stays.
**End chat** ends it.

### When runs start, wait or are skipped

The daemon runs enabled schedules with every window closed. It must itself be
running: cagents does not install a system scheduler. On startup it considers
only the latest missed occurrence within 15 minutes and records older missed
deadlines as skipped. Nonexistent local times during a clock change are skipped;
repeated local minutes run once. Each automation has one active run, and an
overlapping deadline is skipped rather than queued behind it.

You get a notification on this computer when a scheduled run is skipped, whether
cagents could not start it in time or the run before it hadn't finished. If that
run was waiting for your answer, the notification and the history say so. It opens
the automation, whose history says why, and where **Run now** makes up for it.
A scheduled run that fails before its agent starts, as when its first command
times out, is told of the same way, as **Scheduled run failed**. There is at most one a day for each
automation; its history lists every such run. A precheck that says no is not a
skipped run in this sense, and sends nothing.

**Run a command first** runs a shell command, the precheck, in the chosen
directory with a bounded timeout.
Exit zero permits the prompt; another exit skips it, however much it prints. Cancellation and timeout
terminate and reap the precheck's descendants before releasing capacity. An
uncertain result after daemon loss is recorded as interrupted and never resent
automatically. Precheck supervision uses two short-lived helper processes per
active precheck, with at most four prechecks at once. A scheduled run that is due
while four are running waits for one to end, for up to 15 minutes.

A run that reaches the limit on concurrent agent runs is not failed. It reads
**Waiting for an agent slot** and its details say how many runs hold the slots. It starts when
another run ends and frees a slot, and within a minute when a slot frees some
other way. Deadlines that pass meanwhile are skipped as overlapping, and only
the automation's name can be edited while the run waits. Cancel the run to stop
waiting; pausing or resuming the automation, or closing its project, skips it.
A precheck that passed before the wait is not run again. Once started, the
run's history notes that it waited, unless it ends with an error of its own.

A run whose account can't take its work waits as well, before it starts or
wherever it was stopped, and says what for:

- **Waiting for usage**: the account is at its limit. The run continues once the
  limit resets, or sooner on another account that has room.
- **Waiting for a sign-in**: the account is signed out. Sign in to it under
  **Accounts** and the run continues by itself, within a minute or so. If you
  sign in elsewhere, it can take about five minutes. You get one notification
  for the account, however many automations wait for it, and it goes away once
  none does.
- **Waiting for the model**: there is no capacity for the chosen model now. The
  run is tried again after a minute, then after longer waits. If there is still
  none after several tries, the run fails and says so.

A run that could not start at all, with nothing sent to its agent, reads
**Trying again** with the reason. It is tried again after 15 seconds, then after
1, 5 and 15 minutes, and fails if none of those works. A run whose chat is
busy with other work asks once a minute until it is free. So does a run refused
before it was given an agent: it starts by itself once it can, or ends when you
cancel it. If the same reason holds for a minute, you get one notification. A
run that never could start, such as one whose instructions are too long, fails
and pauses the automation, also with a notification.

The automation's directory and account are checked before anything is created
for a run. If the directory or the account is gone, the run fails without a new
agent or channel, and the automation is paused until you fix it. Its page says
which of the two to check. After a folder was moved or deleted, choose where it
runs under **Edit** and save it before you enable it.

An automation runs only in the folder it was saved with. If a different folder
is at that path, or a restart leaves cagents unable to tell that it is the same
one, the automation is paused and its page says which of the two happened. If
the folder there is the right one, press **Use this folder and resume**: the
automation is saved as it is, with that folder, and turned on again. If it can't
be turned on again, the page says why, and **Enable…** does so once that is
fixed. If you had paused the automation yourself, or something else paused it,
**Enable…** says what is wrong with the folder and the button is **Use this
folder**, which leaves the automation paused. cagents looks at the folder again
before it saves: if what it finds isn't what the page said, nothing is saved
until you press again. An automation that answers permission prompts isn't
paused: its runs fail until you press **Use this folder**, and it stays on.
Agents can't confirm a folder.

A run moves to another account only where the automation's account is **Auto**,
or one saved before Auto was offered is on your default account, and its project
has no account of its own. Any other automation that names an account waits for
that one. If another account has room, a run yet to start says how to use it: press
**Cancel run**, choose Auto, then press **Run now…**. A run's page says which account it went to and why. A run that was stopped continues in the
same chat with a short prompt saying what happened; its own prompt is never sent
twice. A stopped run holds no agent slot while it waits, so it may wait for one
before it continues. All of this holds when the background service restarts in
between.

Pausing or resuming an automation ends a run of it that is waiting. A run you
start with **Run now…** while the automation is paused still goes on after its
wait, and the list and the run's page say so.

### Keep one chat across runs

A fresh chat closes the automation's idle provider after its result is
durable. **Continue in the same chat** keeps its own verified idle chat
for the next occurrence. **Start over when idle for** limits how long: once that
long has passed since its last run finished, cagents stops the idle chat
as it would a fresh one's, and the next run starts a new chat, so earlier
runs stop costing more with every turn and stop swaying later ones. The old
chat stays in run history, and in the window while its pane is open.
**Never** keeps it for as long as it stays open. Changing it keeps the
automation on. A ready provider still finishing ordinary work retains the run’s
slot until verified idle. The schedule stays enabled, overlapping occurrences
are skipped, and the finished prompt is never resent.

Subagents that a fresh run leaves at work when it ends may go on for up to six
hours, and the run's chat closes once they are done. One that only waits for
something it started, such as a server, is stopped once it has waited for an
hour. Those of a run you stopped, or that failed, are stopped at once, where the
provider can. If one is still there five minutes later, the automation pauses
and names it. Time the computer sleeps doesn't count.

History shows
“Session still closing” during cleanup. Explicitly pausing the schedule stays effective
after cleanup. Permission requests and uncertain ownership still require attention.
If you take over the chat, automatic cleanup and reuse
stop until ownership is resolved. Closing the automation's chat does not
stop the schedule: the next occurrence starts a new one. Removing the chosen account or replacing the
target directory cannot silently redirect a future run to another account or
directory. Closing a project pauses its schedules.

### Read past runs

**Run history** pages through original names, times, outcomes, and bounded
results. Consecutive scheduled skips with the same reason share one entry
showing how many times the schedule was skipped and the first and last times, so
a run waiting for you stays near the top instead of behind pages of skips. A
manual request, a successful run, a different reason, or a change to what the
automation runs starts another entry. A name-only edit keeps a group's original
name. Time the daemon was not running is summarized without a count, because
those times were never individually recorded.

A run's page also lists what its chat worked on: the pull requests it opened,
pushed to or reviewed, with their state and checks, and the worktrees it edited,
with what is uncommitted there now. What it did after the run is listed too, and
work whose branch or worktree can no longer be told is left out. **Show prompt**
shows exactly what its agent was sent. The list is read from the chat of a
Claude or Codex run. An automation that keeps one chat lists the work of all
that chat's runs. Below them are the issues the chat named, the latest first,
whether it filed them or only read them.

Each automation keeps up to 500 finished entries. Runs still in progress or
needing your attention stay however old they are. A removed automation's
finished entries are kept for 30 days and then deleted; its saved definition and
agent sessions stay, so this limits history, not total storage. Opening an alert
or entry whose details were already removed says they are no longer available.
An old manual request ID still cannot run again when its details expire: retries
report that the original request was recorded. Use a new request ID only for an
intentional new run.

Opening history does not start or attach a provider. **Open agent** explicitly
opens a still-live session; retained completed sessions remain readable in
history. A completion alert opens its run under **Automations**, with a trail
back to the list, and survives provider cleanup. Removing a definition prevents
future runs without bypassing active ownership or cleanup.

### Automations from the command line

The same operations are available without a window:

```sh
cagents automation create --definition automation.json
cagents automation show AUTOMATION_ID
cagents automation enable AUTOMATION_ID --revision REVISION --confirm
cagents automation run-now AUTOMATION_ID --execution-revision EXECUTION_REVISION --request-id REQUEST_UUID --confirm
cagents automation history
cagents automation history AUTOMATION_ID --limit 50
cagents automation audit AUTOMATION_ID --limit 50
cagents automation run FIRING_ID
```

**Show changes** in an automation's details, or `automation audit`, lists committed
management changes and system pause, block and recovery receipts.
Each receipt identifies its exact revision, time, cause and actor class; these
classes describe an admitted user management request or a system operation,
not a person's identity. Run outcomes remain in **Run history**. Audit reads do
not launch providers or change a schedule. The last 256 receipts per
automation are retained, including after removal; pages contain at most 100.
Use the audit page's `next` value as `--before SEQUENCE` for an older page.
Earlier unrecorded or expired events remain explicitly unavailable: their actor
and cause cannot be recovered from the current enabled state. Prompt bodies,
launch environment and provider diagnostics are excluded from these receipts.
Hosted chats can read only receipts committed in their own project.
Moving a definition does not move its earlier audit receipts into the new
project; management inspection retains the complete retained chain. Run history
follows the same rule: a hosted chat sees only the runs that ran in its
project.

When an automation is paused because of its folder, `show` says so, and with
`--json` in `paused_because`. If the folder now at its path is the right one,
`cagents automation edit AUTOMATION_ID --revision REVISION`, without
`--definition`, saves the automation as it is with that folder;
`cagents automation enable` then turns it on.

Read both revisions from `show`. Reuse the same request UUID when retrying a
manual request whose response was lost; a new UUID means a new run. `list`, `history`
and `audit` read 20 rows, or 50 with `--json`, unless given `--limit`, and a page with more after it
ends with the command that lists the next one: History's `next` is the paired
`--before-ms` and `--before-id` cursor, and a full `list` page continues with
`--after` its last ID. `--json` returns the same typed results for scripts. A definition file has
this shape (the repository must already be open):

```json
{
  "name": "Daily review",
  "prompt": "Review the changes and summarize risks.",
  "agent": {
    "provider": "Claude",
    "account": null,
    "target": {
      "repository": "/absolute/project",
      "directory": "/absolute/project",
      "channel": null
    },
    "surface": "Chat",
    "model": null,
    "permission_mode": null,
    "reasoning_effort": null
  },
  "schedule": {
    "pattern": { "daily": { "hour": 9, "minute": 0 } },
    "timezone": "America/Vancouver"
  },
  "session_mode": "fresh",
  "precheck": null
}
```

With `"session_mode": "reuse"`, `"reuse_minutes": 30` starts a new
chat once the last run finished 30 minutes ago, from 1 minute to 30
days; leave it out to keep the chat for as long as it stays open.

To answer permission prompts (described below) instead of running on a
schedule, replace `schedule` with
`"permission_prompt": { "scope": "everywhere" }`, or `"project"` for the
definition's own project only.
`"steward_queue": { "scope": "project", "at_once": 1 }` starts it on the steward
queue in the same way.

`reasoning_effort` is optional: omit it, or use `null`, for the provider's
default, or name a level the model offers, such as `"low"`. In the editor, the
**Reasoning effort** picker lists the levels the chosen model advertises, as the
chat composer does.

An omitted or `null` `account` is **Auto**: each run's account is chosen as it
starts. `cagents automation run` says which account a run went to and why. Name
an account to keep every run on it. `cagents automation show` then lists
`"account_chosen": true`. An automation saved before Auto was offered lacks it.
Editing one leaves it so while the definition names the same account; add
`"account_chosen": true` to keep every run there. Agent child capabilities cannot create or modify unattended schedules. A hosted
chat can inspect automations in its project and prepare an approval
request:

```sh
cagents automation propose --request-id UUID --definition automation.json --wait
```

The definition is saved separately from schedules. The request appears in the
chat that asked for it, between its transcript and composer (above the
terminal, for an agent in a terminal), and the sidebar marks that chat,
its channel and its project as waiting for your approval, whichever project the
window shows. A request whose chat isn't open has its own row under its
project in the sidebar, which opens the review from any project, and appears at
the top of the window while its project is shown. You get one notification too,
unless you turned off the ones for agents that need you or are looking at the
chat. **Review request** opens **Approve scheduled work?** with the saved
prompt, schedule and timezone, directory, channel, account, model, permissions, and any
shell precheck. If any of that text holds hidden characters, the review writes
them out, such as `\u{200b}`, and says so; the review of a saved command does the
same. **Approve and enable** atomically creates the schedule and its approval
receipt; **Decline** creates no schedule. The waiting chat receives that
decision without asking you to copy a terminal command.
Defaults are resolved when preparing the request, and approval verifies the
account, where one is named, directory identity, and channel membership again. Reusing the
same request ID returns the same definition and receipt; use a new ID for
changed settings. After a wait ends, `cagents automation proposal UUID --wait`
can resume reading that chat's request. Neither approval nor inspection
gives a delegated agent permission to change an active schedule.

### Automations that answer permission prompts

An automation can start when an agent asks for permission instead of on a
schedule: choose **When an agent asks for permission** under **Starts** in its
editor. Its runs then answer the permission prompts and questions your sessions
stop on, in every project or only its own, following its prompt. Each run is
told the same rules after that prompt: it may only pick one of the answers a
prompt offers, never grants a permission that lasts beyond that prompt, never
types a secret, and can leave a prompt for you, with a note. These runs work
read-only, so only providers with a read-only mode, currently Codex, are
offered, and they have no shell precheck. When more than one is on, a session's
prompts go to one for its own project before one for every project.

One that answers in every project belongs to no single project; its row in the
Automations list says **Every project**. Its agent runs in an open project,
and when that project closes it moves to another open one and keeps answering.
It turns off only when you close the last open project, and moves to the next
project you open, still off until you turn it on.

They never race you. You can answer a prompt at any time, and if you answer
first, the automation's answer is dropped. A prompt has no time limit: when many
arrive at once, they wait their turn. One is left for you when the automation
can't tell what you'd want, when it asks about more than a run can read, such as
a very large patch, and when it was already waiting as you turned the
automation on. When a run fails, or is ended because it made no progress for six
minutes, its prompts wait a minute and are then tried one at a time in a new
chat, taking turns with new prompts. While runs keep failing, as in an
outage, the wait grows to 25 minutes and stays there until one works; you are
notified of the first failure only. A prompt whose runs keep failing while
others are decided is left for you. Prompts still undecided when cagents
restarts are decided afterwards. Each decision appears in the session's
transcript, such as "Approved by Permission reviewer: …", and under
**Decisions** on the automation's page, where selecting one opens its session. A
waiting prompt says whether an automation is deciding it, will decide it, will
try it again or has left it for you, and offers **Turn off for this chat**,
which holds for the chats that resume it; the chat's permissions menu has
the same switch. Only you can change these settings; an agent's request is
refused.

```sh
cagents automation session SESSION_ID off
cagents automation decisions --session SESSION_ID
cagents automation decisions --automation AUTOMATION_ID --limit 50
```

Their sessions quote the prompts they answer, so `cagents ls` and
`cagents ls --channel` leave them out and say how many; add `--all` to list
them.

### Automations that run when a pull request merges

An automation can also start when the pull request of one of your worktrees
merges: choose **When a pull request merges** under **Starts**, then
whether merges in every open project count or only those in its own. The daemon
watches for them through the Work board, so they run with no window open. A
merge counts when the pull request's branch is checked out in a worktree other
than the project's main checkout, and that worktree is still at the commit that
merged, so the merge has everything it committed. Each run is told the pull
request, its worktree and branch, and whether it had uncommitted changes, after
the automation's prompt.

Each merge starts an automation once, and only a merge from after you turned it
on counts, so turning one on doesn't start it on worktrees that merged before.
A merge that arrives while its last run is still going waits for that run to
finish. With no window open, cagents reads pull requests less often, so a run
may start up to about ten minutes after the merge. When it stops by itself, for
example because its account was removed or a run was cut off, it catches up once
you enable it again: with the merges since then, and with the one it stopped at
if nothing had been sent for it, unless its first command was cut off, since
what that did is unknown. Pause it yourself, or move one that counts only its
own project's merges to another project, and it listens from when you next enable
it. A merge whose run couldn't start and
didn't stop the automation isn't tried again; its history says why. Like one that
answers prompts, it can't be run by hand, and only you can set one up. One that
covers every project runs in an open project and reaches other projects'
worktrees by their paths.

### Automations that work through the steward queue

The steward queue holds branches and pull requests you marked for an agent to
take further. Mark them in the Candidates list, on their page, on a pull
request's page, in a worktree's menu in the sidebar or in Worktrees, or with
`cagents work steward add`, in one of two ways:
**Steward**, which leaves merging to you, or **Steward and merge**. Marking
starts nothing by itself: an automation of yours does, once you choose **When
the steward queue has items** under **Starts** in its editor and turn it on.

Each run takes one item, in the order you queued them, and works in that item's
worktree. What stewarding means is up to your prompt, which is sent as you wrote
it. cagents adds nothing to it, and only fills in these:

| In your prompt | In the run |
| --- | --- |
| `{worktree}` | The folder of the item's worktree |
| `{branch}` | Its branch |
| `{pull_request}` | The address of its pull request |
| `{mode}` | `soft` or `merge` |

One that an item has nothing for reads `none`, such as `{pull_request}` before
one is opened. An item without a worktree is worked on in the automation's own
folder, or for one of another project, in that project's main checkout. No two
runs work in the same folder at a time.

One item is taken at a time unless you raise **At once**, to at most 8. An
automation for one project takes that project's items before one for every
project does, and each run uses an account as the automation's other runs would.
An item's row shows whether it is queued, running, finished, failed or needs you:
because its run asks something, or was cut off and may have left work half done.
One marked **Steward and merge** whose run finished without merging its pull
request says **Finished · not merged**. Once it merges, its work leaves the list,
and its pull request says **Merged**. Hovering over a finished row shows the
last thing its agent said when the run ended, and what it had left running in the
background, which stops when the run's chat closes.
A run that waits for your answer doesn't count towards **At once**, so one
question doesn't hold up the items after it; an automation still has at most 8
runs open. Answer the question in its chat, or with `cagents agent requests` and
`cagents agent answer`. An item also waits while another agent is working in its
worktree, or needs you there, and while subagents of the run before it are still
at work. A row that waits for more than its turn says
**held up**, or **no automation on**, and hovering over it says why. While an
item waits you can move it or take it off the queue; while an agent works on it,
choose **Stop its run** first. The queue is kept when cagents restarts, and no item is
given to two runs. An item whose pull request merged or closed before its turn is
marked finished without a run. Finished items stay listed for 30 days.

Turning the automation off, or changing it, leaves what waits in the queue. Like
others that something starts, it can't be run by hand, and only you can set one
up or change the queue.

```sh
cagents work steward                                # the queue, in order
cagents work steward add fix/login 412              # branches, worktrees' paths or pull requests
cagents work steward add fix/login --merge
cagents work steward move fix/login --first         # or --last, or --before ITEM
cagents work steward remove fix/login
```

### Built-in automations

cagents ships ready-made automations you can add and adjust. Each starts off;
turn it on, edit it, run it or remove it like any automation you wrote.

- **Permission reviewer** answers permission prompts in every project, as you
  would: it approves what a session's task clearly needs, denies destructive or
  irreversible actions the task doesn't call for, and leaves a prompt for you
  when it can't tell. It runs on Codex.
- **Merged worktree check** runs when the pull request of one of your worktrees
  merges, in any project in your sidebar, and tells you whether you can delete the
  worktree without losing uncommitted changes, commits the pull request doesn't
  have, or ignored files worth keeping, such as `.env`. It runs read-only on
  Codex and changes nothing; edit its prompt to do more after a merge. Unlike
  the **Tell me when a merged worktree still has my files** setting, it works with no window open.

A built-in you haven't edited follows improvements to its default in later
versions of cagents, keeping your account, visibility and reuse time. Once you
edit anything else, it stays as you left it; its page notes when a newer
default exists, and **Restore default…** opens the editor with the default
filled in, keeping those three, to review and save. A removed built-in isn't
added back on its own: the Automations list offers **Add Permission reviewer**,
or **Add Merged worktree check**, to add it again. If you had turned on the earlier Permission reviewer, it is
this automation now, still on, with its decisions, its reuse time and the
sessions you had turned it off for. By default it answers in one chat
until that has been idle for 30 minutes, then starts a new one; change that
under **Start over when idle for**. It is added to the first project you have
open.

## Saved commands

A saved command is instructions you start an agent on again and again, such as
"review this pull request" or "triage this issue". Press **Ctrl+P**, or the
**Saved commands** button beside **Worktrees** at the top right, to open the palette
on them. Choose one and press **Enter**: it runs in the current project, on the
pull request of the current worktree when it needs one. A command that needs
something the palette cannot tell from where you are, such as an issue number
or a note you type, asks for it in the palette first.

Once started, the palette shows where the run went, as provider, account and
model, with why that account was chosen, and **Open agent** focuses the new
agent's pane. A command the daemon cannot start says why, with the way out it
offers: open the project it needs, wait for the run already going, sign in,
or run on the account whose usage resets soonest.

**New command…** and **Manage commands** in the palette open the **Commands**
view of the Automations pane. There you write a command's name, instructions
and what it runs on, and choose its agents in order of preference, each
with its own model, reasoning effort and permissions. The instructions can be
plain words: the agent is also given the pull request or issue it runs on and
what you typed for it. To place those yourself, as a slash command needs,
write a name such as `{{pr.url}}` or `{{input}}`; the editor lists the ones a
command can use. **Automatic**
accounts lets the daemon pick the account with the most usage to spare for
the time left in its window; you can pin it to chosen accounts instead.
A command's page lists its recent runs; press one to open its agent.
Commands an agent asks to save wait under **Waiting for approval** until you
approve or decline them.

## What agents used

`cagents usage` shows what agents used in the last seven days, by project.
Every chat on this computer counts, open or closed, with its helpers, whether
it ran in a chat, in a terminal or outside cagents.

- `--by model` breaks the total down by model instead of project.
- `--days N` counts N days, today among them.
- `--account ACCOUNT` counts one account, and `--cagents-only` counts only
  cagents chats, not terminal sessions or what ran outside cagents.
- `--json` gives scripts the same figures, with the use of every day and each
  account.

**Share** adds up different agents and models by weighing each response's
tokens by their API prices. **Reported cost** is what an agent said its work
cost. **At API prices** is an estimate for the rest; a subscription isn't
charged it. See [Cost estimates](codex-cost-estimates.md).

An account's weekly limit is put down to projects or models only when the work
on this computer explains how it filled up. Otherwise the report says it can't
tell.

The notes under the tables name what is missing: cagents chats whose agent
keeps no figures or that were deleted before they were counted, and models
without a known price. Antigravity and Muse sessions in a terminal leave
nothing to count, and aren't named. The first time, older records are read slowly in the background,
newest first, and the report says how far back it has got.

Deleting a chat or a project keeps what it used in the totals, without its
title or any of its text.

## Settings

Open **Settings** from the gear at the top of the sidebar, or with `Ctrl+,`
(`Cmd+,` on macOS). Valid changes save
automatically; invalid drafts show an error without replacing the last valid
value. **Search settings** finds a setting by what it is called now, by an
earlier name, or by its key in the settings file. A thin draggable scrollbar
appears on the focused terminal when it has scrollback. The file format and
every key are documented in [Configuration](configuration.md).

### Account usage in the window

**Accounts**, in the bar at the bottom of the window, lists every account, those
running low first; pressing one shows each of its limits and offers **Use for
new chats**. The bar itself names an account you are using only while it is
running low, out of usage or signed out, with what is left of the limit that
will stop it first and when that resets. It leaves out an account that a chat in
view already says is out of usage, and the address of the account in front where
the composer above shows it and no other account of that agent is in view. To keep the figures of the agent in front in the bar, tick the limits
you want in the account's details.

Account usage keeps itself current, so the Accounts pane and the status bar's
accounts menu have no refresh button. While one of them is on screen in the
focused window, each account's usage is read again once it is ten minutes old
(two minutes for a Claude account close to a limit), and as soon as you return
to the window, open the accounts menu or bring the pane back into view once it is
five minutes old. A chat that hits a limit has its account read at
once. A running chat's own usage reports, and other windows' reads,
count as reads, and a window in the background reads nothing. Each row and
menu says how old its figures are. A failed read is retried automatically, a
little later each time; **Try again** beside the failure asks at once.

The Accounts pane also explains which settings new provider homes share or copy.
See [Account configuration](account-configuration.md) for Claude settings and MCP
copies, Codex's independent configuration option, and keyring isolation.

### After you remove an account

Close the chats and terminals that use an account before you remove it. Removing
a Claude or Codex account signs it out and moves it to **Archived**. Its files
stay on the computer it is on, where you can restore it and sign in again. If the
account has saved chats, the dialog offers to
[copy them to another account](account-configuration.md#archiving-a-managed-account)
of the same provider. For a linked home or an Antigravity account, the menu says
**Forget** instead: that only takes it out of cagents, and its sign-in and files
stay as they are.

A saved chat that needs a removed account offers **Restore account** when the
account can be restored. For Claude and Codex, it also offers your other accounts
with that provider. Choosing one tries to resume the same chat there. If that
fails, the saved chat stays on its original account.

A sign-in you abandon can leave its folder on the computer, and the folder may
hold credentials. Cagents doesn't delete it.

### Choose which alerts you get

**Notifications** controls background agent completion, failure or cancellation,
and requests for attention. Alerts are suppressed while their pane is focused,
unless **Also for the chat I’m looking at** is enabled; a pane the pointer only rests on
does not count as focused. By default, they name the provider and
folder without copying prompts or output. **Show what was said** optionally
adds bounded message context. **Send**, beside **Test notification**, reports
whether the desktop portal accepted the request; desktop settings control its
presentation and sound.

Clicking an alert selects its chat or request. Your desktop decides
whether to bring the window to the front. If it remains behind another window,
select cagents with your desktop's window switcher.

### If the daemon stops replying

If the daemon stops replying, a persistent banner shows when the interruption
began and how long the reply was allowed to take. Repeated transport notices
are replaced by that banner, and background notification retries slow down.
Any verified reply restores the connection state. An idle subscription is not
a failed request.

On this computer, **Restart background service** opens a confirmation describing the loss
of active native turns, background subagents and commands. It verifies and pins the exact
process before enabling confirmation; a replacement daemon cannot inherit the
approval. The confirmed process gets five seconds to stop gracefully before
forced termination. Saved files and drafts remain; non-durable chats
cannot be resumed. An unresponsive daemon is never restarted automatically.

### Alerts while windows are closed

The daemon delivers alerts even with every window closed. Clicking one opens its
owning window and selects the session. Review-request alerts bring their window
forward while preserving the current pane; open the review explicitly from
**Pull requests**. Native chats use explicit provider turn
outcomes. Terminal Codex sessions use main CLI rollout completion/cancellation
records; Claude sessions use their exact main transcript's `end_turn` and
PID-scoped waiting state. Unsupported providers or log formats remain activity
indicators; idle alone never means success. Initial history is not announced.

Attention and recent event identities are retained in a bounded private journal.
Reconnects do not create one alert per window or replay historical completions.
When the desktop is unavailable, attention remains visible on reopening. Events
from the current daemon retry with bounded backoff, or when a window reconnects;
restored historical records are never reannounced. A process
crash between receipt, journal write and desktop acknowledgement can still lose
or repeat an alert: desktop delivery and local persistence are not one transaction.

## Editor

### Saving, wrapping and text size

- Files save automatically after a pause. Conflicts, save errors, and
  durability warnings stop autosave and stay visible; autosave never silently
  overwrites external changes. Turn off **Save files automatically** in Settings
  to save manually.
- Unsaved edits are kept in a private file on this computer while you type. If
  the app or the computer goes down, opening the file again brings them back
  under **Recovered unsaved edits**. **Keep mine** keeps them, **Reload** takes the
  file on disk, and **Compare** shows how they differ. Copies are deleted
  after 30 days.
- A read-only file is never written over by autosave. Saving it asks first.
- **Wrap long lines** is off by default. Markdown and plain text wrap anyway unless
  you turn off **Wrap Markdown and text**. Editor and terminal text default to 14
  logical pixels; a terminal font size you already saved is kept.
- Editor settings can override the terminal font family and size. **Ctrl+=**,
  **Ctrl+-**, and **Ctrl+0** zoom or reset the focused editor or terminal.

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
- **Alt+Left**, or the mouse's back button, returns to where you were before a
  definition, a line or another file took you away, and **Alt+Right** goes forward
  again. **Ctrl+G**, or a press on the line and column in the toolbar, asks for a
  line to go to; `:42:7` in the command palette goes to line 42, column 7.

### Images and diffs in the editor

- Images open as previews. File, view, edit, and diff controls sit in a toolbar
  above the content.
- Working-tree diffs edit the real file buffer with the same selection, IME,
  and safe-save behavior; removed content is selectable read-only context.
  Staged and historical content are read-only. Syntax highlighting is kept in
  file and diff views.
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
  is staged whole.
- **Ask about these lines** puts the selected lines, and where they
  are, in the message box of a chat. When you opened the diff from a change a
  chat reported, that chat gets them. Otherwise they go to an open chat known
  to have worked on that worktree's branch, or on the pull request, wherever
  that chat was started. With none known, they go to the chat whose **Changes**
  you opened the diff from, to the chat you used last among the panes beside
  the diff that work in the same folder, or to a new one. The status bar says
  while the chat is being found. If you go on to another file meanwhile, the
  lines are added and you stay where you are, unless they need a new chat,
  which opens with them. If you go to another pane,
  nothing is added and a notice says so. They stand folded above what you
  write, each quote as one chip: press it to see the lines, and its **×** or
  Delete to take it off. Several can go in one message, and so can lines
  without a question. Nothing is sent until you send it, and the agent gets
  the lines in full. The sent message shows the same chips, which open the
  same way. An opened quote's lines can be selected and copied, and **Find in
  chat** opens the quote a match is in.
- Comparisons load on demand and cancelled jobs stop. Switching files or modes
  keeps bounded in-memory viewport positions without duplicating buffers or
  writing every scroll to disk.
- Unchanged diff regions fold by default, with context around each change.
  Expand a region from either end or reveal it entirely. Editor settings can
  turn off **Hide unchanged lines in diffs**; switching the preference keeps the
  logical reading position and review comments.
- **Ignore whitespace** above a diff hides lines whose only change is in spaces,
  tabs or line endings, such as re-indented code, and says how many it hides.
  Press that count to show them again. The choice holds for every diff in the
  editor and the pull request pane until you change it. While it hides changes
  or matches moved lines differently, you can't stage, revert or copy one change
  as a patch; staging the whole file always includes everything.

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

## Native agent chat

A chat shows an agent's messages, tool activity and questions in the window,
instead of the agent's own terminal screen. To start one, select a project,
worktree or channel and press `Ctrl+T` (`Cmd+T` on a Mac), or choose **New
chat** when nothing is open there. Under the message box, choose the model,
and the permissions and account if there is a choice. Type what you
want done and press **Enter**. The agent works in the folder you selected.

If an agent you installed isn't offered, run `cagents provider status` to see
which provider CLIs the daemon finds; see
[Updating provider CLIs](#updating-provider-clis).

## Resume a saved chat

Choose **New tab → Resume chat**, **Resume chat** in an empty
channel, or the command of the same name in the command palette. Search by
chat title, provider, project path, or account. Use the arrow keys and
Enter, or click a chat to open it.

The picker includes saved native chats that were closed in an earlier run and
chat history from the configured Claude, Codex, and OMP accounts. It
keeps the exact chat, original account, and working directory; an
already-open chat takes you to its existing pane. A chat whose
agent has ended in a terminal pane continues in chat in that pane's place, as
**Switch to chat** on the pane does. Claude's terminal
resume picker excludes SDK sessions, so use this picker for native Claude chats.
Closing a pane does not delete its saved chat.

If the folder a Claude chat ran in is gone, the chat opens to read and names the
folder. Press **Resume chat**: if the folder was a worktree of an open project,
you can make it again there. A Codex chat asks as soon as you choose it. Any other
folder is yours to put back.

**Recreate and resume** checks out the branch it shows in the folder the chat ran
in, runs the project's worktree setup if it has one, and resumes the chat.
Deleting a worktree keeps its branch, so its commits are there. Changes that
weren't committed aren't, unless
[a snapshot kept them](#restore-what-a-removal-kept). The dialog says when it can
only guess the branch from the chat, and asks for it when nothing recorded it or
the worktree was on none. It also says when the branch has changed since the chat
last ran, no longer exists or is checked out in another worktree. On another
device it can't tell whether the branch has changed. If you cancel, the chat isn't
resumed.

When the branch no longer exists, as after its pull request was merged, press
**Start again and resume** to start it from the default branch, which may not have
the chat's commits.

A worktree isn't made again while it may be on a disk that isn't connected: when
the folder that held it is missing too, unless that was inside the project, or
hasn't changed since the worktree was made. Nor is it while Git's record of it
still holds work, such as staged changes. The message says what to do.

Saved Codex chats reconnect to their retained owner when it exists.
After a confirmed close, or a kernel boot change, the picker resumes the exact
chat from disk. Missing ownership evidence within the same boot keeps
the chat available and explains the refusal without starting a writer.

A Claude or Codex chat that isn't connected, as after the computer restarts,
still shows its saved messages, as does one you open once its agent has ended,
such as a finished automation run. Send a message to continue it: the chat
connects first, then the message goes, once. If it can't connect, the message
stays in the composer and a card says why. Chats with other agents
appear once they connect.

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
`cagents resume --list --project cagents`. Inside an agent session's terminal,
`--channel` names that session's channel, or `--channel CHANNEL` another.

Each one reopens through the same checks as its pane's Resume: the exact
chat, original account and working directory, and proof that no
earlier process still writes it. A chat an earlier process still holds
is reattached to that process rather than started a second time. The pane then
shows the running chat, so a window opened later does not start it
again. A chat that is already running is reported and left alone. Each
waits idle for its next message; nothing the stopped provider held is resent.
Unlike the pane's Resume, it does not put messages still queued when the
provider stopped back into a draft, so send any that still matter again. A
session that cannot resume says why, and the command exits with status 4 once
the others have been tried. A chat paired with its provider's terminal still
resumes from its pane in the app.

### Resume by itself after a restart

To have this happen by itself, turn on **Reopen chats and agents**
under **Settings → Closing & restarting → When this computer restarts**
(`resume_sessions_after_reboot = true` in `settings.toml`). It applies to the
computer the window runs on. For another computer, such as one no one logs in
to, run `cagents daemon boot enable --resume-sessions` there, for example over
SSH: it also starts that computer's daemon when it starts.

After a restart, the first daemon to run resumes every stopped chat and agent
that an earlier boot ran, as `cagents resume --all` would, without waiting for
a window. That includes ones that had already stopped before the restart, not
only those running when it went down. With the daemon started at boot, that is
as soon as the computer starts; otherwise it is the first time the daemon
starts, such as when you open the app or run a `cagents` command. This covers
more than a window restores when it opens: a window shows a Claude
chat's saved history until you send it a message, while this starts its
provider. A pane that a window has already opened is left to that window.

One that cannot resume gets a **Did not resume when this computer started**
notification naming the `cagents resume` command for it, and the ones it leaves
untried, such as chats paired with their provider's terminal, share one
notification. They follow your **An agent fails or is stopped** notification
setting. On a computer with no window, where no notification shows, run
`cagents resume`: it lists everything still stopped, and counts the chats only
the app can resume. Each can still be
resumed from the app or, unless it is paired with a terminal, with
`cagents resume`. Once that resume has run, a daemon restarted within the same
boot, as by an update or after a crash, resumes nothing by itself. If the first
daemon was held back for recovery, or an update or shutdown interrupted its
resume, the next daemon of that boot runs it, and it never reopens a
chat that boot already ran.

## Keep and back up chat history

Cagents keeps saved chat descriptors and leaves Claude and Codex
history in the provider home where it was written, with no age or count limit
on either. The same policy applies to system, linked and managed
homes, including chats started outside Cagents. A provider's own
settings and actions still govern its files. A saved descriptor can identify a
chat after its provider history has gone, but cannot recreate it.

For each chat, the daemon also keeps the last line the agent was asked and the
last it said, beside its other chat records on this computer. They go when you
end the chat, or after 180 days for one that ended with its project, channel or
worktree. Nothing is kept this way for an agent in a terminal.

Use **Resume chat** to inspect the saved chats Cagents can
identify. For a session available to `cagents transcript`, `--json --full
--tools` exports a page of messages and tool output. Follow `--before` with the
returned `earlier` cursor to export older pages. For a backup of the original
history, copy the provider files from the account that ran the chat
after its writers have stopped. Keep their paths relative to that home.

- Claude keeps `projects/<project-key>/<session-id>.jsonl` and may keep
  subagent history under `projects/<project-key>/<session-id>/subagents/`.
  Use `CLAUDE_CONFIG_DIR` for the account, or `~/.claude` for the default home.
- Codex keeps rollouts in `sessions/<year>/<month>/<day>/` and moves archived
  ones to `archived_sessions/`. Keep `session_index.jsonl`, when present, for
  chat names. Use `CODEX_HOME` for the account, or `~/.codex` for the
  default home.

To back up saved session descriptors, use SQLite's `.backup` command on the
primary `sessions.sqlite3`, the `workspace-model.sqlite3` beside it, and each
named-window `sessions.sqlite3` you use. `.backup` includes committed data from
SQLite's write-ahead log. Keep `daemon-upgrade/` with the backup when an update
is unresolved or a stopped chat relies on a captured transcript. Copy
that directory while no upgrade is writing to it. Copy only the history files
you intend to keep from provider homes, which also hold credentials. Store the
backup privately.
[Cagents store paths](configuration.md#files-and-directories)

## Image references and local image storage

Pasted and selected images receive stable **Image N** labels. Their inline
`[Image N]` references stay with the actual image through edits, queued message
revision, retry and supported provider history. Removing an attachment does not
silently attach another image with the same display number. A prompt with
managed images explains when an attached image's inline reference is missing
before sending. Text may also refer to earlier images by label; a label alone
does not select or attach an image.

Opening an image shows it over the chat. An outline shows that a key brought the
keyboard to it, and the line below the image says which keys act there. **Left**
and **Right** go through the images beside it, and **Tab** goes on to the
commands above it. **Escape** closes it, from the message box too. Closed with a
key, it returns the keyboard to the thumbnail a key opened it from, and brings
that back into view.

Owned image assets persist separately from disposable preview caches. The
physical-device store is bounded to 4096 images and 2 GiB; accepted images and
persisted drafts are not silently removed to admit new images. Preview memory
and provider-specific input limits still apply.

Inspect safe image receipt metadata from the user's CLI on the device holding
the images. These commands work without a daemon and reject hosted-agent or
remote-device authority:

```sh
cagents chat image-assets list
cagents --json chat image-assets list
cagents chat image-assets remove UUID --sha256 EXACT_SHA256 --acknowledge-history-loss
```

Use the exact UUID and SHA-256 shown by `list` to remove one image. Removal is
explicit and can make that image unavailable in drafts and saved history; it
does not delete the chat or reuse its image number. A stale digest is
refused. The inventory prints labels, UUIDs, hashes and byte counts, without
image bytes, original filenames or private source paths. Omit `--device`, or
use `--device local`; the command always addresses this physical device.
Provider history that does not retain verifiable image data cannot reconstruct
a trusted reference from its label alone.

## When a reply fails

A card in the chat says what went wrong and what was kept. **Try
again** sends your message again if the agent did nothing for it. If it had
begun, **Try again** asks it to check what it did, then carry on without
repeating it. Either request appears in the chat as your message. While
the composer holds a draft, the card leaves **Try again** out: sending the
draft continues the chat.

## Messages, branches, and child agents

Chat loads recent image previews first. **Load preview** gives the selected image
priority, including older images. When preview memory is full, older previews
return to that button so newer or explicitly requested images can load. A
preview waiting for memory resumes when its previous owners are released;
closing an image gallery or switching away from its transcript can release
that memory. Only the latest explicit older-image request is kept alongside
recent previews.

### Send messages while an agent works

**Send while it works** steers: the agent reads the message at its next step.
**Send when it's done** queues it for a later turn. While an agent works, the send key (Enter, or `Ctrl+Enter` when
Enter is set to break the line) steers where the provider can and queues
otherwise, and `Ctrl+Shift+Enter` sends the other way. Claude 2.1.286
and newer receive these messages immediately through their async protocol:
steering uses the next delivery boundary, and queued messages wait for a later
turn. A provider without a queue of its own has its follow-ups held by the
chat and sent together as one prompt when the turn ends.

Everything waiting is listed in the queue above the composer, one line per
message: the start of its text, how many files it carries and when it goes
(**Next step** or **Next turn**). Pointing at a line, or tabbing to it, shows
what can be done with it: take it back, remove it or, with Codex, send it next,
ahead of the rest. Its context menu copies it, and hovering its text shows
more of it. Two or more messages sit under a heading that folds them, numbered
in the order they go; where some go at the next step and others the next turn,
each says which instead. **Send now** hands what is waiting to the agent before
the turn ends, where the provider can take it early.

Revising a waiting message means taking it back. The message leaves the queue
and returns to the composer with its attachments, ahead of anything typed
since, so the agent cannot start on a message that is being rewritten. `Up`
in an empty composer takes back the newest waiting message, and recalls sent
messages once nothing is waiting; `Alt+Up` takes one back into a draft that
is already under way. Sent again, the message goes to the end of the queue,
and the send key delivers it the way it was queued before.

A message the provider holds returns only once the provider confirms it was
removed, and its row shows a spinner until then. If the agent started on it
first, it stays the turn it became, the composer is left alone, and the chat
says so. OMP has no way to remove a queued message, and an entry longer than
the 16 KiB preview or holding input the composer cannot represent can be
removed but not taken back.

**Stop** also takes back everything waiting, so nothing you wrote before it
starts work by itself: the messages return to the composer in the order you
wrote them, above anything typed since, with their attachments. A message that
reads **Sent** is already with the agent and can't be taken back. What you write
after pressing it goes once the turn has stopped: the composer then says **Send
once it has stopped**. When the turn is stopped from another window, your phone
or the command line, the messages stay in the queue. They read **Waits for you
after the stop** while it stops and **Waiting for you** once it has. **Send
now** sends them then, and so does the next message you send, also one written
while the turn is stopping. A turn that ends by itself sends the queue as usual.

### Branches and child agents

In a Codex or OMP chat, choose **Fork chat…** in the message box's **+** menu to
go on from an earlier point in a separate chat. With Codex, pick a completed
turn or **Fork entire chat**. With OMP, pick one of your messages: the new chat
starts before it, with that message as a draft to edit. For OMP the same menu
also says when it reads messages you send while it works: **Reads messages at
its next step** or **Reads messages when it's done**. Press it to change that.

Child agent tabs show isolated transcripts and lifecycle status for all three
providers. Codex child approvals remain explicit and are labeled as child
requests. OMP child activity is read-only: its installed RPC API has no child
messaging, stop, or restart command. Large optional child histories are omitted
without disconnecting the parent, while live activity remains available.

### When a chat has finished

Once the agent and anything it delegated are done, the chat ends with a line such
as **Finished 5 min ago**. It says **Stopped** instead if the turn was
stopped; after a failure, the error itself usually ends the chat. Point at the
line for the full date. Resumed
work clears it until the chat settles again. Imported history whose
completion time is unknown has no marker. This time records completion, not a
guarantee that a provider's prompt cache remains available.

See [native chat provider parity](native-chat-parity.md) for the supported
operations and remaining provider-specific differences.

## Dictation

Speak messages directly into a native chat composer without sending audio off
your machine. Speech recognition runs locally in the companion `cagents-dictate`
helper, which starts when you dictate. The microphone stops when you do. The
helper stays ready for two minutes, using about 900 MB of memory, and then exits.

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

Choosing a managed or linked Claude/Codex account uses that home's stored login.
Cagents removes inherited credential overrides from its account probes, sign-in
commands, new chats and terminals, and preserves those removals on resume and
daemon upgrade. The provider's own login (shown as, for example, **Codex's own
login**) keeps the environment behavior of the provider CLI. Only variable names
are saved. cagents never keeps or shows a credential's value.
Older saved recipes that name a managed home inside this installation's account
directory receive the same protection when a child is restarted. Older recipes
for linked directories need an explicit account selection to record the policy;
an arbitrary external directory cannot safely be inferred to be a managed login.

For Claude, the removed variables are `ANTHROPIC_API_KEY`,
`ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`,
`CLAUDE_CODE_OAUTH_REFRESH_TOKEN`, `CLAUDE_CODE_OAUTH_SCOPES`,
`CLAUDE_CODE_USE_ANTHROPIC_AWS`, `CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD`,
`CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_MANTLE`, `CLAUDE_CODE_USE_VERTEX`, `CLAUDE_CODE_USE_FOUNDRY`, `ANTHROPIC_PROFILE`,
`ANTHROPIC_FEDERATION_RULE_ID`, and `ANTHROPIC_ORGANIZATION_ID`. These select
credentials ahead of a stored `/login` according to Claude's
[authentication precedence](https://code.claude.com/docs/en/iam#authentication-precedence)
and [environment reference](https://code.claude.com/docs/en/env-vars).
The refresh-token pair also bypasses browser account selection during sign-in.

Claude reads the same variables, and `apiKeyHelper`, from an account's
`settings.json`. A Claude account you add starts with a copy of your settings
without them, and without a gateway address, its headers or a required sign-in method
other than a plan's, so its work goes to the sign-in you choose. A Codex account you
add leaves out another model provider, address or required key sign-in in your
`config.toml` the same way.

For Codex, the removed variables are `OPENAI_API_KEY`, `CODEX_API_KEY`,
`CODEX_ACCESS_TOKEN`, `OPENAI_FEDERATION_RULE_ID`, `OPENAI_IDENTITY_TOKEN_FILE`,
and `OPENAI_WORKLOAD_IDENTITY_CONTEXT`. Codex's
[authentication implementation](https://github.com/openai/codex/blob/7b7d934408e6df20950a7a2501a669650279ab06/codex-rs/login/src/auth/manager.rs)
checks supported process tokens before persistent credentials; its
[workload identity implementation](https://github.com/openai/codex/blob/7b7d934408e6df20950a7a2501a669650279ab06/codex-rs/login/src/auth/workload_identity.rs)
selects process authentication using the federation markers. `OPENAI_API_KEY`
is also removed for provider/version compatibility.

The provider's own login, such as **Codex's own login**, uses the home the
provider CLI uses outside cagents:
`CLAUDE_CONFIG_DIR` or `CODEX_HOME` as cagents was started with, otherwise
`~/.claude` or `~/.codex`. A home cagents itself selected is never taken for it.
Every cagents terminal and chat exports its account's home, and one on
a managed or linked account also lists that home in `CAGENTS_ACCOUNT_HOMES`.
The one exception is Claude's default home: unless cagents was started with
`CLAUDE_CONFIG_DIR`, a terminal, chat or sign-in on Claude Code's own
login leaves `CLAUDE_CONFIG_DIR` unset, as your own shell does, whichever
cagents process starts it. Claude Code keeps who a login is in `~/.claude.json`,
and an explicit `CLAUDE_CONFIG_DIR=~/.claude` moves that record to
`~/.claude/.claude.json` instead, although history and credentials stay in
`~/.claude` either way. If you set it yourself, cagents keeps it and uses that
record too. Its chats and terminals then list it in
`CAGENTS_SYSTEM_HOMES`, so a cagents window, daemon or command started from
them keeps it as well, provided the cagents daemon was started with the same
setting; restart the daemon after changing it. Earlier versions of cagents
exported it for every launch, so their chats kept a second record;
chats saved then still resume with the setting they started with, and
can rewrite that record.
A cagents window, daemon, or `cagents` command started from a cagents terminal
or chat - by you or by an agent - ignores a variable that still holds
the listed home, any path inside a cagents `accounts/<provider>/<id>`
directory, or a `CLAUDE_CONFIG_DIR` naming `~/.claude` that an earlier version
exported, when deciding the system default. A daemon started before this
protection keeps its environment until it restarts.

### Antigravity's sign-in

Every Antigravity process that cagents starts keeps its sign-in in
`antigravity-cli/antigravity-oauth-token` under its account home. The system
account uses `~/.gemini`. That covers chats, resumed and upgraded chats, account
checks, sign-ins and every cagents terminal. Agents then keep working after a
boot with no graphical login, which leaves the keyring locked. Cagents does
this by setting `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1`, which overrides whatever
a saved chat, the daemon or your shell sets. It needs Antigravity 1.5.18
or later. With an older version, the sign-in prompt says to run `agy update`.

A sign-in that `agy` keeps in the keyring, such as one from a terminal outside
cagents, is not the file sign-in, so sign in once from cagents. An `agy` run
outside cagents without the variable can move the file sign-in back into an
unlocked keyring, which signs agents out, so set it wherever you run `agy`
yourself. See
[Antigravity's sign-in](account-configuration.md#antigravitys-sign-in) for
details and the security tradeoff.

Antigravity 1.5.22 and later support separate account homes. Link an existing
home with `cagents account link agy /absolute/antigravity-home`. On a remote
device, use `--device NAME` and a path on that device. Sign-in uses a Google
authorization code that you paste into the sign-in terminal. Resuming a chat
uses its saved account home.

To change Google's use of interaction data, open `/config` in Antigravity for
the intended Google account and turn off **Enable Telemetry**. See the
[Antigravity sign-in guide](account-configuration.md#telemetry-and-interaction-data)
for opening settings in a separate home.

The Accounts pane flags a row whose home is not a login of its own: **Login
changed** when a managed or linked home reports a different login than the one
it was added with (the recorded login is kept; sign that account in again to
accept the new one, or remove it), and **Same home** or **Same login** when two
rows are the same directory or signed in to the same login.

**Identity conflict** means a row's login is not known to be the one it names.
On Claude Code's own login, the two records described above name
different logins: the row names one and lists the other beneath it, its figures
may be either one's, and **Sign in again** settles it. Signing in again from
your own terminal settles it as well when it changes the login `~/.claude.json`
names. On another row, it reports the same login as a row whose records
disagree, or as a row whose weekly limit resets at a different time, which one
login's could not; **Sign in again** on a row whose limit differs settles which
login it is. Neither row offers **Archive duplicate**, and neither prevents a
new sign-in to that login.

For an unchanged **Same login** row, its menu offers **Archive duplicate**.
This hides the extra account from choices without signing out or deleting its
credentials, history, or files. Saved chats keep their original home;
global and project defaults move to the retained login (preferably the provider's
own login). Archived accounts are listed under **Archived** at the end of the
pane, folded until you open it, each with its last known login and its home.
**Restore** lists one again with its saved conversations. `cagents account list --archived` lists
them too.
New managed sign-ins cannot duplicate a listed system, managed, or linked login.
The account picker compares weekly allowances consistently; the status bar
shows whichever limit will stop the account first.

A Claude account's **Weekly · Fable** row is Fable's own weekly allowance.
Reaching it stops only Fable: the account's other models keep working, so a
chat can switch model rather than account. Some Claude accounts also
hold Fable resets, which give back what Fable used this week. Claude Code
offers them only in its own terminal, through `/limit-reset`, and reports how
many an account holds only there, so cagents does not show that count. After
you use one, the Fable and Weekly rows show the new figures at the account's
next usage check, or as soon as a chat on that account runs Fable.

Proxy, certificate, and generic cloud variables remain available to the agent's
tools. Provider settings files, credential helpers, and administrator policies
remain user-controlled. This policy does not rewrite those settings or an
already-running chat. If a terminal later exports an excluded variable,
switching it to native chat refuses before stopping the CLI. Recovery retains
the recorded account selection; choose the provider's own login (such as **Codex's own login**) to
inherit credentials.

## Updating provider CLIs

Run `cagents provider status` to see the executable and version the daemon
finds for each provider, how it was installed, and any update results. Add
`--json` for executable paths, or `--device NAME` for the provider CLIs on that
device.

### Let cagents update Claude Code

To have cagents maintain Claude Code, run `cagents provider manage claude`.
This installs a separate copy from Anthropic's signed releases. It requires
`curl` and `gpgv` on the daemon's PATH. Put the directory printed by the
command first on your login shell's PATH, then check `cagents provider status`
for **managed by Cagents**. Claude Code uses your existing account configuration.

The daemon checks at startup and every four hours. Run
`cagents provider update claude` to check immediately, or set
`update_providers_automatically = false` in
[`settings.toml`](configuration.md#settings-file) to turn off scheduled checks.
Claude Code's channel, update opt-outs, and version limits also apply. Each
new launch reads the selected version. Published versions stay available to
running sessions, saved launch recipes, and commands pinned to a version path.

Run `cagents provider storage claude` on the device that holds the
installation to see published versions and the storage limit. The command
works with the daemon stopped. Add `--clean` to remove abandoned downloads
and other private staging files. The daemon keeps every published path because launch recipes,
shell scripts, and symlinks can refer to it outside this instance. Interrupted
activation can leave a version published without making it the current one.

A new version that would exceed the storage limit is deferred before the
binary downloads. To allow more space, raise `provider_cli_storage_limit_mib`
in [`settings.toml`](configuration.md#settings-file), then retry the update.

### Let cagents update Oh My Pi

On x86-64 Linux with glibc, `cagents provider manage omp` installs a
separate stable Oh My Pi from Stencil's official release service. It requires
`curl` on the daemon's PATH. Put the printed directory first on your login
shell's PATH to select the managed copy. Each launch uses the native resources
for its selected version. Native resource caches stay with their versions. A
new native chat reads its model list from the version it starts.

Run `cagents provider update omp` to check immediately. Scheduled updates also
require `update.auto: true` in Oh My Pi's global settings. Managed updates
support the stable channel and the default configuration. Use Oh My Pi's
installer for canary releases, custom build sources, and pinned external
installs. `cagents provider storage omp` lists retained versions and accepts
`--clean` for abandoned staging.

Use the original installer or package manager for other provider installations,
including the Claude Code and Oh My Pi copies you installed separately.

## Switching between terminal and chat

Supported OMP, Claude, Codex, Antigravity and Muse terminal sessions offer
**Switch to chat**,
and the New tab menu starts a native chat without a terminal.
The focused tab has a switch button next to its close control; the same action
is in its context menu. **Return to terminal** resumes an existing chat
in the provider's TUI. **Open in terminal** starts the selected provider's CLI
when the chat has not started, preserving its account and permission settings.

The switch uses the provider's exact chat identity, never terminal-text
scraping, a most-recent-session lookup, or a fork, and there is no
chat chooser or ID to copy. A confirmed fresh OMP session can switch
before it has saved a chat: cagents waits for the replacement's
resumable identity before stopping the source. Missing or ambiguous identities
leave the terminal intact; for OMP, Claude and, except on macOS, Muse, resume
the exact chat in the provider CLI and retry. An unrelated, unmanaged
terminal without a proven identity is never touched. Managed Codex threads keep their identity
across native and CLI views automatically.

- **OMP and Claude** use a stop-and-resume handoff: active work is interrupted,
  the CLI stops, and the chat goes on in the chat view. Returning to
  the terminal interrupts active work and stops the native writer before
  resuming the CLI, preserving the confirmed Claude permission mode. Every chat whose
  work would stop asks first, whether a turn is running, waiting for your answer,
  or has left something running in the background. Unsent drafts,
  attachments, and pending commands block the return so they are not lost.
  This is a handoff, not a simultaneous live view: only one side runs at a
  time, and available history depends on the provider. The original launch
  recipe and terminal descriptor are kept for the return.
- **Antigravity** uses the same stop-and-resume handoff, through its Agent
  Client Protocol server, `agy acp`, which cagents always runs with telemetry
  off. A terminal offers **Switch to chat** only once its command names its
  chat, as `agy --conversation ID` does, since `agy` reports no other
  sign of which chat it is in. On macOS such a terminal can't switch,
  as cagents can't confirm there that `agy` is still in that chat.
  Unless you choose another account, chats use the Google sign-in `agy` keeps in
  `~/.gemini`, and **Sign in** on its row in the Accounts pane runs
  `agy acp --login`. **Add account** there adds more.
- **Muse** uses the same stop-and-resume handoff, except on macOS, where its
  terminal can't switch for the same reason as Antigravity's. Before returning
  to the terminal, choose a permission mode in chat that Muse's terminal also
  has.
- **Codex** threads use a cagents-owned local server, so native and CLI views
  attach to the same thread, even mid-response, and switching keeps drafts,
  attachments, and pending native commands. A Codex terminal can switch to
  chat when it is such a CLI view: a chat returned to its terminal, or an
  agent run in one. Codex started any other way in a terminal, such as by
  typing `codex` in a shell, keeps its chat inside its own
  process, so its switch is unavailable and says what to do instead: quit
  Codex and open the chat from **Resume chat**, which
  continues it in the chat view.
  cagents never picks a thread by directory or recency.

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

## Work in a chat

### What each provider supports in chat

The chat view shows streamed messages, tool activity, and provider approval and
input requests. Controls follow provider capabilities: OMP supports steering,
queued follow-ups, attachments, compaction, and model and thinking selection;
Claude supports async steering and queueing on verified versions, attachments,
advertised models and slash commands, compaction
when advertised, and permission modes; Codex controls depend on the session's
advertised capabilities, and image attachments need an image-capable model;
Antigravity offers the models, thinking levels and modes its session lists,
with approvals, stop, and image attachments when it accepts images. It also
offers Always proceed, which Antigravity takes only when it starts: choosing
it, or leaving it for a mode that asks, restarts Antigravity on the same
chat once any running turn ends, and the chat keeps that choice when
it is reopened.
Unsupported controls are not offered, and are never imitated with terminal
keystrokes.
Usage and cost come from provider reports.

In a Codex chat, `/goal` followed by what to finish gives Codex a goal, which it
keeps working on turn after turn until it is done. `/goal` alone shows the goal,
and `/goal pause`, `/goal resume` and `/goal clear` pause it, carry on and drop
it; each also works while Codex is busy. A new goal replaces the old one.
Stopping Codex pauses its goal too, as does an update that interrupts it or a
message that does, until you send `/goal resume`. Closing the chat doesn't.
A goal belongs to the account it was set on: after moving the chat to another
account, send the whole goal again.
Goals need a Codex version that has them, and the chat says so when it doesn't.

### Files and images in an agent's answers

When asking for feedback on generated artifacts, agents should provide one
explicit Markdown link per artifact, such as `[Expanded](docs/tree-expanded.png)`,
including the path relative to the producing
chat's working directory (or an absolute path on that chat's
device). Shell shorthand such as `tree-real-*.png` or
`tree-fixture-dark-{collapsed,expanded}.png` remains literal text; it does not
select or attach multiple images. Claude's `AskUserQuestion` question and option
text also supplies no image attachments. Native questions offer **Open artifact**
controls for up to 16 explicit concrete links, without changing question or
answer text. Bare paths and unresolved shell patterns stay text. For more
artifacts, put the concrete links in the preceding transcript message. Encode
literal filename metacharacters in file URLs, for example `%2A` for `*`.
An image attachment is a separate
provider image block or a file explicitly selected in the composer. For remote
chats, local paths belong to the selected device; a matching filename
on the UI computer does not identify the same artifact.
Concrete remote image links open a read-only gallery on the selected device's
bytes. Loading can be cancelled, and remote files cannot be opened in a local
external viewer. Missing files and preview-capacity errors report the device
and path so the producer can supply a concrete supported image.

### Copy, find and attach in a chat

- Drag across prompts, answers, code, and tool output and press `Ctrl+C` to
  copy the selected text. Double-click selects a word; triple-click selects
  a paragraph. Shift-click extends the selection, and dragging beyond the
  transcript scrolls it. `Ctrl+A` selects the transcript when its text has
  focus. Each code block also has its own **Copy** button.
- With chat focused, `Ctrl+F` searches the whole chat: messages,
  commands and tool input and output, changes, reasoning and agents' reports.
  The count is of messages and steps that contain the text. The title a pull
  request or issue link shows, and formatted text inside steps that start or
  message agents, count once that part is loaded. Matches run from the newest:
  Enter goes to the next older one, Shift+Enter to the next newer one, and
  Escape closes find. The match you are at opens if it is folded, and folds
  again when you move on. A line below the text says when part of the chat isn't
  searched.
- Right-click the text of a chat to **Copy** it or to **Quote in your message**,
  which puts it there as a quotation to write under. The menu is for what is
  selected, or for the paragraph you clicked where nothing is.
- **Home** and **End** go to the start and end of the chat while the
  message field is empty; with a draft they move the cursor, and `Ctrl+Home`
  and `Ctrl+End` (`Cmd+Home` and `Cmd+End` on macOS) move the chat.
- **Ctrl+Shift+PageUp** and **Ctrl+Shift+PageDown** go to the previous and the
  next message you sent, wherever you are in the chat and with a draft in the
  message field. Messages sent one right after another count as one. Before
  your first message they go to the chat's start, and after your newest to its
  end. In a subagent's transcript, which holds one request, they go to its start
  and end. A message from before what is loaded is looked for first; the message
  field says so when that takes a while, and dismissing the note, or scrolling,
  leaves you where you are.
- While an agent is working, messages you send wait in the queue above the
  composer. `Up` in an empty composer (or `Alt+Up` with a draft) takes the
  newest one back to edit, and `Ctrl+Up` (`Cmd+Up` on macOS) takes them all. Escape in the composer interrupts active
  work when no picker is open. With Claude Code 2.1.323 or later, background
  subagents keep running and can each be stopped on their own; an older one
  ends them with the turn, so Escape asks for a second press first. `Ctrl+End` returns to the latest messages;
  **New activity** indicates messages received while reading earlier history.
- Relative file links resolve from the chat's working directory.
  Links such as `src/main.rs:42:5` open the editor at that line and column.
- **Tab** and **Shift+Tab** also move through links in messages, and in plans,
  side answers, comments and previewed files. **Enter** opens the focused link.
  On a pull request in a message, **Space** or the **Menu** key shows its card
  and moves to the card's buttons; **Escape** closes it and returns to the link.
  **Space** opens any other link.
- Drop files anywhere on a chat, or choose them from the composer's **+** menu,
  to attach them. In a device window, files from this computer are sent to the
  device first. A folder can't be sent there, so the composer names it as left out.
- Type `@` to search tracked files by name. Attachment chips show the file name,
  offer removal, and reveal the full path on hover. Up on the first line
  recalls earlier prompts, including restored chat history, once
  no queued message is waiting to be taken back. Down past
  the newest recalled prompt restores the unsent draft and its cursor position.

### Permissions and approvals in a chat

- Claude permission controls describe each available mode and follow changes
  reported by the provider. Finished reasoning collapses into a summary that
  can be expanded. Long user prompts also offer an expand control.
- A permission block or pending approval shows a notice in the chat's bottom
  bar. Click it, the permissions, or enter `/permissions` to open the native
  permissions panel. It shows blocked tools, their reasons and exact inputs,
  pending approvals, and permission modes. **Review retry** appends an explicit
  authorization to your draft for you to review and send; **Dismiss** clears
  the notice without approving or running the action.
- To answer an approval or a plan from the keyboard, press **Shift+Tab** in the
  message box. The keyboard moves to the first request that waits: onto the
  highlighted answer, or onto the one that refuses while none is highlighted.
  **Tab** and **Shift+Tab** move between the answers, **Enter** chooses the
  focused one, and **Escape** refuses without stopping the agent. The card names
  the answer each key gives. If the focused answer is scrolled out of view,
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
  and removals apply to the running provider process and appear only after
  Claude confirms them. Account, project and managed settings are shown as
  read-only. These edits do not save settings files and do not survive a provider
  process restart or a terminal handoff. Deny rules and hard safety checks still
  apply to retries.

### Chats in the background, closing and reconnecting

Chat work keeps running in the background when you switch worktrees or close
the window.

Closing a tab never stops a chat. One that is working, waiting for you,
scheduled, or has something you haven't seen only loses its tab: it stays in
the sidebar and carries on, and nothing of it is deleted. Click its row there to
bring the tab back; when you closed several tabs of one channel, each click
brings back one, first a chat that waits for you. From wherever you are,
**Ctrl+Shift+Z** brings the tab back, as does going to the chat from a
notification or search. A chat that is done and that you have seen closes with
its tab; **Ctrl+Shift+Z** or **Resume chat** opens it again.

**End chat**, in a tab's menu and the command palette, stops a chat that is
still working. It asks first. A terminal that runs an agent follows the same
rule while the agent is known to be working or waiting for you.

A chat that loses its connection, as when the
daemon restarts, keeps its draft and reconnects by itself: the chats on screen
first, a few at a time, waiting longer after each failed attempt. Its pane
shows **Reconnecting** meanwhile, and **Reconnect now** skips the wait. A chat
that still cannot reconnect keeps **Reconnect** and the reason, and one notice
says how many chats came back and how many did not. Reconnecting does what
**Reconnect** does: a provider that went down with the daemon starts again on
the same chat. No message is sent again. One that was queued behind
the interrupted turn returns to the composer for you to send; where the
provider keeps no queue and the chat was holding it, it is sent once the chat
is ready, as after **Reconnect**. A chat whose provider had already stopped is
not started again unasked, and neither is the chat of an agent started with
`cagents agent spawn`: its pane rejoins the agent when the daemon still runs
it, and keeps **Reconnect** otherwise. A window opened on another device does
not reconnect its chats by itself; use **Reconnect** there.
Transcripts use a private disk-backed cache and pageable display windows; use
**Load earlier history** to go back and **New activity**, shown when something
arrives below where you are reading, to jump to the latest. The cache is not a
permanent archive or a fixed disk quota: explicitly closing the chat releases
it, and provider session storage remains the source for resumed history.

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
  copy's path, which Claude Code and Codex attach as an image. In a device
  window the copy is kept on the device, where the terminal runs. There
  **Ctrl+V** at a command line, in an agent CLI or a shell, also pastes an
  image on the clipboard, since the program can't read this computer's
  clipboard itself; full-screen programs such as Vim keep their own Ctrl+V.
  Files dropped on a device's terminal are sent to the device the same way.
  Copies are kept for 30 days.
- Drag over terminal output to select text, then press `Ctrl+Shift+C` to copy.
  Agent terminals keep ordinary clicks available to the CLI while drags select
  text. Hold Alt to send a drag to the agent, or Shift to select text in other
  mouse-aware terminal applications. Empty rows and right-side padding do not
  start selections.

A program that rings the bell or asks for a notification (OSC 9 or OSC 777)
marks its pane as having something new until you look at it.

### After the computer restarts

A shell or command pane that starts again, by itself or with **Retry**, first
shows the end of what it last printed, above a line that says where it started
again. The programs that ran in it are not started again. Output is recorded
for this in a private log per terminal, which keeps the newest 1 MiB at most.

### Search a finished terminal

Press Ctrl+F in a finished terminal to search its output, including scrollback.
Finished terminals keep read-only search, scrolling, selection and copying without keeping
their process alive. Completed history is bounded to 8 MiB per terminal, including
text, cell coordinates, colors and links. If older rows exceed this limit, a
notice identifies how many rows were omitted. Closing the terminal releases its
retained history. Resizing a completed terminal changes its viewport height while
preserving the original line wrapping and column coordinates.

### Open links and files from a terminal

- Ctrl-click an HTTP or HTTPS address, an OSC 8 link, or a compiler
  `path:line:column` location to open it using the configured link behavior.
- Ctrl-click a local `file://` address in a terminal, or follow one in chat,
  to open an editor beside the current pane. A visible clean file editor is
  reused; unsaved buffers stay open. HTML opens as source; **Preview HTML**
  opens the saved file in the integrated browser, or the system browser
  where that is unavailable. Each window restores its selected file, caret, selection,
  and editor scroll position after reopening or an application update. This also
  applies to files selected inside a folder or repository pane.

### Close a terminal

- Closing the tab of an agent known to be working or waiting for you keeps the
  terminal: see
  [Chats in the background](#chats-in-the-background-closing-and-reconnecting).
- Closing an idle shell needs no confirmation. A foreground
  child, background job, or uncertain process state asks first, as **End chat**
  does for a running agent, with Close focused; Cancel or Escape keeps the pane. The close button and
  `Ctrl+Shift+W` follow the same rule. The decision uses the process tree, not prompt
  instrumentation, so a shell builtin with no child process closes without
  asking. **Don't ask again** turns confirmation off; Settings → Closing & restarting →
  **Closing a terminal that is running something** turns it back on.
- Every close, confirmed or not, first rechecks the terminal's identity with
  the daemon. A finished pane closes at once even when the daemon can't be
  reached; Cagents finishes releasing its terminal in the background, retrying
  after reconnecting or waking, and says so only if that keeps failing for a
  reason other than the terminal still running or the daemon being
  unreachable.
- When a terminal that may still be running can't be reached, Close asks
  **Close a terminal that may be running?**, unless confirmation is turned
  off. Confirming closes the pane and stops the terminal once the daemon
  answers. A terminal other windows also show is stopped only when Cagents
  knows exactly which run it is closing; otherwise they keep showing it until
  it ends.

### See which agents are working or waiting

- A row's mark says the most pressing thing about the
  agents in it, and tabs, the **Alt+Tab** list and the narrow sidebar use the
  same marks:
  - A **filled yellow box**: an agent waits for you, with a question, an
    approval or a plan.
  - A **red mark** with **failed**, **crashed** or **cut off**: a chat's last
    turn went wrong. A row with both shows both. A turn you stopped yourself is
    never marked.
  - A **bold name** and a small dot: something finished, and you haven't looked
    at it. The row's tooltip says how much is new. Unread work isn't listed
    under **Show projects needing attention**, which is for the first two.
- A failed mark outlasts looking at the chat, closing the window and restarting,
  and every window shows it. It goes once you retry or continue the chat, or
  choose **Mark as done** in the row's menu.
- **Next decision**, above the list, opens the next agent waiting for you, in a
  chat or a terminal; the red button beside it opens the next chat that failed.
  Each goes down the sidebar from the pane you are in, folded projects included,
  and around again. While the pointer is over the list they hold still, so no
  row moves as you press it, and the bell counts what arrived meanwhile.
- `Alt+Shift+A` goes through every agent to look at, in any project: those
  waiting for you first, then the failed ones, then the finished ones you
  haven't read, and around again. `Alt+Shift+Z` goes through them the other way.
  Both keep their place while you read a diff, a file or a pull request in the
  agent's channel and after you close it, and forget it once you go to another
  agent, terminal or channel yourself. A finished chat you have read is no
  longer one to look at, so `Alt+Shift+Z` passes it by: to return to where you
  were, press `Alt+Tab`, or `Ctrl+Tab` for a tab of the same channel. The command
  palette has both, as **Next agent to look at** and **Previous agent to look
  at**.
- **Mark as read** in a channel's or worktree's menu clears what is unread
  there, and **Mark all as read** in the command palette clears all of it. A
  failure stays until you deal with it.
- The window's title starts with how many agents wait for you, as in **(2) Fix
  login**, so a task switcher or window list shows it too.
- **Show projects needing attention** also lists agents at work, folded under
  **Working** at the end of the list until you open it. One that finished isn't
  listed there, whatever it left running.
- Attention is tracked per pane: activating a pane reads only that pane, not
  every session in the worktree.
- An agent that ended its turn with something still running says so wherever
  it is shown, and names it: **Waiting for a background command: cargo build**
  while its answer waits for that, and **A background command is still
  running: npm run dev** once it has finished what you asked. One waiting for its subagents'
  commands, or set to run again by itself, says that instead. Claude Code and
  Codex report their running commands, so one that ends or is lost is
  no longer shown. A Claude Code agent in a terminal says only that something
  runs in the background.
- A chat is marked **failed** when its turn ended in an error, and **cut off**
  when it lost work nobody asked to stop: its daemon crashed, was ended by the system or lost
  power while the agent, or a command it had started, was running. It is
  **crashed** when the agent's own program ended in the middle of its work.
  The row's tooltip names the commands that were running, which only Claude
  Code reports. A folded project or **Worktrees** row shows the mark for the
  rows it hides, and a folder project's header for the chats outside its
  channels.
  Stopping or closing the chat, or confirming an update or a stop of the
  daemon, leaves no mark. A command meant to run
  until stopped, such as a development server, is marked too, since cagents
  can't tell it from one that would have finished.
- OMP status comes from its terminal-title lifecycle, Codex from its local
  shared-daemon API, Claude from `agents --json` for the detected CLI and
  account, and native chats from provider protocol events. When evidence is
  unsupported or unavailable, status stays unknown; output volume alone never
  counts as working.
- Status queries are bounded, cached, run outside the terminal input loop, and
  never request snapshots of hidden terminals. Hidden terminals keep running
  without rendering.

## Standalone editor (ceditor)

`ceditor` is a separate native application in the same Cargo workspace. It
shares the editor and repository UI without starting the cagents daemon,
terminal host, or embedded browser.

```sh
scripts/install-ceditor                   # installs to ~/.local; --prefix PATH elsewhere
ceditor /path/to/project
scripts/run-ceditor-development /path/to/project   # isolated development identity
```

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
