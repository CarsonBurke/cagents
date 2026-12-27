// Opens the project, or ten terminals running WORK, in an Electron app's own
// window, over the DevTools protocol:
//
//   drive.mjs BENCH_DIR APP PORT WORK open|terminals
//
// It presses what a person would, so a new version of an app can need a new
// step here. Each step leaves a screenshot in BENCH_DIR/run/APP to check.
import { readdirSync, readFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const [bench, app, port, work, step] = process.argv.slice(2);
const { chromium } = await import(pathToFileURL(`${bench}/pw/package/index.mjs`));

async function connect() {
  for (let attempt = 0; ; attempt++) {
    try {
      return await chromium.connectOverCDP(`http://127.0.0.1:${port}`, { timeout: 20000 });
    } catch (error) {
      if (attempt === 20) throw error;
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
  }
}

const browser = await connect();
const page = browser.contexts().flatMap((context) => context.pages()).find((page) => !page.url().startsWith("devtools:"));
const pause = (ms) => page.waitForTimeout(ms);
const press = (key) => page.keyboard.press(key);
const type = (text) => page.keyboard.type(text);
const clickText = (text) => page.getByText(text).first().click({ timeout: 15000 });
const clickButton = (name, options) => page.getByRole("button", { name, ...options }).first().click({ timeout: 8000 });

const open = {
  async vscode() {
    await clickText("Continue without Signing In");
    await pause(1000);
    await press("Escape");
  },
  async t3() {
    await clickText("Skip for now");
    await pause(1500);
    await clickText("Start without an agent");
    await pause(2500);
    await clickButton("Add project");
    await pause(1200);
    await type(`${bench}/run/t3/project`);
    await pause(1500);
    await press("Enter");
    await pause(3000);
  },
  // Its folder picker is a native dialog, so it clones the project instead,
  // and opens a first terminal there by itself.
  async orca() {
    await clickText("Set up later");
    await pause(1200);
    await clickButton("Skip tour").catch(() => {});
    await pause(400);
    await clickButton("Add project");
    await pause(500);
    await clickText("Clone from URL");
    await pause(700);
    await type(`file://${bench}/project-src`);
    await clickButton("Clone", { exact: true });
    await pause(8000);
  },
};

// How many processes called NAME run in the app's terminals.
function running(name) {
  return readdirSync("/proc").filter((pid) => {
    if (!/^\d+$/.test(pid)) return false;
    try {
      return readFileSync(`/proc/${pid}/comm`, "utf8") === `${name}\n`
        && readFileSync(`/proc/${pid}/environ`, "utf8").split("\0").includes(`APP_MEMORY_SCENE=${app}`);
    } catch {
      return false; // It has ended, or belongs to someone else.
    }
  }).length;
}

async function until(condition, what) {
  for (let attempt = 0; !condition(); attempt++) {
    if (attempt === 60) throw new Error(`${app} did not ${what} within 15 s`);
    await pause(250);
  }
}

const newTerminal = {
  vscode: () => press("Control+Shift+Backquote"),
  t3: (index) => press(index ? "Control+n" : "Control+j"),
  orca: (index) => index ? press("Control+t") : page.locator(".xterm-helper-textarea").last().focus(),
};

if (step === "open") {
  await open[app]();
} else {
  for (let index = 0; index < 10; index++) {
    const shells = running("bash");
    await newTerminal[app](index);
    if (index || app !== "orca") await until(() => running("bash") > shells, "start a shell");
    await pause(1500);
    await type(`bash ${work}`);
    await press("Enter");
    await until(() => running("sleep") > index, "run the work");
    await pause(500);
  }
}
await page.screenshot({ path: `${bench}/run/${app}/${step}.png` });
await browser.close();
