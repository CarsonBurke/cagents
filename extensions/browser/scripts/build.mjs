import { copyFile, mkdir, readFile, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

export const root = fileURLToPath(new URL("..", import.meta.url));
export const browsers = ["chromium", "firefox"];
const github = "https://github.com/*";
const read = (file) => readFile(resolve(root, file), "utf8");

export async function build(browser) {
  if (!browsers.includes(browser)) throw new Error(`Unknown browser: ${browser}`);
  const output = resolve(root, "dist", browser);
  const { version } = JSON.parse(await read("package.json"));
  const common = await read("src/target.js");
  const panelCss = await read("src/panel.css");
  const manifest = {
    manifest_version: 3,
    name: "cagents for GitHub",
    description: "Run your saved cagents commands on GitHub pull requests and issues.",
    version,
    permissions: ["nativeMessaging"],
    host_permissions: [github],
    content_scripts: [{
      matches: [github],
      js: ["content.js"],
      css: ["content.css"],
    }],
    ...JSON.parse(await read(`manifest.${browser}.json`)),
  };

  await mkdir(output, { recursive: true });
  await Promise.all([
    writeFile(resolve(output, "manifest.json"), JSON.stringify(manifest, null, 2) + "\n"),
    writeFile(resolve(output, "background.js"),
      `(() => {\n"use strict";\n${common}\n${await read("src/background.js")}\n})();\n`),
    writeFile(resolve(output, "content.js"),
      `(() => {\n"use strict";\n${common}\nconst panelCss = ${JSON.stringify(panelCss)};\n${await read("src/content.js")}\n})();\n`),
    copyFile(resolve(root, "src/content.css"), resolve(output, "content.css")),
  ]);
  return output;
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const targets = process.argv.slice(2);
  for (const browser of targets.length ? targets : browsers) console.log(await build(browser));
}
