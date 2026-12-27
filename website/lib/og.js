// The link preview cards for feature pages and the download page: the page's
// name and summary beside its lead screenshot, or the download page's beside
// the home page's hero window, in the site's dark theme, as one HTML document
// with its fonts and images inlined. scripts/og-images.mjs draws each into
// public/og/NAME.png and records a digest of the document it drew, so the
// tests can tell when an image no longer matches its page.
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { features } from "./features.js";
import { HERO_RENDERS, rulesMatching } from "./hero-render.js";
import { escapeHtml } from "./html.js";
import { phonePalette, phoneScreen } from "./phone.js";
import { HOME_HEADLINE, HOME_SUMMARY, SOCIAL_IMAGE_SIZE } from "./seo.js";

export const DIGESTS = "public/og/digests.json";

// Every page with a preview of its own: the feature pages, with their lead
// screenshot's dark capture or the Android app's screen, and the download
// page, with the hero window.
export const PREVIEWS = {
  home: { name: HOME_HEADLINE, summary: HOME_SUMMARY, image: HERO_RENDERS.dark, style: "h1 { font-size: 54px; }" },
  ...features,
  performance: { name: "Performance", summary: "Long chats, busy terminals and dozens of idle agents, in a native app.", image: HERO_RENDERS.dark },
  download: { name: "Download cagents", summary: "For x86_64 Linux and Apple Silicon Macs, with install commands and checksums.", image: HERO_RENDERS.dark },
};

const dataUrl = (root, path, type) => `data:${type};base64,${readFileSync(new URL(path, root)).toString("base64")}`;

function cardHtml({ name, summary, visual, style = "", fonts, brand }) {
  const { width, height } = SOCIAL_IMAGE_SIZE;
  return `<!doctype html>
<style>
  ${fonts.join("\n  ")}
  * { box-sizing: border-box; margin: 0; }
  body {
    width: ${width}px;
    height: ${height}px;
    overflow: hidden;
    position: relative;
    background: radial-gradient(60rem 40rem at -10% -20%, rgb(255 122 72 / 0.16), transparent 60%), #121316;
    color: #ededf0;
    font-family: "Open Sans", sans-serif;
  }
  .copy {
    position: absolute;
    inset: 64px auto 60px 64px;
    width: 440px;
    display: flex;
    flex-direction: column;
  }
  .brand { display: flex; align-items: center; gap: 14px; font-size: 30px; font-weight: 700; letter-spacing: -0.01em; }
  .brand img { width: 48px; height: 48px; }
  h1 { margin-top: auto; font-size: 64px; line-height: 1.05; font-weight: 700; letter-spacing: -0.025em; text-wrap: balance; }
  p { margin-top: 20px; color: #a5a9b3; font-size: 28px; line-height: 1.35; text-wrap: pretty; }
  .site { margin-top: auto; padding-top: 32px; color: #ff9a72; font-size: 22px; font-weight: 600; }
  .window {
    position: absolute;
    left: 560px;
    top: 64px;
    width: 900px;
    border: 1px solid rgb(255 255 255 / 0.12);
    border-radius: 16px;
    overflow: hidden;
    background: #1b1b1b;
    box-shadow: 0 30px 80px -20px rgb(0 0 0 / 0.8);
  }
  .window img { display: block; width: 100%; }
  ${style}
</style>
<div class="copy">
  <div class="brand"><img src="${brand}" alt="">cagents</div>
  <h1>${escapeHtml(name)}</h1>
  <p>${escapeHtml(summary)}</p>
  <div class="site">cagents.carsonburke.com</div>
</div>
${visual}`;
}

// The page's lead screenshot, or the hero window's render, in a window.
function screenshotVisual(root, feature) {
  const image = dataUrl(root, feature.image ?? `src/screens/${feature.screenshot}-dark.webp`, "image/webp");
  return { visual: `<div class="window"><img src="${image}" alt=""></div>` };
}

// The Android app's screen, as its page leads with it, in the app's dark
// palette: its markup, with the site's rules for it and Roboto inlined.
const PHONE_WIDTH = 270;
function phoneVisual(root) {
  const css = readFileSync(new URL("src/styles.css", root), "utf8");
  // The dark rules alone: the card is always dark.
  const rules = rulesMatching(css, /\.ph(?:-[\w-]+)?\b/).filter((rule) => !rule.startsWith("@media (prefers-color-scheme: light)"));
  const fonts = [["regular", 400], ["medium", 500], ["bold", 700]].map(([weight, number]) =>
    `@font-face { font-family: "Roboto"; font-weight: ${number}; src: url(${dataUrl(root, `public/fonts/roboto-${weight}.woff2`, "font/woff2")}); }`);
  const { width, height } = SOCIAL_IMAGE_SIZE;
  const frame = `.phone { position: absolute; left: ${Math.round((560 + width - PHONE_WIDTH) / 2)}px; top: ${Math.round((height - PHONE_WIDTH * 736 / 376) / 2)}px; width: ${PHONE_WIDTH}px; aspect-ratio: 376 / 736; container-type: inline-size; } .phone .ph { --scale: ${PHONE_WIDTH / 376}; }`;
  return {
    style: [...fonts, ...rules, frame].join("\n  "),
    visual: `${phonePalette(["dark"])}<div class="phone">${phoneScreen()}</div>`,
  };
}

export function previewCard(root, key) {
  const feature = PREVIEWS[key];
  const fonts = ["regular", "semibold", "bold"].map((weight, index) =>
    `@font-face { font-family: "Open Sans"; font-weight: ${[400, 600, 700][index]}; src: url(${dataUrl(root, `public/fonts/open-sans-${weight}.woff2`, "font/woff2")}); }`);
  const brand = dataUrl(root, "public/icon.svg", "image/svg+xml");
  const html = cardHtml({ ...feature, ...(feature.phone ? phoneVisual(root) : screenshotVisual(root, feature)), fonts, brand });
  return { html, digest: createHash("sha256").update(html).digest("hex") };
}
