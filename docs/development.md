# Development

- [Tasks](#tasks)
- [Prerequisites](#prerequisites)
- [Feature boundaries](#feature-boundaries)
- [Development runner](#development-runner)
- [Build and test resource usage](#build-and-test-resource-usage)
- [Testing](#testing)
- [Output agents read](#output-agents-read)
- [Shared GitHub traffic](#shared-github-traffic)
- [Native evidence](#native-evidence)
- [Installer and package checks](#installer-and-package-checks)
- [Troubleshooting](#troubleshooting)
- [Standalone editor](#standalone-editor)

The README's [Run from source](../README.md#run-from-source) section is the
quick start; this page is the full reference. Repository tooling uses shell
(POSIX `sh`, plus Bash for the release and benchmark scripts), Python 3, and
Rust. Python supports build-gate orchestration, script contract tests, offline
provider fixtures, and native validation tools. Native accessibility probes
additionally use the system's Python GObject/AT-SPI bindings.

The Python build tools share `scripts/cargo_artifacts.py` for Cargo JSON and
binary executable selection. It preserves configured target/output paths,
requires one distinct runnable binary, and forwards diagnostics separately from
the selected path. Callers retain their own subprocess and sandbox handling and
check Cargo's exit status before selecting an executable. The module is shipped
beside the HOST test helper in gate installations and remote slots; isolated
Python entry points explicitly import their own companion directory.

The build gate, seeder, pruner, and development runner share
`scripts/cargo_build_layout.py` for Cargo metadata and private build layouts.
It reads legacy and per-unit layouts, including intermediates in a separate
build directory. The gate installs it beside its other helpers and sends it
with the remote agent so an idle slot can be trimmed before a checkout arrives.
An unfamiliar layout leaves build freshness and seeding to Cargo. Retention
callers still own their locks, age checks, and atomic renames.

## Tasks

[mise](https://mise.jdx.dev/) tasks are the supported way to set up, run, check,
test and package cagents. `mise tasks` lists them, and `mise run TASK --help`
shows a task's arguments. Tasks compose the scripts in `scripts/`, which keep the
build admission, process and verification logic; Cargo still resolves
dependencies and compiles. Run tasks from anywhere in the checkout.

| Task | What it does |
| --- | --- |
| `setup` | Install the pinned Zig (`mise install`) and Rust (`rust-toolchain.toml`), then run `doctor` |
| `doctor` | Report each missing prerequisite with its fix, and whether the build host answers |
| `dev` | Run the [development UI](#development-runner) (without building `cagents-browser`) |
| `dev:browser` | Run the development UI and build the embedded CEF browser host beside it |
| `check:cli`, `check:host`, `check:ui`, `check:accounts`, `check:composer`, `check:settings` | Type-check and lint one [lane](#feature-boundaries), all targets by default |
| `check:editor`, `test:editor` | Type-check and lint ceditor's binary, or test all of its targets |
| `check:macos:cli`, `check:macos:host`, `check:macos:ui` | Type-check and lint one lane for Apple Silicon macOS on the build host, without a Mac; see [macOS](#macos) |
| `check:browser-import`, `test:browser-import` | Type-check and lint, or test, the browser's profile import with its desktop keyring, without the browser |
| `check:dictate`, `test:dictate` | Type-check and lint, or test, the [dictation helper](#feature-boundaries) |
| `check:cef`, `test:cef` | Type-check and lint, or test, the [CEF browser host](browser.md) |
| `check` | `check:isolation`, then `check:cli`, `check:host` and `check:ui`, each admitted to the build host on its own |
| `check:isolation` | Check, without compiling, that each lane resolves only its own dependency graph ([feature boundaries](#feature-boundaries)) |
| `check:protocol` | The [IPC source contract](#testing) and its companion checks, against the merge base with `origin/main` or `--base REF` |
| `check:bundled` | That each bundled asset's current SHA-256, such as the cagents skill's, is the last entry of its append-only list ([`scripts/check-bundled-assets`](#testing)) |
| `test:cli`, `test:host`, `test:ui` | Test one lane, all targets by default, linting them as its check does ([feature boundaries](#feature-boundaries)) |
| `test:contracts` | Test only the focused vendored-crate contract packages, which `test:ui` also tests |
| `test` | The three lane test suites, one after another |
| `budget:ui` | Fail when opening, switching, typing or streaming takes the window's thread more work than its [budget](performance.md#the-windows-budget) |
| `test:lib` | Build one lane's library tests once and run the named ones; `--clippy` also lints them and the lane ([`scripts/test-lib`](#testing)) |
| `test:scripts` | Verify and run every script contract suite CI runs, one `GROUP`, or a CI job's `--units` |
| `fmt`, `fmt:check` | Format, or check the formatting of, the Rust files changed since `origin/main`; `-- --all` takes the whole workspace |
| `ci` | What GitHub CI runs: `fmt:check -- --all`, `check:protocol`, `check:bundled` and `test:scripts`, but not its [Rust lanes](#rust-lanes-in-ci) |
| `install` | [Install your checkout](#installing-your-checkout) |
| `package`, `package:smoke` | Build Linux packages; exercise package upgrades in a networkless root |
| `release:build`, `release:verify` | [Build a release](releasing.md#building-a-release) from a tag; verify a bundle without publishing |
| `mobile:test`, `mobile:build`, `mobile:install` | Test, build or install the [Android app](../mobile/README.md): Gradle runs on the build host through `scripts/gradle-remote`, and installing runs `adb` here |

Arguments for a task go after `--`. A lane task's arguments replace its default
target selection, so naming a target narrows the lane rather than adding to it,
and a later `--` reaches the test harness:

```sh
mise run check:host                                  # --all-targets
mise run check:host -- --bin cagentsd                # just the daemon
mise run test:host -- --lib terminal::
mise run test:ui -- --test ui_contracts -- --exact session_restore_contract::a_selected_channel_restores_its_chats_focus_and_title
mise run dev -- --debug --log-file /tmp/cagents-ui.log
mise run test:lib -- ui --profile dev-runtime --prefix app::chat_ui::
mise run test:scripts tooling
```

Always write `mise run TASK`: `mise doctor` and `mise install` are mise's own
commands. A task exits with its command's status. `check` runs
`check:isolation` first, then its three lanes at once, and `test` runs them in order, stopping at the first failure; the
aggregates `check`, `test` and `ci` take no arguments, so narrow one lane
instead. Every compiling task
goes through `scripts/cargo-gate`, so the [build host](#building-on-another-host)
and its admission apply exactly as they do to the commands below. No task
combines the `host` and `ui` features, and none is cached by mise: Cargo decides
what is stale, and a native run is never a build artifact.

The lane tasks (`check:cli`, `check:host`, `check:ui`,
`check:editor`, `check:dictate`, `check:cef`, the three `test:*` lanes, `test:dictate` and `test:cef`) run the gate through
`scripts/cargo-lane`, which holds the workspace's crates to the rule [main's
build check](#watching-main-after-merges) applies: a warning from one fails the
task. It reads Cargo's JSON messages, which the gate relays from the build host,
and prints diagnostics as Cargo renders them, with two differences. A workspace
crate's warning shows once, however many targets report it, and a closing line
counts them and names where the first ten are; when Cargo otherwise succeeded,
the task then exits 1. The vendored `[patch]` crates' warnings, over two hundred
in the UI lanes, are counted on one line and not shown;
`CAGENTS_VENDORED_WARNINGS=1` shows them. Errors show from every crate, Cargo's
own status wins, and a signal reaches the gate, which cancels its build as
before. Requesting JSON messages makes no unit stale, and Cargo replays a fresh
unit's warnings, so a check that compiles nothing still fails on a warning it
reported before. An explicit JSON `--message-format` passes through unfiltered,
as does a format Cargo would refuse; `short` stays short. The matched `cagentsd`
a HOST test build first builds shows its errors but not its warnings, which the
tests' own build reports for what it compiles; `check:host` covers the daemon's
whole build. Both the task and the sentinel judge a warning with
`scripts/cargo_warnings.py`.

A `test:*` lane task says how many tests ran, right after them and
before the closing Clippy step:

```
cargo-lane: 27 tests ran: 27 passed, 0 failed (0 ignored, 4210 filtered out)
```

It exits 1 when a test name matches nothing, or a `--test` target has no tests in
that lane, though Cargo calls both a pass, and says which name it was. Given
several names, it catches one that matched nothing only while the output lists
every test, so not under `--quiet`:
`cargo-lane: FAILED, no test ran: wrong:: matches none; …`. `test:lib` refuses
such a name before it runs anything. Quote the count when you report a test run;
a pipe such as `| tail` hides the exit status.

The development runner (`mise run dev`) and `scripts/native-evidence build`,
on the build host or in your checkout with `--remote`, run their three
builds through `scripts/cargo-lane --allow-warnings`: the same rule for
what shows, but a workspace warning, still named on the closing line, does
not fail a build that has to start the app. Without it,
each build of the UI replayed the vendored crates' warnings, about 17,000
tokens, even when it compiled only `cagents`. The policy is applied to
what Cargo reports rather than by capping the vendored crates' lints when
they compile: lints capped at compile time would leave a unit already
built replaying its old warnings until it was rebuilt, and
`CAGENTS_VENDORED_WARNINGS=1` could not show them again without rebuilding
the UI's dependencies.

The scripts remain the lower-level entry points, documented in the sections
below, for options a task does not forward, other build profiles, and callers
that cannot run mise: GitHub CI, `scripts/native-evidence` sessions, and the
build host's slots.

## Prerequisites

Development builds require Rust 1.93, Zig 0.17.1, and the native dependencies
used by the release build. On Ubuntu 22.04:

```sh
sudo apt-get update
sudo apt-get install --yes --no-install-recommends \
  build-essential clang cmake git libclang-dev libdbus-1-dev \
  libegl1-mesa-dev libfontconfig1-dev libfreetype6-dev libgbm-dev \
  libgl1-mesa-dev libssl-dev libudev-dev libwayland-dev \
  libxkbcommon-dev ninja-build pkg-config python3 xdg-utils xz-utils

# The dictation helper's microphone capture:
sudo apt-get install --yes --no-install-recommends libasound2-dev
```

The dictation helper links sherpa-onnx statically. Its build script downloads
the prebuilt library from the sherpa-onnx release the crate pins, so the first
build of `check:dictate` needs network access; set `SHERPA_ONNX_ARCHIVE_DIR` to
a directory holding that archive to build without it. Packages instead link the
libraries `scripts/sherpa-onnx-libs` fetches and checks against a pinned
SHA-256; update that pin with the `sherpa-onnx` crate, and the library list in
`packaging/THIRD-PARTY-NOTICES` with it.

Install [rustup](https://rustup.rs/); `mise run setup` below installs the Rust
toolchain `rust-toolchain.toml` pins, which rustup then selects in the checkout.

The terminal host uses Ghostty's native library, so daemon builds require Zig.
`crates/ghostty-vt-sys` builds libghostty-vt from Ghostty's signed release
tarballs, which the first build downloads; set `GHOSTTY_VT_ARCHIVE_DIR` to a
directory holding them to build offline. The tarballs and the built library are
cached under `~/.cache/cagents/ghostty-vt` (`~/Library/Caches` on macOS), keyed
by the tarballs' checksums, the Zig installation and the target, so a clean target
directory or another worktree links the cached build instead of rebuilding it.
`crates/ghostty-vt-sys/README.md` lists the build's settings, including linking a
system libghostty-vt.
Install [mise](https://mise.jdx.dev/getting-started.html), trust the checkout's
`mise.toml`, and let `setup` install the pinned Zig and Rust toolchains:

```sh
mise trust
mise run setup
```

mise reads only configuration you have trusted, and every worktree has its own
`mise.toml`. To trust the checkout and every worktree beneath it at once, run
`mise settings add trusted_config_paths "$PWD"` from its root instead of
`mise trust`. Without mise, install Zig 0.17.1 from
[ziglang.org](https://ziglang.org/download/) and put it on `PATH`.

`mise run doctor` checks the toolchains, Git and Python, and where Rust
compiles. With a remote build host, the default, it checks that the host
answers over SSH, and this computer needs no native build libraries. With
`CAGENTS_BUILD_REMOTE=local` it checks the build tools and the libraries above.
It also notes optional tools: a Wayland session for `dev`, `niri-harness` for
[parallel instances](#parallel-instances) and Bubblewrap for release builds.

Ordinary debug builds automatically use the isolated development instance;
optimized builds are production unless the Cargo `development` feature is
enabled. See [Daemon and upgrades](daemon.md#development-instance).

## Feature boundaries

The CLI, UI client, and terminal host have separate Cargo feature boundaries.
The root `cagents` package is the shared library. The `cagents-cli` package in
`crates/cagents-cli` owns command execution, output, and the `cagents` binary.
It depends on the shared command grammar and control client. The UI uses the
same grammar to interpret commands in transcripts. In a gated build, editing a CLI
handler rebuilds the CLI package without invalidating the shared library or UI.
The daemon (`crates/cagents-host/src/host`) and the `cagentsd` binary are the
`cagents-host` package in `crates/cagents-host`, which depends on the shared
library's `host` feature; inside it `crate::chat` and the like name the shared
library's modules, so the daemon's paths read as they did in the root package.
Editing the daemon recompiles only that package. The operating-system layer
under the shared library (`fs_safety`, `process`, `descriptor`, `flock`,
`secure_file`, `pinned_process` and the other filesystem and process modules
that name nothing above themselves) is the `cagents-os` package in
`crates/cagents-os`; the shared library re-exports each module, so
`crate::fs_safety` still names it everywhere, and every lane builds it with
the same `host` and `ui` features as the shared library. Both turn on its
`peer-scope` feature, which tells the person's processes from those cagents
hosts for an agent: the daemon, the browser host and its windows ask that of
whoever connects. Editing the shared library no longer recompiles that layer. The record and evidence identifiers
(`WorkspaceId`, `OperationId`, `BootId` and the rest that `model` re-exports)
are the `cagents-ids` package in `crates/cagents-ids`, beside it. The
installation on disk (its versions, moving to the next one, going back and
deleting old ones) is the `cagents-install` package in
`crates/cagents-install`, reached as `crate::install`. GitHub and
repository state that names nothing in the shared library (`github_identity`,
`github_status`, `worktree_content` and their helpers) is the
`cagents-repository` package in `crates/cagents-repository`, also re-exported
under its old paths and built with the shared library's features. The daemon's native chat
(the provider adapters in `chat::protocol`, `chat::runtime` and
`chat::native_holder`) is the `cagents-chat-host` package in
`crates/cagents-chat-host`, between the shared library and the daemon; it uses
the same re-exports, so `crate::chat::protocol` still names it. Editing a
provider adapter recompiles that package and the daemon, not the shared
library. The process a Linux window belongs to while its program is replaced (`cagents
keep-window`) is the `cagents-window-keeper` package in `crates/cagents-window-keeper`; it knows
Wayland's messages and nothing of cagents, only the CLI depends on it, and `mise run test:lib --
window-keeper` tests it alone. The terminal worker (`terminal::worker`, its reactor and service
setup) is likewise the `cagents-terminal-host` package in `crates/cagents-terminal-host`,
and the only package that resolves libghostty-vt. Preparing the next version in the
background (finding, fetching, building and verifying it) is the `cagents-stage` package in
`crates/cagents-stage`. The UI's widgets and views (sessions, sidebar, editor,
settings controls, diff and document rendering, and the rest outside `app`) are the
`cagents-ui-kit` package in `crates/cagents-ui-kit`, which depends on the shared
library's `ui` feature. The chat pane's rendering leaves, the modules of
`app::chat_ui` that name neither the application's state (`Cagents`) nor its
`Message` (Markdown, tool titles, patches, folds and hovers, the composer's
attachments, and the transcript's virtualized column, retained rows and reading
column, which are generic over the message type), are the
`cagents-ui-transcript` package in `crates/cagents-ui-transcript`, beside the
kit and on top of it. The Settings pane, form draft, and validation live in
`crates/cagents-ui-settings`. Run `mise run check:settings` or
`mise run test:lib -- ui-settings --prefix pane:: --prefix form::` for Settings-only edits. The application
routes actions to window, account, and other feature state and saves accepted
settings. Composer completion and its tests live in `cagents-ui-composer`.
Use `mise run check:composer` or `mise run test:lib -- ui-composer --prefix completion::`
to work on token matching, file and skill choices, and insertion without
checking or testing the application. The application supplies the local
commands available in each window.

The account usage probe owner lives in
`cagents-ui-accounts`. Run `mise run check:accounts` or
`mise run test:lib -- ui-accounts --prefix probe::` to work on admission,
retry, and usage observations without building a renderer. The application
runs the local or device probe and delivers the reply to its account owner.

The application (`crates/cagents-ui/src/app`
and the integrated browser) and the `cagents-ui` binary are the `cagents-ui`
package in `crates/cagents-ui`, on top of those packages. Its
`crate::settings_widgets` and the like are re-exports
of the kit's modules, and its `chat_ui::markdown` and the like of the transcript
crate's. ceditor depends on the kit alone. Editing the application recompiles
only that package. Editing the transcript, composer, or Accounts crate
rebuilds that crate and the application. Their tests build without the application.
Editing the kit rebuilds it, the transcript, composer and Settings crates,
the application and ceditor. Editing the shared library
recompiles all of them. A module moves into the transcript crate once nothing it names is the
application's: its widgets take the message type as a parameter rather than
naming `Message`, and an `impl Cagents` block that glues it to the application
stays behind in `chat_ui`. Start with the boundary that owns your change:

```sh
# Control CLI: no UI, Ghostty, SQLite, or CEF graph.
mise run check:cli -- --bin cagents

# Terminal daemon: Ghostty/PTY host, no UI or CEF graph.
mise run check:host -- --bin cagentsd

# UI client: libcosmic and embedded browser client, no Ghostty or CEF graph.
mise run check:ui -- --bin cagents-ui

# Standalone editor: separate package using the UI kit graph.
mise run check:editor

# Dictation helper: speech recognition and microphone capture, no UI graph.
mise run check:dictate

# CEF browser host: Chromium and Vulkan, no UI graph. No other lane links CEF.
mise run check:cef
```

`mise run check:isolation` checks the rule these comments state without
compiling anything: it resolves each lane's selection from `mise.toml` with
`cargo tree` and fails, naming the dependency path, when a lane resolves
another's graph, such as Ghostty in a UI lane or libcosmic or CEF in the
daemon's, or the application in ceditor or in the transcript crate's lane
(a dev-dependency back on `cagents-ui` would compile the application for the
transcript's tests). It first fetches,
without rewriting `Cargo.lock`, every package it names, for any target, that
this host has not downloaded, since builds run on the build host and Cargo's
test graph wants packages this one never builds; then it resolves offline in
seconds, though Cargo first waits for its package cache while another build on
the host holds it. `mise run check` runs it before its lanes, so a leak fails before anything compiles, and the
[main build sentinel](#watching-main-after-merges) after its lanes on every
commit it checks. Run it on its own after adding a dependency or moving code
between crates.

It also checks that the test commands of one graph share one compile of the
shared library. Cargo unifies features over the packages a command selects, so
when `cagents-host` alone turns on a feature of `libc`, `test:host` and
`test:lib -- terminal-host` compile the library, and everything between it and
`libc`, once each, and an edit to it again for each. The root package's `host`
and `ui` features therefore name what the packages above them turn on in crates
the library uses, its `test-support` feature what its own dev-dependencies do,
and `[workspace.dependencies]` every SQLite feature. `cagents-ui-kit` does the
same for the UI's commands, which share one compile of the kit too. Nothing
the root package depends on for its tests may depend on it either: a contract
that needs such a package belongs to that package. The check compares the
commands on Linux, where builds run, and its failure names the features to add.

Cargo lints and tests only the packages a command selects, so every workspace
member belongs to a `check:*` task, a `test:*` task, and a check and a test
lane that runs on `main`, on GitHub or in the main build sentinel; `tests/mise_tasks.py` fails when a member is
missing from any of them. A leaf package goes in the lane whose graph links it,
with the features it ships with: `cagents-mobile-api` in the CLI lane and
`ghostty-vt-sys` in the host lane. The browser's profile import is in the UI
lane and also has its own `check:browser-import` and `test:browser-import`.
The vendored-crate contracts, which test the UI's iced and cosmic-text, are in
the UI lane.

The dictation helper, `crates/cagents-dictate`, is a separate executable the UI
starts when someone dictates and stops when they have finished. Its `engine`
feature brings in sherpa-onnx, ONNX Runtime and audio capture; without it the
package is only the line protocol and model catalog, which the UI shares
without compiling any of that. `cagents-dictate transcribe FILE` runs a WAV
file through the same pipeline a session uses and reports its speed; with
`CAGENTS_DICTATION_INPUT=wav:/absolute/path.wav` a session hears that file in
place of the microphone. Models are downloaded on request into
`$XDG_DATA_HOME/cagents-speech-models`, shared by every instance, or into
`CAGENTS_DICTATION_MODELS`; `fixtures/dictation` has a recording to try.
The UI runs only the helper beside its own executable, so the development
runner and `scripts/native-evidence` build it with the other three; set both
variables when starting the runner to dictate from the fixture, or from an
empty model directory to see the first download. A native-evidence session
keeps models in its fixture's `data/cagents-speech-models`, empty until one is
downloaded or copied there with `env`, and dictates from
`$CAGENTS_EVIDENCE_FIXTURE/dictation-input.wav` when that file exists.

Without arguments, `check:cli`, `check:host` and `check:ui` check all targets,
tests included, and `check` runs all three. Test targets and examples turn on
their dev-dependencies' features, such as the shared library's `test-support`,
for everything in their build, so code can compile there that the executables
lack. Each of these therefore ends with the lane's `--lib --bins` alone, as they
ship, in the build slot it already has. A reviewed change
[lands without them](#landing-a-pull-request); [`main`'s runs](#rust-lanes-in-ci)
compile and test it. A lane's test task, without arguments, does the
same and runs the tests: the gate compiles `test` builds through Clippy's
driver, so one build lints every target and makes the tests, and its warnings
fail the task as the check's do. Once the tests pass, a second build checks
`--lib --bins` as they ship. `test:host` and `test:ui` add the opt-in
targets their checks add, the Codex qualification and the timing workloads,
whose tests are ignored unless asked for. Every lane's test task passes
`--no-fail-fast`, as the main test sentinel does, so one run reports every
failing test target in the lane rather than stopping at the first. Run `test:cli`, `test:host` or
`test:ui` in place of the matching check, not after it: the check would compile
everything again. A narrowed test task ends with the same second build.
On fw16, Clippy added about a fifth to a library's type checking and two fifths
to its test harness's; a separate check costs that compile again plus another
lease. Benchmarks, `test:lib` and the main build sentinel's tests build with
rustc alone, and `CAGENTS_LINT_TESTS=0` does the same for any test build.
`mise run check:host -- --lib --bins` runs only the check of what ships, which is
main's `daemon` lane.
Each task runs `scripts/cargo-gate clippy --locked` with its lane's features. `mise.toml` defines the package lists. The host and UI lanes include
`cagents-git-watch`. The daemon's Work board and ADE
Git view link that package, while native chat uses only the shared filesystem
revision probe. Run the watcher's unit tests on their own with the shared
repository API from the host lane.

```sh
scripts/cargo-lane test --locked --no-default-features -p cagents-git-watch --features cagents/host --lib
```

The UI lane includes the embedded browser client and the Wayland registry test
server its tests use, as main's build check selects it. Clippy type-checks exactly as `cargo check` does and
adds its lints; `[workspace.lints]` in the root `Cargo.toml` configures them for
every workspace crate, and a lint warning fails the task like a compiler
warning. Allow a lint there, with the reason, only when its rewrite is wrong or
worse for this code base; allow one site with `#[allow(clippy::LINT, reason =
"...")]` when only that site is the exception.

Every lane compiles the workspace's crates without warnings, tests included,
and a new warning is a regression to fix in the change that adds it. An item
that only some lanes use carries the `cfg` of exactly those lanes, such as
`#[cfg(feature = "host")]` or `#[cfg(any(feature = "host", feature = "ui"))]`,
on the module or impl block where a cluster of such items lives; a helper only
tests use is `#[cfg(test)]`, and code no lane or test uses is removed. Do not
silence a warning with `#[allow(dead_code)]` or `#[allow(unused)]`: that hides
it in the lanes where it is real. A field kept only so its `Drop` runs, such as
a lease or guard, takes a leading underscore rather than being deleted. The
[main build sentinel](#watching-main-after-merges) reports any warning these
crates print in its lanes. The UI lanes also print warnings from the vendored
dependencies under `vendor/`: Cargo shows warnings for every path dependency,
and stable Cargo has no per-dependency switch to hide them, so they are expected
and do not count.

Start an edit-and-test loop with the test you need. Clippy produces metadata
for its check units, while the test units produce linked executables. Running
Clippy first adds workspace compilation and a separate build host admission.
Under a full queue, the CLI check above took 26 s to compile and 19 minutes in
all.

Use `mise run test:lib -- shared-host --prefix update::source::` to build one
library harness and run the relevant tests. If a full lane run will follow,
`mise run test:host -- --all-targets update::source::` keeps the full host test
graph and filters which tests run. A later unfiltered run can reuse the test
artifacts in the same slot if Cargo still finds them fresh. A focused
`test:lib` run can select different dependency features, including
`test-support`, and compile a different shared-library harness.

When you check a lane yourself, check what ships too. A library built
only under `cfg(test)` can hide warnings in production code (#3006, fixed by
#3035). A narrowed lane task such as `mise run test:ui -- --lib` follows a
passing test run with Clippy on the lane's libraries and executables. Add
`--clippy` to `test:lib` for the same follow-up. It first lints the library with
its tests, all of them and not only those that ran, since main's check fails on a
warning in test code too. That took 51 s for the daemon's library when only its
tests had changed, and minutes when the shared library beneath it had. The command uses one
build slot for the tests and lint on a build host, with separate memory admission
for each compile.
The regular all-target check still covers test targets outside that focused
run. The default `check:host` checks the opt-in `qualification` targets, and
`check:ui` checks `measurements`. Ordinary test builds leave those targets out.
The CEF browser host has its own `check:cef` and `test:cef` lane.

`scripts/cargo-gate check -p cagents --features ui` checks only the shared
library. `mise run check:ui` checks the shared library, the kit and the
application.

Changes to ceditor, to the kit, or to shared UI, editor, or notification public
contracts also require the standalone editor check above. The application's
tests enable the kit's `test-support` feature for the whole of the first build
`check:ui` makes, so that build can't lint the kit as it ships; the second,
of `--lib --bins`, does. The workspace defaults select the shared library and CLI. Select the
application with `-p cagents-ui`, and run the ceditor check separately from the
CLI, host, and UI checks.

The default `full` feature selects production identity only; `ui` and `host`
select implementation graphs. Cargo features are package-wide, so combining
`ui` and `host` in one `--bins` invocation would undo that isolation. Build a
matched release as separate feature-disjoint targets:

```sh
scripts/cargo-gate build --locked --release -p cagents-cli --bin cagents
scripts/cargo-gate build --locked --release -p cagents-host --bin cagentsd
scripts/cargo-gate build --locked --release -p cagents-ui --bin cagents-ui
```

`cagents`, `cagents-ui`, and `cagentsd` are a matched set and must stay
together; running one binary from an unrelated directory is not a supported
layout.

Companion launch paths use fixed product names with the target executable suffix
and retain the selected executable's directory. A missing companion does not
select another installation from PATH or the current directory. Notification
activation retains its separate validated absolute-path lookup. This naming
rule does not qualify Windows/macOS builds or add app-bundle/libexec layouts.

## Linux display backends

The ADE shell and standalone editor explicitly enable both libcosmic's Linux
X11 and Wayland backends. The active session determines the native parent
window; an X11-only session does not require a running Wayland compositor.
For an isolated X11 launch, provide that session's `DISPLAY` and `XAUTHORITY`
and unset `WAYLAND_DISPLAY` and `WAYLAND_SOCKET` in the child environment.
Continue to use the development runner so the CLI and daemon match the UI.

Embedded browser surfaces currently require a Wayland parent and a `cagents-browser`
host executable beside `cagents-ui`. When unavailable (macOS, non-Wayland, missing
required protocols, or no browser host beside the UI), cagents preserves saved
browser descriptors and offers **Open in system browser**.
Enabling the X11 shell does not add an X11 browser renderer. Integrated X11
capability handling is tracked in [#9](https://github.com/CarsonBurke/cagents/issues/9).

The root system-backed Wayland protocol dependencies and explicit libcosmic
and portal Wayland feature forwarding are Linux target dependencies. This
separation does not make the Linux dependency graph Wayland-free: the Linux UI
supports both backends, and pinned iced/winit dependencies also select their own
platform features. It does not qualify Windows or macOS application builds;
process ownership, IPC and integrated browser portability remain separate work.

## Private daemon diagnostics

The daemon retains warning and error callsites in
`~/.local/state/cagents/diagnostics/daemon-events/cagentsd.0.jsonl`, or under
`$XDG_STATE_HOME` when set. Development builds use their own storage directory.
The log rotates through five private files of at most 2 MiB each. Records
contain the level, source location, build version and any name declared at
the callsite. A fixed warning such as a restarted conversation failing to
take over its agent is available directly when the callsite names it.
Records omit formatted messages and field values, which can contain prompts
or other private data. Look up the source location at the recorded build
version for the full diagnostic text.

The adjacent `diagnostics/cagentsd.0.jsonl` lifecycle log includes recovered
panic locations. Run `cagents diagnostics` to summarize those lifecycle records.

## Development runner

Launch the native UI with `mise run dev`, which runs `scripts/run-development`,
not a direct `cargo run`:

```sh
mise run dev                            # skips building cagents-browser
mise run dev:browser                    # also builds the embedded CEF browser host
mise run dev -- --debug --fresh-daemon  # runner options after --
```

The options below are the runner's; pass them after `--`, or run the script
directly.

| Option | Effect |
| --- | --- |
| `--browser`, `--cef` | Build the [CEF browser host](browser.md) beside the UI and render browser panes with CEF. This is what `mise run dev:browser` passes; it prepares the pinned CEF distribution on this computer, where the host loads it from. Not with hot reload. |
| `--dictation` | Build the speech recognition helper beside the UI. A launch without this option can still use a helper already built there. Hot reload does not support this option. |
| `--hot` | Experimental Linux body-only UI hot reload; requires the exact recorded cargo-hot installation and bubblewrap |
| `--debug` | Opt into local raw stderr tracing/panic output and Rust backtraces (`CAGENTS_LOCAL_DEBUG=1`, `cagents=debug,cagentsd=debug,warn`); an explicit `RUST_LOG` or `RUST_BACKTRACE` takes precedence |
| `--fresh-daemon` | Stop the existing development daemon, its sessions and background subagents after all three builds succeed, before launching |
| `--log-file PATH` | Append UI tracing and panic output to `PATH` (relative to the calling directory), including windows opened by the app. Build diagnostics stay in the terminal |
| `--daemon-log PATH` | Append the development daemon's tracing and panic output to `PATH` (relative to the calling directory), and imply `--debug`. A daemon is otherwise started with its output on `/dev/null`. It also works with `--instance`, and applies to the daemon the launch starts, so add `--fresh-daemon` to replace one that is already running |
| `--instance NAME` | Run an isolated instance in a headless niri-harness session; see [Parallel instances](#parallel-instances) |
| `--stop-instance NAME` | Stop that instance's daemon, its jobs and its harness session; keep its storage |
| `--list-instances` | List the development daemons running on this computer, with checkout, age, instance, who started them, when they stop and how to stop them; see [Finding and stopping instances](#finding-and-stopping-instances) |
| `--keep` | With `--instance`: keep the instance after the session that started it ends; see [How long an instance runs](#how-long-an-instance-runs) |
| `--ttl SECONDS` | With `--instance`: stop the instance that long after it starts |
| `--gc` | Stop instances whose starter ended longer ago than their grace period, other than kept ones, and clear old logs and caches. Fails without stopping anything or removing storage when `niri-harness list` fails |
| `--storage DAYS` | With `--gc`: explicitly discard the entire storage of inactive instances that nothing touched for `DAYS` days, including their saved sessions |
| `-- ARGS...` | Pass remaining arguments to the UI |

```sh
mise run dev -- --debug
mise run dev:browser -- --debug --fresh-daemon
mise run dev -- --debug --log-file /tmp/cagents-ui.log
```

Use `--fresh-daemon` after changing daemon, terminal-host, IPC/protocol, or
process-lifecycle code, so the UI cannot reconnect to an older development
daemon. It compiles a feature-matched control CLI, pins and validates the
isolated daemon through a Linux pidfd, signals it without depending on the
old wire protocol, and waits up to 30 seconds for that process to exit before
the replacement starts; if it is still stopping then, the launch fails rather
than start beside it. Selecting `--fresh-daemon` explicitly permits stopping every hosted development
terminal/chat job and its background subagents. Background work will not resume
automatically. The runner prints this impact before signaling the daemon.

How the runner works:

- It builds the three sibling executables with separate feature sets in one
  slot of the [build gate](#sharing-a-host-between-several-checkouts), then
  runs them from the target directory Cargo reports, so configured target
  directories are honored.
  UI-only compilation never builds Ghostty or CEF; daemon-only compilation never
  builds libcosmic or CEF.
- A launch with nothing to build skips the gate and starts at once, printing
  `The matched set is already built for this checkout; skipping the build.`
  See [Up-to-date launches](#up-to-date-launches).
- All development launches build the same unified `cagents-ui`, CLI, and
  daemon without `full` (that feature selects the shipped product's application
  ID, peer package and self-update, none of which a development build uses).
  Passing `--browser` / `--cef` (`mise run dev:browser`) also builds
  `cagents-browser` beside `cagents-ui`.
- It uses the `dev-runtime` profile, which keeps UI dependencies optimized for
  usable performance while the ordinary `dev` profile stays cheap for checks.
- The development instance has its own application ID, configuration, session
  database, transcripts, application lease, and
  `$XDG_RUNTIME_DIR/cagents-development/` daemon, so it runs beside an installed
  production instance.
- A development daemon stops by itself once it has had nothing to do for 30
  minutes: no connected UI or CLI, no terminal (attached or detached), no chat
  or agent work, no scheduled automation and no terminal holders or cleanup
  left. `CAGENTS_DEVELOPMENT_IDLE_TIMEOUT_SECS` changes the 30 minutes. A
  production daemon never stops this way.
- Development sessions without `--instance` share that state; do not run two at
  the same time. Use [parallel instances](#parallel-instances) instead.

### Up-to-date launches

Waiting for a build slot only to learn that nothing needs building can take
minutes on a busy host, so the runner decides first whether the matched set is
already current. After each successful build it writes a record,
`.run-development-ui` (with `-dictation` and `-cef` suffixes when requested),
beside the executables in `target/dev-runtime/`. The next launch skips the gate
only if all of these still hold:

- The lane, `rustc -vV`, the checked-out commit and the Zig toolchain match the
  record.
- The build environment matches: `RUST*`, `CARGO_*` (except `CARGO_BUILD_JOBS`
  and `CARGO_HOME`), the C toolchain and `pkg-config` variables, and every
  variable a build script asked Cargo to watch.
- The three required executables, plus the helper if requested, are the files that build produced.
- No file changed after the build started: anything in the checkout outside
  `target/`, `.git/`, `website/`, `dist/` and nested worktrees; any file in
  the executables' Cargo dependency lists; any absolute path a build script
  watches, such as the shared repository's Git index; and any Cargo
  configuration file Cargo would load for the checkout.

Otherwise the launch builds through the gate as before, and Cargo makes the
real decision. The check never runs Cargo's build, so nothing compiles outside
a slot. Launching the other lane rebuilds the UI and invalidates this lane's
record. Delete the record to force the next launch through the gate.

### Parallel instances

Several people or agents can each validate a change in the native app at once
by giving every run its own instance:

```sh
scripts/run-development --instance pr2064
niri-harness --session cagents-pr2064 observe
scripts/run-development --instance pr2064 --fresh-daemon   # rebuild and replace it
scripts/run-development --stop-instance pr2064
```

An instance name is 1–24 ASCII letters, digits or hyphens. The runner builds
the matched set as usual, then starts the UI in a headless
`niri-harness` session named
`cagents-NAME` and returns once its window maps. Drive and capture it with
`niri-harness --session cagents-NAME ...`.
It needs a niri-harness with the `start` command; `mise run doctor` warns about an older one.

| Shared by default | Per instance |
| --- | --- |
| Storage `~/.local/share/cagents-development`, config, state | `cagents-development-NAME` under each XDG root, selected by `CAGENTS_DEVELOPMENT_INSTANCE` |
| Daemon under `$XDG_RUNTIME_DIR/cagents-development/` | The harness session's private runtime directory |
| Application ID and activation on the session bus | The harness session's private D-Bus |

`CAGENTS_DEVELOPMENT_INSTANCE` only affects development builds; production
ignores it. The runner sets it for `--instance` and clears it otherwise, so an
inherited value never selects an instance. The instance's daemon gives it to
every agent and terminal it starts, so a `cagents` they run reaches that
daemon. Provider accounts and tools keep the caller's `HOME`, so an
instance's agents use the same provider sign-ins.

The runner starts the session without the caller's `WAYLAND_DISPLAY`,
`WAYLAND_SOCKET`, `NIRI_SOCKET`, `DISPLAY` and `XAUTHORITY`, and stops an
instance's daemon through `niri-harness exec`, so nothing it runs for an
instance can reach the caller's desktop. Agents should also set
`CAGENTS_DEVELOPMENT_NESTED_ONLY=1`: the runner then refuses to start a UI
without `--instance` unless it runs inside a session through
`niri-harness --session NAME exec -- scripts/run-development ...`, so a failed
nested session cannot put a UI on the user's desktop. It requires a session's
private `nh-*` runtime directory and no `DISPLAY` or `WAYLAND_SOCKET`, which is
what `niri-harness exec` provides.

An unnamed run inside a harness session has a private runtime directory but
the shared development storage. While the unnamed development daemon in your
login session serves that storage, the nested run's daemon refuses to start,
and its window says which daemon holds the storage; give the nested run an
`--instance` instead. The same holds for the production storage: a production
`cagents-ui` launched in a harness session refuses while your own cagents runs.

To fill an instance with a realistic workspace before its first launch, see
[Fixture workspaces](fixture-workspace.md#a-development-instance).

Stopping a harness session deletes its runtime directory, so stop an instance
with `--stop-instance`, which stops its daemon first. `niri-harness stop` alone
leaves that daemon running without a socket. The next launch can still open
the instance's saved workspace. To deliberately discard all inactive instance
storage, including that workspace, use `--gc --storage DAYS`.

#### Stopping instances from a cagents session

An agent in a terminal or chat that cagents hosts can stop and replace the
instances it starts: `--stop-instance NAME` and `--instance NAME --fresh-daemon`
work there as they do in your own terminal, with the session's
`CAGENTS_AGENT_AUTHORITY` left in place. The CLI's
`daemon stop-for-rebuild`, which both use, decides from the process tree:

- It stops a development daemon with a runtime directory of its own: any
  `--instance`, or the unnamed one inside a harness session or a fixture's
  private `XDG_RUNTIME_DIR`.
- It refuses the daemon that hosts the session, or one hosting a session it
  descends from, since stopping that would end them. Every process a daemon
  hosts runs below one of the daemon's own processes, so this holds for hosts
  of any version and after a daemon restart. `niri-harness` detaches an
  instance from the session that started it, so the runner records the
  runtime directories of the daemons hosting that session in
  `CAGENTS_DEVELOPMENT_HOSTED_BY` for every app it starts, and the check reads
  it from each daemon above the caller. A session in instance B, started from
  a session in instance A, can't stop A either.
- It refuses when it can't tell: no daemon above the hosted caller, or one
  whose environment it can't read.
- It refuses the unnamed development daemon in the login runtime
  (`/run/user/UID/cagents-development`), which belongs to the person at the
  computer, and every production daemon. A production CLI still refuses all
  lifecycle commands from a hosted session.

Other lifecycle commands, such as `daemon stop` and `daemon upgrade`, remain
refused in every hosted session. Stopping an instance also ends whatever else
runs in its harness session, so the runner refuses `--stop-instance` and
`--fresh-daemon` for an instance whose daemon hosts the caller, or a session it
descends from, before it asks the CLI. Like the CLI, it refuses a hosted caller
whose hosts it can't tell.

#### Finding and stopping instances

`scripts/run-development --list-instances` lists every development daemon
running on this computer, whoever started it:

```text
pr2064, pid 1118559, running 02:17:40
  checkout:   /home/me/cagents/.worktrees/pr2064
  runtime:    /run/user/1000/nh-MwPpz5r1
  started by: claude (pid 2417058), which has ended, in a cagents session
  lifetime:   stops 600 seconds after its starter ends
  stop:       scripts/run-development --stop-instance pr2064
```

The checkout is marked `(removed)` when its worktree is gone, and `executable
rebuilt since` when the daemon runs an executable that a later build replaced.
`started by` comes from a record `--instance` keeps in the session's runtime
directory: for a hosted caller, the process its cagents session runs, such as
the agent's provider; otherwise the shell that ran the runner. An instance whose
starter has ended is usually safe to stop. Daemons started another way have no
record, and no runner session to stop, so the listing names their process ID;
`kill PID` ends such a daemon and its jobs. The listing says when a daemon hosts
the session that runs it, or one that started it, or is the login session's own
development daemon, instead of offering a stop command. In a cagents session
whose hosts can't be told, it offers none. It finds development daemons by the
instance lock they hold, so it also lists those built outside a checkout's
`target/`.

#### How long an instance runs

An instance stops by itself 10 minutes after the session that started it ends:
the agent's provider process for a hosted caller, otherwise the shell that ran
the runner. The grace period is meant to leave an instance alone while its
agent moves on to its next step. A restarted provider is a new process, though,
so the instance doesn't pass to it: it still stops 10 minutes after the first
one ended. Outside a cagents session the starter is the process that ran the
runner, or the one that ran mise if a mise task did. If that is a service
manager such as `systemd --user`, because a service ran the runner or because
the starter had already ended, the instance stops 10 minutes after it started.
A tool that runs each command in a shell of its own, as an agent in a plain
terminal does, ends that shell as soon as the command returns, so its instance
stops 10 minutes later; start it with `--keep` or `--ttl` instead.
`CAGENTS_INSTANCE_GRACE_SECONDS` changes the 10 minutes for the instances a
launch starts.

- `--keep` keeps it until someone stops it, so another agent or a person can
  go on using it. Use it when you start an instance for someone else, or
  from a one-shot shell such as `ssh fw16 'scripts/run-development ...'`, whose
  shell ends at once.
- `--ttl SECONDS` stops it that long after it starts, kept or not, which suits
  a measurement or a review with a known length.

A watcher that the launch leaves detached applies this every 30 seconds, and
ends with the session however that ends. Each stop is logged, with its
reason, in `~/.local/state/cagents-development-NAME/run-development.log`. The
watcher doesn't ask the daemon to stop, as `--stop-instance` does, because the
CLI that would ask may no longer be able to tell its hosts. Instead it sends
`TERM`, the signal `daemon stop-for-rebuild` sends, to every process started
with the instance's runtime directory. Ten seconds later it sends `KILL` to
what remains, then stops the harness session and removes the runtime
directory. Jobs the daemon started in systemd scopes of their own are found
the same way, by that directory in their environment. Their scopes are not
stopped as units, so a job that cleared its environment is missed. An instance started with
`--keep` and no `--ttl` has no watcher.

The next `--instance` launch and `--gc` repair what a watcher could not:

- A harness session that ended without being stopped, such as a killed
  compositor, is cleared: what still runs in its runtime is stopped and the
  directory removed, so the name can be launched again rather than refused.
  A session that changed in the last minute may still be starting, so it is
  left alone, as `niri-harness gc` does.
- An instance whose watcher was killed is stopped once its lifetime has
  passed, measured from its start.
- `--gc` also stops instances started by older runners, which recorded no
  lifetime, once their starter has ended; it names any running instance with
  no record at all, and leaves it.

None of them stops an instance whose daemon hosts the caller, or one that a
session it descends from runs in; a hosted caller whose hosts can't be told
stops nothing. A named launch and `--gc` also sweep cagents' generated state
logs and cache files once they are 30 days old in an inactive named instance.
This leaves a month of logs for debugging and gives the cache time to be reused
between launches. The sweep preserves saved sessions, configuration, provider
transcripts, lock files, and other files. An instance counts as active while
its harness session is listed or a process for the instance is still alive.
A sweep skips storage cleanup while a launch is starting a new session.

Instances started from one checkout run that checkout's executables, so keep
them on the same build (don't rebuild under running instances). Run another
build from a second checkout.

An idle instance takes about 0.4 GiB: the UI, its daemon, a headless niri
compositor and the session's portals. Memory rarely limits how many run at
once; building them does. Each checkout compiles its own matched set through
`scripts/cargo-gate`. Once a checkout is built, its later launches skip the
gate and start in seconds; see [Up-to-date launches](#up-to-date-launches).

Without `cagents-browser` beside `cagents-ui`, the UI keeps saved browser
descriptors and opens their URLs through the system browser without building
the CEF browser host.

### Experimental hot reload

The opt-in lane uses the same application modules and startup entry in a separate
`cagents-ui-hot` binary. This matters because cargo-hot patches its selected
binary only: the normal UI's application lives in the `cagents_ui` library. Its
source watcher covers `crates/cagents-ui/src/` without maintaining another
module list: both roots include `crates/cagents-ui/src/modules.rs`. The widgets
and views in `cagents-ui-kit`, the rendering leaves in `cagents-ui-transcript`
and the shared `cagents` library are ordinary
dependencies that are never patched; an edit to them needs a restart. Normal and release defaults do not enable
`hot-reload`.

Thread-local storage for panic recovery, the inspector Markdown cache and browser
engine ownership stays in the shared library's `src/runtime_state.rs`. Concrete,
non-inlined accessors keep executable TLS relocations out of shared hot patches,
while retaining one storage identity across patches. Application types stay in
their selected root; the cache crosses only dependency-owned Markdown item types.
This uses the stable compiler without TLS model flags or bootstrap overrides.

Install the pinned external tool explicitly if you choose this lane; the runner
never installs tools. Bubblewrap and Python3 must already be available on Linux.
The runner checks Cargo's recorded installation source/version before building
or stopping the development daemon. Cargo-hot does not provide a version flag.

```sh
cargo install --locked --git https://github.com/hecrj/cargo-hot.git \
  --rev 0d57d0664bf2e1c16ba30c34bcfe78cd3eed665f cargo-hot
scripts/run-development --hot
```

The helper builds the native Linux CLI and daemon separately using locked
`dev-runtime` builds, resolves and fetches the selected UI dependency graph with
locked Cargo metadata, then stages the matched CLI/daemon beside cargo-hot's
private executable bundle. Cargo-hot builds the UI directly; an ordinary UI
preflight build would produce an unused executable. Cargo-hot always targets
the native host triple, adds a linker and saved compilation objects, and may need
a substantial first build even with the ordinary runner's warmed cache.
`CARGO_BUILD_JOBS` controls its spawned build jobs. Only one hot session can run
at a time: the upstream client/server uses localhost port 1100, and all development
sessions share state.

Every helper Cargo invocation runs with `Cargo.lock` mounted read-only in a
private bubblewrap mount namespace. This also refuses atomic replacement/unlink
of that file. The ordinary user's filesystem, device, desktop and network access
are retained; source edits remain writable. The hot tool itself runs with Cargo
offline because it does not forward `--locked`. A missing/incompatible lock or
uncached dependency fails instead of rewriting the repository lock. Resolve any
intentional dependency change through ordinary locked-development maintenance
and restart; no hash-only lock guard or automatic fallback is used.

Change view/handler **bodies** only while patching. Changes to State/Message
layout, module declarations, runtime-state storage/accessors, dependencies, startup,
features/profiles, daemon or terminal protocol
need a cold restart with the normal runner (and `--fresh-daemon` for host/shared
changes). A watched source change is not proof that it was safely patched.
`--hot --fresh-daemon` intent is consumed by the hot entry only after cargo-hot
has successfully linked and launched the actual replacement executable, after
shared argument parsing and before ordinary UI startup.
It verifies the matched sibling CLI version, stops the development jobs and
waits up to 30 seconds for the daemon process to exit. Any replacement build
failure leaves the existing daemon running. Help/invalid arguments/internal helper launches cannot
consume restart intent. Valid named/device/new-window arguments remain supported.

Qualification for this lane includes an actual view-only edit, unchanged UI PID
and retained in-memory draft, plus ordinary builds and
the real lock mount regression (`python3 tests/hot-development.py`). Source
implementation alone does not establish native hotpatch acceptance.

## Build and test resource usage

### Sharing a host between several checkouts

Rust compiles on the [build host](#building-on-another-host); this section
describes how builds share the host that compiles, whether that is
the build host itself or this one with `CAGENTS_BUILD_REMOTE=local`. When
several agents build on one host, run Cargo through the build gate rather than
a single global lock:

```sh
mise run check:ui -- --bin cagents-ui  # scripts/cargo-gate check --locked ... -p cagents-ui
mise run test:host                     # scripts/cargo-gate test --locked ... -p cagents -p cagents-chat-host -p cagents-terminal-host -p cagents-host --features cagents/host
```

On the host that compiles, `scripts/build-host` runs each build. Memory, not
CPU, is what several builds run out of: a compile of the `cagents` crate peaks
at 6 to 9 GiB. So the only wait is for memory. Three quarters of the host's
memory is set aside for builds, in shares of 4 GiB (at least two;
`CAGENTS_BUILD_SLOTS` overrides the count). A check, or anything in the CLI
lane, takes one share. A host or UI build takes two, as does an `exec` script
(`CAGENTS_BUILD_SHARES` overrides either). The lane comes from the selected
features, packages (`-p`, `--package`) and executables. A build that finds its
shares free starts at once. Waiting builds line up behind a queue lock, and
the one at its head takes shares as they free. When only one is free and the
head needs two, a build behind it that needs one may start on it, so a share
doesn't lie idle. Each build that reaches the head allows that for its first 5
minutes there (`CAGENTS_BUILD_PASS_SECONDS`), then keeps the shares it gets, so
smaller builds can't hold it off for good. Those that start early do so in no
fixed order. The shares are the lock files
`/var/tmp/cagents-cargo.lock`, `.1`, `.2`, ... (`CAGENTS_BUILD_LOCK` names
the first), and builds offloaded to the host take them too. A caller that may
not write there, such as a Codex job whose sandbox mounts `/var/tmp`
read-only, locks the existing files read-only instead: flock needs no write
access, so it still excludes every other build. It cannot create a missing
one, and says which; any build run outside the sandbox creates it.

Builds seldom reach their peaks together: on a busy fw16, with four or five
running, their anonymous memory was 21 GiB of the 35 set aside in the median and
30 at the 95th percentile. When peaks do coincide, the build slice's
`MemoryHigh`, below, throttles them. There is no room for more shares all the
same: with the page cache of their outputs, builds nearly fill the slice.

The main sentinel's check of a commit takes its place in the ordinary queue at
once, since nothing else compiles what it does. It tries bisection and tests at
idle CPU priority first, with private Cargo jobs and opportunistic memory
admission. On a busy host, these attempts can exit 124 and resume later. After
two such deferrals, the work joins the ordinary queue and uses the build slice's
CPU weight and shared jobserver while holding shares. Tests resume a pass with completed lanes on
its exact revision, including lanes that reported a code failure.
I/O priority hints apply only on schedulers that honor them. Tests that
have released their shares keep reduced CPU priority. Native Before builds
use ordinary queue admission and get at most three attempts per revision.
A release requesting `--require-tests SHA` uses normal admission and
scheduling for its exact commit.

A build with nothing to compile does not wait in that queue. When its shares
are not free at once, a `build`, `check`, `clippy`, `--no-run` or the build
phase of `test`, `bench` or `run` first runs as a probe: Cargo with one job,
its output held back, under a compiler wrapper (`scripts/cargo-gate-rustc-guard`)
that passes the compiler's queries and ends the probe at the first compile.
If Cargo finds everything fresh, or fails, the probe was the build: its output
is shown and no shares are taken. Otherwise it is discarded and the build waits
for its shares as before, so every compile still runs within them. At most
four probes run at once, each holding one of the slots
`/var/tmp/cagents-cargo.lock.probe.0` to `.3`; with none free, a build queues
without one. A probe runs in the build slice described below, so the cap on
builds' memory covers it too, and is ended, its build queued, if its
processes outgrow 1 GiB (as a build script rerunning without a compile
might), after 60 seconds, or at the admission deadline. Cargo alone needs
about 180 MiB to find this workspace fresh. Doctests and `doc`, whose rustdoc
no compiler wrapper sees, are not probed, nor is an `exec` on the host that
compiles, which holds its shares throughout; each Cargo command of an `exec`
offloaded from elsewhere is admitted, and probed, on its own.
`CAGENTS_BUILD_PROBE=0` turns probing off.

Once admitted, a build runs in its own systemd scope in
`background-cagents.slice`, inside the user manager's `background.slice`.
systemd gives that a `CPUWeight` of 30, below the 100 of `app.slice`, where
agent sessions, the desktop's applications and tests run, so builds yield the
CPU to them. The build slice's `MemoryHigh` is the three quarters of memory
set aside for builds, so the kernel throttles builds as a whole before they
push everything else into swap. Builds' outputs fill the page cache, which
counts toward that cap, and reclaim at the cap swaps builds' own memory out
as well as dropping cache: on fw16 it pushed swap up by as much as 10 GiB,
past zram onto disk, with 12.5 to 17 GiB still available. So while builds
run, one `scripts/build-host` at a time checks the slice each second and,
once it is within 2 GiB of its cap, asks the kernel to drop cache alone down
to 3 GiB below it (`memory.reclaim` with `swappiness=0`, Linux 6.13 and
later). It drops only cache the kernel counts inactive, and only when that is
enough to reach the target, so builds near the cap on their own keep the
cache they are using; tmpfs, which only swap could free, is not counted. On
a kernel that cannot, it stops asking and the cap works as before.

Every build draws from one pool of GNU make jobserver tokens, one for each
CPU, kept in a named pipe under `/run/user/UID/cagents-jobserver`. Cargo,
rustc's parallel code generation and C builds take a token for each job
beyond their first. A lone build uses every CPU, and several share them
without waiting for each other to start, so the gate sets `CARGO_BUILD_JOBS`
to the CPU count unless the caller set it. A build's Cargo and compilers do
not use the pool directly: `scripts/build-host` gives the build a pipe to
take tokens from, which it keeps stocked from the pool, and another to give
them back into, which it empties into the pool. While several builds want
more tokens than they have, each gets an equal share; a build alone in
wanting more gets everything the others leave. When a build ends, cancelled
or killed included, every token taken for it returns to the pool. If
`build-host` itself is killed outright, another build gives back what it had
taken, from the record each keeps under `builds/`. The sweep also replenishes
a persistent shortage in the pool after checking every live record under the
join lock. A pool started by an older gate gets this accounting after its last
holder exits and a new build initializes the pool. No service runs the pool:
the first build to find nobody using it fills it. A build that another
`build-host` started, such as Cargo under `cargo-gate exec`, runs in that
build's scope with its tokens.

Without a systemd user manager, or with `CAGENTS_BUILD_SCOPE=0`, builds wait
for their shares the same way but run in place, each with its own Cargo jobs.

For `test`, `bench` and `run`, only the build (`--no-run`, or `build`) holds
the shares, so do not wrap the gate in another lock. Give `run` its `--bin`:
its build is `cargo build` with the same options, which builds every binary
the package has when none is named. The tests or program run after the
shares are given back, tests and benchmarks in their own scope in
`app-cagents-test.slice`, under a memory limit; see [Memory limits](#memory-limits).
Rustdoc compiles doctests while they run, so `cargo test --doc` keeps its
shares throughout, under the same memory limit; a plain `cargo test` compiles its doctests after they are
released. The development runner builds its matched set through the gate
itself, and skips the gate when the set is [already
current](#up-to-date-launches).

The first share is the plain lock file `/var/tmp/cagents-cargo.lock`, so a
command still run under `flock --close /var/tmp/cagents-cargo.lock` holds
exactly one share. Without `--close`, every process the command starts
inherits the lock, so a test's daemon that outlives it holds the share until
that daemon exits. Killing a `flock --close` frees the share even if its
command keeps running. A gated command started under a running `flock` on a
share, or inside a gated `exec`, runs without waiting again.

Admission waits are unbounded by default. To give one invocation a budget,
set `CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS` to a positive integer, for example
`CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS=120 mise run check:cli -- --bin cagents`.
The single budget includes metadata, disk reclamation and seeding, the wait for
the build host and the wait for shares. Expiry exits 124. Once admitted, the
build and its tests or program have no admission timeout.

To gate a script that runs several Cargo commands, replace
`flock /var/tmp/cagents-cargo.lock COMMAND` with
`scripts/cargo-gate exec COMMAND`. Where Rust compiles on [another
host](#building-on-another-host), each Cargo command in it goes there on its
own, unless `exec --hold` holds one slot there for all of them. Building here,
it holds two shares until the command exits, with or without `--hold`, and
gated commands inside it run within them; gating each Cargo command instead
keeps test runs out of the shares.

A build's shares are held only by `scripts/build-host`, not by what it runs,
so a daemon a build leaves behind holds none. Killing `build-host` ends its
command too. The regression contract uses private locks and owned fixture
processes only: `python3 tests/cargo_gate.py -v`.

`scripts/lock-holders [LOCK...]` shows who holds each lock under
`/var/tmp/cagents-*.lock*`, whether they or their descendants are using CPU, and who
is waiting. It notes a lock whose holders aren't a recognized build or session, and
one whose holders used no CPU during its one-second sample. Neither makes a holder a
leftover: a script can hold a lock and sleep between its own steps, and only its
owner can say. Nor does a recognized name clear one: a leftover that looks like a
build gets at most the idle note, so read the holders it lists. Process age isn't
hold time: a process can start long before it takes a lock, or after the lock was
taken if it inherited it. The kernel doesn't record when a lock was taken, but a
holder that took the lock itself is marked, and took it at most its age ago. The tool
only reads `/proc`, so ending a process stays your decision.

The feature lanes coexist in one build directory: a no-op check of one lane
stays a no-op after building the others. With a per-checkout build directory,
such as `build-dir = "/var/tmp/cargo-build{workspace-root}/target"` in
`~/.cargo/config.toml`, the cost per worktree is the first build of each lane. On a 24-thread, 60 GiB host
a cold check took 35 s for the CLI, 53 s for the host and 62 s for the UI;
the single `cagents` crate is most of each.

### Watching main after merges

No CI runs on pull requests: `main` is built and tested after changes land, by
[GitHub](#rust-lanes-in-ci) and by fw16, each doing what the other doesn't.
GitHub lints and tests the `cli`, `editor`, `ui`, `host`, `dictate` and `cef`
lanes, and says sooner whether they compile. fw16 checks
the lanes GitHub has no equal of, and builds the release
bundles and the executables native evidence uses.

| Checked on `main` | Where |
| --- | --- |
| `cli`, `editor`, `ui`, `host`, `dictate` and `cef`: all targets with the opt-in test code and engines, linted without warnings, and tested | GitHub |
| `cagents`, `ceditor`, `cagents-ui`, `cagentsd`, `cagents-dictate` and `cagents-browser`: each as a release builds it, without test code's features | GitHub |
| `daemon`, `ui` and `transcript`: libraries, and `cagentsd`, as they ship | fw16 |
| Apple Silicon, as it ships and its test code | fw16 |
| No lane resolves another's dependency graph | fw16 |

`tests/lane_manifest.py` fails when the lanes fw16 leaves to GitHub, or their
packages or features, are not what GitHub's workflow runs.

On fw16, `scripts/main-build-sentinel --repository /absolute/path/to/cagents`
fetches main at most once every two minutes. It checks the newest commit
GitHub's Rust workflow has started testing, so that both can vouch for the same
one, or main's newest commit once the oldest unchecked one is an hour old.
It gives way to no other build. A passing tip vouches for the commits merged before it: for one of them
to hide a break, a later one would have to undo it. When the tip fails after a
passing check, the sentinel bisects the first-parent commits in between for
each lane the tip fails, checking only that lane, and comments on the issue
the earliest commit at which each fails. It does not fetch again until it has
finished the bisection and posted its report. Each tip it checks
gets separate `scripts/cargo-gate clippy --locked --no-default-features`
commands. See `LANES` in `scripts/main-build-sentinel` for the package selections.

GitHub's lanes check all targets at once, and test targets turn on features
such as the shared library's `test-support` for the whole build. Code that only
those features have, or a warning in it, shows only in a build without them. So
GitHub's `Rust compile` also checks each lane's executable with `cargo check --package
PACKAGE --bin EXECUTABLE` (adding `--features engine` for `dictate` and `cef`), as a release selects it. It compiles the workspace's
code without debug assertions, as a release does, so code that needs an item
under `cfg(debug_assertions)` fails there. fw16 checks the libraries without test
targets too, but with debug assertions. The `daemon` lane therefore checks `--lib --bins` for the host packages, and
`mise run check:host -- --lib --bins` runs the same check locally. The `ui` lane
checks the shared library with that feature alone, and the `transcript` lane checks the chat pane's rendering leaves with
`-p cagents-ui-transcript --lib`. `scripts/test-lib ui-transcript --clippy`
uses that same narrow check after running the selected tests and linting them.

The sentinel also runs the
`check:macos:cli`, `check:macos:host` and `check:macos:ui` mise tasks twice.
The `macos-cli`, `macos-host` and `macos-ui` lanes pass `--lib --bins`, which
cross-checks the Apple Silicon libraries and executables as they ship. The
`macos-cli-tests`, `macos-host-tests` and `macos-ui-tests` lanes pass
`--all-targets`. Nothing here can link or run those tests, but no other lane
compiles a test target for Darwin. Only these lanes catch test code under
`cfg(target_os = "macos")` (#8729), or a test with no platform gate that uses a
test-support item gated to Linux (#8498). Test targets turn on their
dev-dependencies' features, such as the shared library's `test-support`, for
the whole invocation, so the first check is still needed: it catches a warning
in code that only those features use. All six use the same persistent worktree
cache, and a compile failure or workspace warning in any of them is reported on
the same issue. A `-tests` lane failure alone doesn't keep the commit from
counting as compiled, so the Linux test pass, native evidence builds and the
release prebuild still run. When a compile error stops both a `-tests` lane
and its shipped lane, the issue shows their shared diagnostics once and only
the shipped lane is bisected; a shipped lane that only warns doesn't hide the
`-tests` lane's own error. A Darwin lane is bisected only from a passing commit that ran it, so
a lane the sentinel adds is not bisected until a commit passes it.
After them an `isolation` lane runs the
commit's `scripts/check-lane-isolation`, which compiles nothing; it fails like a lane and is bisected like one,
but a commit that fails only it still compiled, so it is built for evidence and
tested. A commit from before the script skips it. The Cargo lanes use the ordinary shared queue
and the persistent sentinel worktree cache, without a held slot between lanes.
The sentinel neither merges nor modifies another checkout or native session.
A lane fails when it does not compile or when a workspace crate prints a
compiler or Clippy warning; it reads Cargo's JSON messages to tell the workspace's crates, the
checked commit's `[workspace] members` outside `vendor/`, from vendored ones, whose
warnings do not count. The lane tasks apply the same rule with the same code,
`scripts/cargo_warnings.py`, so the rule an author checks a branch against is
the one main is held to. Its logs hold Cargo's rendered diagnostics, and
`logs/SHA-LANE-warnings.log` the counted warnings, each once; for a lane that
compiled, the issue shows those rather than the log's tail. The failing lanes
share one budget for those tails, at most 5,000 characters each, so the body
stays under GitHub's limit when many lanes fail together; room a short tail
doesn't use goes to the longer ones.

A check whose status isn't Cargo's 0 or 101, such as the disk guard's refusal or
a kill, says nothing about the code. The same goes for an isolation check that
ends with anything but 0 or 1. The other lanes still run, and those that fail
are reported. The tick then ends, before the tests, and opens the watcher error
issue described below, which names each such lane and its status. Later ticks
keep the answers they have and check only those lanes again, or a newer commit
once there is one: what stopped them may be the commit's own scripts. A
bisection then checks the lane at a commit it had an answer for. If that one
answers, it passes over the stopped commit and tries another; its comment names those
passed over where one of them may be the first to fail. If neither answers,
as when the disk is full, it waits up to four hours, once for all of its lanes,
before it passes over any.

Once the newest checked commit compiles, the sentinel starts its release
prebuild. The watcher starts another automatic test run at least an hour
after its last reported run finished. During that hour it still checks the
newest tips, reports failures, and bisects breakages. When the window opens,
it uses the newest checked commit that GitHub's Rust run passed. If main has moved by the time a check ends,
the next tick checks the new tip before any evidence build or test lane runs.
Once a main fetch is due, a running pass likewise
yields after its current lane and saves completed results for that revision.
The next tick checks main before resuming that pass. Two hours after it could
first run a lane, the pass stops giving way: it joins the ordinary build
queue and runs its remaining lanes in one tick, and an evidence build
waits for it. Main is then checked again when the pass ends, so on a
busy host a steady run of merges can't put off a test verdict all day, and a
compile break waits at most one pass to be reported. A release that asks for
another commit's tests meanwhile also waits for the pass to end. A release can request an
exact commit's tests without waiting for the window and reuse its saved code
results. It retries lanes with infrastructure or fixture-marker refusals.

A commit's verdict covers every lane. Where GitHub's Rust run passed at exactly
that commit, its six lanes count as passed, marked `github` in the verdict. A release that asks for a commit GitHub hasn't passed
gets every lane here. Each lane runs its tests in the ordinary test profile on the
sentinel's warm build directory:
`scripts/cargo-gate test --locked --all-targets --no-fail-fast` for the CLI,
the shared library with `host` and the daemon, the shared library with `ui`
beside the application, UI kit and Settings with the browser's Wayland registry
fixture (`cagents-ui/browser-protocol-fixture`), the CEF browser host, `-p ceditor`
and the dictation helper: at least what each `mise run test:*` lane runs. The
UI lane runs eight test threads (#2058), the others one per CPU, and
a caller's `CAGENTS_TEST_*`, `RUST_TEST_*` and compiler-flag variables are
not passed on. These are the test targets a release once ran itself, now in
the test profile, with debug assertions on and workspace crates unoptimized
(Cargo.toml optimizes the few dependencies tests spend their time in); the
release smoke checks the packaged
artifacts' production identity. The UI lane runs the application, shared library, transcript, and Git watcher
test targets.
`verdicts/SHA.json` in the state directory records each lane's exit status and
time, and `logs/SHA-test-LANE.log` its output. An automatic pass keeps testing
its revision across new merges. An automatic pass pauses while main fails compilation. On failure
the sentinel keeps one issue
titled **Main test sentinel: test failure**, as for compilation, quoting each
failing test with its output and each lane's command. When a later commit
passes, it rewrites the body to list no lanes, comments and closes the issue,
keeping each step so a retry repeats none; `scripts/land-pr` reads the lanes. A lane that stops with a status other than Cargo's 101, such as
the disk guard's refusal or a kill, says nothing about the code: it keeps no
verdict, opens no issue, and the commit is tested again 30 minutes later.
The sentinel also defers a verdict when every test failure is a fixture
refusal for a `.git` above `TMPDIR`, `/tmp` or `/var/tmp` outside the repository.
The marker must have been present before the test lanes started and still be
present after the affected lane exits. The log names the marker. The sentinel
counts consecutive deferrals for the same marker paths, devices and inodes
across commits. It records the fourth such failure and names the stray marker
as a possible cause in the issue. A recorded verdict or a change in the marker
set starts a new count. Other outside-code stops preserve the count.

The sentinel also reads GitHub's own runs on `main`, which test what landed but
tell nobody when they fail. For each of the Rust, Rust compile, Script contracts,
Daily script contracts, Mobile app, Deploy website to GitHub Pages and macOS behavior
workflows whose newest finished run failed, it keeps an issue titled **Main GitHub sentinel:
WORKFLOW failed**, with a link to the run, the commits since the last run that
passed, the jobs and steps that failed, and their failed tests or errors. Under
`Likely (changed a file or test named below):` come first up to five of those
commits that changed a file the compiler names or a line with a failed test's
name, counted for each lane from the last commit that lane passed at. The issues on fw16's own checks
and tests have them too. There are none when no commit did, as when a change
elsewhere broke the test. Editing an issue notifies nobody, so an error or a
failed test that turns up while the issue is open also gets one comment, with
the commits likely to have caused it. A failure the issue has had before gets
none unless its lane has passed on a later commit since, whichever run, lane or line it is in now; nor does one in a log without a
verdict, unless it is a Python test. For
Rust and Rust compile, whose lanes end up to half an hour apart, it does so once
the first job fails, says that the run hasn't finished, and updates the issue as
more jobs fail and when the run ends. What a run says before its end clears no
lane and closes no issue. A later
run that passes closes it; a cancelled run adds only what failed in it before, a
replaced one changes nothing, and
neither does a push that a workflow doesn't run for, such as one that leaves the
website alone. It reads at the start of a tick and while a lane or a
release's tests run, at most once
in two minutes, with one conditional request that covers every workflow and one
more for a failed run's jobs and each failed job's log. While a Rust or Rust
compile run goes on, it also reads its jobs, as conditionally and as often, and
the log of each that failed once. When GitHub limits
requests, it waits as long as the answer says. What it last read is in
`github-runs.json` in the state directory. See `scripts/github_runs.py`. The
Rust workflow's issue lists each lane whose code failed, and `scripts/land-pr`
[holds landings into those](#landing-a-pull-request). A lane that wasn't tested
because it doesn't compile isn't among them, and opens no issue there: Rust
compile's names its errors. A lane stopped by
something else, such as a full disk or a step that ran out of time before any
test had failed, is named only in what the run said. It holds no landing unless
its code had failed before: a lane that failed holds them until it passes. Where
the run the issue names hasn't judged a lane, the list has the commit the lane
failed at, and a fix that landed after that commit counts. A lane whose tests
did not compile says so. One that failed only for warnings is listed as
`warnings only` and holds no landing, though the issue stays open until it
passes; warnings in the code as it ships do hold them, as `Rust compile` can't
tell those from an error without a file.

When GitHub has said nothing for four hours, the sentinel opens **Main GitHub
sentinel: no word on main**: either its runs could not be read, or no Rust run
of every lane has ended since a commit that landed that long ago, as when `main`
hasn't compiled since, the workflow is disabled or every run is cancelled. The
next answer closes it.

An error that stops the watcher itself opens a separate issue, **Main Rust
build sentinel: watcher error**. The next completed tick comments and closes it.

Once the checks are done, the sentinel bisects any check failures and reports
a test verdict still waiting to be sent. If the tip compiled, it then builds
the three executables [native evidence](#native-evidence) uses, before that
tip's tests: a test pass runs a lane per tick over hours, and Before sides
near main's tip would otherwise compile main themselves meanwhile. It gives
way to newer tips for at most two hours, counted until a build finishes, and
then builds the newest checked commit. While a
pass of another commit is running, it builds at most one tip each half hour.
It keeps the executables under `builds/` for the six newest built commits,
about 0.6 GiB each. This build joins the ordinary queue and uses the shared
jobserver. If the executables don't compile, the commit no longer counts as
compiled: it is not tested, and no new bundle is started from it. The sentinel
allows up to three build attempts for the current revision, including
retries after interruption or publication failure. Native evidence copies a
cached build when available and builds the requested commit when needed.

`scripts/main-build-sentinel --repository PATH --require-tests SHA` prints a
commit's verdict and exits 0 if its tests passed, 1 if they failed, 3 if a
lane stopped outside the code and 4 if it could not get a verdict at all. A commit without a verdict, such as a version
bump that main moved past before it was tested, is tested first, after any
running check finishes, fetching main first if fw16 does not have it yet.
When the watcher records that SHA's verdict, a waiting release can read it
while the watcher still holds the checkout for native evidence.
A failing verdict is not retested on its own: to test a commit again, such as
after a flaky failure, remove its `verdicts/SHA.json`. If that commit is the
newest one tested, the watcher tests it again on its next run.

Install **one** user timer on fw16. Each run hands itself over to the watcher
as of the newest main: it fetches main at most once every two minutes, moves
`.worktrees/main-build-sentinel-runner` to `origin/main`, and continues as the
copy there. A fix to the watcher therefore takes effect on the first run after it
merges, whatever the main checkout holds. The run leaves the worktree where it
is while another watcher runs from it. If the run can't use the worktree, it
says why and continues as the copy it was started from.

The unit starts from a second worktree, `.worktrees/main-build-sentinel-bootstrap`,
which nothing moves. A watcher on main that fails before it hands over (at import,
for example) therefore can't keep the next fix from arriving. Create the bootstrap
worktree once from the repository with
`git worktree add --detach .worktrees/main-build-sentinel-bootstrap origin/main`.
Recreate it only if the hand-over itself changes.

To run a checkout's own watcher, for example to try a change to it, set
`CAGENTS_SENTINEL_HANDED_OVER=1`.

Put this in `~/.config/systemd/user/cagents-main-sentinel.service`, replacing
`/absolute/path/to/cagents` in both places:

```ini
[Unit]
Description=Compile cagents main after merges

[Service]
Type=oneshot
ExecStart=/absolute/path/to/cagents/.worktrees/main-build-sentinel-bootstrap/scripts/main-build-sentinel --repository /absolute/path/to/cagents
TimeoutStartSec=infinity
Environment=PATH=%h/.local/share/mise/shims:%h/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin
```

The user manager's default `PATH` has no mise shims, and without them the
host and daemon lanes fail in `ghostty-vt-sys`'s build script because it can't
find Zig. Adjust the shim directory if mise keeps its data elsewhere, or set
`Environment=ZIG=` to a Zig 0.17.1 executable instead. Nor does it have
rustup's proxies, so the sentinel puts `$CARGO_HOME/bin` (by default
`~/.cargo/bin`) first on its `PATH` itself whenever rustup is there. Without
that it would check main with whatever Cargo the system installs, not the
toolchain `rust-toolchain.toml` pins, and could not build the executables
native evidence takes its Before side from, so every Before would compile.

Put this in `~/.config/systemd/user/cagents-main-sentinel.timer`:

```ini
[Unit]
Description=Watch cagents main every two minutes

[Timer]
OnBootSec=2min
OnUnitInactiveSec=2min

[Install]
WantedBy=timers.target
```

Before enabling the timer, create its checkout with
`git worktree add --detach .worktrees/main-build-sentinel origin/main` and run
`mise trust .worktrees/main-build-sentinel/mise.toml` from the repository, as well
as trusting the main checkout's `mise.toml` if needed. The noninteractive service
cannot answer a mise trust prompt.

Then run `systemctl --user daemon-reload` and
`systemctl --user enable --now cagents-main-sentinel.timer`. The user manager
must stay running, and `git fetch origin main` and `gh` must already be signed
in as the repository account. Inspect it with
`journalctl --user -u cagents-main-sentinel.service`; stop future runs with
`systemctl --user disable --now cagents-main-sentinel.timer`. Stopping the
service also cancels its current gate command; it does not stop other builds.

The detached `.worktrees/main-build-sentinel` checkout belongs to the sentinel.
A repository lock prevents simultaneous runs from changing it during a check.
Before switching commits, the watcher removes untracked build artifacts from
that checkout and preserves `target/` and ignored files. A tracked change or
an untracked file that Git cannot clean stops the checkout and names the path.
An unexpected watcher error appears in the service journal and on a dedicated
**Main Rust build sentinel: watcher error** issue. The watcher reports an
identical active error once, then comments on the issue and closes it when a
later tick completes.
State and full per-commit lane logs live in
`~/.local/state/cagents-main-sentinel` (`--state` overrides it). A failed check
creates or updates one issue titled **Main Rust build sentinel: compilation
failure**, reopens it if closed, and includes the SHA, parents, last passing SHA,
lane statuses with their warning counts, and diagnostic tails. The first passing
commit after a failure adds a recovery comment, replaces the body with the
passing SHA and closes the issue, so an open issue means main failed at the
sentinel's last report. Each commit it checks also gets the commit status
`cagents/main-build`, which says whether every lane a release ships compiles, with
the first error if not. It is written as soon as such a lane fails, so that
[`release ship`](releasing.md#waiting-for-a-commit) stops waiting for that commit. Test
lanes, isolation and warnings don't fail it. A lane that failed without an error at a
place in the code, as after a lost download, a full disk or a killed compiler, leaves the
commit without a status. A lost `success` is not written again.
Notification failures retain the completed result for retry without rebuilding;
rate limits defer attempts until the reset from `gh api rate_limit`. Other
notification attempts wait at least two minutes. A main force-push resets the
baseline to its new tip.

The offline regression uses disposable Git history and stand-ins for the gate
and GitHub: `python3 -I -B tests/main_build_sentinel.py -v`. It does not compile
Rust or change real issues. The sentinel sweeps its logs once a day, removing
files older than 30 days except evidence for pending reports, active bisections,
and the check, test, and build results referenced by the watcher, including its
last passing commits. It also removes abandoned verdict writes and legacy retry
files after 30 days.
Published verdicts record release decisions and can still report failed lanes
after their logs expire. `state.json` holds the checked cursor, issue number and
marker deferral count.

### Prebuilding release bundles

A release signs and publishes a bundle fw16 has already built and checked
([Releasing](releasing.md)). `scripts/prebuild-release`, run as the
`cagents-prebuild` user service, makes those bundles. The sentinel starts the
service, without waiting for it, before it runs a commit's tests and again at
every tick. The service bundles the newest main commit that compiled. If that
commit's tests or GitHub's Rust run of it fail, it looks for a passing
first-parent commit of the same version. It skips versions already tagged on origin, as happens between a
release and main's version bump. A request can still build an already released
version with a passing or pending verdict. Each bundle is exactly what
`scripts/build-release-linux` makes of the commit with the commit's own scripts,
including the artifact smoke checks and the metadata that lists every file's
size and digest. It is built in a `.partial` directory and renamed into
`~/.local/state/cagents-prebuilt/bundles/SHA` only once it is complete. The
store keeps three bundles (`--keep N`), plus any that a release has pinned in
the past day. It retains a passing bundle of the current version when
available and there is room for both it and a newer build. The build cache and
smoke runtime image live under `~/.cache/cagents-prebuild`. Each release builder
has a build cache of its own there, so a changed one starts afresh; the next
build removes the caches of builders that neither it nor `main` uses, and the
smoke images of earlier versions, unless something has them locked. The manual
`scripts/release build` command uses its own caches.

A background prebuild never delays the sentinel's verdicts or anyone else's
build:

- **CPU:** its build runs with `CAGENTS_BUILD_IDLE=1`, so the gate puts it in
  `cagentsidle.slice`, an idle slice beside `app.slice` and `background.slice`
  that gets CPU time only when nothing else wants it. It runs its own Cargo
  jobs and holds none of the shared jobserver's tokens.
- **Memory:** it starts only with at least 16 GiB available, no memory
  pressure, and no build waiting for build memory shares. It stops when a
  build waits for shares, or, once the gate admits it, when memory runs below
  6 GiB or comes under pressure, for two checks in a row. It tries again ten minutes later,
  resuming from its warm build directory.
- **Starvation:** fw16 is rarely idle, so yielding to every build could leave
  releases with no bundle. The prebuild counts as starved in either of two
  cases. One is when main has had commits newer than its newest bundle for
  two hours. That counts from the first such commit, so the first commit
  after a quiet night is not starved. It counts only bundles of the target's
  own history. With no such bundle, it is starved once the commit to build is
  two hours old. The other is when it has kept making way for half an hour,
  since it was first stopped or deferred, without finishing a bundle. A
  target that ends any other way, whether it was requested, released or
  failed, ends that clock.
- **A starved prebuild** builds like any other build. It queues fairly for
  its build memory shares, keeps them while others wait, and runs in the
  build slice at normal CPU weight. If it stayed on idle CPU time, a host busy
  enough to starve it would leave it holding shares while hardly running. Its
  two shares budget its memory: a release build peaks near 12 GiB, under
  those 8 GiB and the 6 GiB floor. So it starts without waiting for 16 GiB,
  and stops only below 2 GiB available or under heavy memory pressure. It
  takes no backoff: a background build that crosses into starvation while
  it runs queues again at once. Any prebuild queued at the gate ignores memory
  until admitted, since the gate's admission already guards it.
- **Timing:** `status` shows when the prebuild is starved and why. Each
  bundle records two times. `waited_seconds` runs from the first try at its
  commit to the gate's admission of the build that finished it. `seconds`
  is how long that build then took.

`prebuild-release request SHA` builds a commit next at normal priority,
interrupting a background prebuild of another commit. Requests build in the
order they were made. An already starved build can finish the same commit
without giving up its build slot. `wait SHA [--timeout S]` blocks until the
commit is bundled or fails. `status` lists bundles, the build running,
requests and failures. A failed build is tried once more an hour later, in case the host
rather than the commit failed. After that, only a request builds it again.
Both commands refuse a commit with a failing test verdict. On startup and after
publishing a failure log, the prebuild service removes full logs in `failures/`
that are older than 30 days or exceed its budget of 32 logs and 128 MiB.
It gives the most recently written logs priority. The failure record keeps
the retry state and the last 4,000 characters of output. `wait` points to that
record even after the full log expires.

The sentinel checks the store hourly and opens **Main Rust build sentinel: no
release bundles** when bundles have stopped coming: three commits' builds have
failed since the newest bundle, or `main` has had commits to bundle for two days.
Builds stopped by failing tests don't count. The two days run from when a commit
passed its tests, whatever fails later; an untested commit counts only after the
last one that failed. Commits of a version already released are left out. The
issue closes once `main`'s newest compiled commit is bundled, or a
bundle is less than two days behind it. `status` prints the same finding first,
as `problem`.

Install the service on fw16 beside the sentinel, in
`~/.config/systemd/user/cagents-prebuild.service`:

```ini
[Unit]
Description=Prebuild cagents release bundles of main

[Service]
Type=oneshot
ExecStart=/absolute/path/to/cagents/.worktrees/prebuild-release-bootstrap/scripts/prebuild-release --repository /absolute/path/to/cagents
TimeoutStartSec=infinity
```

Then run `systemctl --user daemon-reload`; it needs no timer. Like the sentinel,
`scripts/prebuild-release` keeps `.worktrees/prebuild-release-runner` at
`origin/main` and hands each run over to the copy there so merged fixes take
effect automatically (`CAGENTS_PREBUILD_HANDED_OVER=1` runs the checkout's own
copy instead). The unit starts from `.worktrees/prebuild-release-bootstrap`, which
nothing moves; create it once with
`git worktree add --detach .worktrees/prebuild-release-bootstrap origin/main`. Don't
start it from the main checkout: one older than the hand-over never updates
itself. The service also owns the detached `.worktrees/.prebuild`
checkout. Its offline regression is `python3 -I -B tests/prebuild_release.py -v`.

### Building on another host

Rust compiles on the build host named by `CAGENTS_BUILD_REMOTE` (default
`fw16`, reached with `ssh`), never here: `scripts/cargo-gate` sends every Cargo
command that compiles there through `scripts/cargo-offload`, without taking a
build slot here. Commands that compile nothing, such as `metadata`, `tree` or
`clean`, run here at once. Under `scripts/cargo-gate exec COMMAND`, a `cargo`
first on `PATH` leads every Cargo command in COMMAND back to the gate, so a
script of builds, such as `scripts/build-ceditor-product`, builds there too,
each command with its own admission. `scripts/cargo-gate exec --hold COMMAND`
leases one slot there first and holds it until COMMAND exits: each gated Cargo
command in it builds in that slot, one at a time, taking its memory shares
there as it builds. It is for a script that only builds or tests there, such as the
development runner's three: a launch waits for a slot once rather than three
times. Tests run in that slot too, as `test:lib --clippy`'s do before it
checks the lane there. A Cargo command run from another
checkout of the repository inside COMMAND builds in that slot as well, and so
does a nested `exec --hold`: a second slot would leave the first idle while it
waited. For another repository or remote build host the held slot cannot serve,
so the gate refuses at once and says what to do; a build sent to this host with
`CAGENTS_BUILD_REMOTE=local` needs no slot there and builds as usual. Once the hold's lease has ended, a
Cargo command leases a slot of its own. Anything slow
between its builds would keep the slot leased while it ran, so leave `--hold`
off for such a script. A Cargo
reached any other way inside COMMAND, by path, through `$CARGO`, `rustup run`
or `mise exec`, would compile here, so `exec` also sets `RUSTC_WRAPPER` to
`scripts/cargo-gate-rustc-guard`, which refuses to compile and says why;
Cargo's queries of rustc pass, and a wrapper the caller set still runs. The
same guard is the `rustc`, `rustdoc` and `clippy-driver` beside the shim's
`cargo` on `PATH`: a compiler run by name gets through only to answer what it
is asked (its version, help, or a print it makes without compiling), from the
next one on `PATH`.
Programs launched by `cargo run` inside that `exec` inherit the same shims and
guard. Their named `cargo` reenters the gate after the program's build
releases its slot; their absolute `$CARGO` cannot compile here. Outside the
guard's reach are a compiler run by its path, as `rustup run TOOLCHAIN rustc`
does, or found on a `PATH` that puts a toolchain's directory ahead of the
shims, any other driver, and a compiler run by anything the command leaves
running after the shims are removed.
On the build host itself, or with
`CAGENTS_BUILD_REMOTE=local`, commands build here through the local slots
above. With `CAGENTS_BUILD_REMOTE_LOOPBACK=1`, the build host's own commands
build in its offloaded slots instead, as another host's would: the gate runs
the same commands and copies through a local stand-in for ssh, which starts
them in the user's login shell (`CAGENTS_BUILD_REMOTE_LOOPBACK_SHELL` names
another) from a clean environment, as sshd would, and only what the caller
uses comes back. `scripts/native-evidence` builds this way. A gate without
`scripts/cargo-offload` beside it refuses to build unless
`CAGENTS_BUILD_REMOTE=local` is set.

Cargo offload and remote native evidence share local sync slots across all
worktrees for the same Linux user. Source preparation, uploads and artifact
downloads take a slot and run at CPU nice +10 and best-effort I/O priority 7.
If all slots are in use, the client prints `waiting for a local sync slot`
and blocks in the kernel. Remote compilation continues without a local slot.

| Client setting | Default | Effect |
| --- | --- | --- |
| `CAGENTS_BUILD_LOCAL_SYNC_SLOTS` | `2` | Concurrent local file phases. Set the same value for every client on the laptop. |
| `CAGENTS_BUILD_LOCAL_SYNC_LOCK` | `/var/tmp/cagents-offload-local-UID.lock` | Lock file prefix. Clients must use the same prefix to share slots. |
| `CAGENTS_BUILD_TRANSPORT_TIMEOUT_SECONDS` | `180` | Wall-clock limit for each transfer attempt. A failed connection gets one retry where the transfer can be repeated safely. |
| `CAGENTS_BUILD_REMOTE_COMMAND_TIMEOUT_SECONDS` | `7200` | Wall-clock limit for a command in its build slot, including its wait for memory shares there, and for the lease of the slot. The wait for the slot does not count. |
| `CAGENTS_BUILD_TRACE` | unset | `1` prints when each phase of an offloaded command ends (locating the checkout, the lease, comparing and sending sources, the command, taking results back), in seconds since the client started. |

A build waits for its slot as long as it takes. When its caller ends or
cancels it, it leaves the line at once, and the same checkout's next build
within 15 minutes takes its place in line again, whatever the command. So a
caller with a time limit of its own can run the command again without going to
the back. The build host also takes a waiting build out of the line when
nothing has come from its caller for three minutes, as after a power cut.
The gate of a native evidence build runs on the build host itself, and so
leaves the line only once the connection to it closes. A build that already has
its slot ends with its caller. If that is because the connection was lost, its
place in line is kept in the same way, for 15 minutes from when the build host
last heard from the caller or noticed the loss. The slot itself is free for
another build only once the lost command has ended there. A build that finishes,
fails or is cancelled keeps no place. One whose client is killed with SIGKILL
does: the build host can't tell that from a lost connection. The host may not
notice a loss while nothing passes through the connection. The checkout's next
build then takes the place once the host has heard nothing for three minutes.

A lane that [`scripts/merge-train`](#testing-ready-pull-requests-together) runs
gets in line an hour before it came, because one run tests several finished
pull requests. It passes builds that have waited less than that when it comes,
and none that has waited longer. A place it leaves is kept like any other, from
when it was first taken. The gate tells such a lane by the
train's own worktree and the lock the train holds, not by a setting. The build
`--evidence` adds starts on the build host itself and waits its ordinary turn.

SSH probes the server every 15 seconds and gives up after four unanswered
probes. The transfer deadline also covers a stuck local SSH proxy, including
`tailscale nc`. The client stops and reaps the transport tree when its
invoking process exits. Once a remote command begins, a lost connection
fails the command, with status 255, so its effects cannot be replayed: a test,
a program or an `exec` script may have done half of what it does, and only its
caller knows whether that may happen twice. `check`, `clippy`, `build` and `doc`
only compile. After a lost connection the client runs them again, up to three
times, from the same place in line, and waits for the host first if it is away.
It says so on standard error. It does not repeat a command that was killed on
the build host while the connection stayed, as for its memory, nor any with
`--fix`, in a slot that an enclosing `exec --hold` holds, after its admission
budget has run out, or once any of the command's standard output was passed on,
since a reader of Cargo's JSON messages would get them twice. Waiting for the
build host to accept a lease keeps its separate admission budget and retry
interval. Source and artifact transfers hold the slot on the build host until
they exit. A delayed channel must still prove its exact lease before it starts.
If a gate update refuses a command inside an older hold, finish that hold and
start a new one.

The host has build slots under
`~/.cache/cagents-offload/<repository>/slot-N`, each with its own checkout and
target directory. `CAGENTS_BUILD_REMOTE_SLOTS` (default 8) limits concurrent
build leases. A direct `cargo test` frees its build admission after the
`--no-run` phase when both Cargo output directories are inside the slot.
The test keeps its workspace and scratch directory through result collection.
When these tests occupy workspaces that another build could use, the queue can
add one spare workspace per build slot. It reuses idle workspaces first and
makes a new one only when there is room for another 50 GiB of build output
above the floor, after reserving 50 GiB for each workspace made in the last
12 hours.

The host keeps build output for more checkouts than build at once, because far
more take turns there than build together, and one that finds its own slot
again recompiles much less. A checkout with no slot of its own gets an empty or
new one, up to `CAGENTS_BUILD_REMOTE_WORKSPACES` (default 24) with build
output, as long as another 50 GiB fits above twice the floor after the same
reservations. Otherwise it takes over the slot leased least recently. When the
disk falls below twice the floor, a lease first empties the slot leased
least recently, while more than one and a half times
`CAGENTS_BUILD_REMOTE_SLOTS` have output, and no other is emptied until that
one's space is back, or for an hour. An emptied slot is no longer its
checkout's. The lease trims every slot nobody holds only when it finds no slot
to empty and none still being emptied, or when less than 16 GiB is free beyond
the floor.

Builds also take the host's memory shares and share its CPUs
through its jobserver. `CAGENTS_BUILD_REMOTE_JOBS` sets
a build's `CARGO_BUILD_JOBS` there. A request from the same worktree
and directory for the same build as one building now, a command that runs
nothing there, waits for that slot rather than build it again in another,
outside the queue meanwhile, and then takes its place there again: once it
ends, little is left to compile. A build copies the checkout's tracked and untracked,
non-ignored files into the selected slot and removes the slot's other files.
It prefers the worktree's own slots, with build output first and then by most
recent lease. Among slots from other worktrees it prefers the one with build
output leased least recently, then an existing empty slot, then a new slot;
while there is room for more build output, the empty and new ones come first.
When each of the worktree's own slots is busy, as with another command, the
build waits for one, outside the queue, while the time that command is
expected still to take is less than what moving costs: the host records how
long each lease held its slot (`holds.log` beside the slots) and what kind of
command it was, such as a `check` or a `test` that runs there, or a hold by
the script it runs. It compares recent leases of the waiting command's kind
that moved to another worktree's slot with those that stayed, and the holder
with recent leases of its kind that had lasted as long. It starts waiting
only when another worktree's slot is free, and otherwise keeps its place in
line. It says so, and until the record has enough of both it does not wait.
`leases.log` records each lease, whether it found the worktree's own slot,
how long it waited for it and the selected slot's distance from the
requested sources and command. The distance uses each source group's
digest and last write time (`synced-tree`) and the record of successful
commands (`built-at`). It weighs changes by expected rebuild scope, such as
whether a library or a test changed. After syncing, the build host also
uses the selected slot's distance to estimate the command's peak memory
for admission. Cargo checks freshness in the selected slot.

`queue_ms` measures elapsed milliseconds on the build host's monotonic
clock from first joining the slot queue to acquiring a slot lock. It appears
in both `leases.log` and `holds.log` for granted leases, and includes any
same-build or own-slot wait outside the queue. Trimming, source sync, memory
admission and command execution happen after this interval. The `waited`
field still records only own-slot wait in seconds. A missing `queue_ms`
value in older records means the duration is unknown. Requests cancelled
before a grant are outside this population. `returned` in `leases.log` marks a
build that took over the place in line of its checkout's earlier one; its
`queue_ms` counts only its own wait. `train` marks a merge train's.

For an offloaded `build`, `check`, `clippy` or `test` lease, and for a
`cargo-gate exec --hold` or `test-lib` hold, `holds.log` can also carry
`phases`. A hold's times are the sums over its commands, and its `status` is
the last one's. `lanes` names the isolated graphs they built. `sync_ms` covers the client source-copy pipeline. `prepare_ms`
covers host preparation before the command, including the wait for a slot
trim. `share_wait_ms` is memory admission after the lease and is independent
of the own-slot wait in `leases.log`. `peak_bytes` is the largest
memory peak of the lease's builds, without what reclaim could free.
`probe_ms` covers a freshness probe
when used. `build_ms` covers the admitted Cargo build and any matched helper.
`run_ms` covers the subsequent Cargo test phase, including its freshness
check. An explicit doctest request records `combined_ms` because Cargo builds
and runs it in one command. The total workspace hold (`held`) includes
transport, setup and cleanup outside those phases. If a test released build
admission early, `build_slot_held_ms` measures the hold up to that release
from the same starting point. An interrupted or older command can leave
fields absent.

`phases.compiler` aggregates workspace units observed through the gate's
default incremental wrapper, including compiler retries. The `rustc_ms`
figures include linking and may overlap between units. A separate
`link_sample_lower_bound_ms` appears where Linux process samples observed
the same live linker between polls. Short links and external wrappers can
leave compiler or linker measurements absent. Each hold keeps a bounded
list of the longest recorded package and target-kind groups.

`scripts/build-throughput ~/.cache/cagents-offload/cagents --since START
--until END` summarizes an ISO 8601 window on the build host. Compare the
same command kinds and phase sample counts across windows alongside the
lease rate and slot wait. An exact foreign route means the selected slot
belonged to another worktree and had a distance of zero. `probe_fresh`
confirms that Cargo completed through the compiler guard without compiling.
`unit_store` counts the compiler units the [shared store](#compiled-units-shared-between-slots)
served (`hit`), compiled (`miss`), then `kept` or `refused`, and the time spent on that.

`compiles.jsonl` beside the slots records every compile of a second or more, in
leases and holds alike: its slot, lane, package and mode, whether rustc or
Clippy ran, its CPU time with its linker's, and why the shared store has no
use for it. `source` is a digest of the command and the files it read, with the
slot's own path taken out, so compiles that share it repeat one another
unless a crate below them changed. `scripts/build-throughput` adds up
the CPU time that was repeated in the same slot (`again_here_cpu_s`) and in
another (`again_elsewhere_cpu_s`).

A slot's checkout path never changes,
so a worktree reuses what any other built in that slot and recompiles only
what differs. Files are copied when their content differs, and a copied file
gets the time it arrives: Cargo judges the checkout's crates, including the
`[patch]` crates under `vendor/`, by modification time, so keeping this
checkout's older time would leave another worktree's build of that file in
place. A slot last leased by a gate from before this rule rebuilds its sources
once. Contents are compared by digest, of each file's content and permissions,
in one round trip that also removes the slot's other files when nothing
differs: this checkout keeps its files' digests in its Git
directory and the slot keeps its own, each by the file's size, times and
inode, so neither host reads a file again until it is written. Only the files
that differ are sent. Reading every file instead, as `rsync --checksum` did,
took 4 to 6 seconds of each command on fw16, whose slots' sources are rarely
in its page cache; a slot's first comparison still reads its copy once. A
digest is kept only for a file last written over 2 seconds before it was
read, since a second write within a file system's timestamp granularity can
leave the same status. Where Cargo puts the build's output there, which
`cargo metadata` says, the slot keeps by the status of the checkout's
manifests, lock files, Cargo settings and toolchain pins, of the settings
above it and of the toolchain, and by Cargo's environment, so it asks Cargo
again only once one of them changes. The command runs there through `scripts/build-host`, which the gate
sends with it, exactly as the gate builds [on the host that
compiles](#sharing-a-host-between-several-checkouts): it takes its memory shares from the
same lock files as builds started there, runs in `background-cagents.slice` with
the shared jobserver, and runs a plain `cargo test`'s tests in the slot
after giving its shares back, in `app-cagents-test.slice` under the memory
limit. Explicit doctest requests, benchmarks, tests with external or unknown
Cargo output directories, and tests inside `exec --hold` keep build admission
through execution. One build's steps share one ssh connection, which ends
with it. Output streams back and the exit status is Cargo's. Cancelling the
gate ends the command's processes on the host before its workspace is reused.
Commands there run without core dumps, which the host's `systemd-coredump`
would otherwise store. Set
`CAGENTS_BUILD_REMOTE_CORE_DUMPS=1` to keep them.

What callers here use comes back. `build`, `rustc`, `run`, and `test` or
`bench` with `--no-run` copy back the executables Cargo reported, into this
host's target directory, or its build directory for test harnesses when
the build host also keeps one apart from its target directory. Either way
they arrive at the paths Cargo's messages, and its JSON messages
(`--message-format=json...`), name here. `run` builds there and runs the program here, with Cargo's `CARGO_*`
settings. `doc` copies `target/doc` back, per `--target`, and `--open` opens it
here. `--timings` copies the report back. Whatever any command writes in the
checkout there, such as a lockfile Cargo updates, comes back to the same files
here, whether or not it succeeds:
`fix` and `clippy --fix` apply their fixes after the same uncommitted-change
checks Cargo makes, and a test that records a fixture, such as
`CAGENTS_RECORD_WIRE_FORMAT=1`, leaves it in this checkout. A file edited here
while the command ran keeps that edit, and a new file this checkout ignores
stays there. Path options inside the checkout, such as
`--manifest-path`, `--target-dir` and `--artifact-dir`, are translated, and a
`CAGENTS_` setting naming a file in the checkout or its target, such as
`CAGENTS_TEST_RETAINED_ACTOR_HELPER`, names the host's copy of it there; a
path outside the checkout is refused with status 78, as are commands that
cannot run there faithfully, each saying why and naming
`CAGENTS_BUILD_REMOTE=local`. The version stamp is worked out here and passed
as `CAGENTS_BUILD_METADATA`, since the host's copy has no Git history.

While the host is unreachable, does not answer within
`CAGENTS_BUILD_REMOTE_ANSWER_SECONDS` (default 30), or has less than
`CAGENTS_BUILD_REMOTE_FREE_FLOOR_GIB` free (default 40; it first discards the
leased slot's own build output), the command waits and tries again every
`CAGENTS_BUILD_REMOTE_RETRY_SECONDS` (default 15), saying why once and then
once a minute. It never builds here instead. `CAGENTS_BUILD_ADMISSION_TIMEOUT_SECONDS`
bounds that wait, the wait for a slot there and the initial local sync slot
wait. On expiry the command exits 124 naming the cause. The transport
deadlines still apply after admission. Set `CAGENTS_BUILD_REMOTE=local` to
build here.

Each slot's build output is bounded by its lease. Cargo removes nothing, and
every feature lane, profile and kind of target of the `cagents` crate keeps
an incremental session of 1–6 GiB, so slots on fw16 grew to about 97 GiB
each, 40–60 GiB of it incremental state. Once a lease holds a slot, and no
earlier command of the slot's is still running, it first moves out each
crate's superseded sessions. Rustc starts a compile from the crate's newest
finished session and removes the older ones only when the crate next
compiles, so a crate compiled twice keeps a session nothing reads again; on
fw16 removing them freed about 39% of the slots' incremental state. It then keeps the
incremental state of the crates the slot compiled most recently until they
fill `CAGENTS_BUILD_REMOTE_INCREMENTAL_GIB` (default 20), the one that crosses
it included, and moves the rest out of the target; with `0` it keeps none. Every
6 hours it also moves out compiled units no build has looked at for 3 days,
such as old versions after a dependency update, and a workspace member's unit
(its dependency list names a relative source outside `vendor/`) after 48 hours:
its sources change all the time, so a build needing it again mostly compiles it
again anyway. Under `relatime`, which updates an access time at most daily,
that unit has gone unread for at least a day. A `deps/rmetaXXXXXX` scratch directory a killed rustc left goes once
as idle; it used to hide its whole profile from the sweep. Cargo reads the fingerprint
of every unit in a build's graph, even one it doesn't compile, so a unit is
dated by its fingerprint and its outputs: a build dependency's rlib or a
compiled build script is read only when it is rebuilt, so judged alone it
would look unused in a lane that builds daily. In Cargo's layout up to 1.99,
a stale unit's `.fingerprint/<package>-<hash>` goes first, then its
`deps/<crate>-<hash>` and `examples/<example>-<hash>` files and its
`build/<package>-<hash>` directory, so a unit moved out only in part is
rebuilt; an example's output whose unit has gone goes once as idle. From 1.100, a unit is one
`build/<package>/<hash>/` directory holding its fingerprint and outputs, and
goes in one rename. It skips this where the file system keeps no access times. Below twice the host's floor, the larger of
`CAGENTS_BUILD_REMOTE_FREE_FLOOR_GIB` and the [guard's](#compilation-jobs-and-shared-build-directories)
default, when a lease finds no other slot to empty and none still being emptied,
or less than 16 GiB is free beyond the floor, a slot keeps a quarter of the budget, its dependencies are looked
through at once, and the lease does the same to every other slot no lease
holds, under that slot's locks; it holds their lease locks shared, which no
lease, admission or hold takes for a running build. A crate whose session a `rustc` holds stays,
whatever started it. Each crate's state is moved out with one rename into the
slot's `evicted` directory, which Cargo never reads, so a build never finds
part of one; a process of its own then removes it at idle CPU and I/O
priority, or, when a build waits for the space, at low priority beside any
idle removal already under way. The next trim of the slot finishes a removal
that was cut short. Rustc remakes an evicted session, so that crate's next build compiles
it in full rather than incrementally; Cargo rebuilds a removed dependency.
Incremental compilation stays on in every lane: on fw16, a one-line edit in
the UI crate rebuilt in 19–31 s for `check`, 50–60 s for the `dev-runtime`
build and 68–74 s for the library tests, against 54–79 s, 104–145 s and
166–217 s with `CARGO_INCREMENTAL=0`.
Measuring a full slot's sessions takes 1–2 seconds. Rustc gives each finalized
session a new name, so the lease can look up sessions it has already measured
in the slot's `incremental-sizes` file. With at least 16 GiB free beyond the
floor, the lease trims its slot while the caller sends the sources, and the
command starts Cargo only once that trim has ended (the slot's `trimming`
lock); if the other free slots are to be trimmed too, a process of its own,
which outlasts a short build, does it meanwhile.
Nearer the floor it trims first, as whether the build fits depends on it; a
lease that then takes over 5 seconds says it is trimming the slot.

Before each Cargo command under the slot's running lock, the gate checks the
incremental state in its configured build directory. Rust 1.93 can overwrite
hard-linked pre-LTO bitcode and ThinLTO keys in the last finalized session
while it compiles the next one. If interrupted, the old work-product index
can then describe inputs from two builds. A finalized ThinLTO key file or
pre-LTO bitcode file newer than that index causes the gate to move out the
whole crate cache before Cargo runs. Rustc handles unfinished sessions left
by ordinary compile errors at the next compile. A slot discards its old
incremental state when adopting this check or after a lease from an older gate,
and keeps its compiled outputs. For a directory outside the slot's lock, the
gate disables incremental compilation for the command. When Cargo uses
the gate's default compiler wrapper, an undefined-symbol link error in a
workspace crate moves out that crate's incremental cache and retries the
compiler once, suppressing repeated diagnostics. The compiler fix is tracked in
[rust-lang/rust#159287](https://github.com/rust-lang/rust/pull/159287).

The same wrapper runs each workspace crate's frontend (type checking, borrow
checking and lints) on eight threads with `-Zthreads=8`. The root crate's
check spends most of its time there on one core: threads cut its library
check from 32 to 18 seconds and its test check from 39 to 24. The threads take
Cargo's jobserver tokens, so they use cores left idle while one large crate
compiles rather than adding to the build's parallelism. The flag is unstable
on our stable toolchain, so the wrapper sets `RUSTC_BOOTSTRAP` to the crate's
name for that compiler process and passes `-Zallow-features=` with it: a
`#![feature]` still fails to compile, and code that builds on fw16 builds on
stable. Set `CAGENTS_FRONTEND_THREADS` to choose the thread count; `0`, `1` or
any other value that isn't a number turns this off, and is the first thing to
try if a compile hangs, since the parallel frontend is still unstable. When
it crashes the compiler, with a panic or the abort of a query deadlock, the
wrapper compiles that crate again with `-Zthreads=1` and shows only the
retry's result, after a `cargo-gate:` note naming the crate. Rustc doesn't
track the thread count, so the retry keeps the crate's incremental state. A
crash that persists on one thread, on any workspace crate, gets one more
compile after the wrapper moves the crate's incremental cache aside, as it
does for a failed link. A crash while rustc loads that cache, such as a
corrupt dep graph whose panic says "A clean build may also work around the
issue", gets fresh state first. The wrapper finds the crashed unit's cache by
the session the crash left behind; when it can't, or the compiler crashes on
fresh state too, the crash is reported as usual. Each crash is recorded in
`frontend-crashes.jsonl` beside the build host's slots
(`~/.cache/cagents-offload/cagents/`) with the retry it got, if any, so its
rate can be checked. Rustc tracks `-Zallow-features`, so turning the threads
off or on discards the workspace crates' incremental state once. Dependencies,
commands that already pass `-Z` options, and a `RUSTC_BOOTSTRAP` you set
yourself are left as they are.

An incremental compile that generates code also gets `-Ccodegen-units=8192`.
Rustc gives each module's code units of its own and reuses the units of
modules that haven't changed, but above its default of 256 it merges the
smallest, and an edit that changes their sizes merges them differently. The
root crate has more modules than that. The higher limit leaves nothing to
merge: measured once on fw16, taking eight merges at a time cost the shared
library 103 CPU-seconds instead of 128 and the host tests 286 instead of 344,
while a one-line edit cost about the same either way.
A profile that sets `codegen-units`, a check, a dependency and a compile
without incremental state keep what Cargo passes.

#### Compiled units shared between slots

The same wrapper asks a store beside the slots,
`~/.cache/cagents-offload/<repository>/unit-store`, before it runs rustc
(`scripts/cargo_unit_store.py`). Without it, each slot compiles every new
revision of `main` for itself, and a lease that recompiles the root crate
costs five to ten times the compiler time of one that doesn't. When any slot has
already compiled a unit from the same inputs, its outputs are cloned into
place, its warnings are shown again and rustc doesn't run. The
[probe](#sharing-a-host-between-several-checkouts) asks too, so a build the
store covers whole takes no memory shares.

A unit's inputs are the compiler, its arguments, the content of the metadata and
native archives it links to, every source file and `env!` variable rustc says it
read, and for a package in the checkout the files a procedural macro can read
without rustc knowing: its manifest and whatever isn't Rust or Markdown, outside
hidden directories, `tests`, `benches`, `examples` and packages nested in it.
The workspace's root package counts only those under `src`. A macro that reads
files elsewhere needs `package_files` to name them.

The store holds libraries, procedural macros, build scripts and whatever is only
checked, test targets included. Test harnesses and other executables still link
in each slot. Outputs mustn't name the slot, so rustc writes `/cagents-slot`
where the slot's path would go, including in debug information and
`CAGENTS_CHECKOUT_ROOT`; one that names the slot regardless, as through
`env!("CARGO_MANIFEST_DIR")`, isn't kept, and `unit-store.jsonl` there says
which. Every crate above it then compiles in each slot too, so keep such paths
out of library code. A slot asks for everything again once when it adopts the
store, and for a profile where a command without the store, or an older gate,
has since compiled something.

| Setting | Default | Effect |
| --- | --- | --- |
| `CAGENTS_UNIT_STORE` | `1` | `0` compiles everything. `verify` also compiles what the store has, and notes in `unit-store.jsonl` whether the outputs agree. |
| `CAGENTS_UNIT_STORE_GIB` | `40` | Size at which units of the repository's own crates used longest ago go. Crates from outside it, `vendor/` included, have 10 GiB of their own. Both are a quarter of that below 80 GiB free. |

To turn it off for everyone on the build host, create a file named `off` in the store's
directory.

A checkout's gate defers to the installed one, `/var/tmp/cagents-cargo-gate`
(`CAGENTS_BUILD_INSTALLED_GATE`; empty disables this), when the installed
`gate_version` is newer, so a worktree that has fallen behind `main` still
builds the way `main` does. Raise `gate_version` in `scripts/cargo-gate` with
any change to the gate or its helpers. `scripts/install-cargo-gate`
installs a checkout's gate and refuses an older version over a newer one.

Merged gate changes install themselves. Each installation is its own
directory under `/var/tmp/cagents-cargo-gate.d`, and the installed names are
links into it, so a running gate keeps its own helpers while a newer one
takes over. `/var/tmp/cagents-cargo-gate.installation` records each file's
Git blob, the origin and commit it came from, and when. When a gate runs in
a checkout whose `origin/main` it has not yet judged,
`scripts/cargo-gate-sync.py` compares main's files with that record. It
installs main's gate when they differ and main either contains the recorded
commit or changed the gate, by its first-parent history, after the
installation; then main's gate runs the command, and the run says so. An
installation from elsewhere, such as a branch under test or changed files,
stays until main changes the gate again; one of a newer `gate_version`
than main's stays until main's is as new. A branch that main squashed or rebased has the
same files, so nothing happens. Checkouts of a fork leave the installation
alone. When main's gate cannot be installed, every run says so, with the
reason in `/var/tmp/cagents-cargo-gate.install-failed`, and it is tried
again only once main moves. Replaced installations stay a week for builds
still running them. The installation waits for a fetch of
main, and it runs main's installer, so fetched main code installs itself.
`CAGENTS_BUILD_INSTALL_SYNC=0` turns this off.

Only settings that change what Cargo, rustc or the tests do reach the host:
`RUST_*`, `RUSTFLAGS`, `RUSTDOCFLAGS`, `CARGO_TERM_*`, `CARGO_PROFILE_*`,
`CARGO_INCREMENTAL` and other `CAGENTS_` settings, except `CAGENTS_BUILD_*` and names that look like
credentials (containing `TOKEN`, `KEY`, `SECRET`, `PASS`, `AUTH`,
`CREDENTIAL` or `COOKIE`). They travel on the connection's standard input,
not its command line. The command may open as many files as the host's
hard limit allows, whatever the soft limit here: an ssh session's usual
1024 fails descriptor-heavy suites. This user's Cargo `[profile]` settings are applied
there; its build settings, such as `jobs` and `build-dir`, describe this host
and are not. Each slot's commands get a private `TMPDIR`,
`$XDG_RUNTIME_DIR/cof/<repository>-<N>` (mode 0700) on the host, short enough
for the Unix sockets tests bind under it and emptied before the next command
there. A HOST test lane leaves about 12 MB. The runtime directory meets the
ancestry, home and socket constraints in the HOST recipe below. It exists
while the host has a login session for the user, which the connection itself
provides. Without a safe runtime root, the gate refuses to run tests with
status 78. It names a Git marker when one encloses the selected path.
Compile-only commands can use scratch storage in the slot itself. Cargo
shares its locked registry and Git caches and the toolchain with other builds
on the host.

### Compilation jobs and shared build directories

Repository-local Cargo configuration (`.cargo/config.toml`) defaults to **two
concurrent compilation jobs**, including `cargo test` and every build in the
runner. Cargo otherwise uses the logical CPU count, which can create
substantial RAM pressure on high-core-count or shared machines. Override it
with standard Cargo controls: `CARGO_BUILD_JOBS` also applies to the runner,
and `-j` takes precedence for a single invocation. Through the gate, builds
share the host's jobserver instead, and the gate sets `CARGO_BUILD_JOBS` to
the CPU count unless the caller set it.
Run the isolated feature lanes one after another, each through the gate.

Give each worktree its own build directory, which the user-wide
`build-dir = "/var/tmp/cargo-build{workspace-root}/target"` setting already
does; do not point several worktrees at one with `CARGO_BUILD_BUILD_DIR`.
Cargo names a workspace crate's artifacts by its path relative to the
workspace, so worktrees on different commits overwrite each other's `cagents`
and vendored crates, and each build after another worktree's recompiles them:
1–3 minutes of a build slot every time. A new worktree does not need to start
cold. Before its first gated build, `scripts/cargo-gate` runs
`scripts/seed-build-dir`, which copies the main checkout's compiled
dependencies into the new build directory with btrfs reflinks. The copy takes
under a minute and shares file data with the main checkout's until either side
rewrites a file, so it costs only file system metadata. Seeding leaves out the
fingerprints of this checkout's own and vendored crates, the packages with no
`source` in `Cargo.lock`, so Cargo always rebuilds them and the crates that
depend on them. Cargo would otherwise judge them by source times alone, and a
copied fingerprint can be newer than this checkout's different sources.
Incremental caches are not copied. Seeding does nothing on a file system
without reflinks, when the main checkout has no build or this checkout has no
`Cargo.lock`, for a directory that has been built in, or with
`CAGENTS_BUILD_SEED=0`; run `scripts/seed-build-dir` by hand to seed a
directory a plain `cargo` would create. After copying a target by hand, run
`scripts/seed-build-dir --forget-local TARGET` from the checkout that will build
there, before its first build. It understands both Cargo's layout up to 1.99,
with a profile's fingerprints in `.fingerprint/`, and that of 1.100 on, with
each unit in `build/<package>/<hash>/`. It fails when it can't find this
checkout's crates in `Cargo.lock`, can't search or clean `TARGET`, or finds
Cargo's intermediate crates there but no fingerprints it understands; a
`TARGET` with neither has nothing to forget. Seeded directories carry Cargo's
markers, so `scripts/prune-build-dirs` reclaims them once they go unused.

The gate's helpers run from the gate's own directory. Install a changed gate
for every checkout with `scripts/install-cargo-gate`, never by copying
`scripts/cargo-gate` alone: it stages the gate with its helpers, checks that
the staged gate runs a command, renames them into `/var/tmp`, and checks the
result.

Build directories share one disk, and Cargo never removes one. Worktrees'
`target/`s, `CARGO_TARGET_DIR`s under `~/.cache` and `/var/tmp`, and test
roots under `~/.local/state` all stay until something removes them.
`scripts/build-disk-guard`, which `scripts/cargo-gate` runs before every
local build, removes them with `scripts/prune-build-dirs` in two ways:

- **On a schedule.** While the file system has room, at most every `CAGENTS_BUILD_PRUNE_INTERVAL_HOURS` (default 6) per user and host, it starts the pruner in the background, in a session of its own at idle CPU and I/O priority, with none of the build's open files. The build doesn't wait for it. A run that is cut short or killed is started again by the next build; none starts while one is running.
- **Running low.** When the file system has less than twice a floor free (5% of its size, at most 64 GiB), it starts the pruner in the background at once, and again each hour, at low rather than idle priority. Builds still don't wait. This run also removes, at once, the build directories of removed workspaces in the mirrored `/var/tmp/cargo-build` layout, native-evidence builds unused for an hour, and all but the screenshots of native-evidence tasks unused for three days; on the schedule they wait six hours, twelve hours and seven days.
- **Below the floor.** The guard starts the same background run, unless one did within the hour. The build waits for the pruner, at most every ten minutes across the host, or for the run already pruning. After `CAGENTS_BUILD_PRUNE_BUDGET_SECONDS` (default 300) it starts no new search or removal, so the build waits about that long at most. If there is still too little room, the guard refuses the build and says why: that a full disk says nothing about whether the sources compile, what takes the space, as `scripts/prune-build-dirs --usage DIR` measures it within 15 seconds at idle priority (a place it was still measuring shows a `+`; refusals within ten minutes share one report), and what the last background run reclaimed. With no pruner beside it and no `CAGENTS_BUILD_PRUNE`, it says it has nothing to reclaim with. A `CAGENTS_BUILD_PRUNE` command runs before the build whenever there is less than twice the floor free.
- **Btrfs metadata.** On Btrfs with no unallocated space left on the device, metadata cannot grow, and once its headroom runs out writes fail with ENOSPC however much `df` reports free. The guard reads that headroom from `/sys/fs/btrfs` and treats less than three times `CAGENTS_BUILD_METADATA_FLOOR_GIB` (default 1) as running low and less than the floor itself as below it, as it does for free space, except that a pruned build directory may not give enough metadata back: after reclaiming it refuses with advice to remove worktrees or have the host owner run a filtered balance such as `btrfs balance start -dusage=10`. A file system that can still allocate metadata chunks, or whose counters it cannot read, is not limited. `0` disables this check alone.

A build directory something still writes to, such as the main build sentinel's, is never idle as a whole, so the pruner bounds the incremental compilation state inside it as an offload slot's lease does. Rustc keeps a directory per crate, profile, feature set and dependency graph, and never removes one left behind when those change; the sentinel's, whose lanes give most crates new ones at nearly every `main` commit, grew by about 100 GiB a day to over 400 GiB. A crate's state goes once no build has compiled it within the same idle time, or, once none has for an hour (`--incremental-grace-hours`), when the crates compiled more recently fill 20 GiB (`--incremental-gib`). Each crate is checked and moved aside under Cargo's locks on its profile, so a build there waits for that rather than finding part of it gone, and state a rustc holds stays. A later build that needs what went compiles that crate in full. The guard keeps its own build's directory out of the run it starts, so the main build sentinel, which builds nearly all the time, also runs the pruner on its checkout and that checkout's mirrored build directory hourly, after a tick's builds and before the next can start, at idle priority within ten minutes and under a lock of its own, so the host's runs that builds wait for are not held up; its output is in `build-trim.log` in the sentinel's state directory. A profile no build has locked yet is left alone.

With `--units remove`, the pruner also bounds the compiled units such a directory keeps. Cargo never removes one, so the sentinel's lanes, which compile every `main` commit, left it growing towards a terabyte. It dates units as [a slot's lease](#building-on-another-host) does: one goes once no build has read or written any of it for 3 days (`--unit-days`), or 48 hours for the workspace's own crates (`--unit-workspace-hours`). Both count back from the latest use of any unit in the directory, and a stretch in which none was used counts as six hours at most, so after a week without builds the last ones' units stay, also when only some lanes have run again. They move aside 200 at a time under Cargo's locks on their profile, each only if still unused then, and are removed after. `--units report` says what would go, even with `--apply`. The sentinel's hourly run removes them; `BUILD_TRIM_UNITS` in `scripts/main-build-sentinel` can set it back to reporting. Native evidence and release prebuilds build in directories of their own.

The pruner searches the repository's main checkout first, then the mirrored `/var/tmp/cargo-build`, then `~/.cache`, `~/.local/state` and `/var/tmp`, six levels deep. `CAGENTS_BUILD_PRUNE_ROOTS` replaces the last three. `~` is the account's home from the password database, because a test fixture's builds run under a private `HOME` that holds none of the account's build output, and a search of only that would find nothing yet count as a complete run. When `HOME` differs, its `~/.cache` and `~/.local/state` are searched as well, for a user who keeps builds under a `HOME` of their own. `~/.local/share` and the offload slots are never touched under either: their leases bound them, as [described above](#building-on-another-host), and before each of the guard's background runs and its run below the floor, `scripts/cargo-offload --trim-slots` beside it bounds the slots under the account's `~/.cache/cagents-offload` (`CAGENTS_BUILD_OFFLOAD_SLOTS`; empty for none) that no lease holds, under their leases' locks, as a lease would. A background run's account of it is in `/var/tmp/cagents-prune-build-dirs-UID.slots.log`. Below the floor the build waits for that trim and its removals beside the pruner, within the same budget. A `CAGENTS_BUILD_PRUNE` command replaces both. It skips a checkout's committed directories, which hold only sources.

It recognizes build output by Cargo's own markers, not by name or place: a root `.rustc_info.json`, or a `CACHEDIR.TAG` beside a profile's fingerprints, in `.fingerprint/` up to Cargo 1.99 or in `build/<package>/<hash>/fingerprint/` from 1.100. A [native-evidence](#native-evidence) task's `target-before` and `target-after`, beside the task's `.native-evidence` marker, are build output too. It removes a build directory only when all of these hold:

- nothing inside it has been written or changed for `CAGENTS_BUILD_PRUNE_IDLE_DAYS` (default 7), or four times that for another main checkout's own build, which seeds that checkout's worktrees, or 12 hours for a native-evidence task's, 1 hour while running low;
- every Cargo lock in it is free;
- no process has its working directory, an open file, its executable or a mapping inside it, and, for a native-evidence task's, no `native-evidence` process names the task with `--task`, as its session does from before it waits for the native lock.

Under those locks it renames the directory aside, so a build that starts afterwards begins with an empty directory rather than a partly removed one. Still holding them, it puts the renamed copy back if a process opened it meanwhile, such as a build waiting for one of those locks; afterwards, if anything wrote to it. A directory holding a `.git` or `Cargo.toml` is a checkout and never counts as build output. A gated build marks its build directory as used before it waits for a slot, so another build's pruner doesn't take it meanwhile.

A [native-evidence](#native-evidence) task holds much more than its builds: its fixture and seed, session state, logs and, from older versions of the script, installations and attempts of a gigabyte or more each. The [remote route](#native-evidence-from-a-cagents-session) also keeps three checkouts of the repository for each task, in the main checkout's `.worktrees` as `cev-NAME-before`, `-after` and `-tool`, about 130 MiB each, each detached at the commit `refs/native-evidence/NAME/ROLE` names. Agents rarely clean a task after its PR merges, so on fw16 these grew to about 140 GiB of tasks and 1,260 checkouts. The pruner reclaims all of a task but its screenshots once:

- nothing in the task or its checkouts has been written or changed for `--evidence-task-days` (default 7, 3 while running low);
- no process has anything inside them, and no `native-evidence` process names the task with `--task`;
- nothing is mounted inside them;
- neither the task's session locks nor the remote route's lock on it (`~/.local/state/cev-locks/NAME`, held while a remote command works on the task) are held.

A worktree counts as one of those checkouts only while it is exactly what the route leaves: detached at the commit its ref names, unlocked, and holding no change, untracked or ignored file. Anything else with such a name, such as a worktree on a branch or with work in it, is somebody's and stays, and a write in it within the idle time keeps the task too.

Under those locks it locks the checkouts' Git records, so a `git worktree prune` meanwhile keeps them, moves everything but `shots/` and the `.native-evidence` marker into one renamed directory beside the task, and renames the checkouts aside. Still under the locks, it checks again for a user, a write, or a checkout switched to another commit, and if it finds one puts everything back, merging into any directory a command made meanwhile and never replacing anything; what can't go back stays beside it as `.NAME.cagents-unrestored-PID`, and the run reports it; a checkout goes back whole or is set aside, never merged into a directory made at its path. Inside a task, such a copy is the task's, and goes with it after another idle time. Otherwise it removes the checkouts' Git records and the task's `refs/native-evidence/NAME/` refs, except those of checkouts that stay, each only if it still names the commit it did when the run first looked, and leaves a `reclaimed` note in the task that `native-evidence` shows once the next time the task is used; build both sides again to use it. Only then, with the locks released, does it delete the renamed copies; a run interrupted before that leaves them, and the next run removes them and their records, and unlocks any record it left locked. The remote route's checkouts whose task no longer exists go after the same idle time. A command that needs a task's lock while this holds it, briefly, says the task is in use; try again. A run whose budget ends while it surveys a task keeps the task for the next run.

Who started a task doesn't matter here. The remote route records each task's owner so that one host's agents can't clobber another's active task; an idle task's bulk goes whoever owns it. Its owner record and `shots/` stay, so the owner can come back to the task and its `clean` still works. The screenshots stay because they are small, about 0.4 MiB a task, and an agent may still be about to publish them. They aren't the record, though: PR images live on their screenshot branches, so the shots left in a task are a convenience, removed with the task by `clean`.

It never touches:
- the build directory being guarded;
- the build of this repository's main checkout, in its `target/` or the mirror;
- `~/.local/share`;
- the offload slots, which their leases manage;
- a native-evidence task's `shots/`, its marker or its owner record;
- other users' files;
- anything reached through a symlink.

A machine that sends its builds to another host runs no local build, so the guard above, its floor and its low-space run never act there. What fills its disk is the executables those builds bring back into each worktree's `target/`, which carry none of Cargo's markers. `scripts/cargo-offload` therefore lists the ones it brings into a linked worktree's own `target/` in that worktree's Git directory (`cagents-offloaded.json`), with each file's size, times and inode, and after a build that brought some back, at most every `CAGENTS_BUILD_PRUNE_INTERVAL_HOURS` per repository, starts `scripts/prune-build-dirs --offloaded` in the background. That removes a worktree's listed files together, only when no build has brought any back for 7 days, none was written or changed in that time, no build of the worktree is running and no process has anything open in the `target/`. Running such a program doesn't renew it; the next build brings it back. It never removes a file that isn't listed, such as `.check-format-cache` or an executable brought back before there were lists, or one that is no longer as it was listed, though the others go. It leaves alone the main checkout, a `target/` that Cargo itself built in or that is a symlink, and test harnesses in a separate build directory. Its schedule and removal records are in `cagents-offloaded/` in the repository's Git directory. Run `scripts/prune-build-dirs --offloaded "$(git rev-parse --path-format=absolute --git-common-dir)" --verbose` to see what it would remove.

Up to 1 MiB of recent removal records go to `/var/tmp/cagents-prune-build-dirs-UID.tsv` (`CAGENTS_BUILD_PRUNE_STATE` sets the prefix). The pruner's explicit `--log FILE` option appends without rotating. The last two background runs' output goes to `.log` and `.log.1` beside it. Run `scripts/prune-build-dirs --verbose` without `--apply` to see what it would remove and why the rest stays. On the build host, gated builds take this path too. Builds offloaded from other hosts write only into the slots there, and the leases manage those. Cargo run without the gate is pruned only when a gated build next runs on that host. Remove worktrees you no longer need. Set `CAGENTS_BUILD_FREE_FLOOR_GIB` to change the floor, or `0` to disable the guard.

Each executable states its version with `cagents::stamp_version!()`, invoked
once as an item at its root; the library answers `cagents::version()` from
that. The macro stamps from a constructor that runs before `main` and before
the holders' own constructors, which serve in place of `main`.
The stamp is read where the macro expands, so a new commit or a move to another
build slot relinks the executables and leaves the library compiled. Never read
`CAGENTS_BUILD_METADATA` or `CAGENTS_CHECKOUT_METADATA` in the library or in
`build.rs`: Cargo would recompile the whole library for each new stamp. A
process that never stamps, such as a unit test, reports
`<version>+unstamped`.

The gate works out the stamp for each Cargo command once it has a slot, here
or for the build host, and passes it with `CAGENTS_BUILD_METADATA_SUPPLIED=1`,
so `build.rs` leaves the checkout alone. A program a local `run` or `test`
starts gets the caller's stamp back through a Cargo runner, unless Cargo
already has a runner configured, so a bare Cargo it starts reads its own
checkout. Gated and bare Cargo commands sharing one build directory, such as
an editor's `cargo check` beside gated builds on the same host, rerun
the executable package's build script each time they alternate. Without the
gate, that script reads the checkout's Git state and reruns when its stamp
could change.
It watches this checkout's `HEAD` and `HEAD` reflog. While the checkout is
clean it also watches the compiled sources (`src`, `crates`, `vendor`,
`assets`, `packaging`, `fixtures`, `tests/fixtures`, the manifest, lockfile,
toolchain, Cargo configuration and build script), and while it is dirty, the
index, which restoring or stashing rewrites. It reads `git status` without
refreshing the index, and it does not watch the shared `packed-refs`, which
pruning or deleting any branch rewrites. An edit outside those sources, or
undoing an edit by hand, updates the `.dirty` suffix at the next rerun.

Worktrees that do share a build directory stay correct. Cargo makes path
packages relocatable and compares source timestamps, so an older checkout can
otherwise reuse another checkout's code and version stamp. The local Cargo
configuration supplies `CAGENTS_CHECKOUT_ROOT`; our workspace crates track it
in compiler dep-info. The version build script tracks it at compilation and
execution: a runtime watch alone can rerun another checkout's compiled script
body. Switching checkouts rebuilds owned code while keeping the third-party
cache warm. Keep this identity reference in new owned workspace crates. Run Cargo
from this checkout or its descendants so it reads the local configuration.

`python3 scripts/qualify-checkout-cache.py` verifies the boundary using a small,
offline workspace in `/var/tmp`: an unfixed control reproduces stale reuse,
then the actual configuration and build script follow A → B → A with the same
commit, different dirty sources and stamping-script bodies, and old timestamps.
It also verifies that an unchanged dependency remains cached. Pass
`--evidence PATH` to retain the fixture and Cargo logs in a new directory. Run it
sequentially with other Cargo workloads. Its historical-producer control also
demonstrates the supported package bootstrap below and checks that unrelated
dependency bytes and mtimes remain unchanged.

A historical checkout without the compile-time checkout anchor can replace a
shared build-script executable. Returning to an anchored checkout can then
rerun that historical body without recompiling it, even though relative inputs
and the runtime manifest path are correct. The checkout identity does not
retroactively repair that missing compiler dependency.

If a selected package demonstrably lacks that anchor, or a source/body
qualification shows this mismatch, explicitly admit a bootstrap for that
package before trusting its generated output. First record the selected
checkout commit and dirty diff, package name/version, Cargo version, effective
`CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR` (including Cargo config), exact
isolated command and the mismatching observation. Stop other writers using
those same build directories. From the selected checkout, run a package-scoped
clean, then immediately repeat the **same isolated command** with the **same
Cargo environment, profile, target and build directories**. For example, after
identifying `libsqlite3-sys` as the affected package in a UI check:

```sh
# Explicit maintenance operation: only after evidence identifies this package.
cargo clean --package libsqlite3-sys
CARGO_BUILD_JOBS=2 scripts/cargo-gate check --locked -p cagents-ui --bin cagents-ui
```

Use `name@version` if the package name is ambiguous. Preserve the clean output,
complete check output and the source/stamp or generated-body observation that
originally detected the mismatch. A successful check alone does not prove that
the expected source body or native behavior was selected. Recheck that same
observation before using the artifacts, and retain the original failed result.
This is an opt-in recovery for an identified package; do not add a global cache
clean, change source mtimes, switch build directories during recovery, or
infer a historical producer from timestamps. Other cached packages remain
available, though Cargo may rebuild dependents of the selected package.

```sh
# Cap one build's compilation jobs, as on a memory-constrained host; through
# the gate, a build otherwise takes as many as the shared jobserver gives it.
mise run check:ui -- -j 4 --bin cagents-ui
# Cap every build a command runs: CAGENTS_BUILD_REMOTE_JOBS on the build host,
# CARGO_BUILD_JOBS where Rust compiles on this host.
CAGENTS_BUILD_REMOTE_JOBS=2 mise run dev
```

Compilation jobs and test threads are separate controls: `-j` does not
serialize tests within a test binary. For a resource-heavy test target, append
`-- --test-threads=1`; there is no repository-wide test-thread cap. A test-name
filter limits execution, not compilation of the selected feature graph, so
start with the narrow feature lane and `--lib` or `--test NAME` rather than
`--all-features`.

Product tests live in the libraries, so select them with `--lib`, not `--bin`:
the application's are in `-p cagents-ui --lib`, its widgets' and views' in
`-p cagents-ui-kit --lib` and the chat pane's rendering leaves' in
`-p cagents-ui-transcript --lib`.
`--bin cagents` and `--bin cagents-ui` have no tests and refuse a filter rather
than pass by running none, except that `--bin cagents-ui` does not refuse with the
`hot-reload` feature. `--bin cagentsd` has only a few of its own and does
not refuse. A filter that matches nothing still exits 0 on any target, so check
the reported test count before relying on a green run.

The jobs setting is not a hard process or memory limit. In the pinned
dependencies, parallel `cc` builds share Cargo's jobserver; CMake uses it for
supported Makefile builds and otherwise may start a separate pool based on
`NUM_JOBS`.
Zig has no jobserver client, so `ghostty-vt-sys` bounds `zig build -j` by the
jobserver tokens free when it starts; it builds once per cache key. A single compiler or
linker can still need substantial RAM. The reduced dependency debug information
and optimized `dev-runtime` dependencies are intentional.

Rust, C/C++, Zig, and linker allocations consume **system RAM**, not GPU VRAM.
Lowering Cargo concurrency does not reclaim memory held by other workloads or
guarantee a build fits when RAM and swap are already under pressure. Only
the `cef` lane builds the CEF browser host; skip it when embedded-browser
behavior is not being changed.

### Memory limits

A runaway test can take the whole host with it: one mutation run reached 41 GiB
of memory and 70 GiB of swap at about 18 GiB a minute, and FW16 stalled for about
12 minutes until the kernel killed it. `scripts/memory-capped COMMAND` runs a
command and its children in a systemd scope limited to 16 GiB of memory
(`CAGENTS_MEMORY_MAX`; `0` turns the limit off) and 4 GiB of swap
(`CAGENTS_MEMORY_SWAP_MAX`), stops the scope when they go over, says so and exits
137. The swap limit matters as much as the memory one, because without it a
runaway just moves into swap. For scale, the whole UI lib test binary peaks at
about 3 GiB and the host one at about 1 GiB. A native evidence session with 8 busy
chats and 6 long terminals peaked at about 800 MiB. A long integrated session
with many heavy sites can still reach the limit. The notice names the app and
how to raise it.

`scripts/cargo-gate test` and `bench` run under it, inside a held slot too, as do
`scripts/test-lib`, the app in `scripts/run-development`, `--instance` included,
and a `scripts/native-evidence` session. A command already under any memory limit
keeps that one, even a looser one, and `CAGENTS_MEMORY_MAX` then has no effect. A
capped command leaves the caller's cgroup, so a caller's CPU quota stops applying
to it. It doesn't cover outer `cargo-gate test --doc`, `cargo-gate run`, `--hot`,
or a harness that runs Cargo or a test binary itself. Test and bench commands
sent to a build host through `cargo-offload`, including loopback and commands
inside `exec --hold`, carry the same helper and memory/swap settings to the
host. The whole remote Cargo test/bench command, including any compilation and
doctests, runs inside the limit; `--no-run` only compiles and is not capped.
A missing helper refuses the offloaded test rather than silently losing its cap.

Tests run with `memory-capped --stop-leftovers`: when the test command exits,
anything it left running in its scope, such as a test's daemon that was never
shut down, is stopped. Each stopped process is named, with its age and command
line, on stderr and in `~/.local/state/cagents/leftover-processes.log` on the
host that ran the tests, so the test that leaked it can be found and fixed.
The log keeps the active file and one rotated `.log.1` file, each at most 1 MiB.

A script's `cargo test` under `cargo-gate exec` reaches the gate's `cargo`, so it is
covered, and so is its compile, which runs inside the limit there. A UI test rebuild
peaked at about 11 GiB with page cache, so it fits, but a cold build is
unmeasured.

**Writing a mutation harness:** a mutant can turn a bounded loop into an endless
one that allocates, so run each mutant through `scripts/cargo-gate test` or
`scripts/test-lib`, or put `scripts/memory-capped` in front of the command, and
give it a lower limit than the default if you know what the tests need. Don't use `ulimit -v`: it limits
address space rather than memory, and these binaries reserve far more than they
touch. A `signal: 9` from a mutant is a result to read, and doesn't show that a
test caught it. A test that allocates on purpose needs a ceiling of its own: a
mutant may remove the very limit it was testing, and did.

**Scratch files in agent sessions:** use a fresh `mktemp -d` directory per batch
of work and remove old ones by exact name. Don't run a bare wildcard delete such as
`cd DIR; rm -f *`, or reword one to get past a guard: most of the ones agents ran
stalled with no process and no result, apparently held for an approval nobody could
give, though that mechanism is inferred. Treat a tool call with no process and no
result as a held approval rather than a slow command.

Where no scope can be made, as without a user manager, the command runs without a
limit and says so.

### Time limits for stress and repro workloads

A workload started over SSH outlives the connection: sshd's per-connection
process exits when the client goes, but nothing tells the shell and loop it
started. One probe loop kept FW16's CPUs about 71% busy for 36 hours, and every
build waited behind it. Run a stress loop, a reproduction, a soak or a
measurement under `scripts/bounded`:

```sh
scripts/bounded --ttl 1800 --name terminal-close-probe -- ./probe-loop
```

It stops the workload when the first of these happens:

- its owner ends. That is the nearest SSH connection above it. Failing that, it
  is the process a cagents daemon runs for the session above it, such as an
  agent's provider. Failing both, it is the shell that ran it. `--owner PID`
  names another process.
- `--ttl` seconds pass. The default is 3600.
- the wrapper itself gets TERM, INT or HUP.

It sends TERM to everything the workload started, then KILL after 10 seconds.
That covers every process still in the workload's process group, and any
process that left the group but still carries the workload's `CAGENTS_BOUNDED`
environment mark. When the command exits by itself, whatever it left running
in the background goes too. The exit status is the command's own. It is 124
when `--ttl` stopped the workload, 143 when the owner ended or the wrapper was
stopped, and 127 or 126 when the command could not be run. A stop for any of
those reasons prints why. Clearing up after a command that exited by itself
prints nothing.

`scripts/bounded --list` shows what runs bounded on the host: whose it is, how
long it has left, and how to stop it. If the wrapper itself was killed with
KILL, its workload has lost its watcher. `--list` says so, and
`scripts/bounded --reap` stops what it left.

The workload runs in a session of its own, without the terminal. Ctrl-C stops
it, but it can't prompt on `/dev/tty`, and Ctrl-Z pauses only the wrapper.
Nesting is safe: an inner `scripts/bounded` adds its mark to the outer one's,
so stopping the outer one stops both. Cap memory as well by nesting
`scripts/memory-capped` inside it:
`scripts/bounded --ttl 1800 -- scripts/memory-capped ./probe-loop`.

Three things escape it:

- a process that both left the group and cleared its environment, such as a
  daemon started with `env -i`.
- a setuid or non-dumpable process outside the group, whose environment can't
  be read.
- a connection that dies silently, such as a network drop. Its `sshd-session`
  lives on until SSH's keepalive gives up, so only `--ttl` stops the workload
  in time.

### Process scope isolation

Systemd user scopes receive numeric PIDs in the OS user manager's PID
namespace. Before submitting one, the daemon connects to the fixed
`/run/user/UID/systemd/private` peer and requires its kernel credentials and
exact peer pidfd to match this caller. The pidfd's procfs fdinfo must then name
exactly one PID namespace, ours, read from a procfs whose own view is our
namespace. The manager holds `CAP_WAKE_ALARM`, so ptrace-gated routes such as
`PIDFD_GET_PID_NAMESPACE` or `/proc/PID/ns` are denied to the daemon and cannot
serve as proof. The proof retains the connection and pidfd through the existing
user-bus request. It does not infer the manager's identity from a bus broker, a
nonzero peer PID, a hardcoded namespace inode or a numeric `/proc/PID` lookup.

This relies on the existing trusted OS manager and its well-known user-bus
service routing; it does not protect against a hostile same-user replacement
of those OS services. The request's routing and launch authority are unchanged.
Both namespace reports are read with `openat2` beneath one `/proc` descriptor
verified as procfs, without crossing mounts or magic links. Required enrollment
reads the process's cgroup from that same mount. Scope-dependent tests
assert exact membership when the platform qualifies. Kernel-peer regressions
use private Unix sockets without submitting requests to the OS manager.

See the [kernel pidfd fdinfo format](https://github.com/torvalds/linux/blob/master/fs/pidfs.c)
and [systemd's numeric scope PID handling](https://github.com/systemd/systemd/blob/main/src/core/dbus-scope.c).

#### Hosted peer identity qualification

An older daemon can recognize its hosted peers by ancestry while the holder
lives. A replacement daemon can still recognize a retained Cagents holder.
After the holder exits and the payload reparents, a fresh local socket needs
independent process evidence. The production peer check in
`crates/cagents-os/src/hosted_peer.rs` also recognizes Linux session cgroups.

Run the native probe for [#4624](https://github.com/CarsonBurke/cagents/issues/4624)
from an external user session with access to the OS user manager and Python 3.9 or later:

```sh
/usr/bin/python3 -I -B scripts/qualify-hosted-identity.py
# macOS background user domain
/usr/bin/python3 -I -B scripts/qualify-hosted-identity.py --domain user
# Require the Mac to be at the login screen before testing the background domain.
/usr/bin/python3 -I -B scripts/qualify-hosted-identity.py --domain user --require-no-gui
```

The probe uses a private socket. A payload execs in a new process session and
connects to an observer. A replacement observer binds the same socket path and
takes fresh connections while the owner is live and after the payload reparents. Both observers also query
a peer from an independent shell under the same UID. The Linux probe reads the
cgroup of the kernel-pinned socket peer. The macOS probe holds a kqueue exit
watch on the numeric socket peer during the coalition query and rechecks the
socket PID. The result qualifies the OS mechanisms with stand-ins for the
daemon and payload.

| Environment | Launch | Retained owner and detached payload | External control |
| --- | --- | --- | --- |
| Linux 7.3.6, cgroup v2, systemd 262.2 | User scope before exec | Exact session scope observed on every fresh connection, including after reparenting | Ordinary user unit |
| Same Linux host | Move owner after payload starts | Owner enters the session scope. Existing payload stays in its original unit despite owner migration and reparenting | Same unit as payload |
| Same Linux host | Launch without enrollment | Payload stays in the original unit | Same unit as payload |
| Apple Silicon macOS 26.6.2 (25G83) | Unique launchd job in `gui/UID` with `Aqua`, or `user/UID` with `Background` | Distinct resource coalition observed for both jobs, including on fresh connections after reparenting to PID 1 | Different resource coalition |
| Same Mac | Direct launch without a job | Payload inherits the caller's resource coalition | Same coalition as payload |

**Linux launch paths.** With unified cgroup v2 and a verified user manager,
the PTY keeper, chat helper and native holder confirm their unique
session scope before creating a payload. For direct providers, the daemon
starts a trusted copy of its own image and enrolls that child while it waits
on a private socket. The stage verifies membership and execs the provider in
place, preserving the child PID, process group, pipes and pinned working
directory. The daemon retains the account lease through exec. The provider's
first fork inherits the scope. OOM subdivision can fall back to sharing the
scope if membership remains confirmed.
[Linux cgroup v2](https://docs.kernel.org/admin-guide/cgroup-v2.html) ·
[systemd-run](https://www.freedesktop.org/software/systemd/man/latest/systemd-run.html)

**macOS launchd handoff.** On Apple Silicon macOS 26.6.2 (25G83), the Aqua
and Background jobs authenticated to the first observer with a one-time
startup token. The observer refused a wrong token and a replay. It published the
coalition reported by `PROC_PIDCOALITIONINFO` with the current boot UUID
before acknowledging startup and releasing the payload. The replacement
recovered that record, matched a fresh connection after reparenting to PID 1,
and distinguished it from an ordinary external shell. The token is
scoped to the private fixture and assumes the same-UID trust model below.
Both runs had an active GUI login. A Background session without a GUI login
and older macOS releases remain unverified. [#4686](https://github.com/CarsonBurke/cagents/issues/4686) ·
[XNU coalitions](https://github.com/apple-oss-distributions/xnu/blob/main/doc/observability/coalitions.md) ·
[XNU process query](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/proc_info_private.h)

**macOS socket attribution.** A same-UID external process queued a request,
passed its socket to the job, and exited. While the job held the socket idle,
`LOCAL_PEERPID` still reported the exited process and the exit watch could
not open it. After the job wrote to the socket, the observer read the external
request first and its lifetime-checked coalition query reported the job.
The exit watch covers the process it opens. The socket option reports the
last user, and `LOCAL_PEERTOKEN` looks that PID up when queried. Connect-time
process identity before watch enrollment and authorship on a transferred
socket are both unproved. A change to user-scoped mutation defaults needs separate,
operation-bound authorization. [#5170](https://github.com/CarsonBurke/cagents/issues/5170) ·
[Current XNU socket peer options](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/kern/uipc_usrreq.c#L810-L889) ·
[Big Sur XNU socket peer options](https://github.com/apple-oss-distributions/xnu/blob/xnu-7195.141.2/bsd/kern/uipc_usrreq.c#L728-L798)

**Unavailable containment.** Linux keeps the existing launch path without
a unified cgroup mount, a user manager socket, or kernel support for verifying
the manager in the same PID namespace. An unreachable socket, refused request
or unconfirmed membership stops a launch before payload exec. Fallback launches
lack durable evidence when hosted processes reparent. Before changing defaults
where containment is unavailable, qualify explicit authorization for
user-scoped mutations through a trusted user interaction that binds the
approved operation.

This identity distinguishes processes that stay in their launch boundary. A
same-UID process with access to the OS manager can request a separate launch.
On Linux, a process with the required cgroup migration permissions can also
move existing work. Same-UID control of another process or its files can cross
either boundary. Treat these identities as provenance for daemon admission
within the existing local trust model.

#### macOS mutation authorization qualification

[Issue #5170](https://github.com/CarsonBurke/cagents/issues/5170) tracks how to
authorize user-scoped mutations when the transport cannot establish request
authorship. The standalone LocalAuthentication probe applies an in-memory
fixture operation. It derives the system prompt and the receipt from the same
immutable operation. The native probe evaluates that operation in a fresh
context with Touch ID reuse disabled. Its private callback can apply the
pending request once.
Refusal, timeout and a reply from a previous request leave it unapplied.

From an external, non-root session on the Mac with the Swift toolchain:

```sh
scripts/qualify-macos-authorization.swift --self-test
scripts/qualify-macos-authorization.swift --expect-no-interaction
# In the logged-in desktop's Terminal, with Touch ID enrolled:
scripts/qualify-macos-authorization.swift --expect-cancel
scripts/qualify-macos-authorization.swift --expect-approval
# Repeat immediately after approval in a fresh process.
scripts/qualify-macos-authorization.swift --expect-no-interaction
```

Read the system dialog before responding. For each interactive run, check
that the full text `Archive fixture conversation Alpha` appears in the dialog.
Cancel the first prompt and expect `Applied: none`. Approve the second with
Touch ID and expect `Applied: Archive fixture conversation Alpha`. The
noninteractive run must return `LAError.notInteractive` with no receipt.
Other errors leave the fixture untouched and the interaction check unqualified.
Record the OS build, session, visible reason, interaction and receipt.

On Apple Silicon macOS 26.6.2 (25G83), the self-test passed. Noninteractive
runs in an Aqua launchd job and an external SSH Background session each
returned `LAError.notInteractive` with no receipt. A GUI login was active.
The self-test covers substitution of a different verb or target, reuse for a
second identical request, cancellation and late callbacks.

The remaining evidence is the interactive approval and cancellation, supported
older releases, and a Background session with no GUI login. Before changing
daemon admission, qualify context reuse within the persistent verifier and
verify operation binding for detached work, ambiguous socket provenance and
ordinary external CLI access. The probe evaluates Touch ID. A policy for users without enrolled
biometry needs its own qualification. The OS authenticates the user and
displays the supplied reason. The verifier owns the operation and its lifetime.
[Apple LocalAuthentication](https://developer.apple.com/documentation/localauthentication/lacontext/evaluatepolicy(_:localizedreason:reply:)) ·
[Touch ID reuse](https://developer.apple.com/documentation/localauthentication/lacontext/touchidauthenticationallowablereuseduration)

## Testing

A bare `cargo test` runs only the shared CLI lane: under the default `full`
feature, the `ui` and `host` unit tests are compiled out, and so are the
contracts in the shared library's integration binary that belong to those
lanes.
Cover the boundaries a change touches:

```sh
mise run test:cli     # scripts/cargo-gate test --locked --no-default-features -p cagents -p cagents-cli --all-targets
mise run test:host    # ... -p cagents -p cagents-chat-host -p cagents-terminal-host -p cagents-host --features cagents/host --all-targets
mise run test:ui      # ... --features cagents/ui, --all-targets
mise run test         # all three, in order
```

`test:ui` tests the shared library compiled for the UI and the application
together with the widgets and views. The lane already names the packages, so
arguments narrow targets, not packages; for the application's tests alone, run
`scripts/cargo-gate test --locked -p cagents-ui --all-targets`, for the kit's,
`-p cagents-ui-kit`, for account usage, `-p cagents-ui-accounts`, for the
composer's, `-p cagents-ui-composer`, for the Settings crate's, `-p cagents-ui-settings`, and for the
transcript crate's, `-p cagents-ui-transcript`. `test:host` likewise tests the shared library with `host`,
the daemon's native chat and terminal worker, and the daemon's package; for the daemon's tests alone, run
`scripts/cargo-gate test --locked --no-default-features -p cagents-host --all-targets`.

The cli, host and ui lanes each build the shared library's tests with their
own features. A test module whose code never branches on a feature would run
the same tests in each, so it is declared with
`#[cfg(all(test, not(any(feature = "host", feature = "ui"))))]` and runs only in
`test:cli`. `scripts/check-cli-only-tests` refuses that gate when the module,
its submodules, its tests or any file they include mention a feature, when the
cli lane does not build the module, or when a test module excludes a lane with
any other cfg; `--eligible` lists the `#[cfg(test)]` modules that could take
it. It cannot see a feature branch in code outside the module that the tests
reach through a call, nor a dependency feature only another lane enables (the
ui graph turns on serde_json's `preserve_order`), so keep `#[cfg(test)]` for
tests that depend on either. Test helpers that only such modules use take the
same gate, or the other lanes report them as dead code.

An SSH login has a soft limit of 1024 open files, and whatever it starts, with
`nohup` or `setsid` included, inherits that. A UI test run can exceed it and fail
with `Too many open files`, so run `ulimit -n 65536` first.

The gate prepares matched helpers for HOST tests. The daemon package gets
`cagentsd` with the same test-support features as its tests, plus the `cagents`
CLI that its integration tests drive from the same directory. The native chat
package gets `cagentsd` alone. In checkouts from before native chat moved out of
the shared library, the shared library's `host` tests get `cagentsd` too.
Current `test:lib shared-host` runs build just the shared library's test harness.

The helpers build in the same admitted slot from the same source copy and
Cargo environment. The gate sets `CAGENTS_TEST_RETAINED_ACTOR_HELPER` to Cargo's
exact executable path and preserves any explicit value. Helper builds keep the
test command's target and configuration and use its profile or the test profile
by default. This applies even to a run narrowed to one test, except that
`test:lib -- host` skips them when `STARTS_DAEMON` in `scripts/test-lib` lists
none of the selected tests as starting either program. Add a test's module there
when it starts one: until then it fails when selected by itself, for want of the
helper. `CAGENTS_TEST_HELPER=1` builds the helpers anyway, and `0` skips
them for a command that selects only library tests, with `--lib`; any other
builds them whatever it is set to. A failed helper build stops the command
before the tests run.

The build host gives each offload slot a short, private `TMPDIR` such as
`/run/user/1000/cof/cagents-0`, which the slot's next command clears.
The runtime directory is memory-backed on fw16 and holds one command's
temporary files per slot. If the runtime path is unavailable, private
ownership cannot be verified, or the path is too long or under a home or Git
checkout, the gate refuses to run tests. Give the build host a short, private
`XDG_RUNTIME_DIR` outside those locations. Compile-only commands may use
the slot's own `tmp` under `~/.cache` when the runtime directory is unavailable.

The ordinary HOST command needs no environment setup:

```sh
scripts/cargo-gate test --locked --no-default-features -p cagents -p cagents-chat-host -p cagents-terminal-host -p cagents-host --features cagents/host --all-targets
```

For a local HOST run, with `CAGENTS_BUILD_REMOTE=local`, select an existing
private **disk-backed** base with a short, physical absolute path. Verify its
filesystem with `findmnt -T PATH`; `/tmp`, `/dev/shm` and `XDG_RUNTIME_DIR` can
be RAM-backed. The base and its ancestors must be outside a Git checkout.
A `.git` file, symlink or directory with `HEAD` counts as a marker. An empty
sandbox placeholder is skipped. The base must also be outside the account home reported
by `getent passwd "$(id -u)"`, even when `HOME` points elsewhere: bundled-skill
tests deliberately refuse installation beneath the passwd home. A private `~/.cot` therefore does not qualify.

Use a directory of our own under `/var/tmp`, such as `/var/tmp/ct`, created
with `mkdir -m 700`. `/var/tmp` is disk-backed on fw16; verify it on another
host. Do not borrow another application's tree, and do not change shared
directories or Git markers. The **final** nested Unix
socket path must be shorter than 108 bytes, including fixture suffixes. For
example, `/.tmpXXXXXX/tmp/cagents-codex-<36-byte UUID>/control.sock` adds 79
bytes, so that layout requires a temporary base of at most 28 bytes. Longer
fixture layouts need more room; a short base alone is not proof.

```sh
# Set this only after verifying the base above.
mkdir -p -m 700 /var/tmp/ct
(
    export CAGENTS_BUILD_REMOTE=local
    TMPDIR=$(mktemp -d /var/tmp/ct/tXXXXXX) || exit
    export TMPDIR
    printf 'Fixture root (retain until children settle): %s\n' "$TMPDIR"
    scripts/cargo-gate test --locked --no-default-features -p cagents -p cagents-chat-host -p cagents-terminal-host -p cagents-host --features cagents/host --all-targets
)
```

Keep the temporary root and any separately retained fixture evidence until their
original children have settled;
this recipe deliberately installs no automatic deletion trap. Do not change
socket limits, remove enclosing Git markers or silently select another fixture
root to make a failed preparation pass.

Tests that spawn the retained helper call `retained_fixture::run_isolated()`
first. The helper calls `setsid` and enters its own systemd scope, so killing a
process group or cgroup misses it. `run_isolated()` reruns the exact test as a
worker beneath a private subreaper. When the worker exits, for any reason, the
subreaper kills and reaps every remaining descendant. Only killing the
subreaper itself, for example by the OOM killer, leaves them behind. After a
passing worker it prints how many it killed: a nonzero count means the product
left processes behind. Everything the supervisor, worker and fixture body
write is collected and replayed through libtest's capture, so a failing
fixture's own assertion appears under that test's heading in the lane log.
Only the killed-descendant count also goes straight to stderr; the rest of a
passing test's output appears with `--show-output` or `--nocapture` once the
test finishes. Same-test reexecs that call `env_clear()` must pass
`retained_fixture::owner_env()` through.

Prefer the narrow target that covers the changed contract, for example:

```sh
mise run test:host -- --lib terminal::
mise run test:host -- --test host_contracts terminal_load_contract::
mise run test:ui -- --test ui_contracts session_restore_contract::
```

For focused library tests, `scripts/test-lib` builds one lane's library test
harness and runs exactly the tests you name, through one `scripts/cargo-gate test`
command; `--clippy` also lints the library with its tests, and the lane, once they pass
([lane checks](#feature-boundaries)). The `cli` lane runs the execution tests (`-p cagents-cli`) and
`shared-cli` runs the shared library's tests without host or UI features;
`os`, `os-host` and `os-ui` run the operating-system layer's (`-p cagents-os`)
without features, under `host` and under `ui`. `repository` and `repository-host` run the
GitHub and repository package's (`-p cagents-repository`) without features and
under `host`, `install` the installation's on disk (`-p cagents-install`) and
`stage` the preparation of new versions (`-p cagents-stage`).
The `host` lane runs the daemon's tests (`-p cagents-host`), `chat-host` the
native chat's (`-p cagents-chat-host`), `terminal-host` the terminal worker's
(`-p cagents-terminal-host`), and
`shared-host` the shared library's tests under `--features host`. The
`storage-host` and `storage-ui` lanes test the window database separately under
the host and UI features. The `ui` lane
runs the application's tests (`-p cagents-ui`), `ui-kit`
the widgets' and views' tests (`-p cagents-ui-kit`), `ui-transcript` the chat
pane's rendering leaves' tests (`-p cagents-ui-transcript`), which build
without the application's library and its test harness;
`shared-ui` runs the shared library's tests under `--features ui`:

```sh
scripts/test-lib cli --prefix control::completions::
scripts/test-lib shared-cli search_match::tests::overlapping_occurrences_keep_the_best_boundary_rank
scripts/test-lib host --prefix host::agent_execution:: --test-threads 1
scripts/test-lib chat-host --prefix chat::protocol::claude::
scripts/test-lib terminal-host --prefix terminal::worker::search::
scripts/test-lib shared-host --prefix terminal::
scripts/test-lib ui --profile dev-runtime --prefix app::chat_ui::
scripts/test-lib ui-kit --prefix editor::
scripts/test-lib ui-transcript --prefix chat_ui::markdown::
scripts/test-lib shared-ui --prefix settings::
scripts/test-lib ui --prefix browser::
```

A name or prefix that selects no test fails the command. When the source shows
that there is none, `test-lib` says so before it asks for a build. When only the
built tests can show it, as for a module a macro writes or a feature leaves out,
the rest of the selection runs first.

On glibc Linux (x86-64 or ARM64), run the provider-update contract from a
login shell or a hosted session using this command.

```sh
mise run test:lib -- host --prefix host::provider_update_contract::
```

These Linux tests drive the matched CLI against a private daemon running in the
host test harness. Only the fixture driver and the matched CLI processes it
starts directly act as the synthetic user. A CLI started by the daemon
still needs its own session authority. Provider homes and release files live
under the fixture root. If you supply a standalone
`CAGENTS_TEST_RETAINED_ACTOR_HELPER`, set `CAGENTS_TEST_PROVIDER_CLI` to the
absolute path to its matching CLI.

On Linux, run the 100-chat console capacity contract in the host library
harness from a login shell or a hosted session.

```sh
mise run test:lib -- host --prefix host::agent_console_capacity_contract::
```

The retained-fixture supervisor starts a separate synthetic user worker. Its
matched CLI runs against the worker's private daemon socket, including for
closing the accepted chats and stopping the daemon. The supervisor waits for
all descendants to be reaped before the test returns.

Prefer `test-lib` while iterating on UI library tests.
`mise run test:ui -- --lib MODULE::` builds both the `cagents-ui` and the shared library's test harnesses on
every edit, whatever the filter matches, so an edit to the shared library
recompiles roughly twice as much as `scripts/test-lib ui` does
([#2319](https://github.com/CarsonBurke/cagents/issues/2319)). The two commands
unify the shared library's dependency features differently, because `test:ui`
also selects `cagents` and its dev-dependencies, so the shared library and the
dependencies whose features differ are built once for each command: the first
switch builds that second set, and alternating rebuilds the shared library
both ways. The same holds between `test:ui` and `scripts/test-lib shared-ui`,
which builds the shared library's harness without `test-support`. Keep to one
while iterating.
`test-lib`'s test build does not deny warnings, so finish with `--clippy`. It
leaves out integration tests, the executables' own tests and the tests of the
lane's other packages. After changing any of those, finish with the lane task.

Use actual full test names, or repeat `--prefix MODULE::` for literal module
groups. Prefixes expand to ordinary full names and overlapping selections run
once. The command rejects missing names, duplicate exact names, empty groups,
a harness from another package and ignored-only selections, before any test
runs. An explicitly named ignored test is refused; ignored tests within a
prefix are visibly skipped. Use the existing explicit opt-in workflow for
ignored cases, after satisfying their fixture and authority requirements.

The tests run where the gate runs any other test: on the build host, from the
copy of the checkout that built them, or here after a local build. Tests that
reach repository files through `env!("CARGO_MANIFEST_DIR")`, such as the
`cagents-fixture-workspace` tests that run `scripts/fixture-workspace`, therefore find
them, and each test starts in its package's root, as under `cargo test`. To do
this, `test-lib` makes itself Cargo's runner for the harness
(`target.'cfg(all())'.runner`, which keeps the gate from adding its own). Cargo
starts it with the harness's path; it lists the harness, resolves the selection
to exact names and replaces itself with the harness. Cargo prefers a runner
configured for the exact target, as in `~/.cargo/config.toml`; the first
argument `test-lib` passes after `--` is one only its runner accepts, so with
such a runner the harness fails rather than run the names as loose filters.
Because the gate prepares the HOST helper for a HOST test command that needs it,
`scripts/test-lib host` needs no helper of its own; an explicitly supplied
`CAGENTS_TEST_RETAINED_ACTOR_HELPER` is kept, as above.

The helper fixes `--locked --no-default-features --lib` and the lane's package
and features. Everything else is the gate's: its admission, build host, memory
limit for the tests, stdin (none on the build host), cancellation and exit
status, which is the harness's or that of a refusal (2), as Cargo passes it on.
Cargo's `error: test failed` that follows a refusal belongs to the line
`test-lib:` printed before it. The command runs in a process group of its own,
and a signal sent to `test-lib` goes to that whole group, as a terminal's Ctrl-C
would: built locally, the gate becomes Cargo, which ignores an interrupt while
its tests run and passes no signal on. After a signal, `test-lib` ends only once
the group has, killing what is left after 5 seconds. In a terminal's foreground
job the group gets the terminal, as a shell's job would, so Ctrl-C reaches each
process once, the tests can read the terminal, and Ctrl-Z stops the job and
`test-lib` with it. Set the usual `CARGO_BUILD_JOBS`,
`CARGO_TARGET_DIR` and `CAGENTS_BUILD_LOCK` as needed. Keep sources unchanged
until the command finishes; a harness replaced while it is being listed is
refused.

Run the helper outside `cargo-gate exec`, a parent `flock`, or a coordinator's
held build lease: it refuses inherited admission. The ordinary `cargo-gate test`
commands above remain useful
for integration targets, broader suites and explicit ignored-test workflows.

#### Rust lanes in CI

`.github/workflows/rust.yml` builds, lints and tests the `cli`, `editor`, `ui`,
`host`, `dictate` and `cef` lanes on GitHub's hosted runners, taking no build
slot on fw16. Native evidence and every measurement still need fw16. Each lane
is one job, `Rust LANE`, that runs what `mise run test:LANE`
runs, so it also fails on a warning from the workspace's crates. The `host` lane
runs the daemon's own unit tests beside its other test programs, which take about
as long together. Those tests must not share a port, a fixed path or other machine
state with another program's. The artifact described below has a log for each part,
`test.log` and `test-others.log`. The workspace's crates compile through the build
gate's compiler wrapper, `scripts/cargo-incremental-retry.py`, with its parallel
frontend and its retry on one thread after a crash. The log then has a
`cargo-gate:` note naming the crate. The tests' temporary files are on an ext4
image in memory, where a sync costs nothing.

Nothing runs on a pull request but
[one check that it compiles for a Mac](#whether-a-change-compiles-for-a-mac), which the
landing asks for. Every push to `main` starts two workflows, unless it
changes only guides, the website or the mobile clients, which no lane builds or
reads; `tests/lane_reads.py` holds them to that. `Rust compile`,
`.github/workflows/rust-compile.yml`, says within minutes whether `main` compiles.
`Rust` runs all six lanes beside it and doesn't wait for it. Two runs of `Rust` go at a
time, even and odd by number, so one compiles what landed while the other tests, and
each always finishes. Commits that land meanwhile wait: GitHub keeps only the newest
queued run of each kind, so it tests everything that landed before it. A failure
therefore belongs to one of the commits after the last run that passed.

A lane that doesn't compile fails `Rust` in its build, and the others are tested all
the same, so that a broken `main` still hears of its failed tests. A lane that fails
for warnings alone is tested too.

For each lane `Rust compile` checks and lints every target, then the executable as a
release selects it, which its verdict calls `shipped`. It links no executable and
runs no test, and has its own queue, so it doesn't wait for tests. When it fails,
the issue "Main GitHub sentinel: Rust compile failed" names the errors and
[holds landings](#landing-a-pull-request) into the lanes that fail, while `Rust` may
still be testing an earlier commit. A pass doesn't say that the tests link or pass.

A file under `scripts/` counts only for lanes that build Rust which uses it:
`scripts/script_reads.py` finds the scripts Rust names as a whole string literal,
such as `"scripts/cef-dist"`, with what they import. Each lane runs without the
scripts it isn't known to use, so a test that needs one of those fails. Write the
path as one literal, or name it in that file's `OTHERS`.

To run lanes on a branch before it lands, ask with a pull request's number or a
branch. It uses none of `fw16`, and [a large change is worth it](#landing-a-pull-request):

```sh
scripts/rust-ci request NUMBER
scripts/rust-ci request NUMBER --lanes host
```

It prints the run, which tests the exact head the pull request or branch had,
without merging `main` into it, and runs every lane you name, `ui` and `host` by
default. The branch must already contain this version of the workflow, and can't
be a fork's. A lane that already ran at that head, or is running or queued, isn't
started again: the command names the run and how it ended, with the
`gh run rerun` command for a failed one. The branch's requests for older heads
are cancelled if none of their lanes had started and the new request names them
all. `scripts/land-pr` names what failed.

The jobs branches ask for take turns on 12 of the account's 20 runners, two of which
only check for a Mac. GitHub
gives a free one to any job that waits, not to the one that has waited longest, so
`main`'s lanes would otherwise wait among all of them. The command puts each lane
where the fewest such jobs run or wait, in a concurrency group, and says how many go
first. A branch cut before this has its lanes tested without a place, until you merge
`main` into it.

Some tests pass without checking anything when a tool they need is missing. The
workflow installs those the lanes are known to need, including fish as the login
shell. Nothing else tests `main` in these lanes, so a run of `main` fails when a
test still skipped, found by what it printed; the job's summary and
`verdict.json` name it. A requested run only names it. When you write such a test, have it
print `skipped: ` and the reason, and add its tool to the workflow.

The machines have four cores, and memory for only two of `ui`'s compilers or
three of `host`'s. Cargo's jobserver has a token for each compiler it may start,
and their threads would get none while all of them run. So `scripts/rust-ci` sets
`CAGENTS_COMPILER_TOKENS`, with which `scripts/cargo-incremental-retry.py` gives
each workspace crate's compiler a jobserver of its own. They don't share one: a
compiler can keep a token when it ends, and rustc 1.93 emptied a shared pool within
minutes. `ui`'s build still swaps, and zswap keeps most of that compressed in memory.
The swap step's log says whether zswap is on, and the build's `rust-ci: memory:`
line the least memory available, the most swap used and the most zswap held.

If GitHub loses `ui`'s machines again, first set `COMPILER_TOKENS` in
`scripts/rust-ci` to `0`, which leaves the compilers Cargo's jobserver as before. If
that doesn't stop it, take zswap's settings and the `sysctl` after them out of
"Add swap for the UI build" in `.github/workflows/rust.yml`, with their test.

A failed job's summary names the compiler errors and failed tests. Its
`rust-LANE-ATTEMPT` artifact, kept for three days, holds the whole logs and
`verdict.json`, whose fields `scripts/rust-ci --help` describes. The jobs have a
read-only token and no secrets. Those of `main` wait only for a runner, which they
share with releases, Pages and the script contracts.

A lane starts from what `main`'s last run of it built, so Cargo compiles only what
changed since. Each run of `main` keeps its target directory as an artifact for
a day, `rust-warm-LANE`; a branch's run keeps none, so no branch can put
anything into another's build. `Rust compile` keeps its own, `rust-warm-compile-LANE`. Cargo goes by the files' times, which a new checkout
doesn't have: `scripts/warm_target.py` gives each file the time its content first
appeared in that chain of runs. Cargo can't see a change to the machine's own
libraries, or a `m/mod.rs` added beside `m.rs`, so once a day a run of `main` builds everything again. When the output
is missing or can't be read, the lane does too; its "Start from main's build
output" step says which it was. To rule the warm start out as the cause of a
failure, delete the repository's `rust-warm-LANE` or `rust-warm-compile-LANE`
artifacts and run the lane again.

#### Whether a change compiles for a Mac

Code that only a Mac compiles, or that stops compiling only there, looks fine in every
Linux lane, and a release then stops when its Mac build does. `Rust for a Mac`,
`.github/workflows/rust-macos.yml`, finds it before the landing. One Linux runner
compiles what a release ships of the `cli`, `host` and `ui` lanes for Apple Silicon, as
`mise run check:macos:LANE -- --lib --bins` does on `fw16`, but without Clippy. It leaves
lints, warnings and tests' code, which stop no release, to the main build sentinel.

`scripts/land-pr NUMBER --dry-run` starts it at the branch's head when the change touches
one of those lanes, and says on its next run what came of it. From what `main`'s last
run built, compiling takes half a minute for a change to the app or the daemon alone and
four minutes for one to the crate they share, after about a minute of setup; from nothing
it takes six. The branch needs this version of the workflow, so merge `main` into an
older one. A newer head's run replaces an older one's. What was found, and when it stops
the landing, is under [Landing a pull request](#landing-a-pull-request).

Each push to `main` runs it too, only to leave its output, `rust-warm-macos`: the sentinel
is what reports `main`.

#### Script contracts

GitHub's script contracts run the Python suites listed in
`scripts/script-contracts` on pushes to `main`, and on no pull request. As
with the Rust lanes, a started run finishes and one queued run covers every push
made meanwhile. Every job checks out the pushed commit, so the suite list and
the files it tests always come from the same tree. A push runs the suites that
[what changed](#which-suites-a-change-runs) since the last run that passed can
affect, usually a few seconds' worth. The first job plans them, five at once in
each job, and makes the source checks: it refuses missing, symlinked or unlisted
suites, scripts a suite loads undeclared and shell syntax errors, then checks
formatting and the protocol contract, before its suites start. Up to three more
jobs start after it when the plan has more than one job's work, and no more than
that, since everything the account runs shares its 20 hosted runners. The Daily
script contracts workflow runs every suite once a day, for what the choice can't
see, or by hand: `gh workflow run script-contracts-daily.yml`. GitHub leaves out
some of the runs it is to start each day, so the main build sentinel starts one
of this workflow's or of macOS behavior's that is an hour late.

The plan packs the suites by how long each took on a hosted runner, recorded
in `scripts/script-contracts-durations.json`, and splits a suite longer than
`SHARD_SECONDS` into shards that partition its tests, each with its own
recorded duration, so a full run takes about as long as its first job and the
slowest of the others. A suite shares its runner with four others, which may be its own shards, so its
tests must keep files, ports and home directories in places of their own, and
must not count processes or files that they did not make.

##### Which suites a change runs

`run --base origin/main` runs the suites a branch's commits can affect, before it
lands: those whose own file it changes, and those that declare a changed file. It
adds the source checks' own suites that load one. `plan --base REF` lists the
same choice, and `scripts/land-pr`'s dry run names it with the time it takes. `main` chooses alike, by what changed since the commit that last
passed; the plan step's log names it. A suite declares the files it
tests or reads as `sources`, or as `reads` globs when there are too many to
list. A check that only looks through the whole tree, such as the credential
guard, gives it as `scans`, which select the suite but don't count as declaring
the file. The plan has every suite when the change edits what runs them (the
script, the workflow or its setup action), or a file that no suite declares and
that isn't in `UNREAD`: the Rust, mobile and website trees, `tests/fixtures/`
and Markdown, which suites read only where they say so, and `UNTESTED`, the
scripts no suite runs. When only suites' entries change in the script, it has
the suites with a new or edited entry, and those that read the script, instead.

Declarations stay complete because a suite fails when it opens, imports, links
to or starts a tracked file that it doesn't declare, wherever it runs, and names
the file. What this can't see is a file that a program started by the suite
reads, one that Git reads from the repository's history, one the suite only
lists or checks for, and a script it starts by a relative path other than as the
program or its first operand, or without `subprocess`. A change to such a file
alone leaves the suite out until the day's run of them all. When a suite starts a script that loads another,
declare both. `verify` refuses a glob that matches no file.

`verify` also names the scripts that a suite loads undeclared, without running
it, so you see most omissions in seconds. It follows the suite's imports and its
calls to `scripts/script_loader.py`, `runpy.run_path` and
`spec_from_file_location`, and then those of each script loaded, where the
source spells the path out in one of the usual ways. In a loaded script it counts what loading runs: an
import inside a function that loading doesn't call may never happen. Such an
import, a path worked out as the suite runs and a file opened as data are found
only by running the suite.

`verify` also refuses Python in `scripts/`, `tests/` or `packaging/` that uses a
name nothing in its file defines or imports, which otherwise fails only when that
line runs. Two changes that are each right alone can leave one so: one removes an
import that the other's new test uses. Where code run by `exec` defines it, mark the line `# noqa: F821`.
`scripts/land-pr` runs `verify` on the merged tree before each landing.

Run the same steps locally:

```sh
mise run test:scripts                       # verify, then every group of suites
mise run test:scripts --base origin/main    # what this branch's commits affect
mise run test:scripts tooling               # one group
mise run test:scripts --units '[["native evidence", "2/6"]]' # what one CI job ran
mise run ci                                 # with formatting and the protocol checks
python3 -I -B scripts/script-contracts plan # what each CI job runs
python3 -I -B scripts/script-contracts plan --base origin/main # for this branch's commits
```

The groups in `scripts/script-contracts` are for running related suites
together locally; CI ignores them. Each CI job's log names its units in the
`UNITS` of its run step. Locally, suites run one at a time;
`scripts/script-contracts run --workers N` runs N at once, as CI does, and
reports each as it ends.

Locally, each suite prints one line, starting with its name as it begins, such
as `doctor ... ok (10 tests, 1.1s)`. A suite that fails, or is interrupted,
ends its line with `FAIL (exit N)` or `INTERRUPTED` and is followed by its
whole output. `mise run test:scripts --verbose tooling` (or
`scripts/script-contracts run --verbose JOB`) prints what CI's log records
instead: every test by name, the slowest five with their times, and the
SHA-256 of each file the suite tests.
GitHub Actions runs verbose by default.

A new `tests/` file that imports `unittest` must be added to a group, or to
`UNSCHEDULED` when CI deliberately does not run it; `verify` refuses it
otherwise. A suite without a recorded duration plans as a short one. When
suites are added or their running time changes much, record the durations of
a full run, such as a Daily script contracts run's, and commit the file. Given several runs'
logs, it averages them, since a hosted runner's speed varies by a tenth or
more from run to run:

```sh
gh run view RUN_ID --log -R CarsonBurke/cagents | python3 -I -B scripts/script-contracts durations
```

`verify` refuses a recorded duration whose suite no longer exists.

The selected IPC source contract can be checked without compiling Rust:

```sh
mise run check:protocol                 # against the merge base with origin/main
mise run check:protocol --base REF
scripts/check-protocol-contract         # the current snapshot only
python3 -I -B tests/protocol_contract.py -v
```

`check:protocol` also runs `scripts/check-older-clients` and
`scripts/check-update-sources`, as CI does.

It covers `ClientRequest`, `ServerMessage` and `ServerResponse` in
`src/terminal/ipc.rs`, `Provider` in `src/agent.rs`, and `Run`, `Summary` and
`Reply` in `src/agent_execution.rs`. Ordered fields, variants, types, relevant
attributes and discriminants are recorded as Rust tokens; comments, formatting,
runtime methods and standard nonserialization derives do not change the record.
This partial contract covers the parallel protocol-number collisions reported
in #2119. It is a source guard, not a serializer schema or a wire fingerprint.

### Adding an optional daemon IPC operation

Use a named capability for an additive request and reply, following
the workspace-sequence read in `src/control/named_client.rs` and
`crates/cagents-host/src/host/client/named.rs`. A plain ControlClient Connect
offers its supported names and the daemon returns their intersection. An
older peer ignores the offer and responds with the original Connected frame. The answer applies to
that connection. Terminal-resume and pre-298 update-source handshakes use the
baseline path. An update source from protocol 298 onward can negotiate
`update.interruption_impact.v1` so the updater checks each stop target without
rereading every paired terminal. The updater still checks the full inventory
at the start of each interruption pass, if the generation changes, and before
preparation. It can negotiate `chat.reopens.v1` too, which tells the source
that the person can resume the chat the update closes, so its schedule stays.

Name the capability after the operation and include a revision, such as
`workspace.sequence.named.v1`. Check the negotiated name before sending.
The daemon checks it before dispatch and uses its ordinary proof and
authorization checks. Use the named framing for the request and correlated
reply, retaining an existing baseline fallback if the caller has one.
Advertise a name only on readers that can handle it. An unsolicited extension
needs its own subscription and a delivery gate before it can reach an
unnegotiated connection. A stream handoff must preserve the negotiated state
for any capabilities its new owner uses.

Keep each feature's payload independent of other features' layouts. Use the
operation's shared request and reply types in the client, daemon and fixture.
Record one framed request and reply in
`tests/fixtures/wire-formats/capabilities/<feature>.json` and verify the
bytes in Rust. An operation with several kinds of request or reply records one
of each, as `requests` or `responses`. List it in
`src/terminal/ipc/wire_contract/tests/operations.rs`, which records the shape of
its request and reply types in `tests/fixtures/wire-formats/operations/` with
`CAGENTS_RECORD_WIRE_FORMAT=1` and refuses a later change. Exercise the operation with and without a successful
negotiation. Give an incompatible revision its own name and recording.
Additive features leave `PROTOCOL_VERSION`, the numeric snapshots,
`proven_at` and the update-source lists alone.

Between two releases the newer side speaks the older one's number. A daemon
serves every client from `OLDEST_PROTOCOL` on in the client's. A daemon that
refuses a newer greeting says its own number and reads another greeting on the
same connection, and a client that still speaks that number greets once more in
it (`Greeting` in `src/terminal/ipc/client_session.rs`) and goes on in it, so
use the connection's number (`ControlClient::protocol`, `FrameCodec::protocol`)
rather than `PROTOCOL_VERSION` for whatever is sent on a connection. A request,
reply or notification is only ever added by name, never as a variant of a
baseline enum. A field added to a baseline type is left out for an
older peer and read as absent from one (`OMITTED_FIELDS` and `DECODED_WITHOUT`
in `src/terminal/ipc/wire_contract.rs`), and a variant added to a nested enum is
sent to it as one it knows. `every_protocol_in_the_range_is_read_in_both_directions`
checks this. A named operation's payload is the same in every protocol. Raise
`OLDEST_PROTOCOL` along with `PROTOCOL_VERSION` only while no release speaks it.

A change to the baseline takes a fresh `PROTOCOL_VERSION`. Run
`scripts/check-protocol-contract --record`, record the numeric wire format,
re-prove older clients, and qualify or retire the previous baseline. Preserve
recordings required by the published and qualified update sources. When
working beside a PR that already took a number under the earlier rule,
preserve its artifacts until it lands or its author migrates it.

`scripts/land-pr` compares a pull request's merge with the `main` it lands on, and
script CI compares a main push with the revision it replaced, fetching that exact
object if the checkout is shallow. The guard refuses changed
or deleted base snapshots and unbumped selected declarations relative to that
base, including its first adoption before snapshots existed. A missing base
fails explicitly. A local check without `--base-ref` confirms the current
snapshot only; it does not establish historical immutability.

The number never goes back, with one exception: a number `main` took by mistake
that no released or installed build speaks. The pull request that withdraws it
restores every file the raise changed except the number's snapshot, which stays,
and lists the number in `WITHDRAWN` in `scripts/check-protocol-contract`. No
later contract can take that number again; the next raise also lists it in
`RETIRED_SOURCES` in `src/update/source.rs`, or `scripts/check-update-sources`
fails. Land the withdrawal with `scripts/land-pr --own-version`, since `main`'s
guard doesn't list the number yet, and `--allow-restore`, since it reverts.

The guard selects by declaration name; it does not resolve modules, imported
types or aliases, expand macros, evaluate enclosing-module `cfg` or numeric
expressions, or inspect custom serializers, dependency changes
and semantic compatibility rules. Changes outside these seven declarations
still need protocol review and, where applicable, a version bump. Two divergent
branches cannot detect one another before comparison or merge. Which
protocols live updates start from is a separate decision, recorded in
`RELEASED_SOURCES` and enforced by `scripts/check-update-sources`.

`mise run check:bundled` reads the append-only hash list of each bundled asset,
such as `BUNDLED` for `assets/skills/cagents/SKILL.md` in
`src/agent_execution/bundled.rs`, and fails unless the current file's SHA-256
is its last entry; the message names the hash to append. A Rust test checks
the same, but this answers in seconds and runs on every pull request.

The four named-tree reconciliation contracts share their cases between the root
UI target and a focused workspace package. For edits confined to vendored
iced-core tree reconciliation, run the focused package first:

```sh
scripts/cargo-gate test --locked -p cagents-iced-contracts
```

The same package checks that a rebuilt named widget keeps the native
accessibility ID it already published, so an assistive-technology action
queued before the rebuild still reaches it.

The package uses the UI's exact iced-core Git revision; the root Cargo patch
resolves both targets to `vendor/iced-core`, with the production `a11y` Id
implementation. It compiles without the application, libcosmic renderer, or
native UI runtime. The cases do not render; the isolated harness uses an
uninhabited renderer. Retain validation through the UI's concrete renderer when
changing the tree contract or UI integration:

```sh
scripts/cargo-gate test --locked --no-default-features -p cagents --features ui --test shared_contracts iced_tree_reconciliation::
```

The vendored cosmic-text `wrapped_ellipsis` and `richtext_layout` regressions run
through the workspace member package `cagents-cosmic-text-contracts` (`mise run test:contracts`). Cargo
refuses to test a crate under the workspace that is not a member. The vendored
renderer, `iced_wgpu`, has unit tests of its own, so it is a member itself.

### Integration test binaries

Every integration test target is a binary of its own that links the workspace
libraries, so each package keeps its contracts in one target, a directory
whose `main.rs` declares one module per contract: `tests/shared_contracts` for
the shared library, `crates/cagents-cli/tests/cli_contracts`,
`crates/cagents-host/tests/host_contracts`,
`crates/cagents-source-control/tests/source_control_contracts` and
`crates/cagents-ui/tests/ui_contracts`. A shared library contract that belongs
to some lanes says so with its own `#![cfg(...)]`, such as
`#![cfg(feature = "host")]`, rather than with `required-features`, so each lane
builds that one binary. Add a contract as a module there, with its support
modules declared once in `main.rs`. Name one contract's tests by its module:

```sh
mise run test:cli -- --test cli_contracts installer_guard_contract::
```

Libtest names a test by its module path, so a test that runs itself again in a
child harness with `--exact` names itself with `test_name!(function)`, from
`tests/support/test_name.rs`, instead of a string. Contracts in one binary run
in parallel with one another, as tests within a contract always have; one that
needs the process to itself runs its body in such a child.

A target stays separate only when the process is part of what it tests:
`tests/latency_disabled.rs` installs a counting global allocator, and
`crates/cagents-cli/tests/version_stamp_contract.rs` stamps the process's
version from a constructor before `main`. The opt-in
`codex_continuity_qualification`, which needs a real Codex executable, is
built only with the host's `qualification` feature ([qualifying a Codex
version](daemon.md#native-provider-continuity)); `check:host` enables it so
the target keeps compiling.

The UI lane runs `repository_scale_contract` on Linux. It stages,
unstages and discards a literal pathspec payload above 2 MiB through the local
Git implementation shared with the host lane. When changing repository
mutations or pathspec handling, run the contract directly.

```sh
mise run test:ui -- --test source_control_contracts repository_scale_contract::
```

Run `mise run fmt:check` (`scripts/check-format`) after Rust edits, or
`mise run fmt` to rewrite the same files: those changed since the merge base with
`origin/main`, committed or not, and new ones. Each is formatted alone, so a
change to a `lib.rs` doesn't bring its whole crate. Vendored files are left out.
Without an `origin/main`, or when the change touches the toolchain or rustfmt's
configuration, the whole workspace is taken.

`-- --all` takes the whole workspace, as GitHub does on `main`. It runs
`cargo fmt --check` for Cargo roots and directly checks `src/modules.rs` and
nested Rust-source `include!` fragments, which rustfmt does not discover through
macro expansion.
Both stages report their diagnostics and any failure makes the command fail;
the check never rewrites source or formats vendored packages. When adding a
Rust-source `include!`, update the explicit list in the script. Its lightweight
regression is `python3 tests/check_format.py` (mocked command routing and bounded
real-rustfmt fixtures, with no Cargo/application build). Set
`CHECK_FORMAT_CARGO_FIXTURE=1` for the additional dependency-free temporary Cargo
fixture; this still runs only `cargo fmt`, with no application build.

The explicit-source stage can reuse a successful check only when its source,
configuration, environment and formatter inputs match. Each invocation reads
formatter binaries and libraries once, then reopens them and checks their full
file identity before reusing those digests for its second snapshot. No tool
digest or file-metadata shortcut is retained between invocations. Unverifiable
inputs run the ordinary formatter instead.

For UI changes, launch the real UI with
the runner and exercise the changed path. For browser or feature-boundary
changes, verify `check:isolation`, `test:ui`, `test:cef`, and the
unavailable-browser fallback path. Performance
workloads are described in [Performance](performance.md).

## Output agents read

Agents run this repository's scripts and the `cagents` CLI far more often than
people do, and pay for every token of output in context and money. Measure
output in BPE tokens, not bytes. Under `o200k_base`, prose runs about 4.7 bytes
a token, but a UUID or commit hash about 2 and compact JSON about 2.7; an
absolute path is cheap per byte but long, and costly when repeated on every
row. `scripts/output-tokens` counts them:

```sh
scripts/output-tokens -- scripts/gh-pr-status 2900 -R CarsonBurke/cagents --json
cagents ls --json | scripts/output-tokens        # count standard input instead
scripts/output-tokens --json --show -- mise run check:cli   # pass the output through too
```

It runs the command and prints one line, such as `412 tokens, 1650 bytes
(stdout 398/1580, stderr 14/70), exit 0`: the total and, when the command wrote
to standard error, each stream's tokens and bytes. It exits with the command's
status, even when counting fails, which it reports on standard error; counting
standard input exits 125 when counting fails. `--show` passes the output
through as it arrives. The count uses OpenAI's
`o200k_base` encoding through tiktoken. No public tokenizer matches every
agent's, so compare outputs under one encoding rather than reading the numbers
as a bill; `--encoding cl100k_base` selects another. It imports tiktoken when
the current Python has it, and otherwise runs `uv run --offline` with the
pinned tiktoken, going online only when uv's cache lacks it. The first use
downloads what is missing: the package into uv's cache, for an environment
built on `/usr/bin/python3`, and the vocabulary into `TIKTOKEN_CACHE_DIR` (default
`~/.cache/tiktoken`), where tiktoken checks its hash. Later counts need no
network or API key.

Print what the caller needs to decide its next step, and put the rest behind a
flag:

- Say nothing on success beyond the result; keep progress, banners and
  repeated status lines off the success path.
- List only what needs attention, such as failed checks, and count the rest.
- Bound a listing's default text to a page: at most `budget::DEFAULT_ROWS`
  rows, those that need attention first, each on one line of
  `budget::line_width()` columns, then a `budget::more` line counting what
  was left out and a hint naming the flag that shows it (`--limit 0`, a
  cursor or a narrower scope). Pin the default output of a large fixture in
  a test, as `cagents ls` does.
- Show an ID by a prefix that is unique where it is shown, and a path relative
  to the checkout, unless the caller passes it on to something that needs it
  whole.
- Keep `--json` complete for what callers decide on, without bulk such as
  per-item URLs and timestamps nobody reads. Before changing a shape, find its
  callers with `git grep` and update them and their tests.

## Shared GitHub traffic

Use the shared, on-demand status cache instead of a watcher per agent:

```sh
scripts/gh-pr-status 1234 -R CarsonBurke/cagents --json
```

The repository entry point works even when the installed CLI has no `gh`
subcommand. It pins the local `origin/main` commit without fetching, then one
background builder uses `scripts/cargo-gate` to build the CLI in a private
snapshot under `.worktrees/`. The executable and build records live under
`$(git rev-parse --git-common-dir)/gh-pr-status/`; no installed executable or
shell PATH changes. GitHub/status, CLI dispatch, process/locking and
Cargo/toolchain input changes invalidate the executable; unrelated app and documentation commits do
not. A failed build is retried on demand after ten minutes, rather than once
per caller. Its `build.log` records failures. `--source-ref HEAD` qualifies a
candidate deliberately; normal agent reads use the default `origin/main`.

When `origin/main` moves to a commit that needs a new CLI, reads keep going
through the CLI built for the nearest earlier `origin/main` commit while the
new one builds, or while its build keeps failing, so CI and review state stay
known. Only builds made while their revision was `origin/main` count: a
branch qualified with `--source-ref` and later merged never stands in for
main. A successful main build removes the earlier main builds and leaves
candidate builds alone.

The command falls back to at most one REST `GET /repos/OWNER/REPO/pulls/NUMBER`
when no CLI can answer: a cold cache with no earlier main build, a
`--source-ref` candidate still building, or a cached CLI that cannot start. It uses the same private
credential-scoped cache, per-PR flight and host cooldowns as the built CLI.
The fallback reports PR/head/merge state; **CI and review decision are unknown**
(`checks_state=null`, `checks_complete=false`, `reviewDecision=null`), with an
explicit `limitations` entry. It never adds checks/review requests. Failed
reads are cached too; actual `Retry-After` and primary reset deadlines prevent
further reads without delaying unrelated API resources. REST primary deadlines
remain separate from GraphQL deadlines, including when the cached CLI takes
over. Budget-lock contention returns promptly with a stale/error result; if a
response's host-wide cooldown could not be saved, its PR-specific deadline is
retained and the error reports that limitation. A running CLI's GitHub
error does not trigger REST fallback. Concurrent callers of an in-progress
fallback return a stale/error result instead of sending another request.

Once the cached CLI is available, it requires an explicit repository, needs
no daemon, and reads PR, head, CI, review and merge state in one GraphQL
request. Local callers with the same gh credential context share one refresh
per PR every 120 seconds;
when nobody reads it, it makes no requests. Check `data.stale`, `data.error`,
`data.retry_at` and `data.snapshot.pull_request.headRefOid` before acting.
A failed refresh exits nonzero and labels any retained snapshot stale.
Exit zero confirms a readable snapshot; inspect `checks_state` to decide
whether CI passed, failed or is pending.
For GraphQL snapshots, the aggregate check state covers all contexts;
`checks_complete=false` means the displayed context list stops at 100.
A cancelled check that a later run of the same workflow, event and name
replaced is left out. GitHub's own aggregate stays `FAILURE` over it, so when
the list is complete `checks_state` says what the remaining checks come to.
If they all passed it is `SUCCESS` only while `mergeStateStatus` is `CLEAN`,
`HAS_HOOKS` or `UNSTABLE`; otherwise a required check may never have reported,
and it is `PENDING`. `mergeStateStatus` is GitHub's own and can still say
`UNSTABLE`.
Passing checks are counted in `checks_passed` rather than listed: `checks`
holds only the contexts that are running or have not passed, each with its
name, state and link (`detailsUrl`, or `targetUrl` and `description`), and
none with timestamps. Without `--json`, the `Checks:` line gives the same count
and the other checks are listed, a finished one with its link.
REST bootstrap snapshots have no check aggregate. The CLI keeps serving one
for the rest of its two-minute interval, labeled `source: "rest-bootstrap"`.
GitHub's REST answer has `mergeable: null` while it computes mergeability
after a push, which the snapshot reports as `UNKNOWN`. No reported checks means unknown, not passing. Enterprise repositories also accept `--hostname HOST`.

GitHub takes a few seconds after a push to show the new head. A read in that
window, yours or another agent's, publishes the previous head, and every
caller is then served that snapshot as fresh (`stale: false`) until its
`retry_at`: two minutes after that read, not after the read before it. After
pushing, name the head you pushed:

```sh
scripts/gh-pr-status 1234 -R CarsonBurke/cagents --json --expect-head "$(git rev-parse HEAD)"
```

While the snapshot shows another head, the report has `stale: true`,
`expected_head` and a `data.limitations` entry naming both heads, and the
command exits 5; read again after `retry_at`. If a read after `retry_at`
still shows another head, the PR shows a head other than yours: confirm your
push landed (`git ls-remote origin BRANCH`) and check the head it shows rather
than reading again. A failed refresh, or a report that shows no head, exits 4.
The check is local: it sends no request and leaves the shared cache as it is.
`--expect-head` needs `--json` and a full commit SHA.

While GraphQL is in a primary cooldown of its own and REST (`core`) is not,
the CLI reads through REST instead of waiting for the GraphQL reset: `pulls/N`
for head and merge state, then `check-runs`, `check-suites` and `status` for
that head, one page of 100 each. That is still the PR's one shared read in its
two-minute interval; a request that fails, or whose headers spend the quota or
ask for a pause, ends it with nothing published and no retry. Its pause is
recorded for its resource, so a GraphQL reset never delays REST, and a read
with both paused waits for the earlier one. These snapshots carry
`transport: "rest"`, and `data.limitations` says the review decision is
unknown; `reviewDecision` is null. REST has no aggregate, so the CLI derives
`checks_state` itself: `FAILURE` when any context failed, or a GitHub Actions
workflow failed before creating any job; `SUCCESS` only when every list is complete, every listed context
passed and every workflow has finished; `PENDING` otherwise, including when a
list has more than 100 entries (`checks_complete=false`) or a workflow has not
yet created its check runs; and null when nothing at all was reported. Suites
that installed apps leave queued with no check runs are ignored, as GitHub's
own pages ignore them. A finished suite with check runs is judged by its runs,
each the latest of its name, so a cancelled run that was rerun does not fail
CI. Cache entries an earlier CLI paused until the GraphQL reset give way to
this choice once their two-minute interval has passed.

`cagents gh issue-status N... -R OWNER/REPO [--json]` says of many issues and
pull requests at once whether each is finished, and by what
([user guide](user-guide.md#check-which-issues-are-finished)). It asks 50 numbers
a request through GraphQL, for one point, and shares its answers in the same
private state directory: one file and one flight per repository and credential
context, each number read at most every 120 seconds. It keeps to the host
cooldowns above, but has no REST fallback, because REST needs a request or more
per issue: while GraphQL is limited its numbers are `unknown` until `retry_at`.
Exit 0 means that GitHub answered for every number, and 4 that at least one is
unknown. The daemon can call the same read, `github::issue_status::read`.

To clear bootstrap artifacts, first ensure no status command or builder is
running. Remove the inactive `.worktrees/gh-pr-status-build` worktree (and any
legacy `gh-pr-status-*` worktrees) with `git worktree remove`, then remove the
`gh-pr-status/` directory under the Git common dir.
This leaves the user-state status cache intact. Offline bootstrap/concurrency
coverage runs with `/usr/bin/python3 -B tests/gh-pr-status.py -v` and builds no
Rust or live GitHub requests. To include interoperability checks with an
already gated CLI, set `GH_PR_STATUS_TEST_CLI=/absolute/path/to/cagents` for
that test command; it still uses isolated state and fake GitHub responses.

The app and Ceditor share a resumable review-request scan per repository and
credential context. A settled scan waits 60 seconds, and continuation pages
wait at least six seconds. Background monitoring still serves desktop review
alerts; hidden inspector and review panes retain their existing visibility
guards. Private snapshots and resource-aware cooldowns live under
`${XDG_STATE_HOME:-~/.local/state}/cagents/github-status`. Token environment
and gh account/configuration changes select another cache. Rotating a keyring
secret without changing its account/configuration is not detected locally.
Status readers and the REST fallback share a daily sweep that expires generated
snapshots and retry records after 30 days without a write. An active cooldown,
the requested key, or a publication in progress keeps its records. Stable
empty lock files remain so concurrent readers and older CLIs can share a flight.

To measure a repository agent shell without generating additional requests,
opt that shell into observation explicitly:

```sh
scripts/gh-observe run --real /usr/bin/gh -- bash
# Optional HTTP header/cost profiling for supported JSON operations:
scripts/gh-observe run --http --real /usr/bin/gh -- bash
# Exit that child shell to end observation; the parent PATH is unchanged.
scripts/gh-observe report --since 2026-11-09T23:31:00+00:00 \
    --until 2026-11-10T00:01:00+00:00 > github-traffic.json
```

The observer is measurement only. It never admits, queues, retries or defers
GitHub commands, even when legacy coordination files or environment settings
exist. Request headers are logged as evidence, not used to delay another
request. Do not install it into `~/.local/bin`, change a login shell's PATH,
or route the running app or other projects through it. A child process outside
the selected repository/worktrees executes the real gh without observation.
The passive runtime stays under that repository's Git common directory so
background descendants can keep resolving gh after the launcher exits; only
the opted-in child environment places it on PATH.

The daily JSONL logs are private files under
`${XDG_STATE_HOME:-~/.local/state}/cagents/gh-observe`. They record timestamps,
caller process ancestry/session IDs, subcommands, GraphQL operation shapes,
invocation metadata and, when `--http` supports the operation, HTTP status,
duration and allowlisted rate-limit headers. Credentials,
arguments, GraphQL variables and response bodies are discarded. Operation
names and endpoint paths can identify private repositories. Keep raw logs local
and publish only the needed aggregates. The first recorded event of each UTC
day removes daily logs outside the latest 30 UTC calendar days. Reports
written to files outside the log directory keep their own lifetime.

Normal observation execs the real gh with its original arguments, environment,
stdin, stdout, stderr and exit status; it does not enable HTTP debug or filter
output. Logging/setup failures pass through to the real command.

`--http` explicitly enables HTTP metadata profiling only for supported JSON
operations. Raw REST API bodies, diffs, logs, downloads and unknown operations
remain invocation-only and do not enable debug output. The profiler filters
injected debug and never prints request/response bodies. Unexpected opaque or
unframed responses are conservatively suppressed, including ambiguous stderr
inside such dumps, rather than exposed as diagnostics; treat them as coverage
gaps. Explicit debug and interactive stderr retain their original behavior and
also log invocations only. Absolute gh paths, other hosts, connectors and Git's
own HTTPS traffic bypass observation.

Exact GraphQL primary cost is reported only when the original query asks
`rateLimit { cost }`; quota headers are cumulative, so their deltas cannot be
attributed to one concurrent caller. Secondary point estimates use GitHub's
published defaults and are separate from primary cost. Set
`CAGENTS_GH_OBSERVE=0` to bypass observation inside an opted-in shell.

Content serialization is separate from observation. Invoke it only when
intentionally serializing selected writes; it never installs a wrapper or
activates global state:

```sh
scripts/gh-coordinate.py --real /usr/bin/gh --wait 30 -- \
    pr comment 1234 -R CarsonBurke/cagents --body-file comment.txt
```

Only the documented allowlist of PR/issue content commands acquires a slot.
Reads, local helpers and unsupported commands execute immediately. Selected
writes must identify their repository explicitly, share state only through
that repository's Git common directory, and start at least eight seconds apart.
Waiting is bounded; `--wait 0` refuses a busy slot immediately with exit 75 and
`cagents-gh: deferred`, before starting gh. Callers setting
`CAGENTS_GH_NONBLOCKING=1` always use immediate refusal, including when a
positive `--wait` was supplied. A started mutation is never retried
or timed out by the helper. It does not read response headers, transfer
cooldowns between requests, or apply a GraphQL reset to REST. One gh command
may create multiple contents, and independent repositories do not share this
slot; this is not enforcement of an account-wide GitHub quota.

### Testing ready pull requests together

Nothing has to pass before it lands beyond what [`scripts/land-pr`](#landing-a-pull-request)
checks. When changes are worth trying together first, or need one After build
between them, name the pull requests or local branches:

```sh
scripts/merge-train 1234 1240 my-local-branch --evidence ~/.local/state/cev/train
```

It merges them onto the current `origin/main`, checks that union out in
`.worktrees/merge-train`, and runs `mise run test:LANE` once for every lane they
reach. It lands nothing and never pushes the union. One train runs at a time.

One that conflicts is left out, naming the files and which of the others edit
them. `--merge-only` stops there, which takes seconds and compiles nothing. The
report lists the exact head tested for each change, the result of each lane it
reaches and, for a failure, which of the changes edit the files concerned. That
is a place to look, not a verdict. Leave the worktree alone while lanes run: a
lane reads its sources when its turn comes, and none counts if they changed.

`--evidence TASK` also builds the union as that task's after side. One command
then captures [every change's pictures](#pictures-for-several-changes) from it:

```sh
scripts/evidence-batch run b7 1234 1240 --after UNION --after-from train
```

Logs stay in `.git/merge-train/UNION/`. Offline coverage:
`python3 -I -B tests/merge_train.py`.

### Landing a pull request

Land a PR once an independent reviewer approves its exact final head, having read
its Rust as the compiler would. Smaller findings can follow in another PR. There
is no CI to wait for and no build to make: `main` is compiled and tested
[after it lands](#watching-main-after-merges), and the author follows up there.
Compile first, with one narrow check or test, only a data migration, a change that
deletes or rewrites a person's data, one to a permission or security boundary, or
one to shutdown or update.

Before asking for that review, and after each push, the author runs the landing's
own checks. They take seconds and need no build:

```sh
scripts/land-pr 1234 -R CarsonBurke/cagents --dry-run
```

It names everything that would stop the landing, not only the first thing, and
works on a draft. Fix what the branch causes before the review: fixed afterwards,
it changes the head, which then has to be reviewed again. A hold or a failing
`main` only delays the landing.

For a change of 200 lines or more to what a lane builds, it also gives the
`scripts/rust-ci request` command for the lanes no run has tested. Start them then:
they take GitHub up to 20 minutes, beside the review. Nothing waits for them.

For a change of any size to what the `cli`, `host` or `ui` lane builds, it starts
[the check for a Mac](#whether-a-change-compiles-for-a-mac). Run it again a few minutes
later for the answer. The landing refuses a change with an error there, unless `main`
failed before the branch left it with an error the branch still has, or a run of `main`
since found all of the branch's errors. It also lands while the first run of `main` that
has the branch's base is still going.

If the error isn't yours, merge `main` in. A PR that mends `main` may uncover an error
that the first one hid: `--allow-red-main`, which skips the check, lands it.

A pass holds for later heads until the change to those lanes differs; an error only for
the head that has it. The landing doesn't start the check. It waits a minute at most for
one that is running, and without an answer it says so and lands: the sentinel then finds
what slipped through.

```sh
scripts/land-pr 1234 -R CarsonBurke/cagents --expect-head FULL_SHA
```

Pass the head the reviewer approved.
The helper refuses a different head and skips automatic branch updates so a
conflict must be resolved and the resulting head reviewed before landing.

To hold landings, for example while `main` doesn't compile, give the reason in a
setting that all of this repository's worktrees share:

```sh
git config --local cagents.landingHold "ui-build: main's UI doesn't compile; only its repair lands"
git config --local --unset-all cagents.landingHold   # let landings go on
```

Until it is cleared, the helper refuses every PR, in dry runs too, and prints the
reason. It looks again before it updates the branch and before it merges. For a
PR the reason lets through, pass the hold's name, which is what stands before the
first colon: `--during-hold ui-build`. A later hold needs its own name.

When a worktree's `scripts/` differs from `main`'s, the helper says so and runs
`main`'s version on that worktree, so a repair to it reaches every worktree as it
lands. Pass `--own-version` to try a change to the helper, or to land the repair
when `main`'s version is broken. A copy from before this option always runs
itself, so bring its worktree up to date with `origin/main` first.

It squash-merges the PR pinned to the head it checked (a REST merge with
`sha=`), so a push made meanwhile can't land unseen. The squash message is the PR
title with `(#1234)` and a `*` bullet for each commit `main` lacks, with AI
attribution lines removed: a `…-by:` trailer whose value is Claude, Anthropic,
OpenAI, Codex, ChatGPT, GPT or Copilot (`Co-Authored-By`, `Generated-by`,
`Assisted-by`), an `AI-…:` trailer, a line that is only a "Generated with",
"Made with" or similar footer naming one of them, with an optional emoji and
link, and lines with `noreply@anthropic.com`, `noreply@openai.com` or
`claude.com/claude-code`. Prose that mentions a provider, a trailer or a
footer stays, even when it wraps onto a line starting "written by Codex".
Attribution of those shapes in the title, which is never stripped, or a
trailer quoted mid-line with an email address refuses the landing, as does an
empty message. Bullets for merges that only brought `main` into the branch
are dropped; a merge whose message explains a conflict resolution is kept.

It refuses a PR that is closed, a draft, from another repository or based on
something other than `main`, and a `-R` that is not this checkout's `origin`.
It also refuses when the local branch has commits the PR lacks, a worktree on
the branch has uncommitted changes or a merge in progress, any worktree is
rebasing the branch, or another landing of the same PR is running.

It then asks GitHub whether the PR merges, reading again for up to a minute
while GitHub works that out. The merge with the current `main` must pass
`scripts/check-older-clients`, and `scripts/check-protocol-contract` when it
changes what that covers: two PRs can take the same protocol number, and
`main`'s own runs skip commits. It must also add no problem that
`scripts/check-docs-links` finds: a link to a heading the guides don't have, a
section of the user guide that no page in `website/lib/docs.js` shows, or a guide
that file has neither on a page nor in `UNPUBLISHED_DOCS`, stops the website
deploying. Run that script after renaming a heading or adding a guide; it needs
none of the website's packages.

It must not define a Rust item twice either. Two PRs that each add the same
method, function, type, field or enum variant merge without a conflict, are each
right alone, and stop `main` compiling. `scripts/rust_items.py` tells such names
from the text of the changed files, in a second or two; the refusal says where
both stand. It leaves out what a `cfg` other than `cfg(test)` may drop, methods
of generic types, and those whose type it can't tell from others of the same
name. If it is wrong, pass `--allow-same-name`.

Three more checks run on the whole merged tree, unpacked below `/var/tmp` for a
few seconds, since a change to one file can make another's list wrong:

- `scripts/script-contracts verify`: every suite is listed, and every file it declares exists, and no script uses a name that nothing defines
- `tests/fixture_home_guard.py Inventory`: every fixture is classified
- `scripts/check-credential-guard`: no source names provider credentials or services

A problem that `main` has too doesn't stop the landing, so a red `main` can be
repaired in parts. For a new one, the refusal shows what the check says and which
list to correct. A check can stop at its first failure, so mending that one may
show another that `main` already had; it counts as new, and the landing is
refused until the pull request mends it too. If the tree can't be unpacked, or a
check takes over a minute, the landing goes on and says so. It also goes on,
showing what the check says, when only `main`'s run of it can't finish. The lists are in files that pull requests edit,
so what runs is the branch's own version of each check, with `--dry-run` too.
Its environment has no tokens and an empty home directory, but it runs as you:
read a branch before you try landing it.

When GitHub refuses the merge because `main` moved while it was merging
(`Base branch was modified`, HTTP 405), it reads the PR again after a short
pause: a conflict now takes the conflict path above, and otherwise it merges
once more at the same head. If that merge finds the PR not mergeable, the
conflict GitHub was still computing takes the conflict path too. A second
`Base branch was modified` refusal stops the landing.

Before anything else, it checks the three issues that list the lanes failing on
`main`: **Main test sentinel: test failure** for those tested on fw16, and
**Main GitHub sentinel: Rust failed** and **Main GitHub sentinel: Rust compile
failed** for GitHub's own runs. From
the PR's diff against its merge base with `main`, without asking GitHub, it
works out which of the sentinel's lanes build something the PR changes. It
resolves each lane's packages and features through the manifests at the PR's
head, following an optional dependency only when the lane's features enable it
and skipping dependencies for other platforms. Below the first registry or Git
crate it follows `Cargo.lock`'s resolved graph whole, which reaches the
vendored crates patched in beneath them, such as `vendor/libsqlite3-sys` under
rusqlite. The root `Cargo.toml`, `Cargo.lock`, the toolchain file and `.cargo/`
touch every lane. Any other file outside a crate belongs to the root package,
since tests read packaging and root files, except `docs/`, `website/`,
`mobile/`, `.github/`, `scripts/` and the script suites directly in `tests/`. A
script touches the lanes of the Rust that uses it, as
[Rust lanes in CI](#rust-lanes-in-ci) describes, or every lane when it runs them
all. `EXTRA_READS` adds what other packages' builds read outside their
directories, which is `build/`; the script's tests check both against every
`include!`, every `CARGO_MANIFEST_DIR` path with literal parts and the scripts
build scripts run. A PR that touches no lane reads nothing.

Otherwise `scripts/gh-test-sentinel` reads them all through the same shared
cache and REST cooldown as `scripts/gh-pr-status`. Every local caller shares
one read of each per two minutes, after a search that finds its number
once. If a touched lane is failing, the landing is refused (exit 5), naming the
lanes, the failing commit and the issue, for every issue that holds it. The lanes, not the issue's state,
decide, and the sentinel clears the list when every lane passes. Until
that retest, a lane counts as fixed when a commit on `main` after the failing
one says it repairs the issue and touches that lane, whether or not the PR's
branch has it; the landing goes ahead with a note. So does one that says `This
reverts commit SHA` or `Reverts OWNER/REPO#N` of a commit the issue names as
`Likely`; reverting another commit doesn't. A fix that was itself reverted since doesn't count. Where a lane of `Rust failed`
only did not compile, what repairs `Rust compile failed` counts too: that run
ends sooner, and the fix may land before the other issue opens.

The landing also goes ahead when the PR description or one of its commits says,
outside code, that it repairs the issue (`Repairs #3839`) or reverts such a commit; a line
only in the description is added to the squash message, so later landings see
the fix. `--allow-red-main` lands a change that cannot make those failures
worse. A sentinel that cannot be read, a report last read more than a day ago,
or no merge base with `main` does not block the landing; the script says so. A
snapshot kept from an earlier read still applies while a refresh fails.

It then looks at the runs `scripts/rust-ci request` started for the branch, and
names the tests or errors that failed in each lane the PR touches. The newest verdict
counts, for later heads too, until the PR's change to that lane, or the lines around
it, differ: merging `main` in or editing a guide keeps the result. A job whose machine
GitHub lost or shut down says nothing, and a rerun changes nothing until it ends.

This never stops a landing. Of 76 landed PRs with such a verdict, 33 had failed. For
14 of those, `main` failed the same that day; of the other 19, `main` went on to fail
the same after 5 at most. Nor is a run required. In 25 hours of December 2026, 172
landings touched a lane. Had each waited for its lanes, that would have added 16
hours, against 78 minutes a day in which `main` was red for a change of the kind a
run finds.

Only the sentinel closes its issues (this one, **Main Rust build sentinel:
compilation failure**, **Main Rust build sentinel: watcher error** and the
**Main GitHub sentinel** ones), once
`main` passes. A fix that lands may not be enough, and an issue closed early
says `main` is healthy when nobody has checked. `Fixes #3839` still works as a
way to say so: the script changes a closing keyword for one of these issues to
`Repairs` in the squash message and the PR's description, says it did, and
lands. It reads each issue a PR would close to tell which these are; a PR that
closes none costs no read.

When a PR closes an issue that has a list of two or more items, its description
says what became of each thing the issue asks for, under a heading that names
the issue:

```markdown
Fixes #8281.

## What #8281 asked for

- Prune merged worktrees: done, `tests/prune_worktrees.py`
- Stop tools creating `shots/` at the root: not done, #8290
```

After "done" comes where to see it: a test, a screenshot, the file, or what you
ran and what it showed. After "not done" comes why, or the issue it went to.
Without the heading, or with a line that says neither, the landing is refused
(exit 5) with the lines to add, made from the issue's lists. Editing the
description is enough. An issue with no list needs only
`Fixes #N`. If the list holds causes or steps and the issue asks for one thing,
one line is enough. Count what was asked outside the lists and in comments too.
For a PR that finishes only part, write "Part of #N" and leave the issue open; a
commit message or title that says "Fixes #N" would still close it.

The script checks that the lines are there, not that they are true or that none
is missing; the reviewer reads them against the issue. It prints the title of
each issue the PR closes, so one closed by a stray "closes #N" is easy to spot.
If you close an issue by hand, put the same lines in your closing comment.

Per the merge policy, it does not bring the branch up to date with `main`
merely because `main` moved, and it compiles nothing. When the branch
conflicts with `main` in Git, it stops and lists the conflicting files for you
to resolve. When GitHub reports a conflict that Git merges cleanly, or with
`--update`, it makes
the merge commit `git merge` would make (signed when `commit.gpgsign` is
set), with `git merge-tree` and `git commit-tree` so no checkout is touched,
and pushes it plainly. It never rebases or force-pushes, and a push rejected
because someone else pushed stops the landing. Pull the branch afterwards if
you keep working on it.

`--dry-run` makes the same checks and goes on past a refusal to report the rest.
With nothing in the way it prints the squash message it would use. It pushes and
merges nothing; when it would
first push a merge with `main`, it says so rather than judge the current
head. Exit status: 0 merged (for a dry run, nothing in the way), 3 conflicts with
`main`, 4 the head moved, 5 refused, 2 usage, 1 anything else. Offline coverage, `python3 -I -B tests/land_pr.py
-v`, uses disposable Git history and stand-ins for `gh` and
`gh-test-sentinel`.

## Native evidence

For which fixture to use, how they fit together and how to extend or repair
one, see [Fixtures](fixtures.md).

`start SIDE --width W --height H` requests both logical viewport dimensions;
the default is 1500x900. The task's private KWin rules size its nested compositor
framebuffer before niri applies width fitting, so a narrow width no longer
reduces the height with it. `pair` forwards `--height` to both starts. A capture
refuses a window larger than its observed logical viewport (allowing two pixels
for scaling round-off); request a larger width/height instead of accepting a
cropped image. This changes the capture viewport, not application layouts.

`scripts/native-evidence` captures before/after screenshots of the actual native
app, from a shell where the desktop session or `DISPLAY` is unavailable, such as
plain SSH. It runs headless: KWin's virtual backend hosts a nested niri session,
driven by `niri-harness`, running `scripts/run-development` (without
`cagents-browser` by default; for older checkouts that still take `--browserless`,
it passes that flag automatically).
`build SIDE CHECKOUT --integrated` (or `pair --integrated`) builds that side's UI
with the CEF browser host (when present in the checkout), and its sessions run
the runner with `--browser` / `--cef` (`--cef` passes `--cef` explicitly). The fixture records web
links handed to the desktop portal or `xdg-open` in `state/opened-urls`.
Add `start SIDE --instance NAME` to opt a new task into a named instance.
It stays in the existing private compositor through the runner's `--in-session`
mode; CLI and cleanup use the same name. The task keeps that selection across
starts and refuses a different name. This needs a source runner supporting
`--in-session`; default unnamed tasks retain compatibility with older runners
and saved seeds.
Each task keeps everything in one directory outside Git ancestry. The
default keeps the task under `~/.local/state/cev/`.

Build before taking a native slot, and never wait for Cargo while holding one: other native sessions queue behind you. A `scripts/run-development` launch under that lock, whether an ancestor has it open or it runs in a nested niri session while the lock is held, won't compile or join the Cargo queue: Cargo may confirm the build is current, a compile fails naming the crate, and after `CAGENTS_NATIVE_LOCK_BUILD_SECONDS` (default 180) the launch gives up. `build` holds one of the build host's [shared slots](#building-on-another-host) for its three builds, even on the build host itself, so it reuses what that slot last compiled and leaves the build output there; the side's target gets only the three executables, about 0.6 GiB. A clean checkout of a main commit that the [main build sentinel](#watching-main-after-merges) has built takes its executables instead, without compiling, so build `before` from the newest `origin/main` tip it checked. Where the sentinel keeps them, a clean `before` checkout of a commit on main that nobody has built yet is compiled once for every task when its own tool lists the same build arguments. The running tool's gate compiles it, or a newer installed one, as for the sentinel's builds, so the commit's own `cargo-gate` and `cargo-lane` don't matter. Its executables join the sentinel's under `builds/`, which keeps the six most recently used (`CAGENTS_EVIDENCE_MAIN_BUILDS_KEPT`), and a task that asks for the same commit meanwhile says it is waiting for another task's build, then copies it. `--remote` says which commits are on main with `build --main`; otherwise the checkout's `origin/main` must contain it. Building a side again from an unchanged checkout, with the same tools, build arguments and compiler settings, compiles nothing and says the side is already built, so a retried `pair` goes straight to its sessions. A second capture of the same After commit in another task compiles it again unless you name the task that built it, with `pair --after-from TASK`. A build that changes how Rust compiles, with `RUSTFLAGS`, `CARGO_ENCODED_RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS`, `CARGO_TARGET_*_RUSTFLAGS` or a `CARGO_PROFILE_*` setting as a measurement at another optimization level does, or with `GHOSTTY_VT_OPTIMIZE` or `GHOSTTY_VT_SYSTEM`, compiles both sides with them, since the sentinel's executables were built without them; through `--remote`, a revision or the integrated lane that the host compiles gets them too. `build SIDE CHECKOUT --executables DIR` copies a completed browserless build from another native-evidence `target-SIDE/dev-runtime` directory when the recorded Git revision and working tree match. The source build stays available to its original task. When `DIR` is an external staging directory, as in the remote route below, the command moves its executables into the new target. With `CAGENTS_BUILD_REMOTE=local` it builds a full Cargo target in the task instead. A session runs the real `scripts/run-development`, but until the harness reports it ready, shortly after its window appears, its `cargo` only accepts what `build` compiled, with the same arguments. Anything else ends the session at once with the reason and releases the lock, and `start` returns once that is done, so `build` can follow straight away. After that it is real Cargo, so a terminal or language server in the app works; one that runs Cargo before then ends the session. Real Cargo run from inside a ready session still holds the native lock while it works, so keep builds out of a session. A hand-written session needs the same care: prebuild, give the runner a private `CAGENTS_BUILD_LOCK` with `CAGENTS_BUILD_SLOTS=1`, close the lock descriptor in children (`9>&-`), bound its stop command with `timeout`, and run `niri-harness` without a mise shim, which re-executes itself forever under a private `XDG_DATA_HOME`.

```sh
export CAGENTS_EVIDENCE_TASK=$HOME/.local/state/cev/pr1234-prs
git worktree add --detach .worktrees/my-task-before origin/main

# A shared build slot only; the executables come back to the task.
scripts/native-evidence build before .worktrees/my-task-before
scripts/native-evidence build after .

# Prepare data once, then keep it. Every later start restores this seed.
scripts/native-evidence start before
scripts/native-evidence cli project open "$CAGENTS_EVIDENCE_TASK/fixture/home/project"
scripts/native-evidence stop
scripts/native-evidence save-seed

scripts/native-evidence start before --width 1200
scripts/native-evidence drive observe
scripts/native-evidence drive click 'Open repository'
scripts/native-evidence shot channel-prs     # shots/before-channel-prs.webp
scripts/native-evidence stop

scripts/native-evidence start after --width 1200
# ...the same steps...
scripts/native-evidence stop
```

For a realistic workspace instead of an empty one, `scripts/native-evidence seed
--profile realistic` generates one with [`scripts/fixture-workspace`](fixture-workspace.md)
and saves it as the seed. `seed-device NAME --profile NAME` does the same for a
[fixture device](fixtures.md#a-device), whose home then keeps projects and
agent histories of its own.

Run `scripts/native-evidence --help` for every command. Beyond a hand-written
harness, it provides:

- **Isolation.** The fixture has its own HOME, XDG directories, daemon and runtime
  directory, and the compositor has separate ones, so a session leaves the desktop's
  settings alone. The app starts from an empty environment: nothing from your shell
  reaches it except locale and terminal settings, `WGPU_BACKEND` (`gl` renders
  with the OpenGL fallback a machine without a working Vulkan driver gets, also
  through `--remote`; it is not remembered, so set it on every `start`,
  `relaunch` and `open-window` of both sides), `CAGENTS_KEEPER` (`1` gives each
  window a process that keeps it while its program is replaced; as little
  remembered), and where Cargo and rustup live. `claude` is the offline
  [synthetic provider](chat-composer-fixture.md), the same file on both sides, and
  `gh` always fails unless `$CAGENTS_EVIDENCE_FIXTURE/home/.config/fixture-forge`
  exists, which makes it an offline, signed-in github.com with project avatars
  seeded from `$CAGENTS_EVIDENCE_FIXTURE/avatars` (see
  [Fixtures](fixtures.md#an-offline-github)); `curl` always fails, and Git
  reaches only local repositories. Files in `$CAGENTS_EVIDENCE_FIXTURE/home/.claude`
  switch fixture behaviors. `env CMD` runs your own setup in this environment,
  with the fixture's root in `CAGENTS_EVIDENCE_FIXTURE`; between sessions it
  also works, under the last session's side, for setup that needs the daemon
  stopped, such as converting a store. Terminals and agents still enroll in scopes on
  the host's user manager, as development sessions do.
- **Fixture home guard.** Fixture creators place a regular file named
  `.cagents-fixture-root` at the root. Provider stand-ins and state seeders
  check that the resolved configuration path is under a marked root before
  accessing state. Set `CLAUDE_CONFIG_DIR`, `CODEX_HOME` and `HOME` to the
  fixture's paths when launching a provider by hand.
  Shell fixtures source `tests/fixtures/lib/fixture-home.sh`, Python fixtures
  import `scripts/fixture_home.py`, and JavaScript fixtures require
  `tests/fixtures/lib/fixture-home.js`. Call `require_fixture_home`
  (`requireFixtureHome` in JavaScript) on each effective configuration path,
  preserving any stricter ownership checks. Scenes that write through
  `native-evidence env` or `cli` inherit its guarded environment. Scenes that
  write directly check their destinations first.
- **Seeded chats reopen.** A chat records its provider home's device and inode
  and won't reopen once that directory is replaced, and a transcript's
  location records its file's. So `start` restores the seed into the existing
  fixture in place, with `rsync --inplace --delete`, instead of recreating it,
  and a chat saved in the seed reopens on both sides. Existing read-only files
  are writable only during restoration, then recover the seed's permissions;
  a failed restoration returns their previous permissions. If an inode has a
  hard link outside the fixture, restoration stops before changing any files
  and names a linked entry in `logs/seed.log`. `start` needs rsync
  whenever there is a seed and a fixture. `save-seed` records the provider
  home's identity; while the fixture's differs, as it does once the fixture
  directory is removed or for a seed saved by an older tool, every `start` says
  the seed's chats won't reopen. Recreate them and save the seed again.
  Extended attributes and ACLs are not restored.
- **Matched daemon.** The first window uses the development runner's
  `--fresh-daemon` so daemon and protocol changes cannot reuse an older actor.
  Additional windows and UI-only relaunches retain that session's daemon.
  A named private session permits this daemon-only restart with `--in-session`;
  the runner retains its compositor and rejects session lifetime controls.
- **A second window.** Run `open-window window-2` in the background to open
  that saved slot through the matched development runner in the same private
  session. It replays only the builds already recorded, refuses a live slot,
  and records readiness only after a new native window maps. Its trace goes
  to `logs/ui-SIDE-window-2.log`, its native ID to
  `session/window-window-2`, and the command stays until the window exits.
  A window opened by a device switch or the app's new-window action appends
  to the log of the window it came from. `stop` ends all the windows and their
  fixture processes.
- **Losing the graphics device.** A development build destroys its own
  graphics device when it gets SIGUSR2, at the next frame it draws, and has to
  replace it as after a driver reset. The driver and other applications don't
  notice. In a session, send it to every window with
  `nested sh -c "niri msg --json windows | jq '.[].pid' | sort -u | xargs kill -USR2"`,
  then move the pointer or type so that a frame is drawn. The log says
  `The graphics device was lost`, then `Graphics restored`.
- **UI-only restart.** To measure restored chats while their providers keep
  running, close the app window normally, then run `relaunch` in the same
  session. It reuses the recorded executables through the development runner
  and refuses compilation under the native lock. The session's private bus,
  which its daemon, portal and notification recorder use, lasts until `stop`
  rather than ending with the first window, so the relaunched app joins it.
  `relaunch` stays in the foreground until that UI exits; run measurements
  from another shell and finish with `stop`. This preserves the daemon and live providers, whereas
  `stop` ends them. Add `--chat-stages` to record UI-thread chat stage timings
  under `logs/` on normal close; these measure synchronous work rather than
  compositor presentation. Add `--ui-trace` to `start` for a live log of
  UI-thread work by phase and message; see "UI thread trace" in
  `docs/performance.md`. Add `--workspace-trace` to record shared-model update
  timing and scope projection choices; `--ui-trace` gives frame pacing. Add
  `--daemon-trace FILTER` to write the daemon's tracing, at a `RUST_LOG`
  filter such as `cagents_chat_host::chat::runtime=debug,warn`, to
  `logs/daemon-SIDE.log`; the app takes the same filter. Add
  `--projection-oracle` to check every narrowed update projection against the
  full one; such a session repairs what it finds and so behaves like one that
  projects everything, and its log is the evidence. See "Busy terminals and
  the update tail" in `docs/performance.md`. Add `--launch-handshake` to
  start the app as `cagents ui` does, so its startup gate checks the restored
  panes and shows the startup recovery notice for any that did not reconnect.
  A saved terminal its fresh daemon confirms is gone settles as a saved pane
  and is not reported. To show the notice, save a seed with an open chat pane,
  then write a delay longer than the gate's budget, such as `120`, to
  `fixture-seed/home/.claude/fixture-slow-start` in the task: the restored
  chat's provider does not start in time, so the pane is reported by name.
  These flags apply to the requested session and its relaunches; ordinary
  sessions keep their default logging. Recreate the same workload on each revision when comparing
  startup; a saved descriptor whose provider was killed is not a live chat.
- **Matching evidence.** `start` refuses a checkout that changed since its build.
  `shots/manifest.tsv` records each image's revision, source state, requested
  width and size, so a pair can be compared and named in the PR. Shots are
  lossy WebP; `shot NAME --lossless` keeps every pixel, for comparing borders,
  edges and fades pixel by pixel.
- **Edited shots stay edited.** Every capture also goes to the task's `raw/`,
  and a capture replaces a shot in `shots/` only while that shot is missing or
  still exactly the last capture. A shot you changed, such as one with an
  address masked out, is never overwritten by a retake or, through `--remote`,
  by a later `shot`, `fetch` or `pair` bringing the host's copies back. When a
  new capture arrives for it, the tool says it kept the shot and leaves the
  capture in `raw/`; copy that over the shot to use it. A `shot` whose own
  name was kept prints the shot's path as usual and exits 4, which stops a
  steps script run under `set -e`; that happens only where shots were edited,
  never on the host. `raw/` holds the unedited originals, so never publish
  from it.
- **Earlier shots are named.** A `--remote` task keeps its shots from one
  `pair` to the next, so several steps files can fill one comparison. `pair`
  ends by naming the pictures it took and those from before it, which may show
  a revision that has changed since. `pair --together` first moves the earlier
  ones to the task's `earlier/`, except those you edited.
- **Identities at shot time.** The native app replaces deliverable account
  addresses with aliases in evidence sessions. The same task uses the same
  aliases across launches and sides that support redaction. Fixture addresses
  such as `fixture@example.test` still appear as written. Where the host has
  tesseract with English data, `shot` reads the capture's text and warns about
  visible addresses and private identities. Check each image before publishing,
  including provider-rendered terminal text, which can still show addresses
  (see [Publishing screenshots](#publishing-screenshots)).
- **A shared path caveat.** With no worktree selected, the Workspace page shows
  the app's working directory, which is the checkout and so differs between
  sides. Select the fixture project's worktree before capturing a pair.
- **A few sessions at once.** Sessions from different tasks run side by side:
  each has its own compositor, runtime directory, harness state and fixture,
  so nothing in one can reach another. `start` waits for one of the host's
  native slots, `CAGENTS_EVIDENCE_NATIVE_SLOTS` of them (default 5, at most 8; `--remote` passes it on):
  slot 0 is `/var/tmp/cagents-fw16-native.lock` (override with
  `CAGENTS_EVIDENCE_NATIVE_LOCK`) and slot N is that path with `.N` added.
  Five fit fw16: builds may take 35 of its 46 GiB, and a busy session takes
  under 1 GiB. The user's 256 inotify instances can run out first,
  since agents at work take them too, so a session waits up to five minutes for
  16 to be free before it starts anything.
  Waiters take slots in about the order they arrived, through `LOCK.queue`; update
  rehearsals' desktops take the same slots, and tools from before slots wait
  for slot 0 alone. Older checkouts, which know only slots 0 to 2, wait in the
  same line, and newer ones take slots 3 and up from anywhere in it. `status`
  shows which slots are held, of those its checkout knows. Set a lower number
  only for a private lock: at the head of the shared line, such a waiter keeps
  the slots it won't take from those behind it.
  Sessions share the processors with each other and with builds, so a
  measurement of time should record what else was running: the slots `status`
  shows held and `uptime`, before and after. Compare sides taken under a similar load.
- **Short sessions.** A session releases its slot `--limit` seconds after
  taking it, 900 by default, even if its owner has gone, and `start` refuses a limit over
  1800 seconds, so no session keeps the others waiting for long. Stop as soon
  as you have the evidence. A measurement that needs longer is several
  sessions: `relaunch` restarts the UI within one, and a seed carries data
  from one session to the next. `build` uses `/var/tmp/cagents-fw16-cargo.lock`
  the same way.
- **Startup deadline.** `start SIDE --startup-timeout 900` allows a large seed
  up to 900 seconds to show its app window. The default is 180 seconds; use a
  whole number from 1 to 3600. Readiness still requires the mapped window.
  This deadline counts toward, and does not extend, the `--limit` session lifetime.
- **Drags.** `drive drag FROM TO` presses, travels and releases in one
  injector run, moving by relative steps, so the app sees the path between
  the two points. To write a gesture by hand, run niri-harness's injector
  VPTR, `build/vptr` beside its `bin/` (`~/.local/lib/niri-harness/build/vptr`
  on fw16), through `nested` with the marker it requires, separating its
  commands with `;` arguments: `nested sh -c
  'NIRI_HARNESS_INJECT_DISPLAY=$WAYLAND_DISPLAY exec "$@"' sh VPTR a X Y \;
  w 120 \; d left \; w 80 \; r DX DY \; w 12 \; r DX DY \; w 12 ... \;
  w 120 \; u left`. Its coordinates are logical pixels, which match
  `observe`'s while `nested niri msg outputs` reports scale 1. Press and
  release within that one run, place the pointer with `a` before the press,
  and then travel by repeated small `r` steps, as `drive drag` does in 24
  steps by default. The installed injector places every `a` by pinning the
  pointer to the screen's origin, so a held `a` drags through that corner and
  a dragged scrollbar thumb snaps to the top between steps;
  [niri-harness#5](https://github.com/CarsonBurke/niri-harness/pull/5)
  proposes changing that. Check the frames during a drag, not only where it
  ended: a long `w` in the run leaves time for a `shot` from another shell.
- **File choosers.** `start SIDE --portal gtk` runs xdg-desktop-portal with
  the GTK backend on the session's private bus, so the app's Attach dialog
  opens inside the session, where `drive` can operate it: `drive key ctrl+l`,
  `drive type PATH`, `drive key Return`. `kde`, `gnome` and `cosmic` select
  those backends where they are installed.
- **Desktop notifications.** Start with `--portal gtk`: the daemon sends its
  notices through the notification portal, and without one they go nowhere.
  Turn previews on in the fixture's settings, then run `notification wait`
  and `shot NAME --notification`. Before the app starts, the tool starts its
  recorder, `tests/fixtures/notification-server.py`, which is the same on
  both sides. It owns `org.freedesktop.Notifications` on the session's
  private bus, where nothing else draws notifications.
  - `notification wait [--timeout SECONDS]` prints the title, body, sender
    and buttons of the session's next notification that no earlier `wait`
    printed, waiting up to 30 seconds by default. The first `wait` returns
    the session's first notification, even one that arrived before it ran.
  - `shot NAME --notification` draws that notification, or the newest when
    none was waited for, over the top right corner. The card is the tool's
    own drawing of exactly what was sent, not a desktop's bubble. Nothing
    expires, and a notice the daemon withdrew or replaced is still drawn,
    with a warning.
  - `notification list` prints every notification and withdrawal as JSON
    lines; after `stop`, it prints the last session's. The record is in
    `logs/notifications-SIDE.jsonl` and the recorder's messages are in
    `logs/notifications-SIDE.log`. A new session on that side starts both
    afresh.

  The app reads its settings at startup and saves them over the file while
  it runs, so an edit holds only while its window is closed: close it, edit,
  and `relaunch`. The session's bus outlives its first window, so the
  relaunched app reaches the same portal and recorder. A steps file for
  `pair ... --width 1200 --portal gtk`:

  ```sh
  evidence drive wait Projects
  evidence drive click 1167,21          # the window's close button at this width
  evidence drive wait --gone Projects
  evidence env sh -c 'f="$CAGENTS_EVIDENCE_FIXTURE/config/cagents-development/settings.toml"
      sed -i "/^while_focused *=/d; /^message_previews *=/d" "$f"
      if grep -q "^\[notifications\]" "$f"; then
          sed -i "/^\[notifications\]/a while_focused = true\nmessage_previews = true" "$f"
      else printf "\n[notifications]\nwhile_focused = true\nmessage_previews = true\n" >>"$f"; fi'
  evidence relaunch &
  evidence drive wait Projects --timeout 60
  # The offline provider's first turn then finishes after 3 seconds.
  evidence env sh -c 'echo 3 >"$CAGENTS_EVIDENCE_FIXTURE/home/.claude/fixture-first-turn-seconds"'
  evidence cli project open '{fixture}/home/project'
  evidence cli agent spawn --provider claude --name loader --project '{fixture}/home/project' 'Tidy the settings loader'
  evidence notification wait --timeout 60
  evidence shot loader-finished --notification
  ```
- **Codex chats.** `start SIDE --codex tool-rows` (or `child-errors`,
  `terminal-escape`) installs that offline Codex app-server peer as the
  fixture's `codex`; see [An offline Codex](fixtures.md#an-offline-codex).
  For real app-server lifecycle or saved-history tests, use
  `--codex-executable /absolute/path/to/codex` instead. The path is on the
  execution host (`fw16` with `--remote fw16`); the runner validates and
  snapshots the ELF before waiting for a native slot, then installs an
  isolated mode-0755 copy. Validation never runs the executable. The receipt
  in `TASK/session/codex-executable-installed.json` records source, snapshot
  and installed identities and SHA256 hashes. The options are mutually
  exclusive. With neither option, the app lists Codex as not installed.
  See [A real Codex in the fixture](fixtures.md#a-real-codex-in-the-fixture)
  for private offline config and saved-history setup.
- **Who holds the slots.** `scripts/lock-holders`, given the slot paths that
  `status` names, shows each holder and whether it is doing anything, when
  `start` seems stuck.
- **Cleanup.** `stop` gives the fixture daemon a chance to shut down, then
  waits for remaining fixture processes to exit, including retained actors
  and their providers. It identifies them by the task's private runtime and
  provider paths or device marker. Before shutdown it records descendants so
  it can recognize them if their parent exits. When only unrelated processes
  remain in an attributed systemd scope, cleanup reports them and leaves the
  scope running. Cleanup also works after the session supervisor or build
  receipt is gone. A failed cleanup returns an error and leaves the fixture
  available for another stop.
- **Reclaimed builds.** `scripts/prune-build-dirs` removes a task's
  `target-before` and `target-after` once the task has gone unused for 12
  hours, or 1 hour while the disk is low. `build`, `start` and the end of a
  session each count as use of both sides, and it never removes a target that
  a build or session has open or whose executables are running, nor either
  side while any `native-evidence` process names the task, including a session
  still waiting for a native slot. A side whose
  target went says so; build it again, which in a shared slot recompiles only
  what changed since that slot's last build. Screenshots, logs and the fixture
  stay. Once nothing has used a task for 7 days, or 3 while the disk is low,
  the pruner [reclaims all of it but its shots](#compilation-jobs-and-shared-build-directories),
  with the remote route's checkouts for it, and the next command on the task
  says so. Tasks outside the pruner's roots, `~/.cache`, `~/.local/state` and
  `/var/tmp`, are not searched. When it compiles on this host, `build` also
  runs `scripts/build-disk-guard`, as a gated build here does, so it starts
  the pruner on its schedule and is refused when the disk is below its floor.

Like `fixture_env`, it exits 77 under inherited agent authority and never removes
that authority, so a hosted agent shell cannot run it locally; it runs it on the
build host instead, as the next section describes. When `scripts/land-pr` lands
a PR, it cleans the host side of this machine's tasks for it: each task under
`~/.local/state/cev` whose `sources.tsv` records a side built from one of the
PR's commits and every other side from `main`, unless a session of it is still
running. This covers every agent's tasks on this machine, not only the lander's, such as a reviewer's capture of the same PR that has no session running. Landing a PR stacked on another lands that one's commits too, and cleans its tasks with it. It reports each task it cleans or leaves, and a failure never fails the
landing. A task compared against another branch, built under another name or
landed from another machine stays, as does one built from uncommitted changes, whose snapshot commit never lands, and one made before this change, which doesn't record its host; clean it with `scripts/native-evidence
--remote fw16 --task DIR clean`, then remove the task directory here, or let the
pruner reclaim it after a week.

### Native evidence from a cagents session

A terminal or chat that cagents hosts runs `native-evidence` on the build host
over plain SSH. An SSH login there carries none of the session's agent
authority, and the host's own copy of `native-evidence` still refuses any that
reached it. Add `--remote HOST` (or set `CAGENTS_EVIDENCE_REMOTE`); every
command is the same, and the screenshots come back here:

```sh
mkdir -p ~/.local/state/cev-steps
cat >~/.local/state/cev-steps/pr1234-prs.sh <<'STEPS'
evidence cli project open '{fixture}/home/project'
evidence drive click 'Open repository'
evidence shot channel-prs
STEPS
git fetch origin main
scripts/native-evidence --remote fw16 --task ~/.local/state/cev/pr1234-prs \
    pair --before origin/main --after . --steps ~/.local/state/cev-steps/pr1234-prs.sh --width 1200
ls ~/.local/state/cev/pr1234-prs/shots   # before-channel-prs.webp after-channel-prs.webp manifest.tsv
scripts/native-evidence --remote fw16 --task ~/.local/state/cev/pr1234-prs clean   # once the PR merges, if land-pr didn't
```

The task directory here holds the shots that come back, and, as on the
host, it must be outside every Git checkout, so evidence never litters one.

`pair` takes minutes: it builds two sides and may wait up to 30 minutes for
a native slot while other sessions hold them all. So it runs as a job of its
own, with its output and exit status kept in the task's `pair-job/`, and the
command only follows it. A command that a tool's timeout ends, or that you
stop, leaves the pair running: `wait` follows it again, from its last lines,
and exits with its status, and `wait --timeout SECONDS` exits 75 if the pair
is still running then, so a short tool call can check on it. It runs the
steps file as it was when the pair started. The same `pair`, with the same
sources and steps, asked again while one runs follows it; a different one
refuses until the first finishes or `cancel` ends it, its builds and its
session.

The other commands end with the command that runs them. TERM, HUP or INT sent
to the wrapper ends and reaps its SSH connections, Git's and rsync's
included, and then the wrapper dies by that signal; the host ends the build
or session they started. A signal its caller ignores stays ignored. If the
invoking shell exits, the wrapper ends the connections it owns. A session
detached by an explicit `start` keeps running until `stop`.

`pair` first checks that Bash can parse the steps file. Then, for each side,
it builds the side, starts a session, runs the steps file on the host with
`SIDE` set and `evidence` standing for `native-evidence` there, stops the
session even when a step fails, and brings back the shots. The after side
runs first, so steps that fail on the change under review end the pair
before the before side is built or waits for a native slot; fix the steps and
run the same `pair` again, which reuses the after build but starts a new
after session. A before side that then fails to build has cost that after
session too. With `--keep-state`,
which carries the fixture's state from one session to the next, the before
side runs first.

With `--together`, both sides are built first and then take their pictures in
one native slot, one session after the other, so the pair waits for a slot
once. A step that fails ends its own side only: the other still runs, the
pictures taken so far come back, and `SIDE-steps-stopped.webp` shows what was on
screen. `shots/steps.tsv` gives each side's exit status and the `drive` command
that failed. Each session may use half the slot's 30 minutes. With a `--limit`
over 900 seconds, each side takes a slot of its own. A hand-written script gets
the same with `native-evidence with-slot COMMAND`, whose sessions share a slot.

To fix a failed step against the app as the steps left it, add
`--keep-on-failure SECONDS`: the side whose steps failed keeps its session,
and its native slot, for up to that long, never past its `--limit`. The
failure says how to reach it. Use `drive observe` and `drive` to find the
step that works, and `shot`, then `stop`. The next `pair` or `build` of the
task ends a session left this way before it builds; `cancel` does not. With
`--keep-state`, what you change in it carries into that pair's first
session. Keep the time short: other agents wait for the slot. `stop --after SECONDS` ends any running
session after that long.

`drive` passes its arguments to the host's `niri-harness`, so a steps file
uses that harness's commands: `drive hover X,Y` moves the pointer (there is no
`move`). Focus follows the mouse by default, and the harness moves the pointer
by way of the screen's origin, so a hover can cross panes on the way and
focuses the pane it ends over. To park the pointer before a shot, use
`drive hover 1,1`: it ends on the title bar, over no pane. Parking it over a
pane focuses that pane and moves the tab highlight there, but a pane
opened from the sidebar or a menu still opens beside the one you clicked, so
it can look as if a click didn't focus anything. A shortcut opens its pane
beside the one the pointer is over. `drive wait TEXT` and `drive click TEXT` look up accessible names on the
session's private AT-SPI bus first. When a name is missing from the tree, the
harness reads the screen and joins adjacent words on the same line, so use
the full label, for example `drive click 'Long chat'`. A click checks once.
A wait checks until its deadline. A lookup that fails lists the closest
labels it saw with their references and positions. An empty target, as a
command substitution that printed nothing leaves, is refused before the
screen is read rather than matching every label. Use `drive --json
observe` to inspect the labels and coordinates or `drive --observer ocr
observe` to check what the fallback reads.

To capture a theme in a steps file, set `app_theme` in the fixture's
settings.toml. An open window takes the change at once; a build from before
#1162, as a Before image may use, reads the file only at startup, so relaunch
it. The daemon and its terminals keep running across `relaunch`, which refuses while the app
window is open. Close the window, then give the app a moment to save its
settings and exit before editing them, and wait for the new window before the
next shot:

```sh
evidence drive click X,Y   # the close button, from `drive --json observe`
evidence drive wait --gone Projects
sleep 1
evidence env sed -i '/^app_theme *=/d; 1i app_theme = "dark"' \
    '{fixture}/config/cagents-development/settings.toml'
evidence relaunch &
evidence drive wait Projects
evidence shot sidebar-dark
```

A backgrounded `relaunch` that is refused prints its reason but doesn't fail
the step; the next `drive wait` times out. Under `start --instance NAME` the
directory is `cagents-development-NAME`. `app_theme` takes the values listed
under [Settings keys](configuration.md#settings-keys); `system`, the fixture's
default, draws light. Set it back the same way if a later step expects the
System theme. In a session started with `--portal gtk`, `evidence nested
gsettings set org.gnome.desktop.interface color-scheme prefer-dark` changes
what the portal reports. A relaunched app then drew dark, but the running app
stayed light when this was tested, so prefer `app_theme`.

Outside a steps file, the individual commands drive a session step by step:

```sh
export CAGENTS_EVIDENCE_REMOTE=fw16 CAGENTS_EVIDENCE_TASK=$HOME/.local/state/cev/pr1234-prs
scripts/native-evidence build before origin/main
scripts/native-evidence build after .
scripts/native-evidence start after --width 1200
scripts/native-evidence drive observe
scripts/native-evidence shot channel-prs    # prints the local path
scripts/native-evidence stop
```

- **Sources.** `build SIDE SOURCE` takes a checkout directory or a revision of
  the repository you run it from. A checkout's uncommitted and untracked files
  are included, ignored ones are not, and the checkout, its index and its
  branch are left alone: the tool records the working tree as a commit, pushes
  it to `refs/native-evidence/TASK/SIDE` in the host's repository (the same path
  as this one, or `CAGENTS_EVIDENCE_REMOTE_REPOSITORY`), and checks it out at
  `.worktrees/cev-TASK-SIDE` there. `sources.tsv` in the task records each
  side's local checkout, its HEAD, and the commit that was built, which is the
  revision `shots/manifest.tsv` names. `start` and `pair` check that the build
  on the host matches that commit before launching it. Every untracked file
  that isn't ignored goes to the host, so make sure a stray file, such as a
  local `.env`, is ignored or removed before you build.
- **Builds.** A main commit the host's
  [sentinel](#watching-main-after-merges) has built compiles nothing: the
  host copies its executables. It builds only the tips it checks, usually one
  commit in each burst of merges; a task that builds another main commit as
  its before side keeps that build there too, and the six newest stay; `ls
  ~/.local/state/cagents-main-sentinel/builds` on the host lists them. A side
  the host already holds, built from the same files with the same build
  arguments, is neither built nor sent again.
  For a browserless `pair` with default compiler settings, a `--before`
  revision uses the nearest cached commit on the same ancestry when the
  commits between them leave every path in the after-side patch untouched.
  The patch is measured from the merge base of the requested before and
  after revisions. The cache entry must contain the executables for the
  current runner's build arguments. If no safe entry is available, the requested
  revision is built. `pair` prints the pin and records the requested and
  built commits in `sources.tsv`. Retrying the same task, before ref and after
  snapshot reuses the pin even if the ref moves. If the task still has the
  sentinel executables, it uses them even after the sentinel evicts its copy.
  Use a new task to select a fresh baseline for the same inputs.
  Any other checkout builds through its own `scripts/cargo-gate`, in its own
  build slot and target as `mise run dev` does, so what you already built for
  the change is reused while that slot is free; the three executables then go from here to the task,
  sent as differences from the task's previous ones. Any other revision builds
  in a shared slot on the host. Take each side from one of those six commits
  where one will do, and it compiles nothing.
- **One After build for several tasks.** `pair --after SOURCE --after-from TASK`,
  or `build SIDE SOURCE --from TASK`, copies the executables that TASK's after
  side already holds on the host instead of compiling. It takes only a
  finished browserless build of exactly SOURCE's commit, made without compiler
  settings such as `RUSTFLAGS`, and refuses any other. An integration of
  several changes is then built once and each change captured from it in a
  task of its own, with its own steps and fixture, up to as many at once as
  there are native slots. Say in the PR that the After images show that
  integration rather than the branch alone.
- **One tool.** Both sides run the `native-evidence` and synthetic provider of
  the checkout you run it from, copied to `.worktrees/cev-TASK-tool`, as a local
  run would. Each side has its own source checkout on the host, including
  when you build the checkout you run the tool from.
- **The task.** Its directory's name, 1–18 letters, digits, dots, hyphens or
  underscores, names `~/.local/state/cev/NAME` on the host. Locally it holds
  `shots/`, their originals in `raw/`, and `sources.tsv`. Run one `build`,
  `pair`, `start`, or `clean` at a time per task. A second command refuses
  until the first finishes. `where` prints the host's paths. The host
  records which machine and task directory a task belongs to, and refuses
  every command from another, and leaves alone one it didn't start, such as
  a task someone runs on the host directly, so two agents that pick the same
  name don't build, stop or clean each other's work: name the task after your
  PR, such as `pr2282-reopen`. Only `build` and `pair` take a name on the
  host; `status`, `fetch` and the rest never claim one. A task an earlier
  version of the route started has no record: the refusal prints the one-line
  command that claims it, to run on the host if the task is yours. On the
  build host itself, run `scripts/native-evidence` without `--remote`; a task
  directory that is the host's own is refused.
- **Fixture paths.** `{fixture}` in `cli` and `env` arguments becomes the
  fixture's root on the host, both on the command line here and in a steps
  file. A path you type into a file chooser is a host path, so put the file to
  attach under the fixture first, as in `evidence env sh -c 'cp ... "$CAGENTS_EVIDENCE_FIXTURE/home/project/"'`.
- **The fixture project.** The default project is `{fixture}/home/project`.
  It lies in the fixture's home, which the app writes as `~`, so the app shows
  its paths as `~/project/...` rather than the host's home directory and login
  name. `{fixture}/project` links to it for older steps, and the app resolves
  the link when it opens the project; name it `{fixture}/home/project` all the
  same, since a path the app takes as given, such as a terminal's folder,
  shows the way it was named. A task made before keeps its project at
  `{fixture}/project`, which still shows the host's home, until it is
  recreated. Anything else under `{fixture}` but outside `home` shows the
  host's home too, so keep files a view will show in the project.
- **Cleaning up.** `clean` stops the task's session, if any, and removes its
  checkouts, the refs that pinned their commits, and its task directory from
  the host. The shots here stay. If the session won't stop, `clean` removes
  nothing and says so. A side can't be rebuilt while its session
  runs, so the checkout is never rewritten under it. Stop the session first.
- **Login shells.** Every script travels to `bash -s` on standard input, so the
  host's login shell may be fish. Commands get no standard input from here.

### Publishing screenshots

Publish a PR's screenshots only with `scripts/pr-screenshots publish`, never by
committing or pushing images by hand. It refuses every image if any of them
shows an identity, then commits exactly those images under `pr-screenshots/` on
top of `BRANCH-screenshots`, without touching the checkout, its index or its
branch, pushes it, and prints the immutable links with a Before/After table
for each `before-NAME.webp` and `after-NAME.webp` pair:

```sh
scripts/pr-screenshots publish ~/.local/state/cev/pr1234-prs/shots/{before,after}-channel-prs.webp
```

`BRANCH` is the current branch unless you pass `--branch`. Run
`scripts/pr-screenshots scan IMAGE...` for the same check alone. It reads each
image's text by OCR and refuses:

- an email address, unless its domain ends in `.test`, `.invalid`, `.example`
  or `.localhost`, which fixtures use because they can never receive mail.
  `--allow ADDRESS_OR_DOMAIN` accepts one that belongs in the image;
- the address of every account cagents knows here, read with `cagents
  account list`, and the repository's Git email;
- each line of `~/.config/cagents/private-identities` (under
  `XDG_CONFIG_HOME`), a private list of names, logins and addresses that must
  never appear in a public image. `--identity TEXT` adds one for a single run;
- the login name, as a whole word, and the home directory of this machine and
  of the evidence host, as a path such as
  `/home/LOGIN/.local/state/cev/TASK/fixture/...` shows them. The evidence
  host is `--evidence-host`, `CAGENTS_SCREENSHOT_EVIDENCE_HOST`,
  `CAGENTS_EVIDENCE_REMOTE` or else fw16, asked over SSH for its own; only the
  question goes there. When it can't answer, nothing is published, so name
  another host, or `none` when the images came from this machine. OCR's `rn`
  for `m` still counts as the login.

For each of those addresses on a deliverable domain, the part before the `@`
counts on its own when it has five or more characters, so an address OCR
misread or the UI cut off is still found. A scaled asset such as
`logo@2x.png` and a forge's `git@github.com` are not addresses. Matching ignores case and spaces and reads the symbols OCR
mistakes `@` for, such as `©`, as `@`. The report masks what it found.

OCR needs tesseract with English data. Where this machine lacks it, the
images, but never the identities, go over SSH to `--ocr-host`,
`CAGENTS_SCREENSHOT_OCR_HOST`, `CAGENTS_EVIDENCE_REMOTE` or else fw16, which
has it. When no OCR can run, nothing is published.

To mask an identity, edit the copy in `shots/` and publish that; the tool's
original stays in `raw/`, which `publish` refuses. OCR misses tiny, faint or
stylized text and avatars, so look at each image too: a clean
check does not prove an image is safe. Prefer fixture accounts to masking.

### Pictures for several changes

`scripts/evidence-batch run BATCH CHANGE... --after UNION --after-from TASK`
takes the pictures of every pull request or branch in a batch from one build,
with `pair --together` for each. A change brings its own steps: a file its
branch adds or edits, or one registered with
`scripts/evidence-batch register CHANGE FILE...`, which wins. The file is an
ordinary steps file with its session's options in a comment:

```sh
# evidence options: --width 1200 --codex tool-rows
# evidence both: list menu
# evidence after-only: undone
```

`both` names the pictures each side must have: without it, one that neither side
reached goes unnoticed. `after-only` and `before-only` name those the other side
can't have. `optional` names pictures that may be missing, and `before: REV`
gives the file a before revision of its own. Options that need a build of their
own, such as `--integrated` and `--cef`, can't be used with `--after-from`.
`scripts/evidence-batch steps CHANGE...` prints what a run would use.

Before anything runs, the command refuses a change with no steps, or that isn't
in the union, and it says when the union has an earlier head of one. It reports
each change as it finishes: where a side stopped, which pictures are missing,
which pairs show no difference, and which may show an identity. It makes a
contact sheet for each, Before left and After right, with anything wrong in red
at the top, in `~/.local/state/cev-batch/BATCH` here and on the build host.
Running it again takes only what wasn't complete, or everything with `--again`.
Runs with the same BATCH share their files, so pick a name nobody else uses.
`scripts/evidence-batch cancel BATCH` ends the pairs under way and starts no
more.

Look at every sheet before publishing: the command can't tell whether a picture
shows the change. Then publish the pictures themselves, from
the `pairs:` directory its report names, with `scripts/pr-screenshots publish`.
A sheet isn't for publishing: one that isn't complete may show where a side
stopped, which isn't checked for identities. Say in each pull request that its
After images show the union, and what is in it.

The fixtures and `native-evidence` come from the union, or from the commit
`--tool` names. Offline coverage: `python3 -I -B tests/evidence_batch.py`.

## Installer and package checks

Repeatable upgrade-policy checks:

```sh
mise run test:cli -- --test cli_contracts installer_lifecycle_contract::
scripts/smoke-package-upgrades
```

The second command requires Bubblewrap and `dpkg`. It uses an unprivileged,
networkless root filesystem with fixture executable processes. It installs,
upgrades, and removes fixture Debian packages with the generated maintainer
scripts, checks that an upgrade leaves a running service alone and a removal
waits for it, and preserves unrelated files and fixture user data. It does not
signal the host daemon or install anything on the host.

## Installing your checkout

`scripts/install-local` replaces your installed cagents with the committed
`HEAD`:

```sh
mise run install -- --build-host fw16
```

It builds the matched application set with the `local` Cargo profile,
versioned `<version>+local.<short sha>`. That profile keeps release identity
and optimization but skips link-time optimization and single-unit code
generation. Each build is incremental, so after the first one only changed
code is recompiled. The new build's `cagents daemon upgrade` shows the
affected sessions and asks before replacing anything. The public `cagents`
command keeps serving the current installation until the replacement daemon
is ready. `--stage-only` stops after staging and prints the command to
finish later. Rerunning the script for the same stage revalidates its saved
archive and installed files. If the temporary archive has expired, the
script rebuilds it. A stage with an archive receipt requires the exact
original archive digest. If another update changed the source, the installer
binds the verified stage to the version serving now. For an older interrupted
stage with neither a receipt nor a source marker, stage a build from a
different commit to leave the ambiguous tree available for inspection.
The local cache collector keeps the stage archive while its installed version
directory exists, including after rollback. It can reclaim entries at least
two weeks old once the version directory is gone.
A source daemon whose protocol live updates do
not start from is refused before anything changes; follow the cold
installation the refusal describes.

The build runs in the repository's `.worktrees/.install-local`, a detached
checkout the script owns, so its target directory stays warm and edits in your
other checkouts never reach the binaries. With `--build-host`, `HEAD` is pushed
to `refs/cagents/install-local` in the repository at the same path on that host
and built there. The archive is copied back, and the script refuses it if it
needs a newer glibc than this machine has. Uncommitted tracked changes are
refused so that the version names its exact source. If that version is already
current, the build is skipped. Local builds follow the same retention policy as
published releases. [Installed version retention](installation.md#withdraw-or-re-select-a-staged-build)

The script first fetches and checks what `HEAD` is, because a checkout nobody
updated would install old code. It refuses a detached `HEAD` that is not the
tip of `origin/main`, and a branch that is behind its upstream, and prints the
command that updates the checkout, such as
`git checkout main && git pull --ff-only`. Pass `--this-commit` to build that
exact commit anyway, for example to install a known-good build again. Any other
branch is built, and the script names it.

Published releases still come from `scripts/build-release-linux`; see
[Releasing](releasing.md).

## Rehearsing an update

`scripts/rehearse-update` runs installed archives in a disposable user environment.
It measures what an update does to two windows, their saved panes, channels,
agents, chats, terminals and a long-lived terminal child. It never builds or
changes product code. Use a fresh, absent root outside a checkout, under
`/var/tmp`, `/tmp` or `/dev/shm`, at most 40 bytes long, such as `/var/tmp/cr/u1`.
`init` records its absolute path in `.rehearse-update`; `cleanup` requires that
marker to match the root before removing it.

Run from a genuine user shell. A hosted agent uses plain `ssh fw16`; never
remove or forward `CAGENTS_AGENT_AUTHORITY`, `CAGENTS_AGENT_TOKEN` or
`CAGENTS_SESSION_TOKEN` to bypass the harness's refusal. On fw16, fetch the
branch and use your own worktree under the repository's `.worktrees/`.

Each input directory must contain
`cagents-VERSION-x86_64-unknown-linux-gnu.tar.gz` and `SHA256SUMS`. Supply the
matching revision's `install.sh`, for example from `git show SHA:install.sh`.
The archive bytes, rather than the harness checkout, select the tested code.

```sh
scripts/rehearse-update --root /var/tmp/cr/u1 run \
  --old-dir /var/tmp/cagents-rehearsal/builds/0.1.3+local.991daa43e \
  --old-version 0.1.3+local.991daa43e \
  --old-installer /var/tmp/cagents-rehearsal/builds/0.1.3+local.991daa43e/install.sh \
  --new-dir /var/tmp/cagents-rehearsal/builds/0.1.3+local.d25093651 \
  --new-version 0.1.3+local.d25093651 \
  --new-installer /var/tmp/cagents-rehearsal/builds/0.1.3+local.d25093651/install.sh \
  --answer yes
```

The scenario installs OLD, starts a KWin virtual desktop with nested niri,
opens the main and `second` windows, seeds offline work, records and captures
both windows, stages NEW, and invokes the staged CLI's `daemon upgrade` on a
controlling pseudo-terminal. `--answer` responds to each observed `[Y/n]`
confirmation; `--yes` instead passes the updater's approval flag. `--working`
is typed at the choice offered while agents are mid-turn (empty presses Enter,
which waits for them; `i` interrupts them). `--stop` is typed at the destructive
stop list; it defaults to empty, which cancels, so a rehearsal stops panes only
with `--stop stop`, as a person would type. Extra upgrade flags use
`--upgrade-arg=--interrupt`; the harness adds no policy automatically. Refusals are measured outcomes: even
a deliberately expected refusal, such as `--uncarryable`, reports `Outcome: FAIL`.

NEW's own worker runs this staged path, as it does for `scripts/install-local`.
Update from the app and OLD's installed worker
runs the whole update, including the checks after NEW starts. Add `--feed DIR`
to rehearse that path: DIR is a file feed holding NEW's signed bundle
(`scripts/release feed`), and the feed's archive must match `--new-dir`. OLD's
own `cagents daemon upgrade --version NEW` then finds NEW in the feed and starts
the update worker the app's Update button starts; the CLI, rather than a window,
answers its review. A rehearsal or development
build reads the feed as `CAGENTS_UPDATE_FEED`. An unmodified published build
ignores that variable and asks github.com, and the private user's curl answers
those release URLs from the feed, so the published previous release can be the
OLD side when NEW's bundle carries a signature from a key in
`src/update/release-keys.pub`; a published build ignores rehearsal keys. On the
staged path, an update that exits 0 passes only when its status ends `Complete`
for NEW with no refusal. On the in-app path OLD's worker writes that status and
OLD's CLI exits on it, and a worker older than NEW may record Failed for an
update NEW's windows rightly accept (#3877). There NEW must be serving and every
window must reopen on NEW. No window may show "Update failed" or "Update not
installed" from reopening until the worker has exited and 12 seconds more.
After that, the harness reads settled header tooltips and opens any notices
control. For completed updates with bundled header icons, it hovers positions
that could contain a control and checks the remaining positions again for any
newly painted controls. It reuses OCR for identical image tiles. An update
control asking to retry or reopen fails the run, as does any error notice or
warning about the update. All of
it is kept in `records/after/update-shown.json`. Only OLD's protocol refusal
of NEW becomes a note in the report; any other status that is not `Complete`
still fails the run. The Notes also say when a window was seen confirming
"Updated to cagents NEW". The watch is not expected to see that confirmation,
so the Notes say nothing when it was not seen. The confirmation is a notice
whose text is painted only in the notices popover or tooltip. It retires after
six seconds of the window being focused. Each round focuses every window in
turn, and the popovers are opened only after the job has settled, by which
time those six seconds have been spent. Add `--empty-window` to open a third window holding nothing:
reopened, it reports ready at once, so its first read of the status races
OLD's worker still verifying NEW. Add `--restart-after-update`, on either path, to then close
every window, stop NEW's daemon and reopen the windows, as after a reboot. It
runs once the update has passed, and requires new window processes and a new
daemon. The windows must still show no failure
(`records/after/update-shown-after-restart.json`); there an error notice
counts only when it is about the update, since stopping the daemon ends its
terminals and the windows rightly say so. The update's status
must then read `Complete` for NEW with no refusal: by then NEW has had its
chance to settle a Failed record from OLD's worker. The private runtime
directory is not cleared, as a reboot would clear it. It can't be combined
with `--ceditor`.

`init` refuses a root with a `.git` in its ancestry, as recovery storage does.
A sandbox that masks `.git` in its writable roots (Codex's does) leaves an empty
`/tmp/.git` or `/var/tmp/.git` behind. When the refusal names one, use a
`/dev/shm` root and clean it up when the run ends, and run the harness tests
with `REHEARSE_UPDATE_TEST_PARENT=/dev/shm`.

Add `--ceditor /var/tmp/cagents-rehearsal/builds/ceditor-07e7efc/bin` to launch
that build with its matched `cagents` and `cagentsd`, in the same private runtime.
The scenario verifies its mapped window too. To verify the editor shipped with
NEW, use `--bundled-ceditor`. After the successful update and any requested
restart, the scenario opens the private user's installed `ceditor` command. It
checks that the editor paints a window from the selected release, the public
CLI reports the same version, and the matched daemon is still serving.
It saves the result in `records/after/bundled-ceditor.json` and the window in
`shots/after-ceditor.webp`.

The default seed includes Claude
chat and console agents, an offline Codex app-server, two untitled conversations
in one project, a channel containing ` Details: `, a shell and `sleep 86400`.
Use `--untitled 0|1|2`, `--no-codex`, `--no-console` and `--no-child` to vary that baseline.

Use `--scale-chats 120` to rehearse a daemon that has run for days: it also
opens that many chats, every third one Codex, across both projects. Each opens
with `--scale-entries` earlier messages (default 400) of about `--scale-bytes`
each (default 1536), then settles idle, so the update records long transcript
pages without treating the chats as working. The Claude fake reads
`fixture-long-history` and `fixture-first-turn-seconds` at launch, and the
Codex peer reads `history` from `codex-fixture.json`; the seed removes those
settings once every scale chat is idle, so later launches are unaffected.
Spawns wait for a free slot, as the daemon runs at most eight agents a person
starts at once, so seeding 120 chats takes several minutes; it therefore cannot
be combined with the working or natural-idle cases, whose Codex turn would end
first. `scale-seed.json` records the counts and seeding time.

Use `--queue-behind N` to rehearse work waiting behind a running turn. Once
the seed is verified, it sends `chat-alpha`, whose first turn is still running,
N prompts with `agent send` and, after the first of them, one message with
`send`. Each holds a unique token. The daemon holds at most 64 prompts and
messages behind a run, so N is at most 63, or 62 with `--send-while-draining`. `--send-while-draining` also sends
one prompt the first time the confirmed update waits for turns to finish,
which the update must hold for NEW. The update waits only for conversations it
replaces, not for the carried Claude chat, so give it one to wait for, such as
`--codex-pause 60`. Otherwise it moves on to saving windows at once, and the
daemon refuses that prompt until the update ends, which makes the case
invalid. `--queue-behind` needs `--turn-seconds SECONDS`,
which has every turn of `chat-alpha` end by itself after that long, the first
included, so a queue keeps the agent working. Other seeded Claude sessions keep
their usual turns. The update carries the Claude
chat's retained actor, running turn and all, so the queue moves only once that
turn ends. Make the turn outlast seeding and the update's review, or the queue
starts before confirmation. The seed writes it to
`home/.claude/fixture-turn-seconds` until `chat-alpha`'s provider has started.

The Claude fake appends each turn's start and end to
`home/.claude/fixture-turns.jsonl`. Each line names the time, the provider's
process, the executables above it (the `cagentsd` that started it among them)
and the prompts it took. A provider carried across the update keeps OLD's
holder above it, so the scenario also records who holds the daemon lock
(`logs/daemon-owners.json`). After the update, the scenario waits for every
queued run on NEW and writes `records/after/queued-work.json`. The run fails
if an item started more than once or never, appears in the transcripts other
than once, started out of the order it was sent, or started after confirmation
while OLD still held the daemon lock. It also fails if a run ended other than succeeded, or if an
update transcript line calls work lost or not sent. With
`--upgrade-arg=--wait-for-idle` and `--turn-seconds`, at least one queued item
must have been left for NEW. The drain, from confirmation to closing windows,
must also end within 15 seconds of the Codex turns that were running at
confirmation (in `logs/codex-provider.jsonl`), since those are what it waits
for. The update's phases
and their times are in `logs/update-phases.json`, and the report's "Queued
work" section lists the key numbers. In every scenario, each Claude transcript
recorded in `records/before/transcripts.json` must be an unchanged prefix of
itself afterwards (`records/after/transcripts.json`).

`--hold-modifier` presses the private New terminal shortcut twice before the
baseline record. The first terminal it opens sees the shortcut's modifiers go
down, then loses focus to the second before they come up, so its view never
releases them (#5564). `held-modifier.json` names both terminals. The CLI
cannot show whether the hold took: an OLD without the fix refuses the update
with "Terminal input or control is still pending".
Add `--held-tui` to also start `vi` in that terminal with `terminal write`,
which leaves the hold in place. The result is an idle, unviewed TUI holding a
modifier. The update must not refuse for it, and `vi` must still be running
there afterwards.

`--expect-continued-run` requires the seeded Codex agent's run, which the
update stops (#5571), to carry on as the same run. Its run must end Succeeded,
and its conversation must start a new turn after confirmation, before the run
ends. The Codex turn must still be running when you confirm, so pair this
option with a long `--codex-pause` such as 90, and don't use `--wait-for-idle`.

`--background-agents` also seeds `chat-subagents`. It is a Claude chat whose
busy first turn starts two background agents: the fake's `fixture-subagents`
switch is present only while that chat's provider starts. No update output may
refuse its background agents or a pending terminal. The review must do one of
two things:
- Name the chat. If the update interrupts the chat's turn, the review must
  have said so.
- Carry the chat on. The review counts it under Keep running, its turn is not
  interrupted, and the same run is still running after the update.

All three options record what they found in `records/after/carried.json`.

Four options change a person's work while the confirmed update is under way.
Each opens its own chats and terminals after the baseline record, so the
comparison ignores them, and what they found is in `during-update.json`:

- `--close-while-waiting` closes a listed chat and terminal and renames another
  chat while the update waits for turns to finish. It must not ask again. It
  needs `--upgrade-arg=--wait-for-idle` and a Codex turn that lasts, such as
  `--codex-pause 90`.
- `--terminals-in-handover` has a terminal exit by itself as the daemon is
  handed over, and opens another as soon as a daemon accepts it. The update
  must still be verified.
- `--kill-holder-in-handover` kills a terminal's holder, and so its program, at
  that moment. The update must be recorded unverified and name the terminal.
  Such an update has failed, so the run reports `Outcome: FAIL`; the Notes say
  that it was recorded as it must be.
- `--confirm-twice` replaces the private holder directory with a file once the
  confirmed inventory is saved, as `--uncarryable` does, and restores it when
  the update asks again. Confirmed again, the same update must complete. It
  rehearses NEW's worker, so it can't be combined with `--feed`.

`--unsent-text` types a sentence into the seeded Claude chat in the main window
and another into the seeded Codex chat in the second one, and sends neither.
After the update each must still be in its composer, and must not have been
sent. With `--restart-after-update` they are checked again after the restart,
and with `--go-back` after OLD runs again.

`--held-approval` also opens a Claude and a Codex chat whose turns ask to run a
command and wait for the person. After the update, a request that still waits
is answered with `agent answer`, and its run must then succeed. One that no
longer waits must have ended its run; a run that still reads as waiting, with
nothing left to answer, fails the rehearsal. The report's Notes say which
happened to each.

`--automation-work` creates an automation that is on, runs in the background
and has one run waiting for the person to allow a command. After the update the
automation must be set up as it was and still be on, and the run must succeed
once `agent answer` answers it, or have ended. A run that was interrupted turns
its automation off, so it fails the rehearsal. A branch is then
marked for the steward queue on NEW. It must still be marked after
`--restart-after-update`, and after `--go-back unconverted` once NEW runs
again. A converted store has no place for the queue, so
`--go-back converted` empties it.

`--go-back` returns to OLD once the update has been checked. `--go-back
converted` follows [Daemon](daemon.md#failure-and-rollback): it closes the
windows, stops NEW's daemon, runs NEW's `daemon downgrade-store` with the
schema OLD's store had, and selects OLD, which must then serve every seeded
agent, channel and automation. `--go-back unconverted` leaves the conversion
out and records what OLD's windows show. Either then selects NEW again and
requires everything to be back. All these options record what they found in
`unfinished.json`.

`--permission-reviewer` rehearses the Permission reviewer becoming a built-in
automation (#7964). Use it with a source that still has the reviewer's own
`cagents permission-reviewer` command (0.2.9 through 0.2.12). Through that
command, the seed sets a 45-minute reuse time and turns the reviewer on. It
then opens `codex-reviewed`, a Codex chat in the `Permission rehearsal`
channel. Its turn asks to run the tests and waits for approval. The offline
Codex peer plays the reviewer agent too, and the reviewer approves the
request. The seed turns the reviewer off for that chat and requires an open
reviewer agent. After the update, NEW must have the built-in Permission
reviewer, enabled, with the 45-minute reuse time. It must keep the decision
and opt-out, and every agent the old reviewer kept open must be closed. The
comparison accepts only the closing of those agents, their conversations and
their channel. Every other seeded chat, agent and terminal must survive as
usual. The evidence is in `permission-reviewer.json` and
`records/after/permission-reviewer.json`. The option needs the seeded Codex
chat and a completed update.

Use `--codex-pause 90` to keep the offline Codex turn active at the update
prompt. `--codex-never-confirm-interrupt` acknowledges interruption without a
completion receipt; `--codex-never-confirm-close` retains the connection to
exercise Prepared recovery. These options configure the same fake peer through
the private root's `codex-fixture.json`, restoring its `CAGENTS_TOOL_ROWS_*`
settings after native launches filter the caller's environment. Accepted turn
notifications and interruption requests are recorded in
`logs/codex-provider.jsonl` with their thread and turn identities.

Use `--expect-refusal interrupt` with the unconfirmed-interrupt peer, or
`--expect-refusal cancel --answer no` to decline the review. These scenarios
pass only when the exact expected refusal preserves OLD's installed version,
daemon process, windows and inventory. The interrupt scenario also checks its
30-second settlement bound and absence of an interrupted receipt.
`--require-prepared` records the checkpoint transitions and requires this job's
source proof in Prepared. `--plain-restart` then exercises an ordinary daemon
start after recovery: it pins only the private daemon by its socket peer,
executable, namespace and lock, simulates a crash with a pidfd, and verifies the
original census again through the public command. Both windows must reopen the
paused history and console without starting provider work. The original
recovered views and records remain under `recovered/`.

Comparison qualifications use the shared update census verifier's fresh usable
outcome, bound to this job and the original census bytes. That outcome can
account for a paused conversation; it cannot excuse a missing pane, changed
thread or recipe, replacement run, or unrelated daemon. A history presentation
must match the exact source projection, and a console relaunch must retain its
pane and Running run while selecting this successful job's target executable.
Cancellation additionally needs the typed interruption choice and its matching
accepted parent-turn receipt. Raw changes remain in the report alongside each
qualified disposition.

`--stall-window-after-flush SLOT` injects a window that stalls after saving: it
SIGSTOPs that source window once its `final_flush complete=true` record appears
and its diagnostics append has released the lock. `--stall-suppress-flush` also
removes that record, so the update cannot prove the save, and
`--stall-resume-after SECONDS` continues the window later. `--stall-under-lock`
instead stops the window while that append still holds the diagnostics lock.
`window-close-trace.jsonl` labels each injection and records whether the stop
landed under the lock, attributed to the window's own pid in `/proc/locks`.

Optional problem states each have their own switch:

- `--no-init`: a Claude peer that accepts work without reporting a session ID.
- `--exit-mid-turn`: a Claude peer that exits without a completion receipt.
- `--ignore-term`: a terminal job that ignores SIGTERM.
- `--uncarryable`: a live job plus OLD's `prepare-upgrade --yes
  --no-relaunch-agents` probe. Local jobs normally carry, so this option
  temporarily replaces the private holder registry directory with a file,
  retaining the directory beside it. This makes preservation unavailable and
  exercises the active-job refusal. `stop` restores the directory before
  cleanup. If preparation unexpectedly succeeds, it can stop the private
  daemon; the report identifies that outcome.
- `--unreachable`: SIGSTOP the selected terminal's private holder.
- `--fail-new-daemon`: create a checksum-verified fault archive in the marked
  private root before staging, with a daemon entrypoint that exits 1 on normal
  startup. The input archive stays unchanged. Informational,
  source-inspection and store-maintenance commands still use the candidate's
  real binary. The scenario requires the worker to report this failure, restore
  OLD as `current`, serve daemon requests again, reopen OLD's windows and retain
  the seeded work. The fault and original binary digests are saved in
  `logs/startup-fault.txt`; `logs/daemon-start-failure.txt` records actual
  execution. This option never modifies either input archive. Use `--no-console`
  to test rollback with ordinary terminals. With a managed console, add
  `--expect-console-refusal` instead: the scenario requires a refusal before
  startup, no execution receipt, the original daemon serving and all work intact.

Use `--expect-refusal window-startup` with a checksum-verified candidate
whose UI exits before presenting a frame. Pass the same fault archive in a
signed file feed to exercise the release worker. On Linux, the release worker
comes from OLD, so OLD must include the first-frame check and NEW must request
a daemon replacement. The rehearsal requires the original daemon, windows and
inventory to survive the refusal and checks the recorded failure message.

If the selected daemon has recovered and a real saved workspace fails to
reopen, the update reports `cagents daemon reopen-update-windows --job JOB`.
Run it in a terminal on the graphical desktop. It uses the selected build to
retry missing slots, verifies the original inventory and settles the update
once the windows are ready.

A failed Prepared update retains its original census and selected target.
Use the exact `daemon recover-update --checkpoint ... --yes` command printed by
that target; an old `current` executable cannot recover Prepared. A retry must
resolve the retained job before capturing a fresh source inventory. The daemon
that recovered starts no courier, schedules, automations or Work board, so that
nothing begins a turn before the recovery is verified; `cagents daemon restart`
afterwards starts them, as the recovery's report says.

A partial recovery claim with no settled outcome is intentionally not retryable.
The claim may have transferred owner custody before the process exited; it is
neither proof of success nor permission to start or replay a provider. Keep the
checkpoint, original census, claim and private update log for investigation.
Check daemon status and terminal inventory without autostart. Do not delete the
claim, relabel it as settled, or restart an older daemon to bypass this refusal.

A seeded state does not guarantee a particular refusal on every revision.
`seeds.json` preserves spawn results, OLD's actual inventories, verification
failures and the preparation probe. Retained Claude actors can carry work
without an exact resume ID on builds that support that protocol.

The root owns HOME, XDG directories, XDG_RUNTIME_DIR, CLAUDE_CONFIG_DIR and
CODEX_HOME. Fakes precede every real provider on PATH. This is environment and
fixture isolation, not an OS network sandbox. The installed daemon and editor
service use that private namespace. Terminals and holders deliberately register
transient scopes with the real systemd user manager for update fidelity, just
as the development runner does: `src/daemon/process_scope.rs` and
`src/upgrade.rs` connect to the hard-coded `/run/user/UID/systemd/private`.
Before killing private processes, `stop` attributes their cgroup scope names
using their private HOME or XDG_RUNTIME_DIR. It then checks the real user
manager's running scopes and fails if any attributed scope survives. It never
stops a unit it did not attribute to this root.

The desktop holds
`/var/tmp/cagents-fw16-native.lock` (override with
`CAGENTS_EVIDENCE_NATIVE_LOCK`), shared with native evidence work. `desktop start`
waits in that lock's queue for as long as it takes, reporting every five minutes;
only the desktop's startup after it takes the lock is bounded (five minutes), so a
busy host delays a rehearsal instead of failing it. `run` stops its desktop and all
private processes on completion; keep manual sessions short.
Do not run the harness inside `native-evidence`: both acquire the same native
lock, so the inner invocation would wait on its caller.

`report.txt` contains elapsed time, time queued for native desktop admission,
elapsed time excluding that queue, step durations, the complete update
transcript, prompts, refusals, comparison changes and seed verification.
`records/before/` and
`records/after/` contain CLI envelopes and stable `snapshot.json` inventories,
including read-only SQLite/WAL card and terminal recipe rows for each window.
`shots/` contains a WebP for each mapped window before and after. A missing
inventory is an evidence failure, not proof that no items existed. A nonzero
exit means an update refusal, lost/changed state, or a harness/evidence failure;
read the report to distinguish them. Healthy completion and chat resumption
are listed as changes without being counted as losses.

For a manual investigation, compose the same commands:

```sh
scripts/rehearse-update --root /var/tmp/cr/u1 status
scripts/rehearse-update --root /var/tmp/cr/u1 compare before after
# On a manually initialized/installed root:
scripts/rehearse-update --root /var/tmp/cr/u2 desktop start --limit 300
scripts/rehearse-update --root /var/tmp/cr/u2 launch main
scripts/rehearse-update --root /var/tmp/cr/u2 launch second
scripts/rehearse-update --root /var/tmp/cr/u2 seed --no-init
scripts/rehearse-update --root /var/tmp/cr/u2 record before
scripts/rehearse-update --root /var/tmp/cr/u2 drive --json observe --no-text
scripts/rehearse-update --root /var/tmp/cr/u2 desktop stop
scripts/rehearse-update --root /var/tmp/cr/u2 cleanup
```

`env CMD...` runs inside the private user; `app CMD...` also receives the nested
display. `ceditor start BIN_DIR`, `record NAME`, `shot NAME` and `update DIR
VERSION INSTALLER --answer yes` are available separately. `stop` retains evidence;
`cleanup` stops everything and removes the marked root. Copy reports and images
elsewhere before cleanup.
Without a running desktop, `record NAME` records no windows and expects no window stores; comparing a record taken with a desktop to one taken without reports the difference.

The harness's pure checks need no compositor, archive or Rust build, and CI
runs them as the `update rehearsal` job of the script contracts (see [Testing](#testing)):

```sh
mise run test:scripts "update rehearsal"
/usr/bin/python3 -I -B tests/rehearse_update.py -v   # one suite
```

From a hosted agent's shell, the nine tests that need the harness to act skip,
since it refuses inherited authority; CI and a plain `ssh fw16` shell run them.
The tests of that refusal still run.
The two that run `stop` also skip where the user has no systemd user manager,
and the startup bind fixture's check skips without a C compiler.

## Proving updates

`scripts/prove-update` moves a working cagents from version to version and counts
what it lost. It builds on `scripts/torture-restart`, which kills one version and
starts it again: a private user with offline providers that log every prompt they
get. Chats are in the middle of a turn when the service changes, and afterwards
each turn and terminal is compared with what its provider or shell noted, and each
Claude chat's whole transcript with what it was sent. Run it on fw16 from a plain
`ssh`, as the rehearsal.

```sh
# Between directories that hold a matched cagents and cagentsd:
scripts/prove-update --version old=DIR --version new=DIR --route old,new,old --way update

# A release that updates itself from a feed (see scripts/release feed), and goes back:
scripts/prove-update --install RELEASE_DIR --feed FEED --windows --back

# The same, with a restart of everything in the end, as a release is rehearsed:
scripts/prove-update --install RELEASE_DIR --feed FEED --windows --button --app --restart --providers codex
```

- `--way kill` (the default) kills the old service and starts the new version, and
  nobody asks for anything in between. `--way update` asks the service to change
  while commands go on: typing, prompts and listings. It takes the `bin` folders of
  versions that know the question, which those up to 0.2.19 don't. `--strikes` then
  kills one of the processes at another point of every switch, and with `--unasked`
  no client is there that could start the service again: it has to come back by
  itself, or within 2 s of the first client where the strike left no process.
  `--installer` has another installer begin during every switch and keep services
  from starting for 2 s, or as many as it says, up to 60; the held turns take that much
  longer. The switch is asked for again when it
  was put off for that, and fails when it gave up for another reason. Each line says
  whether the installer was in the way, and a run in which it never was fails. With
  `--install` it is at work before Update is pressed: no other version may serve before
  it is done, the service has to go on by itself within 5 s of its end, and the command
  that asked must not have failed. A release up to 0.2.19 has nothing it could hold up.
- `--chats 80 --terminals 30 --providers codex,agy,muse,omp --other-chats 2` is a
  large workload, and `--past 1200` puts that many closed agents with their runs
  into the store.
- `--rounds N` walks the route again, for many switches in a row.
- `--flushes` counts what the service flushes to disk during a switch with `--way
  update` (not `msync`), and how often it looks through all processes, with `strace`.
  Some flushes run side by side, so their times add up to more than a client waits.
  `strace` slows the switch, so no time limit applies, and a traced service takes
  every caller for a sandboxed one.
- `--steps` keeps how the old service let go and what each part of the new one's start
  took, by their own account. With `--install`, for releases from 0.2.20 on, it starts
  the installed service again, as only one that is started here writes `service.log`.
- With `--install` on Linux, both versions take `scripts/prove_update_github.py` for
  github.com. A published service from 0.2.20 on asks GitHub itself, whatever
  `CAGENTS_UPDATE_FEED` says, and the version it updates to asks once more whether it is
  still offered. Both honour `HTTPS_PROXY` and `SSL_CERT_FILE`, so they download the feed
  over HTTPS as people do, and nothing here reaches the network. The report's
  `github_bytes` says how much they fetched, which a rehearsal of a release requires.
- `--button` clicks Update in the window. Otherwise `cagents update` asks for the same.
- `--report REPORT.json` also keeps the pictures of a run with failures, in `REPORT.shots/`.
- `--app` goes through what people do with the app once the update is over, in
  `scripts/prove_update_app.py`: it makes, runs and pauses a bot, deletes a worktree
  before and after closing the terminal in it, stops a turn with a prompt waiting and
  reopens a chat whose provider was killed. With `--windows` it also presses the main
  controls with the pointer: tabs and their x (focused or not), the sidebar and its search,
  a new chat's Send, Stop and permissions, the + of the tabs, a permission request and the
  window's own buttons. It finds them by their accessible names, so change the script when
  you rename one; `tests/prove_update_controls.py` says which. Each part looks at what
  became of it: in the service's answers, the provider's ledger, on disk or in the window.
  `--app FILE` takes that script from another commit, whose app is the one updated to.
- `--restart` closes the window in the end, stops the service and starts both again, as
  after a reboot. The bots and channels from before must all be there and every chat's
  conversation whole. Terminals end with a service that is stopped, so a new one must
  open and take a line. Those of before have to outlive the update itself.
- `--computers 3` links three private users, over an `ssh` of its own, and presses
  Update on the first.

It fails when a prompt, a terminal's line, an approval or a run is lost, doubled
or stuck, when a chat's permission mode differs, when a turn finished and its run
says otherwise, when another version serves than was asked for, or when no chat was at
work, and names each. With `--windows` it also fails when the window stays on the old
version or shows something else once it has followed, when it gave up on the chat it
shows, which was started from the command line, and when that chat isn't connected and
in view at the end. The window's chat holds a draft, which must be in view after every
switch and restart and never be sent, and the last version must bring an editor that opens.
Where commands go on
during the switch, none may fail, and none may wait: 300 ms without a service that
serves is the most, 2 s after a strike, and a command may take that much longer than
twice what it took before. Updates from 0.2.19 are timed without a limit, and a command that
was told to try again shortly, or whose service had just gone, is sent again.
`--report FILE` keeps every number, with the share of a switch in which something on the
computer waited for a CPU, the disk or memory (`cpu_stalled`, `io_stalled`,
`memory_stalled`) and the CPU time used by everybody (`cpu_s`) and by anybody but this proof and
its private user (`others_cpu_s`). A busy computer takes up to three times as long for the
same switch. The limits stay the same, but a failure that took too long says `too_busy` if
it met its limit without the time others can have cost it: `cpu_stalled` times their share
of the CPU time, for as much of the wait as was measured, until the new version
served (`measured_ms`). A version that keeps the CPUs busy itself isn't excused. `--quiet SECONDS`
waits at most that long before a switch for a moment with a `cpu_stalled` below 0.2. `--keep` keeps the
private user's files, with what the service said in `service.log` (`--way update` or
`--steps`, up to a strike after which a client started it).

`scripts/prove-network` presses Update on one of three linked private users, each
with a release installed and a service of its own, and puts something in the way:
a computer that sleeps or has no service, a new version that doesn't start here or
there, and the way back. It takes two to three minutes for each of its scenarios,
which `--help` lists.

```sh
scripts/prove-network --install RELEASE_DIR --feed FEED [SCENARIO ...]
scripts/prove-network --install RELEASE_DIR --published VERSION [SCENARIO ...]
```

The second line updates one published release to the one GitHub offers everybody, with
its real signatures. Every computer then downloads what changed, some 100 MB.

## Troubleshooting

| Symptom | What to do |
| --- | --- |
| `required command not found: zig` | Run `mise run setup`, or install Zig 0.17.1 and put it on `PATH`. |
| `Config files in .../mise.toml are not trusted` | Run `mise trust` in that worktree, or trust the whole checkout with `mise settings add trusted_config_paths PATH`. |
| Something else is missing | `mise run doctor` names each missing prerequisite and its fix. |
| The UI talks to an old daemon after you changed daemon, host, or IPC code | Relaunch with `--fresh-daemon`. |
| `the daemon (process PID) did not exit within 30 seconds of SIGTERM` | `--fresh-daemon` stopped the instance's daemon and waited for that process to exit; it is still stopping its sessions. Let it exit (`ps -p PID`), then retry `--fresh-daemon`. |
| `instance NAME daemon did not stop within 5 seconds` | `--stop-instance` stopped the daemon with a CLI that may predate waiting for exit, and its socket remained. Look for the lingering daemon with `pgrep -a cagentsd`, let it exit (or stop that process), then retry. |
| Compilation exhausts RAM or swap | Lower `CARGO_BUILD_JOBS`, omit `--browser` when not needed, and build through `scripts/cargo-gate` rather than starting builds side by side; see [resource usage](#build-and-test-resource-usage). |
| A UI problem needs logs | Add `--debug --log-file /tmp/cagents-ui.log` and read the file after reproducing. |
| New links do not open when the embedded browser is unavailable | Install `xdg-utils`, or use a desktop with a working portal. |

## Scripts and mise shims

A mise shim on `PATH` under a moved `HOME` or `XDG_DATA_HOME`, as in a fixture, finds
itself and re-executes without end: no error, and the process keeps its pid and
restarts forever, outliving a `timeout` on its parent. So scripts here name
`/usr/bin/python3` rather than finding `python3` on `PATH`, and a host running them
needs it there. `scripts/cargo-gate` also sets `MISE_DATA_DIR` from the shims directory
on `PATH`, so what it runs can move `HOME` without that loop.

Separately, a shim under a `mise.toml` that mise has not been told to trust stops at
mise's trust prompt and waits for an answer whenever its stderr is a terminal, even with
stdin from `/dev/null` or stdout piped. The gate's own helpers no longer reach it, but
`scripts/cargo-gate exec python3` and a bare `python3` still do. The gate does not answer
for you, because trusting a checkout's configuration is your decision. Run `mise trust`
in a new worktree, and in the checkout above it if that isn't trusted either, or
trust them all once with `trusted_config_paths` (see [Prerequisites](#prerequisites)). Taking
the shims off `PATH` also avoids the prompt, but removes the tools only they provide,
such as `zig`. With stderr elsewhere mise skips the untrusted file instead, so a tool
only that file pins can fail at once with `No version is set for shim`.

A harness of your own that moves `HOME` should take the shims off `PATH` and name the
tools it needs by their real paths. mise keeps its trust list under `HOME`, so setting
`MISE_DATA_DIR` stops the loop but not the prompt. Run it in a systemd scope with a time
limit too, which stops everything it started.

## Standalone editor

```sh
scripts/run-ceditor-development /path/to/project
scripts/run-ceditor-development /path/to/file.rs
scripts/run-ceditor-development --review-alerts /path/to/project
scripts/install-ceditor                  # default prefix ~/.local
scripts/install-ceditor --prefix /absolute/path
```

Preview supports UTF-8 text, including extensionless files. Plain text preserves
its literal content; extensionless `README` uses Markdown. Mermaid fences in
Markdown and standalone `.mmd` / `.mermaid` files render natively, without a
browser or Node.js. The native renderer supports flowcharts, sequence, class,
state, ER, pie and other Mermaid diagram types; it may differ from Mermaid.js
in styling or syntax coverage. Unsupported or oversized diagrams keep their
source visible alongside an error. Rendering is debounced, uses at most two
workers, and retains at most 24 diagrams / 32 MiB of pixels per document.

The development runner uses an isolated application and settings identity.
The editor runner and installer require Python 3 to read executable paths from
Cargo's build output. This honors configured targets and output directories,
including `build.target` in Cargo configuration and `CARGO_BUILD_TARGET`.

Desktop alerts are sent through the notification portal under the daemon's
application ID. When the portal accepts that ID, the daemon owns it on the session
bus and receives clicks as `org.freedesktop.Application.ActivateAction` calls
carrying the notification server's activation token, which the compositor
validates before granting foreground activation. The portal only accepts IDs with an installed desktop entry; without
`dev.cagents.Cagents.Development.desktop`, development alerts fall back to the
portal's `ActionInvoked` signal, which still selects the pane but may carry no
token, and Wayland compositors such as niri then leave the window unraised.

Successful registration and action routing do not guarantee foreground activation.
Native validation with KWin 6.4.4 and COSMIC Notifications alpha 7 observed the
correct conversation and acknowledgment while the notification service returned
a refused activation token and ordinary X11 activation requests left the window
behind the active window. The existing-window X11 path does not yet propagate an
X11 startup-notification ID; granted foreground activation on this combination
remains unverified. Focus remains subject to the compositor's policy.

Standalone Ceditor review alerts use the daemon notification broker. The full
Cagents release installs Ceditor beside its matched CLI and daemon, so both
applications use the same per-user service and update together. Ordinary
editing works without a running daemon.

The editor-only archive and `scripts/install-ceditor` still support development
and editor-only installations. They keep their matched companions in a private
`lib/ceditor` tree and expose `bin/ceditor`. At the default prefix,
`scripts/install-ceditor` keeps the source build selected across later signed
Cagents updates. See
[what the installer does](installation.md#what-the-installer-does) to switch
back to the bundled editor. The `--review-alerts` development
runner builds the CLI, daemon, and editor in separate feature lanes. The daemon
starts lazily when GitHub review requests are scanned. Opening an alert for the
other application requires that application alongside the daemon or in an
absolute `PATH` directory.

## macOS

The daemon and UI are being ported to Apple Silicon macOS. The plan is in
issue #4045. `mise run check:macos:LANE` type-checks a lane for
`aarch64-apple-darwin` on the build host. Rust cross-checks natively, and
`scripts/darwin-cc` compiles the C that build scripts need using the zig that
`mise.toml` pins. The build host needs that target once:
`rustup target add aarch64-apple-darwin --toolchain 1.93.0` (the
`rust-toolchain.toml` channel). A check cannot link or run
anything, so behavior, and anything that needs Apple's frameworks, still has
to be verified on a real Mac.

The "macOS behavior" workflow runs `scripts/test-macos` on one of GitHub's
standard Apple Silicon runners, which are free for a public repository, each
night on `main` and by hand:
`gh workflow run macos.yml --ref BRANCH`. When the newest run on `main` failed,
[an issue](#watching-main-after-merges) says so until one there passes, a run by hand
included. It runs the libraries' tests, moves
files to the Trash, detaches and reattaches a volume, and opens the window. The
account can run five macOS jobs at once and releases need them, so don't start
it for every pull request. The same script runs on any Mac:
`scripts/test-macos system`, `daemon`, `service`, `ui` or `app`. A runner can't restart, sleep or be
scrolled with a trackpad, so those still need a person at a Mac.

