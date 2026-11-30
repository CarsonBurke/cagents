import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "vite";
import { SITE } from "../lib/downloads.js";
import { escapeHtml } from "../lib/html.js";
import { PLATFORMS, RELEASE_API } from "../lib/release.js";
import { RELEASES_API } from "../lib/releases.js";
import { features, renderFeature } from "../lib/features.js";
import { DIGESTS, previewCard } from "../lib/og.js";
import { pages } from "../lib/pages.js";
import { loadScreens } from "../lib/screens.js";
import { renderHomeSeo } from "../lib/seo.js";

const root = fileURLToPath(new URL("../", import.meta.url));
const release = {
  tag_name: "v1.2.3",
  assets: [{ name: "cagents-1.2.3-x86_64-unknown-linux-gnu.tar.gz", state: "uploaded" }],
};

function structuredData(html) {
  const json = html.match(/<script type="application\/ld\+json">([^<]+)<\/script>/)?.[1];
  return JSON.parse(json);
}

// The one node of a type in a page's structured data.
function node(schema, type) {
  const nodes = schema["@graph"].filter((entry) => entry["@type"] === type);
  assert.equal(nodes.length, 1, `one ${type}`);
  return nodes[0];
}

function pngSize(image) {
  assert.equal(image.subarray(12, 16).toString(), "IHDR");
  return [image.readUInt32BE(16), image.readUInt32BE(20)];
}

test("the built home page has a canonical preview and structured data matching its visible FAQ", async (t) => {
  const outDir = await mkdtemp(join(tmpdir(), "cagents-site-seo-"));
  t.after(() => rm(outDir, { recursive: true, force: true }));
  const offline = process.env.CAGENTS_SITE_OFFLINE;
  delete process.env.CAGENTS_SITE_OFFLINE;
  if (offline !== undefined) t.after(() => { process.env.CAGENTS_SITE_OFFLINE = offline; });
  // The release notes read GitHub's list once; the downloads, the latest release.
  const published = [
    { tag_name: "v0.2.6", published_at: "2026-11-29T19:03:04Z", draft: false, prerelease: false },
    { tag_name: "v0.3.0", published_at: "2026-12-04T10:00:00Z", draft: false, prerelease: false },
    { tag_name: "v0.3.1", published_at: "2026-12-05T10:00:00Z", draft: true, prerelease: false },
  ];
  const request = t.mock.method(globalThis, "fetch", async (url) => {
    if (url === RELEASES_API) return new Response(JSON.stringify(published));
    assert.equal(url, RELEASE_API);
    return new Response(JSON.stringify(release));
  });

  await build({ root, logLevel: "silent", build: { outDir, emptyOutDir: true } });
  assert.deepEqual(request.mock.calls.map(({ arguments: [url] }) => url).sort(), [RELEASES_API, RELEASE_API].sort());

  const html = await readFile(join(outDir, "index.html"), "utf8");
  assert.equal([...html.matchAll(/<title>[^<]+<\/title>/g)].length, 1);
  assert.match(html, /<meta name="description" content="[^"]+"/);
  assert.ok(html.includes(`<link rel="canonical" href="${SITE}"`));
  assert.ok(html.includes(`<meta property="og:url" content="${SITE}"`));
  for (const attribute of ['property="og:image"', 'name="twitter:image"']) {
    assert.ok(html.includes(`<meta ${attribute} content="${SITE}og-image.png"`));
  }
  assert.deepEqual(pngSize(await readFile(join(outDir, "og-image.png"))), [1200, 630]);
  for (const [dimension, size] of [["width", 1200], ["height", 630]]) {
    assert.ok(html.includes(`<meta property="og:image:${dimension}" content="${size}"`));
  }
  const alt = html.match(/<meta property="og:image:alt" content="([^"]+)"/)?.[1];
  assert.ok(alt);
  assert.ok(html.includes(`<meta name="twitter:image:alt" content="${alt}"`));
  assert.doesNotMatch(html, /<!--(?:page-metadata|faq-answers)-->/);

  const schema = structuredData(html);
  assert.equal(schema["@context"], "https://schema.org");
  const app = node(schema, "SoftwareApplication");
  const faq = node(schema, "FAQPage");
  const website = node(schema, "WebSite");
  assert.equal(website.url, SITE);
  assert.equal(node(schema, "WebPage").mainEntity["@id"], app["@id"]);
  assert.deepEqual(app.featureList, Object.values(features).map(({ summary }) => summary));
  assert.equal(app.name, "cagents");
  assert.deepEqual(app.operatingSystem, ["Linux", "macOS"]);
  assert.equal(app.applicationCategory, "DeveloperApplication");
  assert.equal(app.offers.price, 0);
  assert.equal(app.softwareVersion, "1.2.3");
  assert.equal(app.downloadUrl, "https://github.com/CarsonBurke/cagents/releases/download/v1.2.3/cagents-1.2.3-x86_64-unknown-linux-gnu.tar.gz");

  assert.equal(faq["@type"], "FAQPage");
  assert.equal(faq.mainEntity.length, 8);
  const section = html.match(/<section[^>]+id="faq"[\s\S]*?<\/section>/)?.[0];
  assert.ok(section);
  const visible = [...section.matchAll(/<details><summary>([^<]+)<\/summary><p>([^<]+)<\/p><\/details>/g)].map(([, ...entry]) => entry);
  assert.deepEqual(visible, faq.mainEntity.map((entry) => {
    assert.equal(entry["@type"], "Question");
    assert.equal(entry.acceptedAnswer["@type"], "Answer");
    return [escapeHtml(entry.name), escapeHtml(entry.acceptedAnswer.text)];
  }));
  assert.match(visible.at(-1)[1], /build it from source/);

  const robots = await readFile(join(outDir, "robots.txt"), "utf8");
  const sitemap = await readFile(join(outDir, "sitemap.xml"), "utf8");
  assert.ok(robots.includes(`Sitemap: ${SITE}sitemap.xml`));
  const paths = Object.values(features).map(({ path }) => path);
  assert.deepEqual([...sitemap.matchAll(/<loc>([^<]+)<\/loc>/g)].map(([, url]) => url),
    Object.values(pages).filter(({ indexed }) => indexed !== false).map(({ path }) => new URL(path, SITE).href));
  assert.ok(sitemap.includes(`<loc>${SITE}releases/</loc>`));

  // The release notes page and its feed, from releases.json and GitHub's list:
  // the published, uncurated v0.3.0 joins the curated v0.2.6; the draft stays out.
  const notes = await readFile(join(outDir, "releases", "index.html"), "utf8");
  assert.ok(notes.includes(`<link rel="canonical" href="${SITE}releases/"`));
  assert.ok(notes.includes(`<link rel="alternate" type="application/atom+xml" title="cagents releases" href="${SITE}releases.xml"`));
  assert.deepEqual([...notes.matchAll(/<article class="release[^"]*" id="([^"]+)"/g)].map(([, tag]) => tag).slice(0, 2), ["v0.3.0", "v0.2.6"]);
  assert.doesNotMatch(notes, /v0\.3\.1/);
  assert.ok(notes.includes('<a class="brand" href="/"'), "the release notes page links home");
  assert.ok(notes.includes('href="/releases.xml"'), "the feed link works from the page's own address");
  const feed = await readFile(join(outDir, "releases.xml"), "utf8");
  assert.match(feed, /^<\?xml version="1\.0" encoding="utf-8"\?>\n<feed xmlns="http:\/\/www\.w3\.org\/2005\/Atom">/);
  assert.deepEqual([...feed.matchAll(/<title>cagents (v[^<]+)<\/title>/g)].map(([, tag]) => tag).slice(0, 2), ["v0.3.0", "v0.2.6"]);
  assert.match(feed, /<updated>2026-12-04T10:00:00Z<\/updated>\n  <author>/, "the feed is as new as its newest release");
  const titles = new Set([html.match(/<title>([^<]+)<\/title>/)[1]]);
  const descriptions = new Set([html.match(/<meta name="description" content="([^"]+)"/)[1]]);
  for (const path of paths) {
    const feature = await readFile(join(outDir, path, "index.html"), "utf8");
    titles.add(feature.match(/<title>([^<]+)<\/title>/)[1]);
    descriptions.add(feature.match(/<meta name="description" content="([^"]+)"/)[1]);
    const canonical = new URL(path, SITE).href;
    assert.ok(feature.includes(`<link rel="canonical" href="${canonical}"`));
    assert.ok(feature.includes(`<meta property="og:url" content="${canonical}"`));
    const key = Object.keys(features).find((name) => features[name].path === path);
    for (const attribute of ['property="og:image"', 'name="twitter:image"']) {
      assert.ok(feature.includes(`<meta ${attribute} content="${SITE}og/${key}.png"`));
    }
    assert.deepEqual(pngSize(await readFile(join(outDir, "og", `${key}.png`))), [1200, 630]);
    const graph = structuredData(feature);
    assert.equal(node(graph, "WebPage").url, canonical);
    assert.equal(node(graph, "WebPage").about["@id"], app["@id"]);
    assert.equal(node(graph, "WebPage").isPartOf["@id"], website["@id"]);
    assert.deepEqual(node(graph, "BreadcrumbList").itemListElement.map(({ name, item }) => [name, item]),
      [["cagents", SITE], [features[key].name, canonical]]);
    const headings = [...feature.matchAll(/<h([1-6])\b/g)].map(([, level]) => Number(level));
    assert.deepEqual(headings, [1, 2]);
    assert.match(feature, /<img src="\/assets\/[^\"]+\.webp" width="\d+" height="\d+" alt="[^\"]+"/);
    const main = feature.slice(feature.indexOf("<main"), feature.indexOf("</main>"));
    assert.equal([...main.matchAll(/class="button primary[^\"]*"/g)].length, 1);
    assert.ok(feature.includes('href="/#downloads"'));
    assert.ok(feature.includes('href="/"'));
    if (path === "ceditor/") {
      assert.match(feature, /href="https:\/\/github\.com\/CarsonBurke\/cagents\/blob\/main\/docs\/installation\.md#install-standalone-ceditor-on-linux">Install standalone <span class="arrow-tail">Ceditor/);
    }
    assert.ok(html.includes(`href="/${path}"`));
    for (const other of paths.filter((value) => value !== path)) {
      assert.ok(feature.includes(`href="/${other}"`));
    }
  }
  assert.equal(titles.size, paths.length + 1);
  assert.equal(descriptions.size, paths.length + 1);

  // GitHub Pages serves the not-found page at any depth, so it links only by
  // absolute address, and search engines leave it out.
  const missing = await readFile(join(outDir, "404.html"), "utf8");
  assert.match(missing, /<meta name="robots" content="noindex" \/>/);
  assert.doesNotMatch(missing, /rel="canonical"|<!--[\w:-]+-->/);
  assert.doesNotMatch(sitemap, /404/);
  const urls = [...missing.matchAll(/\b(?:href|src)="([^"]+)"/g)].map(([, url]) => url);
  assert.ok(urls.length > 10);
  for (const url of urls) assert.match(url, /^(?:\/(?!\/)|#|https:\/\/)/, url);
  for (const path of paths) assert.ok(missing.includes(`<a class="menu-item" href="/${path}"`), path);
  const ids = [...missing.matchAll(/\bid="([^"]+)"/g)].map(([, id]) => id);
  assert.deepEqual(ids.filter((id, at) => ids.indexOf(id) !== at), [], "ids are unique");
});

test("each feature page's preview image was drawn from its current name, summary and screenshot", () => {
  const digests = JSON.parse(readFileSync(new URL(`../${DIGESTS}`, import.meta.url), "utf8"));
  assert.deepEqual(Object.keys(digests), Object.keys(features));
  for (const key of Object.keys(features)) {
    assert.equal(digests[key], previewCard(new URL("../", import.meta.url), key).digest,
      `public/og/${key}.png is out of date: run npm run og-images`);
  }
});

test("structured data advertises only verified downloads and reflects Android availability", () => {
  const template = "<!--page-metadata--><!--faq-answers-->";
  const offline = node(structuredData(renderHomeSeo(template, null)), "SoftwareApplication");
  assert.equal(offline.softwareVersion, undefined);
  assert.equal(offline.downloadUrl, undefined);

  const schema = structuredData(renderHomeSeo(template, {
    ...release,
    assets: Object.values(PLATFORMS).map(({ asset }) => ({ name: asset, state: "uploaded" })),
  }));
  const [app, faq] = [node(schema, "SoftwareApplication"), node(schema, "FAQPage")];
  assert.equal(app.downloadUrl, `https://github.com/CarsonBurke/cagents/releases/download/v1.2.3/${PLATFORMS.linux.asset}`);
  assert.match(faq.mainEntity.at(-1).acceptedAnswer.text, /Download the APK/);
});

test("the platform and update answers name only the installers the release carries", () => {
  const template = "<!--page-metadata--><!--faq-answers-->";
  const questions = (names) => node(structuredData(renderHomeSeo(template, names && {
    ...release,
    assets: names.map((name) => ({ name, state: "uploaded" })),
  })), "FAQPage").mainEntity;
  const answer = (names) => questions(names)[3].acceptedAnswer.text;

  assert.doesNotMatch(answer([]), /Download/);
  const updates = (names) => questions(names)[4].acceptedAnswer.text;
  assert.doesNotMatch(updates([]), /AppImage/);
  assert.match(updates([PLATFORMS.linux.asset]), /installations from the AppImage or the verified installer/);
  assert.match(answer([PLATFORMS.linux.asset]), /Download the AppImage for Linux from this page\./);
  assert.match(
    answer([PLATFORMS.linux.asset, PLATFORMS.mac.asset]),
    /Download the AppImage for Linux or the disk image for macOS from this page\./,
  );
  const nothing = questions(null);
  assert.match(nothing.at(-1).acceptedAnswer.text, /isn't released yet/);
});

test("a feature page shows each listed screenshot in order, loading the first eagerly", (t) => {
  const screens = loadScreens(new URL("../", import.meta.url));
  const template = "<!--page-metadata--><main><!--feature-screenshots--><!--related-features--></main>";
  const { screenshots, captions } = features.chat;
  t.after(() => Object.assign(features.chat, { screenshots, captions }));
  features.chat.screenshots = ["agents", "editor"];
  features.chat.captions = { agents: "The chat" };
  const html = renderFeature(template, "chat", screens);
  const images = [...html.matchAll(/<div class="shot pane">[\s\S]*?<img src="\/src\/screens\/([a-z-]+)-dark\.webp"[^>]*(fetchpriority="high"|loading="lazy")/g)]
    .map(([, name, loading]) => [name, loading]);
  assert.deepEqual(images, [["agents", 'fetchpriority="high"'], ["editor", 'loading="lazy"']]);
  assert.match(html, /<div class="feature-shots"><figure class="feature-shot"><div class="shot pane">/);
  assert.match(html, /<\/div><figcaption>The chat<\/figcaption><\/figure>/);
  features.chat.screenshots = ["accounts"];
  assert.match(renderFeature(template, "chat", screens), /<div class="shot pane portrait">/);
});
