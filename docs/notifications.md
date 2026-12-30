# Notifications

cagents alerts you when an agent finishes, fails or needs an answer in the
background, even with every window closed. On Linux, click an alert to open its
chat. Opening a request never approves it.

Choose what you are alerted to under **Settings → Notifications**, and choose
**Send** beside **Test notification** to check that your desktop shows them. For
alerts on your phone, use [ntfy](#phone-alerts-through-ntfy) or
[the cagents app](#phone-alerts-through-the-cagents-app).

On a Mac, alerts come from Script Editor, and clicking one opens Script Editor
rather than the chat. If none appear, allow Script Editor under
**System Settings → Notifications**.

## What desktop notifications show

The daemon owns desktop delivery and the attention journal. Windows share that
attention and report which chat is being viewed; opening a notice uses
its exact session, review or automation identity.

By default, desktop notifications show the provider and folder with a concise
outcome, which for a request is its kind: a question, a plan or an approval. In Settings → Notifications, **Show what was said** opts in to the
chat name and a short response, question, approval request or error
excerpt. These details may be visible on a shared or locked screen. Disabling
previews hides excerpts in the app, withdraws rich desktop notices and attempts to
remove retained excerpts from the attention journal's current records. If storage
cleanup fails, previously stored excerpts may remain on disk until a later
successful cleanup during a settings reload or daemon startup. They remain hidden
from notification presentation while previews are disabled. The existing
event-category, enabled and while-focused switches still control delivery.
Disabling delivery or a category withdraws its current desktop notices without
marking the journal attention read.

This preference controls notification presentation and the attention journal. It
does not delete ordinary chat history, transcript files or saved run
results.

Native chat previews use semantic provider events, independently of the
transcript page a window is viewing. When the provider supplies no chat
name, a bounded label from the current live message identifies the work; it is
also hidden while previews are disabled. They prefer prose over fenced code, omit
reasoning and raw tool output, remove control sequences and bound the excerpt to
240 characters. A code-only response keeps a short code excerpt. Request previews
never include secret field values. Observed CLI sessions can supply a chat
name; cagents does not scrape their terminal screens for notification text.

## Notifications from another computer

While a window works with a [device](devices.md), the device's notifications
appear on the computer the window is on. Their titles start with the device's
name, and opening one opens that chat, terminal or automation in the device's
window. They leave the desktop when the window closes, since only that window
can open them.

Each notification appears on one desktop: the computer whose cagents window you
last switched to or from. That is the device's own desktop when you last used
cagents there, and otherwise the computer working with it. A window left in
front on an unattended computer doesn't hold them. The device shows a
notification itself when the other computer can't, doesn't within 20 seconds,
or is sent too many at once. If the connection drops, those already on the
other desktop stay there while it reconnects. Reading one on either computer
takes it off both. A GitHub review request that both computers watch for
appears once.

**Settings → Notifications** in a device's window changes the settings of the
computer you are at, and says where the device's notifications appear. Those
settings choose which of them appear there; the device shows the others by its
own settings. Previews also need **Show what was said** turned on for the
device itself, in its own cagents. On one you only reach from here, set
`message_previews = true` under `[notifications]` in its
[settings file](configuration.md) instead, which its background service reads
when it next starts. If you turn notifications off here,
the device shows all of its own.

Both computers need a version of cagents that can do this. When the device's is
older, its notifications appear only on its own desktop; run `cagents device
update NAME`. When this computer still runs an older background service,
restart it with `cagents daemon restart`. On macOS, as with the computer's own notifications,
opening one can't lead to its chat and cagents can't take one down.

## Phone alerts through ntfy

Pair your phone with the computer first. On that computer, you or an agent with
Full approvals can choose the paired phone by its name or SSH fingerprint. Alerts start off.

```sh
cagents mobile notify set --phone "Pixel 9"
cagents mobile notify subscribe
```

Subscribe with the server and private topic shown by `subscribe` in the ntfy
app. Treat the topic like a password. Anyone who learns it can read or send
alerts on a relay with open topics. Each pairing has a separate topic on each
relay. Removing the SSH pairing stops sends to that phone. If you change
servers, run `subscribe` again to get the topic for the new server.

After removing and pairing a phone again, select it with `set --phone` and
subscribe to its new topic. Follow the same steps once for notification
settings saved before cagents started recording which pairing you selected.
`cagents mobile notify status` shows whether the selected pairing is ready.
It checks the saved settings and SSH authorization locally.

```sh
cagents mobile notify set --enabled true
cagents mobile notify test
cagents mobile notify status
```

The daemon sends fresh, unacknowledged agent requests and failures. Use
`cagents mobile notify set --finished true` to receive successful completion
alerts too. A burst produces one alert. Without a network, the daemon keeps
trying for an hour and sends one alert for what is still unread. If the relay
is busy or doesn't answer, it tries three times. The original notice stays in the
daemon's attention list until it is acknowledged or resolved. Turning alerts
off with `cagents mobile notify set --enabled false` discards pending relay
work once the daemon observes the setting. A request already sent can still
arrive.

The default relay is `https://ntfy.sh`. To choose a self-hosted ntfy server, pass
its public HTTPS origin to `cagents mobile notify set --server URL`. The daemon
uses that origin directly, with redirects and proxies disabled.

The relay receives your topic, the text “An agent needs you”, and a
`cagents://conversation/<id>` link when the notice has a chat. The relay
can see your IP address and when you send an alert. Hosted ntfy describes
logging topic names and IP addresses, caching alerts for 12 hours by default,
and forwarding them through its mobile push infrastructure. A self-hosted
server uses its own logging, retention and forwarding configuration.
[ntfy FAQ](https://docs.ntfy.sh/faq/#will-you-know-what-topics-exist-can-you-spy-on-me)
[ntfy privacy policy](https://docs.ntfy.sh/privacy/)

Use `cagents mobile notify set --detail titles` to send the available
chat title above the generic text. This uses titles from the
attention ledger when **Show what was said** is enabled for desktop
notifications. A title can come from a bounded label based on the first
message. Alerts use generic text when a title is unavailable. The relay receives
no separate message excerpts, request contents or workspace paths.

## Phone alerts through the cagents app

The cagents app can subscribe to wakes from the computers it is paired with,
through the push service on the phone, such as Firebase Cloud Messaging or a
UnifiedPush distributor. No ntfy topic or setup on the computer is needed. When
the daemon records a request or failure, it wakes the phone. The app then
connects over SSH, reads the notices and shows them itself. With
`cagents mobile notify set --finished true`, successful completions wake the
phone too. When you read a notice that woke the phone, on any device, the
daemon wakes the phone again so that it can withdraw the alert.

While the app is open and showing the computer's notices, it sees them as they
change, so the daemon doesn't wake the phone. When you leave the app, the
daemon wakes the phone once for what arrived while it was open and is still
unread, so the app can alert for it. Notices you read in the app, or while it
was open, don't wake the phone to withdraw them. If the phone stops answering
without closing its connection, as when it loses its network, the daemon
wakes it again within about 45 seconds. Each phone is woken to withdraw only
the alerts it was woken for.

Each wake is encrypted to the phone (RFC 8291) and says only what kind it is
(needs you, finished or cleared) beside a random marker. If the app can't reach
the computer after a wake that says an agent needs you, it shows a generic
“An agent needs you” alert. The push service sees the endpoint, the size and
time of each wake, its urgency, and one of the labels `needs`, `done` or
`clear`, but not titles, messages or which chat woke the phone. The
label lets a push service replace an undelivered wake with a newer one, though
services don't always do so.

The daemon limits wakes itself. A burst of requests sends one wake about two
seconds later, and finished agents and read notices gather for 30 seconds into
one normal-urgency wake. A request answered before its wake goes sends none.
Wakes to one phone are at least 10 seconds apart. After 20 high-urgency wakes
to a phone in an hour, further requests that hour still wake it, at normal
urgency, which a phone in Doze may deliver later. A wake about a request is
retried, backing off to five minutes, until it would expire after an hour;
other wakes expire after six hours and are tried at most three times. The
daemon honors the service's rate limits.

Wakes the daemon has yet to send are saved beside the attention journal, in
`phone-wakes.json`. After a restart, about 30 seconds later, it sends those
whose notices are still unread and doesn't repeat the ones it had sent. Time
the daemon was away counts towards a wake's expiry, so none arrives days late.
The file also says which notices show on each phone, so that one read as the
daemon ended still leaves the phone. `phone-relay.json` says how far the ntfy
alerts got: after a restart one more goes for what came later, unless that is
read or more than an hour old.

The daemon signs wakes with a key stored in `mobile-push-vapid.key` beside the
notification settings. The app's registrations are stored in
`mobile-push.json`. Both files are readable only by you. Each registration
belongs to one pairing: to register or unregister, the app signs a challenge
from that connection with its paired SSH key, so one paired device can't
register as another. The daemon checks the pairing again before each wake.
Removing a phone in cagents deletes its registration, and replacing the SSH
pairing stops the wakes and discards the registration at the next wake.

The app registers again each time it connects, which also picks up a new
signing key if `mobile-push-vapid.key` was deleted. Push wakes and ntfy alerts
share the pairing's private notification record. If that record is lost, the
next push registration or `cagents mobile notify set --phone` makes a new one,
and the other must be set up again: the app registers again when it next
connects, and ntfy needs `set --phone` and `subscribe`.

## How desktop notifications are delivered

Updates from one chat coalesce briefly before desktop delivery; continuous
updates wait at most two seconds. Unrelated chats have independent
delivery schedules. Desktop replacement uses a stable chat identity;
acknowledgement still uses the exact current journal notice. A stale acknowledgement
cannot clear a later request. Replaced or acknowledged notices are withdrawn, and existing
unread attention remains available in the application if desktop delivery fails.
Channel and pane attention tooltips reuse the same bounded context when previews
are enabled.

Linux delivery uses the XDG notification portal. It supplies a title, plain body,
Open action and an input-attention priority; the desktop notification server
controls toast layout, truncation, sound and lock-screen presentation. Raising a
Wayland window depends on the portal forwarding an activation token and the
compositor accepting it. A backend that omits the token may route the chat
without raising its window. These platform behaviors require native validation
with the actual backend; a successful portal call alone does not prove that a
toast was visible or a window was focused.

Portal reference: [XDG Desktop Portal notifications](https://flatpak.github.io/xdg-desktop-portal/docs/doc-org.freedesktop.portal.Notification.html).

Chats use explicit provider turn outcomes. Terminal Codex sessions use main CLI rollout completion/cancellation
records; Claude sessions use their exact main transcript's `end_turn` and
PID-scoped waiting state. Unsupported providers or log formats remain activity
indicators; idle alone never means success. Initial history is not announced.

Attention and recent event identities are retained in a bounded private journal.
Reconnects do not create one alert per window or replay historical completions.
When the desktop is unavailable, attention remains visible on reopening. Events
from the current daemon retry with bounded backoff, or when a window reconnects;
restored historical records are not reannounced, except those that no desktop
showed. A minute after a restart, once windows have reconnected, the daemon
delivers the ones recorded within the last hour that are still unread. At the
same time it takes off the desktop what an earlier daemon left there for a
device whose window didn't come back. A process crash between receipt, journal
write and desktop acknowledgement can still lose or repeat an alert: desktop
delivery and local persistence are not one transaction. On Linux a repeated one
replaces the first.

OMP status comes from its terminal-title lifecycle, Codex from its local
shared-daemon API, Claude from `agents --json` for the detected CLI and
account, and native chats from provider protocol events. When evidence is
unsupported or unavailable, status stays unknown; output volume alone never
counts as working.

Status queries are bounded, cached, run outside the terminal input loop, and
never request snapshots of hidden terminals. Hidden terminals keep running
without rendering.
