# Installing, updating, and removing cagents

Most people want one of these:

- **Linux:** the [AppImage](#linux-appimage).
- **Mac:** the [disk image](#install-on-apple-silicon-macos).

Both install for your own account, without `sudo`, and update inside the app.
There is also a [Debian package](#debian-packages), an
[installer for the terminal](#install-with-the-verified-installer) and a
[portable archive](#portable-archive).

Run the commands on this page in your system's own terminal. In a terminal inside
cagents, the ones that install or remove it refuse.

- [Requirements](#requirements)
- Install: [AppImage](#linux-appimage), [Debian and Ubuntu](#debian-packages),
  [terminal](#install-with-the-verified-installer), [Mac](#install-on-apple-silicon-macos),
  [portable archive](#portable-archive), [the editor alone](#install-standalone-ceditor-on-linux)
- [Updating](#updating)
- [Uninstall or purge](#uninstall-or-purge)
- [More about the Linux installer](#what-the-installer-does)

## Requirements

| | Linux | macOS |
| --- | --- | --- |
| Computer | 64-bit Intel or AMD (x86_64) | Apple Silicon (M1 or newer) |
| System | glibc 2.35 or newer, such as Ubuntu 22.04 | macOS 13 or newer |
| Desktop | A Wayland session | Any |
| Git | 2.36 or newer | 2.36 or newer |

X11 sessions, musl distributions such as Alpine, Linux on ARM, Intel Macs and
Windows aren't supported.

**Git.** `git --version` shows yours. Ubuntu 22.04 comes with 2.34, which is too
old; use [newer Git packages](https://git-scm.com/install/linux). On a Mac, run
`xcode-select --install`.

**GitHub.** Pull requests need the GitHub CLI, `gh`; everything else works without
it. [Install it](https://cli.github.com/), then sign in:

```sh
gh auth login --hostname github.com
```

cagents leaves the sign-in to `gh` and never stores a GitHub token. If cagents says
your `gh` is too old, install the current one from the same page; some
distributions ship one that signs in but can't report it.

**Libraries, on Linux.** Most desktops have what cagents needs, and the Debian package
installs it for you. Otherwise look for Fontconfig, FreeType, the Wayland client,
xkbcommon, EGL and ALSA (for dictation). The built-in browser also needs what Chromium
does, such as NSS, GBM, CUPS and AT-SPI. Text uses your desktop's fonts; Open Sans and
Noto Sans Mono look best.

## Linux AppImage

1. Download [cagents-x86_64.AppImage](https://github.com/CarsonBurke/cagents/releases/latest/download/cagents-x86_64.AppImage).
2. In your file manager, open the file's properties and allow it to run as a program.
3. Open it. The first time, it installs cagents for your account and opens it.

From then on, start cagents from your application menu. You can delete the download.

If nothing opens, your system may lack FUSE. Run it this way instead:

```sh
chmod +x cagents-x86_64.AppImage
./cagents-x86_64.AppImage --appimage-extract-and-run
```

Opening an older AppImage opens the cagents you have. Opening a newer one also
offers its version as an update. If it says your installed version can't review an
update, follow the steps below.

### Cold installation for older Linux installs

Save your work, finish or close every chat and terminal, and close every cagents
window. Then stop the background service and check that it stopped:

```sh
cagents daemon stop --require-empty
cagents daemon status
```

Then [install from a terminal](#install-with-the-verified-installer) and open cagents
again.

## Debian packages

For Debian and Ubuntu. APT installs the libraries cagents needs. The package
doesn't update inside the app, and `apt upgrade` doesn't find new releases. **Settings →
About** says when there is one: run the same command again to install it, then open
cagents. Windows that were open close and open again with the new version, and your
chats and terminals go on.

```sh
(
  set -eu
  releases='https://github.com/CarsonBurke/cagents/releases'
  latest="$(curl -fsSL --proto '=https' -o /dev/null -w '%{url_effective}' "$releases/latest")"
  version="${latest##*/v}"
  download_dir="$(mktemp -d)"
  trap 'rm -rf "$download_dir"' 0
  trap 'exit 1' HUP INT TERM
  chmod 755 "$download_dir"
  cd "$download_dir"
  curl -fsSL --proto '=https' --fail-early --remote-name-all \
    "$releases/download/v$version/cagents_${version}_amd64.deb" \
    "$releases/download/v$version/SHA256SUMS"
  sha256sum --ignore-missing --strict --check SHA256SUMS
  sudo apt install git "./cagents_${version}_amd64.deb"
)
```

The programs go under `/usr/libexec/cagents`, with `cagents` and `ceditor` in
`/usr/bin`. Where AppArmor 4 or newer is in use, such as Ubuntu 24.04, the package
adds `/etc/apparmor.d/cagents-browser` so the built-in browser's sandbox works; put
your own additions in `/etc/apparmor.d/local/cagents-browser`.

[Daemon and upgrades](daemon.md#debian-packages) says what an upgrade does to
running agents. If you have the retired `cagents-browserless` package, install
`cagents`, then remove the old one once its background service has stopped.

### Switch to the Debian package

If you installed cagents with the AppImage or from a terminal, remove that copy
first. Otherwise your application menu keeps opening it. Finish or close every chat
and terminal and quit cagents, then run this in your system's own terminal:

```sh
"${XDG_DATA_HOME:-$HOME/.local/share}/cagents-install/current/bin/cagents-uninstall"
```

Then install the Debian package with the command above. Your chats, settings and
accounts stay. Don't add `--purge`, which deletes them.

The Debian package doesn't update in the app: install the next one the same way. If
you start cagents at boot, run `cagents daemon boot enable` again afterwards.

## Install with the verified installer

This downloads the latest release and its installer, checks both against the
release's checksums, and installs only if they match:

```sh
(
  set -eu
  releases='https://github.com/CarsonBurke/cagents/releases'
  latest="$(curl -fsSL --proto '=https' -o /dev/null -w '%{url_effective}' "$releases/latest")"
  tag="${latest##*/}"
  case "$tag" in v[0-9]*) ;; *) echo 'Expected a versioned release tag' >&2; exit 1 ;; esac
  version="${tag#v}"
  download_dir="$(mktemp -d)"
  trap 'rm -rf "$download_dir"' 0
  trap 'exit 1' HUP INT TERM
  archive="cagents-${version}-x86_64-unknown-linux-gnu.tar.gz"

  (
    cd "$download_dir"
    curl -fsSL --proto '=https' --fail-early --remote-name-all \
      "$releases/download/$tag/install.sh" "$releases/download/$tag/SHA256SUMS" \
      "$releases/download/$tag/$archive"
    awk -v archive="$archive" \
      '$2 == "install.sh" { print; installer++ } $2 == archive { print; payload++ }
       END { exit(installer != 1 || payload != 1) }' \
      SHA256SUMS > selected-checksums
    sha256sum --strict --check selected-checksums
  )

  CAGENTS_ARCHIVE="$download_dir/$archive" \
  CAGENTS_CHECKSUMS="$download_dir/SHA256SUMS" \
    sh "$download_dir/install.sh" --version "$version"
)
```

To read the installer first, add `less "$download_dir/install.sh"` before the
`CAGENTS_ARCHIVE` line. To install a particular version, replace the `latest=` and
`tag=` lines with its tag, such as `tag=v0.2.19`.

The checksums show that the files are the ones the release lists. They can't show
that the release itself is trustworthy.

If your shell doesn't know `cagents` afterwards, `~/.local/bin` isn't on its `PATH`.
Use the application menu, or `~/.local/bin/cagents ui`.

## Portable archive

Unpack `cagents-VERSION-x86_64-unknown-linux-gnu.tar.gz` from
[Releases](https://github.com/CarsonBurke/cagents/releases/latest) and run it in
place. Download `SHA256SUMS` beside it to check it first:

```sh
sha256sum --ignore-missing --strict --check SHA256SUMS
tar -xzf cagents-VERSION-x86_64-unknown-linux-gnu.tar.gz
./cagents-VERSION/bin/cagents ui
```

Keep the `bin` directory together, because its programs start one another. It
doesn't update inside the app.

## Install standalone Ceditor on Linux

cagents already includes the `ceditor` command. To use the editor without cagents,
download its own archive. It has the same requirements as cagents: x86_64 Linux with Wayland.

```sh
VERSION='0.2.19'
base="https://github.com/CarsonBurke/cagents/releases/download/v${VERSION}"
curl -fsSL --proto '=https' --fail-early --remote-name-all \
  "$base/ceditor-${VERSION}-x86_64-unknown-linux-gnu.tar.gz" "$base/SHA256SUMS-ceditor"
sha256sum --check --strict SHA256SUMS-ceditor
tar -xzf "ceditor-${VERSION}-x86_64-unknown-linux-gnu.tar.gz"
"./ceditor-${VERSION}/bin/ceditor"
```

Keep the `bin` and `lib` directories of `ceditor-VERSION` together.

## Install on Apple Silicon macOS

The Mac build is a preview. It has no built-in browser, so links open in your
default one, and no separate `ceditor` app.

1. Download [Cagents-arm64.dmg](https://github.com/CarsonBurke/cagents/releases/latest/download/Cagents-arm64.dmg)
   and open it.
2. Drag **Cagents** to **Applications**, then open it from Applications, not from the
   disk image.
3. If macOS blocks it, close the message. Open **System Settings → Privacy &
   Security**, scroll to **Security** and click **Open Anyway**, then **Open**.
   [Apple explains this step](https://support.apple.com/en-us/102445).

The first launch installs the `cagents` command and a background service that starts
when you log in.

Opening the app from a newer disk image asks before it updates the cagents you have.
Opening an older one opens the version you have.

If the first launch can't install cagents, an alert says so, with the reason when
there is one. Fix that, then open Cagents again.

**Install from Terminal.** This checks the files against the release's checksums
before it runs them:

```sh
(
  set -eu
  releases='https://github.com/CarsonBurke/cagents/releases'
  latest="$(curl -fsSL --proto '=https' -o /dev/null -w '%{url_effective}' "$releases/latest")"
  tag="${latest##*/}"
  case "$tag" in v[0-9]*) ;; *) echo 'Expected a versioned release tag' >&2; exit 1 ;; esac
  version="${tag#v}"
  download_dir="$(mktemp -d)"
  trap 'rm -rf "$download_dir"' 0
  trap 'exit 1' HUP INT TERM
  archive="cagents-${version}-aarch64-apple-darwin.tar.gz"

  (
    cd "$download_dir"
    curl -fsSL --proto '=https' --fail-early --remote-name-all \
      "$releases/download/$tag/install-macos.sh" "$releases/download/$tag/SHA256SUMS-macos" \
      "$releases/download/$tag/$archive"
    awk -v archive="$archive" \
      '$2 == "install-macos.sh" { print; installer++ } $2 == archive { print; payload++ }
       END { exit(installer != 1 || payload != 1) }' \
      SHA256SUMS-macos > selected-checksums
    shasum -a 256 -c selected-checksums
  )

  CAGENTS_ARCHIVE="$download_dir/$archive" \
  CAGENTS_CHECKSUMS="$download_dir/SHA256SUMS-macos" \
    sh "$download_dir/install-macos.sh" --version "$version"
)
```

It puts `Cagents.app` in the Applications folder of your home folder
(`~/Applications`) and the command at `~/.local/bin/cagents`. Spotlight may not list
the app, because it is a link; open it with `open ~/Applications/Cagents.app` and
keep it in the Dock.

If Terminal doesn't know `cagents`, add its folder to your `PATH` and open a new
window:

```sh
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zprofile
```

**Removing.** Finish or close every chat and terminal and quit cagents. Then stop the
background service and run the installer's removal:

```sh
(
  set -eu
  releases='https://github.com/CarsonBurke/cagents/releases'
  latest="$(curl -fsSL --proto '=https' -o /dev/null -w '%{url_effective}' "$releases/latest")"
  release="$releases/download/${latest##*/}"
  download_dir="$(mktemp -d)"
  trap 'rm -rf "$download_dir"' 0
  trap 'exit 1' HUP INT TERM
  cd "$download_dir"
  curl -fsSL --proto '=https' --fail-early --remote-name-all \
    "$release/install-macos.sh" "$release/SHA256SUMS-macos"
  awk '$2 == "install-macos.sh" { print; found++ } END { exit(found != 1) }' \
    SHA256SUMS-macos > installer-checksum
  shasum -a 256 -c installer-checksum
  "$HOME/.local/bin/cagents" --no-start daemon stop --require-empty
  sh ./install-macos.sh --uninstall
)
```

This keeps your settings, sessions and transcripts; `--purge` instead of
`--uninstall` removes those too. If you dragged Cagents from a disk image, move that
copy to the Trash as well.

## Updating

### In-app updates

cagents looks for a new release every hour and soon after the computer wakes up. It
downloads the release in the background, checks its [signature](releasing.md#signing)
and tries it out on copies of your data. Once the new version can start at once, an
**Update to 0.2.21** button appears at the right end of the header and in
**Settings → About**. Pressing it is all there is to do.

Chats and terminals carry on, also those of agents in the middle of their work. Open
windows change to the new version by themselves and keep your drafts. One with unsaved
text in a file does so once you have saved it. [Linked computers](devices.md) follow; one
that is off does so when it's back.

If the new version doesn't work in its first minute, the one before it comes back by
itself and a notice says why. To go back yourself, press **Back to 0.2.20** beside the
version in About. It is there as long as cagents still has that version.

About also says what keeps cagents from getting a new version ready, such as too little
space on the disk, and when a copy can't update itself. For the Debian package, it says
when a new release is out and where to get it.

### From the command line

```sh
cagents update
```

This updates to the newest release without asking, and waits until it is done. Agents
that are working carry on after the update. To get another
newer [release](https://github.com/CarsonBurke/cagents/releases), name it:
`cagents update 0.2.21`. If an update already runs, the command waits for that one.
`cagents update --back` returns to the version you had before.
cagents 0.2.19 and older don't have this command; update them with
`cagents daemon upgrade --version 0.2.20`.

An agent with **Full approvals** on this computer can run it too. The background
service then does the update, so it goes on when the agent's own session stops for it.
Other agents are refused.

`cagents daemon upgrade --version 0.2.21` shows what happens to each chat and terminal
first and asks you to confirm; `--wait-for-idle` lets agents that are working finish.

On Linux, running the installer again also updates. If cagents is running, its windows
close and open again, and your chats and terminals go on.

On a Mac, the installer doesn't replace a running installation. Finish or close every
chat and terminal, quit cagents, and stop the background service before you run it:

```sh
"$HOME/.local/bin/cagents" --no-start daemon stop --require-empty
```

If an earlier update was interrupted, for example because the computer restarted during
it, the installer asks once whether to set it aside and go on. Your chats are kept, and
agents that were cut off can be continued (Codex agents once you open cagents again).
Any answer but `y` or `yes` changes nothing.
Without a terminal to ask in, the installer changes nothing. To answer yes there, add
`--set-aside-interrupted-update` at the end of the line that runs the installer, which is
`sh "$download_dir/install.sh" --version "$version"` in the commands above and
`install-macos.sh` on a Mac:

```sh
    sh "$download_dir/install.sh" --version "$version" --set-aside-interrupted-update
```

After a restart of the computer, the old version's background service can still hold the
interrupted update. That service can't be stopped with `daemon stop`. The installer asks
whether to end it, along with any Codex it started for your chats, so skip stopping the
background service yourself. If Codex is in the middle of a turn, that turn is cut off.
Commands that Codex started there, such as a dev server, usually end too. The installer asks this only in a terminal, also with
`--set-aside-interrupted-update`: without one, it ends nothing and changes nothing.
Quit cagents before you answer `y`, so that it doesn't start the service again.

The installer doesn't ask about an interrupted update that the new version can finish
itself. If the new version fails to, the installer says so; run it again with
`--set-aside-interrupted-update`, which sets such an update aside too.

The new version takes over agents that cagents kept running. For any other agent that
could still be working in one of your chats, that option isn't enough: the installer asks
you to restart the computer, or, if you already did, to end the program it names.
If it can't tell whether a program is an agent in one of your chats, or if the check for
running agents fails, it says so and changes nothing. When the check fails, it gives the
reason and names no program. If you restarted the computer and are sure that no agent is
still working in any of your chats, also add `--ignore-running-agents`: it covers both
cases, but not an agent that is known to run one of your chats.

If the installation fails after a yes, the interrupted update stays set aside, and
running the installer again doesn't ask about it.

## Uninstall or purge

On Linux, after the AppImage or the terminal installer:

```sh
"${XDG_DATA_HOME:-$HOME/.local/share}/cagents-install/current/bin/cagents-uninstall"
```

This keeps your settings, sessions and transcripts. Add `--purge` to remove those
too ([which folders](configuration.md#files-and-directories)). With a custom
`--prefix`, run the copy in that prefix and pass the same `--prefix`.

It refuses while terminals or agents are running, or while an update is in progress.
Finish them, or end them all with `cagents daemon stop --confirm`.

For the Debian package, finish or close every chat and terminal, then:

```sh
cagents daemon stop --require-empty
sudo apt remove cagents
```

APT leaves your settings and sessions in place. If you turned on starting at boot,
run `cagents daemon boot disable` first.

On a Mac, see [Removing](#install-on-apple-silicon-macos).

## What the installer does

The rest of this page is about `install.sh`, which the AppImage runs too.

It never uses `sudo` and refuses to run as root. It puts each version in its own
folder under `${XDG_DATA_HOME:-$HOME/.local/share}/cagents-install/` (or
`--prefix PATH`), points `current` at it, adds the application menu entries, and
links `cagents` and `ceditor` into `~/.local/bin`. If something else is already at
those links, it refuses rather than replace it. It runs a program from the release
before it installs anything, so if programs can't run from `/tmp` on your computer, set
`TMPDIR` to a folder where they can, such as `export TMPDIR="$HOME"`. `sh install.sh --help` lists every
option.

It starts `cagentsd`, the background service, and starts it again at each graphical
login. On a server you reach over SSH, use
[`cagents daemon boot enable`](daemon.md#starting-at-boot) instead.

With both `CAGENTS_ARCHIVE` and `CAGENTS_CHECKSUMS` set, it installs without a
network. Otherwise it downloads the release with `curl`. For another repository, set
with `CAGENTS_REPOSITORY`, it uses `gh` if you are signed in.

If you build the editor from source with `scripts/install-ceditor` at the default
prefix, updates keep your build. To go back, remove
`~/.local/lib/ceditor/current/.prefer-source` and run the installer again.

A downgrade from 0.2.6 or later to 0.2.4 is unsupported once cagents has signed out
one of its own accounts, because 0.2.4 can't read that account list.

### Stage a version without applying it

`--stage-only` installs a verified version without closing windows or touching the
daemon. The open app then offers it like any other update.

### Withdraw or re-select a staged build

After a successful install or stage, cagents keeps the version served by
`current`, the version it replaced, and any version still used by a running
process or the installation's runtime owner. A recovered or abandoned retry
candidate can be removed after two weeks, once a standalone install has
verified recovery is settled. Unrecognized files and directories are left alone.
The background service removes the versions it prepared itself, which have more
than the version in their folder's name. That includes the one you had, soon
after you install or select another one this way, so you can't go back to it.

To change which retained version `current` serves without applying it, add
`--select VERSION` to `--stage-only`.

```sh
CAGENTS_ARCHIVE=dist/cagents-RELEASE-x86_64-unknown-linux-gnu.tar.gz \
CAGENTS_CHECKSUMS=dist/SHA256SUMS \
sh dist/install.sh --select 0.1.3+local.582a054bc --stage-only
```

Select the version your windows and daemon already run to withdraw a staged
build: the windows stop offering **Update and reopen**, and launching cagents
opens that same version. Select the staged build again to restore its offer
exactly as staging left it. Selection installs nothing and removes no version;
it does not close windows, start, stop or checkpoint the daemon.

The installer and archive only provide a verified coordinator, so the installed
builds do not need to support selection. Run it from a release that does,
either a local `dist/` directory or a downloaded release (`--version` names that
release, not the selected one). Selection holds the same launch fence and
ownership checks as `--stage-only`, and it refuses when:

- the version is not a complete matched set in this installation's `versions/`;
- the daemon and the live windows run different versions, for example after
  windows reopened on a compatible build that shares an older daemon. Selection
  never closes windows, so it cannot withdraw that build;
- windows or a daemon are running, and the version is neither the one they run
  nor a build staged over it;
- the staged build was recorded as sharing the running background service, which
  has since stopped. Start the original version's background service before re-selecting
  the staged build;
- an application update is in progress, or an interrupted update's recovery
  is still pending;
- the version is a candidate the installer has not verified, for example one
  kept after an update rolled back or could not verify it was ready. Builds
  that an earlier release installed through an application update are
  refused the same way unless they are current or running. Install that
  release again to verify it;
- `current` changed while the selection was being prepared.

With no window or daemon running, any complete installed version other than
such a candidate can be selected. Selecting an older version this way is like
installing an older release on purpose: its daemon cannot open a shared
workspace store that a newer release converted (see [Daemon](daemon.md)).

A withdrawn build stays installed, so windows do not offer to download that
release again; select it to restore it.

Run it from your own terminal. An agent needs Full approvals to select. A focused
window rechecks the installation every 10 seconds and an unfocused one when it
regains focus, so a window can briefly keep showing a withdrawn offer.
Clicking it then is refused with "the installed candidate changed" and changes
nothing.

### Replace the daemon directly

`--restart-daemon` saves and closes the windows, records the running sessions and
replaces the daemon at once, interrupting agents that can't continue. Prefer the
app or `cagents update`.
[Daemon and upgrades](daemon.md#full-daemon-upgrades) describes it in full.

| Option | Effect |
| --- | --- |
| `--stage-only` | Publish a verified candidate without closing windows or changing the daemon |
| `--select VERSION` | With `--stage-only`, serve an installed version instead of publishing this release |
| `--restart-daemon` | Checkpoint supported sessions and replace the running daemon |
| `--require-empty-daemon` | With `--restart-daemon`, refuse rather than interrupt live sessions |
| `--relaunch-agents` | With `--restart-daemon`, relaunch agents that have no exact resume identity into their resume picker (requires an installed CLI that can record this) |
| `--no-relaunch-agents` | With `--restart-daemon`, refuse the upgrade while any agent has no exact resume identity |

Without either relaunch option, the installed CLI decides: it follows the
`relaunch_agents_on_upgrade` setting, which is on by default. An installed CLI
older than that setting never relaunches unless `--relaunch-agents` is given.
