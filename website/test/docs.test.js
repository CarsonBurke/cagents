import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import test from "node:test";
import { DOCS_PATH, docPages, renderDocs, UNPUBLISHED_DOCS } from "../lib/docs.js";
import { SITE } from "../lib/downloads.js";
import { renderSitePage } from "../lib/page.js";
import { pages, pageSource, renderSitemap } from "../lib/pages.js";
import { loadCurated, releaseNotes } from "../lib/releases.js";
import { loadScreens } from "../lib/screens.js";

const root = new URL("../", import.meta.url);
const guidesDir = new URL("../docs/", root);
const guide = (file) => readFileSync(new URL(file, guidesDir), "utf8");
const docs = renderDocs(root);
const render = (name) => renderSitePage(pageSource(name, root), { root, screens: loadScreens(root), release: null, releases: releaseNotes(loadCurated(root), null), page: name });
const site = Object.fromEntries(Object.keys(pages).map((name) => [name, render(name)]));

const ids = (html) => new Set([...html.matchAll(/\bid="([^"]+)"/g)].map(([, id]) => id));

test("every guide in docs/ is published or deliberately left on GitHub", () => {
  const published = new Set(Object.values(docPages).map(({ file }) => file));
  for (const file of readdirSync(guidesDir).filter((name) => name.endsWith(".md"))) {
    assert.ok(published.has(file) !== UNPUBLISHED_DOCS.includes(file), `${file} must be on a docs page or in UNPUBLISHED_DOCS, not both or neither`);
  }
});

test("the split user guide shows every section exactly once", () => {
  const sections = [...guide("user-guide.md").matchAll(/^## (.+)$/gm)].map(([, name]) => name);
  const shown = Object.values(docPages).filter(({ file }) => file === "user-guide.md").flatMap(({ sections: picked }) => picked);
  assert.deepEqual([...shown].sort(), [...sections].sort());
});

test("a page of one section is that section, its headings moved up a level", () => {
  const { html } = docs.chat;
  assert.doesNotMatch(html, /<h2 id="native-agent-chat">/);
  assert.match(html, /<h2 id="resume-a-saved-conversation">/);
  assert.doesNotMatch(html, /<h1/, "the template draws the page's one title");
});

test("a guide's hand-written contents list gives way to the page's own", () => {
  const { html, toc } = docs.installation;
  assert.doesNotMatch(html.slice(0, 400), /<ul>\s*<li><a href="#requirements">/);
  assert.equal(toc[0].id, "requirements");
  assert.ok(toc.some(({ level, id }) => level === 3 && id === "in-app-updates"));
  assert.match(site["doc-installation"], /<nav class="docs-toc" aria-labelledby="toc-title">[\s\S]*?<a href="#requirements">Requirements<\/a>/);
});

test("headings keep GitHub's ids, so old links find their sections", () => {
  assert.match(docs.configuration.html, /<h2 id="migrating-from-settingsjson">/);
  assert.match(docs.accounts.html, /<h2 id="antigravitys-sign-in">/);
  assert.match(docs.editor.html, /<h2 id="standalone-editor-ceditor">/);
});

test("links between guides lead to the page that now shows the section", () => {
  const all = Object.values(docs).map(({ html }) => html).join("");
  assert.ok(all.includes('href="/docs/accounts/#antigravitys-sign-in"'));
  assert.ok(all.includes('href="/docs/worktrees/#work-board"') || all.includes('href="#work-board"'));
  // A guide the site leaves on GitHub is linked there.
  assert.ok(all.includes('href="https://github.com/CarsonBurke/cagents/blob/main/docs/releasing.md#signing"'));
  assert.doesNotMatch(all, /href="[^"#:]*\.md\b/, "no link is left pointing at a Markdown file");
});

test("a link to a missing heading fails the build", () => {
  const read = (file) => {
    const text = guide(file);
    return file === "notifications.md" ? `${text}\n\nSee [nowhere](user-guide.md#no-such-section) and [here](#nor-this).\n` : text;
  };
  assert.throws(() => renderDocs(root, read), (error) =>
    /user-guide\.md#no-such-section names no heading/.test(error.message) && /#nor-this names no heading/.test(error.message));
});

test("every link to the docs, on every page of the site, finds its page and section", () => {
  const anchors = Object.fromEntries(Object.entries(pages).map(([name, { path }]) => [`/${path}`, ids(site[name])]));
  for (const [name, html] of Object.entries(site)) {
    const path = `/${pages[name].path ?? ""}`;
    for (const [, href] of html.matchAll(/href="((?:\/docs\/|#)[^"]*)"/g)) {
      const [target, id] = href.startsWith("#") ? [path, href.slice(1)] : href.split("#");
      assert.ok(anchors[target], `${name}: ${href} is no page`);
      if (id) assert.ok(anchors[target].has(id), `${name}: ${href} names no section`);
    }
  }
});

test("each docs page has its own title, description, canonical address and structured data", () => {
  const titles = new Set();
  for (const [slug, page] of Object.entries(docPages)) {
    const html = site[`doc-${slug}`];
    const title = html.match(/<title>([^<]+)<\/title>/)[1];
    assert.equal(title, `${page.title} · cagents docs`);
    assert.ok(!titles.has(title), title);
    titles.add(title);
    const description = html.match(/<meta name="description" content="([^"]+)"/)[1];
    assert.ok(description.length >= 50 && description.length <= 160, `${slug}: ${description.length}-character description`);
    assert.ok(html.includes(`<link rel="canonical" href="${SITE}${DOCS_PATH}${slug}/"`));
    const graph = JSON.parse(html.match(/<script type="application\/ld\+json">([^<]+)<\/script>/)[1])["@graph"];
    const article = graph.find((node) => node["@type"] === "TechArticle");
    assert.equal(article.headline, page.title);
    assert.deepEqual(graph.find((node) => node["@type"] === "BreadcrumbList").itemListElement.map(({ name }) => name), ["cagents", "Docs", page.title]);
    assert.match(html, /<article class="docs-article" data-pagefind-body>/, "search indexes the article");
    assert.match(html, /<a href="\/docs\/" aria-current="true">Docs<\/a>/, "the header marks Docs");
    assert.ok(html.includes(`<a href="/${page.path}" aria-current="page">`), "the sidebar marks the page");
    assert.ok(html.includes(`href="https://github.com/CarsonBurke/cagents/edit/main/docs/${page.file}"`));
    assert.ok(renderSitemap().includes(`<loc>${SITE}${page.path}</loc>`));
  }
  assert.ok(renderSitemap().includes(`<loc>${SITE}${DOCS_PATH}</loc>`));
});

test("the docs' front page lists every page, and only article text is indexed for search", () => {
  const html = site.docs;
  for (const { path, title } of Object.values(docPages)) assert.ok(html.includes(`<a class="docs-card" href="/${path}"><span class="docs-card-title">${title.replace("'", "&#39;")}`), title);
  assert.doesNotMatch(html, /data-pagefind-body/);
});

test("code is highlighted by class from the page's palette, with no inline styles", () => {
  const html = docs.configuration.html;
  assert.match(html, /<pre tabindex="0" role="region" aria-label="settings"><code>[^<]*<span class="t-/);
  assert.doesNotMatch(Object.values(docs).map(({ html: page }) => page).join(""), /style="/);
});

test("GitHub's alerts become named panels", () => {
  const read = (file) => (file === "notifications.md"
    ? guide(file).replace(/\n## /, "\n> [!WARNING]\n> Previews may show on a **locked** screen.\n> Turn them off there.\n\n## ")
    : guide(file));
  const { html } = renderDocs(root, read).notifications;
  assert.match(html, /<aside class="alert alert-warning"><p class="alert-title">Warning<\/p>\s*<p>Previews may show on a <strong>locked<\/strong> screen.\nTurn them off there.<\/p>\s*<\/aside>/);
});
