# cagents for Android

Follow and steer your computer's agents from your phone. The app connects to
the computer over SSH and runs `cagents daemon bridge --mobile` there, which
speaks the [mobile API](../docs/mobile-api.md). Nothing passes through a
server, except the wake-ups of [notifications](#notifications), if you turn
them on, which say nothing about your agents.

Pair it with each of your computers and it shows all of them together. A
computer is named only where that tells things apart, such as a project two
of them have, or explains something, such as one that can't be reached.

What it does:

- **Projects.** Your projects and channels, in each computer's sidebar
  order, with the same marks: whose agent leads a channel, and what in it
  needs you, works or failed. A row waiting on you or failed says why
  beneath its name. Nothing moves as states change. Projects collapse, and
  stay as you left them. Tapping a channel opens it.
- **Search.** The magnifier at the top of Projects finds projects, channels,
  chats and worktrees as you type, each in its place in the list, and your
  computers' saved chats beneath them, by title and by what was said
  in them. Back closes it.
- **Channels.** A channel's sessions as tabs, in the computer's order, as
  the desktop shows them, opening on the one that needs you. A chat tab is
  its conversation; a terminal agent's tab shows its screen as it changes,
  read-only. **Earlier output**, at the top of that screen, reads up through
  what it printed before, and **Latest** goes back.
- **Resume chat.** The clock at the top of Projects lists the chats Claude
  Code, Codex and Oh My Pi keep on your computers, for their open projects,
  newest first, whether or not cagents started them. Tap one, here or in
  the search, to read how it ended, then open it where it already is, or
  send a message and an agent goes on with it.
- **Attention.** What waits for your answer, then runs that failed, then
  those that finished. A request whose line says all of it is answered on its
  card, such as Allow once or Deny for a short command. The rest open over
  the list with Review or Answer. Tapping a card opens its channel on its
  tab, and Back returns to Attention.
- **Work.** The pull requests in progress, last touched first, and one
  press away the branches without one, with what was left in a project's
  main checkout: what each does, how much it changes, and its checks and
  review. The filter at the top keeps to one
  project, and work nobody has touched for a while is folded away. Tapping one reads as a page: what the pull
  request or its commits say, its checks, its commits, and the files it
  changes, committed or not, each opening as a patch. **Changes** in a
  conversation opens the page of the branch its agent works on.
- **Conversations.** Follow a chat as it streams. Commands, edits and tool
  calls stay one line each until you tap them. On supported computers, open
  saved output, full file patches and stored images when you need them.
- **New chat.** The button on Projects asks for a message and starts a chat
  with it. The title names the project; tap it for another, on any of your
  computers. The model's button lists every agent's models, so choosing one
  also chooses the agent, with its reasoning effort beneath. It starts on
  the agent and model used last on that computer, and the first one in a
  project with an agent at work. Permissions are always the ones that
  computer would use. Those, the account and a new worktree are behind
  **+**, and what differs from the computer's own choice is said above the
  message. A message can begin with a `/` command or skill of the agent's,
  listed as you type it, on computers that say which there are.
- **Older computers.** The app shows only what the computer's cagents
  serves. Where a newer one would do more, such as opening a command's
  output, it says to update cagents on that computer, by name. One that
  doesn't list its models has each agent's default model.
- **Decisions.** Answer approvals and questions with the options the agent
  offers. Nothing is approved by default.
- **Messages.** The message box is the same in a new chat and in one under
  way: the message with its photos and files, and beneath it **+**, the
  model, dictation and Send. While a turn runs, send while it works or when
  it's done, or stop the turn. A message shows in the chat as soon as you
  send it, as "Sending" until the computer has it, and comes back to the
  message box if it can't be sent. **+** attaches photos and files where the chat
  takes them, and has its commands and permissions.
- **Sharing.** Share text or files from another app to cagents and choose the
  chat they go to. They join the message you are writing there;
  nothing is sent until you send it. Text can start a new chat instead.
- **App lock.** Opening the app, or coming back to it after a minute away,
  asks for your fingerprint, face or screen lock. A link that opened the
  app, such as a pairing code, waits behind the lock. Turn it off under
  Settings, Security, which asks first. On a phone without a screen lock,
  the app explains that it can't ask and lets you in. From Android 13,
  Recents shows no picture of the app while the lock is on.
- **Notifications.** On a computer that can wake the phone, Settings,
  Notifications tells you when an agent waits for your answer or a run
  fails, while the app is closed. Tapping one opens its channel on that
  agent's tab. Its buttons answer without opening the app: directly when all
  the agent asks fits there, or else with Review, which shows the whole
  request over what you are doing.
- **Reconnection.** The app stops watching in the background and keeps an
  existing connection for up to 30 seconds if Android allows it. When you
  return, the app checks the connection or reconnects, then resumes watching
  what you had open. Repeated failures while you are using the app back off.
  Once the computer has sent nothing for 10 seconds, and whenever the
  phone's network changes, the app checks that it still answers; a connection
  still being made then starts over on the new network. A slow link still
  sending, either way, isn't taken for a lost one, so a photo gets the time it
  needs, but an answer 30 seconds late gets a fresh connection. While it
  doesn't answer, or the connection is being made again, each screen says when
  it was last updated, and answers, messages and Stop wait until the app has
  caught up.

## Install on Android

Some cagents releases include the app as an APK; it isn't in an app store.
The [Android app page](https://cagents.carsonburke.com/mobile/#install) links
the APK from the newest release that has one, which may be older than the
latest release. You can also [build the preview](#build): `mise run
mobile:install` builds it and installs it on the connected phone.

Open the release's `cagents-android-VERSION.apk` on your phone and tap the
downloaded file. On Android 14 and later, if the
installer asks for permission, tap **Settings**, enable **Allow from this
source**, then go back and tap **Install**. You can also find that permission
under **Settings → Apps → Special app access → Install unknown apps**. Select
the browser or file manager you used to open the APK. You can turn the
permission off again after installing.

Open the app from the installer and [pair it with your computers](#connect-a-computer).
To update, open and install a newer APK. Android keeps your pairing data
when the newer release uses the same signing key.

### Move from a preview build

The debug-key preview uses `dev.cagents.mobile.debug` and can stay installed
beside the release app. Open the release directly from the installer and
use its in-app scanner to pair each computer again. It creates a new phone
key and stores its own trusted hosts. Remove the preview after verifying the
new connections.

If you manually installed a debug-key build with the production ID
`dev.cagents.mobile`, Android will refuse to install the release over it.
Uninstall that build, then install the release and pair again. Uninstalling
deletes that build's local data.

## Open-source licenses

In **Settings → Open-source licenses**, search by library, module or license.
Tap a library to read its notices and full terms offline. Before you pair a
computer, the same entry is on the setup screen.

## Connect a computer

The computer needs cagents with phone pairing (the phone icon in its status
bar) and an SSH server the phone can reach, running OpenSSH 8.7 or later.

1. Install the app and open it. It makes its own Ed25519 key. Where the phone
   supports it (Android 13 and later), the private key stays in the Android
   Keystore's secure hardware. Elsewhere it is encrypted with a Keystore key.
2. On the computer, click the phone icon in the status bar, then **Pair a
   phone**. It shows a pairing code.
3. In the app, tap **Scan pairing code** and point the camera at the code.
   The app asks for the camera then, and uses it only on that screen.
4. The computer asks whether to allow the phone, showing the phone's key
   fingerprint, which the app shows too. Check that they match and click
   **Allow**.

The app then connects to the computer and shows its sessions. The code gave
it the computer's addresses, SSH port and user, and its host key, which the
app trusts at each address instead of asking on first connection. The
computer authorized the phone's key for the bridge alone, with `command=` and
`restrict`. A code lasts five minutes and works once; a photo of it pairs
nothing without **Allow** on the computer.

The app tries the addresses in the code's order, Tailscale first, giving
each a moment before trying the next as well, so it reaches the computer
from home or away. Next time it begins with the one that worked.

A computer paired by its code can introduce your others, which then appear
beside it, each trusted only by the host key it was introduced with. One you
remove from the phone stays away until you pair it by its own code.

If the system camera app reads the code, it can open it in cagents, which
asks before pairing. **Paste a pairing code** takes one copied as text.

### Set up by hand

Without pairing, or for a computer whose cagents can't pair yet, tap **Set up
by hand instead**:

1. Enter the computer's address, SSH port and user. Several addresses,
   separated by commas, are tried in order.
2. Copy the `authorized_keys` line the app shows, or share it to the computer,
   and append it to `~/.ssh/authorized_keys` there:

   ```text
   command="/home/you/.local/bin/cagents daemon bridge --mobile --start-work",restrict ssh-ed25519 AAAA... cagents-phone
   ```

   The command must be the absolute path of the installed `cagents`. With
   `command=` and `restrict`, the key can run the bridge and nothing else.
3. Allow the phone on the computer: press **Allow** beside it in the phone
   menu in the status bar, or run these in a terminal of your own. The first
   lists the phone with its key's fingerprint, for the second:

   ```sh
   cagents mobile phones
   cagents mobile allow SHA256:...
   ```

   It can then read your conversations, code and pull requests, message your
   agents, approve what they ask, start agents in your projects, commit changes, push them and
   open pull requests and merge them. With `--follow-only`, it can't start agents, commit, push or merge.
4. Tap **Connect**. On first connection the app shows the computer's host key
   fingerprint and the command that prints it on the computer, such as
   `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` for an Ed25519 key.
   Compare the two before trusting it. A later change of key is refused until
   you forget the old one under **Address and key** in its settings. For a paired computer, pair again from
   the computer instead.

The phone and the computer must reach each other: on the same network, or
over a VPN such as Tailscale when away.

## Build

The app is a Kotlin Multiplatform project with a Compose Material 3 Android
app:

- `shared/` is plain Kotlin: the API's messages, the protocol client, the
  conversation model and the reconnecting controller. Its tests run on the JVM.
  They decode `crates/mobile-api/fixtures/v1.jsonl`, the bridge's recording of
  every message, and drive the client against a fake bridge.
- `androidApp/` is the Android app: SSH (sshj), the phone's key, and the
  screens.

Each APK gets a license index for its own runtime dependencies. When a
library changes, review the resolved modules (including indirect ones),
the archive's license and notice files, and the upstream release's notices.
Update the exact coordinates in [licenses.json](androidApp/licenses.json)
and put complete texts in [assets/licenses](androidApp/src/main/assets/licenses).
Use `includedIn` for software inside another library, such as the KaTeX fonts
in RaTeX. Check those entries when updating the host library, too.
The APK build rejects unreviewed module versions or missing texts.

Like Rust, it builds on the build host (`CAGENTS_BUILD_REMOTE`, default
`fw16`): the tasks below mirror `mobile/` there with `scripts/gradle-remote`,
run one Gradle build that leaves no daemon behind, and bring back the test
reports and APKs. A Gradle build takes several gigabytes and every core for
minutes, so nothing runs it on the machine you work on: `./gradlew` refuses
to start unless `CAGENTS_GRADLE_LOCAL=1`, which only the build host's runs
and CI set. Set it yourself only to build on this machine deliberately; an
unreachable build host is an error, not a reason to build here. The build host
needs JDK 21 (Gradle provisions it when missing) and the Android SDK, at
`ANDROID_HOME` or `~/Android/Sdk`; installing needs only `adb` here. From the
repository root:

```sh
mise run mobile:test      # protocol and unit tests
mise run mobile:build     # debug APK in mobile/androidApp/build/outputs/apk/debug
mise run mobile:install   # build the preview and install it on the connected phone
mise run mobile:install-debug  # the debuggable build instead
```

When changing a library or plugin, [review and update its checksums](../docs/development.md#android-dependency-checksums)
in the same commit.

Both builds install beside a release build as `dev.cagents.mobile.debug`, and
either replaces the other, keeping the phone's key and trusted hosts.
They are signed with this machine's debug key (`~/.android/debug.keystore`,
or `ANDROID_DEBUG_KEYSTORE`), which the build host borrows for the build, so
they also replace what was installed from here before.

- The preview runs release code with R8 minification and uses the debug key.
  Use it on a phone. On a Pixel 8,
  scrolling a list of real sessions had 0.1% janky frames with it, against
  11–25% with the debug build, whose 90th-percentile frame was 32–48 ms.
- The debug build is for `run-as` and the debugger. It leaves its public key
  where adb can read it:

```sh
adb shell run-as dev.cagents.mobile.debug cat files/cagents-phone.pub
```

### Notifications

A computer whose welcome lists the `push_wake` feature gives its VAPID key,
and Settings then shows Notifications, off until the person turns it on.
Turning it on asks for Android's notification permission (Android 13 and
later), then:

1. The app subscribes with a UnifiedPush distributor, one instance per paired
   computer, named by a hash of the computer. It prefers the distributor
   built into the app, which delivers through Google's push service (FCM) and
   needs Google Play services, but uses the person's chosen or only other
   distributor, such as ntfy, when there is one and Play services isn't.
2. Once the distributor gives an endpoint and keys, the app sends them with
   `notifications.register` the next time it is connected, naming the phone by
   its SSH key's fingerprint and signing the connection's challenge. It sends
   them again on every connection, since the computer forgets a phone that
   pairs again. When the distributor replaces the endpoint, `RegisterWorker`
   tells that computer on a short SSH connection of its own, without the app:
   once there is a network, and again with growing pauses for about half a
   day if the computer can't be reached. Each computer has its own work. Once
   the computer has taken it, the phone checks it as after a wake, for what
   went to the old endpoint.
3. For each event, the computer sends an encrypted Web Push whose plaintext
   is only `n:`, `d:` or `c:` and random bytes: someone is needed, something
   finished, something was dealt with. The app ignores a wake of any other kind.
4. `WakePushService` counts the wake and enqueues `WakeWorker` as expedited,
   work queued behind any check already waiting or running, or delayed, to
   keep 10 seconds between checks. A check that finds no wake left to check
   ends at once. The worker
   connects on its own short SSH connection, reads the session list and
   notices with `sessions.watch` and `notifications.watch`, hangs up, and
   posts one notification for each session that needs the person and each
   failed run, taking down those no longer pending. Wakes that arrive during
   a check get another, up to three; any after that run again later. While
   the app is open and connected it doesn't check, since it shows the
   computer live; open but still connecting, it checks as it would in the
   background.
5. If the check fails and the app's own connection holds the computer's list,
   that list is shown instead. Otherwise, after a wake that said someone is
   needed, one notification says an agent needs you, without naming which; it
   goes once the app has the computer's list again. The check is then tried
   again once there is a network, with growing pauses for about an hour,
   unless only the person can mend what failed. Until one works, the
   notifications already showing stay. A new wake is checked without
   waiting for the next try.

Turning it off, or blocking the app's notifications or the "Agents need you"
channel, unsubscribes and tells the computer with `notifications.unregister`
when next connected. Pairing with another computer unsubscribes from the old
one, which isn't told: it stops waking the phone once the push service refuses
the dead endpoint. The app checks whether notifications are blocked each time
it comes to the foreground. Settings says On once the computer has taken the
registration, says it finishes on the next connection while the endpoint
waits for one, asks to pair again when the computer doesn't know this phone
or its key, and says the next connection tries again when the computer
couldn't take it. When the computer won't send to the push service's address
it says so, and when the computer gives no challenge to sign it asks to
update cagents there.

A notification offers a request's answers when the computer marks it as
answerable in one tap, as Attention does. One that pops up has a single line
for the request, so its buttons are the answers only where that line and the
buttons fit all of both (`AnswerRoom`). Otherwise its one button is Review,
which shows where the agent works and the request in full, with every answer.
Android asks to unlock a locked phone first. With the app lock on, either asks
for your fingerprint, face or screen lock whenever opening the app would, over
what you are doing; dismissing that answers nothing. `AnswerWorker` then gives
the answer over the app's connection if it is live, or else one made for it.
Meanwhile the notification says it is being sent, and the first answer tapped
is the one that counts (`OnTheirWay`). It goes once the computer has taken the
answer; if it hasn't, or can't be asked, the notification alerts and says why.
An answer not sent within two minutes, as without a signal, isn't given.

Each notification names the agent and what it asks. With the app lock on, a
phone locked with a PIN, pattern or password shows only which computer, and
that an agent needs an answer, on its lock screen, whatever Android's
lock-screen setting says, and the full notifications once it is unlocked.
Everything else the app posts is secret there, answers and failures to send
one included, and a separate notice (`LockedNotice`) names the computer. It
says "An agent needs an answer", or "An agent needs you" when runs only
failed, and offers no answers. It doesn't alert, and a tap opens Attention.
It goes once the app is open and past its lock, or with the last of the agents'
notifications, and comes back for an alert the person hasn't seen in the app. With the app lock off, Android's setting decides: where it
hides sensitive content, the lock screen shows "An agent needs you"; its
default shows the full notification. Turning the app lock on or off shows the
notifications already posted under the new rule, without alerting again. Opening
a conversation takes down its notification, and a notification about a
computer the phone is no longer paired with opens nothing.

To test the wake path, run the app on an emulator image with Google APIs, so
the built-in distributor works, or install a UnifiedPush distributor on it.
Pair it with a computer whose cagents serves `push_wake`, turn on
Notifications, leave the app, and make an agent wait for an answer, as
`tests/fixtures/mobile-scene.sh decisions` does. Follow it with:

```sh
adb logcat -s cagents-push WM-WorkerWrapper
adb shell dumpsys notification --noredact | grep -A3 dev.cagents.mobile
```

The unit tests cover what is posted and taken down (`AgentAlertsTest`), how
wakes are counted and spaced and the check against a fake bridge
(`WakeCheckTest`), what a notification offers and how an answer from it is
given (`NotifiedAnswerTest`), when its buttons are the answers
(`AnswerRoomTest`), that the first of two answers counts (`OnTheirWayTest`),
when the phone subscribes and tells the computer (`PushPlanTest`,
`PushRegistrarTest`), and what the lock screen says under the app lock
(`LockScreenContentTest`).

### Test pairing end to end

`scripts/mobile-pair-fixture` stands in for a computer to pair with, without
touching your own SSH server or `authorized_keys`. It runs a throwaway sshd on
loopback with its own host key, writes pairing codes the way the desktop does,
and answers the phone's request as the desktop's popover would. The bridges it
runs are a matched `cagents` and `cagentsd` you name, with a HOME of their
own. Run it on the machine the emulator runs on, from your own shell:

```sh
scripts/mobile-pair-fixture start ~/.local/state/cagents-main-sentinel/builds/COMMIT
scripts/mobile-pair-fixture code     # then open it on the emulator:
adb shell am start -a android.intent.action.VIEW -c android.intent.category.BROWSABLE -d "'CODE'"
scripts/mobile-pair-fixture allow    # once the phone shows its fingerprint
scripts/mobile-pair-fixture stop
```

The emulator reaches the fixture at 10.0.2.2. The code also comes as
`code.png`, a QR code.

To test a computer set up by hand, start the fixture with the host key to
test, such as `--host-key ecdsa`, or `--certificate` for an Ed25519 host
certificate. Set the app up with address 10.0.2.2 and the port `start` printed. After
trusting the key, authorize the phone with the key line from the app's
Settings:

```sh
scripts/mobile-pair-fixture authorize 'ssh-ed25519 AAAA...'
```

### Capture the app against a busy computer

For screenshots and review evidence of what the app really shows, run it in a
headless emulator on the build host, paired with a native-evidence fixture
computer whose daemon holds a realistic set of agents. From an SSH shell on the
build host, in the task's tool copy (`.worktrees/cev-NAME-tool`, made by
`scripts/native-evidence --remote fw16`), with the task's session running:

```sh
export CAGENTS_EVIDENCE_TASK=~/.local/state/cev/NAME
tests/fixtures/sidebar-rail-scene.sh seed      # once: projects and channels
tests/fixtures/mobile-scene.sh live            # the agents a phone would see
tests/fixtures/mobile-scene.sh decisions       # optional: a long command, a patch, several requests
tests/fixtures/mobile-scene.sh history         # optional: conversations nothing has open
scripts/mobile-emulator start                  # waits for the emulator slot; 2 cores, 2 GiB
scripts/mobile-emulator install androidApp-debug.apk
scripts/mobile-pair-fixture start "$CAGENTS_EVIDENCE_TASK/target-before/dev-runtime" \
    --evidence-task "$CAGENTS_EVIDENCE_TASK"
scripts/mobile-emulator pair "$(scripts/mobile-pair-fixture code)"
scripts/mobile-pair-fixture allow              # once the phone shows its fingerprint
scripts/mobile-emulator shot sessions          # shots/sessions.webp
tests/fixtures/mobile-scene.sh stream          # the working chat streams its answer
scripts/mobile-emulator adb shell input tap X Y
scripts/mobile-emulator stop; scripts/mobile-pair-fixture stop
```

The build host runs one emulator at a time, which every agent shares.
`mobile-emulator start` takes that slot (the flock on
`/var/tmp/cagents-fw16-emulator.lock`; `CAGENTS_EMULATOR_SLOTS` allows up to
3) and waits up to `--wait-lock` seconds (default 300) for it, naming its
holder, before giving up; `mobile-emulator status` shows who has it. The slot
is released by `stop`, when the emulator exits or its supervisor dies, and
after `--limit` seconds (default and most 1800), when the emulator is shut
down whether or not you are done, so build the APK and seed the scene before
starting it. Each emulator belongs to the task named by
`CAGENTS_EVIDENCE_TASK` (or `CAGENTS_EMULATOR_OWNER`), and the other commands
act only on that owner's emulator. It runs with its own adb server on a port
the default one does not scan, so it never reaches a phone or the user's adb
server, and its systemd scope is capped at 4 GiB and emptied when it ends.

The scene has chats waiting on an approval and on a question, one at work
that streams its answer on `stream`, finished and failed ones, and terminal
agents. `decisions` adds chats waiting on a long command with a session
grant, on a patch, and on several requests at once. `mobile-emulator shot` uses the emulator's own capture: with software
rendering, `adb shell screencap` can keep returning the launch splash.
A debug build's first screen after an install can take half a minute to draw
while the guest compiles it; wait for it rather than reading the splash as a
hang. If System UI restarts, `mobile-emulator demo` steadies the status bar
again. `adb shell cmd uimode night yes` gives the dark theme, and `wm size`
with `wm density` a tablet-sized layout. The pairing screen names the build host's
user and hostname; mask them before publishing a capture.
