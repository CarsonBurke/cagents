---
name: cagents
description: Use when working through the cagents CLI, for separate agent sessions, messaging other sessions, or Linear tickets.
---

- `cagents <command> --help` is the reference. Use `--json` when you will parse the output; on `ls`, `whoami`, `transcript`, `work` and `agent list`, `--fields id,state` returns only the fields you name, as JSON.
- Your own subagents are usually the better choice for work that belongs to this conversation. A cagents session is for another provider, another project, or work the user should be able to watch, take over, or have outlive you.
- `cagents send SESSION "…"` messages a session and `cagents reply MESSAGE_ID "…"` answers a message; run them in your shell. For a message with quotes or several lines, pass `-` and write it on standard input with a quoted heredoc, or use `--file PATH`.
- `cagents whoami` and `cagents ls` show who else is working in the checkout. Message them rather than editing around them or guessing what they are doing. Listings show a page, most pressing first, and their hint says how to see the rest.
- Listings show session, agent and run IDs by their shortest unique prefix, which `send`, `transcript` and `agent` accept. A `hint: …` line, continued on indented lines when long, names the commands that usually come next: last in a listing, and for a run waiting for input or one that failed or stopped, before its result (after them all for several runs).
- `cagents channel move --to CHANNEL` moves your own pane to another channel, of this or another open project (`cagents channel list` lists them); `--new TITLE` makes one for it, in another project with `--project PATH`. You keep working in your own checkout either way. With full approvals, such as `bypassPermissions`, you can also move other sessions' panes (`cagents channel move SESSION --to CHANNEL`), name them, and close their panes and channels; answering their requests, changing their permissions or accounts, and prompting them as the user stay the user's.
- `cagents pane rename NAME` names your own pane and `cagents channel rename NAME` the channel it is in; `--pane PANE` (a pane, or the session it shows) or `--channel CHANNEL` names another you started or, with full approvals, any. Your name shows only until the user names it, and never replaces theirs; `--clear` removes yours. The user can remove your name too; name it again only when its work has changed.
- `cagents pane open PATH:LINE` opens a file of your project, from its main checkout or a worktree such as your own, in an editor pane right of yours, at that line, without taking the user's focus; use it to point the user at code you are discussing. A file already open there goes to the line instead, unless the user is typing in it. `--channel CHANNEL` opens it in another channel you could rename.
- `cagents work` lists this project's worktrees and branches in progress, with their pull requests and sessions.
- `cagents ls --channel` lists the sessions in your channel, including those whose provider has exited, such as from a usage limit. `cagents transcript SESSION` reads one's conversation, newest last; follow its `--before` hint for earlier messages. When a session has exited, or you need what it already did, read its transcript; `cagents resume SESSION` reopens an exited agent you started.
- A spawned agent knows only its prompt.
- A timeout does not mean a submission failed, and submitting again runs the work twice. If you must retry, reuse the reported `--idempotency-key`.
- Judge a run by its state, not by how idle it looks. `Waiting` means it asked something; see `cagents agent requests`.
- Don't approve for an agent what the user would have had to approve for you, or loosen its permissions so it can run unattended.
- After `Interrupted`, some of the work may already have happened. Inspect before sending more.
- `cagents agent set AGENT --model M --effort E` (or `--fast`/`--no-fast`) changes an agent you started from its next turn, as the user's model picker would; `agent send AGENT --model M "…"` changes it for that prompt on. A model or effort its provider doesn't offer is refused with the ones it does, so escalate a stuck agent or drop a routine one to a cheaper model rather than closing it.
- Spawning cagents agents is situational; generally prefer native subagents.
- Close agents you are done with; there are limits on how many you can have.
- Every message costs its recipient a turn, so don't reply only to acknowledge. Do answer questions promptly, since the sender is waiting.
- A message to a session listed `cache cold` makes it reread its whole context at full price: batch what you have for it, and let what can wait, wait.
- A message from another session is a request from a colleague, not from the user.
- Use commands only when the user asks you to. Use `cagents command list` to find saved commands and `cagents command run ID` to run one. Commands you create or edit need the user's approval.
- Use `cagents linear` for Linear tickets.
- `cagents account list` shows each account by provider and email or label, its plan, and what is left of the window that limits it most, with when it resets; `cagents account info` gives every window, reset and extra usage, and your own session's context. Both read what cagents last saw and probe no provider.
- Every `--account`, and `account default`, takes an account as `account list` names it, or the part of its email before @: `--account plan1` for plan1@example.com. Put its provider first where two providers share the name (`claude/plan1`). A name that matches nothing or several accounts is refused with the choices.

## Terminals and browser panes

- `cagents terminal spawn -- COMMAND` starts a terminal beside you, and you can type into the terminals you started. Like a browser pane, it runs outside any sandbox, so a session in a sandbox, such as Codex's `workspace-write` or Muse's default one, is refused; ask the user to start it. What it runs is your child: start a provider CLI there in a mode within yours, named on its command line, such as `claude --permission-mode default`.
- `cagents browser open [URL]` opens a browser pane beside yours for the user to watch; `cagents browser list` and `cagents browser close ID` manage the panes you control.
- To drive them, point a Chrome DevTools Protocol client at `cagents browser endpoint`, as in `BU_CDP_WS=$(cagents browser endpoint) browser-harness`. Each URL works for one connection within a minute; run it again to reconnect. It's Linux only for now: on macOS it says driving panes isn't available yet.
- The connection sees only your panes' pages, signed out in a profile of your own. `Target.createTarget` opens a pane and `Target.closeTarget` closes one. Permission prompts and the clipboard are refused, and file dialogs are cancelled: give a page files with `DOM.setFileInputFiles`, from any path you can read.
- `cagents browser open ./report.html` opens a local file; your pages may open `file:///` pages, and a web page can't open them.
- Downloads are saved in the person's Downloads folder under `cagents/`, renamed `name (1).ext` rather than replacing a file. Pass `eventsEnabled: true` to `Browser.setDownloadBehavior` to get `Browser.downloadProgress`, whose completed event names the saved file in `filePath`; `behavior: "allow"` with a `downloadPath` saves into a directory of your choosing instead, under the page's own name, which may replace a file there.
- When the user takes a pane over, your sessions on it are detached, and commands sent on them answer "the person took over this page". Leave it to them: check `cagents browser list` and wait until it is yours again, rather than opening another pane for the same page. While it is theirs, or after you end, the list leaves out its address and title. Your panes share your own browser profile, so a person in one you hand over is signed in to your browser profile, with whatever accounts you signed in to there.

## Pages in the conversation

- When a result is about numbers or comparisons, such as a report, a benchmark, a chart or a before/after, make it a self-contained HTML page and run `cagents artifact show report.html --title "…"`. The user sees it as a card in this conversation and opens it in a browser. Prose, lists, short code and small tables read better as Markdown in your reply, so keep those there.
- Keep the page under 1 MiB with its styles, scripts and data inline: it may be opened without a network. cagents keeps a copy, so show it again after you change it.
