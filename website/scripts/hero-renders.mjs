// Draws the home page's hero window, as a visitor first sees it, into
// renders/hero-dark.webp and renders/hero-light.webp (see lib/hero-render.js).
// The README shows them, and the download page's link preview the dark one.
// Run it after changing the hero window's scenes, themes, styles or what
// src/main.js does to it on load, then
// npm run og-images, and commit the images; the tests fail until you do:
//
//   npm run hero-renders
//
// It serves the site with Vite, drives a local Chromium through
// playwright-core and encodes with ImageMagick's magick. Set CHROME to
// Chromium's executable when Playwright's own download isn't installed. The
// images are byte-for-byte the same on the same Chromium and libwebp.
import { execFile } from "node:child_process";
import { mkdir, writeFile } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { chromium } from "playwright-core";
import { createServer } from "vite";
import { HERO_DIGEST, HERO_RENDERS, HERO_SCALE, HERO_VIEWPORT, heroDigest } from "../lib/hero-render.js";

const site = new URL("../", import.meta.url);

// The window alone, on a transparent ground: the page around it is hidden
// but keeps its layout, and the frame keeps its 1px edge but not the drop
// shadow, which the image's bounds would cut off.
const WINDOW_ONLY = `
  html, body, .hero, .hero-stage { background: transparent !important; }
  body * { visibility: hidden !important; }
  .hero-frame, .hero-frame * { visibility: visible !important; }
  .hero-frame[hidden], .hero-frame [hidden] { display: none !important; }
  .hero-frame { box-shadow: 0 0 0 1px color-mix(in srgb, var(--t-fg) 16%, transparent) !important; }`;

// Lossless, so text stays sharp, at libwebp's slowest and smallest
// setting: about a quarter of Chromium's own lossless encoding.
function webp(png) {
  return new Promise((resolve, reject) => {
    const magick = execFile("magick", ["png:-", "-strip", "-define", "webp:lossless=true", "-define", "webp:method=6", "webp:-"],
      { encoding: "buffer", maxBuffer: 64 << 20 }, (error, stdout) => (error ? reject(error) : resolve(stdout)));
    magick.stdin.end(png);
  });
}

process.env.CAGENTS_SITE_OFFLINE = "1";
const server = await createServer({ root: fileURLToPath(site), logLevel: "error", server: { port: 0, strictPort: false } });
await server.listen();
const browser = await chromium.launch({ executablePath: process.env.CHROME || undefined });
try {
  await mkdir(new URL("renders/", site), { recursive: true });
  for (const [scheme, path] of Object.entries(HERO_RENDERS)) {
    const context = await browser.newContext({ viewport: HERO_VIEWPORT, deviceScaleFactor: HERO_SCALE, colorScheme: scheme, reducedMotion: "reduce" });
    const page = await context.newPage();
    await page.goto(server.resolvedUrls.local[0]);
    await page.addStyleTag({ content: WINDOW_ONLY });
    await page.evaluate(() => document.fonts.ready);
    const frame = page.locator(".hero-frame");
    const box = await frame.boundingBox();
    // Two pixels past the frame on each side hold its 1px edge whole, out to
    // the nearest device pixel, since the frame needn't start on one.
    const [left, top] = [box.x, box.y].map((at) => Math.floor((at - 2) * HERO_SCALE) / HERO_SCALE);
    const [right, bottom] = [box.x + box.width, box.y + box.height].map((at) => Math.ceil((at + 2) * HERO_SCALE) / HERO_SCALE);
    const clip = { x: left, y: top, width: right - left, height: bottom - top };
    // Animations stay on, since disabling them would drop the fade on text
    // too long for its line, which runs on a scroll timeline. Reduced motion
    // holds the window's spinners and cursor still, so each render is the same.
    const png = await page.screenshot({ type: "png", clip, fullPage: true, omitBackground: true, caret: "hide" });
    await writeFile(new URL(path, site), await webp(png));
    await context.close();
    console.log(path);
  }
  await writeFile(new URL(HERO_DIGEST, site), `${JSON.stringify({ digest: heroDigest(site) }, null, 2)}\n`);
} finally {
  await browser.close();
  await server.close();
}
