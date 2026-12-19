// Turns a page's `<!--screenshot:NAME-->` markers into expandable screenshots.
// Every screenshot is a real capture of the native app; screens.json names
// each one's alt text and the themes it was captured in.
import { readFileSync } from "node:fs";
import { escapeHtml } from "./html.js";

// The pixel size of a WebP, from its VP8, VP8L or VP8X header.
export function webpSize(bytes) {
  const tag = (offset) => bytes.toString("latin1", offset, offset + 4);
  if (tag(0) !== "RIFF" || tag(8) !== "WEBP") throw new Error("not a WebP file");
  const chunk = tag(12);
  if (chunk === "VP8X") {
    return { width: 1 + bytes.readUIntLE(24, 3), height: 1 + bytes.readUIntLE(27, 3) };
  }
  if (chunk === "VP8L") {
    const bits = bytes.readUInt32LE(21);
    return { width: 1 + (bits & 0x3fff), height: 1 + ((bits >> 14) & 0x3fff) };
  }
  if (chunk === "VP8 ") {
    return { width: bytes.readUInt16LE(26) & 0x3fff, height: bytes.readUInt16LE(28) & 0x3fff };
  }
  throw new Error(`unknown WebP chunk ${chunk}`);
}

function loadCapture(root, name, themes) {
  const files = Object.fromEntries(
    themes.map((theme) => [theme, `src/screens/${name}-${theme}`]),
  );
  const size = webpSize(readFileSync(new URL(`${files[themes[0]]}.webp`, root)));
  for (const theme of themes.slice(1)) {
    const other = webpSize(readFileSync(new URL(`${files[theme]}.webp`, root)));
    if (other.width !== size.width || other.height !== size.height) {
      throw new Error(`${name}: the ${theme} capture is ${other.width}x${other.height}, not ${size.width}x${size.height}`);
    }
  }
  return { files, ...size };
}

export function loadScreens(root) {
  const manifest = JSON.parse(readFileSync(new URL("screens.json", root), "utf8"));
  const screens = {};
  for (const [name, screen] of Object.entries(manifest)) {
    const themes = screen.themes ?? ["dark", "light"];
    const mobile = screen.mobile && loadCapture(root, screen.mobile, themes);
    screens[name] = { ...screen, themes, ...loadCapture(root, name, themes), mobile };
  }
  return screens;
}

export function pictureHtml(screen, { eager = false } = {}) {
  const [primary, ...rest] = screen.themes;
  const sources = [];
  if (screen.mobile) {
    const { files, width, height } = screen.mobile;
    for (const theme of [...rest, primary]) {
      const preference = theme === primary ? "" : ` and (prefers-color-scheme: ${theme})`;
      for (const format of ["avif", "webp"]) {
        sources.push(`<source media="(max-width: 640px)${preference}" type="image/${format}" srcset="/${files[theme]}.${format}" width="${width}" height="${height}" />`);
      }
    }
  }
  // The light capture is chosen only when the reader asks for light; dark is
  // the fallback, as it is for the app.
  for (const theme of rest) {
    const media = `(prefers-color-scheme: ${theme})`;
    sources.push(`<source media="${media}" type="image/avif" srcset="/${screen.files[theme]}.avif" />`);
    sources.push(`<source media="${media}" type="image/webp" srcset="/${screen.files[theme]}.webp" />`);
  }
  sources.push(`<source type="image/avif" srcset="/${screen.files[primary]}.avif" />`);
  const loading = eager ? `fetchpriority="high"` : `loading="lazy"`;
  const img = `<img src="/${screen.files[primary]}.webp" width="${screen.width}" height="${screen.height}" alt="${escapeHtml(screen.alt)}" decoding="async" ${loading} />`;
  const caption = screen.caption ? `<figcaption>${escapeHtml(screen.caption)}</figcaption>` : "";
  const icon = `<svg class="shot-expand-icon" viewBox="-4 -4 24 24" aria-hidden="true"><path d="M6 2H2v4m8-4h4v4M2 10v4h4m8-4v4h-4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" /></svg>`;
  // A preview can show just a pane. Keep the entire window available to
  // the viewer, to visitors without JavaScript and to open-in-new-tab.
  const origin = screen.origin ? ` data-origin="${screen.origin.join(" ")}"` : "";
  const full = screen.full ? `src/screens/${screen.full}` : `${screen.files[primary]}.webp`;
  return `<a class="shot-expand" href="/${full}"><span class="visually-hidden">Expand screenshot. </span><picture data-themes="${screen.themes.join(" ")}"${origin}>${sources.join("")}${img}</picture>${icon}</a>${caption}`;
}

// The themes every screenshot on the page was captured in. A reader sees the
// app in one theme throughout: until each capture has a light variant, light
// mode shows the dark captures too, rather than mixing dark and light app
// windows on one page.
// Dark comes first, as the fallback, whatever order screens.json lists.
export function sharedThemes(names, screens) {
  const themes = ["dark", "light"].filter((theme) => names.every((name) => screens[name].themes.includes(theme)));
  if (!themes.length) throw new Error(`the page's screenshots share no theme: ${names.join(", ")}`);
  return themes;
}

// One session shown two ways, chat and terminal, in the same frame, with a
// switch between them. Without scripts both captures show, one above the other.
const VIEWS = [["chat", "Chat"], ["terminal", "Terminal"]];

export function compareHtml(names, screens, themes) {
  const buttons = VIEWS.map(([view, label], index) =>
    `<button type="button" data-view="${view}" aria-pressed="${index === 0}">${label}</button>`);
  const views = names.map((name, index) =>
    `<div class="compare-view shot pane" data-view="${VIEWS[index][0]}">${pictureHtml({ ...screens[name], themes })}</div>`);
  return `<div class="compare-switch" role="group" aria-label="Show the session in" hidden>${buttons.join("")}</div><div class="compare-views">${views.join("")}</div>`;
}

// Captures are taken at twice the app's scale. A frame never grows past the
// capture's own size, so a small capture such as a menu stays sharp instead
// of being stretched to fill its column.
const CAPTURE_SCALE = 2;
const FRAMED = /<figure\b([^>]*(?<![-\w])class="(?:[^"]*\s)?shot(?:\s[^"]*)?"[^>]*)>(\s*)(?=<!--screenshot:([a-z0-9-]+?)(?::eager)?-->)/g;

// Adds the capture's natural width to a figure's own style, if it has one.
function withNaturalWidth(attributes, width) {
  const property = `--natural-width: ${width}px`;
  const style = /(?<![-\w])style="([^"]*)"/;
  return style.test(attributes)
    ? attributes.replace(style, (_, existing) => `style="${existing.replace(/;?\s*$/, "; ")}${property}"`)
    : `${attributes} style="${property}"`;
}

export function renderPage(html, { screens }) {
  const marker = /<!--screenshot:([a-z0-9-]+?)(:eager)?-->/g;
  const compare = /<!--compare:([a-z0-9-]+?):([a-z0-9-]+?)-->/g;
  const names = [
    ...[...html.matchAll(marker)].map(([, name]) => name),
    ...[...html.matchAll(compare)].flatMap(([, chat, terminal]) => [chat, terminal]),
  ];
  for (const name of names) {
    if (!screens[name]) throw new Error(`the page names screenshot ${name}, which screens.json does not list`);
  }
  if (!names.length) return html;
  const themes = sharedThemes(names, screens);
  return html
    .replace(FRAMED, (_, attributes, space, name) => `<figure${withNaturalWidth(attributes, screens[name].width / CAPTURE_SCALE)}>${space}`)
    .replace(compare, (_, chat, terminal) => compareHtml([chat, terminal], screens, themes))
    .replace(marker, (_, name, eager) => pictureHtml({ ...screens[name], themes }, { eager: Boolean(eager) }));
}
