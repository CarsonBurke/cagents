import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import test from "node:test";
import { DOCS_PATH, docPages, guideFiles, renderDocPage, renderDocs, UNPUBLISHED_DOCS } from "../lib/docs.js";
import { TASKS } from "../lib/docs-tasks.js";
import { SITE } from "../lib/downloads.js";
import { renderSitePage } from "../lib/page.js";
import { pages, pageSource, renderSitemap } from "../lib/pages.js";
import { fetchReleasedGuides } from "../lib/released-guides.js";
import { loadCurated, releaseNotes } from "../lib/releases.js";
import { loadScreens } from "../lib/screens.js";

const root = new URL("../", import.meta.url);
const guidesDir = new URL("../docs/", root);
const guide = (file) => readFileSync(new URL(file, guidesDir), "utf8");
const { pages: docs, moved } = renderDocs(root);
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
  const sections = [...guide("user-guide.md").matchAll(/^## (.+)$/gm)].map(([, name]) => name.replaceAll("`", ""));
  const shown = Object.values(docPages).filter(({ file }) => file === "user-guide.md").flatMap(({ sections: picked }) => picked);
  assert.deepEqual([...shown].sort(), [...sections].sort());
});

test("a page of one section is that section, its headings moved up a level", () => {
  const { html } = docs.chat;
  assert.doesNotMatch(html, /<h2 id="native-agent-chat">/);
  assert.match(docs["source-control"].html, /<h2 id="stage-commit-and-push">/);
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
  assert.match(docs["work-board"].html, /<h2 id="worktrees-1">/);
});

test("links between guides lead to the page that now shows the section", () => {
  const all = Object.values(docs).map(({ html }) => html).join("");
  assert.ok(all.includes('href="/docs/accounts/#antigravitys-sign-in"'));
  assert.ok(all.includes('href="/docs/work-board/"'), "a page's own section is the top of it");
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
    assert.equal(title, `${page.search.title} · cagents docs`);
    assert.ok(!titles.has(title), title);
    titles.add(title);
    assert.ok(html.includes(`<link rel="canonical" href="${SITE}${DOCS_PATH}${slug}/"`));
    const graph = JSON.parse(html.match(/<script type="application\/ld\+json">([^<]+)<\/script>/)[1])["@graph"];
    const article = graph.find((node) => node["@type"] === "TechArticle");
    assert.equal(article.headline, page.title);
    assert.deepEqual(graph.find((node) => node["@type"] === "BreadcrumbList").itemListElement.map(({ name }) => name), ["cagents", "Docs", page.title]);
    assert.ok(html.includes(`<article class="docs-article" data-guide="${page.file}">`));
    assert.match(html, /<a href="\/docs\/" aria-current="true">Docs<\/a>/, "the header marks Docs");
    assert.ok(html.includes(`<a href="/${page.path}" aria-current="page">`), "the sidebar marks the page");
    assert.ok(html.includes(`href="https://github.com/CarsonBurke/cagents/edit/main/docs/${page.file}"`));
    assert.ok(renderSitemap().includes(`<loc>${SITE}${page.path}</loc>`));
  }
  assert.ok(renderSitemap().includes(`<loc>${SITE}${DOCS_PATH}</loc>`));
});

test("the docs' front page starts with the tasks, then lists every page", () => {
  const html = site.docs;
  for (const { path, title } of Object.values(docPages)) assert.ok(html.includes(`<a class="docs-card" href="/${path}"><span class="docs-card-title">${title.replace("'", "&#39;")}`), title);
  const tasks = html.match(/<section class="docs-tasks"[\s\S]*?<\/section>/)[0];
  assert.equal([...tasks.matchAll(/<li><a href="\/docs\//g)].length, TASKS.flatMap((group) => group.tasks).length);
  assert.ok(html.includes('<a class="docs-start" href="/docs/getting-started/">'));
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
  const { html } = renderDocs(root, read).pages.notifications;
  assert.match(html, /<aside class="alert alert-warning"><p class="alert-title">Warning<\/p>\s*<p>Previews may show on a <strong>locked<\/strong> screen.\nTurn them off there.<\/p>\s*<\/aside>/);
});

test("a section that moved to another page is found from its old address", () => {
  const sections = moved["user-guide.md"];
  assert.equal(sections["resume-a-saved-chat"], "/docs/resume/");
  assert.equal(sections["resume-a-saved-conversation"], "/docs/resume/", "a renamed section keeps its old links");
  assert.equal(sections["navigation"], "/docs/shortcuts/");
  assert.equal(sections.candidates, "/docs/work-board/#candidates");
  assert.ok(!moved["devices.md"], "a guide on one page has nowhere else to look");
  for (const href of Object.values(sections)) {
    const [path, id] = href.split("#");
    const page = site[`doc-${path.split("/")[2]}`];
    assert.ok(page && (!id || ids(page).has(id)), href);
  }
});

// Each guide as the latest release has it, `edit` applied to one of them.
const released = (file, edit) => ({
  version: "9.9.9", tag: "v9.9.9",
  guides: Object.fromEntries(guideFiles.map((name) => [name, name === file ? edit(guide(name)) : guide(name)])),
});
const notes = (html) => [...html.matchAll(/<p class="docs-since">([\s\S]*?)<\/p>/g)].map(([, note]) => note);

test("a page the release also has says which release it's for, and marks nothing", () => {
  const { pages: all } = renderDocs(root, undefined, released());
  assert.deepEqual(Object.values(all).flatMap(({ html }) => notes(html)), []);
  const html = renderSitePage(pageSource("doc-devices", root), { root, releasedGuides: released(), page: "doc-devices" });
  assert.match(html, /<p class="docs-version">For cagents 9\.9\.9, the latest release\. <a href="\/docs\/installation\/#updating">/);
  assert.match(site["doc-devices"], /<p class="docs-version">This page follows the newest code/, "a build that can't read the release says so");
});

test("a section that changed after the release is marked, with the release's own text a link away", () => {
  const { pages: all } = renderDocs(root, undefined, released("devices.md", (text) => text.replace("## Agents on a device\n", "## Agents on a device\n\nThis said something else.\n").replace(/(## Updating a device\n\n)[^\n]+/, "$1Older words")));
  const { html, release } = all.devices;
  assert.equal(release.newer, "parts");
  assert.deepEqual(notes(html), ['Updated since 9.9.9. If your copy looks different, <a href="https://github.com/CarsonBurke/cagents/blob/v9.9.9/docs/devices.md#updating-a-device">read this part as of 9.9.9</a>.'],
    "text the release has and main doesn't is not new here");
  assert.ok(html.indexOf('id="updating-a-device"') < html.indexOf("docs-since"));
  assert.equal(all.accounts.release.newer, null);
});

test("a section or guide written after the release says so, and one that only moved doesn't", () => {
  const cut = (text) => text.replace(/### Dictation\n[\s\S]*?(?=\n## )|## Dictation\n[\s\S]*?(?=\n## )/, "");
  assert.deepEqual(notes(renderDocs(root, undefined, released("user-guide.md", cut)).pages.chat.html), ["Written since 9.9.9. If your copy doesn't have this, it comes with the next release."]);
  const reordered = (text) => text.replace(/(## Editor\n[\s\S]*?)(## Browser panes\n[\s\S]*?)(?=\n## )/, "$2\n\n$1");
  assert.deepEqual(notes(renderDocs(root, undefined, released("user-guide.md", reordered)).pages.editor.html), []);
  // A page's opening that was rewritten was there before, in other words.
  const opened = (text) => text.replace(/(\n## Worktrees\n\n)[\s\S]*?(?=\n### )/, "$1Older words.\n");
  assert.match(notes(renderDocs(root, undefined, released("user-guide.md", opened)).pages.worktrees.html)[0], /^Updated since 9\.9\.9.*docs\/user-guide\.md#worktrees">/);
  // As 0.2.19 has it: the heading with nothing under it, and a later one with
  // the same words over the text.
  const twice = (text) => text.replace(/(\n## Worktrees\n\n)[\s\S]*?(?=\n### )/, "$1### First\n\nOther words.\n\n### Worktrees\n\nOlder words.\n");
  assert.match(notes(renderDocs(root, undefined, released("user-guide.md", twice)).pages.worktrees.html)[0], /^Updated since 9\.9\.9.*docs\/user-guide\.md#worktrees-1">/);
  const bare = (text) => text.replace(/(\n## Worktrees\n\n)[\s\S]*?(?=\n### )/, "$1").replace("\n### Worktrees\n", "\n### The worktree list\n");
  assert.match(notes(renderDocs(root, undefined, released("user-guide.md", bare)).pages.worktrees.html)[0], /^Updated since 9\.9\.9.*docs\/user-guide\.md#worktrees">/, "a heading alone was still there");
  const elsewhere = (text) => bare(text).replace("\n### The worktree list\n", `\n### The worktree list\n\n${text.match(/\n## Worktrees\n\n([\s\S]*?)\n\n/)[1]}\n`);
  assert.match(notes(renderDocs(root, undefined, released("user-guide.md", elsewhere)).pages.worktrees.html)[0], /docs\/user-guide\.md#the-worktree-list">/, "text under another heading is worth more than a heading alone");
  assert.match(notes(renderDocs(root, undefined, released("notifications.md", (text) => text.replace(/^(# .+\n\n)[\s\S]*?(?=\n## )/, "$1Older words.\n"))).pages.notifications.html)[0], /^Updated since 9\.9\.9.*docs\/notifications\.md#notifications">/);
  // A new heading over text the release had under another one leads to that one.
  const renamed = (text) => text.replace("## Updating a device\n\n", "## Keeping a device current\n\nOlder words.\n\n");
  const split = renderDocs(root, (name) => (name === "devices.md" ? guide(name).replace("## Updating a device\n\n", "## Updating a device\n\nNewer words.\n\n") : guide(name)), released("devices.md", renamed)).pages.devices.html;
  assert.match(notes(split)[0], /docs\/devices\.md#keeping-a-device-current">/);
  const page = renderDocs(root, undefined, released("getting-started.md", () => null)).pages["getting-started"];
  assert.deepEqual(notes(page.html), [], "the line under the title covers the whole page");
  assert.match(renderDocPage(page), /<p class="docs-version">Written since cagents 9\.9\.9, the latest release\. If your copy doesn't have something here, it comes with the next one\.<\/p>/);
});

test("the release's guides are read from its tag, and a failure leaves the build without them", async () => {
  const asked = [];
  const answer = (status) => async (url) => {
    asked.push(url);
    return url.endsWith("/getting-started.md") ? new Response("", { status: 404 }) : new Response("# Guide\n", { status });
  };
  const read = await fetchReleasedGuides({ tag_name: "v1.2.3" }, { fetch: answer(200) });
  assert.equal(read.version, "1.2.3");
  assert.equal(read.guides["getting-started.md"], null, "the release doesn't have that guide");
  assert.equal(read.guides["devices.md"], "# Guide\n");
  assert.ok(asked.every((url) => url.startsWith("https://raw.githubusercontent.com/CarsonBurke/cagents/v1.2.3/docs/")));
  const warnings = [];
  assert.equal(await fetchReleasedGuides({ tag_name: "v1.2.3" }, { fetch: answer(500), log: (message) => warnings.push(message) }), null);
  assert.match(warnings[0], /GitHub answered 500/);
  const reply = (body, status = 200) => fetchReleasedGuides({ tag_name: "v1.2.3" }, { fetch: async () => new Response(body, { status }), log: (message) => warnings.push(message) });
  assert.equal(await reply(""), null, "an empty answer isn't a guide");
  assert.match(warnings[1], /must start with its # title/);
  assert.equal(await reply("", 404), null, "a tag GitHub doesn't serve yet isn't a release without guides");
  assert.match(warnings[2], /doesn't have its user guide/);
  assert.equal(await fetchReleasedGuides(null, { fetch: () => assert.fail("nothing to read") }), null);
});

test("in a table a short shortcut stays whole, and a long one breaks between its keys", () => {
  const { html } = renderDocs(root).pages.shortcuts;
  assert.match(html, /<code class="chord">Ctrl\+Shift\+O<\/code>/);
  assert.match(html, /<code class="chord">Cmd\+<wbr>Option\+<wbr>Left<\/code>/);
});
