import assert from "node:assert/strict";
import { test } from "node:test";
import { loadCurated, releaseNotes } from "../lib/releases.js";
import { PLATFORMS } from "../lib/release.js";
import { loadScreens } from "../lib/screens.js";
import { pages, pageSource } from "../lib/pages.js";
import { renderSitePage } from "../lib/page.js";
import { changedUrls, INDEXNOW_KEY, indexedContent, submission } from "../lib/indexnow.js";

const page = ({ title = "A", nav = "", body = "text" } = {}) =>
  `<title>${title}</title><meta name="description" content="d"><nav>${nav}</nav><main>${body}</main>`;
const sitemap = (...urls) => urls.map((url) => `<url><loc>${url}</loc></url>`).join("");

test("only a page's own content counts as a change", () => {
  const image = (hash) => page({ body: `<img src="/assets/review-dark-${hash}.webp">` });
  assert.equal(indexedContent(image("Ab_d-f12")), indexedContent(image("Zz345678")));
  assert.equal(indexedContent(page({ nav: "one" })), indexedContent(page({ nav: "two" })));
  assert.notEqual(indexedContent(page()), indexedContent(page({ body: "new text" })));
  assert.notEqual(indexedContent(page()), indexedContent(page({ title: "B" })));
  assert.notEqual(indexedContent(page()), indexedContent(page().replace('content="d"', 'content="e"')));
});

const root = new URL("../", import.meta.url);
const screens = loadScreens(root);
const releases = releaseNotes(loadCurated(root), null);
const render = (name, release) => renderSitePage(pageSource(name, root), { root, screens, release, releases, page: name });
const indexed = Object.keys(pages).filter((name) => pages[name].indexed !== false);

test("a release changes the pages about it, not every page with an install button", () => {
  const release = (tag) => ({ tag_name: tag, assets: Object.values(PLATFORMS).map(({ asset }) => ({ name: asset, state: "uploaded" })) });
  const changed = (before, after) => indexed.filter((name) =>
    indexedContent(render(name, before)) !== indexedContent(render(name, after)));
  assert.match(render("chat", release("v1.2.3")), /releases\/download\/v1\.2\.3\//);
  // The Android page says whether the latest release includes the app.
  assert.deepEqual(changed(release("v1.2.3"), release("v1.2.4")), ["download", "mobile"]);
  // Without a readable release, the home page words its downloads differently too.
  assert.deepEqual(changed(release("v1.2.3"), null), ["home", "download", "mobile"]);
});

test("renaming a guide in the docs menu doesn't change the other guides", () => {
  const guide = indexed.filter((name) => pages[name].doc)[0];
  const html = render(guide, null);
  const renamed = html.replace(/(<nav class="docs-nav"[\s\S]*?<a [^>]*>)[^<]*/, "$1Renamed");
  assert.notEqual(renamed, html);
  assert.equal(indexedContent(renamed), indexedContent(html));
});

test("every page keeps its own content in the comparison", () => {
  for (const name of indexed) assert.match(indexedContent(render(name, null)), /<h1[\s\S]*<\/main>/, name);
});

test("new, changed and removed pages are announced, unchanged ones are not", async () => {
  const built = { same: page(), edited: page({ body: "after" }), added: page() };
  const live = { same: page({ nav: "old" }), edited: page({ body: "before" }) };
  assert.deepEqual(await changedUrls({
    sitemap: sitemap("same", "edited", "added"),
    liveSitemap: sitemap("same", "edited", "removed"),
    built: async (url) => built[url],
    live: async (url) => live[url] ?? null,
  }), ["edited", "added", "removed"]);
});

test("the submission names the key the site serves", () => {
  assert.match(INDEXNOW_KEY, /^[a-zA-Z0-9-]{8,128}$/);
  assert.equal(submission([]).keyLocation, `https://${submission([]).host}/${INDEXNOW_KEY}.txt`);
});
