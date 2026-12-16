# Installing, updating, and removing cagents

- [Requirements](#requirements)
- [Install with the verified installer](#install-with-the-verified-installer)
- [Convenience install](#convenience-install)
- [Linux AppImage](#linux-appimage)
- [Debian packages](#debian-packages)
- [Portable archive](#portable-archive)
- [Install standalone Ceditor on Linux](#install-standalone-ceditor-on-linux)
- [Install on Apple Silicon macOS](#install-on-apple-silicon-macos)
- [What the installer does](#what-the-installer-does)
- [Updating](#updating)
- [Uninstall or purge](#uninstall-or-purge)

Releases are public at [CarsonBurke/cagents](https://github.com/CarsonBurke/cagents/releases).
The installer and the commands below download them over HTTPS with `curl`; no
GitHub account is needed. You can also download release assets directly from
the releases page; tagged builds stamp the repository into the released copy of
`install.sh` automatically.

Run the installation and removal commands below from a system terminal outside
cagents. Terminals opened in cagents are hosted sessions; these protected commands
refuse there even when you type them yourself.

## Requirements

The main release target is **Linux x86_64 with glibc**, built on Ubuntu
22.04, running in a **Wayland** session. The **Apple Silicon Mac** preview
requires macOS 13 or newer. See
[Install on Apple Silicon macOS](#install-on-apple-silicon-macos). X11, musl,
ARM Linux, Intel Macs, Windows, and other package formats are not supported yet. A normal graphical login
provides an absolute `XDG_RUNTIME_DIR`, which cagents uses for the private
daemon socket. The archive installer rejects glibc versions older than 2.35
and unknown version results before installing or updating. Existing installations
can still be removed on older glibc systems.

The `.deb` declares `git (>= 2.36)`, `libc6 (>= 2.35)`, Fontconfig, FreeType,
GCC/libstdc++, Wayland client, xkbcommon, ALSA (`libasound2`, which dictation's
microphone capture uses, through PipeWire or PulseAudio where they run) and zlib
runtime dependencies. The full package also requires `libegl1` and the desktop
libraries Chromium's CEF runtime loads (`packaging/cef-runtime-depends`,
including NSS/NSPR, ATK/AT-SPI, Cairo, Pango, CUPS, D-Bus, GBM, udev, and
X11/XCB); the browserless package does not add these dependencies. The portable
archive needs equivalent libraries. Git 2.36 or newer is required for
NUL-delimited worktree discovery, so Ubuntu 22.04's default Git 2.34 must be
upgraded separately. Hosted terminals need a shell, PTY support, and Linux
`/proc`.

Interface text uses the desktop's installed fonts with Fontconfig fallbacks.
Install Open Sans and Noto Sans Mono if they are not already available.

The GitHub CLI, `gh`, is optional for local-only use but required for GitHub
and pull-request features. Installing and updating cagents do not need it.
Install it from your distribution and authenticate as the same desktop user:

```sh
gh auth login --hostname github.com
gh auth status --active --hostname github.com --json hosts
```

cagents delegates authentication to `gh`; it never asks for or stores a GitHub
token itself.

Pull-request features require the JSON authentication-status capability shown
above. If the command reports `unknown flag: --json`, upgrade GitHub CLI using
the [official installation instructions](https://cli.github.com/). Older
distribution packages can authenticate successfully while lacking this
capability; refreshing or signing in again does not add it.

## Install with the verified installer

This flow resolves the latest release once, pins that exact tag for every
download, verifies both the installer and archive against the release checksum
manifest, and hands the verified archive back to the installer:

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

To inspect the installer first, add `less "$download_dir/install.sh"` just
before the `CAGENTS_ARCHIVE` line. To pin a particular version, replace the
`latest=` and `tag=` lines with that exact tag, for example `tag=v0.1.2`.

SHA-256 confirms that the files match the release manifest. It does not protect
against a compromised repository or release, so inspect the tag, release, and
installer according to your own trust requirements.

Supplying both `CAGENTS_ARCHIVE` and `CAGENTS_CHECKSUMS` keeps installation
offline. Without them, the installer downloads the release itself with `curl`.
For another repository set with `CAGENTS_REPOSITORY`, which may be private, it
uses an authenticated GitHub CLI when there is one. It never copies tokens into
its state, URLs, or command arguments.

Run `sh install.sh --help` for every option.

## Convenience install

This shorter flow runs the downloaded installer without inspecting it or
checking its checksum yourself; the installer still verifies the archive it
downloads. Use it only if you trust the repository and release:

```sh
(
  download_dir="$(mktemp -d)" || exit 1
  trap 'rm -rf "$download_dir"' 0
  trap 'exit 1' HUP INT TERM
  releases='https://github.com/CarsonBurke/cagents/releases'
  latest="$(curl -fsSL --proto '=https' -o /dev/null -w '%{url_effective}' "$releases/latest")" || exit 1
  tag="${latest##*/}"
  case "$tag" in v[0-9]*) ;; *) echo 'Expected a versioned release tag' >&2; exit 1 ;; esac
  curl -fsSL --proto '=https' -o "$download_dir/install.sh" "$releases/download/$tag/install.sh" &&
    sh "$download_dir/install.sh" --version "${tag#v}"
)
```

It looks up the latest release once, so the installer it runs and the version
it installs always match. To install a particular version instead, download
that tag's installer and name the version:

```sh
(
  VERSION=0.1.2
  download_dir="$(mktemp -d)" || exit 1
  trap 'rm -rf "$download_dir"' 0
  trap 'exit 1' HUP INT TERM
  curl -fsSL --proto '=https' -o "$download_dir/install.sh" \
    "https://github.com/CarsonBurke/cagents/releases/download/v${VERSION}/install.sh" &&
    sh "$download_dir/install.sh" --version "$VERSION"
)
```

## Linux AppImage

Download [cagents-x86_64.AppImage](https://github.com/CarsonBurke/cagents/releases/latest/download/cagents-x86_64.AppImage).
In your file manager, allow it to run as a program, then open it. The first
launch installs cagents for your account and opens the installed app. It uses
the same files and launchers as the script installer, so the download can be
deleted after installation. Later updates are available inside cagents.

Opening an older or equal AppImage opens your installed app. A newer AppImage
opens the installed app and stages the files if it supports staged update review.
For an installation without that support, follow the
[cold installation steps](#cold-installation-for-older-linux-installs).

The AppImage uses the static type-2 runtime with FUSE 3. If FUSE is unavailable,
mark the file executable and run it with `--appimage-extract-and-run`. That
opens the same installer after extracting the files to a temporary directory.

### Cold installation for older Linux installs

Save your work, finish or close every hosted session, and quit all cagents
windows. Use the installed build's CLI to stop the daemon and check its status.

```sh
cagents daemon stop --require-empty
cagents daemon status
```

Once the status reports that the daemon is stopped, use the
[verified installer](#install-with-the-verified-installer) for the release you
downloaded. Run the installer without `--restart-daemon`, then reopen cagents.

## Debian packages

Download the package and checksum manifest, verify the package, then let APT
resolve its shared-library dependencies:

```sh
VERSION='0.1.2'
base="https://github.com/CarsonBurke/cagents/releases/download/v${VERSION}"
curl -fsSL --proto '=https' --fail-early --remote-name-all "$base/cagents_${VERSION}_amd64.deb" "$base/SHA256SUMS"
sha256sum --ignore-missing --strict --check SHA256SUMS
sudo apt install git "./cagents_${VERSION}_amd64.deb"
```

The package installs the executables together under `/usr/libexec/cagents`
(including the CEF browser host and its Chromium runtime under
`/usr/libexec/cagents/browser/`), exposes `/usr/bin/cagents` and
`/usr/bin/ceditor`, and installs the desktop entry, icon, AppStream metadata,
and license notices (including `/usr/share/doc/cagents/CEF-CREDITS.html`)
system-wide. On systems with AppArmor 4 or newer (such as Ubuntu 23.10+), it
also installs `/etc/apparmor.d/cagents-browser` (from
`/usr/share/cagents/apparmor/cagents-browser`) so Chromium's sandbox can use
unprivileged user namespaces without shipping a SUID `chrome-sandbox`;
site-local additions belong in `/etc/apparmor.d/local/cagents-browser`.

A separately named **browserless** package, without the embedded Servo browser,
can be installed alongside the full package. It uses
`/usr/libexec/cagents-browserless`, exposes `/usr/bin/cagents-browserless`, and
installs separately identified desktop and AppStream metadata:

```sh
curl -fsSL --proto '=https' --fail-early --remote-name-all \
  "$base/cagents-browserless_${VERSION}_amd64.deb" "$base/SHA256SUMS-browserless"
sha256sum --ignore-missing --strict --check SHA256SUMS-browserless
sudo apt install git "./cagents-browserless_${VERSION}_amd64.deb"
cagents-browserless ui
```

Browserless builds keep terminals, repositories, worktrees, GitHub
pull-request flows, and persistence. New links open through the desktop portal,
falling back to `xdg-open` when no portal is available; Debian packages install
`xdg-utils`, and portable or source users must provide it for that fallback. A
restored browser pane keeps its saved URL, history, scroll position, and
fidelity, shows that the integrated browser is unavailable, and offers **Open
in system browser**.

How Debian upgrades treat a running daemon is described in
[Daemon and upgrades](daemon.md#debian-packages).

## Portable archive

The archive uses a self-contained directory layout. Keep its `bin` directory
intact (including `bin/browser/`, which holds `cagents-browser` and its CEF
runtime) so `cagents`, `cagents-ui`, `cagentsd`, `ceditor`, `cagents-dictate`,
and `cagents-browser` can find companions from the same release.
`share/doc/cagents/THIRD-PARTY-NOTICES` and
`share/doc/cagents/CEF-CREDITS.html` list the open-source libraries included in
the release and their licenses.

```sh
VERSION='0.1.2'
base="https://github.com/CarsonBurke/cagents/releases/download/v${VERSION}"
curl -fsSL --proto '=https' --fail-early --remote-name-all \
  "$base/cagents-${VERSION}-x86_64-unknown-linux-gnu.tar.gz" "$base/SHA256SUMS"
sha256sum --ignore-missing --strict --check SHA256SUMS
tar -xzf "cagents-${VERSION}-x86_64-unknown-linux-gnu.tar.gz"
"./cagents-${VERSION}/bin/cagents" ui
```

## Install standalone Ceditor on Linux

Starting with 0.2.6, the verified installer, the AppImage and the portable
archive include the `ceditor` command. To use the editor without cagents,
download its own archive. It has the same requirements as cagents: x86_64 Linux with Wayland.

```sh
VERSION='0.2.6'
base="https://github.com/CarsonBurke/cagents/releases/download/v${VERSION}"
curl -fsSL --proto '=https' --fail-early --remote-name-all \
  "$base/ceditor-${VERSION}-x86_64-unknown-linux-gnu.tar.gz" "$base/SHA256SUMS-ceditor"
sha256sum --check --strict SHA256SUMS-ceditor
tar -xzf "ceditor-${VERSION}-x86_64-unknown-linux-gnu.tar.gz"
"./ceditor-${VERSION}/bin/ceditor"
```

Keep the `bin` and `lib` directories of `ceditor-VERSION` together.

## Install on Apple Silicon macOS

The macOS build is a preview. It runs the same workspace, agents, terminals
and command line as on Linux, with these gaps:

- there is no integrated browser, so links open in your default browser;
- the standalone `ceditor` is Linux-only;
- 0.2.4 cannot update itself while agents and terminals keep running. To
  update, you finish or close every session first (see below).

It needs an Apple Silicon Mac with macOS 13 or newer and Git 2.36 or newer.
Check with `git --version`; if Git is missing or older, install a current one,
for example with the Xcode Command Line Tools (`xcode-select --install`) or
Homebrew.

**Install from a disk image.** On the [Releases](https://github.com/CarsonBurke/cagents/releases)
page, choose a release with a `Cagents-arm64.dmg` asset. Download and open it.

1. Drag Cagents to Applications. In Finder, open the copy in Applications.
2. If macOS blocks the ad hoc signed app, dismiss the alert. Open **System
   Settings → Privacy & Security**, scroll down to **Security**, and click
   **Open Anyway** for Cagents.
3. When the warning reappears, click **Open**. The first launch installs the
   command-line tool and the daemon login item, then starts the daemon.

After that, double-click Cagents to open it. [Apple’s first-open instructions](https://support.apple.com/en-us/102445)

A disk image never replaces an existing installation by itself. If you open a
newer disk image's app, it asks before any window opens. With 0.2.6 or later
installed, **Update** opens Terminal and runs the installed release's
`cagents daemon upgrade --version`, which downloads the release, shows which
terminals and agents the update stops or restarts, and asks you to confirm.
0.2.4 cannot update itself, so Terminal runs the disk image's installer
instead: close every terminal and agent session and quit cagents first, then
Terminal stops the daemon (which refuses while sessions remain) and installs
the new release. Either way, Cagents then opens on the new release. If you
open the installed release instead, 0.2.6 and later still offer the update in
the app. An older disk image says the newer installed release opens, and opens
it. A prerelease or local build only says it cannot replace the installed
release. A launch outside the graphical session, such as over SSH, doesn't
wait for an answer: it logs the message and opens the installed release.

**Install from Terminal.** Use this method for releases without a disk image,
or to verify the installer and archive before running them. The command below
uses v0.2.4. To use another release, change `tag` to a version with an Apple
Silicon archive, `install-macos.sh` and `SHA256SUMS-macos`.

```sh
(
  set -eu
  releases='https://github.com/CarsonBurke/cagents/releases'
  tag='v0.2.4'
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

To inspect the installer first, add `less "$download_dir/install-macos.sh"`
just before the `CAGENTS_ARCHIVE` line. As on Linux, SHA-256 confirms that the
files match the release manifest; it does not protect against a compromised
repository or release.

It installs as your user, without `sudo`:

- the app as `Cagents.app` in the Applications folder of your home folder
  (`~/Applications`, not the system `/Applications`). It links to the stable
  bundle under `~/Library/Application Support/cagents-install`. Spotlight and
  Launchpad may not list a link, so open it with
  `open ~/Applications/Cagents.app` or keep it in the Dock;
- the `cagents` command as `~/.local/bin/cagents`. A new Mac doesn't have
  `~/.local/bin` on its `PATH`; add it for zsh, then open a new Terminal
  window:

  ```sh
  echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zprofile
  ```

- a login item that starts the cagents daemon when you log in. The installer
  also starts it now unless you pass `--no-start`.

**Updating or reinstalling.** When a newer release is out, cagents says so
and shows its installer command; copy it and run it in Terminal. The installer
won't replace a running installation. First save your work, finish or close
every agent and terminal, and quit every cagents window. Then stop the daemon
and check that it stopped:

```sh
cagents --no-start daemon stop --require-empty
cagents --no-start daemon status
```

`--require-empty` refuses while sessions remain, so nothing is ended by
accident. To end the remaining sessions on purpose, use
`cagents daemon stop --confirm` instead.

**Removing.** The install command deletes its downloads, so fetch the
installer again to remove cagents. `--uninstall` removes the app, its links and
the login item and keeps your settings, sessions and transcripts; `--purge`
removes those too. Stop the daemon first, as for an update.
If you dragged Cagents from a disk image, move that copy to the Trash as well.
Set `tag` to the macOS release you installed.

```sh
(
  set -eu
  tag='v0.2.4'
  download_dir="$(mktemp -d)"
  trap 'rm -rf "$download_dir"' 0
  trap 'exit 1' HUP INT TERM
  cd "$download_dir"
  release="https://github.com/CarsonBurke/cagents/releases/download/$tag"
  curl -fsSL --proto '=https' --fail-early --remote-name-all \
    "$release/install-macos.sh" "$release/SHA256SUMS-macos"
  awk '$2 == "install-macos.sh" { print; found++ } END { exit(found != 1) }' \
    SHA256SUMS-macos > installer-checksum
  shasum -a 256 -c installer-checksum
  sh ./install-macos.sh --uninstall
)
```

Replace `--uninstall` with `--help` to list the options. The sections below describe the
Linux installer.

## What the installer does

This section and the next two cover Linux. On a Mac, see
[Install on Apple Silicon macOS](#install-on-apple-silicon-macos).

`install.sh` never uses `sudo` and refuses to run as root. It installs an
immutable version below `${XDG_DATA_HOME:-$HOME/.local/share}/cagents-install/`
(or `--prefix PATH`), switches the `current` symlink atomically, creates desktop
metadata under `${XDG_DATA_HOME:-$HOME/.local/share}`, and exposes `cagents` and
`ceditor` in `$HOME/.local/bin`. New application menu entries use absolute paths
so they work on desktops that omit this directory from `PATH`.

Those links point into `current`, so an update reaches them. If a desktop
tool has replaced one with a plain copy, and the copy is byte-for-byte the
installed file, the installer puts the link back and says so. It refuses
anything else at those paths, such as an edited copy, a directory, or a link
to somewhere else, and leaves it unchanged. If the installation then fails,
the copy is restored.

The standard installation starts its per-user `cagentsd` immediately and
registers it for graphical-login autostart. On a machine without a graphical
login, such as a server you reach over SSH, run `cagents daemon boot enable` so
the daemon starts at boot, adding `--resume-sessions` to have it reopen stopped
chats and agents then too (see [Starting at boot](daemon.md#starting-at-boot)).
See [Daemon and upgrades](daemon.md) for how the daemon, sessions, and upgrades
interact.

The first full release with Ceditor migrates the default-prefix launcher created
by older versions of `scripts/install-ceditor`. It preserves the editor's
settings, saved state, and private builds. The launcher follows `current` and
can still open the previous source build if you return to a release that
predates the bundled editor. Close and reopen an existing Ceditor window to
use an updated build. During a protocol-changing staged update, Ceditor opens
the build that matches the running daemon when available. If the previous
release has no bundled editor, you can edit files and finish the staged update
to connect review alerts.

To keep a source build, run `scripts/install-ceditor` from your checkout at the
default prefix. Later signed Cagents updates honor that choice for both the
command and the menu entry. To switch back, remove
`$HOME/.local/lib/ceditor/current/.prefer-source` and rerun the signed Cagents
installer.

## Updating

A manual downgrade to v0.2.4 is unsupported after an archive on v0.2.6 starts
signing out a managed account. Pending and completed sign-outs require an
account registry format that v0.2.4 refuses for managed launches and account
edits. Automatic update rollback can restore the prior installation before the
replacement admits sign-outs.

### In-app updates

Full self-managed (`install.sh`) installations, including packages built
locally with a `+local` version, check for a newer release at startup and every
six hours, and whenever you choose **Check for updates** in About. A check
reads the latest release's signed `release-metadata-2.json` through github.com's
public download links, so it needs `curl` but no GitHub sign-in, and spends no
GitHub API quota. The update is offered only when that metadata carries a
valid signature by a key the installed build trusts (see
[Releasing](releasing.md#signing)). The metadata names the SHA-256 of every
file the update downloads, including the installer, and the updater checks each
download against it. A newer stable version appears in a notice above the
workspace. Dismissing it with × retains the update in the notices popover.
Build metadata identifies the installed binaries but does not make a published
release with the same base version count as an upgrade.

Clicking it stages verified bytes, probes the candidate's protocol, and presents
its actual session impact before installation. Held terminals and supported
native Codex servers continue in the same processes. Other native chats wait
for idle, or you can explicitly choose interruption and exact resumption.
Changed session ownership or impact requires another confirmation. A compatible
replacement reopens windows while keeping the daemon and sessions alive.
Newer matched sets already installed under the same managed installation,
including local builds, use this same flow. Whichever window you update
from, the newer build's own updater performs the update, so its checks decide
what continues. Supported source protocols are wire-proven for the updater's
lifecycle operations. If the running daemon's protocol is not one of them, the
update is refused before anything changes; follow the cold installation the
refusal describes. Builds that cannot update themselves say why in About instead
of offering an update: a package installed by the system package manager
names it, a build from source asks you to install a release, and a build
without `curl` asks for it. Browserless builds do not download full releases.

The detached updater rechecks the selected release, verifies and seals the
downloaded bytes, and asks every open window to save. Dirty editors, unsent
native-chat input or attachments, pending chat transitions, active repository
mutations, and save failures veto the update. Prepared windows reject new user
mutations but still process outstanding completions and recheck blockers
before closing. After a final durable flush, the updater closes the windows,
runs the installer's full-upgrade handoff, and reopens the same named windows
from the newly installed executable. Failure status and the private installer
log stay under the installation's `.update/` directory. After you resolve a
veto or failure, the warning offers **Retry update** while the selected release
is still available. Starting a new update keeps the current job and keeps
verified successful jobs for at least 30 days. Failed or unresolved jobs
retain the inputs needed for recovery.

### From the command line

Rerun the installer for a compatible update: the existing daemon and its live
PTYs keep running. By default the installer verifies the staged CLI against the
running daemon before switching `current`. An incompatible build is installed
without replacing the running daemon; saved windows reopen with that daemon's
matching UI. Finish the staged update with `cagents daemon upgrade`, or with
the application's update control (see [In-app updates](#in-app-updates)). The
command displays the same impact, asks for approval, and waits for completion.
`--yes` skips the prompt; active native turns are interrupted and resumed
after the update unless you pass `--wait-for-idle`. The review groups panes by what happens after the update. Panes
that cannot reconnect reopen stopped; each lists how to reopen its conversation
or restart its terminal. The update keeps the saved panes and their files.
If the running service still reports an item that needs attention, resolve it
before updating. A changed inventory requires another review.

To make a verified build available without saving or closing running windows,
append `--stage-only` to the installer invocation. It publishes the complete
candidate while preserving unsaved windows and the running daemon; it does not
start, stop or checkpoint them. The existing application's update control then
offers the reviewed apply/reopen flow. Resolve any save blockers before applying:
staging makes the candidate available but does not complete the application handoff.
This option cannot be combined with restart, relaunch, uninstall or purge options.

#### Withdraw or re-select a staged build

After a successful install or stage, cagents keeps the version served by
`current`, the version it replaced, and any version still used by a running
process or the installation's runtime owner. A recovered or abandoned retry
candidate can be removed after two weeks, once a standalone install has
verified recovery is settled. Unrecognized files and directories are left alone.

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
- the staged build was recorded as sharing the running daemon, and that daemon
  has since stopped. Start the original version's daemon before re-selecting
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

Run it from your own terminal; an agent session cannot select. A focused
window rechecks the installation every 10 seconds and an unfocused one when it
regains focus, so a window can briefly keep showing a withdrawn offer.
Clicking it then is refused with "the installed candidate changed" and changes
nothing.

For an explicitly authorized direct daemon replacement, append
`--restart-daemon` to the installer invocation. The coordinator saves and closes
application windows before checkpointing. Supported holders retain live
processes; other recoverable sessions resume in new processes. This legacy
direct path authorizes interruption and requires checkpoint support in the
running daemon's own CLI. Prefer the application or `daemon upgrade` for a
session-by-session preview and waiting for native turns.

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

`--restart-daemon` cannot be combined with `--uninstall` or `--purge`. The full
handoff, rollback behavior, and the one-time bootstrap from legacy
installations are described in [Daemon and upgrades](daemon.md#full-daemon-upgrades).

## Uninstall or purge

For an `install.sh` installation, run the installed helper. A normal uninstall
keeps settings, sessions, transcripts, caches and diagnostics:

```sh
"${XDG_DATA_HOME:-$HOME/.local/share}/cagents-install/current/bin/cagents-uninstall"
```

To remove both program files and all cagents user data, meaning the `cagents`
directories under `$XDG_CONFIG_HOME`, `$XDG_DATA_HOME`, `$XDG_CACHE_HOME` and
`$XDG_STATE_HOME` (see [Files and directories](configuration.md#files-and-directories)):

```sh
"${XDG_DATA_HOME:-$HOME/.local/share}/cagents-install/current/bin/cagents-uninstall" --purge
```

The downloaded installer offers the equivalent `--uninstall` and `--purge`
options, and both scripts refuse to run as root. If you installed with a custom
`--prefix`, run that prefix's `current/bin/cagents-uninstall` with the same
`--prefix`.

Both entry points shut the daemon down only if it is empty, atomically. If live
terminals or spawn reservations remain, removal fails without terminating them
or removing program files. Finish them, or run `cagents daemon stop --confirm`
first. Removal also refuses, without removing anything, while the daemon is
still starting or stopping or an application update is in progress; retry once
it settles. It removes the updater's state with the program files, so the same
prefix can be reinstalled. Files you added to the prefix are kept, along with
its installation marker. Like installation, removal refuses a `--prefix` that is
a symlink; pass the real directory. It uses util-linux `flock` to hold the
updater's lock.

Remove a Debian installation with:

```sh
sudo apt remove cagents             # full package
sudo apt remove cagents-browserless # browserless package
```

APT removal and purge do not delete files in users' XDG directories,
including the unit `cagents daemon boot enable` writes; systemd skips that unit
once its program is gone, and `cagents daemon boot disable`, run before
removal, removes it (see [Starting at boot](daemon.md#starting-at-boot)).
