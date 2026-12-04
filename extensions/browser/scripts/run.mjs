import { spawn } from "node:child_process";
import { mkdtemp, rm, symlink } from "node:fs/promises";
import { homedir } from "node:os";
import { join } from "node:path";
import { build } from "./build.mjs";

const [, , browser, ...args] = process.argv;
const dist = await build(browser);
const chromium = browser === "chromium";
const profile = chromium ? await mkdtemp(join(process.env.TMPDIR ?? "/var/tmp", "cagents-browser-")) : null;
const executable = chromium ? (process.env.CHROMIUM ?? "chromium") : (process.env.WEB_EXT ?? "web-ext");
const flags = chromium
  ? [`--user-data-dir=${profile}`, `--load-extension=${dist}`, "--no-first-run"]
  : ["run", "--source-dir", dist];

try {
  if (chromium && process.platform === "linux") {
    const config = process.env.CHROME_CONFIG_HOME ?? process.env.XDG_CONFIG_HOME ?? join(homedir(), ".config");
    // User-level native registrations usually live inside Chromium's data dir.
    const installed = join(config, "chromium", "NativeMessagingHosts");
    await symlink(installed, join(profile, "NativeMessagingHosts"), "dir");
  }
  const child = spawn(executable, [...flags, ...args], { stdio: "inherit" });
  const stop = (signal) => child.kill(signal);
  process.on("SIGINT", stop);
  process.on("SIGTERM", stop);
  process.exitCode = await new Promise((resolve, reject) => {
    child.once("error", reject);
    child.once("exit", (code, signal) => resolve(code ?? (signal === "SIGINT" ? 130 : 1)));
  });
} finally {
  if (profile) await rm(profile, { recursive: true, force: true });
}
