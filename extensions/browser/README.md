# cagents for GitHub

Run saved cagents commands from a GitHub pull request or issue. Select **cagents** in a repository list row or page header, then choose a command. If it asks for input, enter it and select **Run**.

## Install

From `extensions/browser`, run `npm run build` with Node.js 20 or later. This copies the same JavaScript and CSS into the two MV3 packages. The build needs no npm dependencies.

- **Chromium.** Open `chrome://extensions`, enable Developer mode, and load `dist/chromium` unpacked. For a disposable profile, run `npm run chromium` and set `CHROMIUM` to your Chromium executable if needed.
- **Firefox 140 or later.** Install the signed XPI from a release, or use `npm run firefox` for a temporary development install with [web-ext](https://extensionworkshop.com/documentation/develop/getting-started-with-web-ext/). Put `web-ext` on your PATH or set `WEB_EXT` to its executable.

With a build of cagents that includes the host installer, run `cagents browser-extension install` and start the browser from your desktop. Open the cagents app before running a command. The installer and desktop opening actions are tracked in [#6420](https://github.com/CarsonBurke/cagents/issues/6420).

For Firefox distribution, build `dist/firefox` and run the command below with AMO credentials in `WEB_EXT_API_KEY` and `WEB_EXT_API_SECRET`. Distribute the resulting signed XPI. Keep the Gecko ID and Chromium public key stable across updates. [AMO signing reference](https://extensionworkshop.com/documentation/develop/web-ext-command-reference/#web-ext-sign)

```sh
web-ext sign --channel unlisted --source-dir dist/firefox
```

## Permissions

The extension can add its UI on `https://github.com/*` and use `nativeMessaging` to reach the local cagents host. When you open the menu, the host receives a command-list request. When you run a command, it receives the command ID and revision, the GitHub host, owner, repository, kind and number, a unique request key, and any input you entered. The extension makes no external requests, and sends no GitHub credentials, page titles or bodies. Firefox describes the subject and input sent to the local app as browsing and website activity. Firefox private windows disable the extension because cagents can save command runs. [Firefox data consent](https://extensionworkshop.com/documentation/develop/firefox-builtin-data-consent/)

## Native host integration

| Setting | Value |
| --- | --- |
| Native-messaging registration | `cagents_browser_host` |
| Chromium extension ID | `cmofippendcfjcihbiieabffeiioaffg` |
| Firefox add-on ID | `browser@cagents.dev` |

Chromium permits underscores and rejects hyphens in native manifest names. The registration points to the `cagents browser-host` executable entry point. Each exchange uses one native message and one reply. [Chromium native messaging documentation](https://developer.chrome.com/docs/extensions/develop/concepts/native-messaging#native-messaging-host)

The extension follows the v1 envelopes in [`crates/mobile-api`](../../crates/mobile-api). [`test/fixtures/native.json`](test/fixtures/native.json) records the proposed command exchange until the Rust contract lands.

- `hello` negotiates v1 with `welcome.api`. The worker reuses a successful handshake while active. A fresh command list is requested whenever the menu opens.
- `list_commands` has empty `params` and returns command summaries in `ok.commands`. Each summary includes an ID, numeric revision, name, optional description and input label, and an `accepts` value such as `pull_request` or `issue`.
- `run_command` takes `command_id`, `revision`, `subject`, a UUID `idempotency_key`, and optional `input` of up to 4096 UTF-8 bytes. The successful `ok.session` is a conversation UUID. An `already_running` error carries that conversation's `error.open_url`. Typed errors use `error.code`.
- The desktop integration needs to handle `cagents://open` and `cagents://conversation/<uuid>` for the toast and recovery links. The replay host verifies these link targets without starting cagents.

## Offline tests

Use Linux with Python 3 and headless Chromium. Install the test dependency with `npm ci`. Then use an existing Chromium with `CHROMIUM=/path/to/chromium` or install the Playwright test browser with `npx playwright-core install chromium`.

```sh
npm test
node test/screenshots.mjs
```

The browser replays saved public [PR list](https://github.com/cli/cli/pulls), [issue list](https://github.com/cli/cli/issues), [PR](https://github.com/cli/cli/pull/10020) and [issue](https://github.com/cli/cli/issues/10000) markup, with scripts and unrelated content removed and local styles for light and dark modes. Tests register the fake native host only in the disposable Chromium profile. The screenshot command writes before and after WebP files under `dist/screenshots`.
