# Releasing

- [Building a release](#building-a-release)
- [Artifacts](#artifacts)
- [macOS](#macos)
- [Android](#android)
- [Native platform roadmap](#native-platform-roadmap)
- [Publishing](#publishing)
- [Signing](#signing)
- [Local package builds](#local-package-builds)

GitHub Actions builds and signs eligible releases. Each one comes out as a
[nightly](#nightlies), which only those who chose to get nightlies are offered.
Everybody else is offered it when a person who has used it decides so. Releases that need the recovery key are built and signed on
the local release path.

## Building a release

`scripts/build-release-linux` builds an exact Git tag in a private, rootless
Ubuntu 22.04 environment with Rust 1.93, Zig 0.17.1, and Git 2.55. This
keeps the glibc 2.35 baseline instead of inheriting a newer workstation's libc.
It runs no tests itself: every lane's tests (CLI, host, UI, CEF browser host,
dictation helper and editor) gate a release earlier, when main's
build sentinel on fw16 runs them on each commit it checks, in the ordinary test
profile ([Watching main after merges](development.md#watching-main-after-merges)).
`mise run release -- build` requires the tagged commit's passing verdict. The
builder packages the shipped binaries with `release` and checks them and the
desktop metadata. The archive and Debian package ship Ceditor beside
the matched Cagents binaries, along with the dictation helper `cagents-dictate`
and its third-party notices. The helper links against the
sherpa-onnx libraries that `scripts/sherpa-onnx-libs` verifies. The builder and
the publisher require the helper and its notices for sources that include it.

The archive, Debian package and AppImage also ship the CEF browser host
with the Chromium runtime it loads; see
[CEF browser panes](browser.md#packaging). The builder keeps the pinned
CEF distribution in the cache's `cef/` directory, so only the first build
downloads it.

The `cagents` package and standalone `ceditor` archive share one Ceditor build
and staged `cagents` and `cagentsd` binaries. Sharded GitHub Actions builds
split Linux compilation into three parallel shards (`full-ui`, `core`, and
`editor`, with `cagents-browser` built beside `ceditor` in `editor`).

Before exposing the bundle, the builder installs and removes the Debian
package and extracts the portable and standalone editor archives in disposable
Ubuntu 24.04 runtime images, all at once. This runtime checks actual package dependencies, shipped commands,
matched daemon startup as the production instance (which shows the shipped
binaries were built without debug assertions or the development feature, the
setting their whole production identity follows) and safe shutdown, live-daemon removal guards, and
preservation of unrelated files and saved app data. The compiler environment
remains Ubuntu 22.04; runtime smoke does not replace the glibc baseline checks.
The smoke has each installed browser host draw a page
(`cagents-browser --self-test`), which shows its Chromium data, subprocesses
and sandbox work as packaged, where the system allows user namespaces; a host
without `--self-test` skips it. It also checks Ceditor's version and verifies that the full archive,
Debian package, and editor-only archive carry identical Ceditor executables.
Before compiling, the builder validates the runtime cache or provisions it with
network access using `scripts/prepare-release-smoke-rootfs`. Every artifact
execution uses a separate networkless namespace with private user state. The
runtime cache defaults to
`$XDG_CACHE_HOME/cagents-release-smoke/ubuntu-24.04-amd64-v6` (or under `~/.cache`),
and `CAGENTS_RELEASE_SMOKE_CACHE` overrides it. Each cache keeps one pinned base
archive and one provisioned runtime image. The next preparation reclaims scratch
directories left by interrupted preparations while it holds the cache lock.

The versioned Linux AppImage embeds the full portable archive, installer
and a static type-2 runtime executable.
The build extracts the runtime from the checksum-pinned appimagetool 1.9.1
distribution and includes its license notice. To relink with a different
libfuse, follow `BUILD.md` in the [pinned runtime source tree](https://github.com/AppImage/type2-runtime/tree/caf24f9f712084686bfc24a70b75e50df0aefb9c).
The image's `--appimage-offset` prints the size of the original runtime prefix.
Copy the bytes after that offset and append them to the rebuilt runtime to use
the same filesystem payload.

The AppImage smoke uses the extraction fallback and opens the app
twice in an offline, nonroot headless Wayland session before uninstalling it.

Install `bubblewrap`, `curl`, `git`, and the standard archive tools locally.
The build and verification tools use the selected source revision to determine
which artifact layout to expect. For example, to rebuild an older tag:

```sh
mise run release:build -- --ref v0.2.3 --output /var/tmp/cagents-v0.2.3
```

`release:build` runs `scripts/build-release-linux`; its `--help` gives the cache
location and other details. `CARGO_BUILD_JOBS` defaults to one job per CPU,
limited to one per 2 GiB of available memory; set it lower on a shared host.
Download and build temporary files stay in its private
disk cache. The next build reclaims recognized scratch left by interrupted
runs after taking the cache lock. A supervisor keeps that lock through
sandbox teardown. When the builder's identity changes (its base image, Rust or
Zig version), the next build empties the cache the other builder left and starts
afresh, keeping only timing reports and files it doesn't recognize. It refuses a
directory marked by anything else. Building in turn from checkouts with
different builders therefore starts afresh each time, unless
`CAGENTS_RELEASE_CACHE` gives each its own directory. The cache keeps a source-only checkout of the selected
commit. Each build rewrites only changed files so Cargo can reuse unaffected
crates. Use a full checkout for automatic release notes, or pass
`--notes FILE` to build from a shallow checkout.

Add `--timings` to `release:build` to retain Cargo's unit reports for each
product and variant. The builder prints their directory inside its private
build cache. The build log also gives the archive packaging and offline smoke
times. Keep the Cargo job count and toolchain the same when comparing an
empty target directory with a build after switching commits.

## Native integrated browser capability smoke

Before publishing Linux artifacts, follow [the Wayland capability qualification](browser-wayland.md#qualification) with matched native executables. The browser requires `wl_compositor`, `wl_subcompositor`, and `wp_viewporter` at version 1 or newer. Verify a capable compositor and missing-protocol/timeout states, normal workspace startup, retained descriptors, and the system-browser action. Source registry fixtures do not replace Winit/native validation.

## Artifacts

- `cagents-${VERSION}-x86_64-unknown-linux-gnu.tar.gz`
- `cagents_${VERSION}_amd64.deb`
- `cagents-${VERSION}-sizes.txt`
- `SHA256SUMS`
- `install.sh`
- `ceditor-${VERSION}-x86_64-unknown-linux-gnu.tar.gz`
- `SHA256SUMS-ceditor`
- with a Linux AppImage build, `cagents-${VERSION}-x86_64.AppImage` and its
  byte-identical `cagents-x86_64.AppImage` alias. Both are covered by
  `SHA256SUMS` and the signed metadata. The alias provides the
  [latest download](https://github.com/CarsonBurke/cagents/releases/latest/download/cagents-x86_64.AppImage).
- with a macOS build ([macOS](#macos)): `cagents-${VERSION}-aarch64-apple-darwin.tar.gz`,
  `install-macos.sh`, `Cagents-${VERSION}-arm64.dmg`, and its byte-identical
  `Cagents-arm64.dmg` alias. `SHA256SUMS-macos` covers all four.
- with an [Android build](#android), `cagents-android-${VERSION}.apk`,
  `cagents-android.apk`, and `SHA256SUMS-android`, which covers both names
- from 0.2.20 on, `cagents-${VERSION}-${TARGET}.files.json` and
  `cagents-${VERSION}-${TARGET}.pieces` beside each platform's archive (see
  [File lists and pieces](#file-lists-and-pieces))
- `release-metadata-2.json`: the version, source commit, daemon protocol,
  release notes, and every other asset's size and SHA-256 (schema 2)
- `release-metadata-2.json.sig`: its signature (see [Signing](#signing))
- `release-metadata.json` and `release-metadata.json.sig`: what builds up to
  0.2.3 read (see [Trust generations](#trust-generations))

A bundle holds its metadata as `release-metadata.json` and its signature as
`release-metadata.json.sig`; the publisher gives them their published names.

Artifact selection is explicitly platform-aware. The metadata's `targets` lists
Linux x86_64 GNU, and `aarch64-apple-darwin` when the release carries the
macOS build; a release without it is exactly what one was before macOS builds
existed, and builds that predate them ignore the macOS entry and its assets.
Windows needs its own native port, validation, packaging, and signing before
its target can be enabled; the release tooling does not publish placeholder
binaries.

### File lists and pieces

An installed cagents updates by fetching the files it lacks instead of a
platform's whole archive. `scripts/release-files make` makes what it needs from
each finished archive, before the metadata that covers it is written and
signed; `SHA256SUMS` leaves both files out.

- `cagents-V-TARGET.pieces` holds the archive's files compressed one by one,
  end to end, so that each can be fetched with a byte range. A *piece* is one
  zstd frame (`zstd -19 --long=27`) of a whole file; equal files share one.
- `cagents-V-TARGET.files.json` names the release and lists every file, sorted
  by path, with its mode, size and SHA-256. `piece` gives the offset, size and
  SHA-256 of the compressed bytes. `part` says what an installation may leave
  out: `base` is everywhere, `desktop` is the window, the editor and dictation,
  and `browser` is Chromium with its credits. A file `release-files` doesn't know
  is `base`. `protocol` and `oldest_protocol` say which protocols the release's
  service answers; the second is `OLDEST_PROTOCOL` in the release's source, and
  absent when that names none.

`release-files check` then unpacks every piece and requires exactly the archive's
files, modes and layout. `publish-release` runs it again before it uploads
anything, before it publishes a draft and before it offers a release to
everybody. The list must be byte for byte what `release-files` would write, so
the publisher runs the tagged commit's own `release-files`, which wrote it; main
may write lists differently since. The same archives and zstd version give the
same bytes.

Releases carry no patches yet. With `--older DIR`, `make` also writes *patches*:
zstd frames that give a file from an older release's file at the same path (`zstd
--patch-from`, with a window of at most 2^30 bytes), kept only when smaller than
three quarters of the piece. The list names them under `patches`, where `from` is
the older file's SHA-256. `scripts/fetch-older-releases` fills that folder with the
archives of the last two published releases, checked against each one's signed
metadata.

## macOS

`scripts/package-macos` builds the Apple Silicon release on a Mac:
`cagents-${VERSION}-aarch64-apple-darwin.tar.gz`, `install-macos.sh` and
`SHA256SUMS-macos`. It needs Xcode's command line tools, rustup and the Zig
version pinned in `mise.toml`. Run it from the checkout so rustup selects
`rust-toolchain.toml`. For a direct package build, use `mise exec --` if
Zig is installed through mise. It builds the four executables with
the release profile for macOS 13 or newer: the CLI, the daemon, the UI with
the production identity `dev.cagents.Cagents` and without the integrated
browser, and the dictation helper, linked against the pinned sherpa-onnx static
libraries. The UI and the helper carry an embedded `Info.plist` section, so the
microphone permission prompt names cagents and its purpose. When building from
source, the packager checks the minimum macOS versions recorded in the Ghostty
archive used to link the daemon against the floor declared by the installer and
app.

Pass `--dmg` to build the drag-to-Applications installer alongside the
archive. The release build enables that flag for sources that support it.
The disk image bundles the archive and terminal installer, so first launch
can install offline. Both disk image names go in the signed release metadata,
and the stable name is available when
[the latest release includes macOS](https://github.com/CarsonBurke/cagents/releases/latest/download/Cagents-arm64.dmg).

1. Open the disk image and drag Cagents to `/Applications` or
   `~/Applications`.
2. Open the copy in Applications. If Gatekeeper blocks it, open **System
   Settings → Privacy & Security**, then select **Open Anyway** for Cagents
   and confirm.
3. Open Cagents normally from then on. The first launch installs the CLI and
   the LaunchAgent. The UI starts the daemon and uses the managed
   installation for future updates.

The disk image, app and bundled executables use ad hoc signatures. The daemon
uses the per-user LaunchAgent installed by the terminal installer. To remove
Cagents completely, remove the dragged copy when uninstalling.

The archive holds one version tree laid out as on Linux, so the install guard
reads it the same way, as companion lookup and the updater will once they
support macOS:

```
cagents-VERSION/bin/{cagents,cagents-ui,cagentsd,cagents-dictate}
cagents-VERSION/Cagents.app
cagents-VERSION/share/doc/cagents/{LICENSE,THIRD-PARTY-NOTICES}
```

`install-macos.sh` installs it under `~/Library/Application Support/cagents-install`
(`--prefix` overrides it):

- `versions/VERSION/` is the tree, and `current` links to the version that
  serves. The installer switches it atomically, keeps the version it replaced
  for rollback (named in `.previous`), and removes older trees that no running
  process uses, or none when `lsof` cannot tell. A version that cagents prepared
  itself lies in `versions/VERSION-HASH/`, where `.cagents-files.json` says which
  version it is; the installer leaves those to the background service to remove.
- `Cagents.app` is a stable launcher bundle. Its executable, a small C program
  (`packaging/macos/launcher.c`), runs the real path of `current/bin/cagents-ui`.
  Launch Services and the Dock keep one application across updates, because
  the bundle they know never moves. `~/Applications/Cagents.app` links
  to it; Spotlight and Launchpad may not list a link, so open it from
  `~/Applications` or keep it in the Dock.
- `~/.local/bin/cagents` links to `current/bin/cagents`.
- `~/Library/LaunchAgents/dev.cagents.Cagents.Daemon.plist` runs
  `cagents daemon start` once at login. It resolves `current/bin` to the
  selected version before starting the CLI, so the same login item works
  after an update. The daemon outlives the job and `cagents daemon stop`
  stops it.

The installer verifies the archive against `SHA256SUMS-macos`, accepts exactly
the release's members, refuses links in the tree, and checks every signature in
a private staging directory. Quit all cagents windows and stop the daemon
before replacing or removing an installation. The installer holds the
application launch fence while it checks for a running daemon and changes the
installation. A per-user publication lock also excludes a second installer
even when it uses another runtime directory. The installer starts the selected
daemon after releasing both locks, unless `--no-start` is set.

The release tree and bundle are staged on the prefix's volume. The login item
is staged beside the one it replaces, so it can be published by rename even when
the prefix is on another volume. The installer checks that each program runs
from its version tree before it switches `current`, the bundle, the links and
the login item. Renaming the record of the previous version commits the
installation. Before that commit, error handling and soft signals roll back
the publication.

`--uninstall` uses the installed CLI to acquire the fence, then removes the
installation, its links and its login item. `--purge` also removes saved app
data. Use an older release's own installer if its CLI predates this command.
Only installations under the account's own home register `Cagents.app` with
Launch Services. The installer unloads its previous login job during
publication. The new job runs at the next login. The package smoke test
installs under a private `HOME` and starts its isolated daemon directly.

Every executable and the bundle are signed ad hoc (`codesign --sign -`), which
Apple Silicon requires to run anything. Files that `curl`, `tar` or
`install-macos.sh` download carry no quarantine attribute, so Gatekeeper does
not assess them. A browser download is quarantined, and the installer clears
the attribute on the tree it installs. Gatekeeper can block the first launch
of the ad hoc signed app copied from the disk image. Use Open Anyway to
approve that launch.

Notarization, which would let people open a downloaded app without a warning,
needs an Apple Developer ID Application certificate and an App Store Connect
API key for `notarytool`. Signing would use `codesign --options runtime
--timestamp --sign "Developer ID Application: ..."` on each executable and
then the bundle, with the `com.apple.security.device.audio-input` entitlement
on the dictation helper, whose microphone the hardened runtime otherwise
denies. The notary service takes a zip, disk image or package, not a tarball:
the signed tree would be zipped with `ditto -c -k --keepParent`, submitted
with `xcrun notarytool submit --wait`, and the ticket stapled to `Cagents.app`
with `xcrun stapler staple` before the release archive is made. A bare
executable cannot hold a stapled ticket, so Gatekeeper would look the CLI's up
online. None of this is set up, and the credentials would stay outside source and build
artifacts like the release signing key.

To cut a release with the macOS build, give `cut` or `build` the Mac with
`--macos-host MAC` (or `CAGENTS_RELEASE_MACOS_HOST`). The release exports the
commit to a private staging directory on the Mac and runs that commit's
`scripts/package-macos`. The packager builds, signs and installs the package in
a private home and prefix to check the commands, bundle and login item. Cut
brings the macOS assets into the bundle before writing and signing the metadata.
The Mac removes the staged source and keeps the shared Cargo target in
`~/Library/Caches/cagents-release/target` for later builds. The publisher
then checks the asset set, `SHA256SUMS-macos`, and the archive's members. It
adds a macOS section to the release notes. Releases signed in
Actions build their Apple Silicon packages on a hosted runner. See
[Signing in GitHub Actions](#signing-in-github-actions).

To build and smoke-test macOS while fw16 prepares Linux, run
`scripts/release prepare-macos --commit SHA --macos-host macbook`. Use the
same SHA and host for `scripts/release cut --commit SHA --macos-host macbook`.
The prepared assets are under `$CAGENTS_RELEASE_BUNDLES/.prepared-macos`
and remain available for later cuts. Cut checks the source commit and asset
digests before using them. If preparation is missing or damaged, cut builds
and smoke-tests macOS on the selected host. Cut still requires the passing
fw16 verdict and Linux bundle for that same commit. When cut waits for main's
tip and the exact tip already has a passing test verdict, it prepares macOS
while waiting for the Linux bundle.

## Android

The Android companion ships with local releases that include `--android-assets`.
Building it is slow, so the APKs are optional: attach them to the releases you
choose. The [Android app page](https://cagents.carsonburke.com/mobile/#install)
links the newest release offered to everybody that carries `cagents-android-VERSION.apk`
and `SHA256SUMS-android`, and names its version when a later release has none.
The site reads the release list when it builds, and offering a release to
everybody rebuilds it. Assets attached to an already published release appear at the
next site deploy: run the **Deploy website to GitHub Pages** workflow on
`main` to show them sooner. Because the latest release may lack the APK, don't
link `releases/latest/download/cagents-android.apk`. Use the local release path
for Android.

### Set up Android signing on fw16

The release operator provisions the Android signing key for `dev.cagents.mobile`
once. Use a private directory outside Git, owned by the build user with mode
`0700`. The packager reads a PKCS#12 keystore named `release.p12` with the key
alias `cagents-android`, a one-line password in `store.pass`, and the pinned
certificate fingerprint in `signer.sha256`. Give all three files mode `0600`.
Android uses this key for in-place app upgrades. Release metadata uses its
own signing key.

Run this once from a private Bash shell on fw16 with JDK 21. It prompts for a
new keystore password and refuses to overwrite an existing signing directory.

```sh
(
  set -euo pipefail
  umask 077
  signing_dir="$HOME/.config/cagents/android-signing"
  mkdir -p -- "$(dirname -- "$signing_dir")"
  mkdir -m 700 -- "$signing_dir"
  cd -- "$signing_dir"
  read -r -s -p 'Android keystore password: ' android_password
  printf '\n'
  printf '%s\n' "$android_password" > store.pass
  unset android_password
  keytool -genkeypair -storetype PKCS12 -keystore release.p12 \
    -storepass:file store.pass -alias cagents-android -keyalg RSA \
    -keysize 3072 -validity 10000 -dname 'CN=Cagents Android Release'
  keytool -exportcert -storetype PKCS12 -keystore release.p12 \
    -storepass:file store.pass -alias cagents-android |
    sha256sum | cut -d ' ' -f 1 > signer.sha256
)
```

Keep an encrypted backup of the keystore and retain its password separately.
Keep a trusted copy of the public fingerprint on the release workstation.
Recover the same key and certificate when moving build hosts or changing
keystore protection. A change of signing key requires an [Android signing
lineage](https://developer.android.com/tools/apksigner) created while the old
key is still available. Qualify that migration on the supported Android
versions and update the packager and verifier together before changing the
pin. Losing the key without a lineage leaves existing users with a reinstall
and fresh pairing.

### Build and attach the APKs

Choose the exact trusted commit whose Linux bundle you will cut. On fw16,
run from a checkout containing that commit with Python 3.11+, JDK 21, and the
Android SDK configured as for `mobile:build`. Packaging and offline
verification use Build Tools 36.0.0 under `ANDROID_HOME` (by default
`~/Android/Sdk`). Set `CAGENTS_ANDROID_BUILD_TOOLS` to an absolute Build Tools
directory to select another installation.

```sh
mise run mobile:release -- --ref "$sha" \
  --signing-dir "$HOME/.config/cagents/android-signing" \
  --output "/var/tmp/cagents-android-$sha"
```

Gradle creates the unsigned release APK from the exported commit. The
packager checks the keystore against the pinned certificate, signs with
`apksigner`, then verifies the signature and the APK's production package
ID and version. The APK gets `versionName` from the Cargo release version and
`versionCode` from `MAJOR * 1000000 + MINOR * 1000 + PATCH`. Minor and patch
must be below 1000 and the result must be in Android's supported range.

Copy the output directory, including its build receipt, from fw16 to the
release workstation over SSH. The release workstation needs Python 3.11+,
Java and the SDK Build Tools for offline APK verification. When you set it
up, copy only the public fingerprint from the signing directory over an
authenticated SSH connection and keep that trusted copy for future releases.

```sh
mkdir -p "$HOME/.config/cagents"
scp fw16:.config/cagents/android-signing/signer.sha256 "$HOME/.config/cagents/android-signer.sha256"
```

For each cut, use that fingerprint to verify the supplied APKs.

```sh
scp -r "fw16:/var/tmp/cagents-android-$sha" /var/tmp/
export CAGENTS_ANDROID_SIGNER_SHA256="$(cat "$HOME/.config/cagents/android-signer.sha256")"
mise run release -- cut --commit "$sha" --android-assets "/var/tmp/cagents-android-$sha"
```

`release build VERSION` also takes `--android-assets`. Both commands
require the build receipt to match the selected source commit, verify the
APK and both checksums, then add the three assets to release metadata.
`release:verify` checks the APKs offline using the same public fingerprint.
See [Install on Android](../mobile/README.md#install-on-android) for sideloading
and moving from the debug-key preview.

## Native platform roadmap

[#7](https://github.com/CarsonBurke/cagents/issues/7) tracks Windows and macOS
build, packaging and release support. These are proposed ports, not supported
download targets. Release publication remains local; adding a native validation
lane does not require moving builds, signing credentials or publication into
GitHub Actions. PR validation coverage and its execution infrastructure still
need to be established for each target.

| Target | Current release status | Decision or prerequisite |
| --- | --- | --- |
| Linux x86_64 GNU | Supported build/package lane | Keep matched `cagents` and standalone `ceditor` artifacts and native smoke coverage |
| Windows x64 | No supported native application or package | Qualify runtime and companion discovery before choosing installer layout |
| Windows ARM64 | Unqualified; inclusion undecided | Choose support policy and qualify dependencies/toolchains before enabling artifacts |
| macOS Apple Silicon | Packaging, installer and release lane ([macOS](#macos)); the daemon and UI ports are in progress | Qualify the native runtime, then publish the first release with the macOS build |
| macOS Intel | Unqualified; inclusion undecided | Explicitly choose support policy; an Apple Silicon build does not validate Intel |

Each new target progresses through the following gates. Passing an isolated
crate check is useful evidence, but does not establish application support.

1. **Runtime and build boundaries.** Check and test the CLI, daemon, UI, CEF
   browser host, and standalone editor on the native target, keeping the
   daemon/UI/CEF graphs isolated. Establish native IPC, process/session ownership,
   filesystem/storage, shell/PTY and display behavior. Preserve saved browser
   descriptors when embedded surfaces are unavailable, and report the actual
   browser capability. Linux X11 support in [#2](https://github.com/CarsonBurke/cagents/issues/2)
   is complementary; it is not a Windows or macOS port.
2. **Provider-free native smoke.** Run a matched executable set in an isolated
   native session. Open the UI, use settings and a hosted terminal, and exercise
   reconnect, daemon shutdown and restart without invoking a paid provider.
   Check both unavailable-browser preservation and the target's actual integrated
   browser capability. Record source identity, toolchain, architecture and
   binary identities before proposing installable artifacts.
3. **Installation and lifecycle.** Choose the native layout and explicit
   discovery of each package's matched companions, including the standalone
   editor's private set. Fixed target executable suffixes in [#5](https://github.com/CarsonBurke/cagents/issues/5)
   are only one prerequisite; app-bundle/libexec lookup and native process
   ownership still require qualification. Verify install, launch, PATH/launcher
   integration, data permissions, upgrade across daemon versions, and uninstall
   in a clean native VM. Never select a different installation to compensate
   for a missing matched companion.
4. **Metadata, signing and publication.** Define target-specific application
   identity and version metadata, then qualify Windows signing or macOS signing,
   notarization and stapling as appropriate. Keep credentials outside source and
   build artifacts. Publish checksummed artifacts only after the native VM smoke
   also verifies upgrade and uninstall. Unsupported architectures remain absent
   from artifact selection; a filename or packaging skeleton is not a port.

For each enabled target, maintain repeatable native validation for pull requests
and exact-tag release builds. Select the architecture policy, native execution
infrastructure and signing ownership explicitly before adding a lane. The Linux
release builder's glibc baseline, artifact names and current updater/install
contract remain Linux-specific until a qualified target has its own contract.

## Publishing

A release promotes something main has already made:

```bash
mise run release -- ship
```

It takes the newest commit of main whose tests passed and whose files for Linux,
Apple Silicon and updates GitHub Actions has built and checked. It says how many
commits that is behind main and which it leaves out, shows what people will
read, and asks for the version once. Then it tags the commit, waits while the
[Release workflow](#signing-in-github-actions) signs those files and leaves a
draft, and publishes the draft as a [nightly](#nightlies). The [canaries](#canaries), a fresh Linux and a fresh Mac machine, start
with the tag: they set the release before to work meanwhile, and update to this
one from GitHub once it is published. When both did, it offers the nightly to
those who get nightlies and starts the next version on main. Each step says how long it took.

- `--dry-run` shows what it would release and changes nothing. `--commit SHA`
  names the commit, and `--yes` asks nothing.
- Interrupted or refused, run the same command again: it reads on GitHub where
  the release stands and goes on from there, on any computer. A failed job of
  the workflow is run again once by itself.
- If a canary could not update, it gives the version up, as
  [below](#canaries), and says where the logs are. Canaries that never got a
  machine or broke off say nothing about the release: `ship` starts them once
  more by itself, and again each time you run it.
- From a checkout whose release tooling isn't main's, it goes on in a worktree of
  main that it keeps in `.worktrees/ship`.

Main never waits for a release: a commit is named by its SHA, and landing goes
on. The rehearsal of the draft (`rehearse --from-draft`) is no part of it, since
the canaries take the same update from GitHub; run it by hand to look into
something.

The other commands do the same steps one by one, sign with a key of your own, or
release from a maintenance branch.

For the local signing path, fw16 prebuilds and smoke-tests main's newest
compiled commit in the background
([Prebuilding release bundles](development.md#prebuilding-release-bundles)).
Main always declares the next version: once a nightly's canaries passed, `ship`
opens and lands the pull request that starts the next patch version. A release
goes out in four steps, each through `mise run release` (`scripts/release
--help`). From 0.2.5 on, GitHub Actions builds and signs it instead, and
publishing it takes a rehearsal of its draft; see
[Signing in GitHub Actions](#signing-in-github-actions).

Changes land on `main` before they are compiled or tried, so a release is where
they are held to it. Cut one only from a commit whose lanes are all green, after
using the assembled app at that commit as a person would and finding no regression
since the last release.

Before tagging, land the release's summary for the website's
[release notes](https://cagents.carsonburke.com/releases/) by adding it to
`website/releases.json` on main: the tag, the expected date, a one-sentence
headline, up to five New and up to four Fixed items, and any Install notes (new
packages or platforms). Write each item as one short sentence about what a
person can now do or what no longer goes wrong; leave out internal, test and
release-tooling changes. The tagged commit's summary also leads the notes
installed apps show (see [Release notes](#release-notes)). The site shows a
summary only once its release, or a newer one, is offered to everybody, dated as
GitHub published the nightly, and offering it rebuilds the site from main, so
the summary appears with the release. A release without one is listed with its
date and a link to its GitHub notes.

The GitHub release body leads with the same summary, so the release page and
the site say the same thing. `scripts/release-metadata summary` renders it in
Markdown, checking it as the site does; the commit notes follow under "Every
change", then the install instructions. The release workflow's draft takes
the summary from the tagged commit, and `scripts/release publish` sets the body
again from main's `website/releases.json` as it publishes, so a summary that
lands after the tag still reaches the release; main without a summary gives
none, whatever your checkout holds. The summaries of the nightlies the release's
notes cover too follow its own, as below. Without a summary, the body starts with
the commit notes. A list the check refuses leaves the summary out of the
draft, with a warning, and stops publication until main is fixed. A published
release's body is never rewritten.

### Release notes

The notes an installed cagents shows before it updates are signed into the
release's metadata, so they are fixed before main can be consulted:
`scripts/release-metadata notes` reads the summary from the tagged commit's
own `website/releases.json`. Land the summary before tagging for it to reach
installed apps. With one, the notes lead with it, as the release body does,
and the commit notes follow under "Every change"; without one, or with a list
the check refuses (which it warns about), they are the commit notes alone.
`scripts/release cut`, `build`, the release workflow and
`scripts/build-release-linux` all write them this way, so the notes the cut
prints are the ones that are signed. The release body replaces their summaries
with main's.

The notes cover what is new to most people: everything since the newest release
that was offered to everybody when the tag was made. They pass over nightlies,
and releases that were [taken back](#taking-a-release-back): whoever did have one
reads a few changes again, but whoever did not would otherwise never hear of
them. `cut`, `build` and `ship` ask GitHub which release that is, stop when they
cannot, and write it into the message of the tag they make, as `Notes-since:
vX.Y.Z` (or `none` for a first release). A pushed tag cannot change, so all that
write the notes later agree, however many releases are offered or taken back in
between. A nightly offered to everybody after the tag was made stays in the notes.
A bundle qualified before its commit is tagged has notes since the tag before it;
the release writes them again. Tags before 0.2.22 name no release, and their
notes start at the tag before too, as they did.

The summaries of the releases they pass over follow the release's own, newest
first, each under "From vX.Y.Z", from the same `website/releases.json`. They may
fill half of the 64 KiB limit; past that, a link to the website stands for the
older ones. The website lists each release with its own summary either way.

If the tag they start at is on a maintenance branch, the commit notes start
where the two histories diverged. `feat`,
`fix` and `perf` subjects go under New, Fixed and Faster, and every other
subject under Changed, except `build`, `chore`, `ci`, `docs`, `refactor`,
`revert`, `style` and `test` commits, `ci`, `docs`, `rehearsal`, `release`,
`test` and `website` scopes, plain subjects about tests, rehearsals, the website or
starting, qualifying or abandoning a release version, and commits that change
only documentation, tests, scripts, workflows or the website. When they would
pass the 64 KiB limit, the list stops where the limit falls, so the later
sections and the oldest changes go first, and a closing line counts what is
left out and links to the commits on GitHub.

Run every release command from an up-to-date checkout of main, such as a
worktree made with
`git fetch origin main && git worktree add --detach .worktrees/release origin/main`.
Before `cut`, `build`, `prepare-macos`, `rehearse`, `publish`, `offer`, `nightly` or
`abandon` does anything, it compares this checkout's `scripts/` and
`packaging/smoke-release-artifact`, uncommitted and untracked files included,
with main on origin, and refuses if they differ: older tooling lacks main's
later refusals, and a tag it pushes cannot be moved or reused. Main moves
between steps, so refresh the worktree before each one
(`git fetch origin main && git -C .worktrees/release checkout --detach origin/main`);
the refusal prints these, then the worktree's `scripts/release` with your
arguments. Maintenance releases run from main's checkout too, since tags
belong to the repository. Only `bump` and `feed` run with any tooling, `ship`
fetches main's by itself, and pushing a tag any other way skips these checks.

1. `mise run release -- cut --key KEY` picks the newest bundle of main whose
   tests passed in main's sentinel. It shows how many commits that bundle is
   behind main and offers to wait for a prebuild of the tip instead; `--wait`
   waits without asking, building the tip at normal priority while its tests
   run beside it. A failed or unavailable test verdict ends that wait.
   `--commit SHA` picks a particular bundle. It first refuses a commit whose
   `src/update/source.rs` no longer qualifies the daemon protocol of every
   earlier published release as a live-update source, as publication would,
   naming each release and protocol: keep them in `RELEASED_SOURCES` on
   main, then cut a commit that has them. With `--wait` it checks main's
   tip before waiting for its prebuild. It then:
   - copies the bundle to `~/.local/state/cagents-release/VERSION`, where
     VERSION is the one the commit declares;
   - checks every file against the size and digest recorded when it was built
     and smoke-tested;
   - writes the release notes an installed cagents shows before it updates
     (see [Release notes](#release-notes)). Pass `--notes FILE` to supply
     your own notes (at most 64 KiB);
   - tags the commit `vVERSION` locally, naming the release its notes start
     after;
   - signs the metadata with KEY (or `CAGENTS_RELEASE_SIGNING_KEY`); touch the
     security key when it asks. Without a key, it prints the signing command
     (see [Signing](#signing)).

   To check a Linux and macOS cut before creating a tag, run
   `mise run release -- cut --dry-run --commit SHA --macos-host macbook`.
   This requires the same passing Linux bundle and verifies the assembled
   metadata. The temporary bundle is removed afterward.

2. `mise run release -- rehearse VERSION` rehearses installed cagents updating
   from the latest release to the signed cut, on the build host,
   the way a person updates in the app. It uses the released commit's
   `scripts/rehearse-update`
   ([Rehearsing an update](development.md#rehearsing-an-update)):
   - a private user with its own headless desktop installs the published
     release;
   - it opens three windows, one holding nothing, and seeds chats, agents, a
     channel and terminals with a long-lived child;
   - it also seeds a chat whose provider has already stopped when the
     **published source tag** lists `ended-provider` in
     `scripts/release-rehearsal-capabilities.txt`. That capability requires
     both the stopped-provider lifecycle fix (#4832) and the checkpoint
     verification fix (#3860). Before declaring the capability, verify
     that the source reports the chat as exited or omits it from its live
     inventory before the update begins, including when the provider
     outlives the worker. Published 0.2.3 and 0.2.4 run the standard matrix
     without that seed;
   - when the published source tag still has the Permission reviewer's own
     command (`crates/cagents-cli/src/control/permission_review.rs`, 0.2.9
     through 0.2.12), it turns the reviewer on and has it decide a request
     with `--permission-reviewer`. After the update, the built-in automation
     must have carried the reviewer over and closed its agents. A source
     without that command skips this seed;
   - the published build's own updater finds the cut in a file feed made
     from the cut bundle, checks its signature against the release keys, and
     updates;
   - it requires every pane, chat, agent and terminal to survive, NEW to
     serve, the windows to reopen on NEW, and no reopened window to show
     "Update failed" or "Update not installed";
   - then, as after a reboot, it closes the windows, deliberately stops
     NEW's daemon and reopens the windows. The update must still read
     `Complete` with NEW serving. A note that saved panes could not
     reconnect is expected for the seeded terminal and console panes after
     this stop. The harness verifies that they survived the update before
     it stops their daemon.

   It takes about 12 minutes, plus the published release's download the
   first time. Interrupting it stops the run on the host too. The options
   it passes come from this checkout and the harness defaults to the cut
   commit. A draft can select a later harness when testing a harness fix.

   Either way the update must end `Complete` with no refusal. A reopened
   window reports anything else as "Update failed" or "Update not installed",
   even when the work survived. In the app it is the published build's worker
   that writes that status, so a worker that refuses the cut's protocol after
   a good install fails the rehearsal (#3877). With `--staged` it instead runs
   the cut's own staged `cagents daemon upgrade`, which needs no signature.

   The rehearsal's private user goes in `/var/tmp/cr/release-VERSION` on the
   host. If `/var/tmp` has a `.git` above it, such as the empty mountpoints
   a sandbox masking `.git` leaves behind, it goes in `/dev/shm/cr` instead.
   It takes about 700 MB and is removed once the rehearsal passes; the
   report in `~/.cache/cagents-release-rehearsal/passed-VERSION.txt` records
   the harness commit. An in-app pass also records the SHA-256 of the
   metadata the update read and the release it updated from.
   A later rehearsal of the version removes it as soon as it starts on the
   host, so only the latest outcome stands. If a
   `.git` appears above the root while the rehearsal runs, a failure says
   so instead of reporting it as a regression, and you rehearse again. A
   rehearsal that fails in `/var/tmp` keeps its report, records and
   screenshots there until the next rehearsal of that version replaces them.
   One that fails in `/dev/shm`, which is memory, keeps only its report and
   screenshots, in `~/.cache/cagents-release-rehearsal/failed-VERSION`.
3. `mise run release -- publish VERSION` asks you to type the version, then
   runs `scripts/publish-release --push-tag`. It checks the signature against
   the keys the tag lists, the metadata against every asset, the checksums,
   the archive layouts, the file lists and pieces, and an offline smoke install.
   Only then does it push the tag, so a refused bundle leaves nothing on origin. It uploads to a draft
   it owns, downloads and compares the served bytes, then publishes. It never
   moves tags or overwrites a published release. Authentication stays in the
   local `gh` configuration, outside the build environment. From 0.2.20 it
   refuses a bundle without the Apple Silicon build, which could never be
   offered to everybody; `cut --macos-host MAC` adds it.

   The release is a [nightly](#nightlies) then, and `latest` stays where it was:
   only those who name its version get it yet. Its number is used up. If it fails, fix
   the cause and run it again: it skips a release already published. Then
   `mise run release -- ship` has the [canaries](#canaries) update to it, offers
   it to those who get nightlies and starts the next version on main. To run them by hand instead, follow what
   `publish` printed and give `ship` the file with `--canaries FILE`.
4. `mise run release -- offer VERSION` offers it to everybody, whenever you
   decide that. It asks you to type the version (`--yes` skips that) and reads
   what the canaries showed from their workflow on GitHub, which keeps it for a
   few days. After that, or if they updated from another release than the
   newest one still offered to everybody, they run again. `--canaries FILE` takes
   it from a file.
   Then it runs `scripts/publish-release --offer`, which downloads every asset
   again and repeats the checks of publication on them, except the smoke
   install. It refuses if the canaries' result is not about this version and the
   digest GitHub gives for its metadata; if a file list or pieces are missing
   for either platform; if any asset changes while it reads them; if everybody
   was offered something newer; if main gave the version up; or if the release
   was offered before and [taken back](#taking-a-release-back). It then ends the
   prerelease, makes the release GitHub's latest and notes in its description
   that it was offered, in one request, and every installed cagents offers it
   within six hours.

   The digest is the one GitHub gives for the metadata it serves, and the
   canaries must have named the same one: they ran exactly what is offered.

   If main still declares VERSION, because `ship` did not get that far, it
   finally starts the next version. If any step fails, fix the cause and run the
   same command again: it skips an offer already made.

`ship`, or `offer` after it, starts the next version by opening the pull request
that sets main to the next patch version (`scripts/release bump`) and landing it
with `scripts/land-pr`. Run again, it lands one already open.

A cut that is never published can be replaced: `cut` again replaces the local
bundle and tag of an unpublished version once the new copy checks out, and
asks first if the earlier one is signed. A bump pull request that conflicts
with main is made again on main and landed.

To build a tag without a prebuild, as before, bump and tag it yourself, then
run `mise run release -- build VERSION`. This builds the tag on the build host
with `scripts/build-release-linux`, from the tag's own checkout, admitted
through `scripts/cargo-gate` beside other builds, and requires the commit's
passing test verdict from main's sentinel. It brings the verified bundle back
to the same place, ready for signing.

`mise run release:verify -- --version VERSION --dist DIR` runs the same checks
without publishing. Both modes repeat the offline artifact smoke against a
private snapshot of the bundle. To verify a bundle built elsewhere, prepare the
runtime image first, or supply an existing Ubuntu 24.04 amd64 runtime image
with `--smoke-rootfs DIR`. Missing dependencies, failed install/remove scripts,
hanging commands, or a failed daemon handshake stop verification. No package is
installed on the host.

### Nightlies

A nightly is a release that only those who chose so are offered: a GitHub
prerelease, titled "(nightly)". GitHub's `latest`, the installers, the website and
every other installed cagents stay with the last stable release. That the canaries
updated to a nightly says that its update works, not that its changes are any good,
so use it first on a computer of your own. Turn on **Get nightly versions** there,
under **Settings → About**, and it is offered each nightly as it would be a stable
release. That setting is not in 0.2.21 and older. They, and any computer that should
get just one nightly, take it by name:

```bash
cagents daemon upgrade --version VERSION
```

`ship` offers a nightly once its canaries passed. It names it in
`cagents-nightly.json`, the one file of the release `nightly`, a prerelease that is
never the latest and holds no version of cagents. `ship` makes that release the first
time. Never delete it, and leave GitHub's immutable releases off, or the file could
not be replaced. The file is not signed, as GitHub's `latest` isn't either: whoever
can write to the repository's releases can choose which signed release is offered,
but nobody can make a computer run one that no release key signed. While the file
is missing or can't be read, computers are offered what everybody is.

If the nightly leads builds of an older [trust generation](#trust-generations) to a
release that everybody isn't offered any more, `ship` says so, withholds the nightly
and still starts the next version.

Each nightly has its own version number, and need not ever be offered to anybody.
When one has proved itself, offer it to everybody:

```bash
mise run release -- offer VERSION
```

It becomes the stable release, with the same files under the same number. Newer
nightlies can be out by then and stay nightlies. It has to be newer than the
stable release before it. If it is the first of a
[trust generation](#trust-generations), the nightlies already out after it can't
be offered any more, but later ones can.

A nightly you don't want to offer to everybody needs nothing done about it. If it
turns out to be bad, stop offering it to those who get nightlies too:

```bash
mise run release -- withhold VERSION
```

They are offered the stable release until the next nightly. Computers that have
VERSION keep it. `ship` doesn't offer it to them again; `nightly VERSION` does.

`withhold` fails if they are offered a newer nightly that leads builds of an older
[trust generation](#trust-generations) to VERSION, and names that one: withhold it
too.

If a stable release turns out to need more time, make it a nightly again:

```bash
mise run release -- nightly VERSION
```

Everybody is offered the stable release before it instead, except those who get
nightlies, who are still offered this one. Computers that have
VERSION keep it and are offered the next stable release that is newer. This works
for the newest stable release only, from 0.2.20 on, so for two, do the newer one
first. It is refused if VERSION or the release before it leads builds of an older
[trust generation](#trust-generations) to one that is not offered to everybody
now, such as one that was taken back. You can offer it again later. A release that does harm is [taken
back](#taking-a-release-back) instead, for good.

### Canaries

The canaries, a Linux computer and a Mac, are the first to take a release from
GitHub. `ship` has the workflow `release-canary.yml` do it on two fresh machines,
once main has that workflow. It starts them with the tag, so they wait for the
release instead of it for them, and reads their result, the artifact `canaries`
with `canaries.json`. By hand, after `publish`, on each of the two:

1. On an installed copy of the newest release that is still offered to
   everybody, update to it by naming it:
   `cagents daemon upgrade --version VERSION`. `publish` prints which release to
   start from; after one was taken back, it can be newer than GitHub's latest.
   Nobody is offered it before the canaries passed.
2. Update it from there to a made-up next release, which shows that a computer
   can leave the release again: one whose own updater is broken can't be repaired
   from afar. This way on can be shown for the same commit before it is released
   instead; the step is `not run` then.

Then fill in the file that `publish` printed, and give it to `ship` or `offer`
with `--canaries FILE`:

```json
{
  "version": "0.2.20",
  "metadata_sha256": "THE DIGEST PUBLISH PRINTED",
  "canaries": [
    {"platform": "x86_64-unknown-linux-gnu", "from_version": "0.2.19", "to_this": "passed", "from_this": "not run"},
    {"platform": "aarch64-apple-darwin", "from_version": "0.2.19", "to_this": "passed", "from_this": "not run"}
  ]
}
```

`to_this` is the first step, from `from_version`, and `from_this` the second.
Both platforms must be there once, each with `to_this` passed and `from_this` passed or not run, and
nothing else may be in the file. `failed` is for an update that went wrong on a
computer that worked; one that broke off for another reason is `not run`.

A release whose canaries failed stays a nightly, and its number is used up.
Don't delete it: the computers that took it still update from it, so every later
release must be signed with a key it trusts and take over from the protocol it
speaks, as for any published release. `ship` gives such a version up by itself.
By hand, or for a tag whose workflow can't succeed, while main still declares its
version:

```bash
mise run release -- abandon VERSION --reason TEXT
```

This opens and lands the pull request that starts the next patch version, lists
the tag in `ABANDONED_TAGS` with the reason, which is public, and gives its
summary in `website/releases.json` the next version, or the website would list a
release nobody was offered. Once main has the repair, `ship` releases that
version.

If the failed release began a trust generation, the next one cannot go back to
the generation before, and is signed locally with a key that generation trusts:
see [Trust generations](#trust-generations).

### Taking a release back

This is for a release that does harm, and it is final. One that only needs more
time becomes a [nightly](#nightlies) again instead.

1. Make the last good release that leads nobody to the withdrawn one, or to any
   other that was taken back, the latest again, so that only those who get
   nightlies can still be offered it:
   `gh release edit vPREVIOUS -R CarsonBurke/cagents --latest`

   Usually that is the one before it. But if it leads builds of an older
   [trust generation](#trust-generations) to a release that was taken back, now
   or earlier, so do the good ones since that release: then go back to the last
   good release of an older generation. Newer builds are then offered nothing.
   The `version` in each `release-metadata*.json` of a release says where it leads:
   `gh release download vPREVIOUS -R CarsonBurke/cagents -p 'release-metadata*.json' -D DIR`
2. Those who get nightlies can still be offered it, so stop that too:
   `mise run release -- withhold VERSION`
   If they are offered a newer nightly that leads builds of an older trust
   generation to it, this says so: then withhold that one too.
3. Then make the withdrawn one a prerelease, or later releases could still lead
   builds of an older trust generation to it:
   `gh release edit vVERSION -R CarsonBurke/cagents --prerelease`
4. Build the website again, which links to the latest release it finds and
   notices none of these steps:
   `gh workflow run pages.yml -R CarsonBurke/cagents --ref main`
5. From 0.2.20 on, publish an [update status](#the-update-status) that names it,
   so that computers that have prepared it, or get nightlies, let go of it too.

Change nothing else about it, and never delete it: the computers that took it
update from it, as after failed canaries. Its description says that it was
offered (`<!-- offered to everybody -->`, which GitHub's page doesn't show), so
`offer` refuses it from then on, whatever the canaries' file says. Release the
next version instead.

### Rehearsing

When the target release bundles Ceditor, `release rehearse` opens the installed
editor after the upgrade. It checks that the window comes from the selected
release and that the matching daemon stays running. This includes rehearsals of
an Actions draft.

`mise run release -- feed 0.2.0 --feed DIR` adds the signed bundle to a file
feed with GitHub's layout: `DIR/download/v0.2.0/` holds every asset and,
while 0.2.0 is the newest there, `DIR/latest/download/` holds its signed
metadata. Add the previous release the same way to rehearse an update from it.
An installed build reads that feed only when it is a development build or was
built with `CAGENTS_UPDATE_REHEARSAL_KEYS`, and `CAGENTS_UPDATE_FEED` is
`file:///DIR`; see [Rehearsing an update](development.md#rehearsing-an-update).

### Abandoned tags

The `Release tags` ruleset forbids deleting or moving a `v*` tag, so a pushed
tag whose release must not be published stays where it is.
`mise run release -- abandon VERSION --reason TEXT` lets main go on with the next
patch version and adds the tag, with the reason, to `ABANDONED_TAGS` in
`scripts/release-metadata`, which keeps it from ever being offered to everybody.
Publication already reads earlier releases from GitHub, so
an abandoned tag is no one's build and no bridge. The list also takes the tag of
a prerelease that [failed its canaries](#canaries), which remains published and
an update source, but is no bridge.

## Signing

An installed build offers a release only when the release's
`release-metadata.json` (schema 2) carries a valid signature,
`release-metadata.json.sig`, made by a key listed in
`src/update/release-keys.pub`:

```sh
ssh-keygen -Y sign -f KEY -n cagents-release release-metadata.json
```

Schema 2 adds `notes` (what changed, in Markdown) and `assets`, which maps
every uploaded file name to its `size` and `sha256`. The updater reads the
archive, `SHA256SUMS` and `install.sh` digests from it; `SHA256SUMS` must
agree with them.

The updater accepts `ssh-ed25519` keys and `sk-ssh-ed25519@openssh.com`
security keys, and requires a security key's signature to record a touch.
Prefer a security key: hosted agents run as the same user and can read a key
file, but cannot touch a security key. Do not load a release key into a
long-lived `ssh-agent`, which would sign for any process of the user.

`release-metadata.json.sig` may hold several signatures, one after another
(at most four, nothing else). Builds from 0.2.4 on accept it when one is by a
key they trust.

### Trust generations

Every release must be verifiable by every build that is offered it, or that
build is stranded with no way to update. Releases therefore belong to trust
generations, numbered by `GENERATION` in `src/update/feed.rs`. A build reads
only its own generation's metadata name: `release-metadata.json` for
generation 1 (up to 0.2.3, which also accepts only one signature),
`release-metadata-2.json` for generation 2 (from 0.2.4), and so on.

A release publishes its own metadata under its generation's name. Under each
older generation's name it carries, byte for byte, the metadata of that
generation's bridge: the first release of a later generation that everybody was
offered. A build of an older generation is offered the bridge, installs it, and
from there reaches the current release. Each step is signed with a key the build
taking it already trusts. 0.2.4 begins generation 2: every later release carries
0.2.4's metadata as `release-metadata.json`. Never delete a release that began a
generation.

A release that failed its [canaries](#canaries) or was [taken
back](#taking-a-release-back) is no bridge. If no other release of a later
generation was offered, the next one is the bridge itself: it carries its own
metadata under the older name too, and builds of the older generation must
trust its signature. When 0.3.1 begins generation 3 and fails its canaries,
0.3.2 is the bridge from generation 2, whether it is of generation 3 or already
of 4. Later releases name 0.3.2, and need only a key that their own generation
trusts.

`publish-release` refuses a release that would strand anyone. For each earlier
published release, it checks that the local tag resolves to the same commit as
GitHub's tag before reading its keys and trust generation. Offline
`--verify-only` uses the earlier release tags in the checkout. Builds cut from
a maintenance branch, as 0.2.3 was, also read the new release.

- Its signature must verify with the keys of its tagged source, and with those
  of every earlier release tag of its generation.
- A release that is itself the bridge from an older generation must verify with
  the keys of every release of that one too. When that generation is 1, it must
  hold exactly one signature.
- If that generation shipped Apple Silicon builds, the bridge must carry an
  Apple Silicon build. Publication checks the published release assets.
- A generation follows the one before it, never skipping one or going back.
  Prereleases count here, since the canaries run them: a failed release uses up
  its generation as it does its number.
- The metadata it carries for older generations must be the one their bridges
  published, signed as those builds read it. For publication, it downloads them
  from GitHub and compares any `--bridge DIR` copy. `--verify-only` reads them
  from `--bridge DIR`, which holds them under their published names, and takes
  the version in each for that generation's bridge.
- Offering or taking back a release can change the bridges of one still on its
  way. A draft is then made and rehearsed again. A prerelease can't be changed
  any more, so `offer` refuses it and the next version is released instead.

`cagents upgrade VERSION` run on an older generation, for a version past its
bridge, reads the bridge's metadata and refuses it; it updates to the bridge
first. `release-metadata feed --generation G --bridge DIR` lays out a file
feed the same way, for rehearsing the two-step update.

Within a generation, every release must carry a signature by a key that
every earlier release of the generation trusts. A key added partway through a
generation is therefore only a co-signer: releases must still also be signed
by an older key. A key is a sole signer only from the start of a generation,
so the Actions key is listed from 0.2.4, the first release of generation 2.
To drop a key,
including a compromised one, begin a new generation: raise `GENERATION`, add
its name to `GENERATIONS`, and remove the key from `release-keys.pub`. Sign
that release with a key that every build of the current generation trusts,
such as the security key, then sign later releases with the remaining keys.
Builds that have not yet installed it still trust the dropped key, and its
holder can sign updates for them until they do.

Before a key leaves `release-keys.pub`, the [statement about the status
key](#the-status-key) may need a signature by another one.

### Signing in GitHub Actions

From 0.2.5 on, releases are built and signed by the Release workflow
(`.github/workflows/release.yml`) with a plain `ssh-ed25519` key that only
GitHub holds, so releasing needs no touch. The workflow leaves the signed
release as a draft, which is published only once its update has been
rehearsed, and offered to everybody only once the [canaries](#canaries) have run
it. The security key stays listed in `release-keys.pub` as the
recovery key. Local signing is required for maintenance-branch releases
because the workflow only admits commits in main's history.

1. `.github/workflows/qualify-main.yml` automatically dispatches
   `gh workflow run release.yml --ref main -f commit=SHA -f verify_macos=true`
   whenever `main`'s six-lane GitHub `Rust` workflow passes, so GitHub Actions
   qualifies Linux and Apple Silicon ahead of time and keeps the bundles for
   three days. A qualification run that has started finishes; one still queued
   is replaced only by a newer commit (an older `Rust` run leaves any waiting,
   active, or succeeded qualification of a newer commit alone). You can also
   dispatch it by hand; without `commit` it qualifies the tip. The run refuses
   a commit that is not on `main`, that the newest release tag contains, or
   whose `release.yml` differs from the one running.

   `mise run release -- cut --actions` picks the newest `main` commit with both
   a passing six-lane GitHub `Rust` verdict and qualified Actions bundles
   (preferring commits where both Linux and Apple Silicon are ready), falling
   back to fw16's newest prebuilt bundle when none is qualified on Actions yet.
   From 0.2.20, a qualification run counts only if its **files** job passed
   too; the cut names each newer commit it passes over for that, and what
   became of the job. Pass `--commit SHA` to tag a specific `main` commit
   `vVERSION` locally, even if main has moved: the cut requires the exact
   passing GitHub `Rust` verdict. From 0.2.5, the source must include the
   workflow that builds both desktop packages. The cut copies and signs
   nothing.
2. `mise run release -- publish VERSION --actions` checks the tag as the
   workflow's admission will. From 0.2.20 it also refuses a commit without a
   qualification run whose **files** job passed, however the commit was chosen:
   the tag's own run would fail at the same fault, with the tag already pushed.
   The message names the job's page and the command that starts such a run,
   which refuses the commit if `release.yml` on `main` has changed since: cut a
   newer one then;
   bundles of a run older than three days no longer count. If eligible, it
   requires the tagged commit's passing six-lane GitHub `Rust` run and records
   the `cagents/fw16-tests` commit status before pushing the tag. The
   publishing account needs write access to commit statuses. The push starts
   the workflow, and the command prints its page and what to run next. It exits
   non-zero until the release is published. If a pushed tag is missing its
   passing tests, rerun the failed Release workflow once its six-lane `Rust`
   run passes.
3. Once the workflow has left the draft, `mise run release -- rehearse
   VERSION --from-draft` rehearses the in-app update to it, as
   [Publishing](#publishing) describes. It refuses while the tag's workflow
   run is still going, or if it did not succeed, and then names the jobs that
   ended it and the `gh run rerun RUN_ID --failed` that runs those again. The
   build host downloads the draft itself, so `gh` there must be logged in with
   access to the repository's drafts (push access). It serves the draft in a
   file feed under its published names, so the published build reads the same
   metadata names, signatures and bridges it will read from GitHub. A pass
   records the SHA-256 of the draft's own metadata, which names every file's
   digest, the release it updated from, and the harness commit.

   For a rehearsal fix made after cutting the draft, append
   `--harness SHA`, using the full SHA of a commit on `origin/main`
   descended from the draft's tag. The test serves
   the signed files from the original draft and validates their source
   against its tag.
4. `mise run release -- publish VERSION --actions` again reads that record
   from the build host. It requires the tag's harness or a descendant on
   current `origin/main`, shows the harness commit, and after you type the
   version (or with `--yes`) runs `scripts/publish-release --promote SHA256`.
   It refuses if another release has become the latest since rehearsal. It
   downloads the draft, repeats every check on it except the smoke install,
   which the workflow ran, and compares what it serves under the older
   generations' names with what the bridge release publishes. It refuses unless the draft's metadata
   has the rehearsed digest and its assets are unchanged since it read
   them, then publishes the draft as a prerelease and prints what the
   canaries have to do. With no passing rehearsal of that draft it refuses and
   says to rehearse it.
5. `mise run release -- ship` has the canaries update to it and lands the next
   version's bump, and `mise run release -- offer VERSION` offers it to everybody
   once you decide that, as [Publishing](#publishing) describes.

The workflow's jobs, of which a tag runs only **admit**, **sign** and
**publish** when a qualification run on main has made its commit's complete
bundle:

- **admit** proceeds only for a tag on a commit on main whose manifests declare
  the tag's version, which is newer than every published release and not
  published itself, and whose source keeps each earlier published release a
  live-update source. `publish --actions` runs this admission before it
  pushes, so a tag that a release published after its cut invalidates is
  never pushed. It admits the tag for signing only when all of these hold:
  - the tag does not begin a trust generation, and is not the bridge from an
    older one;
  - every published release of its generation trusts the Actions key, as
    `publish-release` requires;
  - the tagged `release-keys.pub` lists exactly the repository variable
    `RELEASE_TRUSTED_KEYS`;
  - the exact tagged commit has a passing GitHub `Rust` run covering all six
    lanes (`cli`, `editor`, `ui`, `host`, `dictate`, `cef`); a lane skipped
    because nothing in it changed counts as green.

  It then looks for the complete bundle that **files** kept in a manual run on
  main of exactly this commit. Of that it takes only the metadata, which lists
  every file's size and digest, and gives it the notes of
  [this release](#release-notes). Without such a bundle, or if anything about this step fails, the jobs
  below make one in the tag's own run. If **publish** can't use the bundle that
  was found, delete the qualification run's `qualified-release-N` artifact and
  rerun all jobs of the tag's run, which then make their own.

  The release is cut, signed and published locally for 0.2.4, for any change
  of trusted keys or generation, and when no Actions key is configured.
- **build** has no signing secrets. It uses the qualified bundle of a manual
  Release run on this repository's `main` branch that built the exact tagged
  commit and whose "Qualify the Linux bundle" job succeeded, whatever became of
  its Apple Silicon job or the run as a whole. A run named "Qualify SHA" built
  that commit, and one named "Release" built the commit it ran at. It reads the
  jobs of each attempt, newest
  first, to find the attempt that ran that job. A rerun attempt lists the jobs
  it did not rerun under its own number with their original start and end, so
  a success belongs to the earliest of the consecutive attempts listing it
  with the same times.
  Rerunning only a cancelled or failed Apple Silicon job therefore keeps the
  Linux bundle of the attempt that built it. It considers the five newest
  such runs, reading at most ten attempts' jobs between them, and takes the
  newest qualification. It selects that attempt's unexpired artifact by ID,
  checks all Linux assets and checksums, including both AppImage names, and
  writes the notes of [this release](#release-notes). When the prepared artifact is
  missing or fails verification, it builds, packages and smoke-tests the
  admitted commit with `scripts/build-release-linux`. A cold build and smoke
  took 96 minutes in a workflow rehearsal. Prepare Linux before pushing the
  tag to move that time off the signing path.
  [November 24 rehearsal](https://github.com/CarsonBurke/cagents/actions/runs/45322015183)
- **build-macos** (and **build-macos-fallback**) have no signing secrets. Like
  **build**, they first look for the unexpired `qualified-macos-*` artifact of
  the attempt that ran a successful "Qualify the Apple Silicon bundle" (or its
  fallback) job in a Release qualification run (`verify_macos=true`) from this
  repository's `main` branch that built the exact tagged commit, whatever became
  of its Linux job. They select the artifact by ID, verify its asset inventory,
  `SHA256SUMS-macos`, disk image alias and mounted disk image (code signature,
  version metadata, launcher, bundled archive and installer), and reuse it
  without rebuilding when every check passes. When no valid prepared artifact
  exists, they export the admitted commit on an Apple Silicon runner, build and
  smoke-test the archive and verify the disk image. When GitHub has no
  `macos-15` runner to give, it ends the job after about 15 minutes, and
  **build-macos-fallback** runs on `macos-26`, reusing the shards if both are
  complete, or the prepared bundle. It does not run after a step failed, but it
  does after a job hit its time limit, which looks the same as no runner. The
  whole run still ends as failed, though its release is complete; `rehearse
  --from-draft` and `publish --actions` look at the jobs. If there is no
  `macos-26` runner either, rerun the failed jobs later. The artifact contains
  the archive, installer, checksums, and both disk image names. The app bundle
  uses macOS ad hoc code signing.
- **files** has no signing secrets. It takes both artifacts by ID, and makes and
  checks the [file lists and pieces](#file-lists-and-pieces) of both platforms.
  A manual Release run does the same with what it built, and `publish --actions`
  pushes no tag of a commit that didn't pass there, so a fault in them shows
  before a tag is pushed. With both platforms' bundles, that run also joins them
  and these files into the complete bundle a tag signs and publishes, and keeps
  it for three days. It makes them of the Linux archive alone, and keeps
  nothing, when it has no Apple Silicon one.
- **sign** signs the metadata of the complete bundle, after checking that it
  lists all of a release's files; **publish** compares the files with it.
  Otherwise it takes the three artifacts by ID and verifies them as one
  inventory before signing its metadata. The `release` environment exposes
  `RELEASE_SIGNING_KEY` to this job's signing step on `v*` tags. The step uses
  memory-backed storage and checks the result against
  `RELEASE_SIGNING_PUBLIC_KEY`. The job uploads what it signed with its
  signature in one artifact.
- **publish** downloads that signed artifact by ID, and the complete bundle from
  the run that made it, and pins the metadata digest to the signing job's
  output. Every file must have the size and digest that were signed. It installs
  and runs the Linux files offline first, except those of a complete bundle:
  its qualification did that, and mounted and checked its disk image. It checks
  the files, trust history and bridges, then creates a draft and compares what
  GitHub serves against the verified bytes. Draft verification and promotion
  require that same desktop inventory from 0.2.5 onward, with the file lists and
  pieces from 0.2.20. Earlier drafts retain their original asset contract.

Manual Release runs qualify unsigned packages. A run on `refs/heads/main`
can supply its Linux bundle—and, when run with `verify_macos=true`, its Apple
Silicon bundle—for a later release tag. Each platform's bundle counts once its
own job and, from 0.2.20, the run's **files** job succeed: when GitHub has no Mac
runner, the Linux bundle still qualifies, and rerunning the failed jobs can
qualify Apple Silicon too without rebuilding Linux.

One-time setup, by the repository owner. First make a fine-grained personal
access token at <https://github.com/settings/personal-access-tokens/new>:

- Repository access: only `CarsonBurke/cagents`.
- Expiration: one day.
- Repository permissions: Environments and Variables, read and write.

Then run:

```sh
repo=CarsonBurke/cagents
# The environment that holds the key, usable only from release tags.
gh api -X PUT repos/$repo/environments/release --input - <<< \
  '{"deployment_branch_policy":{"protected_branches":false,"custom_branch_policies":true}}'
gh api -X POST repos/$repo/environments/release/deployment-branch-policies -f name='v*' -f type=tag
# Release tags cannot be moved or deleted.
gh api -X POST repos/$repo/rulesets --input - <<< \
  '{"name":"Release tags","target":"tag","enforcement":"active","conditions":{"ref_name":{"include":["refs/tags/v*"],"exclude":[]}},"rules":[{"type":"deletion"},{"type":"update"}]}'
# The token, usable only by a workflow on main.
gh api -X PUT repos/$repo/environments/release-keygen --input - <<< \
  '{"deployment_branch_policy":{"protected_branches":false,"custom_branch_policies":true}}'
gh api -X POST repos/$repo/environments/release-keygen/deployment-branch-policies -f name=main -f type=branch
gh secret set RELEASE_KEYGEN_TOKEN --env release-keygen -R $repo   # paste the token
# Make the key inside a workflow run, so nobody sees its private half.
gh workflow run release-signing-key.yml -R $repo --ref main
```

The Release signing key workflow (`scripts/release-actions keygen`) refuses
if a key exists. It stores the private key as the `release` environment's
secret. It stores the public key, and the keys releases may trust, as the
repository variables `RELEASE_SIGNING_PUBLIC_KEY` and `RELEASE_TRUSTED_KEYS`.
However it ends, it deletes `RELEASE_KEYGEN_TOKEN`. It then prints the line to
add to `release-keys.pub`. GITHUB_TOKEN cannot write secrets, hence the
temporary token; revoke it once the run is done. Merge that line before
cutting 0.2.4, which the security key signs. From 0.2.5 on, Actions signs.

The rehearsal record lives on the build host, which agents running as the
same user can write, and promotion uses your own `gh` login. It stops
`publish` from publishing a release before its update was rehearsed, or with
other bytes than were rehearsed, by mistake. What the canaries showed does the
same for the offer, of the bytes they downloaded. Like the checks above,
neither stops someone who can already publish on GitHub.

What this does not protect against: GitHub, and whoever can administer the
repository, are trusted. A holder of an admin or write token can push a tag
whose workflow is changed, change the environment's policy, or have a job
print the secret, and so sign any release. The checks above stop mistakes
and a tag off main, not a determined administrator.

To recover from a leaked Actions key:

1. Delete the secret and the variables.
2. Run the key workflow again for a new key.
3. Begin a new trust generation (above) whose `release-keys.pub` lists the
   security key and the new key, but not the leaked one. Set
   `RELEASE_TRUSTED_KEYS` to that list, then cut, sign with the security key,
   and publish it locally.

Releases after it are signed in Actions again.

The key for update statuses is another one, and [ends without a
release](#the-status-key).

A signature proves who made a release, not that it is the newest. Whoever can
publish on GitHub can point `latest` at an older signed release: installed
builds are then not offered anything newer, though never anything older than
what they run.

Development builds, and rehearsal builds compiled with
`CAGENTS_UPDATE_REHEARSAL_KEYS` (extra public key lines), read releases from
`CAGENTS_UPDATE_FEED` instead of GitHub: an `https://` URL or `file:///`
directory with the same layout (`latest/download/…` and `download/vVERSION/…`).
Published builds ignore that variable.

### The update status

From 0.2.20 on, installed builds also ask which versions were taken back. They read it
from one address that never moves: the asset `cagents-update-status.json` of the
release `update-status`, a prerelease that is never the latest and holds no
version of cagents. It is signed for the namespace `cagents-status`, by a release
key or by a [status key](#the-status-key).

Only GitHub's latest release decides what everybody is offered, and installers
and builds before 0.2.20 know nothing else. So a version is [taken
back](#taking-a-release-back) there first, and only then does a status name it:
`scripts/release-status` refuses to while GitHub's latest release still offers
it on every platform. The status then takes it also from computers that get
[nightlies](#nightlies), and says why. Taken back on one platform only, it stays GitHub's
latest release, and the installer and builds before 0.2.20 still get it there;
`make` says so.

On a computer that has a release key, this works without any setting on GitHub:

```bash
scripts/release-status make --withdraw 0.2.21 --reason "Chats lose their drafts" --output status.json
scripts/release-status sign status.json --key KEY --output cagents-update-status.json
scripts/release-status check cagents-update-status.json
scripts/release-status publish cagents-update-status.json
```

`make` starts from the published status, changes what you name, and prints the
result and what is different: read it before you sign, for the reason is shown
to people. `check` reads the signed file as an installed build does, and without
a file the published one. It also tries the release keys that each release since
0.2.20 trusts. `publish` checks everything again against GitHub and asks for the
status's name. If it was cut off, run it again. If this status ends a withdrawal
in a new [turn](#turns), `publish` wants the same `--restore V` as `make`, since
the published status may be newer than the one you started from.

| `make` option | What it says |
|---|---|
| `--withdraw V --reason TEXT` | V is taken back, on every platform unless `--target PLATFORM` after it names some. Can be given several times |
| `--go-back` | after `--withdraw`: computers that run V should leave it (0.2.20 doesn't act on this yet). Only a release key can say this |
| `--restore V` | V is no longer taken back |
| `--candidate V` | V, published but newer than the latest release, is offered to 0.2.20 and 0.2.21 with `early_updates = true`; `none` ends that. Later builds don't read it: they are offered [nightlies](#nightlies) |
| `--latest V` | a note of the latest release, which no build acts on; `none` drops it |
| `--new-turn` | begins a new turn, see below |

A status replaces the one before it as a whole, so `make` never drops anything
unsaid. A `--withdraw` for a version that is taken back already must cover the
same platforms and keep its `--go-back`, or come with `--restore`. A release that
everybody was offered and that is a prerelease now was taken back, so every
status has to name it, and it can't be a candidate again, unless
`release nightly` made it a [nightly](#nightlies).

Once everybody is offered a candidate, publish a status without it. Until then,
those computers would keep to it even if it is taken off `latest`
again. `make` without any option leaves it out by itself.

#### Turns

Every status has a turn, which is the time in UTC when the turn began, and a
number within it: `202612250515.2` is the second of its turn. Installed builds
ignore a status that isn't newer than the last one they read, and any status of a
later turn is newer than all of an earlier one. `make` stays in the current turn.
`--new-turn` begins the next, which only a release key can do. You need it:

- when the published status is lost, damaged, or has something in it that the
  script doesn't know. Nothing is carried on from one that no build can read, so
  name every version that is still taken back. Publish the new one within an
  hour of making it.
- when a status key was stolen. Then the thief may have written the published
  status, so `make` shows it and asks about each version in it: `--keep V` if it
  is still taken back, `--restore V` if not. `--keep all` keeps everything it says.
  The thief may also have left something out, which nothing can ask about: compare
  the new status with the summaries of earlier runs of the workflow. `--keep`
  takes over the reason and the platforms too, so check them, or state them anew
  with `--withdraw`.

A new turn ends that of the status key too, and the workflow then needs a [new
key](#the-status-key).

Never delete the release `update-status` and never make it the latest. Keep
immutable releases off for the repository, because its one asset has to be
replaced.

#### The status key

The Update status workflow (`.github/workflows/release-status.yml`) signs a
status without a release key at hand. Run it twice: the first run shows the exact
document and its SHA-256, and signs nothing. The second takes the same inputs and
that SHA-256, and signs and publishes only that document. The published status
must not have changed in between.

```sh
gh workflow run release-status.yml -R CarsonBurke/cagents --ref main -f withdraw=0.2.21 -f reason='Chats lose their drafts'
gh workflow run release-status.yml -R CarsonBurke/cagents --ref main -f withdraw=0.2.21 -f reason='Chats lose their drafts' -f sha256=SHA256
```

If the second run fails in its last step, the status is published, but some
releases don't accept it: see below about replacing a release key.

It signs with a key of its own, kept in the environment `update-status`, which
only `main` can use. No build knows that key. A release key says that it signs
the statuses of one turn, in a statement signed for the namespace
`cagents-status-key`, and the published file carries that statement beside the
status. The statements are in `packaging/update-status-keys`, one file for each
turn. The newest one counts, and nothing is built from them. While there is none,
only release keys sign.

The key is good for nothing but statuses. It can't sign a release, a bridge, a
file list or a statement about another key.

One-time setup, by the repository owner:

```sh
repo=CarsonBurke/cagents
# The environment that holds the key, usable only from main.
gh api -X PUT repos/$repo/environments/update-status --input - <<< \
  '{"deployment_branch_policy":{"protected_branches":false,"custom_branch_policies":true}}'
gh api -X POST repos/$repo/environments/update-status/deployment-branch-policies -f name=main -f type=branch
# A new token for this one run, made as for the release signing key above.
gh secret set RELEASE_KEYGEN_TOKEN --env release-keygen -R $repo   # paste the token
# Make the key inside a workflow run, so nobody sees its private half.
gh workflow run release-signing-key.yml -R $repo --ref main -f command=status-keygen
```

[Signing in GitHub Actions](#signing-in-github-actions) says how to make the
token and the environment `release-keygen`. The run refuses if there is a status
key already. It prints the public half and the command to run next where a
release key is, such as the security key:

```sh
scripts/release-status delegate 'ssh-ed25519 AAAA…' --key KEY
```

That begins a turn and writes the statement. Commit it and merge it to `main`,
and the workflow signs from then on. With a required reviewer on the environment,
every signature also waits for that person.

The workflow can't say `--go-back`, not even about a version that a published
status already says it of. Make and sign such a status by hand.

**To change the key when it hasn't leaked**, delete the secret
`UPDATE_STATUS_SIGNING_KEY`, make a new key as above, and merge its statement. The
workflow doesn't take over what the earlier key signed, so begin the new key's
turn by hand, signed with a release key:

```sh
scripts/release-status make --status-key --keep all --output status.json
```

Sign, check and publish that as above, and the workflow goes on from there. Don't
use `--new-turn` for this: it would end the new key's turn before its first use.

**If the key leaks**, whoever has it can sign statuses, and publish them if they
can also write to the repository's releases. They can take versions back,
including ones that don't exist yet, with a reason that installed builds show.
They can stop saying that a version was taken back, and offer any release that is
signed and published to 0.2.20 and 0.2.21 with `early_updates`. They can use up the
numbers of the turn. They can't make anybody run what no release key signed, ask
computers to go back, or begin a turn. To end it:

1. Close their way to GitHub first: revoke the token or account they used, and
   delete the key with
   `gh secret delete UPDATE_STATUS_SIGNING_KEY --env update-status -R CarsonBurke/cagents`.
2. On a computer with a release key, begin a new turn: `make --new-turn`, `sign`,
   `publish`, as above. From then on nothing that the stolen key signs counts on a
   computer that has read the new status. No release is needed.
3. Make another key, as in the setup, when you want the workflow back. A key that
   had a turn never gets another.

This needs a release key in somebody's hand, for GitHub Actions uses its own only
for `v*` tags: without the security key there is no way out. Computers that
haven't read the new turn, such as new ones or those that lost their
`state.json`, still believe the old file if somebody serves it to them. The next
release then has to carry the lowest turn that counts, which isn't built yet.

**When a release key is replaced**, builds that don't trust the one that signed
the statement ignore every status the status key signs, and say so only in their
log. So the new key has to sign the same statement too, before the old one goes:

1. Add the new key to `release-keys.pub`, and leave the old one in.
2. Run `scripts/release-status delegate --again --key NEW_KEY`, and merge both.
3. Run the workflow without any input but the SHA-256 of its first run. That
   publishes the same status with both signatures on the statement.
4. Only then remove the old key from `release-keys.pub`. If it goes first, the
   scripts on `main` can't read the published status any more and ask for a new
   turn.

A status signed by hand needs a signature for every build as well, up to four in
one file: `sign --key OLD --key NEW`. `check` names the releases that wouldn't
accept what is published.

## Local package builds

`scripts/package-linux.sh` builds the Linux portable archive, Debian package,
and size report:

```sh
mise run package
cat dist/cagents-"${VERSION}"-sizes.txt
```

Automation schedules use the operating system's IANA timezone database. The
Debian package depends on `tzdata`; portable Linux installations also need that
package (or the distribution's equivalent zoneinfo database). The build and
offline runtime images install it explicitly, including UTC and named regional
zones, so minimal images exercise the same schedule contract as desktops. The
runtime smoke cache uses provisioning version 6, which adds the libraries the
CEF browser host loads; its default directory changes with the version, and a
`CAGENTS_RELEASE_SMOKE_CACHE` prepared for an older version must be replaced.
