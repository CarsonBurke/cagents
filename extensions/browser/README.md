# cagents for GitHub

Run saved cagents commands from a GitHub pull request or issue. Select **cagents** in a repository list row or page header, then choose a command. If it asks for input, enter it and select **Run**.

## Install

From `extensions/browser`, run `npm run build` with Node.js 20 or later. This copies the same JavaScript and CSS into the two MV3 packages. The build needs no npm dependencies.

- **Chromium 114 or later.** Open `chrome://extensions`, enable Developer mode, and load `dist/chromium` unpacked. For a disposable profile, run `npm run chromium` and set `CHROMIUM` to your Chromium executable if needed.
- **Firefox 140 or later.** Install the signed XPI from a release, or use `npm run firefox` for a temporary development install with [web-ext](https://extensionworkshop.com/documentation/develop/getting-started-with-web-ext/). Put `web-ext` on your PATH or set `WEB_EXT` to its executable.

With a build of cagents that includes the host installer, run `cagents browser-extension install` and start the browser from your desktop. Open the cagents app before running a command. The installer and desktop opening actions are tracked in [#6420](https://github.com/CarsonBurke/cagents/issues/6420).

For Firefox distribution, build `dist/firefox` and run the command below with AMO credentials in `WEB_EXT_API_KEY` and `WEB_EXT_API_SECRET`. Distribute the resulting signed XPI. Keep the Gecko ID and Chromium public key stable across updates. [AMO signing reference](https://extensionworkshop.com/documentation/develop/web-ext-command-reference/#web-ext-sign)

```sh
web-ext sign --channel unlisted --source-dir dist/firefox
```

## Permissions

The extension can add its UI on `https://github.com/*` and use `nativeMessaging` to reach the local cagents host. When you open the menu, the host receives a command-list request. When you run a command, it receives the command ID and revision, the GitHub host, owner, repository, kind and number, a unique request key, and any input you entered. The extension makes no external requests, and sends no GitHub credentials, page titles or bodies. Firefox describes the subject and input sent to the local app as browsing and website activity. Firefox private windows disable the extension because cagents can save command runs. [Firefox data consent](https://extensionworkshop.com/documentation/develop/firefox-builtin-data-consent/)

## Host contract (for #6420)

| Setting | Value |
| --- | --- |
| Native-messaging registration | `cagents_browser_host` |
| Chromium extension ID | `cmofippendcfjcihbiieabffeiioaffg` |
| Firefox add-on ID | `browser@cagents.dev` |

Chromium permits underscores in native manifest names. The registration points to the `cagents browser-host` executable entry point. The host reads and writes UTF-8 JSON frames over stdio with a 4-byte little-endian length prefix and a 64 KiB limit per incoming frame. [Chromium native messaging documentation](https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging#native-messaging-host)

The extension opens one `runtime.connectNative()` port per operation. The first frame on each port is `{type: "hello", api_min: 1, api_max: 1, client: {name: "cagents-browser", version}}`. The host replies with `{type: "welcome", api: 1, server_version}` or an error. After a welcome, the extension sends one `{type: "request", id, op, params}` on the same port. The host writes one final reply with that request ID and exits. The handshake reply and the final reply are the complete response stream. The extension disconnects after the reply or deadline. The deadline covers the entire exchange and is 10 seconds for listing and 30 seconds for starting a run.

The envelopes are defined by [`crates/mobile-api`](../../crates/mobile-api). The command payloads and responses are recorded in [`test/fixtures/native.json`](test/fixtures/native.json).

- `list_commands` takes empty `params`. Its reply is `{type: "ok", id, commands: [...]}` with summaries containing a UUID `id`, positive integer `revision`, `name`, optional `description` and `input` label, and `accepts` set to `nothing`, `pull_request`, or `issue`.
- `run_command` takes `command_id`, `revision`, a UUID `idempotency_key`, and optional `input` up to 4096 UTF-8 bytes. For pull request and issue commands, include `subject` as `{host: "github.com", owner, repo, kind, number}`. Omit `subject` for a command that accepts `nothing`. The extension trims input and requires text when the command provides an input label. The reply is `{type: "ok", id, session}` with a conversation UUID.
- Errors use `{type: "error", id, error: {code, message, open_url?}}`. Omit `id` on a handshake error. The extension recognizes the codes below and presents a generic failure for other codes.

| `error.code` | Meaning |
| --- | --- |
| `unsupported_api`, `unknown_op` | The client and host are incompatible. |
| `daemon_unavailable` | The daemon is down. |
| `unknown_repository` | The repository has no matching project. |
| `already_running` | The command is already running. Include its `cagents://conversation/<uuid>` in `error.open_url`. |
| `confirmation_required` | The run needs approval in cagents. |
| `peer_scope_refused` | The browser needs to be opened from the desktop. |
| `command_changed` | The requested command revision is out of date. |

The desktop integration handles `cagents://open` and `cagents://conversation/<uuid>` for the toast and recovery links.

## Offline tests

Use Linux with Python 3 and headless Chromium. Install the test dependency with `npm ci`. Then use an existing Chromium with `CHROMIUM=/path/to/chromium` or install the Playwright test browser with `npx playwright-core install chromium`.

```sh
npm test
node test/screenshots.mjs
```

The browser replays saved public [PR list](https://github.com/cli/cli/pulls), [issue list](https://github.com/cli/cli/issues), [PR](https://github.com/cli/cli/pull/10020) and [issue](https://github.com/cli/cli/issues/10000) markup, with scripts and unrelated content removed and local styles for light and dark modes. Tests register the fake native host only in the disposable Chromium profile. The screenshot command writes before and after WebP files under `dist/screenshots`.
