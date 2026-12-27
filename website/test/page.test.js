import assert from "node:assert/strict";
import { existsSync, readFileSync, statSync } from "node:fs";
import test from "node:test";
import { renderDownloads, SITE, VISITOR_PLATFORMS } from "../lib/downloads.js";
import { features, GROUPS } from "../lib/features.js";
import { keepFlagsWhole } from "../lib/html.js";
import { renderArrowLinks } from "../lib/links.js";
import { renderSitePage } from "../lib/page.js";
import { pages, pageSource } from "../lib/pages.js";
import { PLATFORMS } from "../lib/release.js";
import { loadCurated, releaseNotes } from "../lib/releases.js";
import { HERO_ALT, HERO_DIGEST, HERO_RENDERS, HERO_SCALE, heroDigest, windowRules } from "../lib/hero-render.js";
import { loadScreens, renderPage, sharedThemes, webpSize } from "../lib/screens.js";

const root = new URL("../", import.meta.url);
const repository = new URL("../", root);
const screens = loadScreens(root);
const source = readFileSync(new URL("index.html", root), "utf8");
// The page as built when GitHub can't be reached, and once every download is released.
const page = renderSitePage(source, { root, screens, release: null });
const releaseTag = "v0.2.5";
const released = renderSitePage(source, {
  root,
  screens,
  release: {
    tag_name: releaseTag,
    assets: Object.values(PLATFORMS).map(({ asset }) => ({ name: asset })),
  },
});
// Every other page the site builds, as served.
const otherPages = Object.entries(pages).filter(([name]) => name !== "home").map(([name]) =>
  renderSitePage(pageSource(name, root), { root, screens, release: null, releases: releaseNotes(loadCurated(root), null), page: name }));

test("every screenshot screens.json lists is shown on some page", () => {
  const shown = new Set(Object.keys(pages).flatMap((name) =>
    [...pageSource(name, root).matchAll(/<!--(?:screenshot:([a-z0-9-]+?)(?::eager)?|compare:([a-z0-9-]+?):([a-z0-9-]+?))-->/g)]
      .flatMap((names) => names.slice(1).filter(Boolean))));
  assert.deepEqual(Object.keys(screens).filter((name) => !shown.has(name)), []);
});

test("every screenshot has both formats in every theme it lists, at a sensible weight", () => {
  for (const [name, screen] of Object.entries(screens)) {
    assert.ok(screen.alt.length > 20, `${name} needs alt text that describes it`);
    const files = [...Object.values(screen.files), ...Object.values(screen.mobile?.files ?? {})];
    for (const file of files) {
      for (const format of ["avif", "webp"]) {
        const path = new URL(`${file}.${format}`, root);
        assert.ok(existsSync(path), `${file}.${format} is missing`);
        assert.ok(statSync(path).size < 400_000, `${file}.${format} is over 400 kB`);
      }
    }
  }
});

test("images are sized, described and lazy below the fold", () => {
  const images = [...page.matchAll(/<img\b[^>]*>/g)].map(([tag]) => tag);
  assert.ok(images.length > 4);
  for (const tag of images) {
    assert.match(tag, /\balt="/, tag);
    if (tag.includes("/screens/")) {
      assert.match(tag, /\bwidth="\d+" height="\d+"/, tag);
    }
  }
  // The hero is drawn live, so every capture on the page is below the fold.
  const shots = images.filter((tag) => tag.includes("/screens/"));
  for (const tag of shots) assert.match(tag, /loading="lazy"/, tag);
});

test("previews open the complete window, including from a mobile detail", () => {
  const links = new Map();
  for (const html of [page, ...otherPages]) {
    for (const [, path, content] of html.matchAll(/<a class="shot-expand" href="([^"]+)">([\s\S]*?)<\/a>/g)) {
      const [, thumbnail] = content.match(/<img src="([^"]+)"/);
      links.set(thumbnail, path);
    }
  }
  for (const [name, screen] of Object.entries(screens)) {
    const preview = `/${screen.files.dark}.webp`;
    const full = screen.full ? `/src/screens/${screen.full}` : preview;
    assert.equal(links.get(preview), full, name);
    const bytes = readFileSync(new URL(full.slice(1), root));
    assert.ok(bytes.length < 400_000, full);
    const { width, height } = webpSize(bytes);
    const [x, y] = screen.origin;
    const detail = screen.mobile ?? screen;
    assert.ok(x >= 0 && x + detail.width <= width, name);
    assert.ok(y >= 0 && y + detail.height <= height, name);
  }
});

test("each workflow control has a matching readable panel and feature link", () => {
  const section = page.match(/<section[^>]+id="worktrees"[\s\S]*?<\/section>/)[0];
  const controls = [...section.matchAll(/<button[^>]+data-view="([^"]+)" aria-controls="([^"]+)" aria-pressed="([^"]+)"/g)];
  assert.deepEqual(controls.map(([, key]) => key), ["worktrees", "editor", "review"]);
  for (const [, key, id, pressed] of controls) {
    assert.equal(pressed, String(key === "worktrees"));
    const panel = section.split(`id="${id}" data-view="${key}">`)[1].split("</article>")[0];
    assert.ok(panel.includes(`href="/${key === "editor" ? "ceditor" : key}/"`));
    assert.ok(panel.includes(`src="/src/screens/${key}-dark.webp"`));
  }
});

// GitHub's anchor for a Markdown heading.
const slug = (heading) =>
  heading
    .trim()
    .toLowerCase()
    .replace(/[^\p{L}\p{N}\s_-]/gu, "")
    .replace(/\s/g, "-");

test("in-page links and repository links lead somewhere", () => {
  const ids = new Set([...page.matchAll(/\bid="([^"]+)"/g)].map(([, id]) => id));
  for (const [, target] of page.matchAll(/href="#([^"]*)"/g)) {
    assert.ok(ids.has(target), `#${target} has no target`);
  }
  for (const [, path, anchor] of page.matchAll(/https:\/\/github\.com\/CarsonBurke\/cagents\/blob\/main\/([^"#]+)(?:#([^"]+))?/g)) {
    const file = new URL(path, repository);
    assert.ok(existsSync(file), `${path} is not in the repository`);
    if (anchor) {
      const headings = [...readFileSync(file, "utf8").matchAll(/^#{1,6} (.+)$/gm)].map(([, text]) => slug(text));
      assert.ok(headings.includes(anchor), `${path} has no heading for #${anchor}`);
    }
  }
});

test("install actions lead to project guides or release downloads", () => {
  const downloads = "/download/";
  for (const html of [page, released]) {
    const installs = [...html.matchAll(/<a class="button primary[^"]*"(?: data-for="([^"]+)")? href="([^"]+)"/g)];
    const generic = installs.filter(([, platforms]) => !platforms || platforms.split(" ").includes("other"));
    assert.ok(generic.length >= 3, "the navigation, hero and closing band each offer the download page");
    for (const [, , href] of generic) assert.equal(href, downloads);
    for (const [, , href] of installs) {
      assert.match(href, /^(?:\/download\/$|\/docs\/installation\/#|https:\/\/github\.com\/CarsonBurke\/cagents\/releases\/download\/v\d+\.\d+\.\d+\/)/, href);
    }
  }
  assert.doesNotMatch(
    page,
    /curl\s|install\.sh|\bsh -c\b|\b(?:brew|apt|apt-get|dnf|pacman|yay|flatpak|snap) install\b|\bdpkg -i\b|\brpm -i/,
    "the page shows no install command",
  );
  assert.ok(page.includes('href="/releases/"'), "the closing band links the release notes");
  const text = page.replace(/<svg[\s\S]*?<\/svg>/g, "").replace(/<[^>]*>/g, " ");
  assert.doesNotMatch(text, /\bv?\d+\.\d+\.\d+\b/, "the page names no release version");
});

test("every screenshot on a page offers the same themes", () => {
  for (const html of [page, ...otherPages]) {
    const pictures = [...html.matchAll(/<picture[^>]*>([\s\S]*?)<\/picture>/g)].map(([, content]) =>
      [...content.matchAll(/media="(\(prefers-color-scheme: [^"]+\))"/g)].map(([, media]) => media).join(","),
    );
    assert.ok(new Set(pictures).size <= 1, `screenshots mix theme sets: ${[...new Set(pictures)].join(" | ")}`);
  }
});

test("the keyboard fact shows Linux shortcuts until the script detects a Mac", () => {
  const keys = [...page.matchAll(/<span class="keys" data-platform="(\w+)"( hidden)?>/g)];
  assert.deepEqual(
    keys.map(([, platform, hidden]) => [platform, Boolean(hidden)]),
    [["linux", false], ["mac", true]],
  );
});

test("headings descend without skipping a level", () => {
  const levels = [...page.matchAll(/<h([1-6])\b/g)].map(([, level]) => Number(level));
  assert.equal(levels[0], 1);
  assert.equal(levels.filter((level) => level === 1).length, 1);
  levels.reduce((previous, level) => {
    assert.ok(level <= previous + 1, `h${level} follows h${previous}`);
    return level;
  });
});

test("the README's screenshots are in the repository", () => {
  const readme = readFileSync(new URL("README.md", repository), "utf8");
  const paths = [
    ...readme.matchAll(/(?:src|srcset)="(website\/[^"]+)"/g),
    ...readme.matchAll(/\]\((website\/[^)]+)\)/g),
  ].map(([, path]) => path);
  assert.ok(paths.length >= 5, "the README shows the hero and its tour");
  for (const path of paths) assert.ok(existsSync(new URL(path, repository)), `${path} is missing`);
});

test("the README opens with the homepage hero's headline and lede", () => {
  const readme = readFileSync(new URL("README.md", repository), "utf8");
  const words = (text) => text.replace(/<[^>]+>/g, " ").replace(/\s+/g, " ").trim();
  const headline = words(source.match(/<h1 id="hero-title">([\s\S]*?)<\/h1>/)[1]);
  const lede = words(source.match(/<p class="lede">([\s\S]*?)<\/p>/)[1]);
  const tagline = readme.match(/<h1 align="center">[\s\S]*?<\/h1>\s*<p align="center">([\s\S]*?)<\/p>/);
  assert.ok(tagline, "the README has a tagline under its title");
  assert.equal(words(tagline[1]), headline);
  const intro = readme.split("</picture>")[1].trim().split(/\n\s*\n/)[0];
  assert.equal(words(intro), lede);
});

test("the README's picture is the hero window, rendered from the hero as it is now", () => {
  const readme = readFileSync(new URL("README.md", repository), "utf8");
  const picture = readme.match(/<picture>([\s\S]*?)<\/picture>/)[1];
  assert.equal(picture.match(/<source media="\(prefers-color-scheme: light\)" srcset="([^"]+)">/)?.[1], `website/${HERO_RENDERS.light}`);
  const image = picture.match(/<img src="([^"]+)" width="(\d+)" alt="([^"]*)">/);
  assert.ok(image, "the README's picture has a fallback image");
  const [, src, width, alt] = image;
  assert.equal(src, `website/${HERO_RENDERS.dark}`);
  assert.equal(alt, HERO_ALT);
  const sizes = Object.values(HERO_RENDERS).map((path) => webpSize(readFileSync(new URL(path, root))));
  assert.deepEqual(sizes[1], sizes[0], "both renders are the same size");
  assert.equal(Number(width), Math.round(sizes[0].width / HERO_SCALE));
  const { digest } = JSON.parse(readFileSync(new URL(HERO_DIGEST, root), "utf8"));
  assert.equal(digest, heroDigest(root), "the hero renders are out of date: run npm run hero-renders, then npm run og-images");
});

test("the hero renders' digest takes the styles that can reach the window, not the rest of the page's or the showcase's", () => {
  const css = `@charset "utf-8";
    /* page */ .nav { color: red; }
    @font-face { font-family: x; src: url(x.woff2); }
    :root { --page: blue; --sans: var(--face), sans-serif; --face: x; --line: red }
    @media (prefers-color-scheme: light) { :root { --page: white; } }
    .a-window .i, /* the nav's too */ .nav-item { width: 16px; color: var(--line); }
    .a-window { font-family: var(--sans); }
    @media (max-width: 640px) { .nav { gap: 0; } .hero-frame { aspect-ratio: 4 / 5; } }
    @supports (container-type: inline-size) { @container (min-width: 1px) { .a-tab { gap: 2px; } } }
    @media (hover: none) { .nav { gap: 1px; } }
    .hero-copy { margin: 0; }
    /* only the showcase's windows */ .theme-card .a-window { scale: 2; }
    .theme-card .theme-frame, .theme-frame:hover { outline: 0; }
    .theme-card :is(.a-spin, .a-cursor) { animation: none; }
    @keyframes a-spin { to { transform: rotate(1turn); } }
    @keyframes fade { to { opacity: 0; } }`;
  assert.deepEqual(windowRules(css).map((rule) => rule.replace(/\s+/g, " ")), [
    ":root{--sans: var(--face), sans-serif;--face: x;--line: red}",
    "@font-face{font-family: x; src: url(x.woff2);}",
    ".a-window .i, .nav-item{width: 16px; color: var(--line);}",
    ".a-window{font-family: var(--sans);}",
    "@media (max-width: 640px){.hero-frame{aspect-ratio: 4 / 5;}}",
    "@supports (container-type: inline-size){@container (min-width: 1px){.a-tab{gap: 2px;}}}",
    ".theme-card .theme-frame, .theme-frame:hover{outline: 0;}",
    "@keyframes a-spin{to { transform: rotate(1turn); }}",
  ]);
  assert.throws(() => windowRules(".a-x { content: \"}\" } .a-y {}"), /unmatched/);
});

// Made-up captures with the given themes, without reading any files.
const fakeScreens = (themesByName) =>
  Object.fromEntries(
    Object.entries(themesByName).map(([name, themes]) => [
      name,
      {
        alt: `${name} capture`,
        themes,
        files: Object.fromEntries(themes.map((theme) => [theme, `src/screens/${name}-${theme}`])),
        width: 10,
        height: 10,
      },
    ]),
  );
const fakePage = (names) => names.map((name) => `<figure class="shot"><!--screenshot:${name}--></figure>`).join("");

test("captures that all have a light variant show it in light mode", () => {
  const screens = fakeScreens({ one: ["light", "dark"], two: ["dark", "light"] });
  const html = renderPage(fakePage(["one", "two"]), { screens });
  const pictures = [...html.matchAll(/<picture data-themes="([^"]+)">([\s\S]*?)<\/picture>/g)];
  assert.equal(pictures.length, 2);
  for (const [, themes, content] of pictures) {
    assert.equal(themes, "dark light");
    assert.match(content, /media="\(prefers-color-scheme: light\)"[^>]*srcset="\/src\/screens\/\w+-light\.webp"/);
    assert.match(content, /<img src="\/src\/screens\/\w+-dark\.webp"/, "dark stays the fallback");
  }
});

test("one dark-only capture keeps every capture dark", () => {
  const screens = fakeScreens({ one: ["dark", "light"], two: ["dark"] });
  const html = renderPage(fakePage(["one", "two"]), { screens });
  assert.doesNotMatch(html, /prefers-color-scheme|-light\./);
  assert.equal([...html.matchAll(/<picture data-themes="dark">/g)].length, 2);
});

test("mobile sources come before the matching desktop themes and carry their own size", () => {
  const screens = fakeScreens({ one: ["dark", "light"], two: ["dark", "light"] });
  screens.one.mobile = {
    width: 800,
    height: 1000,
    files: { dark: "src/screens/one-mobile-dark", light: "src/screens/one-mobile-light" },
  };
  const html = renderPage(fakePage(["one", "two"]), { screens });
  const [mobile, desktop] = [...html.matchAll(/<picture[^>]*>([\s\S]*?)<\/picture>/g)].map(([, content]) => content);
  const sources = [...mobile.matchAll(/<source\b[^>]*>/g)].map(([source]) => source);
  assert.equal(sources.length, 7);
  for (const [index, format] of ["avif", "webp"].entries()) {
    assert.match(sources[index], /media="\(max-width: 640px\) and \(prefers-color-scheme: light\)"/);
    assert.ok(sources[index].includes(`one-mobile-light.${format}`));
    assert.match(sources[index + 2], /media="\(max-width: 640px\)"/);
    assert.ok(sources[index + 2].includes(`one-mobile-dark.${format}`));
  }
  for (const source of sources.slice(0, 4)) assert.match(source, /width="800" height="1000"/);
  assert.match(sources[4], /prefers-color-scheme: light/);
  assert.doesNotMatch(desktop, /max-width|mobile/);
});

test("captures that share no theme are an error", () => {
  const screens = fakeScreens({ one: ["dark"], two: ["light"] });
  assert.throws(() => renderPage(fakePage(["one", "two"]), { screens }), /share no theme/);
  assert.deepEqual(sharedThemes(["two"], screens), ["light"]);
});

test("the stylesheet's light-capture switch matches the markup", () => {
  const css = readFileSync(new URL("src/styles.css", root), "utf8");
  assert.ok(css.includes('picture[data-themes~="light"]'), "styles.css no longer keys light surfaces on data-themes");
  const html = renderPage(fakePage(["one"]), { screens: fakeScreens({ one: ["dark", "light"] }) });
  assert.ok(html.includes('<picture data-themes="dark light">'));
});

test("download links fall back to guides until the files are released", () => {
  assert.doesNotMatch(page, /releases\/(?:latest\/)?download\//, "an unreleased file would be a dead link");
  for (const { asset } of Object.values(PLATFORMS)) {
    assert.ok(released.includes(`href="https://github.com/CarsonBurke/cagents/releases/download/${releaseTag}/${asset}"`), asset);
  }
  for (const html of [page, released]) {
    assert.doesNotMatch(html, /%%|<!--platform-script/, "every download placeholder is filled");
  }
  assert.match(page, /data-for="linux" href="[^"]+" aria-label="Install on Linux">/);
  assert.match(released, /data-for="linux" href="[^"]+" aria-label="Download for Linux">/);
  // Open Anyway applies only to the downloaded disk image.
  assert.doesNotMatch(page, /Open Anyway/);
  assert.match(released, /Open Anyway/);
  // The steps a browser's download needs are beside the button that starts it.
  const note = (html, platform) => html.match(new RegExp(`<p data-for="${platform}">([\\s\\S]*?)</p>`))[1];
  assert.match(note(released, "linux"), /allow it to run as a program[\s\S]*href="\/download\/#linux"/);
  assert.equal(note(page, "linux"), "", "the guide it links to instead has its own steps");
  assert.match(note(released, "mac"), /^For Apple Silicon[\s\S]*href="\/download\/#macos"/);
});

test("no page markets a platform cagents doesn't release", () => {
  for (const html of [page, released, ...otherPages]) {
    // What visitors and search engines read: the page without its scripts,
    // apart from its structured data.
    const read = html.replace(/<script>[\s\S]*?<\/script>|<script type="module"[\s\S]*?<\/script>/g, "");
    assert.doesNotMatch(read, /Not released|isn't released|iPhone app|Windows (?:build|app|download)/i);
    // The Android app is offered as a release's APK, which no release has yet.
    assert.doesNotMatch(read, /href="[^"]*\.apk"/);
  }
});

test("the Android app's page links its APK only from a release that carries it", () => {
  const desktop = Object.values(PLATFORMS).map(({ asset }) => asset);
  const release = (tag, assets) => assets && { tag_name: tag, assets: assets.map((name) => ({ name })) };
  // `android` is the newest release carrying the app (releases.js's
  // androidRelease); `latest` the latest release.
  const mobile = (android, latest = android) => renderSitePage(pageSource("mobile", root), {
    root, screens, page: "mobile", release: latest, android,
  });
  for (const html of [mobile(null), mobile(release(releaseTag, desktop)), mobile(release(releaseTag, [...desktop, "cagents-android-0.2.5.apk"]))]) {
    assert.match(html, /<a class="button primary" href="#install">Build the app<\/a>/);
    assert.match(html, /\.\/gradlew :androidApp:assemblePreview/);
    assert.doesNotMatch(html, /\.apk"/);
  }
  // Without a release to read, the page claims nothing about what releases carry.
  assert.doesNotMatch(mobile(null), /latest cagents release/);
  assert.match(mobile(null, release(releaseTag, desktop)), new RegExp(`The latest cagents release, ${releaseTag.replace(/^v/, "")}, doesn't include the app yet`));

  const carrying = release(releaseTag, [...desktop, "cagents-android-0.2.5.apk", "SHA256SUMS-android"]);
  const download = `https://github.com/CarsonBurke/cagents/releases/download/${releaseTag}/`;
  for (const html of [mobile(carrying), mobile(carrying, release("v0.2.7", desktop))]) {
    assert.ok(html.includes(`<a class="button primary" href="${download}cagents-android-0.2.5.apk">`));
    assert.ok(html.includes(`curl -fsSLO ${download}SHA256SUMS-android`));
    assert.ok(html.includes('<a class="button primary" href="#install">Get the app</a>'));
    assert.doesNotMatch(html, /doesn't include the app yet|gradlew/);
  }
  // The page says where an older APK is from, rather than calling it the latest.
  const lede = (html) => html.match(/<p class="section-lede">([\s\S]*?)<\/p>/g).find((p) => p.includes("APK")).replace(/\s+/g, " ");
  assert.match(lede(mobile(carrying)), /Version 0\.2\.5 of the app is in the latest cagents release/);
  const older = lede(mobile(carrying, release("v0.2.7", desktop)));
  assert.match(older, /it's in the cagents 0\.2\.5 release, as an APK/);
  assert.match(older, /Not every release includes it, and the latest, 0\.2\.7, doesn't\./);
  assert.doesNotMatch(older, /latest cagents release/);
  // Without the latest release, or when GitHub marks an older one latest, the
  // page names the APK's release and claims nothing about the latest.
  for (const latest of [null, release("v0.2.3", desktop)]) {
    const text = lede(mobile(carrying, latest));
    assert.match(text, /it's in the cagents 0\.2\.5 release, as an APK/);
    assert.doesNotMatch(text, /latest/);
  }
});

test("every platform the page shows content for is one the visitor can have", () => {
  const css = readFileSync(new URL("src/styles.css", root), "utf8");
  const named = new Set([...page.matchAll(/data-for="([^"]+)"/g)].flatMap(([, list]) => list.split(" ")));
  for (const platform of named) assert.ok(VISITOR_PLATFORMS.includes(platform), `data-for names ${platform}`);
  for (const platform of VISITOR_PLATFORMS) {
    // A phone or tablet is offered nothing: the page's other platforms are hidden from it.
    if (platform !== "mobile") assert.ok(named.has(platform), `nothing on the page is for ${platform} visitors`);
    assert.ok(css.includes(`:root[data-platform="${platform}"] [data-for]:not([data-for~="${platform}"])`), `styles.css never hides other platforms' content from ${platform} visitors`);
  }
  for (const [, platform] of page.matchAll(/data-download-item="(\w+)"/g)) assert.ok(VISITOR_PLATFORMS.includes(platform));
  // The hero and the closing band each offer a visitor exactly one primary
  // action, and a phone or tablet none.
  for (const section of [/<section class="hero"[\s\S]*?<\/section>/.exec(page)[0], /<section class="closing"[\s\S]*?<\/section>/.exec(page)[0]]) {
    for (const platform of VISITOR_PLATFORMS) {
      const shown = [...section.matchAll(/<a class="button primary" data-for="([^"]+)"/g)].filter(([, list]) => list.split(" ").includes(platform));
      assert.equal(shown.length, platform === "mobile" ? 0 : 1, platform);
    }
  }
  assert.match(page, /<head>[\s\S]*<script>\(\(\) => \{\n  const detectPlatform = function detectPlatform[\s\S]*<\/head>/);
});

test("every text link is an arrow link, with the arrow drawn rather than typed", () => {
  // Links that aren't arrow links each have a role of their own.
  const roles = new Set(["arrow-link", "button", "shot-expand", "brand", "nav-github", "platform-link", "card-link", "hero-phone", "provider-link"]);
  for (const html of [page, released, ...otherPages]) {
    // A breadcrumb is navigation, styled as a trail rather than a link.
    const main = html.slice(html.indexOf("<main"), html.indexOf("</main>")).replace(/<nav class="breadcrumb"[\s\S]*?<\/nav>/, "");
    // The docs are reading pages, whose links sit in sentences and lists
    // (see docs.test.js).
    if (main.includes('class="docs-layout')) continue;
    for (const [anchor] of main.matchAll(/<a\b[^>]*>/g)) {
      const classes = anchor.match(/\bclass="([^"]*)"/)?.[1].split(/\s+/) ?? [];
      assert.ok(classes.some((name) => roles.has(name)), `${anchor} has no link style`);
    }
    for (const [anchor, label] of main.matchAll(/<a\b[^>]*\bclass="(?:[^"]*\s)?arrow-link\b[^>]*>([\s\S]*?)<\/a>/g)) {
      assert.match(label, /<span class="arrow-tail">[^<\s]+<svg class="arrow"/, anchor);
    }
    const prose = main.replace(/<svg[\s\S]*?<\/svg>|<kbd[^>]*>[^<]*<\/kbd>/g, "");
    assert.doesNotMatch(prose, /[→↓↗›]/, "a text arrow is left in the page");
  }
  assert.match(released, /Privacy &amp; Security\. <a class="arrow-link" href="[^"]+">Install <span class="arrow-tail">steps<svg/,
    "the macOS note's guide link is an arrow link");
});

test("an arrow link the build can't draw fails the build", () => {
  assert.throws(() => renderArrowLinks(`<a class='arrow-link' href="x">Go</a>`), /can't draw the arrow/);
  assert.throws(() => renderArrowLinks(`<a class="arrow-link" href="x"><em>Go</em></a>`), /must be text/);
  assert.equal(renderArrowLinks(renderArrowLinks(`<a class="arrow-link" href="x">Go on</a>`)),
    renderArrowLinks(`<a class="arrow-link" href="x">Go on</a>`), "rendering twice changes nothing");
});

test("the footer doesn't advertise the font licences, which stay beside the fonts", () => {
  assert.doesNotMatch(page, /Open Font License|OFL\.txt/);
  for (const file of ["OpenSans-OFL.txt", "NotoSansMono-OFL.txt"]) {
    assert.ok(existsSync(new URL(`public/fonts/${file}`, root)), `${file} must ship with the fonts`);
  }
});

test("the Features menu lists every feature page with its icon and summary, on every page", () => {
  const listed = Object.entries(features);
  const names = Object.keys(pages).filter((name) => name !== "home");
  for (const [index, html] of [page, ...otherPages].entries()) {
    const current = names[index - 1];
    const panel = html.slice(html.indexOf('id="features-menu"'), html.indexOf("</header>"));
    const sheet = html.slice(html.indexOf('id="site-menu"'), html.indexOf("</dialog>", html.indexOf('id="site-menu"')));
    for (const menu of [panel, sheet]) {
      const items = [...menu.matchAll(/<a class="menu-item" href="([^"]+)"( aria-current="page")?><svg class="menu-icon"[\s\S]*?<span class="menu-name">([^<]+)<\/span><span class="menu-summary">([^<]+)<\/span>/g)];
      assert.deepEqual(items.map(([, href]) => href), listed.map(([, { path }]) => `/${path}`));
      assert.deepEqual(items.map(([, , here]) => Boolean(here)), listed.map(([key]) => key === current));
      for (const [, , , name, summary] of items) assert.ok(name.length > 3 && summary.length > 20, `${name}: ${summary}`);
    }
    const ids = [...html.matchAll(/\bid="([^"]+)"/g)].map(([, id]) => id);
    assert.deepEqual(ids.filter((id, at) => ids.indexOf(id) !== at), [], "ids are unique");
    for (const [, target] of html.matchAll(/aria-labelledby="([^"]+)"/g)) assert.ok(ids.includes(target), target);
    // Every page's header and phone menu lead to the download page, marked
    // as current on that page.
    const header = html.slice(html.indexOf('<header class="nav"'), html.indexOf("</header>"));
    const here = current === "download" ? ' aria-current="page"' : "";
    assert.deepEqual([...header.matchAll(/<a class="button primary compact"[^>]*>[^<]*</g)].map(([anchor]) => anchor),
      [`<a class="button primary compact" href="/download/"${here}>Download<`]);
    assert.ok(sheet.includes(`<a class="button primary compact" href="/download/"${here}>Download cagents</a>`));
  }
  for (const [, feature] of listed) assert.ok(GROUPS.includes(feature.group), `${feature.name} is in no menu group`);
});

// A flag or a hyphenated name such as a branch reads wrong split at a hyphen.
test("inline code wraps between words, never inside a hyphenated one", () => {
  assert.equal(
    keepFlagsWhole("<code>cagents device link NAME --allow-agents</code> and <code>wait</code>"),
    '<code>cagents device link NAME <span class="nowrap">--allow-agents</span></code> and <code>wait</code>',
  );
  assert.equal(keepFlagsWhole('<code class="x">git switch feat-a</code>'), '<code class="x">git switch <span class="nowrap">feat-a</span></code>');
  // Only a word too long for a phone's line may wrap inside itself.
  assert.equal(
    keepFlagsWhole("<code>${XDG_CONFIG_HOME:-$HOME/.config}/cagents/settings.toml</code>"),
    '<code><span class="nowrap long">${XDG_CONFIG_HOME:-$HOME/<wbr>.config}/<wbr>cagents/<wbr>settings.toml</span></code>',
  );
  assert.equal(keepFlagsWhole('<pre><code><span class="prompt">$</span> a --b</code></pre>'), '<pre><code><span class="prompt">$</span> a --b</code></pre>');
});

test("a framed capture is capped at its natural size, keeping the figure's own style", () => {
  const screens = fakeScreens({ one: ["dark"] });
  screens.one.width = 800;
  const width = (html) => renderPage(html, { screens }).match(/<figure[^>]*>/)[0];
  assert.equal(width('<figure class="shot pane"><!--screenshot:one--></figure>'), '<figure class="shot pane" style="--natural-width: 400px">');
  assert.equal(width('<figure class="shot" style="margin: 0"><!--screenshot:one--></figure>'), '<figure class="shot" style="margin: 0; --natural-width: 400px">');
  assert.equal(width('<figure data-class="shot"><!--screenshot:one--></figure>'), '<figure data-class="shot">');
});

test("a section's points split evenly into columns: three, four or six of them", () => {
  let checked = 0;
  for (const html of [page, ...otherPages]) {
    for (const [, list] of html.matchAll(/<section class="section"[^>]*>\s*<header class="section-head">(?:(?!<\/section>)[\s\S])*?<ul class="points">([\s\S]*?)<\/ul>/g)) {
      const count = list.match(/<li>/g).length;
      assert.ok([3, 4, 6].includes(count), `a list of ${count} points leaves a lone column: ${list.slice(0, 80)}`);
      checked += 1;
    }
  }
  assert.ok(checked >= 20, `checked only ${checked} lists`);
});

test("a feature page's breadcrumb ends at the page, as its structured data does", () => {
  for (const [name, feature] of Object.entries(features)) {
    const html = renderSitePage(pageSource(name, root), { root, screens, release: null, page: name });
    const items = [.../<nav class="breadcrumb"[\s\S]*?<\/nav>/.exec(html)[0].matchAll(/<li\b([^>]*)>([\s\S]*?)<\/li>/g)];
    const names = items.map(([, , inner]) => inner.replace(/<[^>]+>/g, "").trim());
    const current = items.at(-1);
    assert.match(current[1], /aria-current="page"/, name);
    assert.doesNotMatch(current[2], /<a\b/, `${name}: the page it is on isn't a link`);
    assert.equal(names.at(-1), feature.name, name);
    const data = JSON.parse(/<script type="application\/ld\+json">([\s\S]*?)<\/script>/.exec(html)[1]);
    const trail = (data["@graph"] ?? [data]).find((node) => node["@type"] === "BreadcrumbList");
    assert.deepEqual(trail.itemListElement.map((item) => item.name), names, name);
  }
});

test("the memory chart shows the recorded runs, and its page's claim about them holds", () => {
  const { runs } = JSON.parse(readFileSync(new URL("fixtures/app-memory-reference.json", repository), "utf8"));
  const performance = renderSitePage(pageSource("performance", root), { root, screens, release: null, page: "performance" });
  const medians = ["cagents", "t3", "orca", "vscode"].map((app) => {
    const totals = runs.filter((run) => run.app === app && run.step === "terminals").map((run) => run.pss_mib + run.swap_mib);
    assert.equal(totals.length, 3, app);
    return totals.sort((a, b) => a - b)[1];
  });
  for (const html of [page, performance]) {
    const shown = [...html.matchAll(/--share: ([\d.]+)"><th scope="row">.*?<td>([\d,]+)&nbsp;MiB/g)];
    assert.deepEqual(shown.map(([, , value]) => Number(value.replace(",", ""))), medians);
    assert.deepEqual(shown.map(([, share]) => share), medians.map((value) => (value / Math.max(...medians)).toFixed(3)));
  }
  assert.match(page, /Graphics memory is extra: 160&nbsp;MiB for cagents, 103–177 for the others\./);
  assert.match(performance.replace(/\s+/g, " "), /three to five times the memory/);
  const [ours, ...others] = medians;
  assert.deepEqual([Math.round(Math.min(...others) / ours), Math.round(Math.max(...others) / ours)], [3, 5]);
});
