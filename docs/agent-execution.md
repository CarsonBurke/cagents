# Hosted agent execution

`cagents agent` creates daemon-owned Claude, Codex, Antigravity, Muse, Oh My Pi, OpenCode and Mistral Vibe conversations without requiring a window. Each conversation has an agent ID; each accepted prompt has a separate run ID. Opening cagents later adopts the conversation into its specified project/channel without changing the window's current focus.

```sh
cagents agent spawn 'Review the current change and report concrete findings'
cagents agent spawn --provider codex --project /repo --directory /repo/.worktrees/review --wait \
  --prompt-file task.md
```

The prompt is the positional argument (pass `--` before text beginning with `-`), or `--prompt-file FILE` (also `--file`), or standard input when either is a lone `-`. Standard input is never read unless asked for. `--provider` follows from `--model` or `--account` where they name one provider's, and otherwise defaults to the calling session's provider. An account name that several providers have means the calling session's. A shell of your own must name one, unless you made an agent the default for [new chats](configuration.md#new-chats): it then defaults to that agent, and naming a provider's own permission mode asks for its provider too. `--project` (also `--repository`) names an open project by its name or by any directory inside it, and defaults to the open project containing the agent's directory (or `--channel`'s project when `--directory` is omitted from a directory in no open project). `--directory` defaults to `--worktree`, or to `--channel`'s bound worktree unless `--project` names another project; otherwise to the current directory when that is inside the chosen project (even when `--project` names it, as in a worktree); and otherwise to the `--project` path, or to the chosen project's main checkout (when `--project` names it by name, or when an unbound `--channel` is used without `--project` from outside any open project). An explicit `--directory` outside the chosen project is refused, including one no open project contains, since it bounds what the provider approves on its own; the daemon refuses such a request from any client. A directory is in the nearest open project that contains it: an open folder inside a repository is its own project, while a submodule or nested clone belongs to the repository around it. An automation's directory is judged by the same rule. The daemon opens the directory it judged and starts the agent's provider process only there: at launch, and whenever the conversation is reopened by a later prompt, a window, an update or an account switch. A symbolic link at that path or above it starts nothing, and the refusal names the link. Another directory at the path, such as a worktree removed and created again, is judged by the same rule before anything starts in it; an automation's agent does not follow one. This is a check where the process starts and before each prompt, not a sandbox: a provider that is told its directory by path resolves that path itself, and a terminal that takes over the conversation is checked first but starts at the path. The project must already be open in the daemon's project registry. `--channel` explicitly selects an existing channel, of any open project, by its title, its ID or at least four characters of that: the agent works in its own project wherever it is shown. Without `--directory` (or `--project` for another project), a channel bound to a linked worktree (`channel spawn --checkout`) starts in that worktree, and if that bound worktree is gone, starting without `--directory` is refused rather than falling back to the main checkout. Without `--directory` or `--project`, an unbound channel uses the current directory when it is inside an open project, and starts in the channel's project's main checkout when run from a directory in no open project. A title is looked up on each call, so retry a submission by hand with the channel's ID. `--worktree PATH` instead places the agent in one of the project's checkouts: a linked worktree's agent joins that worktree's oldest channel, or a new channel named after its branch, and the main checkout's agent gets a new channel as an agent placed nowhere does. The daemon does this for an older CLI's worktree placement too, and refuses a path that is not one of the project's checkouts; the checkout is the working directory unless `--directory` names another. Without either, an authenticated caller's agent joins the caller: its exact shared worktree or channel view, or, when that view is missing or ambiguous, the channel the caller's lineage last belonged to. That is the newest session of the lineage with a delegated channel placement, an exact channel view, or a recorded last channel. The daemon retains that last channel when its pane is moved out or removed, and across restarts; a deleted channel is never reused. Windows show the new agent as a tab at the end of that channel's pager without moving focus. A new channel is created in the same acceptance transaction only when that view or channel belongs to another project than the target, or when nothing in the lineage belongs to a channel; both report a warning in human and JSON output. A caller moved to another project's channel still keeps an agent for the project it works in beside it, without a warning. When the agent lands in a channel other than the caller's own view, the reply's second line names that channel (`In channel "Title"`), and JSON reports it as `data.placed_in`. External callers retain fresh-channel behavior. Membership comes from daemon-owned pane descriptors or a delegated session's recorded placement, never window focus or cwd. `whoami --json` reports a worktree view as `worktree_view`, with no `channel`, and the caller's `lineage_channel`. Accepted agent records expose typed `placement`, while persisted older channel records remain readable. Account, project, and working-directory errors never fall back to a different target.

Scheduled callers can retain an approved directory descriptor. Provider startup uses that descriptor as its working directory, and execution-authorizing commands check that the configured path still identifies the approved directory. This is a dispatch-boundary identity check, not a filesystem sandbox: provider RPCs may resolve paths themselves. Replacing or removing the directory prevents new prompts and approvals but does not prevent interruption, denial, or cleanup.

`--account` names an account as `cagents account list` shows it: by its email or label, or by the part of its email before `@`, such as `--account plan1` for `plan1@example.com`, ignoring case. Within the agent's provider, the name must match exactly one account. When two providers share a name, the spawn's provider decides, and elsewhere `claude/plan1` names the provider. Stable IDs (`PROVIDER/system`, `PROVIDER/UUID`) still work and are used without a lookup. A name that matches nothing or more than one account is refused, listing the accounts it could mean, each with a reference that names it alone. The name is resolved among the selected daemon's accounts, so with `--device` it names that device's account. Omitting the flag settles the account at acceptance and records it: the project's own account if it has one; otherwise the provider's default while that is signed in and has usage left; otherwise the account cagents picks, which is one that lists the `--model` asked for while any with usage left does. Later default changes do not change that accepted request's account. If the agent waits for a free slot and its project is given another account of the same provider meanwhile, it starts on the account the project has when its turn comes. It keeps the model, permission mode and effort it was accepted with, and a new agent that whoever started it asked for then, in the same mode, must be admitted there. It starts on the account it was accepted with instead if that isn't so or can't be told, or if the project's account is signed out, at its limit, being removed, or known not to list the agent's model, or the effort named with it. A person's own agent that names no mode, while they have set no default, takes the mode the project's account chooses by its own settings, which can allow more or less than the accepted account's; `--permission-mode` keeps it the same. An agent started from another agent also keeps its account once that one no longer runs, and so usually does one started from a cagents shell: cagents can't confirm that it keeps its permissions on the other account. The agent's first run says which of the two it was, and why it wasn't the project's. That is settled once: a restart or another change before the agent has started doesn't move it again. An agent whose account was named, one that has started, and an automation's are left where they are. If the account it was accepted with is gone, it starts on the project's even at that one's limit or signed out; if it can't start there either, its run fails without starting and says why, and whoever waits for it is answered. In the app, pressing such an agent in the list of the chat that started it opens its whole prompt in a new chat, unsent, followed by any prompts that waited behind it. That holds for any agent whose prompts all ended without being sent, but not for one whose launch had begun, which may have reached its provider. Model, permission, and reasoning-effort options are passed through the existing native launch policy before the first prompt:

| Option | Claude | Codex | Antigravity | Muse | Oh My Pi | OpenCode | Mistral Vibe |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `--model` | `--model` | New thread `model` | Session `model` (`--model`) | Session `model` (`--model`) | `--model` | Session `model` (`--model`) | Session `model` (`--model`) |
| `--permission-mode` | `--permission-mode` | New thread `approvalPolicy` (`--ask-for-approval`), and `sandbox` (`--sandbox`) after a `/` | Session mode (`--mode`) | Session mode (`--approval-mode`) | `--approval-mode` | Session mode (`--agent`) | Session mode (`--approval-policy`) |
| `--reasoning-effort` | `--effort` | New thread `model_reasoning_effort` override (`--config`) | Session `thought_level` (`--effort`) | Session reasoning (`--reasoning-effort`) | `--thinking` | Session effort (`--variant`) | Session thinking (`--thinking`) |

`cagents models [QUERY]` lists the models each provider last offered, without spending usage. `--model` takes a listed ID, `<provider>/<id>`, or a model's family name, such as `astra`, for the provider's default or newest version of it. The calling agent's own provider is preferred, then any provider that lists exactly that ID, then the others, with Oh My Pi's resold models last. Several matches are refused, naming each. A version nobody lists is never replaced by a listed one.

`--permission-mode` (also `--permissions`) takes a level that means the same for every provider, or a provider's own mode. A level a provider lacks is refused:

| Level | Claude | Codex | Antigravity | Muse | Oh My Pi | Mistral Vibe |
| --- | --- | --- | --- | --- | --- | --- |
| `read-only` | `dontAsk/read-only` | `untrusted/read-only` | `plan` | `dontAsk/read-only` | refused | refused |
| `ask` | `default` | `untrusted/workspace-write` | `default` | `manual` | `always-ask` | `default` |
| `edit` | `acceptEdits` | `on-request/workspace-write` | `acceptEdits` | refused | `write` | `acceptEdits` |
| `full` | `bypassPermissions` | `never/danger-full-access` | `bypassPermissions` | `bypassPermissions` | `yolo` | `bypassPermissions` |

OpenCode takes none of these levels, only its own `default` (**Build**) and `plan`. Its settings decide what each asks about, and unless they say otherwise `default` edits and runs commands without asking, and `plan` withholds only the tools that edit, and still runs any command. So an agent of another provider starts an OpenCode agent only if nothing asks in its own mode, and an OpenCode agent only in a mode no looser than its own. One in an agent the person defined, or a terminal whose command line names none of OpenCode's two, can start none, since cagents can't tell what it may do.

Another provider's own mode is refused, naming the valid ones. A Codex value is an approval policy, optionally followed by `/` and a sandbox, as in `on-request/read-only`. Newer versions of Codex refuse its policy `on-failure`, so nothing offers it any more. An agent or automation saved with it still starts: where Codex refuses it, the chat goes on with `on-request` and the same sandbox, which allows no more, and says so. An older Codex that takes `on-failure` keeps it. Muse also takes its terminal's `untrusted`, `on-request` and `never`. An automation saved with a value its provider lacks cannot be enabled, and its next run fails and pauses it until its permission mode is edited. An Antigravity model ID with a reasoning suffix, such as `gemini-4-neon-high`, sets both the model and its reasoning. A reasoning effort is the provider's own single-word level, such as `low` or `high`, and is passed as given; the automation editor offers only the levels the chosen model advertises. For a person's own command, an omitted model, reasoning effort or permission mode is the default they made for new chats, if they made one. Otherwise the selected provider configuration stays authoritative: neither what was last picked in a chat nor a default made there that skips approvals reaches a command. A model that resolves to no listed one, and any effort you name, goes to Claude or Codex as given: when the account's list, read within the last day, lacks it, the reply warns with the ones it lists, and the agent may stop or run on another. A full Claude ID, or a short name such as `sonnet`, needs no listing. Antigravity and Muse refuse a model they don't offer; Oh My Pi's isn't checked. A default model or effort the account doesn't list gives way to the provider's default, going only by a list read from that account within the last day, and a default permission mode policy now forbids gives way to the nearest stricter one; the reply says so as a `Warning:` line and in JSON as `data.warnings`. With nothing stricter left, nothing starts until `--permission-mode` names one. Where the provider's CLI isn't installed on the computer the agent would run on, the spawn is refused before there is an agent or a channel for it, and the error says how to install the CLI. Follow-up prompts reuse the hosted conversation and preserve its current controls.

An agent never gives the agents it starts more permission than it has itself. The daemon compares the child's mode with the mode of the session that holds the authority, and refuses a looser one with both named. The refusal also names the mode the child would get if `--permission-mode` were omitted, and says that only a person can start the child in the requested mode, for example "This agent runs in default mode, so it can't start a child in bypassPermissions. Without --permission-mode it starts in default, and a person approves in cagents what it asks beyond that. Only a person can start it in that mode." It never lowers a requested mode in its place. An agent that runs with Codex's `on-failure`, under which only the person answers, gives a Codex child that asks for `on-request` its own `on-failure`, which allows as much: under `on-request` Codex's own reviewer could answer for the child. Within one provider the comparison is exact: Claude orders `dontAsk/read-only` < `plan` < `dontAsk` < `default` (also `manual`) < `acceptEdits` < `auto` < `bypassPermissions`, and Codex orders its approval policy `untrusted` < `on-request` = `on-failure` < `never` and its sandbox `read-only` < `workspace-write` < `danger-full-access`, each on its own. Across providers, both modes are compared on what they let an agent do without asking anyone:

| Tier | Claude | Codex | Muse | Oh My Pi | OpenCode | Mistral Vibe |
| --- | --- | --- | --- | --- | --- | --- |
| Read-only | `dontAsk/read-only`, `plan` | any approval policy with `read-only` | | | `plan` | |
| Ask | `dontAsk`, `default` | `untrusted` with `workspace-write` or `danger-full-access` | `dontAsk`, `manual` (`untrusted`) | `always-ask` | `default` | `default` |
| Edits apply | `acceptEdits` | `on-request`, `on-failure` or `never` with `workspace-write` | | | | `acceptEdits` |
| Safe commands run | `auto` | | `auto` (`on-request`) | | | `auto` |
| Nothing asks | `bypassPermissions` | `on-request`, `on-failure` or `never` with `danger-full-access` | `bypassPermissions` (`never`) | `yolo` | | `bypassPermissions` |

`dontAsk` runs only what the settings already allow, which `default` also runs unasked, and denies the rest rather than asking. `dontAsk/read-only` is cagents' own: Claude Code runs in `dontAsk` with only the tools that read files, without MCP servers or the project's settings, so even an agent that only reads can start one. `auto` runs edits and the commands the agent judges safe without asking or a sandbox, and still asks before irreversible ones. Antigravity's modes rank as Claude's of the same name, and its bypass, `bypassPermissions`, as nothing asks: an agent may ask for it like a mode, and cagents starts the child with `--dangerously-skip-permissions`. An Antigravity conversation with permissions bypassed, and an Antigravity terminal started with `--dangerously-skip-permissions`, rank as nothing asks, whatever its mode, unless something its mode doesn't report restricts it. A sandbox (`--sandbox`, or `enableTerminalSandbox` in its settings), strict review where its settings decide approvals, `permissions.ask` or `permissions.deny` rules, settings cagents can't read, and cagents' own review policy for a terminal each count it as Ask, however loose its mode: it starts children that ask, such as Antigravity's `default`, and the refusal of a looser one names the restriction, as in "auto mode with strict review". Only a sandbox, or settings cagents can't read, also keeps it from its own terminals and browser panes, as described under terminals below. An agent keeps the Antigravity sandbox setting of the agent that started it on the same computer, and every launch reads it; where that setting can't be told, it starts in the sandbox and its chat says why. An agent of an earlier version whose record names no permission mode was started by a person, since one that an agent started always got a mode, and uses the person's settings. A mode with no tier, such as Oh My Pi's `write` or one an ACP agent offers that cagents doesn't know, is refused for an agent, and an agent running in one counts as Ask; its refusal names the mode. When the agent omits the mode, a child of its own provider inherits the agent's mode, including a Codex agent's sandbox and Antigravity's bypass. A child of another provider carries the agent's tier to its own provider: it gets the strictest mode of that tier that asks a person rather than denying, or, in a tier where nothing asks, the provider's mode where nothing asks. A provider without a mode in that tier gives the nearest stricter one it has, and one with nothing that strict refuses the child.

| Agent's tier | Claude child | Codex child | Antigravity child | Muse child | Oh My Pi child | OpenCode child | Mistral Vibe child |
| --- | --- | --- | --- | --- | --- | --- | --- |
| Read-only | `plan` | `untrusted/read-only` | `plan` | refused | refused | refused | refused |
| Ask | `default` | `untrusted/workspace-write` | `default` | `manual` | `always-ask` | refused | `default` |
| Edits apply | `acceptEdits` | `on-request/workspace-write` | `acceptEdits` | `manual` | `always-ask` | refused | `acceptEdits` |
| Safe commands run | `acceptEdits` | `on-request/workspace-write` | `auto` | `auto` | `always-ask` | refused | `acceptEdits` |
| Nothing asks | `bypassPermissions` | `never/danger-full-access` | `bypassPermissions` | `bypassPermissions` | `yolo` | `default` | `bypassPermissions` |

So a `bypassPermissions` Claude agent's Codex child runs `never/danger-full-access`, and a `yolo` Codex agent's Claude child `bypassPermissions`. Claude's `auto` is not given to a child of another provider, since its availability depends on the child's account, model and settings. Nor is Mistral Vibe's, which only some accounts have. A Codex mode naming no sandbox takes a Codex agent's own sandbox; from another agent it takes `workspace-write`, or `read-only` from a read-only agent, however loose the agent, since a policy named alone is no request to leave the sandbox. `cagents agent spawn` names the mode it asked the child's provider for.

A native conversation's mode is the one its provider confirmed most recently. Until its provider confirms one cagents can rank, such as a Codex thread in an approval and sandbox pair it has no name for, it counts as the mode it was launched in, but no looser than Ask. A provider CLI in a terminal starts from the mode its command line and environment launched it in, falling back to Claude's account settings, or to the starting mode of Antigravity's and Muse's terminals. A Claude command line that names `--settings` or `--setting-sources` without a mode is read as no mode, since those settings decide it. A command line with an option cagents doesn't know is read as no mode, since that option may take the next argument as its value, and anything after `--` is the prompt's. For Claude Code terminals, cagents also follows the live `permissionMode` recorded on main-chain user entries in the process's transcript after the process started (for example after Shift+Tab): tightening always applies, while loosening applies only when the caller stays in the terminal's process tree, the transcript directory is outside the agent's writable directories and settings allowlists, and the terminal's starter ceiling permits it. A session whose mode cannot be established, such as a Codex CLI whose configuration chooses its sandbox, counts as Ask. A person's own command, without an agent's authority, is not limited.

On Linux, the daemon reads the process tree of a command run in one of its terminals, from the command up to the terminal's first process, to see which agent CLIs it runs under. A command the person types in an interactive shell they opened, with no agent CLI between them, acts as the person, as in a terminal outside cagents: it starts terminals, opens browser panes and names that terminal's own pane as the person. An agent CLI started in a shell, such as `claude --dangerously-skip-permissions` typed by hand, is held to its own mode, and agent CLIs nested inside one another to the strictest of them. A shell an agent started stands where that agent's live session does, held to the mode of any agent CLI run in it. For a shell started from a terminal, that is the agent CLI in the terminal's foreground, since cagents doesn't record which process in it started the shell. A command whose process tree can't be read completely, or that left the terminal's process tree, as a daemonized process or a `tmux` server does, keeps the mode the terminal launched in, so a plain shell's counts as Ask. No agent types into the person's shell, even one running in it. A terminal the person opened to run a command rather than a shell keeps the mode it launched in. Only agent CLIs cagents recognizes are seen; another program run in the person's shell acts for the person, as it would outside cagents. On macOS every command in a terminal keeps the mode the terminal launched in.

`--name reviewer` gives a new agent a durable handle unique among your open agents. Names start with a lowercase letter and contain up to 64 lowercase letters, digits, hyphens or underscores; whole UUIDs are reserved for IDs. Another owner may use the same name. Closing the agent releases its name for reuse. For example, spawn with `cagents agent spawn --name reviewer 'Review this change'`, then continue with `cagents agent send reviewer 'Check the tests too'`. List and JSON output include the name. The agent's tab combines that name with the first line of its original task, such as `reviewer · Review this change`. It keeps that label before and after the conversation opens; explicit pane and channel names keep their existing precedence. Pressing the parent's spawn row opens the child. Its hover arrow uses the shared compact Open glyph; the context menu copies the prompt or shows launch details. The task an agent session starts an agent with reaches the agent, and shows in its chat, as that session's message, as what it sends later with `cagents agent send` does: the agent is told the session wrote it, and the person never sees it as their own words. What the person starts from the app stays theirs, and so does what they start from an interactive shell they opened where the daemon can read its process tree, as described above. On macOS, under `tmux`, or wherever that tree can't be read, such a shell counts as its terminal's session, and what the person starts there shows as that terminal's message. A daemon from before this change doesn't recognize the key this one keeps a session's new agent under: if cagents goes back to such a version, `agent spawn` repeated with the same `--idempotency-key` for an agent this version started starts a second agent, and a first task given again after sign-in is sent as plain words, which show as the person's.

A session can also start and drive agents on a linked device with `--device NAME`, once a person has allowed it; see [Agents on a device](devices.md#agents-on-a-device).

## Results and retries

```sh
cagents agent list
cagents agent status 1a2b --tail 40
cagents agent wait --timeout 300
cagents agent wait 1a2b 9f8e --any --timeout 300
cagents agent send 1a2b 'Investigate the first finding' --wait
cagents agent requests
cagents agent answer 1a2b REQUEST_ID submit --field choice='review first'
cagents agent interrupt 1a2b
cagents agent close 1a2b 9f8e
cagents agent close --interrupted
```

Agent commands name agents and runs by their shortest unique prefix, eight
characters or more, the same in every output. When every agent works in one
project, `agent list` names it once in a closing `(project NAME at PATH)` line
(just the path when the project is named for its folder), and the DIRECTORY
column shows each directory relative to it, leaving it out when every agent
works in the checkout itself. Agents from several projects get a PROJECT
column and full directories instead.

A run that succeeded may have left a command running, and the agent waiting for
it. When the computer or cagents stops before that command ends, a STOPPED
column says so (`stopped` with `--json`, and a `Stopped:` line in
`agent status`), as does the list `cagents resume` prints. Nothing restarts the
command. `cagents agent send` reopens the conversation and goes on; one it
refuses is reopened with `cagents resume` first. An agent whose console is open
in a terminal isn't covered.

Agents that stopped and that another agent, an automation or another terminal
started follow under "Other agents that stopped" when you list yours
(`data.other_stopped` with `--json`, each with its `id`, `name` and `stopped`).
`agent status` names the command that goes on with one. If cagents can't say
whether anything was cut off, both commands say so (`data.stopped_unknown`).

In a terminal you opened you can also act on an agent you didn't start, one that
another agent or an automation did, or that a person took over: `agent status`,
`requests`, `answer`, `interrupt` and `close` take its ID, which
`cagents automation run` and `cagents work steward` give while a run waits for
you. They also take the session ID `cagents ls --all` lists, of an agent or of a
chat a person started. An agent with Full approvals can do the same from its
session, read when it runs the command. One with limited approvals, or on a
linked computer, acts only on the agents it started.

Acting on an agent this way doesn't take it over: it keeps its owner, its run and
its automation. A run that another agent interrupted or closed says so, and from
which session, in its `status`. An interrupt withdraws the prompts waiting for the
agent only for its owner; for anyone else they stay, and the first of them runs
next. Interrupting an automation's run cancels it, and the automation starts
again when it is next due. If its run waits and hasn't started, use
`cagents automation cancel`. A chat no agent record is of has no runs: its
`status` is its line in `cagents ls` and what it waits on.

An agent with Full approvals can answer so that an agent it didn't start may do
more from then on: with an answer that lasts, or by approving a plan into a wider
mode. If the owner couldn't have given that answer itself, the agent takes no more
prompts, saved commands or answers from it. The refusal says so: the owner starts
another agent, or asks you to choose this one's permission mode in its pane, after
which it takes the owner's prompts again. Oh My Pi keeps the mode it started in, so
there the owner can only start another. Prompts it had waiting still run, and yours
and those of an owner with Full approvals always do. The owner's approvals are read
each time it asks. It can still interrupt and close the agent, and send it a
message with `cagents send`, as it can any session.

An agent that asked to save a command or to schedule an automation waits for
your approval until you decide, even once its turn is over: it is listed as
`waiting`. `agent requests` names what it asked, as `saved_request` with
`--json`. You decide it in the cagents window, with **Review request** in the
agent's chat; `agent answer` can't.

A run that needs something from you adds a `hint:` line to the output of
`spawn`, `send`, `status` and `wait`, after the run's notes and before its
result: `agent requests` while it waits for input, and `transcript` after it
fails or stops (except for Omp, whose conversations can't be read yet). A run
that is working or has succeeded gets none. A wait on several runs prints one
hint after them all, with `AGENT` where more than one agent fits.

```text
AGENT     NAME      PROVIDER  STATE      RUN
ffbf7ea4            claude    Succeeded  28b753a6
e65cfab6  reviewer  claude    Succeeded  4d29f256
(project App at ~/app)
hint: `cagents agent status AGENT` shows its latest result
```

A prompt sent while the agent works waits, unsent, and starts once that work
ends, in the order things were sent. For something the agent should read during
its turn, use `cagents send` instead; the same text sent both ways is done
twice. If the head run stops because the provider
requires sign-in, hit a usage or allowance limit, or its executable could not
start, cagents holds that run and keeps later queued prompts behind it instead
of draining them into the same failure (a brand-new agent whose initial launch
fails with nothing else queued behind it fails immediately as before).
`cagents agent status` says why it
waits (including when later prompts are queued behind the held head),
`cagents agent interrupt` withdraws waiting prompts, and the held run goes on
by itself once sign-in, usage, or the provider executable is available again.
Ordinary failures, crashes, and Stop continue to advance the queue behind them.
`agent send --interrupt` stops the work
instead, and its prompt is what the agent reads next: prompts and messages
already waiting keep their order behind it. Of two sent this way, the later
goes first. A run that already began and goes on by itself, such as one a
usage limit stopped, still finishes first. The command also stops a turn the
agent started on its own. Where it can't stop anything, as when a message the
person queued goes next, it fails and says that nothing was stopped; its prompt
stays accepted, ahead of the others, so don't send it again. With `--json` the
error's `details.run` is its run. A turn a person started in an agent they took
over from a session is theirs, so it goes on.

`agent wait AGENT` follows the last run that waits, which can be an older prompt
once one has gone ahead of it. The command prints
`agent wait` with the whole ID of the prompt's own run for that reason; a prefix
finds only the run that `agent list` shows.

Codex working on a goal is idle for a moment between two turns, so `agent wait
AGENT` calls a Codex agent done only once it has been idle twice in a row, half
a second apart.

An interrupt also stops a turn the agent began by itself, such as when its
background work ended, although no run of yours is active.

A command the agent started in the background, such as a dev server, can outlive
the interrupt. `agent interrupt` waits up to two seconds for the turn to end and
then names what is still running, as `agent status` does. With `--json` that is
`data.background`, left out while the agent or a subagent is working, or when
nothing is known to run.

From Claude Code 2.1.323, an interrupt ends the turn and leaves its background
subagents running; `--including-subagents` stops them with it, or stops those it
left running once the turn has ended. With Codex it stops each of them as well
as the turn. Oh My Pi can't stop a background subagent, so there the turn stops
and the command fails, saying which subagents go on. The same holds when the
interrupt only withdraws a prompt that hadn't been sent. An interrupt also
withdraws your waiting prompts while the agent's process isn't running, as when
its conversation is being opened again or an update holds new work.
Before Claude Code 2.1.323 an interrupt stops the subagents too, even one
waiting on its own background work. The daemon refuses such an interrupt unless
you pass `--including-subagents`, and names the subagents it would stop by their
tasks. It checks the current tasks at provider
dispatch, so a background task that starts after your status check remains
protected. To stop just one task, use its subagent Stop action in chat instead.
The provider console uses `/interrupt` with the same safeguard; `/interrupt
--including-subagents` explicitly permits stopping the background work. Stopped
background tasks do not resume automatically. Closing an agent ends the entire
owned conversation, and the provider ends its background subagents as it quits.

Closing a chat, or stopping the daemon, ends its provider the way quitting the
provider's own CLI does, and cagents stops nothing more. Whatever the provider
leaves running keeps running, such as a server an agent started with `setsid`,
`nohup` or `tmux`. Claude Code stops the commands it was still running as it
quits; how Codex treats its running commands hasn't been checked. An update
that carries a chat over doesn't close it, so its processes keep running too.
These cases stop everything the provider started instead:
- an automation's agent, or one another session started, until a person takes
  part in it;
- a provider something outside cagents killed, such as the system for memory;
- a close that hands the chat elsewhere, such as returning it to its terminal,
  closing it with its paired terminal, or switching accounts.

Daemon Stop confirmation counts background subagents, running or waiting on their
own background work, as well as hosted sessions. If those tasks change before
confirmation is accepted, refresh the preview and confirm again. It also names
the commands agents are running in the background, which end with the daemon, as
an update's review names those of the conversations it restarts. Those names only
inform: a command that starts or ends does not ask for confirmation again. Only
Claude Code's commands are named, except those it marks as watchers; Codex's
aren't, because whether they end with it hasn't been checked. An update with
**When idle** waits for turns and subagents to finish, not for commands. A subagent waiting on its own
background work, such as a dev server it started, may never finish, and its
conversation keeps reading as working until it does, so the preview names it:
stop it from the inspector's Agents section, or choose **Interrupt**, which previews which background
tasks will stop. Automatic
cleanup of an automation's agent is refused for the same reason, naming the
subagent. New affected
tasks require fresh update confirmation.

Stopping the daemon does not close its agents. Each agent's provider and any
turn in progress end, and the stopped provider can no longer act for the agent,
but the agent stays open: `agent list` still shows it, and its card stays in its
channel, where its saved conversation can be resumed. A turn the stop cut short
ends with a note that it may be incomplete and is never resent, so inspect the
conversation before sending more work. A new prompt to a stopped agent reopens
its conversation first when this daemon saw its provider exit, when an earlier
kernel boot ran it, or when its helper, or a Codex server's holder, proves it
ended. An Antigravity, Muse or Oh My Pi agent that a release up to 0.2.19 ran
has no helper; its conversation reopens once its provider's own process has
ended. Otherwise the prompt fails without being sent and names the command that
resumes it: `cagents resume SESSION`, which reopens the conversation as its
pane's Resume does in the app. A session ID names that session; a lineage
ID, which is also its first session's ID, names the lineage's latest stopped
conversation, the one a listing offers. `cagents resume --channel`, `--project` and
`--all` resume every stopped session in that scope. A session on this computer
with Full permission may resume any of them, as it was: each keeps its owner,
agent, account and settings, and the daemon's log names the session that resumed
it and whether that worked. Any other session may resume only the agents it started. With `--json` it
returns `data.sessions`, a row per session with its `session`, the `running` session that now carries the
conversation, `provider`, `title`, `agent`, `state` (`resumed`, `starting`,
`already_running` or `failed`, whose row has only `session`, `state` and
`error`), and `note`, which says when the session's agent did not take the reopened
conversation over and is null otherwise; and `data.outcome`, `failed` when any
did. `cagents resume` with no sessions or scope, or with `--list`,
resumes nothing and lists what it could: `data.stopped`, a row per session
with its `session`, `provider`, `title`, `agent` and the `failure` that stopped
it, and `data.in_app_only`, how many more only their panes in the app can
reopen. `agent close` still retires a stopped agent.

`agent status`, `agent wait` and `agent close` take several agents.

Every command takes an agent by its exact name, or an agent or run by its whole ID or a unique prefix of one, at least four characters long, matched against the caller's open agents and their latest runs; an ambiguous prefix fails and names the candidates. An agent handle stands for its latest run, and a run handle for its agent. A whole ID outside that list is passed on as an agent, or to `wait` as an older run. The ID of an agent's session, as `cagents ls` lists it, names the agent too. Names resolve without case sensitivity and take precedence over ID prefixes. People read eight-character IDs; JSON always carries whole ones.

Human output is compact: one line per agent, and a run's state followed by the last 400 lines of its result (`--tail N`, or `--full`). Lines before those that show a picture in Markdown are printed too, up to eight. `--json` before `agent` selects the regular CLI envelope. Spawn/send return `data.agent`, `data.run`, `data.created`, and `data.idempotency_key`, plus `data.timed_out` with `--wait`; status returns `data.agent`, `data.run`, and `data.timed_out`, or one such entry per agent in `data.agents` when several are named; wait always returns `data.results` (each with `agent`, `run`, and `outcome`), `data.timed_out`, `data.ended_by`, and the aggregate `data.outcome`; list returns `data.agents`, a compact row per agent: its `id`, `name`, `provider`, `model`, `account`, lowercase `state`, `taken_over` where a person took the agent over after its run was interrupted, latest `run`, `project` name, `directory`, `channel` or `worktree`, hosted `session` and `console` IDs, `exit` where its provider's end failed that run, such as `exit 3`, `stopped` where work was cut off, `background` where an agent left a command running or will go on by itself (the STILL GOING column in the text; `data.background_unknown` is true when the sessions could not be listed), and `created_at` in Unix seconds, leaving out what an agent lacks, such as a name or model it was not given. There `id` is the agent's ID and `session` its session's, where a session listing's `id` is the session's and `agent` the agent's. `agent status` prints an agent's whole record, its hosted session's and console's launch recipes included, though no recipe includes its `environment`, whose values can be credentials. `agent list --fields name,state,run` returns only those fields of each row, stating every field named; requests, answer, and interrupt return `data.requests`, the requests still pending; `agent requests` without an agent returns `data.agents` instead, each with its `agent` and `requests`, or the `error` that kept them from being read.

An agent can start another turn on its own after its last run ends. While that
turn is active, `list` reports the agent's current state. `status` and `wait`
report the current activity alongside the saved run. Their JSON includes a
`state` field alongside `run` when the live state differs from `run.state`.

`agent requests` without an agent lists what each of your agents waiting for input asks, and `--all` what every session's agent and chat asks.

`agent close` takes several agents, and closes none if a name or a shortened ID among them matches nothing. If some can't be closed the others still are, and the error names both. With `--json`, one handle gives `data.agent`, or `data.chat` for a chat that is no agent's, and several give `data.agents` and `data.chats`; an error has `closed`, `chats` and the IDs in `failed`.

`wait` without a handle is for every agent of yours that is working, queued or waiting for input. It returns once every handle has settled or is waiting for input, or with `--any` once one has. An agent handle waits for its standing run and checks the live turn. An explicit run ID waits for that run's recorded outcome. `--wait` on spawn or send does the same for the run just accepted. Both are bounded by `--timeout` seconds (60 by default) and report the last known state when it passes; a waiting run is polled until then, so one answered meanwhile is not reported stale.

Waiting commands outlast the background service. When an update, a crash, a lost device link or `cagents daemon restart` interrupts the connection, `agent wait`, `agent spawn --wait`, `agent send --wait`, `ask`, `reply --wait`, `inbox --wait`, `command run --wait`, `automation propose --wait`, `automation proposal --wait`, `terminal wait` and `transcript --follow` retry reconnecting up to their timeout and re-read the real state if the connection returns. They never start it on this computer, and give up once none has answered for five minutes, or at once when the new one no longer speaks their protocol. If the connection is not regained before `--timeout`, the wait fails with a connection error (exit **1**, `error.kind = "connection"`) instead of reporting a stale exit-**3** timeout; `agent wait` includes the last known state in the error message. `send`, `ask` and `reply` also look for the service that takes over, for 90 seconds, and leave their message once even if the first had already kept it. Where that can't be told, as with an older service, the error says the message may or may not have been sent. `agent spawn`, `agent send` and `command run`, `create` and `edit` in a session look for it as long, and their key does the work once.

Waiting commands use exit code **0** for success, **3** for timeout (when the service is reachable and the work has not settled by `--timeout`), **4** for failed, cancelled or interrupted work, and **5** for input, approval or an arrived message requiring attention. `send` exits **6** where it sent nothing because waking the recipient is costly ([Messages](#messages-between-sessions)). This applies to `agent wait`, `agent spawn --wait`, `agent send --wait`, and `automation propose --wait` / `automation proposal --wait` (pending at the deadline is 3; declined is 4). `automation run-now` exits 4 only when the run it answers with has already failed, been cancelled or been interrupted, since it doesn't wait for the run to end ([Automations](#automations)). Non-wait commands exit **3** when their request or `daemon stop` deadline runs out; connection failures and other errors exit **1** and usage errors **2**. `ask`, `reply --wait`, `inbox --wait`, `compact --wait` and `terminal wait` return 3 as well when their time runs out while the service is reachable, and so do `ask` and `reply --wait` when nobody can answer yet. An uncompleted wait never returns success. With `--any`, the first ready run in polling order determines the outcome. With all handles, failure outranks input/approval, which outranks timeout, which outranks success. Results retain each run's individual outcome.

`requests` lists what an agent is waiting on: each request's ID, its actions, and its fields with their choices. When the daemon knows when a request was first observed, human output shows how long it has been waiting (for example, `(waiting 12 min)` in `agent requests` and `needs (waiting 12 min): …` in `cagents ls`) and `--json` includes an optional `asked_at_ms` field (Unix milliseconds), omitted when unavailable. It offers an agent only the answers that would be accepted from it, and the request's description ends with why others are missing and what to do instead. A person sees them all. `answer` sends one of the listed actions, with `--field FIELD=VALUE` repeated for several fields or values. A choice is given as `requests` lists it, usually by its label, which the daemon turns into the value the agent named it by; the daemon rejects a request, action, or field the agent did not ask for. Field values are command arguments, visible to other local processes, so do not pass secrets this way. `interrupt` stops the active run and withdraws, unsent, the prompts its owner left waiting behind it, naming them; messages other sessions sent stay, and the earliest runs next. With `--json` these are `data.withdrawn` and `data.next`, run IDs that a daemon older than the command leaves out. An owner's `answer` and `interrupt` work only while the agent's latest run is active, except that it may still decline a request that run left waiting. They don't count as a person taking the agent over, so it stays under its owner's control. An agent may refuse its child's tool request or consent request (Claude's `deny`, Codex's `decline`, `cancel` or `deny`), but approves one only when nothing asks the agent itself, as in `bypassPermissions`; otherwise a person answers it in the child's pane or console in cagents. Such an agent may give any answer the request offers, also one that lasts past it, such as **Allow in this chat** or **Always allow**. A request that Codex marks as one a person has to decide it may only refuse. A session of a linked computer gives none that is kept for later chats here. Any other agent may only refuse a tool request, for that request alone, and approves a plan only into a mode it could start its child in. A person's answer to such a request, including an Oh My Pi child's question, doesn't take the child over, so the agent keeps its controls. Questions are answered as before, except that an agent that is asked itself may only cancel an Oh My Pi child's, since Oh My Pi asks its tool approvals as questions. Once a person has taken the agent over in cagents or its console, an agent that owns it is refused both: its turns and the questions they raise are that person's. Secret field values the provider prefilled are never returned.

A request ID names one request as the agent asked it. If the agent changes the request, or asks again after a restart, `requests` lists it under another ID. An answer to a request that is no longer waiting is refused, and nothing is answered.

A run moves from `Accepted` to `Running`, may enter `Waiting`, and finishes as `Succeeded`, `Failed`, `Cancelled`, or `Interrupted`. A provider that exits with a failure status or by a signal before its final result leaves the run `Failed`, shown as `Failed (exit 3)`, with the diagnostic saying so and quoting its last line of stderr. One that someone had asked to stop is `Cancelled` instead, with the same diagnostic. A clean exit without a result, or one cagents could not observe, leaves it `Interrupted`. Waiting returns promptly so a caller can route the approval/question to a person. It is not successful completion. The result contains provider-correlated text, usage, an optional diagnostic, and an explicit truncation flag. Text is bounded to 1 MiB; diagnostics to 16 KiB. Terminal output is never scraped to infer completion.

Managed Oh My Pi runs of custom and MCP slash commands require an Oh My Pi
version that reports a result for each prompt. Older versions such as 18.2.9
can run these commands directly from the chat composer. If an older version
accepts a managed slash command without confirming that it started an agent
turn, the run can finish as `Interrupted` once Oh My Pi goes idle without a
result. Wait for the command's result or start a new Oh My Pi agent before
sending more managed work.

Acceptance and its dispatch claim commit to the daemon's SQLite registry with `synchronous=FULL` before spawning a provider or submitting a prompt. An identical request with the same caller and idempotency key returns the original IDs; it does not send the prompt again. Reusing a key for different content fails. Once an agent is closed, the daemon forgets its finished runs 30 days after they end, apart from its first, newest and interrupted runs and any run another record names; a forgotten run's ID no longer resolves, and its key no longer recalls it. Because each commit waits on the disk, the CLI allows the daemon 30 seconds to answer a submission, rather than the 5 seconds it allows ordinary requests. The CLI generates a key when `--idempotency-key` is omitted and retries once with it, on a new connection, when the daemon's answer is lost. A submission that still fails reports its key in the error; retry by hand with the identical request and that key.

An agent that was cut off in the middle of a turn, because the daemon or the
computer stopped, goes on by itself once cagents runs again, as the same run.
cagents reopens its conversation with the permission mode it had, or a narrower
one you chose since, even if the provider hadn't confirmed it. It tells the
agent that it was cut off, and asks it to find out what it had already done
before it does anything again. Prompts queued behind the run still follow it.

Claude Code, Codex, Oh My Pi and Antigravity leave it to the operating system
when the disk gets what they write of a conversation, which can take half a
minute. cagents has that file written out within seconds after each prompt or
answer a person sends, and when the agent's turn ends or waits for the person,
so that a power cut keeps what was asked and what was answered. It does so once
more when it reattaches to a chat after a restart. What an agent does in the
middle of a turn is left to the operating system, and so is a prompt from an
agent or automation. If such a prompt was lost, the agent is given it again.
Oh My Pi, Antigravity and Muse don't let cagents check that, so after a power
cut their agents get it again.

cagents never prompts an idle or finished agent, or a chat of your own, by
itself. Only a run that was handed over with `cagents agent` or an automation
and isn't finished goes on, since whoever handed it over may be waiting for it.
A chat of yours that was cut off says so and waits: one press on its card, or
your next message, [goes on with it](user-guide.md#a-chat-that-was-cut-off).

You can tell that nobody asked for it. Where a run went on, the conversation
says that cagents did that by itself, at what time, and which attempt it is, and
so does `agent status`, as the diagnostic of the run. To stop it, press Stop in
the conversation, or run `cagents agent interrupt AGENT`, which also works before
it has gone on, and for an agent you didn't start as described
[above](#results-and-retries). It then stays stopped, whatever happens to cagents or the
computer.

These runs don't go on by themselves:

- one cut off more than three times, each within a day of the last
- one under which the computer went down, without being shut down, twice within
  a day, because its work may be what brings the computer down. After the first
  time the agent is told of that too
- one whose prompt may never have reached the provider
- one you had asked to stop
- one of an agent you took over by writing to it
- one of an automation that was paused, changed or removed since. It ends at once
  and says which. One you started while the automation was paused goes on, also
  when you resume it

After a restart they go on one after another, a couple of seconds apart at first
and then faster, so that a computer that has just started doesn't open every
conversation at once while a long list still catches up within a minute.

Until the computer restarts, some agents can't go on because cagents can't tell
whether their provider still runs.

If a daemon restart loses proof of a prompt's outcome and the run can't go on,
as when its conversation can't be reopened or its earlier process may still be
writing it, the run becomes `Interrupted`. Its effects may already have happened,
and the agent does nothing more until its owner's next prompt or a person's
message in its chat. `cagents transcript AGENT` shows what it did. A prompt goes
on from there in the same conversation:

```sh
cagents agent send AGENT 'Check what is already done, then finish the rest' --wait
```

The output says that the last run was cut off, and `data.continues` names it.
If the stopped conversation requires an explicit resume, run
`cagents resume AGENT` first. `--acknowledge-interrupted RUN` sends the prompt
only if RUN, its ID or at least four characters of it, is the run that was cut
off. The new run takes the slot the interrupted one held. If that slot was freed
because the process is gone, the new run needs one of its own and may wait for
it. `agent status` and
`agent wait AGENT` then follow the new run, and `agent wait RUN_ID` still shows
the original interrupted result. Prompts already queued behind the interruption
are not sent; their runs say so, and you can send them again. Messages waiting
for the agent follow the new run.

A private pending launch record preserves ownership if a process started but
its final descriptor could not be committed. Such a record is not exposed as
an adoptable UI session. A startup failure that retains a known hosted session
reports that descriptor. Inspect or close it before deciding how to proceed.

### Concurrent runs

A run holds an agent slot while it starts or runs. While its provider waits for an answer to a question or a permission prompt it holds none, so that whoever answers can be reached. Once answered it goes on at once, even if that is one more than the limit for a while. A message sent with `cagents ask` starts the agent it is for even when every slot is taken, for as long as the sender waits. An interrupted run keeps its slot only while its process may still be running, until its owner goes on with a new prompt or closes the agent. Once that process is known to be gone — because its provider exited or was retired while idle, its terminal ended, its abandoned helper is confirmed gone, or the computer restarted — the run holds no slot. It is still not sent again by itself, and the agent does nothing more until its owner's next prompt or a person's message in its chat. Runs queued behind their agent's current run hold none until it finishes. A computer has one slot for each GiB of its memory, at least 32 and at most 128, which everyone shares: a computer with 64 GB allows about 62 runs at once. The limit stops agents that start agents without end from using up the computer's memory. It is the daemon's own, separate from a provider's limit on its subagents. An automation started by permission prompts, such as the Permission reviewer, starts past it, because agents stand still until it has answered. It still runs once at a time.

A new agent, or a follow-up for an idle one, submitted while every slot is taken is accepted and waits, unsent and without a slot. It starts once one is free, and `cagents agent status` says that is what it waits for. A free slot goes first to what a person started from their own shells or the app, then to the session with the least unfinished work, and then to what has waited longest, so an agent that starts others without end can't keep a person or another agent waiting behind its own. The daemon looks when a run ends or stops on a question, and about every 15 seconds, so a raised limit starts what waits too. What is submitted just as a slot frees may take it first. `cagents agent interrupt` withdraws a run that waits, and an update leaves it for the daemon that serves next. A new agent whose channel is deleted while it waits fails instead of starting. So does one whose permission mode is above what the agent that started it may give when its turn comes. This is compared for agents started from the same computer. If the agent that started it has ended, the last mode it had counts, or the stricter of the mode cagents kept for it and the one its chat still shows. No mode is kept for a chat or terminal that was not itself started as an agent: once it is closed, what it started and still waits begins in the mode it was accepted in. If an agent had started that terminal, the mode of that agent counts instead. With `--interrupt`, nothing is stopped for a prompt that has no slot. `agent spawn --wait --json` and `agent send --wait --json` print nothing until the run ends or the wait times out; meanwhile the run's `result.diagnostic` in `agent status --json` says that it waits for a slot.

Two things are refused instead, before anything is accepted, so the same request succeeds once a slot frees: an ACP conversation reopened after signing in to send its first prompt, and a prompt typed in the console of an automation's agent. The CLI reports such a refusal as `limit_reached`, retryable, listing the caller's own runs that hold slots; other callers' runs are only counted:

```text
cagents: Agent limit reached: 32 agent runs are active or unconfirmed, and 32 may be at once. Nothing was started.
Yours:
  1a2b3c4d  reviewer  running
  5e6f7a8b  interrupted
  and 30 held by other callers
Retry once one finishes (`cagents agent wait AGENT`), or close one you no longer need (`cagents agent close AGENT`). Use `cagents agent close --interrupted` to close your interrupted agents, or go on with one, in the slot it holds, with `cagents agent send AGENT PROMPT`.
```

With `--json`, `error.details` has `running`, `limit`, `retryable: true`, `yours` (how many of the runs are the caller's) and `holders`: up to 64 of the caller's own runs, each with its `agent`, `run` and `state`. The daemon sends the refusal as `QueueFull` with `retryable: true`, and its message carries the same fields, so an older client still sees a refusal it can retry.

`cagents agent close --interrupted` closes every open agent of yours whose interrupted run nobody has continued, freeing any slot it holds.

An automation's run waits in its own way. Its firing stays queued without a run and gives the counts in its details. It remains the automation's active firing, so later occurrences are skipped as overlapping and only the automation's name can be edited while it waits. The scheduler starts the run when another run's end frees a slot. It also asks after 2 seconds, doubling the delay up to a minute, which covers a slot freed another way, such as a raised limit. `cagents automation cancel` ends the wait. Pausing the automation, or closing its project, skips the firing, and resuming the automation doesn't bring it back. A firing you requested while the automation was paused keeps waiting, also when you resume it.

Nobody needs to set the limit. To have another, write `total = 64`, from 1 to 256, in `agent-concurrency.toml` in the configuration directory. The daemon reads the file again at its next submission after it changes. Deleting the file returns to the limit chosen for the computer. The daemon applies that at a submission at least 2 seconds after the first one that found the file gone, since an editor that replaces the file leaves it missing for a moment. If the file is invalid, unreadable or empty, as while an editor rewrites it, the last valid limit stays in effect, or 32 if the daemon started with the file like that, and it logs a warning. As with the other configuration files, the daemon does not follow a symbolic link in its path. Earlier versions also limited each caller; a `per_caller` left in the file is ignored.

## Reading context and account budgets

```sh
cagents account list
cagents account list --provider codex --json
```

`account list` answers which accounts there are, which plan each is on and how
much is left. It reads active accounts and any retained caller account from the
selected daemon. Its table names each account by provider and by its email or
label, which any `--account` accepts; a provider's own login is marked
`(own login)`. It also shows defaults, current caller selection, the plan, and the window
that limits the account most: what is left of it and when it resets. That is an
account-wide window, or one model's allowance where the account has no other.
For an account that is out, it is the window whose reset gives it usage again.
`LEFT` reads `limited` for an account refused while its figures showed some
left. An ARCHIVED column appears when a listed account is archived. A stable ID is shown
only with `--ids`, or where nothing else names the account or tells two of one
provider's accounts apart.
The plan is named as the app's account badge names it; an account with no
reading, or whose provider names no plan, reads `unknown` rather than a guessed
plan. JSON keeps each account's stable `id` and `name`, adds `reference` (the
shortest name that selects it alone, such as `plan1`), `plan` (null when unknown), the raw `rate_limit_tier`, `status`,
`left` (`window`, `left_percent`, `resets_at` in Unix seconds; null when no
window says how the account stands), `observed_at` and `stale`; it omits the other windows, resets, credits and launch recipes,
which `account info` shows. This request does not probe a provider CLI, so
figures are as of the daemon's last reading. A default marker describes saved
preferences, not a guarantee that the account is currently available for new
work.

```sh
cagents account info --json
cagents account info --provider claude --json
cagents account info claude/system --refresh --json
```

An agent can read its latest reported context usage and the cached plan allowances of
its selected and other configured accounts. Caller identity is authenticated
by the daemon; selected account identity comes from the existing session's
captured effective execution environment, independent of the provider default for future chats. Native caller
usage reads resident metadata and never loads the conversation transcript.
Terminal caller context and selected account binding remain unknown: the
foreground provider can inherit bindings changed after the shell started, so a
PTY launch environment does not prove its current account. Cached allowances
for the configured accounts remain available. Context tokens are occupancy, separate from cumulative input
and output token counts. Occupancy can lag during a running turn; the daemon
query time does not establish when that occupancy was observed.

The default report is read-only and does not start provider probes. Explicit
refresh requires a single account ID and uses the existing isolated provider
usage query; it does not send a model prompt. The JSON report preserves source,
observation time, age, stale windows, elapsed resets, identity conflicts, and
unknown values. A selected archived account remains readable, marked archived,
without becoming eligible for new work. Plan remaining fractions use reported
rate limits; extra-usage balances and derived remaining money are separate.
API-equivalent token costs cannot establish how much subscription allowance
remains. See [account configuration](account-configuration.md#reading-usage-from-the-cli)
for the full report contract.

## Finding other sessions

`cagents sessions` (alias `ls`) lists the live provider conversations in the current project, whoever started them. That includes native chats, provider CLIs running in terminals, delegated agents, and automations. `--project PATH` selects another open project; `--all` lists every project, and the sessions on [linked devices](devices.md#agents-on-a-device) that agents here may use; `--channel` lists the caller's channel (see [Reading your channel](#reading-your-channel)). A directory outside every open project lists every project, and the listing and the reply's `scope` say so.

The sessions of automations that answer permission prompts, such as the Permission reviewer, quote the prompts they answer, so `ls` and `ls --channel` leave them out unless given `--all`. When they left any out, the hint says how many and names the command with `--all`, and `--json` reports the count as `data.answerers_left_out`, absent when it is zero or the daemon predates it. A daemon that predates it refuses `ls --channel --all`. A session of one still sees its own row.

The listing is a page that fits an agent's context: at most 20 sessions, each on one line. The caller comes first, then its parent, then its agents (held up first, then working or running in the background, then idle), then live peers held up (limited, waiting on the user, failed, or running an agent that is waiting, failed or interrupted), working peers, peers in the caller's channel or checkout, and the rest, the most recently active first within each. A line below the rows counts the sessions left out by state and, where they span projects, by project, and the hint names `--limit 0`, which lists them all, and `--project NAME`. `--limit N` shows N. A line is as wide as the terminal, `$COLUMNS` when set to a positive integer and no terminal width is reported, or 120 columns otherwise; the hint breaks between its commands onto indented lines to keep to it. Where the columns before a row's context would leave it fewer than 40 columns, accounts are named in fewer columns, still told apart, to make room. Within the context, a row's title is cut first, down to 32 columns; then its directory and view are left out, why it stopped or waits is cut, its project is left out, and its title is cut to 16 columns. When it was last active, `cache cold` and when its limit resets are never left out, so a row that needs more room for them is wider than the rest. A provider's own words for when a limit resets are cut to 28 columns. `--json` and `--fields` list every session unless given `--limit`, which ranks and cuts them in the same way and adds `data.omitted`.

```sh
cagents ls
cagents ls --all
cagents whoami
cagents work show 123   # which chat holds a pull request, instead of asking each
```

```text
$ cagents ls --limit 3
SESSION   PROVIDER  STATE    ACCOUNT   CONTEXT
9f005968  claude    working            "Ship the release"; active 12 sec ago; me
7c0fba49  claude    idle     work      "Fix flaky login test"; active 14 hr ago; cache cold (160k tokens); .worktrees/fix
3e81d0aa  claude    idle               "Port the parser"; active 5 min ago; my agent 51c3e8a2, run succeeded
+14 more chats and terminals (idle 12, exited 2)
(project cagents at ~/src/cagents; claude on system unless a row names another)

ACCOUNT   LEFT          RESETS
work      6% of Weekly  in 3 days
hint: `cagents ls --limit 0` lists them all; `cagents transcript SESSION` reads one;
      `cagents send SESSION MESSAGE` messages one; `cagents work show 123` says who holds pull request 123;
      `cagents ls --all` lists every project; `cagents account list` shows what is left of every account
```

A row shows a session or agent ID by its shortest prefix that is unique in the listing, at least eight characters. `send`, `ask`, `transcript` and the `agent` commands accept that prefix, and the `terminal` commands do for a plain shell. A prefix that has come to fit several is refused, naming each. A shell, a terminal where no agent has been observed, has no state, so its STATE reads `-` unless it has exited. When every row is in one project, the listing names it once, with its primary checkout, and shows directories relative to that checkout. Rows from several projects name their own and show directories in full. An account that needs attention is listed once, below the rows, with what is left of it: one a listed row is limited on, or whose reading says it is limited, running low or signed out. A stale reading alone lists none; `cagents account list` shows every account. A row names its account only where that account is in this list or isn't the one most of its provider's rows use, which the line below the rows names. A row without room for everything keeps its title, when it was last active and `cache cold`, and shortens why the chat stopped or waits. An account is named by its label, without characters that show nothing and cut to 24 columns, or else by its key, shortened as IDs are. A label that would read as another account's name keeps its key beside it, as in `work (a84362d7)`, both together in 24 columns. `--json` names each by its full ID. The last line suggests what to run next.

A cold cache means a message may make the provider read the whole context again. The row shows `cache cold` once at least 10,000 tokens would be read again. If the provider gives no cache estimate, the listing counts an hour from the later of the chat's last activity and the pending request shown in the row. In `--json`, `cache.basis` then reads `guessed`. A chat waiting for background work gets no guess.

Where `--all` lists a session on a linked device, a DEVICE column names the computer each runs on, `local` for this one, and the device's sessions and agents are shown as `build-host:7c0fba49`, ready for `send`, `ask`, `transcript` and `agent`. A plain shell there is shown by its ID alone, for `cagents --device build-host terminal snapshot ID`. Two devices that list the same ID share a row that names both, and an ID that is also one of this computer's is listed as this computer's alone. A line below the rows names each device whose sessions could not be listed, and why. The device tells neither a session's directory nor its account, so its row lacks them. Once a session there stops working, its row says when it was active, its context use and its cache, unless the device or this computer's background service runs a cagents from before they told that. A session whose provider the device could not name reads `unknown`. With `--json`, only a session on a device has a `device`, and `also_on` lists the other devices that claim the same ID. `data.devices`, absent when no linked device may be used, has an entry for each: its `device`; its `state`, which is `listed`, `connecting`, `unreachable` (with a `reason`) or `needs_update`; and, where the list had no room for all of its sessions, how many it left out as `left_out`. `data.devices_unread` says why, when none of the devices could be read. `--tree` and `--rollup` cover this computer only.

A plain `ls` ends with how many chats and terminals run on each linked device that agents here may use, and names the devices that are out of reach or still connecting. In its `--json`, a device whose `state` is `listed` was read, and `left_out` says how many of its chats and terminals aren't in `data.sessions`, which for a plain `ls` is all of them. Without `left_out`, none are missing. Like `ls --all` and `ls --attention`, which list them, it reads what each device last reported, so an unreachable one delays nothing. `ls --project` and `ls --channel` say nothing of linked devices.

`--json` reports the same listing as compact rows in `data.sessions`, the caller first with `relation` `me`, beside `data.scope`, and every ID in full. A row leaves out what it lacks or what is the default: a peer has no `relation`, a chat no `surface`, a session in its checkout's root no `worktree`, an agent the caller owns no `owner`, and `lineage` appears only where it is not the session's own ID. `state` is the one the text shows, including `exited` and `limited`, and `waiting` for any wait on the user, and a live shell has none; `background` means the agent does nothing itself while it waits for a command or other task it started, `left_running` (`left running` in the text) that it finished while one goes on, and `scheduled` that a turn of its own is due later, and the row's `background` says which, as `Waiting for a background command: cargo build`, or once the agent has finished, `A background command is still running: npm run dev`; `needs` is what a waiting session asks, in a line, which the text shows too; `starting` means its provider has not come up yet, `stopping` that the turn it is in was told to stop, and `failed`, `crashed` and `cut_off` (`cut off` in the text) that its last run went wrong and it was not tried again since; `unknown` means nobody can say what it is doing, as its provider has not reported it or can't be reached. `ls --tree --json` names the same word as each node's `state`, and `--tree` and `--rollup` count sessions by it, apart from one that waits on you, which counts as waiting even while a limit stops it; plain shells are counted by themselves. In a row, `project` is the open project's name; `account` names an entry of `data.accounts`, which describes each account once, with each usage window's whole `left_percent` and `resets_at`. Enumerations are lowercase words, and times are Unix seconds. `--fields id,state` prints only the rows, each with every field named and nothing else: a field a row has nothing for reads `null`, `false` or `0`, and one the listing would leave out as the default is stated, so a peer's `relation` is `peer` and a chat's `surface` is `chat`. It implies `--json`; `ls`, `whoami`, `transcript`, `work` and `agent list` take it, and refuse an unknown field with the list of valid ones.

Each entry carries the live session ID, provider, `idle`/`working`/`waiting` state, working directory, checkout (repository or linked worktree), project, and, for delegated agents, the owner and latest run. `relation` places it relative to the caller: `me`, `parent` (a session of the lineage that owns the caller), `child` (an agent the caller may control; one started by a CLI outside cagents is shown as a user agent, because every such caller shares it), or a peer. A plain shell appears only as the caller or as the owner of a listed agent. `whoami` reports the calling session, its relatives, and peers working in the same checkout, which are the sessions most likely to collide with its edits.

A hosted session identifies itself with its daemon-issued capability. The daemon
checks the caller's process ancestry on the local socket, including ancestry
through a retained holder, and on Linux also checks membership in a Cagents
session scope when available. A hosted caller needs its capability for
operations that act on behalf of a caller. A local CLI outside Cagents can act
for the person using the app. Run user-scoped commands from an external shell
or the app.

Hosted sessions can list, snapshot and wait on any terminal. A session whose
approvals are limited can close only terminals its lineage controls. These
include its own terminal, terminals it started, and the sessions and consoles
of delegated agents. A limited agent can use `cagents send` to reach
another session; anything else outside its lineage is refused with "its
approvals are limited". The daemon records terminal ownership across
reconnects, restarts and relaunches in the same card.

Starting a terminal, typing into one it started, and opening, closing and
driving its browser panes are an agent's own work, which it could do outside
cagents by running `tmux` or a browser itself. Its provider already approved,
or asked the person about, the `cagents` command that asks for it, so any
session no sandbox confines may do them, whatever its mode: Claude and Oh My
Pi modes, Muse launched with `--disable-sandbox` or `--yolo`, an Antigravity
session without a sandbox, and Codex with `danger-full-access`. The terminal or
browser runs outside any sandbox, so a session a sandbox confines normally asks
the person to approve each request in cagents (showing what would start, type,
or open) and refuses with the sandbox named when denied or when no live chat
pane can prompt: Codex with `read-only` or `workspace-write`, Muse in any mode
otherwise, since its sandbox is on by default, and Antigravity with
`--sandbox` or `enableTerminalSandbox` in its account settings. On Linux, when
a known provider has already escalated a command out of its sandbox after the
person approved it there, cagents compares the calling process's kernel
confinement state (via `SO_PEERPIDFD`, `NoNewPrivs`, seccomp, capabilities,
namespaces, filesystem root, and LSM labels) against the daemon's own
unconfined state and admits the escalated request without prompting a second
time; any uncertainty fails closed back to cagents' own prompt. A session whose
provider cagents cannot recognise—such as a plain shell or detached program
outside the person's own shell—never bypasses its refusal via confinement
detection. Ask the person to start the terminal or open the page, or use
`cagents agent spawn` for a task within the mode.

What the terminal runs is a child of the session, since its commands and the
`cagents` requests made from it count as its launch's mode. A provider CLI
must run in a mode within the session's own, as with `cagents agent spawn`, so
an agent that asks can't start `claude --dangerously-skip-permissions`; any
other program, or a provider CLI whose mode cagents can't tell, counts as
asking, so a `plan` session starts no terminal. A Claude Code mode its settings
files would choose could change after the terminal starts, so an agent without
Full permission names it, as in `claude --permission-mode default`. An
Antigravity terminal counts as the mode its command line names, before any cap
its account settings set, though cagents' own review policy on its command
line caps it at asking; when it names none, its account's `always-proceed`
counts as its bypass, and settings cagents can't read or rank refuse it. A
mode a person changes inside the terminal afterwards, such as with Shift+Tab,
is not seen.

Typing into the agent's own session, or a delegated agent's session or
console, could answer their permission prompts, so that still needs Full
permission, as approving a child's request does. A linked computer's session
needs Full permission for this work on this computer.

A session with Full permission (`bypassPermissions`, Codex
`danger-full-access`, Oh My Pi `yolo`) runs unsandboxed as the person's own
user with nothing asking it first, so the lineage rule would bound nothing it
couldn't do another way; it only stopped legitimate work, such as a lead agent
arranging its workers' panes and channels. Such a session may also change
other sessions and the shared workspace: move, rename, resize and close their
panes, terminals and channels, and use the daemon's other workspace, file and
lifecycle requests. It may merge a pull request (`cagents work merge`), remove
a worktree and bring it back (`cagents work rm`, `cagents work restore`) and
approve a project's worktree setup commands (`cagents work setup trust`), each
with the checks the person gets. It may update cagents (`cagents update`): the
daemon starts the update worker, without the session's authority and outside
its own process tree, so that it isn't taken for a session. Its permission is read again on every request, so a session whose
mode is lowered loses this at once. Each such change is written to the daemon log with the agent's lineage, and a request
that names an authority must carry the session's own, so commands, candidates,
messages and account resets record the agent rather than the person. A merge,
a removal, a restore, an approval and the start of an update are logged once
each, when they are over, with the pull request, worktree, project or version
and whether it was done, refused or unknown. The CLI also lets it change the saved Linear key once the daemon
confirms its permission; the key is in the desktop keyring, not the daemon, so
the log doesn't name that change. A linked computer's session keeps the
lineage rule whatever its permission, since it does not run as this computer's
user.

It also reviews and settles candidates and changes the steward queue as the
person may. What it does there is its own:

- Its feedback is stored with its lineage and session. The author gets it as a
  message from that agent, not as the person's prompt, and the timeline shows
  it as that session's comment. Feedback for a new session starts an agent of
  its own, within its permission mode. It can't send feedback to itself.
- Its comments on Work items, and the items it queues, carry its session. What
  leaves no record of its author is in the daemon log, by ID and with what came
  of it: editing, promoting or discarding another's candidate, opening its
  channel, rewording another's comment, removing or giving comments, and moving
  or removing items in the queue. The log has none of their text.
- A channel it opens for a candidate has an agent's name, which the person's
  own replaces.
- Nothing it does marks a candidate or an item as seen by the person. Only the
  person's phone does that.
- A run the queue starts has its automation's permissions, whoever queued the
  item.

A session with limited approvals comments on, updates or promotes only a
candidate it wrote or whose channel it is in, and discards only its own.

Some requests stay the person's even for a session with Full permission. They
are consent guardrails, not security boundaries: an unsandboxed agent could
reach the same effect another way, and the refusal keeps a well-behaved one
from taking the person's decision or voice. They are:

- answering a session's permission requests and questions, and changing its
  permission mode, permission settings or whether automations answer its
  prompts;
- prompts, slash commands and side questions in another session's
  conversation, and sending or starting the person's queued messages there,
  any of which would read as the person's own;
- typing into the person's own shell, or a program they run in a terminal,
  where what is typed acts as them (`cagents terminal spawn` gives the agent
  a terminal of its own);
- operating a cagents agent from its conversation, such as interrupting it,
  which takes it over from the session that started it as the person; its
  owner, or any agent with Full permission, uses `cagents agent interrupt`,
  `answer` and `close`, which don't;
- the window's own starting, resuming and handing over of conversations and
  terminals, and writing the session a pane starts or resumes, which the
  window would launch as the person's (`cagents agent spawn`, `cagents
  resume` and `cagents terminal spawn` replace these; renaming, moving and
  closing panes stays open);
- reporting where the person is watching or what they have seen, such as
  notification presence and acknowledgement or having viewed a candidate,
  which decides whether a request for their decision reaches them.

A session on this computer with Full permission types with `cagents terminal
write` into any terminal that an agent CLI runs in or that an agent started,
as the person can, and the daemon's log names it. What it types can answer that
agent's prompts, as `cagents agent answer` does for a cagents agent. It doesn't
type into another session's cagents agent, or into a terminal that shows a
conversation a chat also shows: those would record it as the owner's or the
person's words. The refusal names `cagents agent answer`, `cagents agent
interrupt` or `cagents send`, which record the agent.

A session with Full permission links devices and says whether agents may use
them, manages provider accounts, says which phones may act for the person,
cleans up provider storage, and removes saved pages and images, as the person
can. The daemon's log names it for what goes through the daemon. It can't stop,
restart or replace the daemon that runs it, except with `cagents update`, and
says with `--yes` that it was asked to spend a usage reset.

Each refusal says which, and what to do instead. Browser panes keep their own
rules: an agent moves one only while its lineage controls it. It closes one,
directly or by closing its channel or project, while its lineage controls it or,
with Full permission, whoever controls it.

A hosted session can move a pane it controls into another channel, of any
open project, with `cagents channel move --to CHANNEL`, or another session's
pane by naming it (`cagents channel move SESSION --to CHANNEL`) when it has
Full permission; a browser pane moves only while its lineage controls it. It
can also create the channel with `--new TITLE`, adding `--project PATH` to
make it in another project. A
terminal started with `cagents terminal spawn` has no saved pane until it is
moved, by its ID, to the channel that is to show it. The
move preserves its conversation, draft and tab and leaves the current channel
focused. It changes only where the pane is shown: the session keeps working in
its own checkout, with its own working directory, and keeps taking prompts,
messages and automation runs there. Moving it back, or on again, works the same
way. Closing the project it is shown in closes its pane with that project's
channels, as for any pane there; closing the project it works in leaves it
running where it is shown, but it can't relaunch until that project is open
again. Session IDs address the live process. A relaunched
or recovered conversation has a new ID. Its `lineage` in JSON names the
original session and stays the same across relaunches and recoveries. JSON
omits `lineage` while the session is its own root.

### Browser panes

A hosted session no sandbox confines, as described above for its terminals,
opens a browser pane with `cagents browser open [URL]`. The pane opens right of the session's own pane,
after the panes its lineage already has there, so successive opens read left
to right. It opens in the same channel, at a blank page if no URL is given,
and does not take focus. Agent panes load http, https and `data:` pages,
files on this computer and the blank page. A path opens as a file:
`cagents browser open ./report.html` opens the report the agent wrote, and a
bare name opens a file of that name in the current directory before it is
taken for a host. Chromium gives each file page an origin of its own, so a
page's scripts read no other file, even beside it; images, styles and scripts
it links beside it still load. A web page can't open a file, in its own frames
or a popup; only a file page's popup may. A `data:` page has an opaque origin
and no file access. A URL can be at most 8,192 bytes; serve a larger page over
http.

`cagents browser list` shows the panes the caller controls: those its lineage
opened, and those of the terminals it started and the agents it delegated to
directly, as it controls those sessions. It does not control the panes of
the sessions those started in turn, and a session never controls its
parent's. The list shows who controls each pane; run by the person,
it lists every agent's pane. `cagents browser close ID` closes one; the ID can
be a unique prefix, of at least four characters, of a listed pane. Closing needs
the same control, or Full permission, which closes any pane by its whole ID.

With `--json`, `browser.open` and `browser.close` return the pane as
`data.browser`, and `browser.list` returns the panes as `data.browsers`. Each
pane has its `browser` ID, `pane` card, `scope`, `url`, `title`, `control`,
`owner` and `lineage`. A refusal at a limit has the kind `limit_reached` and
is retryable once a pane closes. An open from a session that has closed, or
that has no pane in a channel to open beside, has the kind `refused`. A close
of a pane that is not open, including one the person closed, has the kind
`not_found`.

Each lineage can have at most 8 panes open at once, and all agents together
at most 24. Ended panes do not count toward either limit. Each lineage's
panes run in their own in-memory browser profile, so an agent starts signed
out and never shares the person's cookies.

The person takes a pane over by clicking or typing in it, or with its Take
over button, and gives it back with "Return to NAME". The agent gets no
message, since a message would start a chat agent's turn. It sees the
hand-over in `cagents browser list`, and while the person has a pane, the
agent's close or move of it is refused with a message that says so. An agent
with Full permission can still close it.

Once no session of the lineage is left, its panes stay open and become the
person's for good, labelled "Opened by NAME"; nothing closes them
automatically. That happens when its last open agent is closed, or, for a
session the person started, when the last pane showing that session or its
relaunches is closed or retired with no successor. A terminal relaunched
after it exited keeps the lineage's panes. A session that later rejoins the
lineage leaves those panes with the person.

Closing a pane by any means, from a window or by closing its channel or
project, also removes its record. For ten minutes afterwards,
`cagents browser close` run again for a pane it closed reports that pane
again, and an agent's close of a pane the person closed says the person
closed it. A pane reopened from history belongs to the person.

An agent drives its panes over the Chrome DevTools Protocol.
`cagents browser endpoint` prints a loopback WebSocket URL for a CDP client,
as in `BU_CDP_WS=$(cagents browser endpoint) browser-harness`. Each URL is
good for one connection within a minute of minting, and needs a session
no sandbox confines—or a one-connection approval from the person (or, on Linux,
a known-provider command proved unconfined outside its sandbox); an unsandboxed
session that comes to run in a sandbox, as a Codex
conversation moved to `workspace-write`, loses its open connections. The daemon serves it on 127.0.0.1, takes connections only from
its own user's processes, and refuses one that names a web origin, so
neither a page nor another user on the machine can reach it.

The connection is a browser session that sees only the pages of the panes
its caller controls, as `cagents browser list` reports them, with their
frames and workers; the person's own pages and other agents' panes are
neither listed nor reachable. Run by the person, it sees every agent's
panes. `Target.createTarget` opens a pane as `cagents browser open` does and
answers with its target once the page starts, and `Target.closeTarget`
closes one. Other commands to the browser itself are refused, as are page
commands that reach past the page to what the person shares with every
page: the clipboard, including the Paste key, the paste shortcuts and the
middle click. An agent may otherwise do with its pages what it could with a
browser it drove itself. `DOM.setFileInputFiles`, `Page.handleFileChooser`
and a dragged drop give a page any file the agent names; a relative path is
taken from the working directory of the session the URL was minted for,
and a path that names no file is refused with why. One session at a time
may set a page's emulation.

What an agent's page downloads is saved in the person's Downloads folder,
under `cagents/` (`~/Downloads/cagents/` unless the desktop names another
Downloads folder), with ` (1)`, ` (2)` and so on added before the extension
rather than replacing a file of the same name; each agent pane may have 16
downloads under way at once. `Browser.downloadWillBegin` and
`Browser.downloadProgress` report each download to the connections that saw
its page as it began and asked for them with `eventsEnabled`, even once the
page closes; the final progress event names the saved file in `filePath`. A
download the person starts in a pane they took over is not reported.
`Browser.setDownloadBehavior` and `Page.setDownloadBehavior` with `allow`
save into a directory the agent names instead, relative paths again taken
from the working directory. Sent on a page session, the setting lasts while
that session stays attached; sent on the browser session, it is given to
each of the agent's pages the connection attaches to, for the pages of the
`browserContextId` it names or of every context. There the page's
suggested name is used as it is, which may replace a file of that name.
`deny` refuses downloads, and `default` or `allowAndName` gives them back
to the Downloads folder, so a tool that expects `allowAndName`'s files
named by guid, as Playwright's `download.path()` does, finds them by
`filePath` instead. Either command applies only to the agent's own pages:
a `browserContextId` must be one of theirs. Text a page copies goes only to the
system clipboard, never to the browser's own, so a page an agent drives
cannot paste what the person or another agent copied in theirs.

While an agent controls a pane, connected or not, the pane keeps running
off screen rather than hibernating, so its page is there to drive. It takes
no input method, and refuses file choosers, permission prompts and clipboard
writes. When the person takes it over, every agent session on it is
detached at once, commands sent on those sessions answer "Session with given
id not found: the person took over this page", and the page shows again
once it is handed back. While the person has a pane, or after its agent
has ended, `cagents browser list` reports it as `about:blank` with no title,
so the agent cannot read what the page shows.

A pane taken over stays in the agent's profile: there, the person is
signed in to the agent's browser profile, not to their own, and should not
sign in to their own accounts. Scripts the agent ran on the page keep
running after the take-over, so the pane warns that they could see what the
person types until the page is loaded anew. Its Reload page button, a
reload, or an address typed in its address bar loads it anew, first
removing the service workers of the page's origin, and of the address's,
and bypassing or emptying the profile's cache. A link click keeps the
warning, as does a reload the browser never starts. Going back or forward
to a page from before that load warns again, since the browser can bring it
back with the agent's code still running, and a popup opened beside a page
that warns warns too. While the person has a pane, its pages, with their
frames and workers, load past every service worker in the agent's profile,
from a popup's first page on, so none the agent registered, on any origin
or later from another of its panes, serves them. A site there works as it
would without its service worker: one meant to work offline doesn't, and
one that needs its worker to run, such as an in-browser development
environment, may not work at all; Open in system browser opens it in the
person's own browser.
Handed back to the agent, the pane uses service workers again. When the
lineage ends, its unused endpoint URLs stop working and its connections close, as do
a session's within a second of the person limiting its approvals.

### Pages in the conversation

A hosted session shows an HTML page in its own conversation with
`cagents artifact show FILE.html [--title TITLE]`. The title defaults to the
page's `<title>`, else its file name, and is kept to one line of 120
characters. Any permission mode may show a page; a person's own shell and a
linked computer's session are refused, because a page belongs to a
conversation. The CLI reads the file, at most 1 MiB, with the caller's own
access, and the daemon keeps an unchanged copy in a private directory,
`artifacts` under the instance's data directory, as `ID.html` beside a record,
`ID.json`, which names the session it was shown in. The store holds at most
2,048 pages and 256 MiB. The daemon refuses new pages at those limits and
clears temporary files left by interrupted writes the next time it opens the
store. On the computer holding the page, you or an agent with Full approvals
can run `cagents artifact remove ID` with the full ID of a page you have
verified no conversation needs. The command removes the saved copy and its
record even when the daemon is stopped. Conversation history may still contain the card.

A native chat draws the command as a card with the page's title and an Open
button, wherever its provider ran it, including in a transcript read back
later. Open opens the kept copy, never the agent's file: in a browser pane
when the integrated browser runs the separate CEF host and links open in
panes, and in the system browser otherwise, since the page is the agent's
and doesn't run in the application's process. A page kept on this computer
opens only when its record has the card's title and size and its bytes are
unchanged; otherwise Open says why. A terminal agent's command
keeps the same copy; its terminal shows the confirmation and the copy's path.

Above its title, the card shows the top of the page: a snapshot, laid out
720 pixels wide and cut at 405 high, in the theme's color scheme, drawn once
the card comes near the view, which the card says while it waits, and kept
in the instance's cache. The page runs
only in the CEF host's sandboxed snapshot role (see
[CEF browser panes](browser.md#page-snapshots)), never in the
application, and only once its kept copy still matches the record. Where that
host isn't installed beside the application, the card shows a snapshot drawn
before, if there is one, and otherwise none; a page that couldn't be drawn
says why beneath its title and still opens. A linked computer's window shows
no snapshot.

With `--json`, `artifact.show` returns the copy as `data.artifact`, with its
`id`, `title`, `path` and `bytes`.

## Reading your channel

`cagents ls --channel` lists the sessions in the caller's channel, or in `--channel CHANNEL`. It includes native chats whose provider has exited, for example after a usage limit, until their card is closed, and lists the most recently active first, with when each conversation was last saved. With `--json` it returns `data.channel` and `data.sessions`, rows as `cagents ls` reports them without the channel, each with `failure` and `active_at` where known. An exited member's `state` is `limited` while its conversation waits for usage, `crashed`, `cut_off` or `failed` where that ended it and it wasn't tried again, and otherwise `exited`; in the first cases the row also has `"exited": true`. `--all` also lists the channel's sessions of automations that answer permission prompts. `whoami` marks the peers that share the caller's channel.

A session its provider refused at an account usage limit is listed as `limited` rather than idle, with the limit as `limit`: its `summary`, the provider's own `reset` wording and, when the account's usage readings date it, `resets_at` (Unix seconds). The daemon judges the limit from the provider's last error. A reading taken after the refusal dates it by the latest reset among the account's used-up windows. The limit lifts when that reset passes, when a reading taken after the refusal shows allowance again, or when the conversation's own next turn is accepted; background subagents still working do not lift it. Without a dating reading, the limit lasts until the conversation continues. A conversation opened again after a restart, whose provider reports no limit yet, is listed as `limited` while it [waits to go on by itself](account-configuration.md#choosing-defaults-from-the-cli), until its usage is due back. Each live session also names its `account`: the provider account it runs on, listed once with its usage status, the allowance left in each window with its reset, and whether that reading is stale. `ls`, `whoami` and `agent status` print both, plain and in JSON. `agent status` also says when the agent's provider is starting, was told to stop, can't be reached, failed and hasn't been tried again, or waits for you to approve something it asked to save or schedule, and what it left running or waits for, such as `A background command is still running: npm run dev`. With `--json` it gives what the daemon knows of the agent as `standing`, and what was left running as `background`. `agent wait`, `agent spawn --wait` and `agent send --wait` say the same, and `agent wait --json` puts `background` on each of its `results`. In the counts of `ls --tree` and `ls --rollup`, agents that crashed or were cut off count as failed. Because agents call them in loops, `agent status`, `agent wait`, `agent spawn --wait` and `agent send --wait` name the account in plain text only alongside a limit, or while its allowance is past the warning mark, used up or signed out, or the provider refuses its ordinary use (once one of the reading's windows has reset, only while another is still past the mark), and name each account once however many runs they print. The app marks a limited conversation's tab and project with an alarm badge.

`cagents transcript SESSION` (alias `history`) reads a page of another session's conversation from the provider's saved history. It supports Claude project transcripts, Codex rollouts (including archived threads), Antigravity transcript logs, and Muse session logs. It names sessions as `cagents send` does. The daemon locates the file from that session's provider, conversation, working directory and account home. Callers name a session. The provider may be running or stopped. Reading grants the same access as listing a session.

Antigravity and Muse pages contain the messages and tool calls the provider committed to its main conversation log. Antigravity's compact log can clip text before cagents reads it. The Antigravity reader lists the planner's tool calls without their outcomes, and it needs a saved transcript log. The Muse reader matches calls to their saved results and may omit a result body that exceeds its read budget.

```sh
cagents ls --channel
cagents transcript 7c0f
cagents transcript 7c0f --before 8ff57ea212
cagents transcript 7c0f --tools --full --json
cagents transcript 7c0f --follow
cagents transcript 7c0f --markdown > conversation.md
```

```text
Session 7c0fba49 (claude, exited), active 12 min ago
Failed: Claude usage limit reached · resets 3pm

[user]
  The login test fails one run in ten; find out why.

[tools] Run ×9, Read ×4, Edit ×2; edited tests/login.rs, src/auth.rs

[assistant]
  The session cookie expires during the retry loop. I extended its lifetime in the fixture and ...

hint: `cagents transcript 7c0f --before 8ff57ea212` reads the page before
```

A page holds the last `--limit` messages (10 by default, at most 200): user messages, assistant text, messages delivered by other sessions and reports from subagents. Notices between them, including Claude's compaction summaries and Codex's compaction markers, come along. Each run of consecutive tool calls folds into one line with counts, failures and edited paths; `--tools` lists every call with clipped output instead. Messages are clipped to 2,000 bytes and notices to 600, with the omitted size shown; `--full` keeps them whole, except that a Codex command's output is kept to 64 KiB, and that a message or tool output too large for a page, which carries at most 512 KiB, is cut, with the omitted size shown. The page lists oldest first, so the newest message is last. Each entry's text is indented under its label, so text that quotes another transcript cannot read as an entry. A failure is summarized in one line. A listing of one channel, and a transcript's heading, show only a session's own title, never its channel's. Its last line, when older messages remain, gives the command for the previous page with the same options. Its `--before` cursor is the first ten hexadecimal digits of the SHA-256 of the oldest entry's ID, which stays valid as the conversation grows; the provider's IDs share long prefixes, so a prefix of them would not do. `--before` also takes an entry ID. `--json` returns the session as a listing's row, the entries oldest first and `earlier`, the cursor for `--before`, which `--fields` keeps beside the selected entries. Each entry is named by its cursor and has a `kind` (`user`, `assistant`, `message`, `report`, `notice`, `tool` or `tools`) with what that kind carries, and `at` when the daemon saw it or the provider recorded it; `omitted` counts the bytes clipped from its `text`. A forked Codex thread includes the history it replays from its parent; Codex's own instructions and environment context are left out. Reasoning never appears, and tool output appears only with `--tools`. A provider CLI in a terminal is read from the conversation it is resuming or was last seen in, which also names it. After the agent exits, its conversation stays readable, whether the terminal started the agent itself or someone typed it into a shell, until cagents recognizes another agent in that terminal, the terminal is retired or, for an agent typed into a shell, the daemon restarts. When a conversation has since gone on in another session, its ID names the running one. Antigravity's conversation is the one whose presence lock it holds. Before an agent has a conversation cagents can identify, such as before its first message, the refusal says so. When a refusal comes from a daemon of another build than the command's, it also says so. Omp conversations cannot be read yet.

These options show a part of the conversation instead of its last messages. They combine with each other and with `--tools`, `--full`, `--json` and `--fields`:

- `--since WHEN` and `--until WHEN` keep what was said in between, both ends included. `WHEN` is how long ago (`30m`, `2h`, `3d`), a time (`14:00` is the last time the clock said so, `2026-12-30 14:00`, or one with an offset) or an entry ID. `--since` without a number of messages shows all of the stretch that fits in 24 KB, the newest of it when it doesn't.
- `--from WHO` keeps what one party said: `person` (also by `cagents send` from their own shell), `agent`, or another session by its name or ID.
- `--grep TEXT` shows where the messages contain the text, whatever its case. Each match is a line with its entry ID, its time and up to 200 bytes around the match, for the newest 20 matches or `-n` of them. `-C N` shows each match with N messages on each side instead, each under its entry ID, matches marked `>` and a `--` where messages are left out. With `--tools` it also searches commands and their output. `--regex` takes the text as a regular expression, in which `^` and `$` match at each line and `(?-i)` minds case. Notices, such as compaction summaries, are not searched: they repeat what was said elsewhere.
- `--first N` shows the oldest N messages, or matches, instead of the newest.

```sh
cagents transcript 7c0f --from person -n 1        # what the person asked last
cagents transcript 7c0f --since 30m               # the last half hour
cagents transcript 7c0f --grep 'retry loop' -C 2  # where it was discussed
cagents transcript 7c0f --since 8ff57ea212 --first 10  # on from an entry
```

The daemon reads back from the end and stops once it has what was asked for, so recent parts take no longer than a page. A search that takes more than 15 seconds stops and says how far back it got. Whatever is left out, the last line gives the command that goes on. With `--json`, entries shown around matches have `matched` where they are one, `earlier` is the cursor for `--before`, `later` the next entry after `--first` when there are newer ones, and `out_of_time` with `reached`, in Unix seconds, says that the read stopped early. A background service older than these options refuses them, naming the update; it still shows pages.

`--follow` (`-f`) prints the newest page and then each entry once the provider saves it, reading every two seconds, until the provider exits or the session is closed. While a turn runs, the calls that end the page are held back until they finish, or until a message follows them. With `--json`, or `--fields`, each entry is printed as a line of its own, and a last line in the usual envelope says how it ended (`data.ended`: `exited` or `closed`).

`--markdown` prints the whole conversation as a Markdown document, with messages in full, or its last messages with `--limit`. `--tools` adds each call with its output. With `--json` the document is `data.markdown`.

## Messages between sessions

Any session, or the user from their own shell, can leave a message for another live session. The message is addressed to the recipient's lineage, so it still arrives if that session is relaunched or recovered before reading it.

```sh
cagents send 7c0f 'I am refactoring src/auth.rs; hold edits there until I report back'
cagents send parent 'Blocked: the staging credentials are missing'
cagents ask 7c0f 'Which branch are you on?' --timeout 300
cagents reply 9a41 'main'
cagents inbox
```

- `send SESSION` accepts an open agent's exact name or at least four characters of a session, lineage, or agent ID. If several owners use the name, the sender's own agent wins. If the name remains ambiguous or also matches an ID prefix for a different recipient, use the intended recipient's full ID. The literal `parent` addresses the session that started the caller, or the user when the user's CLI started it. Use an ID to reach an agent named `parent`. A session cannot message itself.
- A chat inactive for longer than its provider keeps its cache rereads its whole context for the next message. `send` leaves nothing for one with over 100k tokens and exits **6**; `--anyway` sends it. With `--json`, the error's `kind` is `asks_first`, and its `details` have `sent` (false), `session`, `inactive_seconds` and `context_tokens`. Where neither the provider nor the chat's own requests say how long the cache lasts, this takes a day of inactivity. `ask`, `reply`, and what a person writes in the app or on a phone are always sent, and so is a `send` to an older background service.
- `ask` sends a question and waits for the reply, 90 seconds by default and at most an hour. Until then the reply is held for the waiting command rather than delivered to the asker's conversation; once the wait ends, a later reply is delivered like any other message. A question to a lineage with no live session does not wait, since no one can answer it yet. `reply MESSAGE_ID` answers a message the caller received, by its ID or at least four characters of it; only the recipient's lineage may answer it, and `--wait` waits for the answer in turn.
- `inbox` prints a batch of the caller's oldest undelivered messages and marks received messages read. A batch contains up to 64 messages and fits within one reply; repeat `inbox` to drain larger queues. `--all` lists the 50 most recent, delivered or not, and marks them read. It prints those this read newly received whole, last; of the others, the 20 newest, each as its first two lines, after a line counting the earlier ones. `--limit N` shows N of them (0 for all), `--full` shows them whole, and `--json` lists all 50 unless given `--limit`. `--wait` blocks until a message arrives. Messages to the user are read this way from a shell outside cagents. If a receipt cannot be confirmed, a received message may appear again with the same ID.
- An agent blocked in `cagents agent wait`, or in `spawn`/`send --wait`, is mid-turn, and its provider would hold a message until that command ends. Its wait therefore also returns when a message arrives for it, prints the message, and marks it read; the agent answers and waits again. A child can thus `ask parent` while its parent waits on it. The user's own shell has no such turn, so its waits are unchanged. With `--json`, a wait reports `ended_by` as `runs`, `messages` or `timeout`; only `runs` means the runs are ready.

The daemon's courier gives a live native conversation every message waiting for it, oldest first, as one prompt once the conversation is idle: ready, not working, and not waiting on a question or approval. In Claude, Codex and Antigravity chats, messages from other agents and the user go into the running turn instead, also when that turn answers a run. The run stays whoever's started it, and its result is still what the agent says in that turn. While the turn waits on a question or approval, or the provider has yet to take an earlier message, new ones wait for that. For two seconds after a session read its inbox they stay there, so that one that waits on it finds them. Messages from cagents itself always wait for the turn to end. Each message keeps its own framing, with its sender, subject and ID, and settles on its own; a prompt carries at most 256 KiB of messages, and the rest wait for the turn it starts to finish. The app shows the prompt as one delivery listing each message. An agent cagents hosts takes a message as a run of its own when it is idle, when its provider takes none during a turn, or when the turn ends before the provider had the message, one per run, until a person takes it over by sending it a prompt. While a run of it goes on, a question whose sender waits for the answer, and anything a child of its own sends, stays in its inbox, where it ends the agent's `cagents agent wait`; unread by the end of the run, it becomes a run too. `cagents agent send` is always a run of its own. While its window holds a follow-up the person wrote, a new message waits behind it as a message, and a message already queued as a run waits too. The courier never stops a turn, and what the person wrote during one goes first: it neither starts a turn nor adds to one while the provider holds a message the person queued, and while a window holds follow-ups the person wrote for a provider without a queue, it waits up to 20 seconds for the window to send them, or as long as [a turn a usage limit stopped](account-configuration.md#choosing-defaults-from-the-cli) gives way to them. If the conversation refuses the prompt, usually because a person's own prompt reached it first, the messages return to the queue. Delivery is at most once: a prompt the conversation took but did not acknowledge in time, a provider that rejects a turn after accepting the prompt, or a daemon that stops between claiming a message and prompting leaves the message marked delivered rather than risk a second prompt. A session running in a terminal, such as a provider CLI, is never prompted, as typing into its terminal could clobber what a person is writing there; it reads its messages with `cagents inbox`, or takes them through its provider's hook as [Messages in a terminal](#messages-in-a-terminal) describes. A message to a lineage with no live session waits for the next one to start.

The courier does not prompt a conversation stopped by a usage limit. Its messages stay pending until the limit lifts, and the courier looks again when a dated limit resets. A Claude or Codex agent that can [go on under another account](account-configuration.md#choosing-defaults-from-the-cli) with usage left is the exception: it takes messages as if no limit stopped it, and moves as it starts on one. For any other recipient, `send` and `ask` say so beneath their `Sent` line, and give the recipient's session and the `notice` in JSON. That session's `state` is `Approval`, `Question` or `Plan` where its provider says what it waits for (permission, an answer, or a review of its plan), and `Waiting` where it does not. `ask` does not wait for such a recipient; a later reply arrives as a message. `agent send` accepts a prompt for a limited agent and adds a `notice`. A Claude or Codex agent is sent it at once: if the limit still holds, the daemon has the run go on under another account or once there is usage again. An agent of another provider, or one a person took over, is sent it once a known reset passes, and until then the run is `Accepted`; when the reset is unknown it is sent at once, since a new turn shows whether the limit still holds. A prompt runs after what the agent already has: a run the daemon holds to finish later, a turn of a person who took the agent over that a limit stopped and that goes on by itself, prompts that wait, and messages sent to it earlier, which become its runs first.

A Claude or Codex agent's run that a usage limit stops returns to `Accepted` until it can [finish on another account, or on its own once that has usage again](account-configuration.md#choosing-defaults-from-the-cli). That can take hours, and the run outlasts a restart of the daemon or the computer. `agent wait` keeps waiting for it, `agent interrupt` cancels it, and a person who writes in the agent's conversation ends it. So does a message the person lined up there before the limit, once their window sends it. While its conversation is hosted, `agent status`, `agent wait` and `sessions` say when it goes on, as the `resets_at` of its `limit` with `--json`, where that is known. If the run can't go on, it finishes as `Failed` with the provider's limit in its result, as does one whose usage was back for more than a day before the daemon could carry it on. A prompt queued behind the run then goes as one sent now would.

For a live terminal running a provider CLI, unread mail creates separate **Session messages waiting** attention in the app. Desktop delivery follows the existing Waiting notification preference and focus policy. The alert contains only fixed instructions: no message body, sender title, directory, URL or authority token. Opening it resolves the current, unambiguous terminal for the recipient's lineage and focuses only an open pane with the same launch and live host proof. A closed, replaced or ambiguous recipient leaves the inbox unread and reports that it is unavailable here. It never types into the PTY, prompts the provider, or starts a daemon.

Notification acknowledgement and mailbox receipts are independent. Focusing or dismissing an alert leaves messages unread; `cagents inbox` reads them explicitly. Arrivals coalesce per lineage without replacing lifecycle or review attention. A new message can reactivate dismissed inbox attention; repeated reconciliation, partial reads and daemon restart preserve the same arrival identity and dismissal. Held ask replies become alert-eligible when their hold ends, while older available mail remains eligible. A held reply that was explicitly read before release never creates an alert later. Releasing an earlier queued hold is not a new arrival: dismissing a later coalesced alert also covers earlier queued replies, so their release does not redisplay that alert. When all pending mail is read, delivered or expires, obsolete inbox attention is retired. An offline lineage keeps existing attention but receives no new desktop alert until one live provider terminal owns it; native chats retain their idle prompt delivery.


### Messages in a terminal

Claude Code, Codex on a cagents-managed account, and Antigravity can take session messages into a turn through their provider hooks. Claude Code and Codex take waiting messages when you submit a prompt, after a tool call, or when a message arrives in time to continue a finishing turn. Antigravity checks before each model call and when a turn finishes on its own. A cancelled Antigravity turn stays stopped. An idle agent waits for its next turn.

The daemon gives each message to the terminal's own foreground agent at most once. It frames the message with its sender and a command to reply. A message the hook took stays marked delivered, even if the provider stopped waiting before it received the answer. `cagents inbox --all` includes delivered messages.

After the terminal's agent runs the hook, the sender sees **Queued**. A working agent takes the message at its next hook, while an idle agent still raises **Session messages waiting** in the app. Until the agent proves its hook runs, the receipt says **In inbox**. Codex's first hook runs when its first turn begins. A plugin disabled in a running agent can retain its proof until that agent exits. If Antigravity misses a turn-end report, pending mail can raise an inbox alert after 30 minutes without another model step.

Claude Code loads a cagents plugin for the terminal launch alone. It can still load your other plugins and settings. Codex uses launch options that trust only the four cagents hook commands for a managed account, including accounts that share their configuration with the system login. A launch that supplies its own Codex hook overrides keeps them. The Antigravity plugin is installed at `plugins/cagents` in `~/.gemini/config` or in the `config` directory selected by `--gemini_dir`, beside the [bundled skill](#delegation-and-bundled-skill). Use Antigravity's `/plugin` to disable it. Hook calls wait up to 1.5 seconds for the existing daemon to answer, and the provider carries on if it cannot answer.

A delivered message is a prompt framed for the agent:

```text
[cagents message from session 3e81d0aa "Fix flaky login test"]
I am refactoring src/auth.rs; hold edits there until I report back
[Reply in a shell: cagents reply 9a41c2e7 "…"]
```

What the session that started an agent asks of it is headed `task` instead, and
ends by saying who reads the answer:

```text
[cagents task from session 3e81d0aa "Fix flaky login test"]
Check whether the token refresh test still fails
[Your final answer goes to them]
```

These lines stay in the agent's context with every prompt, so they are short.
Each prompt still carries all of them, since a compaction may have dropped the
one before. A chat whose helper predates this wording gets the earlier, longer one
until it is reopened.

Before submitting a courier prompt, the daemon records a keyed digest of its text
and recipient session ID, with the message boundaries for a batch. The app and
`cagents transcript` use that record to show the sender and body when the provider
echoes or replays the prompt. A copied prompt stays plain text in an unrelated
cagents session. A verified successor can read its predecessor's mail in shared
history. The digest authenticates delivery to that cagents session and leaves the
recipient to decide how to act on the sender's message.

These records live beside the workspace registry and survive mailbox pruning
and registry rollback. A rollback below workspace schema 33 can discard some
predecessor links, so a later upgrade may lose attribution for mail inherited
through those links. Older binaries need the inline seal and can show newer
prompts as plain text. Mail to a retained helper from an earlier release keeps
its inline seal until that conversation is reopened with a current helper.
Current binaries still verify old inline seals in saved histories, including
their original cross-session behavior. A caller without a
daemon-issued capability speaks as the user.

A message body is at most 64 KiB, and a lineage holds at most 64 undelivered messages. The user reads messages only when they choose to, so the cap there applies to each sender separately. The courier deletes messages 30 days after they were sent, checking hourly. The daemon registry keeps messages from schema version 5.

## Console surface

`--surface terminal` creates a real hosted terminal running a cagents console over the same native provider actor. It does not launch another provider process and does not emulate the provider's stock TUI. The console prints what the agent said and one line per finished step, plus a line for any step still running after a few seconds; command output, tool payloads and delivered reports are left out. It also prints run outcomes with their token usage, approvals, and questions. A line appears once it is complete, and a step that finishes after later text was printed appears as one new line, so the transcript is not reprinted.

- Ordinary input submits a new durable run.
- `/interrupt` requests interruption through the native adapter. It refuses an interruption that would stop running background subagents; `/interrupt --including-subagents` permits that wider impact, and also stops subagents that would otherwise be left running. A successful interrupt takes the agent over; a refusal leaves its owner in control.
- `/answer REQUEST_ID ACTION [ANSWERS_JSON]` answers only the explicit displayed request/action. The optional JSON is an array of `{"field":"FIELD_ID","values":["VALUE"]}` objects. Unlike `cagents agent answer`, a person's answer here takes the agent over, except when it answers a request that can grant the agent something, such as a tool approval, which a limited owner can't give itself. You may give every answer the request offers, also one that is kept for later chats, such as **Always allow**, and one that Codex marks as one a person has to decide.
- `/quit` detaches the console; the provider remains hosted.
- Closing the terminal card follows normal active-work confirmation and retires the exact paired actor.

What the console sends counts as yours when it comes from the console process that cagents started, and no agent typed in the line. The agent and its commands hold the same session token as the console, so the daemon goes by the process the kernel names for the connection. Anything else that uses the token acts as the agent: unless it has full access, it may only refuse what the agent asks for, and can't change the agent's permission mode. Once an agent with full access has typed in the console, what the console sends gives only the answers that agent may give with `cagents agent answer`, and doesn't take the agent over. That ends by itself: after a second or two, longer while many lines wait, the next line you send still counts as the agent's, as it may have begun with what the agent typed, and those after it are yours. If you or the agent typed a line break before that, it happens a second time. If cagents refuses an answer for that, send it again in a moment. A console that was still open from before cagents restarted counts as one an agent typed in too, for about a minute and the first line you send after that, and then the same once more.

A console lasts as long as the provider process it was opened with. When a usage limit moves the agent to another account, or a prompt or a run that goes on by itself reopens the agent after its provider ended, by itself, with cagents or with the computer, cagents opens a new console, and the card that showed the old one shows it. While the old console or the provider may still run, nothing is started in its place, and the agent says what to do. Until then the card shows the agent's conversation, where you can read and write as in any chat. The same goes for an agent whose cagents was killed between the two consoles: it is taken over without a console, and its next prompt opens one. The old console's scrollback goes with it; `cagents transcript AGENT` has the whole conversation. After the computer restarts, `cagents resume` and `resume_sessions_after_reboot` reopen such an agent as they do a chat, and its next prompt opens a console. They leave alone one whose console no pane showed, and an automation's run, whose pane keeps its last output: only its next prompt reopens either. Until the computer restarts, only a Claude agent can go on after its provider ended by itself or was killed together with cagents; after a restart, every agent can.

## Delegation and bundled skill

Fresh hosted sessions receive a daemon-issued, session-bound capability in `CAGENTS_AGENT_AUTHORITY`. It is transient process context, omitted from public recipes and redacted in diagnostics. Agents use the same CLI commands as people, but can only inspect/control children created under their live, proved session. A CLI outside hosted sessions can act for the person in a separate root scope. Passing a parent ID never grants authority. Do not copy, print, unset, or fabricate capabilities to bypass that scope.

A session's children belong to its lineage, not to its process. A successor joins the lineage and keeps control of the children when the session is relaunched in its card, recovered after a crash, reopened after its native owner's close was proved, recovered under another account, or converted between chat and terminal. It joins only if no other session of that lineage is still running, which account recovery, reopening and conversion prove for the session they replace by stopping it first; otherwise, as with a rival relaunch of a live session, it starts a lineage of its own, and the daemon logs a warning. Each successor joins the lineage of the exact session it replaces, so a rival's own agents pass to its successors in turn; a relaunch that failed to start passes on the lineage of the chain's first session. Resuming a closed conversation from history, continuing in chat one whose terminal agent has ended, branching a conversation, or cloning a pane starts a new lineage, except that a Codex conversation kept by its native server keeps its lineage. The lineage is recorded before the successor starts and never changes afterwards. Every live session of a lineage controls its children; the check above keeps that to one session at a time. A delegated agent's `owner` names its lineage, which is the ID of the session that began it and may no longer be live. Chats replaced before this release cannot be traced to their original lineage. The daemon registry records lineages from schema version 4, and the application state records each relaunched terminal's predecessor from schema version 11; an older cagents refuses to open either.


A session has no limit of its own on open agents: they share the daemon's [room for chats](native-chat-capacity.md) with every other chat, and how many run at once is limited as [Concurrent runs](#concurrent-runs) describes. An agent holds at most 64 prompts that wait for its current run. Delegation depth is limited to 8. Close finished conversations when they are no longer needed. Explicit retirement revokes the issuing capability; proof-changing adoption must validate the retained exact session lineage.

The packaged `cagents` skill teaches this CLI workflow, and when to prefer the provider's own subagents and tasks over a separate hosted session. Before a new provider/terminal process starts, cagents installs it without replacing user content and prepends the matched CLI directory to that child's PATH. Claude uses the selected `CLAUDE_CONFIG_DIR/skills` (or `HOME/.claude/skills`); Codex, OMP, Muse, OpenCode and Mistral Vibe use `HOME/.agents/skills`; Antigravity uses `skills` in its configuration, `HOME/.gemini/config` or that of the home `--gemini_dir` selects, beside its plugin. Installation occurs under the account launch lease and never recreates a removed selected home.

Existing identical content is reused. An unedited copy of an earlier bundled revision, recognized by its SHA-256 in a recorded allowlist, is upgraded by an atomic rename in the same directory when the file is a regular file and neither it nor its `cagents` directory is a symbolic link. The provider root and its `skills` directory may be links, for example into a dotfiles repository. Any other content, including user edits and a linked `cagents` directory or `SKILL.md`, is preserved and reported with its path only in explicitly enabled local debug output. A hard-linked `SKILL.md` is also preserved. The allowlist is append-only and ends with the current bundle; a unit test fails when `assets/skills/cagents/SKILL.md` changes until its new hash is appended.

A personal `cagents` skill takes precedence over the bundled fallback. Managed Claude accounts link their skill directories to the system home, and Codex uses the process home’s shared `.agents/skills`, so edits to personal skills remain shared across accounts. At launch, managed Claude homes that predate the personal skill directory adopt its live link if their local skills directory is absent, empty, or contains only recognized fallback bundles; account-specific skills and existing links are preserved.

Launch also removes the retired `cagents-agents` bundle only when its directory contains nothing but a regular, single-link `SKILL.md` matching a recorded legacy hash; edited copies, links, and additional resources are preserved. Provider discovery opt-outs still apply.

These locations follow the providers' documented skill discovery: [Claude skills](https://code.claude.com/docs/en/skills), [Codex skills](https://learn.chatgpt.com/docs/build-skills), and [OMP skills](https://github.com/can1357/oh-my-pi/blob/main/docs/skills.md). The same installed instructions appear in cagents' native filesystem skill catalog and provider terminal sessions.

## Output size

The CLI's main readers are agents, which pay for its output in context. Its
human output therefore keeps to what the next step needs: shortest unique IDs,
one project line rather than a path per row, and one `hint:` line naming the
likely next command. Size is measured in BPE tokens rather than bytes, because
IDs, hashes and JSON punctuation cost two to three times as many tokens per
byte as prose. To
compare a change's output before and after, run it under
`scripts/output-tokens` (see
[Output agents read](development.md#output-agents-read)).

## CLI compatibility changes

Agent waits now always return `data.results`, including a single handle; consumers
that previously read `data.agent` / `data.run` for a one-handle wait should read
`data.results[0].agent` / `data.results[0].run`. Each result includes an `outcome`;
a run still active when `--any` returns has `pending`, while an active run at the
deadline has `timed_out`. Waiting commands now return the nonzero exit codes
above while retaining their normal JSON success envelope and last known results.
The envelope's `ok` means the command was processed; use the exit code or
`data.outcome` to determine whether the work completed successfully.

If the deadline expires before a run’s first status arrives, `agent wait` keeps
any statuses already received and reports the unread IDs in `data.unresolved_runs`.
Spawn/send retain their durable acceptance when that first status is unavailable.
No run outcome is invented from missing status evidence.

## Reads without startup

Add the global `--no-start` flag, or set `CAGENTS_NO_START=1`, when a read should
connect only to an already-running daemon. Missing local and selected-device
daemons produce a `daemon_not_running` error instead of starting services.
Transport failures remain errors and are distinguished from daemon absence.

`cagents daemon stop` never starts a daemon. When the selected daemon is absent,
it exits successfully; JSON output contains `data.state = "already_stopped"`.

## Shell completions

Generate completions from the installed command grammar. This does not contact
or start a daemon:

```sh
cagents completions bash > ~/.local/share/bash-completion/completions/cagents
cagents completions zsh > ~/.zfunc/_cagents
cagents completions fish > ~/.config/fish/completions/cagents.fish
```

Create the destination directory first. Bash and fish load their completion files
through the usual shell setup; add `~/.zfunc` to zsh's `fpath` before `compinit`.
Elvish and PowerShell scripts are available with `completions elvish` and
`completions powershell`. Regenerate after upgrading the CLI.

Automation definition and history pages accept `--limit` from 1 through 100;
values outside that range are refused. For definitions, pass the last returned
UUID as `--after` to request the next page.

Saved command lists (`command list`, `command history`, `command proposals`)
and Linear collection commands read 20 rows, or 50 with `--json`, unless
given `--limit`. A page with more after it ends with a hint naming the whole
command that lists the next page, filters and `--limit` included.

Linear collection commands use the same plain tables and explicit empty states.
Their `--json` payloads retain the original API fields and pagination metadata.
An issue's title, a comment's body and an attachment's title are cut so each
row fits on one line; `--json` has them whole.

Listings with path columns (terminal directories, snapshot worktrees, channel
repositories and checkouts, command run projects) show a path under the home
directory with `~`, and when a row would still be wider than the line, cut
paths from the start, so each keeps its last directories (`…/repositories/notes`).

Session directory tables abbreviate session and agent IDs and name a shared
project once; see [Finding other sessions](#finding-other-sessions). Session
and whoami JSON retain their original directory metadata.

## Work board, issues, automations and Linear

What these commands report as JSON, and the rules a script that calls them needs.

### The Work board

`cagents work` is short for `cagents work ls`. With `--json` it lists the same cards the text does, so `--limit 0` reports every one. It returns the scope it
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
Its `holder` is the [session that holds it](user-guide.md#who-holds-a-card): `id`, `provider`,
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
[problems](user-guide.md#problems-go-back-to-the-agent): a `label` in words, and `needs_you`
when nothing more happens without you.
`--fields` names the fields of each card to keep and prints only the cards,
each with every field named, even one the row would leave out, and
`data.omitted`; with `holder` among them, also `data.reading_holders` and
`data.holders_unavailable` where some holders can't be known yet. It implies `--json`; an unknown field is refused with the list
of valid ones.

With `cagents work show PR_OR_CARD --json`, `data` has the `project`, `branch`,
`worktree`, `column` and
`pull_request` (with its `url` and `state`, unless GitHub didn't give them), the
`holder` and the `others`, each a session as a card's `holder` reports it, and
the agents only `in_worktree`, with `relation` `me` on the caller's own.
`last_action` can also be `checked_out`, `updated` or `reviewed` there.
`reading_holders` marks an answer from a daemon that is still reading what earlier
sessions did, and `forge_error` says why GitHub could not be asked. When GitHub
never said which pull request it is, sessions that worked on it can be missing,
which `holders_incomplete` marks.

The default branch that cards compare against is what `upstream/HEAD` (a fork's
parent) or else `origin/HEAD` points at, falling back to `origin/main`,
`origin/master` or a local `main` or `master`. A card's last activity is the
newest of its own head commit (a branch still at its base has none of its own),
its newest changed file and the last time an agent worked in it.

### Finished issues

With `cagents gh issue-status N... -R OWNER/REPO --json`, `data.items` has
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

### Automations

`cagents automation list`, `history` and `audit` read 20 rows, or 50 with
`--json`, unless given `--limit`, and a page with more after it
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

`automation create` and `automation propose` fill in what a definition leaves
out: `target` is the folder they run in, or the one of `repository` and
`directory` that is named; `surface` is `"Chat"` and `session_mode` is
`"fresh"`. Their `--help` shows the shortest definition. With `--device`, name
the target. `automation edit` replaces the saved definition, so it fills in nothing. A field
automations don't have is refused, as in a saved command.

With `"session_mode": "reuse"`, `"reuse_minutes": 30` starts a new
chat once the last run finished 30 minutes ago, from 1 minute to 30
days; leave it out to keep the chat for as long as it stays open.
If the provider exits with a failure in the middle of a run, the run is `failed`
and the next one opens the same chat again. After two such runs in a row the
automation is paused, and `blocked` says why; close the agent and enable it again
to go on in a new chat.

To answer permission prompts instead of running on a schedule, replace `schedule` with
`"permission_prompt": { "scope": "everywhere" }`, or `"project"` for the
definition's own project only.
`"steward_queue": { "scope": "project", "at_once": 1 }` starts it on the steward
queue in the same way. `"extra_triggers": [...]` holds up to 16 more triggers of any
kinds, each written as the first one is. `cagents bot triggers ID --json` gives every
trigger with its ID, and `bot add-trigger`, `edit-trigger` and `remove-trigger` change
one without writing the others. A definition you edit whole keeps the IDs in
`trigger_ids`, in the order of the triggers; without them, triggers that stayed the
same keep theirs.

`reasoning_effort` is optional: omit it, or use `null`, for the provider's
default, or name a level the model offers, such as `"low"`. The app's
**Reasoning effort** picker lists the levels of the chosen model.

An omitted or `null` `account` is **Auto**: each run's account is chosen as it
starts. `cagents automation run` says which account a run went to and why. Name
an account to keep every run on it. `cagents automation show` prints both
`revision` and `execution revision` in text, and with `--json` lists
`"account_chosen": true`. An automation saved before Auto was offered lacks it.
Editing one leaves it so while the definition names the same account; add
`"account_chosen": true` to keep every run there.

`cagents automation run-now` answers once the firing is accepted and does not
wait for it to end. It exits 0 when the firing is accepted, active, finished, or
skipped, and exits 4 (with `data.outcome: "failed"` in `--json`) when the firing
is already `failed`, `interrupted`, or `cancelled`: it could not start, or a retry
with the same `--request-id` finds it ended so. A firing that fails later still
exits 0; `cagents automation run FIRING_ID`, with `data.firing.id`, shows how it
ended. For an automation that answers permission prompts there is no firing to
name yet: it takes the prompts waiting now, and `data.answering` says, as for
`automation session`, what each session's prompts are waiting for. It fails while
the automation is paused or no prompt it can answer waits.

A proposal's defaults are resolved when the request is prepared, and approval
verifies the account, where one is named, the directory and the channel again.
Reusing a request ID returns the same definition and receipt; use a new ID for
changed settings. After a wait ends, `cagents automation proposal UUID --wait`
resumes reading that chat's request.

`cagents automation export` prints a [shared file](user-guide.md#share-automations-as-a-file),
which `import` reads back; `--json` has it as `data.file`, and with `--output`
`data.exported` lists the IDs written. What to know of the file before sharing it
goes to standard error when the file itself is the output. `data.failed` has the
`name` and `error` of each that couldn't be exported, and it then exits 4. The file has a `format`, a `version` and
`automations`; `import` refuses a version or a field it doesn't know. With
`--json`, `import` gives the added ones as `data.automations`, the rest as
`data.failed` with a `name` and `error` each, and `data.request_id`. It exits 4
if any failed. Repeat it with that `--request-id` and the unchanged file to add
only what is missing; `data.imported_before` has the `name` of each the person has
since `changed` or `removed`, which is left as it is.

`cagents automation audit` returns one receipt for each committed change:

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

### Linear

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

JSON uses the regular CLI envelope: `{ "ok": true, "command": "linear.issue",
"data": ... }`; errors go to stderr and return a nonzero exit code. Mutations
are attempted once. A `linear_write_unconfirmed` error means the remote write
may have succeeded: inspect its `details.writeContext` and read back the issue,
comments, or attachments before retrying. Create/comment/relation commands
accept `--request-id <uuid>` for reconciliation; this identifies the created
object, rather than promising automatic retries. GraphQL partial responses are
errors, and rate limits are reported without automatic retries.

## Terminal inventory output

`cagents terminal list` shows running terminals with a header, observed native
terminal titles and working directories. `--all` includes retained non-running
entries; `--exited` selects entries with a recorded exit. Missing exit evidence
is shown as “relaunch available”, not inferred to mean hibernated or successful.
Titles stay unknown until the daemon observes a terminal title event.

List JSON now uses a metadata-only `data.terminals` array with `id`, `state`,
`title`, `attached`, `program`, `working_directory` and `exit` fields, plus the
sampled daemon `proof` once at the top level. State names are snake_case.
Scripts that previously read `data.terminals[].session.id` should read
`data.terminals[].id`. Launch recipes and recovery descriptors remain
available through `cagents terminal show ID --json`; list output omits them.
No `--json` output includes a recipe's `environment`, whose values can be
credentials; its `unset_environment` names remain.
