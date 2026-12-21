import assert from "node:assert/strict";
import { test } from "node:test";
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
