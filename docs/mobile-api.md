# Mobile API

A phone app follows and steers a computer's agents through
`cagents daemon bridge --mobile`, run over SSH. The bridge speaks a stable,
versioned JSON-lines API on its standard input and output and translates it to
the daemon's internal protocol, which changes with every release. The message
definitions live in the `cagents-mobile-api` crate (`crates/mobile-api`); this
page describes the wire format a client implements.

API version 1 covers:

- the computer's sessions and their activity, including delegated agents;
- the person's unacknowledged notifications;
- following a native chat as it streams, and loading its earlier history;
- following the live screen of a terminal agent in read-only mode;
- sending, steering or queueing a message, interrupting a turn, and answering
  approvals and questions.

Further capabilities are optional, and a computer lists those it serves in
its [features](#features). On computers with `conversation_details`, a client
can also read saved command and tool output, reported file diffs and stored
images, and send an image with a message; with `multiple_images`, several
images with one message. With `terminal_history`, it can read what a terminal
agent printed above its screen. With `history`, it can find the conversations
the computer's providers keep, open or not, and go on with one. With
`usage`, it can read what the computer's accounts have left, and with
`limit_waits`, how a conversation that ran out of usage goes on. With
`attach_files`, it can send files that aren't images with a message.

## Connecting

The phone opens an SSH connection and runs the bridge as the remote command.
Restrict the phone's key to that command in `~/.ssh/authorized_keys`, so the
key can do nothing else:

```text
command="/home/person/.local/bin/cagents daemon bridge --mobile --phone SHA256:...",restrict ssh-ed25519 AAAA... phone
```

Use the absolute path of the installed `cagents`. `restrict` disables port,
agent and X11 forwarding and the terminal; the bridge needs none of them.
`--phone` names the phone by its key's fingerprint, as `ssh-keygen -lf` prints
it.

The bridge acts with the person's own authority, like the desktop app: anyone
holding the key can read the person's conversations, code and pull requests,
message their agents and approve what those ask. It exposes only this API, never the daemon's internal protocol. It
refuses to run inside an agent's shell, and starts the daemon if it isn't
running.

### What a phone may do

That line lets the key run the bridge; it doesn't allow the phone anything.
The daemon keeps which phones the person allowed, by key fingerprint, and how
much: to follow and answer agents, or also to [start work](#starting-work),
to [commit, push and open pull requests](#committing-pushing-and-pull-requests)
and to [merge them](#merging). A phone gets no more than the person was asked
about: one allowed before phones could merge can't until they allow it again. It changes that when the person
pairs a phone or answers for one in the desktop's phone menu, or when they, or
an agent with Full approvals, run one of these:

```sh
cagents mobile phones                          # each phone and what it may do
cagents mobile allow PHONE [--follow-only]     # by key fingerprint, or name once allowed
cagents mobile remove PHONE
```

Removing a phone also removes it from the devices it was let in on
[from here](#other-computers). One that can't be reached is named, and the
desktop asks it again every few minutes while it is open, until it has or the
person has it forget the device. A
device the phone was also paired with separately keeps it, and is named too.
Allowing a phone less here doesn't change what it may do on those devices until
it is let in on them from here again, which allows it there just what it may do
here by then. If a device can't be reached for that, the desktop says that the
phone may still do there what it could before, and goes on asking the device to
allow no more than the phone may do here. It never lets the phone in or allows
it more by itself: once the device answers that the phone may do less there, the
person is shown what that is, and can allow the rest.

Pairing a phone here again asks about every saved device once more, and says
which of them let it in now, or may because they haven't answered yet. Only
those are ticked at first, except any that is already to remove the phone; a
phone paired for the first time finds every device ticked. Those the person
doesn't choose this time are asked to remove the phone, as when it is removed
here, and are named until they have. If that can't be saved, the phone isn't
paired.

A device does whatever takes something from a phone, however late it is asked.
It names what a phone may do there at present by a random token, new after each
request and each removal there, and lets a phone in or allows it more only for a
request with that token. Asked about a phone it has named none for, it answers
with one and lets nothing in; the computer then asks once more with it, as part
of the same choice by the person, and never when it asks again by itself. So
removing the phone on either computer ends whatever was asked for it before. A
device whose cagents is older than this is named until it is updated, and can
only be asked to remove a phone. A computer whose cagents is older can let a
phone in on a device until that names a token for the phone; after that, it can
only take away.

A phone nobody allowed gets a `not_allowed` error (without an `id`) in answer
to its `hello`, and the bridge exits. So does one whose line in
`authorized_keys` names another phone. A phone that may not start work is served without it: its welcome lists
`start_work`, `publish`, `merge` and `pictures` in `withheld` (see [Features](#features)); one allowed all but merging has only `merge` there. When the person allows
a phone more or less, or removes it, the bridges it has open say goodbye and
exit; the next connection is served what the person allows by then.

The record is `phone-access.json` in the data directory. It names each thing a
phone may do beyond following and answering, such as `start_work` and `publish`, and has
only what the question the person answered told them of: when cagents learns to
let phones do more, no phone may until the person is asked again. A name this
cagents doesn't know is kept and allows nothing. The daemon reads the record
as it starts and goes by its own copy from then on. While it can't read the
record it serves no phone, and it tries again when a phone connects or the
person looks. A record that is damaged is set aside as
`phone-access.damaged.json`, and no phone is allowed until the person allows it
again. When there is no record, the daemon starts one with the phones in
`authorized_keys` whose lines don't name them, from before there was a record,
each allowed what its line says.

Removing a phone, or allowing it less, takes effect at once. When that can't be
saved, the answer says so: it then holds only until the daemon restarts, so do
it again.

A line without `--phone`, from an earlier cagents or written by hand, still
works once the person allows its phone. It says the most the phone may do:
only following with `--mobile` alone, starting work too with `--mobile
--start-work`. Because such bridges can't be told apart, one is served only
while every phone whose line says the same is allowed. `cagents mobile allow`
adds `--phone` to the line, and so does **Allow** in the phone menu, shown for
a phone that isn't allowed all it could be.

A cagents from before `--phone` refuses the flag, so after a downgrade a phone
paired with it can't connect, and the older desktop doesn't list it to remove:
remove the phone before downgrading, or remove its line from
`authorized_keys` by hand. Taking out the line alone leaves the phone in the
record, still allowed if its key is ever added back. `cagents mobile remove`
takes it out of both, by its fingerprint if the line is already gone.

So a line in `authorized_keys` isn't enough to be served, and cagents refuses
to change the record for an agent's session. This isn't a boundary against a program with the
person's full access to their files and processes: a line says which phone it
is for without proving it, the record is an ordinary file while no daemon runs,
and SSH itself offers such a program other ways in.

The bridge exits, closing the connection, whenever its daemon stops or is
replaced; after an update, the next connection runs the updated bridge. A
client reconnects with backoff and watches again what it was showing.

Before the first line, a failure to start (no daemon could be started, or a
refused environment) is written to standard error, and the command exits
with a non-zero status without writing to standard output.

## Pairing

Rather than having the person copy the phone's key into `authorized_keys`, the
desktop app can pair a phone: its status bar's phone control shows a pairing
code as a QR code, and the person scans it with the app and confirms on the
computer.

The code is a URI:

```text
cagents-mobile://pair?v=1&name=workstation&user=person&port=22&hostkey=SHA256%3A…&host=workstation.tail1234.ts.net&host=100.101.102.103&host=192.168.1.20&key=…&expires=1800000300
```

The query is form-encoded (`application/x-www-form-urlencoded`), as Rust's
`url` crate writes it: `+` stands for a space and `%2B` for a plus, so decode
it as a form, not with plain percent-decoding. A `hostkey` such as
`SHA256:ab+c/d` arrives as `SHA256%3Aab%2Bc%2Fd`. Parameters may come in any
order; `host` keeps the order it is given in.

| Parameter | Meaning |
| --- | --- |
| `v` | The code's format, `1`. A client refuses a version it doesn't know. |
| `name` | The computer's host name, to show. |
| `user`, `port` | The SSH login and port. |
| `hostkey` | The SHA-256 fingerprint of the computer's Ed25519 host key, as `ssh-keygen -lf` prints it. Pin it for each `host`, rather than trusting a key on first use, and negotiate `ssh-ed25519` host keys so the fingerprint applies. The computer shows no code without it. |
| `host` | Repeated: the addresses to try, in order. The Tailscale name and address come first, then local network addresses. Addresses where the computer's firewall (ufw) blocks SSH are left out. |
| `key` | A one-time Ed25519 private key: its 32-byte seed, base64url without padding. |
| `expires` | When the code stops working, in Unix seconds. |

The one-time key is authorized until `expires`, with `restrict`, to run only
`cagents daemon bridge --pair DIRECTORY`; sshd refuses it after its
`expiry-time`, written in UTC, even if the computer never removes it. That
needs OpenSSH 8.7 or later on the computer. Connect with it, and send one
line:

```json
{"type":"pair","key":"ssh-ed25519 AAAA…","name":"Pixel 9"}
```

`key` is the phone's own OpenSSH public key, either `ssh-ed25519` or
`ecdsa-sha2-nistp256`. P-256 keys carry the `nistp256` curve name and an
uncompressed public point. `name` is how the computer will list the phone.
Once the request is in front of the person, the computer answers:

```json
{"type":"pair_waiting"}
```

The computer asks the person whether the phone may read their conversations,
code and pull requests, message their agents, approve what those ask, and
start agents in their projects, as them, and then, when the person decides, answers with one of these and closes the
connection.
The code must be used before it expires; the person then has five more
minutes to answer.

```json
{"type":"paired","host":"workstation"}
{"type":"pair_declined"}
{"type":"pair_error","message":"This pairing code has expired. Show a new one on the computer."}
```

`pair_error` may also come at once, instead of `pair_waiting`: an expired or
already used code, or a request it couldn't read. While it waits, show the
fingerprint of the phone's own key: the computer shows it beside the
question, so the person can tell their phone's request from one sent by
someone else who saw the code. Its message is written for
the person. After `paired`, connect again with the phone's own key and run the
bridge as described above: the computer has added

```text
command="…/current/bin/cagents daemon bridge --mobile --phone SHA256:…",restrict ssh-ed25519 AAAA… Pixel 9
```

and removed the one-time key. Pairing a phone the computer already lists
again, with the same key, allows it what the person agreed to this time,
keeping its name and the notifications it was set up for. Closing the
connection before the answer withdraws the request. The definitions are in
`cagents_mobile_api::pairing`.

## Framing

Each message is one UTF-8 JSON object on one line, ending with `\n`. A client
line may be at most 4 MiB (1 MiB on a computer without
[`multiple_images`](#features)); a longer one ends the connection. Blank lines are
ignored.

Every message has a `type`. The client sends `hello` and `request`; the server
sends `welcome`, `ok`, `error` and `event`.

## Handshake

The client's first line names the API versions it speaks:

```json
{"type":"hello","api_min":1,"api_max":1,"client":{"name":"cagents-android","version":"0.1.0"}}
```

The server chooses the newest version both speak:

```json
{"type":"welcome","api":1,"server_version":"0.42.0","host":"workstation","conversation_details":true,"features":["conversation_details"]}
{"type":"welcome","api":1,"server_version":"0.42.0","host":"workstation","conversation_details":true,"features":["conversation_details"],"withheld":["start_work"]}
```

When they share none, the server answers with an `unsupported_api` error
(without an `id`) whose message says which side to update, and exits. Anything
other than `hello` first gets a `bad_request` error and the bridge exits.

### Other computers

When the person pairs a phone, the desktop also offers to let it in on the
devices they have saved there. The welcome then lists those that did, as
`computers`, so the phone can connect to each as if it had paired there:

```json
{"type":"welcome","api":1,"server_version":"0.42.0","host":"workstation","computers":[{"name":"laptop","user":"person","port":22,"host_key":"SHA256:…","hosts":["laptop.tail1234.ts.net","100.101.102.104"]}]}
```

| Field | Meaning |
| --- | --- |
| `name` | What the person calls it on the computer they paired with. |
| `user`, `port` | The SSH login, without control characters and never empty, and the port, 1 to 65535. |
| `host_key` | The fingerprint of its Ed25519 host key: `SHA256:` and 43 characters of base64. Pin it, as with a pairing code's `hostkey`. |
| `hosts` | One to 16 DNS names or IP addresses, to try in order. None is a loopback or link-local address or has a zone. |

There are at most 32. A phone checks all of this itself and leaves out a
computer that doesn't hold to it. It uses the key it paired with, which must be
`ssh-ed25519`.

`computers` is left out when there are none. It isn't a list of every computer
the phone may reach, so one missing from it is no reason to forget it: a
computer that no longer allows the phone says so itself. Devices usually answer
after the phone has connected. Whenever the list changes, the computer sends a
`computers` [event](#events) with all of it, which takes the place of the
welcome's:

```json
{"type":"event","event":"computers","data":{"computers":[…]}}
```

A phone let in this way is known only to the devices the person ticked. None
of them offers it further or lists `computers` for it, until the person pairs
the phone there with a code.

### Features

`features` lists the optional capabilities this computer serves, as strings.
Show a control only when the feature behind it is listed. Where the person
would look for a missing one, say that it needs a newer cagents on that
computer, by the name the person knows it by, rather than offering an action
that fails.
Decide by features, never by comparing `server_version`.

`now` in the welcome is the computer's clock as it answered, in Unix
milliseconds, when it says so. Every moment the computer sends is on that
clock, so count how long until one from it: the phone's own may be off.

| Feature | Capability |
| --- | --- |
| `conversation_details` | `conversation.output`, `conversation.diff`, `conversation.image` and `conversation.send_image`. |
| `sidebar` | The `sessions` event's `projects`, and each session's `project_id`, `channel`, `worktree` and `waiting_for`. See [Sessions](#sessions). |
| `typed_answers` | A request field's `choices_only`, which says whether a field with choices also takes a typed answer. |
| `action_notes` | A request action's `note`, and `conversation.answer`'s `note`: a note to the agent sent with that action, such as why an approval is denied. |
| `request_summaries` | Each waiting session's `request`: what it asks, in a line. See [Sessions](#sessions). |
| `queue_control` | A conversation state's `controls` and `send_now`, and `conversation.remove_queued` and `conversation.send_queued_now`. See [Composing](#composing). |
| `chat_settings` | The catalog's `models` and `permission_modes`, the state's `reasoning`, `permission_mode` and `fast_mode`, and `conversation.set_model`, `conversation.set_permission_mode`, `conversation.set_fast_mode` and `conversation.compact`. See [Composing](#composing). |
| `slash_commands` | The catalog's `commands` and `skills`, and `conversation.send` running a message that names a command, as the desktop does. See [Composing](#composing). |
| `push_wake` | The welcome's `push`, and `notifications.register` and `notifications.unregister`. See [Push wake](#push-wake). |
| `answer_unwatched` | A session `request`'s `id`, `token` and `quick` answers, and `request.answer`, which answers it without watching the conversation, with its `outcome_unknown` error. See [Answering from the session list](#answering-from-the-session-list). |
| `multiple_images` | `conversation.send_images`: up to 5 images with one message. See [Transcript details and images](#transcript-details-and-images). |
| `start_work` | `work.options`, `worktree.create`, `channel.create` and `session.start`: a new channel in an open project, and a new agent in a channel with its first message. Only for a phone paired to allow it; see [Starting work](#starting-work). |
| `start_choices` | With `start_work`, what the person can choose for a new agent beyond its provider and permission mode: a provider's `models`, `default_model`, `accounts`, `default_account` and `preferred_account` in `work.options`, and `session.start`'s `account`. See [Starting work](#starting-work). |
| `step_titles` | Each step item's `step`, each changed file's `preview`, and the state's `finished`: a step named as the desktop's row names it, what it counts as in its group's summary, an edit's first changed lines, and how a settled conversation's last turn ended. See [Steps as the desktop names them](#steps-as-the-desktop-names-them). |
| `terminal_history` | `terminal.history`, and a `terminal_screen`'s `earlier`: reading what a watched terminal agent printed above its screen. See [What is above the screen](#what-is-above-the-screen). |
| `work` | The `work` event, and `work.watch`, `work.unwatch`, `work.pull_request`, `work.changes` and `work.file`: the branches and pull requests in progress, and what each says and changes. See [Work in progress](#work-in-progress). |
| `publish` | `work.next`, `work.commit`, `work.push` and `work.open_pull_request`: committing a branch's changes, pushing them and opening its pull request, each shown before it is done. Only for a phone paired to allow it. See [Committing, pushing and pull requests](#committing-pushing-and-pull-requests). |
| `merge` | `work.merge_question` and `work.merge`: merging a pull request, with all that stands against it shown first. Only for a phone allowed to, and only while the computer's background service can merge. See [Merging](#merging). |
| `steward` | `work.stewarding`, `work.steward` and `work.unsteward`: whether a listed item is in the steward queue, putting it there and taking it off. Only for a phone paired to start work, and only while the computer's background service keeps the queue. See [Stewarding](#stewarding). |
| `attach_files` | `file.stage`, `file.discard` and `conversation.send_files`: up to 5 files that aren't images, such as a log or a PDF, with one message. See [Files](#files). |
| `resume_uploads` | `file.resume`: a file whose connection dropped goes on from what the computer has. See [Files](#files). |
| `message_keys` | The welcome's `service`, a message's `key`, and `message.outcome`: finding out what became of a message whose answer was lost. See [Messages whose answer was lost](#messages-whose-answer-was-lost). |
| `start_attachments` | With `start_work`, `session.start_attached`: images and files with a new agent's first message. See [Files with a first message](#files-with-a-first-message). |
| `start_commands` | `work.commands`: the slash commands and skills a new chat can begin with. Only for a phone paired to start work, and only while the computer's background service can say. See [Commands in a first message](#commands-in-a-first-message). |
| `history` | `history.search`, and, for a phone paired to start work, `history.reopen` and `history.resume`: finding the conversations the computer's providers keep and going on with one. See [Saved conversations](#saved-conversations). |
| `usage` | `accounts.read`, for a phone paired to start work, and each session's `limit`: what the computer's accounts have left and when it resets, and which agents ran out. See [Accounts and usage limits](#accounts-and-usage-limits). |
| `account_default` | `accounts.set_default`, for a phone paired to start work, with the accounts' `revision` and `id` and a provider's `shells`: choosing the account new agents start on. See [Accounts and usage limits](#accounts-and-usage-limits). |
| `pictures` | For a phone paired to start work, an item's `pictures`, and `conversation.image`'s `picture`: the pictures an answer shows and those an agent's tools returned, with their sizes. See [Pictures in an answer](#pictures-in-an-answer). |
| `limit_waits` | `limit.read`, and, for a phone paired to start work, `limit.change`: how a conversation that ran out of usage goes on. See [Accounts and usage limits](#accounts-and-usage-limits). |

- An absent `features` means the computer predates the list and has no
  feature beyond what `conversation_details` says.
- The order means nothing, and a client ignores a feature it doesn't know.
- A feature can span ops, parameters, fields, events and a changed rule for
  an existing op, so `unknown_op` can't stand in for it.
- A computer lists a feature only when it serves all of it in the negotiated
  API version.
- A feature's meaning never changes. A capability that must change in a way
  an older client can't follow gets a new name, and the computer keeps
  serving and listing the old one for as long as it speaks this API
  version.
- Per-session fields, such as `terminal_watchable`, still say whether one
  session allows the action now. A feature says the computer can do it at
  all.
- `conversation_details: true` is also sent on its own, for apps installed
  before `features`. It is true exactly when `features` lists
  `conversation_details`. Later features are only in `features`.
- `withheld` lists features this computer serves but this phone's pairing
  doesn't allow, so they aren't in `features`: today `start_work`,
  `publish` and `merge`, each for a phone paired before the person was asked
  about it, and `pictures`, which comes with `start_work`. The ops of the first
  three are refused with `not_allowed`. Where the person would look for the
  control, say that the computer's phone menu allows it, as does pairing the
  phone again. An absent `withheld` withholds nothing.

A change that adds a feature adds its name to `Feature` in
`crates/mobile-api`, to the bridge's list once it serves all of it, to this
table, and to the app's `Feature`, with a recorded welcome that lists it.

## Requests

A request carries a client-chosen numeric `id`, an `op` and its `params`
object, which may be omitted when empty:

```json
{"type":"request","id":4,"op":"conversation.send","params":{"session":"0b5f…","text":"Run the tests too"}}
```

Each request is answered once, with `ok` or `error` carrying the same `id`:

```json
{"type":"ok","id":4}
{"type":"error","id":4,"error":{"code":"not_watching","message":"Open the conversation before acting on it."}}
```

The error `message` is written for the person and can be shown as is. The
`code` is for the client's logic:

| Code | Meaning |
| --- | --- |
| `bad_request` | The request was malformed or its parameters don't fit. |
| `unsupported_api` | No common API version. |
| `unknown_op` | This server doesn't know the op; it is older than the app. |
| `not_found` | The session or request no longer exists. |
| `not_watching` | The op needs `conversation.watch` first. |
| `not_watchable` | This watch operation cannot follow the session. |
| `not_allowed` | The daemon refused the action. |
| `unavailable` | The daemon couldn't do it now; it may work later. |
| `internal` | Something failed on the computer. |
| `outcome_unknown` | The computer may or may not have done it. Read the state again instead of repeating the request. Changes to a watched conversation, `request.answer` and the [Starting work](#starting-work) changes report it; those can be repeated as they were. |
| `start_failed` | `history.resume` had its agent accepted, but it couldn't start, for the reason in the message. The same `idempotency_key` answers this again, so start again with a new one. |

An `error` without an `id` answers a line that couldn't be read as a request.

Watch data arrives as events. A watch's `ok` is sent before its first event.
Detail requests return one page in the request's `ok` reply.

| Op | Params | Effect |
| --- | --- | --- |
| `ping` | | Answers `ok`. |
| `sessions.watch` | | Sends `sessions` now and whenever the list changes. |
| `sessions.unwatch` | | Stops those events. |
| `notifications.watch` | | Sends `notifications` now and whenever they change. |
| `notifications.unwatch` | | Stops those events. |
| `notification.acknowledge` | `id` | Dismisses a notification everywhere. |
| `conversation.watch` | `session`, `returning` | Sends a reset `conversation`, then its changes. Watching again restarts it. `returning` says that the person comes back to the conversation they had open. See [Earlier and newer messages](#earlier-and-newer-messages). |
| `conversation.unwatch` | `session` | Stops following it. |
| `terminal.watch` | `session` | Follows a listed terminal agent's live screen. Starting a watch replaces the previous terminal watch on this connection. |
| `terminal.unwatch` | `session` | Stops following that terminal if it is the current watch. |
| `terminal.history` | `session`, `above` | Reads the watched terminal's newest rows or, with `above`, those above a page read before. See [What is above the screen](#what-is-above-the-screen). |
| `conversation.read_checkpoint` | `session` | Captures attention for the current watch and sends a fresh `conversation` reset with its checkpoint. Commands on the watch can continue. |
| `conversation.read` | `session`, `checkpoint` | Acknowledges attention after the phone displays the conversation. The checkpoint comes from its reset or a refresh on that watch. Older presentations and background watches leave attention unread. |
| `conversation.load_earlier` | `session` | Extends the window to older items, when `has_earlier` is set. Fails when the computer can't read them. See [Earlier and newer messages](#earlier-and-newer-messages). |
| `conversation.latest` | `session`, `following` | Shows the newest items again, when `has_later` is set. See [Earlier and newer messages](#earlier-and-newer-messages). |
| `conversation.send` | `session`, `text`, `mode` | Sends a message. `mode` is `send` (default), `steer` (into the running turn) or `queue` (after it). |
| `conversation.output` | `session`, `item`, `cursor` | Reads saved command or tool output. |
| `conversation.diff` | `session`, `item`, `path`, `cursor` | Reads the conversation's saved patches for a file listed in that edit item. |
| `conversation.image` | `session`, `item`, `picture`, `cursor` | Reads the image an item is when it has `available` set, or with `picture`, one of the item's `pictures`. |
| `conversation.send_image` | `session`, `text`, `mode`, `name`, `png_base64` | Sends one PNG with a message when the conversation has `can_attach_image` set. |
| `conversation.send_images` | `session`, `text`, `mode`, `images` | Sends 1 to 5 PNGs, each `{name, png_base64}`, with a message when the conversation has `can_attach_image` set. Needs `multiple_images`. |
| `conversation.interrupt` | `session` | Stops the running turn. |
| `conversation.remove_queued` | `session`, `id` | Takes a queued message back before it is sent. |
| `conversation.send_queued_now` | `session` | Hands every queued message to the running turn now, or starts a turn with a queue held after a stop. |
| `conversation.set_model` | `session`, `model`, `reasoning` | Switches to a catalog model, with one of its reasoning levels or, without `reasoning`, the provider's default. |
| `conversation.set_permission_mode` | `session`, `mode` | Switches to a catalog permission mode. |
| `conversation.set_fast_mode` | `session`, `enabled` | Turns fast mode on or off. |
| `file.stage` | `upload`, `name`, `total`, `sha256`, `offset`, `base64` | Sends the computer one part of a file to go with a message. Needs `attach_files`. See [Files](#files). |
| `file.resume` | `upload`, `name`, `total`, `sha256` | Asks how much of a file the computer has from an earlier connection, answered as `received`. Needs `resume_uploads`. |
| `file.discard` | `uploads` | Drops files staged on this connection that no message will carry. |
| `conversation.send_files` | `session`, `text`, `mode`, `images`, `files` | Sends 1 to 5 staged files, and up to 5 PNGs as `conversation.send_images` takes them, with a message when the conversation has `can_attach_image` set. |
| `message.outcome` | `key`, `service` | Asks what became of a message sent with that `key`. Needs `message_keys`. See [Messages whose answer was lost](#messages-whose-answer-was-lost). |
| `conversation.compact` | `session` | Summarises the history to free context. |
| `conversation.answer` | `session`, `request`, `action`, `answers`, `note` | Answers a pending request by the `id` the conversation shows it with. A request the agent changes, or asks again after a restart, gets a new `id`; an answer to the old one is `not_found` and answers nothing. |
| `notifications.register` | `phone`, `endpoint`, `p256dh`, `auth`, `signature` | Wakes this phone through its push service. See [Push wake](#push-wake). |
| `notifications.unregister` | `phone`, `signature` | Stops waking this phone. |
| `request.answer` | `session`, `token`, `action`, `answers`, `note` | Answers a waiting session's `request` by its `token`, without watching. |
| `work.options` | `project`, `worktree`, `fresh` | Answers with `start`: what a new agent in the project, or in that worktree of it, can start on, and the project's worktrees. See [Starting work](#starting-work). |
| `work.commands` | `project`, `worktree`, `provider`, `account` | Answers with `catalog`: the slash commands and skills a new chat with the provider can begin with there. Needs `start_commands`. See [Commands in a first message](#commands-in-a-first-message). |
| `worktree.create` | `project`, `branch` | Makes a worktree of the project on a new branch, and answers with its name in `worktree`. |
| `channel.create` | `project`, `channel`, `title`, `worktree` | Adds the channel with the ID the phone chose, and answers with it in `channel`. |
| `session.start` | `channel`, `surface`, `provider`, `permission_mode`, `model`, `reasoning`, `account`, `prompt`, `idempotency_key` | Starts an agent in the channel with its first message, and answers with `agent` and, when it has one yet, `session`. |
| `session.start_attached` | as `session.start` without `surface`, and `images`, `files` | Starts a chat agent whose first message carries up to 5 PNGs and 5 staged files, and answers as `session.start` does. Needs `start_attachments`. See [Files with a first message](#files-with-a-first-message). |
| `work.watch` | | Sends `work` now and whenever what it lists changes. |
| `work.unwatch` | | Stops those events. |
| `work.pull_request` | `item` | Reads a listed item's pull request from GitHub, and answers with it in `pull_request`. See [Work in progress](#work-in-progress). |
| `work.changes` | `item`, `range` | Answers with the item's commits, the files they change and what is uncommitted, in `changes`. |
| `work.file` | `item`, `path`, `from`, `range`, `cursor` | Reads one changed file's patch, a `page` at a time. |
| `work.next` | `item` | Answers with what can be done next with the item, each step as it would be carried out, in `next`. See [Committing, pushing and pull requests](#committing-pushing-and-pull-requests). |
| `work.commit` | `item`, `seen`, `message`, `staged_only` | Commits what `next.commit` listed, and answers with `done`. |
| `work.push` | `item`, `seen` | Pushes what `next.push` listed, and answers with `done`. |
| `work.open_pull_request` | `item`, `seen`, `title`, `body`, `draft` | Opens the pull request `next.pull_request` described, and answers with `done`. |
| `work.merge_question` | `item`, `shown` | Asks GitHub what merging the item's pull request would do and what stands against it, and answers with that in `merge`. See [Merging](#merging). |
| `work.merge` | `item`, `seen`, `message`, `anyway` | Merges what `merge` described, and answers with `done`. |
| `work.stewarding` | `item` | Answers with how the item stands in the steward queue, in `stewarding`. See [Stewarding](#stewarding). |
| `work.steward` | `item` | Puts the item at the end of the queue, without asking for its merge, and answers with its `stewarding`. |
| `work.unsteward` | `item` | Takes the item off the queue, and answers with its `stewarding`. |
| `history.search` | `query`, `project`, `from` | Answers with `saved`: the conversations in the computer's open projects, or in `project`, that match. See [Saved conversations](#saved-conversations). |
| `history.reopen` | `session` | Opens the session a saved conversation is open in, reopening it if its provider stopped, and answers with `session`. |
| `history.resume` | `conversation`, `prompt`, `idempotency_key` | Starts an agent that goes on with a saved conversation from `prompt`, and answers as `session.start` does. |
| `accounts.read` | | Answers with `accounts`: each provider's accounts and what they have left. See [Accounts and usage limits](#accounts-and-usage-limits). |
| `accounts.set_default` | `provider`, `account`, `login`, `revision` | Has the provider's new agents start on `account`, or on whichever the computer picks without one, and answers with `accounts` as they then are, where they can be read. See [Accounts and usage limits](#accounts-and-usage-limits). |
| `limit.read` | `session` | Answers with `limit`: how a conversation that ran out of usage goes on. Without it, the conversation doesn't wait for usage. |
| `limit.change` | `session`, `change` | Has it go on now (`start`), stay stopped (`stop`) or go on by itself again (`again`), and answers with its `limit` as it then is. |

The `conversation.load_earlier`, `latest`, `send`, `interrupt` and `answer`
ops, and the composing ops after `interrupt`, need the conversation to be
watched.
Several conversations can be watched at once.
A watched conversation counts as being looked at, so the computer keeps its
history current; unwatch it when the app goes to the background.

A conversation whose idle provider the computer stopped is watched, and reads,
as any other idle one. What needs the provider, such as `send`, resumes it
first and is answered once that is done; when it can't be resumed, the error
says why and nothing was sent. The conversation may then go on in the session
list under another id with the same `lineage`; the watch keeps following it.
A conversation whose provider ended is served the same way while a pane on the
computer shows it and it can be resumed: it stays in the session list, without
`exited`.
Reading it starts nothing. Sending, compacting and changing the model, fast
mode or permission mode can restart the agent. A phone that may not start work
can read it, and what would restart it is refused with `not_allowed`.
If a start fails while the phone follows the chat, the watch keeps the reason
in `state.error` with the unsent draft. A successful restart clears that reason.
If restarting moved queued messages to the computer's draft, a system message
in the watch says so.

A change that the computer was still making when its watch ended, such as when
the conversation was unwatched or watched again, is answered with
`outcome_unknown`: it may still be made. So is one the provider took and never
confirmed. A request the watch hadn't passed on yet is `unavailable`, and
nothing came of it. Computers from before this answer `unavailable` to all of
them.

`conversation.answer` takes one of the request's `actions` by `id`, and for
each field the person filled, `{"field":"…","values":["…"]}`. A field left out
is answered with no values. Nothing is approved by default: the person
approves only by choosing an action.

With `action_notes`, an action whose `note` is true also takes an optional
`note`, text the person writes to the agent, such as why they deny a command
or what to do instead. A note with any other action is refused with
`bad_request`.

## Events

```json
{"type":"event","event":"sessions","data":{"sessions":[…]}}
```

| Event | Data |
| --- | --- |
| `sessions` | The whole session list. |
| `notifications` | Every unacknowledged notice, newest first. |
| `conversation` | A change to a watched conversation. |
| `conversation_ended` | `session`, `message` describe why a watched conversation ended. Watch again to retry. |
| `terminal_screen` | The current viewport and observed activity of a watched terminal agent. |
| `terminal_ended` | `session`, `message` describe why a terminal watch ended. |
| `work` | Every branch and pull request in progress. See [Work in progress](#work-in-progress). |
| `computers` | `computers`: every [other computer](#other-computers) that let the phone in, whenever that changes. |
| `closing` | `message`: the bridge is about to exit, such as when the daemon stops. |

### Notifications

Start `notifications.watch` after reconnecting to get the daemon's current
unacknowledged attention. A pending question or approval has kind `waiting`.
`failed` and `succeeded` describe run outcomes. Use `kind` to include those
outcomes alongside requests. The `asks` flag identifies notices that ask the
person to act. The `request` detail, when present, distinguishes a question,
approval or consent request.

Acknowledgement uses the exact notice ID. A newer notice for the same
conversation has its own ID.

### Push wake

With `push_wake`, the computer can wake the phone through its push service
while the app isn't connected. The welcome's `push` says how:

- `vapid` is the computer's VAPID public key (RFC 8292): an uncompressed P-256
  point, base64url without padding. Subscribe with it as the application
  server key. When it differs from the key a subscription was made with,
  subscribe again; the push service refuses the computer's wakes to the old
  subscription.
- `challenge` is 32 random bytes, base64url without padding, new for each
  connection. The phone signs it to prove which paired phone it is.

Register the subscription on every connection:

```json
{"type":"request","id":9,"op":"notifications.register","params":{"phone":"SHA256:lbms…","endpoint":"https://fcm.googleapis.com/fcm/send/…","p256dh":"BCVx…","auth":"BTBZ…","signature":"AAAAC3Nz…"}}
```

- `phone` is the SHA-256 fingerprint of the phone's pairing key, as
  `ssh-keygen -l` shows it. Registering fails with `not_found` unless that key
  is paired with this computer for the app.
- `endpoint` is the subscription's public HTTPS URL, at most 1024 bytes.
- `p256dh` is the subscription's uncompressed P-256 public key and `auth` its
  16-byte secret, both base64url.
- `signature` is the pairing key's SSH signature, base64url, over the bytes
  below. A signature by another key, one that names another algorithm than the
  key's, or one over another connection's challenge or other fields, fails with
  `not_allowed`.
- A malformed endpoint, key or signature fails with `bad_request`, and a
  connection whose welcome had no `push` gets `unavailable`.
- Registering again replaces the phone's subscription.
  `notifications.unregister {phone, signature}` removes it, and succeeds when
  there is none.

What the phone signs is a series of SSH strings, each its length as four
big-endian bytes followed by its bytes:

| Op | Strings, in order |
| --- | --- |
| `notifications.register` | `cagents-push-register-v1`, the challenge's 32 decoded bytes, then `phone`, `endpoint`, `p256dh` and `auth` exactly as sent, in UTF-8 |
| `notifications.unregister` | `cagents-push-unregister-v1`, the challenge's 32 decoded bytes, then `phone` |

`signature` is the signature as SSH public key authentication sends it: the
string `ssh-ed25519` or `ecdsa-sha2-nistp256`, then the string holding the
signature. For Ed25519 that is the 64-byte signature of the bytes above. For
P-256 it is `mpint r, mpint s` of an ECDSA signature over their SHA-256.

For example, the Ed25519 key whose 32-byte seed is the bytes 0 to 31 has the
public key `ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAOhB7/zzhC+HXDdGOdLwJln5NYwm6UNXx3chmQSVTG4`
and the fingerprint `SHA256:lbmsoA0yIEcEiVDRnMWuzm+nV+3ZEEpVIURqFoeSspg`. With
the challenge `oKGio6SlpqeoqaqrrK2ur7CxsrO0tba3uLm6u7y9vr8` (the bytes `a0`
to `bf`), the endpoint `https://fcm.googleapis.com/fcm/send/dSHQ9ZDV2wk:APA91bG`,
and RFC 8291's example `p256dh` and `auth`, registering signs these 294 bytes,
in hex, a blank line between strings:

```text
00000018636167656e74732d707573682d72656769737465722d7631

00000020a0a1a2a3a4a5a6a7a8a9aaabacadaeafb0b1b2b3b4b5b6b7b8b9babb
bcbdbebf

000000325348413235363a6c626d736f41307949456345695644526e4d57757a
6d2b6e562b335a4545705649555271466f6553737067

0000003768747470733a2f2f66636d2e676f6f676c65617069732e636f6d2f66
636d2f73656e642f64534851395a445632776b3a41504139316247

00000057424356787372374e5f654e6756527176487444307a545a734563362d
56562d4a764c65786871557a4f526378614f7a69362d41595758765442486d34
626a79506a7337566438705a4748365352706b4e746f4941697734

000000164254425a4d714848367234547473374a5f6153496767
```

and sends the `signature`
`AAAAC3NzaC1lZDI1NTE5AAAAQMrOBiS3PRPJJ3sOSSCu0l0DKHXiu955AiGXOe35oHowDpgXTP0MUbrxldbJ7lY6sR_01S7YaITspxO3-g01fwU`.
`crates/mobile-api/fixtures/v1.jsonl` records that request.

Each wake is an RFC 8291 `aes128gcm` message whose plaintext is its kind, a
colon and 16 random bytes in base64url, such as `n:3q2-7wAAAAAAAAAAAAAAAA`. It
carries no notice. On any wake, connect and read the notices with
`notifications.watch`, then show or withdraw alerts to match.

| Kind | `Topic` | `Urgency` | Sent when |
| --- | --- | --- | --- |
| `n` | `needs` | `high` | An agent waits on the person or failed, and the notice is still unread. Past 20 in an hour, `normal`. |
| `d` | `done` | `normal` | An agent finished, when the person asked to hear about that. |
| `c` | `clear` | `normal` | A notice that woke the phone was read or resolved elsewhere. |

The computer doesn't wake a phone that registered on a connection which has
`notifications.watch` open, as long as the phone keeps sending requests at
least every 15 seconds or so, such as `ping`. When that watch or connection
ends, it wakes the phone once for the notices that arrived meanwhile and are
still unread, with the kind they call for. It sends no `c` wake for a notice
read while the phone watched, nor to a phone that wasn't woken for the notice.

Only after an `n` wake should a failed fetch post a generic alert, such as
“An agent needs you”. Ignore a kind you don't know. A push service may or may
not collapse undelivered wakes that share a `Topic`, so the phone can receive
several wakes for one change; each just means fetch again. Wakes to one phone
are at least 10 seconds apart.

The computer stops waking a phone whose pairing is removed or replaced, and
forgets a subscription its push service reports gone. Registering on every
connection covers pairing again, a new subscription and a new `vapid` key.

### Sessions

Each session has an `id`, its `lineage` (the conversation it continues),
`surface` (`chat` or `terminal`), `provider` and `provider_label`, `title`
(the label from an agent's first accepted task, when available),
`project`, `directory`, `activity` (`idle`, `working`, `waiting`, or
`unknown`, as for one that has exited),
`exited`, `failure`, `limit`, `active_at` (Unix milliseconds) and `watchable`. A
session started as an agent has `agent`, with its `owner` (`user`, `session`
or `automation`), the owning session's `owner_lineage`, and `run`, its run
state. On a listed terminal agent, `terminal_watchable: true` advertises
`terminal.watch`. The existing `watchable` field describes
`conversation.watch`.

An agent that does nothing itself while a command or other task it left
running goes on, or that is set to run again by itself, has `background`,
which says so for a person: `Waiting for a background command: cargo build`, or
`Runs again by itself`. Its `activity` is `working` while its own
work waits for that, and `idle` once it finished otherwise. A conversation's
`state` has the same field. Computers from before it leave it out, and so does
an agent with nothing running or scheduled; some leave it out of a scheduled one.

`standing` says what the agent is doing where `activity` has no word for it, and
goes in its place: `starting`, `stopping` (on a turn it was asked to stop),
`background` (its work waits for what it runs), `left_running` or `scheduled`
(it finished, and `background` says the rest), `limited` (a usage limit stops
it, though a subagent may still work), `failed`, `crashed`, `cut_off` (the
computer or cagents went down while it worked) or `not_connected` (the computer
lost touch with it, so nobody can say). It is left out when `activity` says it
all, when the agent waits for the person, once it has exited, and by computers
from before it; go by `activity` then, and for a value you don't know. A
conversation's `state` has it only for `starting`, `stopping`, `background`,
`left_running` and `scheduled`; the session's own says the others.

On a computer with the `sidebar` feature, a session also says where it is: `project_id`, the project it works in;
`channel`, the channel it is shown in; and `worktree`, the linked worktree
it works in, by branch, or by directory name when no branch is checked out
there (absent in the project's main checkout). A `waiting` session whose
provider says what it waits for has `waiting_for`: `approval`, `question`
or `plan`.

An agent that asked to save a command or an automation, which the person has
yet to decide, is `waiting` for `approval` too, whatever else it does. It has
no `request`, as only the window on the computer decides it. Its
`saved_request` says so and what it asked: `Decide on your computer: Save the
command “Release notes”`. Show that as it is. The conversation's `state` and
`requests` don't tell of it. Its `waiting` notice has the same `preview`.
Computers from before it leave it out and say what the agent does otherwise.

On a computer with the `request_summaries` feature, a `waiting` chat
session whose request the computer can put in a line has `request`, with
its `kind` (`approval`, `question` or `consent`, as for a pending request)
and `summary`: plain text without line breaks, at most 160 characters, cut
with an ellipsis. It is the question asked, with `(+N more)` when there are
others, the tool and what it acts on (`Bash: cargo test`,
`Edit src/invoice.rs`), or a plan's first line. An approval's starts with
what the call does, read from its input and never from the agent's account
of it; a script shows its first line that does something, then an ellipsis.
What it asks beyond that follows in brackets
(`Run: rm -rf build (in /srv/other)`,
`Write anywhere in / (changes 1 file now)`): `folder may differ` where only
the folder a command runs in is unknown, `asks for more` where it takes
more words. Where the call doesn't tell what it does, the agent's own words
may follow, quoted (`Run a command, described as “npm test” (asks for
more)`). Give an approval's `summary` the lines it needs, since its end says
what else is asked. Show it where the person
decides what to open first; the conversation's `requests` carry the whole
request. A terminal agent has none.

The event's `projects` lists the computer's open projects in the order its
desktop sidebar does, each with an `id` (what sessions name in
`project_id`), a `name` and its `channels`, in the sidebar's order. A
channel has an `id` (what sessions name in `channel`), a `title`, empty
until it is named, and the `worktree` it works in, named as a session's
is. A session's channel can belong to a project other than its own when it
was moved there. A computer with nothing open sends an empty list. One
that couldn't read its projects for this snapshot leaves `projects` out, as
a computer without `sidebar` does; show the sessions grouped by `project`
then.

A watch sends a complete snapshot first. Changes on the computer trigger
fresh snapshots, and several changes may be reflected in one event. The
bridge stops following a list on its matching `unwatch` or when the SSH
connection closes. The wire format is the same on earlier v1 servers,
which check every two seconds.

### Answering from the session list

On a computer with the `answer_unwatched` feature, a session's `request`
also has `id`, the request's ID as the watched conversation's `requests`
name it, and `token`, which names exactly the request summarised: a request
the agent changes, or asks again after a restart, gets a new token. When
`summary` shows the whole request, `request` also has `quick`, the answers
the person can give in one tap, each with a `label` for its button, the
`action` and `answers` to send, and `declines` when it turns the request
down:

- an approval offers allowing it once and refusing it once, as the agent
  itself reads its answers: never a lasting permission or refusal, nor
  one that also stops the agent's turn. An approval without both offers
  neither. Only an approval the daemon reads from the call itself can show
  whole: a command Codex asks to run as written in the session's own
  directory, a command Claude Code asks to run as written in its shell, or
  a Claude Code tool call whose single argument is text. A subagent's
  command, or one asked after a call that may have changed the shell's
  directory, shows whole only when it starts by going to a directory it
  names in full. What the agent wrote around it, such as its reason, never
  makes a summary whole.
- a question with one field and at most two short choices, none described
  further, offers each choice. Claude Code describes every choice of its
  questions, so they offer nothing.

Anything else, such as a plan, a form, a command cut short or one asked
with more than its text (to run outside the sandbox, in the background,
for longer than usual or in another directory, say), offers nothing: open
the conversation to answer it.

The bridge offers the feature when the computer's cagents daemon takes
answers through `chat.answer_pending.v1` and provides their tokens through
`mobile.sessions.v2`, `mobile.sessions.v1` or `chat.pending_requests.v1`.
A `mobile.sessions` read returns the request summaries and their tokens with
the session list; its second revision also says what each session left
running or has scheduled.

`request.answer` sends an answer, a `quick` one or one the person composed,
with the `token` instead of the request's `id`, and needs no watch. It is
checked as `conversation.answer` is, and refused when the answer can no
longer reach the request the person read:

- `not_found` when the request was already answered, withdrawn or changed;
- `not_allowed` for a lasting permission, a plan approved into a mode
  that edits without asking, or an action that neither allows nor refuses
  the request once as the agent reads it, such as one that also stops the
  agent's turn, which only the conversation can give;
- `unavailable` when the session couldn't take the answer in time, such
  as while it restarts. The answer was not given.
- `outcome_unknown` when the session took the answer but didn't confirm it
  in time, or the computer's daemon never said whether it did. It may have
  been given: read the sessions again rather than answering again.

The bridge gives one unwatched answer at a time, answering a second with
`unavailable` until the first is settled; the phone's other requests go on
meanwhile.

A lost connection to the computer while answering leaves the answer
equally unknown. `ok` means the session took the answer for that request.

### Conversations

A client keeps a conversation's items by `id` and shows them in `order`:

```json
{"type":"event","event":"conversation","data":{
  "session":"0b5f…","reset":false,
  "state":{"activity":"working","busy":true,"ready":true,"exited":false,"has_earlier":false,"loading_earlier":false,"requests":[],"queued":[],"plan":[],"subagents":[]},
  "items":[],
  "appends":[{"id":"msg-7","offset":120,"text":" and the tests pass.","at":1795000000000}]}}
```

- `reset` replaces everything held: `items` is the whole window and `order`
  is present.
- `state` is sent whole every time.
- `order`, when present, is every item's ID in display order.
- `items` are new or changed items, each replacing what is held under its ID.
  So every ID in `order` is either held or in `items`; an ID that is neither
  means the client missed an update, and it should watch the conversation again.
- `appends` add streamed text to held text items, in order. `offset` is the held text's
  length in UTF-16 code units, which is what a Kotlin or Java `String`
  counts. If a client's copy has a different length, it missed something and
  should watch the conversation again.

An item has a `role` (`user`, `assistant` or `system`), `started_at` and `at`
times, and a `kind` with its own fields: `text`, `command`, `changes`,
`web_search`, `tool`, `image` or `delivery`. Command and tool output is
clipped to its last 4 KiB and tool input to its first 2 KiB, with `clipped`
set. A tool can additionally set `output_clipped` when its output preview
was clipped. File changes carry paths and line counts. A changed file's
`path`, and a renamed one's `from`, are relative to the conversation's
directory where they lie in it, without `.` or repeated separators, so one
file is always named the same way; a path outside it is sent as written.

#### Earlier and newer messages

A watch starts with a conversation's newest items, whatever the computer's own
windows show. While `state` has `has_earlier`, `conversation.load_earlier` adds
older ones, and what was loaded stays. It is answered once they are there, or
with an error when they can't be read or take longer than 30 seconds. Those
that come after that still show. `loading_earlier` is set meanwhile.

The window holds about a thousand items. Once it is full, newer items are left
out: loading earlier ones moves it back, and items that arrive don't push out
the first ones it shows. `state` then has `has_later`, and the last item in
`order` is a `system` text item with the ID `cagents:newer-messages` that says
so. A client can show a button there instead. `conversation.latest` goes back to
the newest items, and so does sending a message while `has_later` is set.

A message sent from a full window, or its answer, can be what is left out. A
client whose person is at the end when `has_later` appears, as after sending,
asks for the newest items itself, with `following` set to true. That is answered
`ok` and changes nothing where others read the same window or the conversation
ended.

The computer keeps the loaded items of the last few conversations a connection
watched. A client that watches one again passes `returning`: true when the
person comes back to a conversation they had open, such as from the background,
which goes on where it was; false when they open it, which starts at the
newest items. A new connection starts at the newest items either way.

A conversation that ended, or whose idle provider the computer stopped, keeps
the items that were loaded. One whose provider process an older cagents started
has a single window that all its readers share, so loading earlier items or the
newest ones moves it for all of them.

#### Steps as the desktop names them

With `step_titles`, every item but `text` and `delivery` carries a `step`:
what the desktop's row for it says, computed by the same code. One exception:
a step that messages or starts another agent is named here as the command or
tool it ran, where the desktop names the agent.

```json
"step":{"verb":"Read","label":"src/report.rs","path":true,"tally":"read"}
```

- `verb` and `label` are the row's words, "Read" and "src/report.rs", "Ran"
  and "cargo test in crates/cli", "Searched" and "for invoice in src". A
  shell command is named by what it did, a tool call from its whole input
  rather than the clipped one sent. `verb` is empty where the label says it
  all. Paths are relative to the conversation's directory where they lie
  in it, and written from `~` in the home directory.
- `path`, when true, says the label is the path of the one file the step
  acted on, which the desktop shows by its last components.
- `tally` is what the step counts as in its group's one-line summary,
  "Edited 2 files, ran 3 commands, read a file": `edit`, `preparing` (an edit
  still describing itself), `run`, `read`, `search`, `list`, `web`, `tool`,
  `skill`, `context` or `image`. Read an unknown one as `tool`. `count`,
  absent for one, is how many it counts as: the files an edit changed or a
  shell command read, and at least one. The desktop counts a file edited
  twice in one group once, by its `path`.
- `label` is a single line of at most 240 characters.

Each changed file's `preview` is the desktop's edit card: its first four
changed lines, each led by `+` or `-`, without context lines or the
indentation a hunk's lines share, and an empty string between lines from
different hunks. It is absent when the patch shows no lines.

`state.finished` closes a settled conversation, as the desktop's "Finished
5 min ago" does: `{"outcome":"finished","at":1795000000000}`, with `at` in Unix
milliseconds. `outcome` is `finished`, `finished_with_error` (an error still
stands), `stopped` (the person stopped it), `failed`, or `unknown` (the
provider never said how it ended, so its work may or may not be done; read an
unknown value as this too). It is absent while the agent works, while a
message waits to be sent, while later items are still to load, and when the
turn's end isn't known. The outcome is kept from when the turn ended: only the
provider's own later account of that turn, that it was stopped or its outcome
is unknown, changes an ordinary finish.

`state.last_active` is the newest time in the last exchange, in Unix
milliseconds, when the conversation is at rest but nobody saw a turn end (for
example, a chat reopened after its process exited). It is absent whenever
`state.finished` is present, while the agent works, waits, asks, queues or
loads history, or while an error stands.

On a slow connection, updates are combined: the bridge holds back while
the phone is behind and then sends everything that changed since the last
update it sent.

`state.requests` holds what the conversation waits for the person to decide.
Each request has a `kind` (`approval`, `question` or `consent`), a `title` and
`description`, its `fields` and its `actions`.

An approval's `description` says all it asks in one text, with the patch as a
fenced block. A computer that can tell the rest of it apart also
sends `parts`, each plain text:

| Field | Meaning |
| --- | --- |
| `heading` | Who asks and what for, as `Codex wants to run a command`. |
| `reason` | Why, in the agent's own words. |
| `literal` | The command to run, or a tool's input, exactly as asked. |
| `files` | The path of each file it would change, in the patch's order. |
| `notes` | What else would happen that the command or the patch doesn't show, a sentence each. |
| `details` | Facts with a `label` and a `value` of one line or more, such as where a command runs. |
| `unshown` | What of the request can't be shown, as a sentence. Show it with the request. |
| `allows` | The action that allows the least. Offer it first. |
| `main` | The same action, when it may be drawn as the main answer. Draw no other as that, and none when this is absent. |
| `refuses` | The action that refuses this request and nothing more. |

A field with `choices` takes one of them, or several when `multiple` is set.
With `typed_answers`, a field whose `choices_only` is false also takes an
answer the person types: one value in place of a choice, or one more value
beside those chosen when `multiple` is set. Without the feature, offer only
the choices. A field without choices takes typed text.

### Composing

With `queue_control`, a conversation's `state.controls` says what its
provider does with what the person writes while a turn runs:

| Field | Meaning |
| --- | --- |
| `steer` | A message sent with mode `steer` reaches the running turn. |
| `queue` | A message sent with mode `queue` waits for the turn to end. |
| `remove_queued` | `conversation.remove_queued` can take back a message in `state.queued`. |
| `send_queued_now` | `conversation.send_queued_now` can be asked for now: something is queued, and the provider takes it into the running turn or, holding it after a stop, starts the next one with it. It is false while an earlier request is under way or was declined, and while a stop settles. |
| `compact` | `conversation.compact` can summarise the history between turns. |

A message in `state.queued` names its attached files in `files` and its
images in `text`. Its optional `timing` says when the agent will take it.

| Timing | When the message goes |
| --- | --- |
| `next_step` | At the agent’s next step, including a message steered into the current turn. |
| `next_turn` | At the start of the next turn. |
| `after_compaction` | Once the agent finishes compacting the chat. |
| `held` | When the person sends it, as after a stop or refusal. |

A message marked `with_agent` has already been handed over. It cannot be
removed or sent earlier. On older computers, where `timing` is absent, the
phone shows these messages as going at the agent’s next step. It shows
other messages as waiting for the turn to end or, with no turn running,
for the person to send them.

Offer only what the conversation’s controls allow. `send_queued_now` sends
every message still on the computer, including steered messages. Leave
messages marked `with_agent` out of its count. `state.send_now` can be
`requested`, `delivering` (the turn takes them in without stopping),
`stopped` (the turn stopped and they start the next one) or `declined`
(the queue keeps its original timing).

A conversation update carries a `catalog` with a reset and whenever the
catalog changes. Keep the last one a watch sent:

```json
"catalog":{
  "models":[{"id":"opus","label":"Opus","reasoning":["low","high"]}],
  "permission_modes":[{"id":"default","label":"Ask before edits","description":"Review tool requests before allowing them"}],
  "commands":[{"name":"review","description":"Review the diff"}],
  "skills":[{"name":"release","description":"Cut a release","invocation":"/release"}]}
```

- With `chat_settings`, `models` lists the models the person can switch to,
  and is empty when the provider doesn't let them. `state.model` names the
  current one. `reasoning` lists each model's own levels, and
  `state.reasoning` is the current level. `conversation.set_model` without
  `reasoning` returns to the provider's default level, so when switching
  models keep the current level by sending it, if the new model offers it.
- `permission_modes` lists the modes in the provider's order, named and
  described as the desktop names them. `state.permission_mode` is the
  one chosen last, when the provider has said.
- `state.fast_mode` is present when the provider has a fast mode. Its `state`
  is `off`, `on` or `cooldown`, which means on but resting after heavy use.
  While `disabled_reason` is present, it can only be turned off; the reason
  is written for the person, such as "Fast mode is disabled by the
  organization."
- A Codex turn keeps the permission mode it began in. One chosen meanwhile
  counts from the next turn; where it allows more, the bridge's computer answers
  what the turn still asks as that mode would. `state.permission_mode` names it
  at once, and the `description` of the mode the turn keeps says that it is in
  force until the turn ends, unless `YOLO` leaves no difference to notice.
  Where the turn, or a subagent that outlasts it, was given further access that
  it keeps, the `description` of the mode chosen says that instead. The bridge
  names the turn or subagent when it knows which one has the extra access,
  even before a reconnect has listed the subagents. It also says when choosing
  Workspace write already lets the turn change files in the chat's folder.
  Choosing that one again takes the choice back.
- With `slash_commands`, `commands` are the provider's own, named without
  their `/`, and `conversation.send` resolves a message as the desktop
  composer resolves a draft. Sent with mode `send`, a message that is `/`, a
  command's name in any case, and any arguments runs that command, spelled as
  the provider lists it; `/compact` compacts where `controls.compact` is set
  even when the provider lists no such command. With mode `steer` or `queue`,
  a command is words to the running turn. A command sent outright with a
  photo is refused. Where the conversation has permission modes, `/permissions` is
  refused: use them instead.
- A skill is named inside a message. The computer rewrites each `/name` that
  names a skill to the skill's `invocation`, the way the provider loads it,
  so a phone can offer every skill as `/name`. Insert `invocation` itself
  where it differs, except a Codex link, `[$name](path)`: `$name` is enough
  there, unless another skill has the same name.

The computer checks each composing op, and each message, against the
conversation as it stands, and says why it refuses in words for the person:

| Code | When |
| --- | --- |
| `not_allowed` | The provider lacks the control; the conversation is read-only or has ended; the queue can't be sent now; fast mode can't be turned on; Codex is mid-turn for a permission change; a command or compaction is sent during a turn. |
| `bad_request` | A model, level or permission mode outside the catalog; `/permissions`; a command with a photo. |
| `not_found` | A queued message that already left the queue; nothing is queued. |

### Transcript details and images

The `conversation_details` feature advertises these operations.
The transcript keeps sending compact previews. Request detail when the person
opens a row, using an item ID from the current watch. A diff's path must be
one of the files in that item, as it was sent. The full path the computer
reports for that file is accepted too. It selects reported edits in transcript order,
including failed or pending edits that have recorded patches.

The first request omits `cursor`. For another page, echo `page.next` as
`cursor` with the same operation, item and path on the same watch. An absent
`next` marks the last page. If the saved content changes or the watch ends,
restart from the first page. The bridge accepts one detail request at a time
per connection. Item IDs, paths and cursors may be at most 64 KiB, 4 KiB and
512 bytes respectively.

```json
{"type":"ok","id":20,"page":{"kind":"output","text":"Build completed.\n","next":"…"}}
```

- An `output` page carries up to 128 KiB of UTF-8 text. Concatenate it with
  the previous pages. The bridge can serve up to 32 MiB of saved output per
  item. It reads the computer's cached source and can only show the output
  the provider supplied and the computer retained.
- A `diff` page carries up to 256 KiB of patch data. Each `patches` entry
  contains `item`, `offset` in UTF-8 bytes and `text`. An offset of zero
  starts another reported patch. Other offsets continue the preceding patch.
- An `image` page carries up to 192 KiB of raw bytes encoded in `base64`.
  Decode each page separately and concatenate its bytes. Images up to 8 MiB
  can be read: those the computer stored for the conversation, and those an
  agent's tools returned. Other image rows show a description. Each
  connection holds one image transfer at a time. Requesting a different image
  starts a new transfer.

#### Pictures in an answer

On a computer with the `pictures` feature, an item carries `pictures`: for an
agent's text, the files on the computer its Markdown images name, and for an
`image` item, the image it is.

```json
{"id":"3f1c9a7be0d24c58","address":"/tmp/before.png","width":1080,"height":2400,"version":"18a2-5f"}
```

- `address` is the image's address in the text, by which to find the picture
  for each `![…](…)`. It is absent for an image item.
- `width` and `height` are the size it shows at, so its place can be held
  before it loads. They are absent when the computer couldn't tell.
- `version` changes when the file does. Keep a loaded picture under it.
- `changed` says the file was written again after the text that shows it, so
  it may not be what the text meant.
- `unavailable` says, for the person, why there is nothing to load.

To load one, send `conversation.image` with the item and the picture's `id` as
`picture`, and page through it as above. The computer finds the file itself,
from the text it holds: an address or path names nothing here. It sends only
PNG, JPEG, GIF and WebP files, whatever the text names, up to 8 MiB. Images in
the person's own text have no `pictures`, and neither have those on the web:
nobody fetches them, since that would tell their host about the conversation.
A picture named by its GitHub address at a full commit, such as a pull
request's, is read from the conversation's own repository when that holds the
commit.
Files are looked at when the text first names them, and again when a watch begins
and when a turn ends.

An agent can be led to name a file, by a page it read for one, so a phone that
may only read is shown none: `pictures` is in its welcome's `withheld`, and it
opens the images the computer stored, as before.

#### Sending images

For `conversation.send_image`, encode a non-animated PNG up to 512 KiB and
2048 pixels per side in standard padded base64. `name` is a display name of
up to 256 UTF-8 bytes, and `text` is up to 64 KiB of UTF-8 text or empty.
The image is stored on the conversation's computer and goes through the same
send or queue as a desktop attachment. The computer numbers the stored image
and appends its reference, such as `[Image 12]`, to `text`, even an empty
one, unless `text` already contains it, so the phone need not know the
number. `conversation.send_image` is an op of its own so that a server
without it refuses the whole request with `unknown_op`.

With `multiple_images`, `conversation.send_images` sends 1 to 5 images, in
order, with one message. Each entry of `images` has the `name` and
`png_base64` that `conversation.send_image` takes, on the same rules, and
the computer appends each image's reference in turn, skipping one `text`
already contains. A conversation that can take images refuses the message
with `bad_request` for no images, more than 5, one that isn't a valid PNG,
a name over 256 bytes or text over 64 KiB, before any is stored. Five
images at their largest fit in the client line limit with the longest text.
Send a single image with `conversation.send_image`, which every computer
with `conversation_details` takes, and send `conversation.send_images` only
to a computer that advertises `multiple_images`. One from before it refuses
a small request with `unknown_op` rather than sending the message without
its images, but closes the connection on a line over its 1 MiB limit, which
two large images exceed.

### Files

On a computer with the `attach_files` feature, a message can carry files that
aren't images. Each is sent ahead of the message with `file.stage`, in parts,
since a client line holds only so much and a slow link must stay free for
answers between them:

```json
{"type":"request","id":90,"op":"file.stage","params":{"upload":"5b1c…","name":"build.log","total":300000,"sha256":"7ba4…","offset":0,"base64":"…"}}
{"type":"ok","id":90}
{"type":"request","id":91,"op":"file.stage","params":{"upload":"5b1c…","name":"build.log","total":300000,"sha256":"7ba4…","offset":262144,"base64":"…"}}
{"type":"ok","id":91}
{"type":"request","id":92,"op":"conversation.send_files","params":{"session":"0b5f…","text":"Why does it fail?","files":["5b1c…"]}}
{"type":"ok","id":92}
```

- `upload` is a fresh UUID for each file. `name`, `total` (the file's size)
  and `sha256` (lowercase hex) are the same with every part.
- A part carries up to 256 KiB before base64. Send the next once the last was
  answered; parts go in order, with none left out. An `error` ends the file,
  and it starts over under a new `upload`, or, with `resume_uploads`, from
  what `file.resume` then answers.
- A file is 1 byte to 32 MiB, and a connection holds at most 5 files, and 64
  MiB, that it hasn't sent. The computer also refuses one its disk has no room
  for. The message of each refusal says why.
- `name` is up to 255 bytes. The person and the agent see it; the computer
  never uses it as a path.

`conversation.send_files` sends the message with the files, in order, after
any `images`. Files reach the agent as those attached on the desktop do: what
the provider takes in a message goes in it, and it reads the rest from where
the computer stored them.

A staged file belongs to the connection that sent it. A message takes its
files with it, so repeating the request is refused with `not_found` rather
than sending it twice. A message refused before it reached the agent, such as
one to a conversation that has ended, leaves them staged. The computer removes
those dropped with `file.discard` or still staged when the connection ends, so
a client keeps its own copy until the message is sent.

With `resume_uploads`, a client keeps one `upload` for a file for as long as it
tries to send it, and asks for it with `file.resume` on each connection before
its first part:

```json
{"type":"request","id":93,"op":"file.resume","params":{"upload":"5b1c…","name":"build.log","total":300000,"sha256":"7ba4…"}}
{"type":"ok","id":93,"received":262144}
```

`received` is the `offset` of the next part: 0 to start from the beginning, or
`total` when the file is already whole and staged. After it the file is staged
on this connection as far as that, and counts toward what the connection holds.
A file whose bytes don't match its `sha256` at the end is refused and forgotten,
so asking again answers 0.

What arrived is removed once a message has taken the file, or with
`file.discard`. Otherwise it stays for at least a day after its last part,
unless what phones left comes to over 256 MiB: the oldest beyond that go first.
The computer removes both when a phone next connects, and when a connection
first sends a file, so while no phone does, it can stay longer than a day.

### Messages whose answer was lost

A connection can end between a message and its answer, and a phone can end
with it. With `message_keys`, a client gives each message a `key`, a fresh UUID
in the params of `conversation.send`, `conversation.send_image`,
`conversation.send_images` or `conversation.send_files`, and keeps it with the
welcome's `service` before it sends. The computer delivers a message at most
once under its key. On any later connection the client asks:

```json
{"type":"request","id":95,"op":"message.outcome","params":{"key":"0d5f…","service":"…"}}
{"type":"ok","id":95,"message":"not_sent"}
```

| `message` | Meaning |
| --- | --- |
| `sent` | The conversation has it. |
| `not_sent` | The conversation never got it, and the computer now refuses it under that key, so it can't arrive late. It is safe to send again under a new key. |
| `pending` | The provider was given it and has yet to answer. Ask again. |
| `unknown` | It may have been sent. The person should look at the chat before sending it again. |

`service` names what the connection sends to: hand it back as it came. Only
the same service can say `not_sent`; asked after a restart of the computer's
background service, a message it has no record of is `unknown`. Treat a value
you don't know as `unknown`.

Without `message_keys` a message whose answer was lost may have been sent, and
only the conversation shows it. An older computer ignores `key`.

### Terminal screens

Clients can follow one terminal per connection. Use the listed session's
exact `id` and check `terminal_watchable` before opening. Unwatch when
leaving the view or moving the app to the background. A dropped connection
detaches the watch. Following from a phone preserves the terminal's size
and desktop scroll position.

Each `terminal_screen` replaces the previous screen for its `session`.
`columns` and `rows` are the host viewport dimensions. `lines` holds
the visible rows in screen order as plain text, with internal spacing and
blank rows preserved. Hidden terminal cells appear as spaces. Clients can
show the rows in a fixed-width font with horizontal scrolling. `activity` is the provider state the host observed,
and `last_output_at`, when present, is Unix milliseconds of observed
terminal output. An absence of recent output alone does not imply that the
agent is idle or needs input.

A screen can contain up to 128 rows, 2 KiB of UTF-8 per row and 32 KiB of
UTF-8 in total. Newest visible rows take priority. When the bridge drops any
rows or clips a row, it sets `clipped`. A slow link gets the latest screen
available when the writer catches up. The data is a viewport, so a new
screen can overwrite text that was previously visible.

The watch follows the selected terminal's current viewport. It ends when the
daemon observes that the agent has left the terminal. The viewport can include
shell text during that transition.

`terminal_ended` means the terminal can no longer be followed. Show its
`message` alongside the last received screen. If the provider leaves the
terminal, the watch can end before the daemon observes an exit status.
The API offers no terminal input or resizing. Conversation commands still apply
only to watched native chats.

#### What is above the screen

On a computer with the `terminal_history` feature, `earlier` on a
`terminal_screen` says that the terminal keeps rows above it. A program that
draws the whole screen itself, as an editor does, keeps none.

`terminal.history` answers with a `history`: its `columns`, its `lines` as a
screen's and, while there are more above them, `above`. The first request,
without `above`, reads the newest rows, the screen's own included and up to a
screen more. To read on, send the `above` of the page on top: the answer has the
rows directly above that page, some 200 of them. Treat `above` as opaque. A row
longer than 2 KiB is cut there, without saying so. Reading moves neither the
live screens nor any window on the computer.

The rows are a copy from when they were read, so show them in place of the live
screen, which still changes, rather than above it, with a way back to it. An
`above` stays good while output arrives, and on a later watch or connection,
so what was read can stay on the phone while it is locked or offline. The
terminal has to be watched, and its first screen received, before a request.
When a page can't be read, it fails with `unavailable` and the `message` says
why; the same request can be sent again. It fails with `not_found` once the rows
it names are gone, because the output was cleared, the terminal dropped them as
its oldest or its width changed: start again without `above`. The same goes for
rows that moved by more than some 4,000 while a full terminal dropped its
oldest.

```json
{"type":"request","id":67,"op":"terminal.history","params":{"session":"0b5f…"}}
{"type":"ok","id":67,"history":{"columns":80,"lines":["Running tests","  3 passed"],"above":"412-80-8-9f86d081884c7d65"}}
{"type":"request","id":68,"op":"terminal.history","params":{"session":"0b5f…","above":"412-80-8-9f86d081884c7d65"}}
```

### Work in progress

With the `work` feature, a client can show what the person could read,
change or land: open pull requests, and branches with commits or uncommitted
changes of their own. What was left in a project's main checkout is listed too:
changes nobody committed, or commits on its default branch that aren't pushed.
It is the work that the desktop's Candidates lists, named in the same words. A
phone needs no permission for it beyond being paired.

```json
{"type":"event","event":"work","data":{
  "projects":[{"id":"/home/me/shop/.git","name":"shop"}],
  "items":[{"id":"5f0c…","project":"/home/me/shop/.git",
    "title":"Total invoices by currency",
    "summary":"Invoices in two currencies no longer add up as one.",
    "branch":"invoice-totals",
    "pull_request":{"number":12,"url":"https://github.com/acme/shop/pull/12",
      "state":"open","review":"required",
      "checks":{"passed":3,"failed":1,"pending":0,"cancelled":0,"skipped":0},
      "updated_at":1700000041000},
    "size":{"added_lines":14,"removed_lines":3,"files":1},
    "uncommitted":1,"unpushed":true,
    "touched_at":1700000040000,"sessions":["8d4f…"]}]}}
```

`projects` has every project the computer follows work in, by the `id` the
`sessions` event gives it, each with a `problem` when its work may be missing
or out of date, and `reading` until its branches and pull requests have been
read once, when none listed doesn't mean there are none. `items` are last touched first. An item keeps its `id` when
its branch gets a pull request, and names nothing on the computer. `title` is
the best name there is for the work, and `summary` the first sentence written
about what it does. What was left on a project's default branch has the branch's
name for its `title`, and for its `summary` how many commits aren't pushed, if
any. `branch` is absent for a pull request whose branch isn't on the computer. `size` counts what its commits change, once measured, and
`uncommitted` the files changed in its checkout since; `unpushed` says the
computer has commits the pull request lacks. `touched_at` is Unix
milliseconds to the minute. A `stale` item is one nothing has touched for as
long as the person's settings call stale, which a client may fold away.
`sessions` are the `id`s of those at work in its checkout. `sent_back` is what
became of its open pull request's conflicts, failed checks and refused reviews:
a `text` in the desktop's words, such as "Sent back to its agent", and
`needs_you` when the person has to do something about it.

A pull request's `state` is `open`, `merged` or `closed`, and `review`, when
GitHub has a decision, `approved`, `changes_requested` or `required`.
`checks` counts them by outcome; it is absent when there are none.
`updated_at` is when GitHub last changed it, so what `work.pull_request` said
stays good while the item's `pull_request` stays the same.

`work.pull_request` reads the pull request as GitHub has it now: its `title`,
`body` in GitHub's Markdown, `author`, the `head` branch and the `base` it
merges into, `draft`, `conflicts` and `review`, and each of its `checks` with
its `name`, `workflow`, `state` (`failed`, `pending`, `passed`, `cancelled` or
`skipped`) and the `url` of its log. Those that failed come first. Its
`range` names the commits it is about.

`work.changes` lists what the commits of that `range` change, and goes on to
those the computer has beyond the pull request's when the item is `unpushed`.
Without a `range`, as for a branch with no pull request, it compares the branch
on the computer with its project's default branch:

```json
{"type":"ok","id":73,"changes":{"range":"aaaa…..bbbb…",
  "commits":[{"id":"bbbb…","subject":"Total invoices by currency",
    "body":"Adding them as one was wrong.","author":"Ada","at":1700000000000}],
  "files":[{"path":"src/totals.rs","change":"renamed","from":"src/sum.rs",
    "added_lines":14,"removed_lines":3}],
  "uncommitted":[{"path":"notes.md","change":"added",
    "added_lines":2,"removed_lines":0}]}}
```

A pull request's commits that aren't on the computer are fetched first, into
refs of cagents' own, which changes no branch or checkout. The answer's own
`range` is what it compared, and is absent when the computer has nothing to
compare the commits with. `commits` are
newest first, at most 100, with `more_commits` when there are older ones.
`files` is what the commits change and `uncommitted` what is changed in the
checkout besides, as one change per file whether or not it is staged. They
list 1,000 files between them, those of `uncommitted` first. `more_files` says
how many are left out, and `more_uncommitted` how many of those aren't
committed; a computer from before that field doesn't say.

`work.file` reads the patch of a listed file. Send its `path` and `from` as
listed, with the answer's own `range` for one of `files`, and without `range`
for one of `uncommitted`. The answer is a `page` as in [Transcript details
and images](#transcript-details-and-images): a `diff` with one patch, whose
`item` is empty, in pages of up to 64 KiB that end between lines. A file with
no patch to show, such as one that isn't text, answers with a `note` page,
whose `text` says why. A `cursor` whose file has changed since is refused
with `bad_request`; read the file again. An uncommitted file is read only
while Git lists it as changed, so nothing the person has Git ignore can be
read by naming it.

A few reads can be under way at once on a connection; more are `unavailable`.

### Committing, pushing and pull requests

On a computer with the `publish` feature, from a phone paired to start work,
the person can finish a listed branch: commit its changes, push it and open its
pull request. `work.next` says what each step would do, and a step is absent
when there is nothing to do or it can't be done yet:

```json
{"type":"ok","id":80,"next":{
  "commit":{"seen":"9d2a…","branch":"invoice-totals",
    "files":[{"path":"src/totals.rs","change":"updated",
      "added_lines":14,"removed_lines":3}]},
  "push":{"seen":"1f0c…","branch":"invoice-totals",
    "commits":[{"id":"bbbb…","subject":"Total invoices by currency",
      "author":"Ada","at":1700000000000}],
    "remote":"origin","address":"github.com/acme/shop",
    "remote_branch":"invoice-totals","creates":true}}}
```

- `commit` has every changed `files` entry, with `more_files` saying how many
  are left out, and `staged` when only part of them is staged, which
  `staged_only` commits alone. When more than 1,000 are staged, `staged` is
  absent and `first_staged` has the first of them as its `files`, with
  `more_files` saying how many it leaves out. Files Git ignores are never among them.
- `push` has the `commits` the remote lacks, and where they go: the `remote`'s
  name, the `address` Git sends them to, without credentials, and the
  `remote_branch`, which `creates` says isn't there yet. A branch that Git is
  configured to push elsewhere than it follows, as to a fork, goes there.
  `more_commits` says older ones go too, or may where nothing says what the
  remote has. `earlier_commits` says how many, and is absent when that isn't
  known or there are more than 10,000 commits.
  Neither it nor `pull_request` is offered for a branch whose pull request was
  merged or closed with all of its commits.
- `pull_request` is offered once the branch is pushed and has no open one. It
  has the `repository` it is opened in, its `base` and `head`, and a `title`
  and `body` to begin with from the commits.
- `blocked` says what stands in the way of the rest, for the person to read:
  an unfinished merge, commits only the remote has, submodules at commits no
  remote has, the branch the project's work lands on, or GitHub not being
  signed in.

Show the person all of an offer before sending its op, with the offer's
`seen`. The computer reads the checkout again first and does nothing, with
`bad_request`, when it would do other than what was shown, as when an agent
has changed another file. So a repeated op does nothing twice. Nothing is
ever forced, and no hook is skipped. `unavailable` means it wasn't done, with
what Git, a hook or GitHub said. What was staged for a commit a hook refused is
unstaged again, except what an agent staged since; the message says what stays
staged, names what else was staged meanwhile, and says what was staged before
and isn't any more. `outcome_unknown` means
it may have been done: read `work.next` again.
`done` has a `text` for the person and the `url` of a new pull request. The
`work` event follows by itself. One step runs at a time on a connection.

### Merging

On a computer with the `merge` feature, the person can merge a listed pull
request, with the same question and by the same rules as in the desktop's
window. `work.merge_question` reads it from GitHub as it is now. `shown` is the
commit of it the person was looking at, the end of `pull_request`'s `range`:
commits since then stand against the merge.

```json
{"type":"ok","id":85,"merge":{
  "seen":"…","number":12,"title":"Total invoices by currency",
  "repository":"acme/shop","head":"invoice-totals","base":"main",
  "commit":"bbbb…","verb":"Squash and merge",
  "message":{"title":"Total invoices by currency (#12)",
    "body":"Adding them as one was wrong."},
  "left_out":["Assisted-by: GPT-5"],
  "against":["1 check is still running: test"]}}
```

- `verb` names the way of merging the repository offers first, and `commit` is
  the only commit of the pull request that will be merged.
- `message` is what the commit it makes would say, for the person to edit.
  Without one, the pull request's own commits go in as they are. `left_out` are
  the lines crediting an AI it goes without, for them to put back.
- `against` is all that stands against it: reviews that ask for changes, checks
  that failed, are still running or weren't read, and commits newer than
  `shown`. Show every line, and send `anyway` only once the person chose to
  merge despite them.
- `held` says why it can't be merged at all, and then there is no `seen`. With
  `again`, asking again may change that; with `merged`, it was merged already.

Show the person all of it before sending `work.merge` with its `seen`. The
computer asks GitHub once more and merges nothing if the commit, the base
branch or the way of merging is another by then, or if anything stands against
it that wasn't in `against`: `unavailable` says what. A merge without `anyway`
despite something in `against`, or without a title for the commit it makes, is
a `bad_request`. After either, read the question again. `outcome_unknown`, or a
connection lost before the answer, means it may have merged: read the question
again before another merge can be sent. `merged` says that it did. A merge still
under way can finish after an answer without it, so keep saying it may have.

### Stewarding

The steward queue holds the branches and pull requests the person marked for an
agent to work through. An automation of theirs on the computer takes them in
turn, with the prompt and the permissions they gave it there: the prompt decides
what is done, and is only told whether the person asked for the merge. On a computer with
the `steward` feature the phone reads how a listed item stands in it, puts it
there and takes it off. All three ops answer with `stewarding`:

```json
{"type":"ok","id":87,"stewarding":{
  "state":"queued","text":"Steward: Queued 2",
  "notes":["“Nightly” takes it when its turn comes"],"can_remove":true}}
```

- `state` is `queued`, `running`, `needs_you`, `finished` or `failed`, and
  absent for an item that isn't in the queue.
- `text` says it as the desktop does. One queued there to be merged as well
  says "Steward and merge": show `text` rather than words of the phone's own.
- `notes` say which automation takes it, that none does, or why it can't go on.
- `can_mark` says that `work.steward` would queue it, for the first time or,
  once finished or failed, again. The phone can't ask for the merge, and one
  queued again no longer asks for the merge it had been queued with. An item
  that waits or is worked on already stays as it is, however it was queued.
  What was left in a project's main checkout can't be queued.
- `can_remove` says that `work.unsteward` would take it off, which leaves the
  branch and its pull request as they are. While an agent works on it, that is
  refused.

No event says that the queue changed: read it again when the item is shown,
when the `work` event changes the item, and now and then while it waits or is
worked on. After `outcome_unknown`, or a connection
lost before the answer, either change may have been made: read it again. Asking
for the same change twice does nothing more.

### Starting work

On a computer with the `start_work` feature, from a phone paired to allow
it (see [Connecting](#connecting)), the person can start work from the
phone as at the desktop: add a channel to an open project, working in
its main checkout, one of its worktrees or a new one, and start a chat or
terminal agent in a channel with its first message. Each runs as the
person, through the same requests the desktop and the `cagents` command
make, and can do nothing the person couldn't do there:

- The phone never names a file or folder. A project is named by the `id`
  the `sessions` event's `projects` gives it, and only a project open on
  the computer is found; a closed one, or any other text, is `not_found`,
  and nothing is opened. A channel is named by its `id`, and a worktree by
  the name a channel's `worktree` gives it.
- A worktree must be one of that project's own, and an agent starts only in
  a listed channel of an open project.
- An agent starts only on a provider and in a permission mode
  `work.options` offers: one the person hasn't turned off in Settings and
  whose command the computer doesn't report missing, in a mode its picker
  on the desktop offers and that policy on the computer allows, on a model
  the provider lists and on one of the person's own accounts.
- A phone whose pairing doesn't allow starting work gets `not_allowed` for
  each of these requests, before the computer is asked anything.

`work.options` answers with `start`:

| Field | Meaning |
| --- | --- |
| `providers` | What a new agent can start on, in the desktop's order. Each has an `id` (as a session's `provider`), a `label`, the `surfaces` it starts on, its `permission_modes` (each with `id`, `label` and `description`, as in a conversation's catalog; absent when the provider takes none), and what the desktop's new conversation would start with, each when there is one: `default_permission_mode`, `model` (a model ID) and `reasoning` (an effort, such as `high`). With `start_choices`, also its `models`, `default_model`, `accounts` and `default_account`, below. Empty when no provider can start. |
| `default_provider` | The provider the desktop would start on. |
| `default_provider_replaced` | A sentence saying why `default_provider` isn't the one the person chose for new chats, such as that one being signed out. Show it until they choose a provider. Absent when nothing was replaced. |
| `can_create_worktrees` | Whether `worktree.create` can make the project a worktree: it is a Git repository with a main checkout. |
| `worktrees` | The names of the project's worktrees on the computer, which `channel.create` takes. |

What the person chose for new chats can be gone: a model the provider no
longer lists, or a permission mode policy now forbids. The provider then says
what stands in for it, as a sentence to show until the person chooses for
themselves:

| Field | Meaning |
| --- | --- |
| `model_replaced` | Why there is no `model`, so that the agent runs on the provider's default. |
| `permission_mode_replaced` | Why `default_permission_mode` isn't the mode chosen. It is the nearest stricter one the agent can start in, never a freer one. |
| `must_choose_permission_mode` | `true` when nothing it can start in is known to be as strict. There is then no `default_permission_mode`: have the person choose one before they can send. The computer refuses a start that names none where the mode was set as their default, but can't tell where it was only the one used last. |

A mode that lets the agent edit or run commands without asking is a
`default_permission_mode` only where the person set it as their default for new
chats. One they only used last on the computer is left out, and so is one that
skips approvals and was made the default in a chat there. Nothing is said to
stand in for it, and the agent then starts in the provider's own default.

Codex's own default is named too where the computer knows it is read-only: with
nothing set, `default_permission_mode` is `readOnly`. It is absent where Codex's
own settings, or a project trusted in Codex itself, start it with more, where
the project is turned off in cagents and nothing sets a mode or its rules hold
the agent to more, and where that can't be told.

With the `start_choices` feature, a provider also says what the person can
choose for the agent, as the desktop's new conversation offers it:

| Field | Meaning |
| --- | --- |
| `models` | The models it lists, as a conversation's catalog has them: `id`, `label`, and `reasoning`, the efforts the model takes. `default_reasoning` is the effort it uses when none is chosen. Absent while the computer doesn't know the list, which it learns as the provider runs; `model` is then the only one to offer beside the provider's default. Where accounts are chosen automatically, it also has the models only another account lists, while that one is known to have usage left and the start would go to it; not for Antigravity. |
| `default_model` | The `id` in `models` of the one the provider uses when none is chosen. Claude lists its own default as a model called `default`, and its settings can start it on another: this is then that one, or absent when `models` doesn't have it. |
| `accounts` | The person's accounts with the provider, when it has more than one to choose from. Each has an `id`, a `label` (the name the person gave it, else the address it is signed in as), and, when known, its `plan` and an `allowance`: the `label` of the limit nearest to stopping it, or that a `limited` account waits for, `left_percent`, and `resets_at` in milliseconds. `limited` says it can't take work until a limit resets and `signed_out` that it needs signing in on the computer; the person may still choose either. |
| `default_account` | The `id` in `accounts` of the one the agent runs and stays on when `session.start` names none: the one the person chose for the project. Absent when the computer picks one as the agent starts; it may then move a Claude or Codex agent to another between turns. |
| `preferred_account` | When `default_account` is absent, the `id` in `accounts` of the one the computer picks while that account is signed in and has usage left: the person's default for the provider. Absent when they have none and the computer compares the accounts. |

Accounts can differ in the models they list and the modes policy allows them.
An account whose choices aren't the provider's own has them in its `offer`,
which has the same `permission_modes`, `default_permission_mode`,
`permission_mode_replaced`, `must_choose_permission_mode`, `models`,
`default_model`, `model`, `reasoning` and `model_replaced`: use all of an
`offer` in place of the provider's. An account without one takes what the provider says.

Policy can differ between checkouts, so give the `worktree` the agent will
work in, by its name in `worktrees`, to have the permission modes allowed
there; without it, they are those of the main checkout. It can differ
between the provider's accounts too, so the modes are those allowed for the
account the agent would run on: the one chosen for the project, or, when the
computer picks the account as the agent starts, those that every account it
could pick allows. Ask for it each time the person starts something, since
what is installed, turned off or allowed can change.

The models are those the computer last read from each account. With
`fresh: true`, the computer first reads again, for every account the answer
offers, those that are more than five minutes old or came from a provider CLI
replaced since, which starts that CLI but sends it no message and asks nothing
about usage. That can take from a second to most of a minute, so ask without
`fresh`, show the answer, and ask again with it. Two such requests run at a
time, apart from the others; one more is refused as `unavailable`. An account
whose models can't be read then keeps those last read. A computer whose
cagents predates `fresh` ignores it.

`worktree.create` makes a worktree on a new `branch`, as the desktop's New
worktree does, in the project's managed worktree folder (`.worktrees` in its
main checkout) under the branch's name with each `/` as `-`. The branch
can't start with `-`, and its folder name is at most 80 letters, digits,
dots, hyphens and underscores. If the project already has a worktree on
that branch, with its files written, it answers with that one, so repeating a
request whose answer was lost is safe. It first waits for a request that is
still making or setting up a worktree there. A branch without a worktree that
stands at the main checkout's commit, as one that was stopped leaves, is used
as it is. Git may still refuse a name, or any other branch that already
exists, with `bad_request`. A repository with no main checkout, such as a
bare one, can't have one made from the phone.

The files that the project's [worktree setup](worktree-setup.md) copies are
copied before the answer, even if a hook of the repository failed or was
stopped. Its commands are not run, as they need a terminal, and the answer
doesn't say so. A copy that fails or takes too long leaves the worktree
without those files and isn't an error.

`channel.create` adds a channel whose `channel` ID the phone chooses, a
random UUID: repeating the request with the same ID and `worktree` changes
nothing and answers `ok`, even once that worktree is gone. A `title` of at
most 200 characters on one line names it, and keeps it named while it is
empty; without one, it is named by its first conversation, as a channel
from the desktop's New channel is. `worktree`, one of `work.options`'s
`worktrees`, makes it work there; without it, it works in the main
checkout. An ID that is another channel, in another project or checkout, is
`not_allowed`, and the ID of a deleted channel is `not_found`.

`session.start` starts an agent in a `channel`, on a `surface` (`chat`, or
`terminal` to show it in a terminal), on one of the offered `provider`s,
with the person's first message as `prompt` (at most 256 KiB). It works in
the channel's worktree, or the project's main checkout; a channel whose
worktree is gone, or whose project has no main checkout, is `not_found`.
`account` is the `id` of one of the provider's `accounts`, which the agent
then stays on, and `bad_request` if the person no longer has it; without it,
it runs on the account `work.options` describes. The checks below are made for
the account it runs on.
`permission_mode`, `model` and `reasoning` are what the phone showed the person, normally the
provider's `default_permission_mode`, `model` and `reasoning`, or what the
person chose instead. An absent `model` or `reasoning` is the provider's own
default, never what the computer remembers, so send what was shown. An absent
`permission_mode` is the provider's own default. Where the person has set a
default for new chats, such a start is `not_allowed`, since the phone never
showed that mode, as when it was set after the phone read `work.options`: read
them again and have the person look before starting. The mode used last is only
ever offered, as `default_permission_mode` and never a loose one, and never
applied unseen. `permission_mode` must
be one the provider offers, and a mode policy forbids is `not_allowed`.
`model` must be one the provider lists or, while the computer doesn't know
its list, the `model` `work.options` offered, and `reasoning` an effort that
model (or, without `model`, the provider's default model) is known to take
or, with no list or model to check it against, the `reasoning`
`work.options` offered; otherwise each is `bad_request`. These are checked
against what the computer offers now. A retry after a lost answer is not
checked again if the earlier request started its agent, but an older cagents
can still refuse it: after such a refusal, look for the agent in `sessions`
before starting again with a new key.
`idempotency_key` is a random UUID the phone chooses for this start:
repeating the request with the same key and parameters answers with the
agent it started rather than starting another. The same key with other
parameters is `outcome_unknown`: the earlier start may have started its
agent, so look for it in `sessions` before starting again with a new key.

Its `ok` has `agent`, the agent's ID, which the session it starts lists as
its `agent`'s `id`, and `session`, the session's ID, when the computer has
started it by then; usually it hasn't, and the session appears in the next
`sessions` event.

An `outcome_unknown` error from any of these requests means the computer
got the request and its answer was lost; repeat it the same way to find
out. Only one `worktree.create`, `channel.create` or `session.start` is
carried out at a time on a connection; another sent meanwhile is
`unavailable`. A computer also makes only one worktree, channel or agent at
a time for all its phones together, over every connection; one asked for
meanwhile is `unavailable` too, and can be sent again shortly. Such a
refusal says nothing about an earlier request whose answer was lost, so
keep repeating that one as it was. `work.options` only reads: a few can be
under way on a connection beside a change, `work.commands` among them, and
more are `unavailable`. A
computer whose cagents settings can't be read answers each of them with
`unavailable`, rather than offer a provider the person turned off.

Channel titles are refused with `bad_request` when they hold a control
character; a bidirectional mark, embedding, override or isolate (U+061C,
U+200E, U+200F, U+202A–U+202E and U+2066–U+2069); a line or paragraph
separator (U+2028, U+2029); or an invisible space (U+200B, U+2060, U+FEFF),
any of which could make a name read otherwise than it is. Branch names take
only ASCII letters, digits, `.`, `_`, `-` and `/`.

#### Commands in a first message

On a computer with `start_commands`, `work.commands` answers with the slash
commands and skills to offer while the first message is written, as the
desktop's new chat offers them:

```json
{"type":"request","id":97,"op":"work.commands","params":{"project":"/home/person/shop/.git","provider":"claude"}}
{"type":"ok","id":97,"catalog":{
  "commands":[{"name":"context","description":"Show current context usage"}],
  "skills":[{"name":"release","description":"Cut a release","invocation":"/release"}]}}
```

`project` and `worktree` are as in `work.options`, `provider` is one it offers
and `account` one of the provider's `accounts`. Without `account`, the answer
is for the account a new agent there starts on. The lists differ by all four,
so ask again when one changes, and don't show those of another.

They are what the provider last listed for that account in that folder, or,
where no chat has run yet, in general, with the skills found on disk. Commands
that need a conversation, such as `/compact`, are left out. Show them as a
running chat's `catalog` is shown. The first message is then sent as it is
written: the provider reads a command or skill it begins with. The lists are
a guess at what the provider will take, so without them, on a computer that
lacks the feature or when the request fails, let the person write as ever and
don't report it.

#### Files with a first message

On a computer with `start_attachments`, `session.start_attached` starts a chat
agent whose first message carries `images`, up to 5 PNGs as in
`conversation.send_images`, and `files`, up to 5 [staged](#files) on this
connection, at least one of them in all. Its other parameters are those of
`session.start`, without `surface`. `prompt` is at most 64 KiB and never blank:
where the person wrote nothing, name what they attached.

The computer accepts the start and its files together or not at all. Repeat a
request whose answer was lost with the same `idempotency_key`, without staging
its files again: one that had started answers with its agent, and one that
hadn't is `not_found`, after which stage them and repeat it once more. A
refused start leaves its files staged.

### Saved conversations

Claude Code, Codex and Oh My Pi keep a history of every conversation on the
computer, whether or not cagents started it. On a computer with the `history`
feature, `history.search` finds those that ran in its open projects. It
doesn't find Antigravity's or Muse's, which only the agent itself lists:

```json
{"id":69,"op":"history.search","query":"invoice rounding","project":"/work/shop/.git","from":30}
```

Every word of `query` must be in a conversation's title, its project,
worktree or branch, or what was said in it, and the best match comes first.
Without `query`, the newest come first. `project` is a project's `id` from
the `sessions` event; without it, every open project is searched. A closed
project's conversations aren't found, even when its folder is inside an open
project's.

The answer's `saved` has at most 30 `conversations`. `more` says that others
matched: ask again with `from` as the number already read. `reading` says
that the computer hasn't read all its histories yet, as just after it
started, so asking again may find more or change the order; it reads for a
while before it answers, so a client can ask again at once.

`unsearched` says that the search didn't look through everything that was said,
so a conversation that matches may be missing. It is absent when the search
did, without `query`, and from an older computer:

| `unsearched` | Meaning |
| --- | --- |
| `reading` | Much of what was said is still to be read for the first time, which can take many minutes. |
| `latest` | Only the latest is still to be read, which takes a moment. |
| `partly` | Some of it couldn't be read or searched. |
| `failed` | None of it could be searched. |

Treat a value you don't know as `partly`. Each passes, so ask again while the
person looks at the results, but unlike for `reading` above, wait between: a few
seconds at first and longer after that, or about a minute for `partly`.

The computer runs one of a phone's searches at a time. Of those that wait for
it only the newest runs, so a client can search as the person types; the ones
it replaced are `unavailable`.

Each conversation has:

| Field | Meaning |
| --- | --- |
| `id` | Names it to `history.resume`. Keep it as it is. |
| `provider`, `provider_label` | As a session's. |
| `title` | What it was named, or its first message; it can be empty. |
| `project`, `project_id`, `worktree`, `branch` | Where it ran: the project's name and `id`, its worktree unless it was the main checkout (a removed one by its folder), and the Git branch it was last on. |
| `updated_at`, `messages` | When it last changed, in Unix milliseconds, and how many messages it holds. |
| `model` | The model it last ran on, as people call it, such as `Opus 5.6`. Computers from before it leave it out. |
| `last_prompt`, `last_reply` | The start of the person's last message and of the agent's last reply. |
| `passage` | What was said around a word of `query`, when the title and place don't have it. |
| `session` | The session it is open in on the computer. |
| `unavailable` | Why it can't go on, to show the person, such as when its folder is gone. With `session`, it is why it can't once that session has stopped. |

How to go on with one depends on `session`:

- **It is open, and `sessions` lists that session.** Show it, as any session.
- **It is open, but `sessions` doesn't list it**, because its provider
  stopped. `history.reopen` starts the provider again and answers with the
  `session` that has it, which may be a new one. One that `unavailable`
  explains is in a terminal, which only the computer can start again;
  `history.reopen` is a `bad_request` for it. It starts an agent, so ask for it
  only to send a message: watch that session until it is `ready`, then `send`
  there. Keep the watch while you wait, also in the background.
- **Nothing has it open.** `history.resume` starts a chat agent with
  `prompt` as the person's next message, in the folder and on the account
  the conversation was in. In a worktree it works in that worktree's channel;
  in the main checkout it gets a channel of its own. One that `unavailable`
  explains can't go on from the phone: its folder is gone, for example, or it
  is open in a project that is closed on the computer. `history.resume` is a
  `bad_request` for it.

`history.reopen` and `history.resume` need the phone to be paired to start
work, and are `not_allowed` otherwise. `prompt`, `idempotency_key`, the
answer and `outcome_unknown` are as for [`session.start`](#starting-work).
One of the two is carried out at a time on a connection, beside whatever else
is being started. The computer never opens a conversation
twice: a `history.resume` for one that has been opened since is refused, and
`history.search` then says which session has it.

`history.resume` answers once the agent has a session, or without `session`
when it takes long to start. One that couldn't start is `start_failed` with
the reason. To find out what became of a request whose answer was lost, repeat
it: whatever has happened to the conversation since, the computer answers for
the agent that key started, if it started one.

### Accounts and usage limits

On a computer with the `usage` feature, `accounts.read` answers with
`accounts`: the accounts of the providers the computer uses, in the desktop's
order.

```json
{"read_at":1700000000000,"providers":[{"id":"claude","label":"Claude Code","accounts":[{"name":"Work","plan":"Max 20x","default":true,"state":"limited","back_at":1700009000000,"observed_at":1699999880000,"windows":[{"label":"5-hour","left_percent":0,"resets_at":1700009000000}]}]}]}
```

These are the readings the computer already has, which it renews on its own
schedule. Asking for them never asks a provider, so a client can ask as often
as it shows them. Times are Unix milliseconds on the computer's clock;
`read_at` is that clock when it answered. Account names can be e-mail
addresses, so the op needs the phone to be paired to start work, as the
accounts in `work.options` do, and is `not_allowed` otherwise.

A provider has its `id` and `label`; `automatic` when nobody chose a default
account, so that new work goes to the account with the most room; and
`unreported` when it doesn't say what its accounts have left. Oh My Pi's own
sign-ins aren't listed. Each account has:

| Field | Meaning |
| --- | --- |
| `name` | What the desktop calls it: the person's name for it, else its address. |
| `plan` | Its plan, when known. |
| `default` | The person chose it for new work. |
| `state` | `ok`; `limited`, out of usage; `signed_out`; `unavailable`, when it couldn't be read; or `unread`, when it hasn't been yet. |
| `detail` | Why it is `unavailable`, or `limited` without a limit of its own, to show the person. |
| `back_at` | When a `limited` account can take work again, when known. |
| `observed_at` | When it was last read. |
| `stale` | The figures of the limit nearest to stopping it are too old to take as how things are now. A running chat can have reported them since `observed_at`. |
| `windows` | Its limits, each a `label`, a `left_percent` from 0 to 100, `resets_at` when known, and `refilled` when it has reset since it was read, so that `left_percent` no longer holds. |
| `extra` | Paid use beyond the plan, in words. |

On a computer with the `account_default` feature, `accounts.set_default`
chooses the account a provider's new agents start on, as the desktop's
Accounts does, and needs the phone to be paired to start work. `account` is
the `id` an account in `accounts.read` then has; without it, the choice is
`automatic` again. `revision` is the `revision` of the `accounts` the person
chose from: when the computer's accounts have changed since, the change is
refused and nothing is done, so read them again and have the person choose
again. Send the account's `login` too, where it has one: it stands for who is
signed in there without naming them. A CLI's own login keeps its `id` when
someone else signs in, and the change is then refused in the same way. After
`outcome_unknown` it may have been made: read `accounts` to see.

Say what the change did, and offer to undo it: that is the same request for
what was chosen before, with the `revision` of the accounts as they are by
then. New chats and agents of the
provider on this computer start on that account, and where the provider has
`shells`, so do new shell terminals. While the account is out of usage or
signed out, new work starts on another. Agents that are open stay on the
account they have, and a project with an account of its own keeps to it.

A session's `limit` is there while a usage limit keeps its agent from going
on. `resets_at` is when that limit resets. Without it, `reset` is when the
provider said it does, in its own words, when it said so. A limit whose
`resets_at` has passed no longer holds, though the session may still carry it.

On a computer with the `limit_waits` feature, `limit.read` says how such a
conversation goes on. A chat that ran out waits, and goes on by itself: with
its own account once that has usage again, or with another of the provider's
accounts once one has. The answer's `limit` is absent when the conversation
doesn't wait, or is about to go on. It has:

| Field | Meaning |
| --- | --- |
| `state` | `waiting`, it goes on by itself; `ended`, the person said it doesn't; `overdue`, usage came back so long ago that the person starts it; or `unsure`, it may have been asked to go on already, so the person looks at it first. |
| `until`, `back` | When it can go on, when known, and whether that has passed. |
| `own` | It goes on only with its own account. |
| `account` | The person's name for the account it waits for. |
| `all_out` | Every account of its provider was read as out of usage. Without it, one may not have been read: don't say that they all are. |

`account` and `all_out` are left out for a phone that may not start work.

`limit.change` does what the desktop's buttons do, and needs the phone to be
paired to start work. With `start`, the computer reads usage again, picks an
account with some left, moves the conversation there and asks its agent to go
on from where it stopped. Where none has any, the agent is asked on the
account it has. Which it will be isn't known before, so don't name one; say
that it spends that account's usage. A conversation that moves goes on as a
new session with the same `lineage`: follow it there. A change
the conversation no longer needs is refused with the reason. After
`outcome_unknown`, the agent may have been asked already: read `limit` and the
conversation again, and don't repeat the change unless the person asks again.

## Compatibility

The API only grows within a version:

- New ops, events, fields and enum values may be added. A field that is
  absent has its default: false, empty or none.
- Nothing is removed, renamed or given a new meaning. A change that would do
  that is a new API version, and the bridge keeps speaking older versions it
  still supports.

A client must therefore:

- ignore fields it doesn't know (in kotlinx.serialization,
  `Json { ignoreUnknownKeys = true }`);
- send only ops, parameters and values the server's `welcome` version and
  features define, or handle `unknown_op` and `bad_request` from an older
  server;
- map an enum value it doesn't know to an unknown case rather than failing
  (an `Unknown` case with a custom serializer or `coerceInputValues`), and an
  item `kind` it doesn't know to a placeholder;
- ignore events it doesn't know;
- treat `unknown_op` as a feature this computer's cagents doesn't have yet,
  and tell the person to update cagents on that computer.

`crates/mobile-api/fixtures/v1.jsonl` records an example of every message.
`tests/shared_contracts/mobile_api_contract.rs` checks that each still decodes and says the
same, so a change that breaks an existing client fails. Record a new
example by adding it to the test and running it with
`CAGENTS_RECORD_MOBILE_API=1` (or append the lines it prints); never edit or
remove a recorded line.
