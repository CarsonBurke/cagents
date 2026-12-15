// Still renders of the home page's hero window, in its Dark and Light
// themes, for places that can't run the page: the README's lead picture and
// the download page's link preview. scripts/hero-renders.mjs draws them from
// the served page and records a digest of what drew them, so the tests can
// tell when the renders no longer match the hero.
import { createHash } from "node:crypto";
import { readFileSync } from "node:fs";
import { renderHeroWindow } from "./themes.js";

export const HERO_RENDERS = {
  dark: "renders/hero-dark.webp",
  light: "renders/hero-light.webp",
};
export const HERO_DIGEST = "renders/digest.json";
// What the still shows, for its alt text.
export const HERO_ALT = "A cagents channel where Claude Code, working to its pinned plan, adds webhook retries with backoff while Codex reviews the change, beside the project sidebar and each account's remaining allowance.";

// The page width at which the hero window reaches its widest, 1240 by 775
// pixels (styles.css's .hero-app), drawn at 1.6 device pixels to the pixel:
// about twice the width GitHub gives a README's images.
export const HERO_VIEWPORT = { width: 1440, height: 1000 };
export const HERO_SCALE = 1.6;

// The rules of a stylesheet that can change how the window looks: the
// window's own (.a-*), its frame's and the hero's, inside whichever @media
// or @supports block holds them, with the page's fonts, its custom
// properties and the window's animations. Editing the rest of the site's
// styles leaves the renders current. The page's element defaults, such as
// its button and pre rules, can reach the window too; the window resets
// what it draws differently, so a change there is rare enough to leave to
// whoever makes it.
const WINDOW_SELECTOR = /\.(?:a-[\w-]+|theme-frame|hero-[\w-]+)\b|^:root$/;
const WINDOW_AT_RULE = /^@(?:font-face|keyframes a-)/;

function blocks(css) {
  const found = [];
  let depth = 0;
  let start = 0;
  let open = 0;
  for (let at = 0; at < css.length; at += 1) {
    const character = css[at];
    if (css.startsWith("/*", at)) {
      at = css.indexOf("*/", at + 2);
      if (at < 0) break;
      at += 1;
      if (depth === 0) start = at + 1;
    } else if (character === "{") {
      if (depth === 0) open = at;
      depth += 1;
    } else if (character === "}") {
      depth -= 1;
      if (depth === 0) {
        found.push({ prelude: css.slice(start, open).trim(), body: css.slice(open + 1, at) });
        start = at + 1;
      }
    }
  }
  return found;
}

export function windowRules(css) {
  return blocks(css).flatMap(({ prelude, body }) => {
    if (WINDOW_AT_RULE.test(prelude)) return [`${prelude}{${body}}`];
    if (prelude.startsWith("@media") || prelude.startsWith("@supports")) {
      const inner = windowRules(body);
      return inner.length ? [`${prelude}{${inner.join("")}}`] : [];
    }
    return prelude.split(",").some((selector) => WINDOW_SELECTOR.test(selector.trim())) ? [`${prelude}{${body}}`] : [];
  });
}

// The hero window's markup, with the app's palettes and icons, and the
// styles that draw it.
export function heroDigest(root) {
  const css = readFileSync(new URL("src/styles.css", root), "utf8");
  return createHash("sha256")
    .update(renderHeroWindow())
    .update("\0")
    .update(windowRules(css).join("\n"))
    .update("\0")
    .update(JSON.stringify({ HERO_VIEWPORT, HERO_SCALE }))
    .digest("hex");
}
