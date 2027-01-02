# Configuration for additional accounts

cagents uses the accounts you are already signed in to in `claude`, `codex` and
other agents. You can add more for Claude, Codex and Antigravity, and choose one for
each new chat.

## Add an account or sign in

1. Open **Settings → Accounts** and choose **Open Accounts**.
2. Press **+** (**Add account**), then the agent, and finish signing in the way
   it asks. An agent that isn't installed says **Install**, and pressing it
   installs it.

Codex signs in through your browser. To sign in on another device, choose **Use a
code instead** in the new account's row. cagents uses a code by itself where the
browser sign-in is taken, and for accounts on another computer.

To add an agent's folder that you already have, choose **From a folder…**. Press
one that cagents found in your home folder, or give the path and choose **Add**.
cagents tells the agent by the files it leaves there as it runs, never by the
sign-in itself, and asks you only when that isn't clear. On another computer it
always asks.
The folder stays where it is, and removing the account leaves it there.

If a new account's sign-in doesn't finish, its tab offers to try again; closing
the tab cancels it. If cagents can't check who signed in, or can't save the
account, its row in the list has **Try again**. You can also leave it: cagents
checks again when it starts, once an hour has passed since the sign-in began.

With more than one account for an agent, its new chats have an account menu under
the message box.
To sign in to an agent that **Add account** doesn't list, use its own command in a
terminal.

Cagents asks Muse whose account it is signed in with, and OpenCode which services
it is signed in to. Muse's account is then named by its address, and OpenCode's by
those services, such as **Anthropic, OpenAI +2**, with all of them in its tooltip.
Without an answer, as with an API key for Muse or any sign-in for Mistral Vibe, the
account is called **Own login** until you rename it in the Accounts pane.

An account that needs it says **Signed out** in the same list, with **Sign in
again** beside it.

The Accounts pane creates a separate provider home for every added login.
Existing system and linked homes are left unchanged.

## Reading usage from the CLI

```sh
cagents account list
cagents account info --json
cagents account info --provider codex --json
cagents account info codex/system --refresh --json
```

`account list` gives one row per active account, and `--archived` adds the
archived ones, each marked as such. A provider that isn't installed and has no
account is named below the rows instead, and in `not_installed` with `--json`,
which keeps its row. A row has the account's plan, what is left
of the window that limits it most, and when that window resets. As in the app,
that is a window of the whole account; one model's own allowance is shown only
where the account has no other, since the account still runs every other model
without it. An account that is out shows the window whose reset gives it usage
again: the last of the windows it used up, or, where each model has its own
allowance, that of the first model to be back. An account the provider refused
while its figures showed some left reads `limited`. `account info` gives every
window, reset inventory and extra usage. Both read account registry metadata and the usage observations the
selected daemon already has. Neither signs in, inspects credential files, starts a provider chat, or probes
providers by default. OMP allowances come from its bounded, read-only
`usage_history` query. The human output gives times relative to now, with the
local time of each reset; `--json` uses the normal stable CLI envelope and
includes each account's ID, provider, registered and observed identities, the
plan as the app names it (`plan`) beside the reported fields it comes from,
allowance windows, credits, source, observation time, age, and stale/reset
indicators. Reset inventory includes each grant's scope, count, expiry where
reported, and whether it can be used now.

`--refresh` needs one account, named by email, label or ID, and reuses that
provider CLI's isolated usage probe. It requests usage, without submitting a paid model turn.
A busy or failed probe retains the previous observation and reports the reason.
So does a check in the app, **Try again** included. The check after a sign-in
shows only what it could read, since earlier figures may be another login's.
OMP uses its recorded usage and does not support this probe flag. Account IDs
are distinct from email addresses: two homes can report the same email without
becoming the same configured account. A changed observed login is reported
separately from the registered identity.

### How the figures are worked out

Claude plan badges prefer the profile's reported display name. A matching-family
reported tier adds its multiplier, such as Max 5x or Max 20x. A legacy Max tier
never renames Ultra or another reported plan. Without a display name, badges
use the CLI subscription label and any matching reported tier. Unknown plans
retain their names; there is no plan table. The raw rate-limit tier is also
available in details and tooltips. Allowances use reported usage windows,
without converting a plan name or multiplier into hours of model work.

Inside a live cagents session, the report includes the caller's latest reported
context occupancy and the account selected by the session's captured execution
environment. Missing execution metadata or API credential overrides leave the
subscription account unknown.

The JSON caller's `context_remaining` and `context_used_fraction` use the same
budget as the context meter. The budget ends at automatic compaction when the
provider reports an earlier threshold (`usage.compact_limit`). The caller's
`context_limit` still reports the provider's full window. Missing occupancy or
budget leaves the two derived figures null.

Terminal callers also leave account binding unknown, because foreground
provider activity does not prove the environment it currently uses. All cached
account allowances remain available. Occupancy can lag while a turn is running; the daemon query time is not
the time that occupancy was observed. A CLI outside a hosted session has no caller context. A running account
which has been archived remains readable and is marked `archived`; explicitly
reading that account does not make it selectable for new work.

Remaining plan fractions come from provider-reported usage windows. Expired
resets and stale observations remain marked, without assuming a renewed
allowance. Extra usage retains the provider's direct balance where available;
derived monetary remaining amounts require identical currency and exponent
for the reported limit and usage. Unlimited, missing, or incompatible values
remain unknown. Chat token counts and API-equivalent cost estimates
are never converted into subscription plan allowance.

## Using a usage reset

The account usage menu and Accounts pane show available resets. When a covered
window is near or at its limit, **Use a reset** asks you to confirm the account,
the windows it refills, and how many resets are left. A matching chat limit card
offers the same action. A model reset only refills the windows its grant names;
a Fable reset does not necessarily refill the account's weekly allowance.

From a system terminal, name the account as `account list` shows it: by its
email or label, the part of its email before `@`, or its stable ID:

```sh
cagents account reset plan1 --scope Fable
cagents account reset codex/system --yes
```

The first command asks for confirmation. `--yes` explicitly confirms spending
one reset. Without a terminal, confirmation requires `--yes`. If several resets
cover different windows, select the scope rather than accepting an ambiguous
choice. A scope selects a reset that clears what it names, plus at most other
model allowances: `--scope weekly` selects Claude's Weekly reset, which also
refills Fable, but `--scope Fable` never spends that Weekly reset. To spend a
reset that clears more account limits than you named, give its full label,
such as `--scope 'Weekly + Fable'` or `--scope 'Session + Weekly'`. A Claude
reset with nothing to refill, such as a Fable reset while Fable is unused,
can't be spent, and reads "nothing to refill yet". The app also shows when
Claude has paused a reset, when it can first be used, and whether it requires
reaching a limit. A reset with no recognized limits reads "can't be used from
cagents".
If cagents couldn't read a reset, it reads "couldn't be checked", with the
reason. It may still be usable: select **Check again** in the app, or run
`cagents account info ACCOUNT --refresh`. A check that fails leaves a reset
that the check before found usable as it was, with the time it was last read.

A provider can refuse to be read again for a few minutes. A reading of the same
login less than ten minutes old is therefore enough to spend a reset it shows
as usable. Otherwise cagents checks first, and spends nothing if that fails. It
also checks first when you used another reset on that login since the reading
or shortly before it, when a limit the reset clears was due to refill since the
reading, and always for Claude's recurring session reset. The provider decides
either way whether the reset can be used.

Spending a reset cannot be undone.
A hosted agent may spend a reset when you ask it to, using the full account
ID and `--yes`. It must select the scope if the available grants differ. The
daemon records the authenticated agent lineage and, when local, its session
with the reset attempt. A provider can take a few minutes to show a refill it
has confirmed; the result then says so, with the command that reads the account
again. The reset you used is no longer listed until the provider reports one
again. An agent with **Full approvals** can also link, restore, archive and
remove accounts and choose the one new chats use, as you can from a system terminal; one
whose approvals are limited can't.

Each attempt has an idempotency key. If the result is uncertain, cagents reads
the account again and shows the reported state. It never automatically retries
a consume request. Keep the reported key for any deliberate retry of that same
attempt; reuse both `--reset-id ID` and `--idempotency-key KEY` from the printed
recovery command rather than creating a new operation.
If the provider no longer lists that grant, the person can recover it from a
system terminal using those same values.

Claude's recurring session reset has no server idempotency contract; cagents
cannot make that API idempotent. Its local request key only prevents submitting
the same operation twice. After an uncertain result, recovery checks usage
without sending another consume. While the UI retains that uncertain attempt,
it permits a new confirmation only after observing a later available period.
The durable protection applies to the original request key.

Codex uses its supported app-server reset-credit methods. Claude Code does not
expose a reset operation through its control protocol, so Claude reset inventory
and consumption use the private endpoint its own client uses. The same probe
reads its identity-verified profile for dynamic plan names and tiers. The result,
including a missing-name or failed lookup, is cached for that login and identity.
Ordinary usage refreshes do not refetch it; a sign-in or changed identity does.
An external same-identity sign-in is detectable only if cagents observes the
intervening logout; access-token refresh does not invalidate display metadata.
This adapter reads the selected Claude home's OAuth login without copying or
refreshing credentials. Normal sign-in remains the provider CLI's responsibility.

## Choosing defaults from the CLI

`cagents account default claude plan1` makes the Claude account called
`plan1@example.com` (or labelled `plan1`) the one new Claude Code chats use. It accepts any name
`cagents account list` shows, the part of an email before `@`, or a stable ID
such as `claude/system`, looked up among that provider's accounts on the
selected daemon. A name matching more than one account is refused with the
candidates. `cagents account default claude automatic` restores automatic
routing. These commands use the selected daemon, including `--device`;
the client never supplies an account home or replaces the account registry.

The daemon checks the current registry revision and refuses removed, archived,
wrong-provider and known conflicting accounts. A concurrent edit requires a
fresh explicit command; the CLI does not retry a failed preference write.
Agent-authenticated callers cannot change this choice. Omp chooses its own accounts
and accepts only `automatic`. Existing chats keep their recorded account.

New installations use **Auto** for each provider. Add each subscription
once with its provider's browser or device-code sign-in. Thereafter the CLI
uses its saved login and refreshes its own tokens. The Claude reset adapter
described above is the only direct credential reader; cagents does not copy
credentials. Multiple personal and organization plans can remain
signed in at the same time in separate homes.

To refresh an existing login, choose **Sign in again** in its account menu.
Local Codex accounts also offer **Sign in again with a code**, which keeps
the same home. **Sign in again** uses a code by itself, and says so, while
Codex's browser sign-in is busy.
Finish or close an account's current sign-in terminal before starting another.
When it finishes, its tab closes and the pane you started it from comes back; if
you have gone elsewhere meanwhile, the tab stays and says that you're signed in.
If it doesn't finish, the tab offers to try again.
Re-login stays watched while its terminal runs, even during a long browser
handoff; after it finishes, cagents verifies the account before accepting its
new identity. This explicit re-login intent belongs to the window that started
it; reopening a window does not authorize an unexpected change of identity.

Auto routes each new chat by capacity when it starts. New native
chats, unpinned CLI agent launches and commands ask the daemon, which counts
every chat it hosts and every launch it has just routed. Among the
provider's accounts with a recent successful quota report, it treats an account
as safe when the work already on it and the new chat are unlikely to
exhaust it before its reset. Among safe accounts, it chooses the one whose
allowance would otherwise expire unused; when every account is at risk, it
chooses the one where running out stalls the least work. For a chat, accounts
whose usage is unknown or stale are excluded; conflicting and archived ones
always are. The account the draft shows stays the choice wherever evidence for
another is lacking. Where some of these accounts' own model lists have the model
asked for, the ones whose lists leave it out are passed over; an account that
hasn't listed its models lately is still considered. A Codex chat whose
permissions come from its account's own configuration stays there where the
chosen account's would start it with others. Choosing an account
reserves it for that chat until the daemon hosts it, so chats sent
together spread across accounts instead of all starting on the one that looked
emptiest. A first message that names a skill goes to another account only when
that account has the skill too. For Codex it must be the same file, as when both
homes link one skills folder; for other providers a skill of the same name is
enough. A device window's chats are placed the same way, among the device's
accounts, by the device's daemon. A Claude or Codex chat that names a skill or
is in a device window stays on the account its draft shows, while that account
has usage left, if the permissions it starts with aren't known or the other
account can't keep them. A chat sent to a daemon that predates this routing
starts on the account its draft shows.

Agents and commands arrive many at a time and nobody watches them, so they also
spread. An account whose agents, with the subagents they run, will use up its
session or week before it resets gets no more of them while another has room. An
agent that has yet to start counts for as many subagents as agents have run so
far, and for ten minutes after its start for no fewer than that. An account last
read too long ago is read again first, though a scheduled run starts without
waiting for that. If it can't be read, it takes agents only once
the accounts with a current reading are full, by what it last had left. One that
was used up then, or has refused work since, comes last until it is read again
or its reset has passed. One that was never read takes new agents only as the
first choice, and moves on to no agent.

The same choice is made when an agent moves on at a usage limit. It waits there
if every other account it may use is used up or was never read, or if a reset is
due within half an hour and only old readings show room elsewhere. An account
named for an agent, its project or an automation is kept, and a default is used
until it runs out. Resets that a person can use are neither used nor counted.

How fast work draws on an allowance starts from a conservative estimate. The
daemon measures how long each account's chats work between usage
readings and refines the estimate for windows every chat on the
account spends from. Each time it compares accounts, it records what it
expected each one to spend before its window resets. Once a window has reset,
`cagents account forecasts` shows how often accounts that were expected to run
out actually did, how the spending that followed compared with the forecast,
and the rates learned for each account. Use `--json` for the full report.

A model chosen for a draft stays chosen when the draft moves to an account that
doesn't list it, and the composer says so; a model only remembered from an
earlier chat gives way to that account's default. If the started chat turns out
not to offer the model you chose, or doesn't switch to it, your message isn't
sent on another one: it goes back to the composer with the reason. When the chat's
account is out and every account with usage left lacks the model, the message
isn't sent, and the composer says to choose another model.

A started chat keeps its account until you pick another for it, or the
provider reports that its allowance is exhausted or its login needs attention;
see below.

To move a started Claude or Codex chat, pick the account in the same menu under
its message box. Nothing happens until your next message, which takes the chat
there with its history, model and permissions. Pick its last account again to
take the choice back. A message sent while the agent works still belongs to that
turn, and one you queue goes to the new account. The chat can't move while a
subagent works or while its provider holds a wakeup or job for it. If the move
would end commands left running in the background, the composer says so, and
sending again goes ahead. The other account has to read the whole conversation
once; the menu says how much while that costs more than staying. A chat in a
pane from another computer can't be moved from here.

Shell terminals for Claude and Codex, whose homes are environment variables, keep
using the current account until its provider reports it exhausted, then open
on the eligible account with the most reported allowance left.

Selecting an account in a chat pins that chat, even if it was already
using that account. Selecting an account for a project keeps the project's work
on it. The account you choose for a provider's new chats is where new work starts first. While it is
exhausted or signed out, chats, agents, commands and shell terminals
start on another account, and on that one again once it has usage. The
Accounts pane and the status bar show which account they start on meanwhile. An
automation goes by the same choice unless you name an account in it. Choose **Auto** in Settings →
Accounts to have cagents compare every account for each new chat; clear
a project choice to inherit the provider's. Existing saved chats retain
their previous account. A new agent that still waits for a free slot starts on
the account its project has by then, unless an account was named for it or
cagents can't confirm that it keeps its permission mode there. An agent of your
own that names no mode, with no default set, takes the new account's own.

On **Auto**, an account that may bill each use comes after every account on a plan
with room. Before new work starts on such an account, cagents reads every plan whose
usage it doesn't currently know, for at most 12 seconds. Where that fails it goes by the
last reading, and it tries a plan it never read before an account that may bill. If no
plan has room and the provider's own login is such an account, new work starts there
rather than wait. If that login, or the account you chose for new chats, was never set up
or is signed out, new work starts on an account you added that may bill. If it has only
used up its limits, new work waits for the reset instead of going to an added account
that runs on an API key or a cloud provider, unless you choose that account. Before
work goes to such an account because a sign-in is missing, cagents checks that sign-in
once more, unless it did in the last five minutes. Work
already under way never moves to one by itself when its own account runs out, only if
you choose it. This covers an account that runs on an API key or a cloud provider, a
Codex account whose work another provider takes, and one whose settings send its
requests to a gateway or another address, or send other credentials with them, where
cagents can't tell who pays. A Claude account signed in through the Claude Console is
billed for each use too, but Claude Code doesn't tell cagents that apart from a plan it
couldn't read, so it ranks as a plan. If you have such a sign-in, choose the account
new chats use yourself.

While the account of a Claude or Codex chat is exhausted or signed out, its
next message moves it to another, unless that account was chosen for the chat
or its project. The composer's footer names the account in use. The same
goes for a chat an agent starts, where naming an account chooses it. A
chat saved before cagents recorded that choice may move if Auto chose its
account or it is on the one you chose for new chats. One you resume from a provider's own
history may move while the provider is on Auto.

When the account runs out during a turn, the chat does not wait for that
message. It moves to an account with usage left and is asked once to finish the
turn. One line in the chat says what happened, such as "Continued on Work.
Personal is out until Tuesday." The move first waits for the chat's subagents,
open questions and queued messages, and for up to three minutes for commands it
left running in the background. What cagents scheduled for the chat goes with
it; a chat whose own provider keeps a wakeup or job stays where it is, since
the move would cancel it.

Sending a message or closing the chat keeps it from being asked to finish, and
once it works again Stop stops it as usual. Asking Codex for its goal with
`/goal` alone doesn't. The message goes to an account with
usage left, and takes the chat there. With none left it stays in the composer,
and the chat waits for you to send it. A message you lined up before the account
ran out comes instead of the stopped turn too, also if you closed its window
since: open it again and the message goes first. If the window stays closed, or
an open one hasn't sent the message, for five minutes from when the chat could
go on, the chat is asked to finish the stopped turn first. **Start now** and
**Try now** don't wait for the message. If the chat's process has already ended
by the time you send a message, the chat still arrives under the other account
and waits for you there, or is closed there; a message sent in that moment is
refused and stays in the composer. The chat does not return to an account
before that account's usage does. If the other account can't run it just then,
the chat is opened again where it was. The conversation of an agent's run is
opened again by the next attempt. The move is tried up to four times in all, or
ten for an agent's run, with a longer pause after each. An automation's run
whose process has already ended is tried again every five minutes, for up to a
day. Each time, an account that hasn't failed yet goes first while one has usage
left. A message you write while a move fails ends the attempts. A chat that said
when it continues tries again then.

A chat whose sign-in ran out during a turn never moves by itself. Beside **Sign
in again** it offers **Continue on** another account that has usage left, or
**Choose another account** where there are several. The chat moves there and
finishes the turn, and the line in it says that the last account is signed out.
Subagents that shared the sign-in are stopped, since they can't work on either.
While it is on its way, **Cancel** calls that off.
If your message never reached the agent's saved history, it is put back in the
composer for you to send, ahead of anything you typed meanwhile. So is every
other one refused since the last answer. If cagents can't tell, it puts the
message back too and asks you to check first. Once you have
signed in again in cagents, the chat stays where it is. If you signed in
elsewhere, that holds from when cagents next reads the account.

With no account left to move to, the chat waits for the first that is back and
then goes on by itself, moving there if it isn't the one it has. One that is
signed out, or lacks a model that another has, isn't waited for. The line above
the composer says when: "Every Claude account is out of usage. Continues by
itself today at 17:00, when Work resets." A chat whose account was chosen waits
for that one alone. Where no reset is known, the line says so, and cagents
reads the accounts' usage every quarter of an hour. While the line is there, the
chat doesn't also say in its transcript that it ran out; the line's **Details**
hold what the provider said. A reset time is shown only while it is still to
come.

- **Continue on** an account by name, or **Choose another account** where there
  are several, is offered when the chat keeps its account and another has usage.
  The chat moves there, keeps that account from then on, and goes on.
- **Try now** has it go on at once, on an account with room or else on the one
  it has, whatever cagents last read of that one's usage. If the account is
  still out, the chat waits again. What you have lined up goes after the turn
  this finishes, as it does after **Continue on**.
- **Don't continue** keeps it stopped, also after a restart, until you press
  **Resume when back** or, once usage is back, **Start now**. Stop does
  the same. A message from you or another agent can still start it.
- Sending a message or closing the chat ends the wait. So does closing every
  pane that shows it or deleting its channel, and a chat that has no process
  once its directory has been missing for ten minutes.

The wait is saved, so it outlasts the chat's process, the daemon and a reboot.
The chat keeps its model, effort and permission mode, and is asked to go on
once. A narrower permission mode you choose counts at once; a wider one counts
once the provider confirms it. The same holds for any chat you open again. While
the provider doesn't take the narrower one, a message you send is refused with
"Not sent" and mail and runs wait. cagents gives the mode again now and then, and
the chat says which one it should have. Choosing a mode the provider takes lets
them go on, and you can send again. If
the daemon ended just as it asked, or the chat's history doesn't show whether
someone went on with it, the line says to look at its last messages, and the
chat waits for you to start it. It also waits, for you or for a message, when
the usage has been back for more than a day, as after a computer was off over a
weekend.
The window lists both above the workspace: **Resume all** starts those whose
usage came back long ago, together with any an update stopped, while those to
look at first are only shown to you and started one by one, each in its chat.
Chats that waited start a few seconds apart, and one that runs out again waits
for the new reset. After the daemon ended without the computer restarting, a
chat whose earlier process may still run goes on once you open it.

A chat or agent can wait for an account that you archive meanwhile. If you
archived it as a duplicate, the chat goes on under the entry you kept, since
that is the same login, even if you had chosen the account for it. If you
removed the account, the chat goes on under another account it may use and says
that the old one was archived. Where it may use no other, it stops waiting, and
an agent's or automation's run fails and says why. It also stops where you
removed a linked account, or the one you had chosen for its project, unless you
have chosen another for the project since. An automation that names the removed
account starts no more runs until you choose another account for it.

An agent's run goes on the same way and stays the same run, so whoever waits
for it gets its real result, hours later if need be. It fails with the limit
that stopped it when limits have stopped it five times, each within ten minutes
of the last, when its usage was back for more than a day before it could go on,
or when you move or reopen its chat yourself before it goes on. A limited agent
also takes a new prompt when it may move and another account has room, and
moves as it starts on it. Otherwise its owner is told at once that it is out.

Codex can refuse a turn at the limit before it begins. An agent's run is then
sent again whole, since the chat never had its prompt. Your own chat
waits for you to send the message again.

The daemon fences the exact idle actor, transfers only that chat's
transcript to the alternate home, and requires the provider to confirm the same
chat before saving the change and sending the untouched message. Busy
chats, queued work, approvals and other live owners prevent switching.
A background subagent that is still running, or waiting on its own background
work, also prevents it: the message stays unsent, and the chat names
the subagent to stop first, from its row in the inspector's Agents section or
its transcript's header. A failed or partially executed turn is never replayed.
Missing, divergent or unsupported history pauses the switch and preserves the
unsent message and original saved chat. A branched Codex chat takes along a copy
of the part of each chat it goes on from, also from one Codex archived. A Codex
chat that went back to an earlier message in Codex, or that Codex compressed or
archived, stays on its account and says why. So does one the other account keeps
in a different file. A branch stays if a chat it goes on from went back to an
earlier message, was compressed, is in a different file on the other account or
isn't saved whole. At a usage limit a chat that has to stay waits for its own
account's reset, and so does one of either provider that has different messages
on the other account. If you choose that account yourself, the chat stays and
says so. Omp handles its own account rotation. Shell terminals
retain their launch homes for their lifetime.

A Claude chat takes along the directory Claude keeps beside its
transcript too, which holds its subagents, so you can still open them on the
new account. If both accounts went on with the same subagent, the newer
transcript is used, and the older one is kept beside it with `.replaced-` and
the time it was written after its name. Codex saves each subagent as a thread of
its own, and those stay in the original home.

Device windows read quota and account configuration from their selected
daemon, save account preferences there, and run sign-in on that device.
Remote Codex sign-in uses its device-code flow, so browser consent can finish
on the desktop without forwarding localhost callbacks. Adding, linking and
removing managed accounts operates on the daemon's device. Linked paths are
entered as device paths. `~/` expands to the device user's home. Close panes,
hosted terminals, chats, and sign-in sessions using the account before
forgetting or archiving it. The selected daemon also checks its saved panes
and retained chats. Linked homes are forgotten with their files
and sign-in intact. Pending sign-ins survive a window restart and are verified on the
device before joining its account list.

New Claude homes receive a one-time copy of `settings.json` and user-scoped
`mcpServers`. This preserves hooks, permissions, status-line settings and MCP
definitions while allowing Claude to replace its settings file normally.
The copy goes without any API key, `apiKeyHelper`, token or cloud provider the
settings set, because Claude would charge the new account's work to it instead of
to the plan you sign in to. It also goes without `ANTHROPIC_BASE_URL` and
`ANTHROPIC_CUSTOM_HEADERS`, which would send the new sign-in to that address, and
without `customHeadersHelper`, `forceLoginGatewayUrl`, `forceLoginOrgUUID` and a
`forceLoginMethod` other than `claudeai`. Your
own file isn't changed, and cagents says what was left out when the sign-in opens.
To use a key or a gateway in an account, add it to that account's `settings.json`.
Every other variable in `env` is copied, proxy addresses such as `HTTPS_PROXY`
included. Settings that aren't valid JSON can't be copied, so cagents asks you to
correct them first, before it makes the account.

A Claude account whose own `settings.json` sets a key, `apiKeyHelper` or gateway
token goes on using it, and shows **Uses an API key** in place of its plan's usage,
which doesn't apply to that work. For a cloud provider it shows **Uses a cloud
provider**, and for `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_PROFILE` or
`ANTHROPIC_FEDERATION_RULE_ID` **Uses another sign-in**. With `ANTHROPIC_BASE_URL`
or `forceLoginGatewayUrl` it says **Uses another address**, and with
`customHeadersHelper`, or a credential in `ANTHROPIC_CUSTOM_HEADERS`, **Sends its
own headers**; its limits stay in view, since the plan may still pay. Pointing at
any of these names the setting and its file. If the plan is what you want, remove
the setting there; the row changes at the next check. The row goes by that file and
the [variables cagents was started with](#the-providers-own-login), not by what a
project or an organization's policy sets. A key or gateway in a project's settings
pays only [once you choose that](#a-key-or-gateway-in-a-projects-settings).

A Codex account you added earlier may link a `config.toml` that names another model
provider or address. It then says **Uses another provider** or **Uses another
address**: in place of its limits where Codex says no plan pays, and beneath them
where its login still does. Other accounts may share that file. A Codex account
signed in with a key says **Not on a plan**.

#### A key or gateway in a project's settings

A repository's `.claude/settings.json` can set a key or token, an `apiKeyHelper`, a
gateway, custom headers or a cloud provider with its key and server, and Claude Code
prefers those to your sign-in. A Claude chat, agent or automation that cagents starts on an account with a
sign-in, key or cloud provider of its own goes without them, and without the model
names that belong to a gateway or cloud provider. The project's rules, hooks and
other settings apply as before, and nothing waits for an answer. The chat says what
isn't used and from which file, with **Use it in this project** beneath.

- Choosing that counts for the project and all its worktrees: later chats, agents
  and automations use it, and this chat does from its next start. If the file later
  names another setting or server, the chat asks again.
- cagents keeps the setting's name, its file and the server's address in
  `project-payers.json` in its own settings folder, never the key. To go back, close
  cagents and take the entry out of that file.
- A gateway without a key of its own would get your account's sign-in, so the chat
  doesn't offer it and says why. That includes one with custom headers other than
  `Authorization`, since Claude Code sends your sign-in beside those. If you started cagents with a gateway token, it goes
  there instead, except from an account you added.
- In the projects you already had in cagents when it was updated to ask this, what
  their settings bring stays in use, and the chat says so. cagents can't tell in which
  of them you ran Claude chats. In a project you add later it isn't used until you
  choose it.
  A project whose folder couldn't be read then, for example on a disk that wasn't
  connected, counts as one of them. cagents reads it again the next time its
  background service starts.
- If `project-payers.json` is damaged, nothing in it counts. The next time you choose
  **Use it in this project**, cagents renames it to `project-payers.damaged.json` and
  starts a new one.
- `AWS_PROFILE`, AWS access keys (`AWS_ACCESS_KEY_ID` and its secret), an AWS region
  and Google credentials (`GOOGLE_APPLICATION_CREDENTIALS`) still apply, since the
  project's own tools go by them too. They matter to Claude Code only once a cloud
  provider is in use, but then the project's can decide which cloud account pays.
- What only adds to a cloud provider, such as `awsAuthRefresh` or a cloud server's
  address, isn't used either. The chat mentions it only where you or the project have
  a cloud provider on.
- `.claude/settings.local.json` counts as your own while Git doesn't track it: a key
  there is used without asking. If it sends requests to another address, the chat says
  which. A tracked one, in whatever spelling, or one outside a Git repository counts as
  the project's.
- If a settings file can't be read, a key in it isn't used, and the chat names the
  file. Settings you gave the launch or have in your own `settings.json` still count.
- An account without any sign-in uses what the project brings. Terminals are the
  provider's own app and go by the project's settings. A project that is off has none
  of its settings used, so its chats say nothing of this.

Later edits to the copied settings are independent, except that new native chats in managed Claude
homes use the current system `permissions.defaultMode`, rather than the copied
account default. Explicit chat or agent permission choices and project settings
take precedence. Existing chats keep their selected mode; linked Claude
homes keep their own defaults. Provider login data and project trust state are not copied. User-authored
settings and MCP definitions can themselves include other environment values or headers;
those configuration values remain in the private local account home.

Claude sessions that cagents starts keep their subagents' prompt cache for an
hour instead of Claude Code's five minutes, so a subagent that waits on a build
or another agent doesn't write its whole context again. Each write costs 2x the
input price instead of 1.25x, on usage credits too. If your subagents rarely
wait more than five minutes, or your provider refuses the hour, set
`"subagentPromptCacheTtl": "5m"` in `~/.claude/settings.json`, which covers
every account from the next session you start. cagents asks for the hour with
`CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL`, which overrides an agent definition's
own `cacheTtl`. It leaves the variable out where your environment already sets
it, `FORCE_PROMPT_CACHING_5M` or `ENABLE_PROMPT_CACHING_1H`, where a settings file
chooses a lifetime or runs a policy helper, and where either points Claude Code at
a gateway or cloud provider.

Claude's default user MCP file is `~/.claude.json`. With `CLAUDE_CONFIG_DIR` set,
it is `.claude.json` inside that directory. Only the top-level `mcpServers` map
is deserialized into the new file. Missing configuration is fine; unreadable or
malformed MCP configuration stops account creation with an error rather than
silently creating an account with different tool configuration.

New Codex homes share `config.toml` by default. This includes model and MCP
configuration, but also `cli_auth_credentials_store`.
Editing a shared file affects every account linked to it. That includes a model
provider or address you add later, which then takes the work of those accounts
too. To give one account settings of its own, choose **Own settings** in its
**⋯** menu; see [Own settings for a Codex account](#own-settings-for-a-codex-account).

If your `config.toml`, or a profile in it, sets `model_provider`, `openai_base_url` or
`chatgpt_base_url`, or if `forced_login_method` is `api`, a new account always gets
its own copy. The copy goes without those settings and `model_providers`, so work
goes to the account you sign in to, and without the file's comments. cagents says so
when the sign-in opens. Later edits to your file don't reach that copy. Your file and
the accounts you already have don't change. If your file can't be read or isn't valid
TOML, cagents asks you to correct it before it makes the account.

An account added on another device follows the cagents version there. An older one
still copies keys and gateways, or links them, without saying so.

The shared configuration does not merge Codex's login stores. Codex 0.157.1 derives
its keyring entry from the SHA-256 digest of the canonical `CODEX_HOME` path.
Cagents allocates distinct real directories for managed homes, so even accounts
using the same keyring setting retain separate entries. Cagents does not force a
different credential-storage method or read credential values to verify this.

Provider references checked against the installed CLI versions:

- [Claude settings and configuration locations](https://code.claude.com/docs/en/settings)
- [Claude user-scoped MCP configuration](https://code.claude.com/docs/en/mcp)
- [Claude prompt cache lifetimes](https://code.claude.com/docs/en/prompt-caching#choose-the-ttl-yourself)
- [Codex 0.157.1 keyring storage implementation](https://github.com/openai/codex/blob/rust-v0.157.1/codex-rs/login/src/auth/storage.rs)

#### Own settings for a Codex account

The **⋯** menu of a Codex account that cagents made has **Own settings**. Turning
it on replaces the link with a copy of the shared file, so nothing changes until
you edit one of them. Turning it off goes back to the shared file. cagents asks
first if the account's own settings differ, because going back deletes them. It
keeps the account's own settings where the shared file would send its work
elsewhere, as described above, or where the shared file is in the account's own
folder.

## Variables cagents removes

An added Claude or Codex account uses its home's stored login. Cagents removes
inherited credential overrides from its account probes, sign-in commands, new chats
and terminals, and keeps them removed on resume and daemon upgrade. Only variable
names are saved.

A gateway or cloud provider in that environment isn't used on a Claude account you
added either: `ANTHROPIC_BASE_URL`, `ANTHROPIC_CUSTOM_HEADERS` and, with a gateway or
cloud provider, the variables that name its models are removed too. The account's row
says so. To have one go through the gateway, add it to that account's
`settings.json` with its key or token, or use Claude Code's own login. An account
whose own settings set a key, `apiKeyHelper` or gateway token without an address
keeps `ANTHROPIC_BASE_URL` and its headers from the environment, as the key may be
meant for it. The row then names that address too.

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

For Codex, the removed variables are `OPENAI_API_KEY`, `CODEX_API_KEY`,
`CODEX_ACCESS_TOKEN`, `OPENAI_FEDERATION_RULE_ID`, `OPENAI_IDENTITY_TOKEN_FILE`,
and `OPENAI_WORKLOAD_IDENTITY_CONTEXT`. Codex's
[authentication implementation](https://github.com/openai/codex/blob/7b7d934408e6df20950a7a2501a669650279ab06/codex-rs/login/src/auth/manager.rs)
checks supported process tokens before persistent credentials; its
[workload identity implementation](https://github.com/openai/codex/blob/7b7d934408e6df20950a7a2501a669650279ab06/codex-rs/login/src/auth/workload_identity.rs)
selects process authentication using the federation markers. `OPENAI_API_KEY`
is also removed for provider/version compatibility.

A saved launch that names a managed home inside this installation's account
directory is protected in the same way when it starts again. One for a linked
directory that was saved before this protection needs an explicit account selection
to record it. Provider settings files, credential helpers and administrator policies
stay as you set them.

## The provider's own login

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

Claude in a terminal asks before it uses an `ANTHROPIC_API_KEY` from your shell in
place of the plan you signed in to. It doesn't ask in the mode that chats use, so a
key set where cagents was started would pay without your say. Where Claude's own
login has a sign-in stored, also an expired one, its chats and usage checks
therefore start without a lone key or token from the
[list above](#variables-cagents-removes), and without `ANTHROPIC_CUSTOM_HEADERS`
where those carry a credential. The account's row names what isn't used, and how to
use it after all. The variables stay when one of these holds:

- **A gateway or cloud provider is set beside them.** With `ANTHROPIC_BASE_URL`, or a
  switch such as `CLAUDE_CODE_USE_BEDROCK` that is on, you chose where requests go.
  Chats follow it with the key or token beside it, and the row says **Uses another
  address** or **Uses a cloud provider**. A switch set to `0` or `false` doesn't
  count, and neither does Claude's own address, `https://api.anthropic.com`.
- **Nothing else is signed in.** A key can be your only sign-in. With
  `CLAUDE_CODE_OAUTH_TOKEN` beside it, that token is used instead.
- **You approved the key in Claude.** That covers `ANTHROPIC_API_KEY`, with headers
  set beside it. If cagents can't read Claude's record of your answer, chats use the
  plan and the row says so.
- **The login's own `settings.json` sets a gateway or cloud provider without a key
  for it.** The key in your shell may be the one it needs. Where the file sets a key
  itself, that one is used and a lone one in your shell isn't. cagents changes
  nothing in the file.
- **It is `CLAUDE_CODE_OAUTH_TOKEN`.** That draws on a plan and bills nothing per use.
  Claude uses it ahead of the sign-in stored there, and the row says so.

Terminals on that login keep your environment, and Claude asks you there.
A cagents window, daemon, or `cagents` command started from a cagents terminal
or chat - by you or by an agent - ignores a variable that still holds
the listed home, any path inside a cagents `accounts/<provider>/<id>`
directory, or a `CLAUDE_CONFIG_DIR` naming `~/.claude` that an earlier version
exported, when deciding the system default. A daemon started before this
protection keeps its environment until it restarts.

## Antigravity's sign-in

Antigravity (`agy`) keeps its OAuth sign-in in the desktop keyring by default.
On Linux the login keyring stays locked until someone logs in graphically. A
cagents daemon started at boot, or one on a headless machine, could reach the
keyring over D-Bus but not unlock it. Every Antigravity chat it started
or resumed then failed with **Antigravity sign-in needs attention**, while
Claude and Codex, which keep their logins in files, kept working.

Cagents sets `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` on every Antigravity process it
starts, and Antigravity then keeps its sign-in in
`antigravity-cli/antigravity-oauth-token` within the selected Antigravity home.
The system home is `~/.gemini`. Every path sets the variable:

- new chats and agents
- chats resumed or restored after a daemon upgrade, including recipes
  saved before this change or that set the variable differently
- account checks, whose own data directory links to that file, since
  Antigravity reads its sign-in only from the directory it runs with
- the **Sign in** terminal, which runs `agy acp --login`
- every cagents terminal, including a shell where you run `agy` yourself

The variable takes precedence over the daemon's environment, the saved recipe
and the terminal's starting environment. A shell startup file that unsets it
again affects only that shell.

### Signing in

The file starts out empty. A sign-in held only in the keyring, such as one made
in a terminal outside cagents, is not copied: cagents does not read or move
credential values. Copying would mean reading Antigravity's private keyring
entry while the keyring is unlocked and writing it in Antigravity's
undocumented file format. Instead, sign in once from cagents: choose **Sign
in** on the Antigravity row in the Accounts pane. The sign-in prints a Google
link and asks for the code, or the address of the page Google shows next. It
needs no browser on the machine itself, so it also works on a device reached
over `ssh` or `--device`.

Until you do, Antigravity chats ask you to sign in, even on a desktop
whose keyring is unlocked. The prompt says that agents in cagents read the
sign-in from a file, not the keyring. Once signed in, choose **Resume chat** on
the prompt of a chat that is still running, and your next message uses
the new sign-in.

Antigravity 1.5.18 is the first version known to support the variable. Version
1.5.15 does not; 1.5.16 and 1.5.17 were not checked. An older Antigravity still
uses the keyring. A chat's sign-in prompt then says **Antigravity
needs an update to sign in**, and the account status names the version: run
`agy update`, then sign in from cagents and start a new chat. A chat
whose older Antigravity is still running can't read the new sign-in, so it
offers no **Resume chat**.

This applies on macOS too, where a headless or SSH-only Mac leaves the login
Keychain locked in the same way. A chat or terminal whose Antigravity
was already running when the daemon was upgraded keeps the environment it
started with until its Antigravity starts again.

### Your instructions and skills in every account

An account you add gets what you wrote for that provider's first account, as
links to the same files, so an edit counts for all of them:

| Provider | In every account |
| --- | --- |
| Claude | `CLAUDE.md`, `rules`, `skills`, `agents`, `commands` and `output-styles` of `~/.claude` |
| Codex | `AGENTS.md`, `AGENTS.override.md`, `skills`, `agents`, `prompts` and `rules` of `~/.codex` |
| Antigravity | `GEMINI.md`, `AGENTS.md` and `skills` of `~/.gemini`; the same and `rules` of `~/.gemini/config`; the skills in `~/.agents/skills` and `~/.gemini/antigravity-cli/skills` |

Cagents adds what an account lacks when its daemon starts and before each launch,
so something you write later reaches older accounts too. That includes Claude's
`agents` and Codex's `rules`, which decide what commands may run. A chat that is
already running gets it when it next starts.

To give one account different instructions, replace the link in its home with
your own file, or an empty file for no instructions. Delete that file to share
the first account's again. A link you only delete comes back.

An empty `skills` folder fills up again. To keep a different set of skills in an
account, give it a folder with a skill of its own. Cagents then leaves the other
links in that folder alone, so remove any you don't want. For Antigravity this
applies to `config/skills`. Skills in the other folders still reach it.

When a shared skill or folder goes away, cagents removes its broken link. If
that leaves Claude or Antigravity without the cagents skill, the next launch
installs a copy. Sharing resumes when the folder returns. Accounts on another
computer use the files on that computer. A home you linked yourself is left as
it is.

Antigravity's hooks, plugins, MCP servers, settings and permissions stay separate
in each account, because they can run commands, hold secrets or allow more. So do
its `agents`, whose files can bring any of these, and `global_workflows`. For
skills Antigravity finds outside an account's home, cagents writes
`config/skills.json` in that home. Paths in your own `~/.gemini/config/skills.json`
must be absolute or begin with `~/` to work in every account.

### Separate Antigravity homes

Use Antigravity 1.5.22 or later for a separate sign-in. A managed account gets
a private directory under `accounts/agy/<id>` in the data directory on the
device that runs the agent. To use an existing
directory, run `cagents account link agy /absolute/antigravity-home`. For a
remote device, add `--device NAME` and give the path on that device. Point
to the directory that contains `antigravity-cli/`. The system home
`~/.gemini` already has an account row.

Your instructions and skills in `~/.gemini` and `~/.agents/skills` are there in
each managed account too; see
[Your instructions and skills in every account](#your-instructions-and-skills-in-every-account).

In the Accounts pane, **Add account** offers Antigravity, by a new sign-in or
from a folder, as it does for Claude and Codex, and an account's menu offers
**Forget account**. Both a new sign-in and an existing home require agy
1.5.22 or later on the device that owns the home.

An account is named by the Google address it is signed in with, like a Claude or
Codex account, unless you rename it. Cagents asks for the address with `agy login
--status`, which agy has had since 1.5.28. Agy renews the sign-in with Google to
answer, so cagents asks only after a sign-in and while an account has no address,
not with every account check. A signed-out account keeps its last address. Until an
address is known, such as with an older agy, accounts are numbered in the order they
were added.

If you change the Google account of a home outside cagents, without cagents seeing
it signed out in between, the earlier address stays. To correct it, choose **Sign in
again** in cagents.

Two homes signed in with the same address both stay usable. The system home then
reads **Own login**, and several managed accounts are numbered, before the
address. The address is only a name: it has no effect on which account a chat runs
on, and cagents does not warn that the two share one allowance.

Cagents passes the selected directory to `agy` as `--gemini_dir` for chats,
sign-in terminals, account checks and usage. Google sign-in uses the same
paste-code flow locally and over SSH. A shell where you run `agy` on its own
uses the system sign-in. Antigravity's XDG configuration, including plugin
secrets under `~/.config/antigravity` by default, is shared across its homes.

A project account choice applies to new Antigravity chats. To choose the
account all other new ones on this device use, run `cagents account default agy agy/ACCOUNT-ID`. Saved chats retain
the home they started with. A saved launch without an account home uses the
system sign-in. While a saved chat's account is exhausted or signed out, unless
the chat or its project is pinned to it, Send keeps the unsent message in place
and offers to copy it into a new chat on another available account.

Use `cagents account remove agy/ACCOUNT-ID --yes` to forget a linked or managed
Antigravity account and keep its files. To resume the saved chat, relink the
original home shown in the chat, then retry. The chat history stays
in its original home.

The registry uses a newer format while it contains separate Antigravity
accounts or pending sign-ins. Use this version of cagents to change those
registrations or start managed accounts while that format is in use.

### Telemetry and interaction data

Cagents starts Antigravity chats with `agy acp --disable-telemetry`. Google
documents this flag as disabling telemetry for that ACP server.
[Antigravity ACP reference](https://antigravity.google/docs/ide/extensions/acp/)

Antigravity saves **Enable Telemetry** with the signed-in Google account. For
a separate home, open `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1 agy --gemini_dir "/absolute/antigravity-home"`
and confirm the account. Open `/config` and turn off **Enable Telemetry** to opt
out of Google's use of interactions to evaluate, develop and improve its products and machine
learning technologies. Google continues to use data to provide the service,
process feedback and keep Antigravity safe. Business accounts have the toggle
off. Cagents does not set the account preference during account creation.
[Antigravity CLI settings reference](https://antigravity.google/docs/cli-reference)
[Google Antigravity terms, section 5](https://antigravity.google/terms)

### Security

The file is readable and writable only by your user (mode 0600), the same
protection Claude Code's `.credentials.json` and Codex's `auth.json` have. The
account check that follows every sign-in, and later checks, reset a wider mode
to 0600. They change only the mode: cagents never reads the file. Unlike a
keyring entry, the file is protected by file permissions, not by your login
password. Any process running as your user can read it, and so can anyone who
can read your home directory, such as from an unencrypted disk or a backup.
Keep `~/.gemini` out of shared backups and synced dotfiles.

An `agy` you run outside cagents without the variable uses the keyring. If the
keyring is unlocked when it starts, Antigravity moves the file's sign-in into
the keyring and deletes the file. Agents in cagents are then signed out until
you sign in from cagents again. To keep them from interfering, set
`AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` in the environment where you run `agy`
yourself, such as `~/.config/environment.d/` or your shell's startup file. Your
own `agy` then uses the same sign-in as cagents. Terminals in cagents need no
such setting.

## When the account list is lost

Each added account keeps its login and chat history in its own home
under `~/.local/share/cagents/accounts/`. The account list in
`~/.config/cagents/accounts.toml` only names those homes, so a reset or
replaced configuration directory can lose the list while every home is intact.

To restore a managed home, use its provider and the UUID from its directory
name. An agent needs Full approvals to run the command.

```sh
cagents account restore claude ACCOUNT-UUID
cagents --device fw16 account restore codex ACCOUNT-UUID
```

The selected daemon asks the provider CLI to check that home's sign-in. If
the provider confirms it, the account returns under its original ID. When
the sign-in matches the system account or another listed account, the home
returns as archived and its saved chats can still resume. A failed
sign-in check leaves the account unlisted. Homes from cancelled sign-ins
and parked removals are ineligible for recovery.

Resuming a saved chat on its own missing account requests the same
check. If recovery succeeds, the chat continues on that account. If
the provider reports that it is signed out or the home is gone, the
chat shows the reason and offers another account.

## Registering an existing account home from the CLI

Link an existing Claude, Codex, or Antigravity home on the selected device.

```sh
cagents --device local account link codex '/absolute/path/to/selected-codex-home'
cagents --device fw16 account link codex '~/account-homes/selected-codex'
```

The path belongs to the selected device. Quote `~/...` for remote homes so
your local shell does not expand it. The daemon validates that the directory
belongs to its user and reserves it against conflicting live activity. This
registers the existing home without copying files, modifying configuration,
changing which account new chats use or replacing another account. Omp manages its own logins.
Hosted agent credentials cannot authorize account lifecycle changes.

The result reports **registered**. Authentication and execution readiness are
explicitly **not checked**, including for a credential-only home with no
`config.toml`. Use the returned account ID on the same device to ask its
official provider CLI for its current identity and usage:

```sh
cagents --device fw16 account info --account codex/ACCOUNT-UUID --refresh
```

Check that the observed provider identity matches the intended account before
selecting it for work. A successful identity/usage probe does not establish
workspace write access, network access, or GitHub/cagents availability. Keep
the intended execution configuration separate from authentication and verify
those capabilities in the actual coding session; linking never grants them.

This command links a home already present at the destination. Cross-device
credential transfer and browser-session import are not implemented by this
command. Use the provider's supported sign-in flow on the destination when
needed. If a reply is lost or unclear, inspect `account list` on the same
device before retrying; linking does not automatically retry.

## Removing a linked account registration

Name the account as `cagents account list` shows it on the selected device, or
by its stable ID:

```sh
cagents account remove claude/00000000-0000-4000-8000-000000000001 --yes
```

The selected daemon authenticates the caller and applies its existing account
lifecycle admission. Agent tokens and live home owners cannot remove
accounts. System accounts cannot be removed. The CLI resolves a name to the
linked account's ID on the selected daemon, sends that ID and requires `--yes` before contacting it. If the response
is uncertain, inspect the account list before retrying.

## Archiving a managed account

In the app, open the account's menu in the Accounts pane and choose **Remove
account**. Its chats stay listed and readable. Writing in one continues it on
another account of the same provider: cagents copies that chat there when you
send, using the account a new chat in that folder would start on. Without
another account, the chats can be read until you add one. An open chat that is
idle can stay open. A chat that is working and a terminal keep the account from
being removed; the question names them and can close them.
The account then appears under **Archived**, where
**Restore** lists it again and **Sign out** finishes a sign-out that was
interrupted. From a terminal:

Use `account removal-plan` to count saved transcripts on the selected device.
Then use one of the `account archive` commands. An agent needs Full approvals
to run them.
Replace the example IDs with names or IDs from `account list`; `--move-to` is
looked up among the archived account's provider. Use the same
`--device` on each command when the accounts are on another device.

```sh
cagents account removal-plan codex/00000000-0000-4000-8000-000000000001
cagents account archive codex/00000000-0000-4000-8000-000000000001 --yes
cagents account archive codex/00000000-0000-4000-8000-000000000001 --move-to codex/system --yes
```

Archive signs out the managed Claude or Codex home through its provider CLI,
keeps its history on disk, and removes it from account routing. New chats that
used the archived account go back to ordinary routing.

With `--move-to`, the daemon copies the transcripts to an active account of the
same provider before signing out. Close hosted sessions on that account too.
The transfer copies top-level Claude project transcripts and self-contained
Codex rollouts, including compressed rollouts. It keeps Codex's active and
archived rollouts in their original directories. If Codex needs a separate
rollout revision or inherited history to resume a thread, the move stops before
sign-out. Codex transfers use the default SQLite location inside each account's
home. Archive without `--move-to` to sign out while keeping that history
in its original home.

Claude's subagent transcripts and saved tool output go with their chat. An
identical copy can be reused, a compatible shorter copy can be extended, and a
chat that went on at the target account stays as it is there.
A divergent target stops the move while keeping the source history and login.
If publishing copies fails partway through, the source transcripts remain
available for a retry.

Once any copies are in place, the daemon hides the source from routing before
asking the provider to sign out. If sign-out fails or gets interrupted, repeat
the archive command to finish it. The source home stays on disk throughout.

Resume moved chats on the target account. For a
thread that Codex had archived, run `codex unarchive THREAD-ID` on the owning
device with `CODEX_HOME` set to the target account's home, then resume it.

To put an archived home back on the account list, choose **Restore** under
**Archived** in the Accounts pane, then sign in to it again.

## Investigating sign-in changes

```sh
cagents account login-history
cagents account login-history --account claude/system --json
```

The timeline keeps up to 32 changes per account on this installation. Use
`account list --ids` to find a particular account. A login loss follows a
confirmed sign-in. If the first useful reading is signed out, the timeline
shows when sign-in was first required. Times refer to cagents' observations.

For Claude and Codex, sign-out entries include the direct provider processes
cagents recorded for that home around the observation. The process list can
include chats, provider terminals and usage probes. Providers started from
inside a shell, processes launched outside cagents and attached servers are
outside this record. The command reads local diagnostics without starting a
daemon or a provider.
