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
// window's own (.a-*), its frame's and the hero stage's, but not those only
// the theme showcase's windows match, inside whichever conditional block
// holds them, with the page's fonts, the window's
// animations, and the page's custom properties the window reads. Editing
// the rest of the site's styles leaves the renders current. The page's
// element defaults, such as its button and pre rules, can reach the window
// too; the window resets what it draws differently, so a change there is
// rare enough to leave to whoever makes it.
const WINDOW_SELECTOR = /\.(?:a-[\w-]+|theme-frame|hero-(?:stage|app|frame))\b/;
// A selector that names the theme showcase's own wrappers matches only its
// windows, never the hero's.
const SHOWCASE_SELECTOR = /\.theme-(?:showcase|stage|wall|card)\b/;
const WINDOW_AT_RULE = /^@(?:font-face|keyframes a-)/;
const ROOT = /^:root$/;

// The top-level rules of a stylesheet, without its comments, as their
// preludes and bodies. Statement at-rules, such as @import, are left out.
function blocks(css) {
  const text = css.replace(/\/\*[\s\S]*?\*\//g, "");
  const found = [];
  let depth = 0;
  let start = 0;
  let open = 0;
  for (let at = 0; at < text.length; at += 1) {
    const character = text[at];
    if (character === ";" && depth === 0) {
      start = at + 1;
    } else if (character === "{") {
      if (depth === 0) open = at;
      depth += 1;
    } else if (character === "}") {
      depth -= 1;
      if (depth < 0) throw new Error(`styles.css: an unmatched } at ${text.slice(Math.max(0, at - 40), at + 1)}`);
      if (depth === 0) {
        found.push({ prelude: text.slice(start, open).trim(), body: text.slice(open + 1, at) });
        start = at + 1;
      }
    }
  }
  if (depth !== 0) throw new Error("styles.css: an unclosed {");
  return found;
}

// A selector list's selectors, split at its own commas rather than those
// inside :is() and the like.
const selectors = (prelude) => prelude.split(/,(?![^(]*\))/).map((selector) => selector.trim());
const matches = (prelude, pattern) => selectors(prelude).some((selector) => pattern.test(selector));
const reachesHero = (prelude) => selectors(prelude).some((selector) => WINDOW_SELECTOR.test(selector) && !SHOWCASE_SELECTOR.test(selector));

// The rules whose prelude `wanted` accepts, kept inside the conditional
// at-rules (@media, @supports, @container, @layer and the like) that hold
// them. A rule nested in another is judged as part of it.
function select(css, wanted) {
  return blocks(css).flatMap(({ prelude, body }) => {
    if (prelude.startsWith("@") && !WINDOW_AT_RULE.test(prelude)) {
      const inner = select(body, wanted);
      return inner.length ? [`${prelude}{${inner.join("")}}`] : [];
    }
    return wanted(prelude) ? [`${prelude}{${body.trim()}}`] : [];
  });
}

// The rules a selector pattern names, as select keeps them.
export const rulesMatching = (css, pattern) => select(css, (prelude) => !prelude.startsWith("@") && matches(prelude, pattern));

const variables = (text) => new Set([...text.matchAll(/var\((--[\w-]+)/g)].map(([, name]) => name));

export function windowRules(css) {
  const rules = select(css, (prelude) => WINDOW_AT_RULE.test(prelude) || reachesHero(prelude));
  // Of the page's own custom properties, those the window reads, and those
  // they read in turn.
  const roots = select(css, (prelude) => matches(prelude, ROOT));
  const used = variables(rules.join(""));
  let kept;
  for (let count = -1; count !== used.size;) {
    count = used.size;
    kept = roots.map((rule) => rule.replace(/(?<=\{)[^{}]*(?=\})/g, (declarations) =>
      declarations.split(";").map((part) => part.trim()).filter((part) => used.has(part.split(":")[0].trim())).join(";")));
    for (const name of variables(kept.join(""))) used.add(name);
  }
  return [...kept.filter((rule) => !/\{\}+$/.test(rule)), ...rules];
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
    .update("\0")
    // How the script draws them.
    .update(readFileSync(new URL("scripts/hero-renders.mjs", root), "utf8"))
    .digest("hex");
}
