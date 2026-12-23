<p align="center">
  <img src="packaging/dev.cagents.Cagents.svg" width="96" height="96" alt="">
</p>

<h1 align="center">cagents</h1>

<p align="center"><strong>All your agents and accounts in one window</strong></p>

<p align="center">
  <a href="https://cagents.carsonburke.com/">Website</a> ·
  <a href="https://github.com/CarsonBurke/cagents/releases/latest">Download for Linux and macOS</a> ·
  <a href="https://cagents.carsonburke.com/docs/">Docs</a>
</p>

> [!NOTE]
> This product is in beta. Expect bugs.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="website/renders/hero-light.webp">
  <img src="website/renders/hero-dark.webp" width="1245" alt="A cagents channel where Claude Code, working to its pinned plan, adds webhook retries with backoff while Codex reviews the change, beside the project sidebar and each account's remaining allowance.">
</picture>

Run Claude Code, Codex and the rest side by side on every account
you have, with your terminals and PRs.

cagents is a free, open-source desktop app for coding agents on Linux and macOS.
Each account keeps its own allowance. Claude Code, Codex, Antigravity, Muse
and Oh My Pi share one native app, across repositories and Git worktrees.

A per-user daemon owns your terminals and conversations. Close the window or
restart the UI while your agents keep working.

## Work with your agents

- **Several accounts per provider.** Add each Claude Code and Codex login, see
  how much of every allowance is left and when one will run out, and choose an
  account per conversation or let work move to another plan when one runs out.
- **Terminal or native chat.** Switch a supported agent session between a real
  terminal and a native chat view of the same conversation. Speak messages with
  local, on-device [dictation](docs/user-guide.md#dictation) (`Ctrl+Shift+Space`
  on Linux, `Cmd+Shift+Space` on macOS) powered by `cagents-dictate`.
- **Parallel worktrees and candidates.** Create a worktree from a branch name or
  Linear issue. See which agents are working, waiting, or have unread output,
  and go through every branch and pull request they leave you in
  [Candidates](docs/user-guide.md#candidates) (`Ctrl+Shift+K` / `Cmd+Shift+K`).
- **Review in place.** Read diffs, stage changes, commit, browse branch history,
  and review pull requests with GitHub's viewed marks kept in sync.
- **Keyboard navigation.** Move through a horizontal strip of chats, terminals,
  editors, and browsers. Resize panes without leaving the keyboard.
- **Built-in editor.** Edit files and working-tree diffs with syntax highlighting,
  autosave, and optional language servers. The Linux release includes the
  standalone `ceditor` app and updates it alongside Cagents.
- **Browser panes.** Open pages in the embedded Chromium (CEF) browser on Linux
  Wayland. On macOS or when the embedded browser is unavailable, links open in
  your system browser.
- **Remote workspaces.** Connect to another machine's daemon over SSH for
  terminals, native chats, files, Git, and worktrees. See [device windows](https://cagents.carsonburke.com/docs/devices/).
- **CLI automation.** Control projects, terminals, and channels with text or JSON
  output. [Submit prompts and read structured results](https://cagents.carsonburke.com/docs/cli/)
  without an open window, or let sessions message one another. Use
  `cagents linear` to work with tickets from the command line.
- **From your phone.** The [Android app](mobile/README.md) follows your agents
  over SSH: see what needs you, read conversations as they stream, answer
  approvals and questions, and send, steer or stop a turn.

| | |
| --- | --- |
| ![Claude Code's accounts on Automatic, with their weekly usage history](website/src/screens/accounts-dark.webp) | ![A token refresh fix and its diff in native chat](website/src/screens/agents-dark.webp) |
| Compare accounts and choose where new chats start | See an edit in native chat |
| ![A conversation about an empty cart beside the working-tree diff](website/src/screens/review-dark.webp) | ![Active branches and agent status in the Work board](website/src/screens/worktrees-dark.webp) |
| Review the diff beside the conversation | Check active work across projects |

## Install

cagents runs on **Linux x86_64 with Wayland**, glibc 2.35 or newer, and Git 2.36
or newer. The **Apple Silicon Mac** preview requires macOS 13 or newer.
The installers download releases with `curl` and work without a GitHub account.

Follow the installation guide for the checksum-verified installer
[on Linux](https://cagents.carsonburke.com/docs/installation/#install-with-the-verified-installer) or
[on a Mac](https://cagents.carsonburke.com/docs/installation/#install-on-apple-silicon-macos). Both install
as your user without root. On Linux you can also download the AppImage, Debian
package, or portable archive from
[Releases](https://github.com/CarsonBurke/cagents/releases).

Install the agent CLIs you want to use and sign in with your own accounts.

## Your first session

Launch **cagents** from your application menu, open **Cagents** from
Applications on a Mac, or run:

```sh
cagents ui
```

[Getting started](https://cagents.carsonburke.com/docs/getting-started/) goes from
here to a first finished piece of work. In short: choose **Open folder…** to add
a project. The same page shows which of your agents are ready, and how to sign
in to or install the others. With one ready, the folder opens on a new
conversation. Open a terminal beside it with `Ctrl+Shift+T` on Linux or
`Cmd+Shift+T` on a Mac.

Choose **New tab → Resume conversation** to reopen a saved chat, including
conversations from configured provider history. Move between panes with
`Alt+Q` and `Alt+R` (or `Ctrl+PageUp` and `Ctrl+PageDown`). Use the command
palette's **Cycle pane width** action to resize the focused pane, and
**Fit panes to window** (`Alt+Shift+W`) to show as many panes side by side as
fit, up to the **Panes side by side** setting.
On a Mac, move between panes with `Cmd+Option+Left` and `Cmd+Option+Right`,
change the focused pane's width with `Cmd+Option+R`, and fit the panes to the
window with `Cmd+Option+Shift+R`. The command palette
shows each action's shortcut, and the
[user guide](https://cagents.carsonburke.com/docs/shortcuts/) covers the rest of the workspace
and its shortcuts.

To inspect the daemon and its terminals:

```sh
cagents daemon status
cagents --json terminal list
cagents --help
```

## Build from source

You need [mise](https://mise.jdx.dev/getting-started.html),
[rustup](https://rustup.rs/), and the
[native build dependencies](docs/development.md#prerequisites). `mise run setup`
installs the pinned Zig 0.17.1 with mise and Rust 1.93 with rustup.

```sh
git clone https://github.com/CarsonBurke/cagents.git
cd cagents
mise trust
mise run setup    # install the toolchains and report anything missing
mise run dev      # build and run the development UI
```

`mise run dev` builds the matched CLI, UI, and daemon separately and uses an
isolated development instance that can run beside an installed copy.
`mise run dev:browser` also builds the embedded CEF browser host beside the UI.

`mise tasks` lists the checks, tests, formatting, and packaging tasks. See
[development](docs/development.md#tasks) for what each does, and for runner
options.

## Documentation

The user documentation is at [cagents.carsonburke.com/docs](https://cagents.carsonburke.com/docs/), built from
the guides in [`docs/`](docs/):

- [Getting started](https://cagents.carsonburke.com/docs/getting-started/): from nothing to a first finished piece of work
- [Installation](https://cagents.carsonburke.com/docs/installation/): packages, updates, and uninstalling
- [Projects and panes](https://cagents.carsonburke.com/docs/workspace/), [chats](https://cagents.carsonburke.com/docs/chat/), [review](https://cagents.carsonburke.com/docs/review/) and the [editor](https://cagents.carsonburke.com/docs/editor/)
- [Configuration](https://cagents.carsonburke.com/docs/configuration/): settings and data locations
- [Remote devices](https://cagents.carsonburke.com/docs/devices/): work on remote machines over SSH
- [Command line](https://cagents.carsonburke.com/docs/cli/): hosted prompts, results, and messaging
- [Background service](https://cagents.carsonburke.com/docs/daemon/): session ownership and upgrade behavior
- [Android app](mobile/README.md): follow and steer agents from your phone
- [Mobile API](docs/mobile-api.md): the protocol the phone app speaks
- [Development](docs/development.md): building, running, and testing
- [Words the app uses](docs/words.md): one name for each thing, and how to write the rest
- [Performance](docs/performance.md): workloads and reference results
- [Releasing](docs/releasing.md): building and publishing releases

## License

[MIT](LICENSE).
