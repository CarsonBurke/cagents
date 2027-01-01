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
Each account keeps its own usage limit. Claude Code, Codex, Antigravity, Muse,
Oh My Pi, OpenCode and Mistral Vibe share one native app, across repositories
and Git worktrees.

A background service keeps your chats and terminals running. Close or restart
the window, and your agents keep working.

## Work with your agents

- **Several accounts per agent.** Add each Claude Code and Codex login, see
  how much of every usage limit is left and when one will run out, and choose an
  account per chat or let work move to another plan when one runs out.
- **Terminal or chat.** Switch a supported agent between a real
  terminal and cagents' own chat view. Speak messages with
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
  standalone `ceditor` app and updates it alongside cagents.
- **Browser panes.** Open pages in the embedded Chromium (CEF) browser on Linux
  Wayland. On macOS or when the embedded browser is unavailable, links open in
  your system browser.
- **Remote computers.** Connect to another computer's background service over SSH for
  terminals, chats, files, Git, and worktrees. See [remote computers](https://cagents.carsonburke.com/docs/devices/).
- **CLI automation.** Control projects, terminals, and channels with text or JSON
  output. [Submit prompts and read structured results](https://cagents.carsonburke.com/docs/cli/)
  without an open window, or let agents message one another. Use
  `cagents linear` to work with tickets from the command line.
- **From your phone.** The [Android app](mobile/README.md) follows your agents
  over SSH: see what needs you, read chats as they stream, answer
  approvals and questions, and send a message while it works or stop a turn.

| | |
| --- | --- |
| ![Claude Code's accounts on Auto, with their weekly usage history](website/src/screens/accounts-dark.webp) | ![A token refresh fix and its diff in chat](website/src/screens/agents-dark.webp) |
| Compare accounts and choose where new chats start | See an edit in chat |
| ![A chat about an empty cart beside the working-tree diff](website/src/screens/review-dark.webp) | ![Pull requests and branches in progress in Candidates, with what each needs](website/src/screens/worktrees-dark.webp) |
| Review the diff beside the chat | Follow the work in progress across projects |

## Install

**Linux** (x86_64, in a Wayland session): download the
[AppImage](https://github.com/CarsonBurke/cagents/releases/latest/download/cagents-x86_64.AppImage),
allow it to run as a program in your file manager, and open it.

**Mac** (Apple Silicon, macOS 13 or newer; a preview): download the
[disk image](https://github.com/CarsonBurke/cagents/releases/latest/download/Cagents-arm64.dmg),
drag Cagents to Applications, and open it there.
If macOS blocks it, choose **Open Anyway** in **System Settings → Privacy & Security**.

It installs for your own account, without root, and updates inside the app. You need
Git 2.36 or newer, and the agents you want to use, such as Claude Code or Codex.
[Installation](https://cagents.carsonburke.com/docs/installation/) has the Debian
package, an installer for the terminal that checks its download, updating and
uninstalling.

## Your first chat

1. Open **cagents** from your application menu, or **Cagents** from Applications on
   a Mac.
2. Choose **Open folder** and pick your project, or **Clone a repository** if you
   have its address and no copy yet. The same page shows which of your agents are
   ready, and how to sign in to or install the others.
3. The folder opens on a new chat. Say what you want done.

[Getting started](https://cagents.carsonburke.com/docs/getting-started/) goes from
there to a first commit. `Ctrl+Shift+T` (`Cmd+Shift+T` on a Mac) opens a terminal
beside the chat, and the
[shortcuts](https://cagents.carsonburke.com/docs/shortcuts/) cover the rest.

To see what the background service is doing, and its terminals:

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
- [Remote devices](https://cagents.carsonburke.com/docs/devices/): work on remote computers over SSH
- [Command line](https://cagents.carsonburke.com/docs/cli/): hosted prompts, results, and messaging
- [Background service](https://cagents.carsonburke.com/docs/daemon/): keeping chats and terminals running across restarts and upgrades
- [Android app](mobile/README.md): follow agents and send messages from your phone
- [Mobile API](docs/mobile-api.md): the protocol the phone app speaks
- [Development](docs/development.md): building, running, and testing
- [Words the app uses](docs/words.md): one name for each thing, and how to write the rest
- [Performance](docs/performance.md): workloads and reference results
- [Releasing](docs/releasing.md): building and publishing releases

## License

[MIT](LICENSE).
