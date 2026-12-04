import { mkdir, writeFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { chromium } from "playwright-core";
import { github, launchExtension, offlineRoutes, panelControl } from "./chromium.mjs";

const output = resolve(process.argv[2] ?? "dist/screenshots");
const viewport = { width: 900, height: 560 };
const cases = [
  { name: "pr-list", path: "/cli/cli/pulls", number: 15192, choice: "Review pull request" },
  { name: "issue-list", path: "/cli/cli/issues", number: 15229, choice: "Triage issue" },
  { name: "pr-input", path: "/cli/cli/pull/10020", number: 10020, choice: "Review with a focus", input: true },
  { name: "issue-dark", path: "/cli/cli/issues/10000?dark", number: 10000, choice: "Triage issue" },
];

async function capture(page, filename) {
  const png = await page.screenshot({ animations: "disabled" });
  const webp = await page.evaluate(async (encoded) => {
    const image = new Image();
    image.src = `data:image/png;base64,${encoded}`;
    await image.decode();
    const canvas = document.createElement("canvas");
    canvas.width = image.width;
    canvas.height = image.height;
    canvas.getContext("2d").drawImage(image, 0, 0);
    return canvas.toDataURL("image/webp", 0.9).split(",")[1];
  }, png.toString("base64"));
  await writeFile(join(output, filename), Buffer.from(webp, "base64"));
}

await mkdir(output, { recursive: true });
const before = await chromium.launch({ executablePath: process.env.CHROMIUM, channel: "chromium", headless: true });
try {
  const context = await before.newContext({ viewport });
  await offlineRoutes(context);
  const page = await context.newPage();
  for (const { name, path } of cases) {
    await page.goto(github + path);
    await capture(page, `before-${name}.webp`);
  }
} finally {
  await before.close();
}

const after = await launchExtension({ viewport });
try {
  const { page } = after;
  for (const { name, path, number, choice, input } of cases) {
    await page.goto(github + path);
    await page.getByRole("button", { name: `cagents commands for #${number}`, exact: true }).click();
    const control = await panelControl(page, "[data-cagents-menu]", ".choice", choice);
    if (input) {
      await page.mouse.click(control.x, control.y);
      await panelControl(page, "[data-cagents-menu]", "textarea");
    }
    await capture(page, `after-${name}.webp`);
  }
} finally {
  await after.close();
}
