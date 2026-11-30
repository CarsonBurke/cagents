// Draws each feature page's link preview into public/og/NAME.png (see
// lib/og.js). Run it after changing a page's name, summary or first
// screenshot, and commit the images; the tests fail until you do:
//
//   npm run og-images
//
// It drives a local Chromium through playwright-core. Set CHROME to its
// executable when Playwright's own download isn't installed. The images are
// byte-for-byte the same on the same Chromium build.
import { mkdir, writeFile } from "node:fs/promises";
import { chromium } from "playwright-core";
import { features } from "../lib/features.js";
import { DIGESTS, previewCard } from "../lib/og.js";
import { SOCIAL_IMAGE_SIZE } from "../lib/seo.js";

const site = new URL("../", import.meta.url);
const browser = await chromium.launch({ executablePath: process.env.CHROME || undefined });
try {
  const page = await browser.newPage({ viewport: SOCIAL_IMAGE_SIZE, deviceScaleFactor: 1 });
  await mkdir(new URL("public/og/", site), { recursive: true });
  const digests = {};
  for (const key of Object.keys(features)) {
    const { html, digest } = previewCard(site, key);
    await page.setContent(html);
    await page.evaluate(() => document.fonts.ready);
    await writeFile(new URL(`public/og/${key}.png`, site), await page.screenshot({ type: "png" }));
    digests[key] = digest;
    console.log(`public/og/${key}.png`);
  }
  await writeFile(new URL(DIGESTS, site), `${JSON.stringify(digests, null, 2)}\n`);
} finally {
  await browser.close();
}
