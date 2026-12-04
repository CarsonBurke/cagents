import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { join } from "node:path";
import { test } from "node:test";
import { fixtures, github, holdRunReply, launchExtension, panelControl, replay } from "./chromium.mjs";

const trigger = ".cagents-browser-trigger";
const menu = "[data-cagents-menu]";
const notices = ".cagents-browser-notices";
const open = (page, number) => page.getByRole("button", { name: `cagents commands for #${number}`, exact: true });

test("PR and issue lists add one control per row and survive Turbo restores", async (t) => {
  const app = await launchExtension();
  t.after(app.close);
  const { page } = app;

  await page.goto(`${github}/cli/cli/pulls`);
  await open(page, 15192).waitFor();
  assert.equal(await page.locator(trigger).count(), 5);
  assert.deepEqual(await app.requests(), []);

  await open(page, 15192).click();
  const choice = await panelControl(page, menu, ".choice", "Review with a focus");
  await page.evaluate(() => {
    document.querySelector('[data-listview-component="items-list"] > li').addEventListener("click", () => {
      document.documentElement.dataset.rowClicked = "true";
    });
  });
  await page.mouse.click(choice.x, choice.y);
  await panelControl(page, menu, "textarea");
  assert.equal(await page.locator("html").getAttribute("data-row-clicked"), null);
  await page.evaluate(() => {
    const app = document.querySelector("react-app");
    app.replaceWith(app.cloneNode(true));
    document.dispatchEvent(new Event("turbo:render"));
  });
  await open(page, 15192).click();
  assert.ok((await panelControl(page, menu, ".choice", "Review pull request")).focused);
  assert.equal(await page.locator(trigger).count(), 5);
  assert.equal(await page.locator(menu).count(), 1);

  const html = await readFile(join(fixtures, "issue-list.html"), "utf8");
  await page.evaluate((html) => {
    history.pushState({}, "", "/cli/cli/issues");
    const issues = new DOMParser().parseFromString(html, "text/html");
    document.querySelector("react-app").replaceWith(issues.querySelector("react-app"));
    document.dispatchEvent(new Event("turbo:render"));
  }, html);
  await open(page, 15229).waitFor();
  assert.equal(await page.locator(trigger).count(), 5);
  assert.equal(await page.locator(menu).count(), 0);
  await open(page, 15229).click();
  assert.equal((await panelControl(page, menu, "[role='status'], .choice", "Triage issue")).text,
    "Triage issueSummarize the report and suggest the next step.");
  assert.equal(await page.locator(menu).evaluate((host) => host.shadowRoot), null);
  await page.keyboard.press("Escape");
  await open(page, 15229).evaluate((button) => button.remove());
  await open(page, 15229).waitFor();
  assert.equal(await page.locator(trigger).count(), 5);
});

test("a retained detail heading is refreshed after its text changes", async (t) => {
  const app = await launchExtension();
  t.after(app.close);
  const { page } = app;
  await page.goto(`${github}/cli/cli/issues/10000`);
  await open(page, 10000).waitFor();
  await page.evaluate(() => {
    history.pushState({}, "", "/other/repo/issues/10000");
    document.dispatchEvent(new Event("turbo:render"));
  });
  await open(page, 10000).waitFor({ state: "detached" });
  await page.evaluate(() => {
    document.querySelector('[data-testid="issue-title"]').lastChild.nodeValue = "A report in the new repository";
  });
  await open(page, 10000).click();
  await panelControl(page, menu, ".choice", "Triage issue");
});

test("clicking the trigger caret toggles the menu closed", async (t) => {
  const app = await launchExtension();
  t.after(app.close);
  const { page } = app;
  await page.goto(`${github}/cli/cli/issues/10000`);
  const control = open(page, 10000);
  const caret = control.getByText("▾", { exact: true });
  await caret.click();
  await panelControl(page, menu, ".choice", "Triage issue");
  await caret.click();
  assert.equal(await control.getAttribute("aria-expanded"), "false");
  assert.equal(await page.locator(menu).count(), 0);
  assert.equal((await app.requests()).filter(({ op }) => op === "list_commands").length, 1);
});

test("PR detail runs the selected command from the keyboard with bounded inline input", async (t) => {
  const app = await launchExtension({ viewport: { width: 440, height: 660 } });
  t.after(app.close);
  const { page } = app;
  const consoleErrors = [];
  page.on("pageerror", (error) => consoleErrors.push(error.message));
  await page.goto(`${github}/cli/cli/pull/10020`);
  const control = open(page, 10020);
  await control.waitFor();
  assert.equal(await page.locator(trigger).count(), 1);

  await control.evaluate((button) => button.click());
  assert.equal(await page.locator(menu).count(), 0);
  await control.press("Enter");
  const first = await panelControl(page, menu, ".choice", "Review pull request");
  assert.equal(first.focused, true);
  assert.ok(first.x > 0 && first.x < 440);
  await page.keyboard.press("Escape");
  assert.equal(await control.evaluate((button) => document.activeElement === button), true);

  const runWithFocus = async (input, shortcut) => {
    await control.press("Enter");
    await panelControl(page, menu, ".choice", "Review pull request");
    await page.keyboard.press("Tab");
    await page.keyboard.press("Enter");
    assert.equal((await panelControl(page, menu, "textarea")).focused, true);
    await page.keyboard.insertText(input);
    await panelControl(page, menu, "button.run", "Run", { syntheticClick: true });
    assert.equal(await page.locator(menu).count(), 1);
    if (shortcut) {
      await panelControl(page, menu, "textarea", "", { syntheticKey: { key: "Enter", ctrlKey: true } });
      await panelControl(page, menu, "button", "Back", { syntheticClick: true });
      assert.equal((await panelControl(page, menu, "textarea")).focused, true);
      await page.keyboard.press(shortcut);
      return;
    }
    await page.keyboard.press("Tab");
    await page.keyboard.press("Tab");
    await page.keyboard.press("Enter");
  };

  await runWithFocus(" \t\n ", "Control+Enter");
  await panelControl(page, menu, "[role='status']", "Enter input to run this command.");
  await page.keyboard.press("Escape");

  await runWithFocus("🙂".repeat(1025), "Control+Enter");
  assert.match((await panelControl(page, menu, ".input-error")).text, /4 KiB/);
  assert.equal((await app.requests()).filter(({ op }) => op === "run_command").length, 0);
  await page.keyboard.press("Escape");

  for (const shortcut of ["Control+Enter", "Meta+Enter", null]) {
    await runWithFocus(`  ${replay.run_command.request.params.input}\n  `, shortcut);
    const success = await panelControl(page, notices, ".notice:last-child [role='status']", 'Started "Review with a focus"');
    assert.match(success.text, /on #10020 · Open in cagents$/);
  }
  const frames = await app.requests();
  const { version } = frames[0].client;
  assert.match(version, /^\d+\.\d+\.\d+$/);
  assert.deepEqual(frames[0], {
    ...replay.hello.request, client: { ...replay.hello.request.client, version },
  });
  const runs = frames.filter(({ op }) => op === "run_command");
  const { idempotency_key: _, ...expected } = replay.run_command.request.params;
  assert.equal(runs.length, 3);
  for (const { params: { idempotency_key: key, ...params } } of runs) {
    assert.match(key, /^[a-f0-9-]{36}$/);
    assert.deepEqual(params, expected);
  }
  assert.equal(new Set(runs.map(({ params }) => params.idempotency_key)).size, runs.length);
  assert.deepEqual(consoleErrors, []);
});

test("untrusted choice clicks and choices made on a stale menu cannot run a command", async (t) => {
  const app = await launchExtension();
  t.after(app.close);
  const { page } = app;
  await page.goto(`${github}/cli/cli/issues/10000`);
  await open(page, 10000).click();
  const choice = await panelControl(page, menu, ".choice", "Triage issue", { syntheticClick: true });
  assert.equal(await page.locator(menu).count(), 1);
  assert.equal(await page.locator(notices).count(), 0);

  // Change the route inside the trusted click, before the observer can remove
  // the old menu or the choice handler can try to start a run.
  await page.evaluate(() => {
    document.addEventListener("click", () => {
      history.pushState({}, "", "/cli/cli/issues/10001");
    }, { capture: true, once: true });
  });
  await page.mouse.click(choice.x, choice.y);
  await page.locator(menu).waitFor({ state: "detached" });
  assert.equal(await page.locator(notices).count(), 0);
  assert.equal((await app.requests()).filter(({ op }) => op === "run_command").length, 0);
});

test("command choices support wrapping arrows, Home and End alongside Tab", async (t) => {
  const app = await launchExtension();
  t.after(app.close);
  const { page } = app;
  await page.goto(`${github}/cli/cli/pull/10020`);
  await open(page, 10020).press("Enter");
  const first = "Review pull request";
  const last = "Review with a focus";
  assert.equal((await panelControl(page, menu, ".choice", first)).focused, true);

  for (const [key, expected] of [
    ["ArrowUp", last], ["ArrowDown", first], ["ArrowDown", last], ["ArrowUp", first],
    ["End", last], ["End", last], ["Home", first], ["Home", first], ["Tab", last], ["Shift+Tab", first],
  ]) {
    await page.keyboard.press(key);
    assert.equal((await panelControl(page, menu, ".choice", expected)).focused, true, key);
  }
  await page.keyboard.press("End");
  await page.keyboard.press("Enter");
  const back = await panelControl(page, menu, "button", "Back");
  await page.mouse.click(back.x, back.y);
  assert.equal((await panelControl(page, menu, ".choice", "Review with a focus")).focused, true);
});

test("issue detail uses dark theme colors and explains run failures", async (t) => {
  const app = await launchExtension({ response: "unknown_repository" });
  t.after(app.close);
  const { page } = app;
  await page.goto(`${github}/cli/cli/issues/10000?dark`);
  const control = open(page, 10000);
  assert.equal(await control.evaluate((node) => getComputedStyle(node).backgroundColor), "rgb(33, 40, 48)");
  await control.click();
  const triage = await panelControl(page, menu, ".choice", "Triage issue");
  await page.mouse.click(triage.x, triage.y);
  await panelControl(page, notices, ".notice", "This repository is not registered as a cagents project.");
  const frames = await app.requests();
  const run = frames.find(({ op }) => op === "run_command");
  assert.deepEqual(run.params.subject, { host: "github.com", owner: "cli", repo: "cli", kind: "issue", number: 10000 });
  assert.equal("input" in run.params, false);

  await app.respondWith("already_running");
  await control.click();
  await panelControl(page, menu, ".choice", "Triage issue");
  await page.keyboard.press("Enter");
  const action = await panelControl(page, notices, "a", "Open", { syntheticClick: true });
  assert.equal(action.text, "Open");
  assert.equal(action.href, `cagents://conversation/${replay.run_command.reply.session}`);
  assert.equal(action.clickPrevented, true);

  await app.respondWith("daemon_unavailable");
  await control.click();
  await panelControl(page, menu, ".menu-status", "The cagents daemon is unavailable.");
  assert.equal((await panelControl(page, menu, "a", "Open cagents")).href, "cagents://open");
});

for (const [response, result] of [
  ["", 'Started "Triage issue" on #10000'],
  ["unknown_repository", "This repository is not registered as a cagents project."],
]) {
  test(`a run ${response ? "error" : "confirmation"} appears after Turbo replaces the body`, { timeout: 20_000 }, async (t) => {
    const app = await launchExtension({ response });
    t.after(app.close);
    const { context, page } = app;
    const worker = await holdRunReply(context);
    await page.goto(`${github}/cli/cli/issues/10000`);
    await open(page, 10000).click();
    await panelControl(page, menu, ".choice", "Triage issue");
    await page.keyboard.press("Enter");
    await worker.evaluate(() => globalThis.heldRunReply.ready);
    await panelControl(page, notices, "[role='status']", 'Starting "Triage issue" on #10000');

    const html = await readFile(join(fixtures, "issue-list.html"), "utf8");
    await page.evaluate((html) => {
      history.pushState({}, "", "/cli/cli/issues");
      const next = new DOMParser().parseFromString(html, "text/html");
      document.body.replaceWith(next.body);
      document.dispatchEvent(new Event("turbo:render"));
    }, html);
    await open(page, 15229).waitFor();
    await worker.evaluate(() => globalThis.heldRunReply.release());
    await panelControl(page, notices, "[role='status']", result);
  });
}

test("a slow start keeps its longer deadline and offers to open cagents on expiry", { timeout: 20_000 }, async (t) => {
  const app = await launchExtension();
  t.after(app.close);
  const { context, page } = app;
  const worker = await holdRunReply(context);
  await worker.evaluate(() => {
    // Keep the real host for listing. Hold the run reply and advance only the
    // worker's timers so the browser can exercise the timeout without waiting.
    const timers = new Map();
    const delays = [];
    let time = 0;
    let id = 0;
    globalThis.setTimeout = (callback, delay) => {
      timers.set(++id, { callback, at: time + delay });
      delays.push(delay);
      return id;
    };
    globalThis.clearTimeout = (timer) => timers.delete(timer);
    const advance = (ms) => {
      time += ms;
      for (const [timer, { callback, at }] of timers) {
        if (at <= time) {
          timers.delete(timer);
          callback();
        }
      }
    };
    globalThis.testDeadlines = { advance, delays };
  });

  await page.goto(`${github}/cli/cli/issues/10000`);
  await open(page, 10000).click();
  await panelControl(page, menu, ".choice", "Triage issue");
  await page.keyboard.press("Enter");
  await worker.evaluate(() => globalThis.heldRunReply.ready);
  assert.deepEqual(await worker.evaluate(() => globalThis.testDeadlines.delays), [10_000, 30_000]);
  await worker.evaluate(() => globalThis.testDeadlines.advance(10_000));
  await panelControl(page, notices, "[role='status']", 'Starting "Triage issue" on #10000');

  await worker.evaluate(() => globalThis.testDeadlines.advance(20_000));
  await panelControl(page, notices, "[role='status']", "cagents did not confirm the start. Check cagents before running it again.");
  assert.equal((await panelControl(page, notices, "a", "Open cagents")).href, "cagents://open");
});

test("opening a menu explains version mismatch and retries on the next open", async (t) => {
  const app = await launchExtension({ response: "unsupported_api" });
  t.after(app.close);
  const { page } = app;
  await page.goto(`${github}/cli/cli/issues/10000`);
  const control = open(page, 10000);
  await control.click();
  await panelControl(page, menu, ".menu-status", "use different protocol versions.");
  await page.keyboard.press("Escape");
  await app.respondWith("");
  await control.click();
  await panelControl(page, menu, ".choice", "Triage issue");
  assert.equal((await app.requests()).filter(({ type }) => type === "hello").length, 2);
});

test("opening a menu gives the installer command when the native host is missing", async (t) => {
  const app = await launchExtension({ host: false });
  t.after(app.close);
  const { page } = app;
  await page.goto(`${github}/cli/cli/issues/10000`);
  await open(page, 10000).click();
  await panelControl(page, menu, ".menu-status", "The cagents browser host is not installed.");
  await panelControl(page, menu, "code", "cagents browser-extension install");
});
