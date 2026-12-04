import { mkdtemp, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { createHash } from "node:crypto";
import { join } from "node:path";
import { chromium } from "playwright-core";
import { build, root } from "../scripts/build.mjs";

export const fixtures = join(root, "test", "fixtures");
export const github = "https://github.com";
export const pages = new Map([
  ["/cli/cli/pulls", "pr-list.html"],
  ["/cli/cli/issues", "issue-list.html"],
  ["/cli/cli/pull/10020", "pr.html"],
  ["/cli/cli/issues/10000", "issue.html"],
]);
export const replay = JSON.parse(await readFile(join(fixtures, "native.json"), "utf8"));
const manifest = JSON.parse(await readFile(join(root, "manifest.chromium.json"), "utf8"));
export const chromiumId = createHash("sha256").update(Buffer.from(manifest.key, "base64"))
  .digest("hex").slice(0, 32).replace(/[0-9a-f]/g, (digit) => String.fromCharCode(97 + parseInt(digit, 16)));

export async function offlineRoutes(context) {
  await context.route("**/*", async (route) => {
    const url = new URL(route.request().url());
    if (url.origin !== github) return route.abort();
    if (url.pathname === "/fixture.css") {
      return route.fulfill({ path: join(fixtures, "fixture.css"), contentType: "text/css" });
    }
    const file = pages.get(url.pathname);
    if (!file) return route.fulfill({ status: 404, body: "Fixture not found" });
    const html = await readFile(join(fixtures, file), "utf8");
    return route.fulfill({
      body: url.searchParams.has("dark") ? html.replace('data-color-mode="light"', 'data-color-mode="dark"') : html,
      contentType: "text/html",
    });
  });
}

export async function launchExtension({ host = true, response = "", viewport } = {}) {
  const dist = await build("chromium");
  const state = await mkdtemp(join(process.env.TMPDIR ?? "/var/tmp", "cagents-browser-test-"));
  const profile = join(state, "profile");
  const nativeHosts = join(profile, "NativeMessagingHosts");
  const extensionOptions = {
    executablePath: process.env.CHROMIUM,
    channel: "chromium",
    headless: true,
    viewport,
    env: { ...process.env, XDG_CONFIG_HOME: state, CAGENTS_BROWSER_REPLAY: state },
    args: [`--disable-extensions-except=${dist}`, `--load-extension=${dist}`],
  };
  try {
    await writeFile(join(state, "response"), response);
    if (host) {
      await mkdir(nativeHosts, { recursive: true });
      await writeFile(join(nativeHosts, "cagents_browser_host.json"), JSON.stringify({
        name: "cagents_browser_host",
        description: "Offline cagents command replay",
        path: join(root, "test", "fake-native-host.py"),
        type: "stdio",
        allowed_origins: [`chrome-extension://${chromiumId}/`],
      }));
    }
    const context = await chromium.launchPersistentContext(profile, extensionOptions);
    try {
      await offlineRoutes(context);
      const [page] = context.pages();
      page.setDefaultTimeout(5000);
      return {
        context,
        page,
        requests: async () => {
          const lines = await readFile(join(state, "requests.jsonl"), "utf8").catch((error) => {
            if (error.code !== "ENOENT") throw error;
            return "";
          });
          return lines.trim().split("\n").filter(Boolean).map((line) => JSON.parse(line));
        },
        respondWith: (mode) => writeFile(join(state, "response"), mode),
        close: async () => {
          await context.close();
          await rm(state, { recursive: true, force: true });
        },
      };
    } catch (error) {
      await context.close();
      throw error;
    }
  } catch (error) {
    await rm(state, { recursive: true, force: true });
    throw error;
  }
}

// Hold the final reply after the real native host has answered. Keep EOF
// behind the buffered reply so the worker still sees them in protocol order.
export async function holdRunReply(context) {
  const worker = context.serviceWorkers()[0] ?? await context.waitForEvent("serviceworker");
  await worker.evaluate(() => {
    const connectNative = chrome.runtime.connectNative.bind(chrome.runtime);
    let release;
    let received;
    const ready = new Promise((resolve) => { received = resolve; });
    function relay() {
      const listeners = new Set();
      return {
        addListener: (listener) => listeners.add(listener),
        removeListener: (listener) => listeners.delete(listener),
        emit: (value) => listeners.forEach((listener) => listener(value)),
      };
    }
    chrome.runtime.connectNative = (host) => {
      const native = connectNative(host);
      const onMessage = relay();
      const onDisconnect = relay();
      let running = false;
      let buffered = false;
      native.onMessage.addListener((reply) => {
        if (!running) {
          onMessage.emit(reply);
          return;
        }
        buffered = true;
        release = () => onMessage.emit(reply);
        received();
      });
      native.onDisconnect.addListener(() => {
        if (!buffered) onDisconnect.emit();
      });
      return {
        onMessage,
        onDisconnect,
        postMessage(frame) {
          running = frame.op === "run_command";
          native.postMessage(frame);
        },
        disconnect: () => native.disconnect(),
      };
    };
    globalThis.heldRunReply = { ready, release: () => release() };
  });
  return worker;
}

// Inspect the actual closed shadow root through DevTools, while mouse and
// keyboard actions still travel through the browser's normal event path.
export async function panelControl(page, hostSelector, selector, text = "", { syntheticClick = false, syntheticKey } = {}) {
  await page.locator(hostSelector).first().waitFor({ state: "attached" });
  const session = await page.context().newCDPSession(page);
  try {
    const { root } = await session.send("DOM.getDocument");
    const { nodeId } = await session.send("DOM.querySelector", { nodeId: root.nodeId, selector: hostSelector });
    const { node } = await session.send("DOM.describeNode", { nodeId, pierce: true });
    const { object } = await session.send("DOM.resolveNode", { backendNodeId: node.shadowRoots[0].backendNodeId });
    const { result, exceptionDetails } = await session.send("Runtime.callFunctionOn", {
      objectId: object.objectId,
      functionDeclaration: `async function(selector, text, syntheticClick, syntheticKey) {
        const lookup = () => [...this.querySelectorAll(selector)].find((node) => node.textContent.includes(text));
        let node = lookup();
        if (!node) node = await new Promise((resolve, reject) => {
          const observer = new MutationObserver(() => {
            const found = lookup();
            if (found) {
              clearTimeout(timer);
              observer.disconnect();
              resolve(found);
            }
          });
          const timer = setTimeout(() => {
            observer.disconnect();
            reject(new Error("Missing shadow control " + selector + ": " + text + ". Panel: " + this.textContent));
          }, 3500);
          observer.observe(this, { childList: true, subtree: true, characterData: true });
        });
        let clickPrevented;
        if (syntheticClick) {
          node.addEventListener("click", (event) => {
            clickPrevented = event.defaultPrevented;
            event.preventDefault();
          }, { once: true });
          node.click();
        }
        if (syntheticKey) node.dispatchEvent(new KeyboardEvent("keydown", { bubbles: true, ...syntheticKey }));
        const { x, y, width, height } = node.getBoundingClientRect();
        return {
          x: x + width / 2, y: y + height / 2, text: node.textContent, href: node.getAttribute("href"),
          focused: this.activeElement === node, clickPrevented,
        };
      }`,
      arguments: [{ value: selector }, { value: text }, { value: syntheticClick }, { value: syntheticKey ?? null }],
      returnByValue: true,
      awaitPromise: true,
    });
    if (exceptionDetails) throw new Error(exceptionDetails.exception?.description ?? exceptionDetails.text);
    return result.value;
  } finally {
    await session.detach();
  }
}
