import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "vite";
import { guideFiles } from "../lib/docs.js";
import { SITE } from "../lib/downloads.js";
import { escapeHtml, plainText } from "../lib/html.js";
import { PLATFORMS, RELEASE_API } from "../lib/release.js";
import { loadCurated, releaseNotes, RELEASES_API } from "../lib/releases.js";
import { features, HUB, renderFeature } from "../lib/features.js";
import { DIGESTS, PREVIEWS, previewCard } from "../lib/og.js";
import { renderSitePage } from "../lib/page.js";
import { pages, pageSource } from "../lib/pages.js";
import { loadScreens } from "../lib/screens.js";
import { HOME_HEADLINE, renderHomeSeo } from "../lib/seo.js";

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

// One title first, and no heading skips a level below it.
function assertOutline(html, page) {
  const headings = [...html.matchAll(/<h([1-6])\b/g)].map(([, level]) => Number(level));
  assert.equal(headings.filter((level) => level === 1).length, 1, page);
  assert.equal(headings[0], 1, page);
  headings.reduce((previous, level) => (assert.ok(level <= previous + 1, `${page}: h${previous} then h${level}`), level));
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
  // The newest curated release is published, and so is a newer one nobody has
  // summarized; a draft newer still stays out. Reading the curated list keeps
  // this independent of which summary landed last.
  const [{ tag: curated, date: curatedDate }] = JSON.parse(readFileSync(join(root, "releases.json"), "utf8"));
  const published = [
    { tag_name: curated, published_at: `${curatedDate}T19:03:04Z`, draft: false, prerelease: false },
    { tag_name: "v99.0.0", published_at: "2099-01-04T10:00:00Z", draft: false, prerelease: false },
    { tag_name: "v99.0.1", published_at: "2099-01-05T10:00:00Z", draft: true, prerelease: false },
  ];
  const guides = guideFiles.map((file) => `https://raw.githubusercontent.com/CarsonBurke/cagents/${release.tag_name}/docs/${file}`);
  const request = t.mock.method(globalThis, "fetch", async (url) => {
    if (url === RELEASES_API) return new Response(JSON.stringify(published));
    // The docs pages say what is newer than the release's own guides.
    if (guides.includes(url)) return new Response("# Guide\n");
    assert.equal(url, RELEASE_API);
    return new Response(JSON.stringify(release));
  });

  await build({ root, logLevel: "silent", build: { outDir, emptyOutDir: true } });
  assert.deepEqual(request.mock.calls.map(({ arguments: [url] }) => url).sort(), [RELEASES_API, RELEASE_API, ...guides].sort());

  const html = await readFile(join(outDir, "index.html"), "utf8");
  assert.equal([...html.matchAll(/<title>[^<]+<\/title>/g)].length, 1);
  assert.match(html, /<meta name="description" content="[^"]+"/);
  assert.ok(html.includes(`<link rel="canonical" href="${SITE}"`));
  assert.ok(html.includes(`<meta property="og:url" content="${SITE}"`));
  for (const attribute of ['property="og:image"', 'name="twitter:image"']) {
    assert.ok(html.includes(`<meta ${attribute} content="${SITE}og/home.png"`));
  }
  assert.deepEqual(pngSize(await readFile(join(outDir, "og", "home.png"))), [1200, 630]);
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

  const robots = await readFile(join(outDir, "robots.txt"), "utf8");
  const sitemap = await readFile(join(outDir, "sitemap.xml"), "utf8");
  assert.ok(robots.includes(`Sitemap: ${SITE}sitemap.xml`));
  const paths = Object.values(features).map(({ path }) => path);
  assert.deepEqual([...sitemap.matchAll(/<loc>([^<]+)<\/loc>/g)].map(([, url]) => url),
    Object.values(pages).filter(({ indexed }) => indexed !== false).map(({ path }) => new URL(path, SITE).href));
  assert.ok(sitemap.includes(`<loc>${SITE}releases/</loc>`));

  // The release notes page and its feed, from releases.json and GitHub's list:
  // the published, uncurated v99.0.0 joins the newest curated one; the draft stays out.
  const notes = await readFile(join(outDir, "releases", "index.html"), "utf8");
  assert.ok(notes.includes(`<link rel="canonical" href="${SITE}releases/"`));
  assert.ok(notes.includes(`<link rel="alternate" type="application/atom+xml" title="cagents releases" href="${SITE}releases.xml"`));
  assert.deepEqual([...notes.matchAll(/<article class="release[^"]*" id="([^"]+)"/g)].map(([, tag]) => tag).slice(0, 2), ["v99.0.0", curated]);
  assert.doesNotMatch(notes, /v99\.0\.1/);
  assert.ok(notes.includes('<a class="brand" href="/"'), "the release notes page links home");
  assert.ok(notes.includes('href="/releases.xml"'), "the feed link works from the page's own address");
  const feed = await readFile(join(outDir, "releases.xml"), "utf8");
  assert.match(feed, /^<\?xml version="1\.0" encoding="utf-8"\?>\n<feed xmlns="http:\/\/www\.w3\.org\/2005\/Atom">/);
  assert.deepEqual([...feed.matchAll(/<title>cagents (v[^<]+)<\/title>/g)].map(([, tag]) => tag).slice(0, 2), ["v99.0.0", curated]);
  assert.match(feed, /<updated>2099-01-04T10:00:00Z<\/updated>\n  <author>/, "the feed is as new as its newest release");
  assert.ok(sitemap.includes(`<loc>${SITE}${HUB.path}</loc>`));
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
      [["cagents", SITE], [HUB.name, new URL(HUB.path, SITE).href], [features[key].name, canonical]]);
    assertOutline(feature, path);
    // The structured answers are the ones the page shows.
    const faq = node(graph, "FAQPage").mainEntity.map(({ name, acceptedAnswer }) => [name, acceptedAnswer.text]);
    const shown = [...feature.match(/<section\b[^>]*\bid="faq"[\s\S]*?<\/section>/)[0].matchAll(/<summary>([^<]+)<\/summary>/g)].map(([, question]) => question);
    assert.ok(faq.length >= 3);
    assert.deepEqual(faq.map(([question]) => escapeHtml(question)), shown);
    // Answers are plain text: no markup, and every character reference decoded.
    for (const [, answer] of faq) assert.ok(answer.length > 40 && !/[<>]|&#?\w+;/.test(answer), answer);
    const main = feature.slice(feature.indexOf("<main"), feature.indexOf("</main>"));
    const hero = main.slice(0, main.indexOf("</section>"));
    if (features[key].phone) {
      // The Android app's page leads with the app's screen, described, and
      // offers the app rather than cagents.
      assert.match(hero, /<div class="phone-frame" role="img" aria-label="[^"]+">/);
      assert.equal([...hero.matchAll(/class="button primary/g)].length, 1);
      assert.ok(hero.includes(`<a class="button primary" href="${features[key].action({ release: null, android: null }).href}">`));
    } else {
      assert.match(feature, /<img src="\/assets\/[^\"]+\.webp" width="\d+" height="\d+" alt="[^\"]+"/);
      // The hero offers each visitor one download.
      for (const platform of ["linux", "mac"]) {
        assert.equal([...hero.matchAll(/class="button primary[^"]*" data-for="([^"]+)"/g)].filter(([, list]) => list.split(" ").includes(platform)).length, 1, platform);
      }
    }
    assert.ok(feature.includes('data-download-item="linux"'), "every feature page closes with the downloads");
    assert.ok(feature.includes('href="/"'));
    if (path === "ceditor/") {
      assert.match(feature, /href="\/docs\/installation\/#install-standalone-ceditor-on-linux">Install standalone <span class="arrow-tail">Ceditor/);
    }
    assert.ok(html.includes(`href="/${path}"`));
    for (const other of paths.filter((value) => value !== path)) {
      assert.ok(feature.includes(`href="/${other}"`));
    }
  }
  // The features page lists and links every feature.
  const hub = await readFile(join(outDir, HUB.path, "index.html"), "utf8");
  titles.add(hub.match(/<title>([^<]+)<\/title>/)[1]);
  descriptions.add(hub.match(/<meta name="description" content="([^"]+)"/)[1]);
  assertOutline(hub, HUB.path);
  const collection = node(structuredData(hub), "CollectionPage");
  assert.equal(collection.url, new URL(HUB.path, SITE).href);
  assert.deepEqual(collection.hasPart.map(({ url }) => url), paths.map((path) => new URL(path, SITE).href));
  for (const path of paths) assert.ok(hub.includes(`<a class="card-link" href="/${path}">`), path);
  assert.ok(html.includes(`href="/${HUB.path}"`));
  assert.equal(titles.size, paths.length + 2);
  assert.equal(descriptions.size, paths.length + 2);

  // GitHub Pages serves the not-found page at any depth, so it links only by
  // absolute address, and search engines leave it out.
  const missing = await readFile(join(outDir, "404.html"), "utf8");
  assert.match(missing, /<meta name="robots" content="noindex" \/>/);
  assertOutline(missing, "404.html");
  assert.doesNotMatch(missing, /rel="canonical"|<!--[\w:-]+-->/);
  assert.doesNotMatch(sitemap, /404/);
  const urls = [...missing.matchAll(/\b(?:href|src)="([^"]+)"/g)].map(([, url]) => url);
  assert.ok(urls.length > 10);
  for (const url of urls) assert.match(url, /^(?:\/(?!\/)|#|https:\/\/)/, url);
  for (const path of paths) assert.ok(missing.includes(`<a class="menu-item" href="/${path}"`), path);
  const ids = [...missing.matchAll(/\bid="([^"]+)"/g)].map(([, id]) => id);
  assert.deepEqual(ids.filter((id, at) => ids.indexOf(id) !== at), [], "ids are unique");
});

// Every page as served, as search engines and link previews read it.
const site = new URL("../", import.meta.url);
const screens = loadScreens(site);
const releases = releaseNotes(loadCurated(site), null);
const served = Object.fromEntries(Object.keys(pages).map((name) =>
  [name, renderSitePage(pageSource(name, site), { root: site, screens, release: null, releases, page: name })]));
const meta = (html, name) => plainText(html.match(new RegExp(`<meta (?:name|property)="${name}" content="([^"]*)"`))[1]);

test("every indexed page has its own title and description, short enough for a search result", () => {
  const titles = new Map();
  const descriptions = new Map();
  for (const [name, html] of Object.entries(served)) {
    if (pages[name].indexed === false) continue;
    const title = plainText(html.match(/<title>([^<]+)<\/title>/)[1]);
    const description = meta(html, "description");
    assert.ok(title.includes("cagents") && title.length <= 70, `${name}: a ${title.length}-character title`);
    assert.ok(description.length >= 70 && description.length <= 165, `${name}: a ${description.length}-character description`);
    assert.equal(titles.get(title), undefined, `${name} repeats a title`);
    assert.equal(descriptions.get(description), undefined, `${name} repeats a description`);
    titles.set(title, name);
    descriptions.set(description, name);
    assert.equal(meta(html, "robots"), "max-image-preview:large", name);
  }
});

test("every indexed page's structured data names the site, the app and the page's place in the site", () => {
  for (const [name, html] of Object.entries(served)) {
    if (pages[name].indexed === false) continue;
    const graph = structuredData(html)["@graph"];
    const url = new URL(pages[name].path, SITE).href;
    assert.ok(graph.some((entry) => entry["@type"] === "WebSite"), name);
    const page = graph.find((entry) => entry.url === url && /Page$|Article$/.test(entry["@type"]));
    assert.ok(page, `${name} describes itself`);
    assert.equal(page.about.name, "cagents", name);
    if (name === "home") continue;
    const trail = graph.find((entry) => entry["@type"] === "BreadcrumbList");
    assert.equal(page.breadcrumb["@id"], trail["@id"], name);
    assert.equal(trail.itemListElement.at(-1).item, url, name);
  }
  const notes = structuredData(served.releases)["@graph"].find((entry) => entry["@type"] === "WebPage");
  assert.equal(notes.dateModified, releases[0].publishedAt);
});

test("every page offers the icon files its head names", () => {
  const icons = [...served.home.matchAll(/<link rel="(?:icon|apple-touch-icon)"[^>]*? href="\/([^"]+)"/g)].map(([, path]) => path);
  assert.deepEqual(icons, ["favicon.ico", "icon.svg", "apple-touch-icon.png"]);
  for (const path of icons) {
    assert.ok(readFileSync(new URL(`public/${path}`, site)).length > 0, path);
  }
  assert.deepEqual(pngSize(readFileSync(new URL("public/apple-touch-icon.png", site))), [180, 180]);
  assert.deepEqual([...readFileSync(new URL("public/favicon.ico", site)).subarray(0, 4)], [0, 0, 1, 0]);
});

test("the home page's link preview says the hero's headline", () => {
  assert.equal(plainText(served.home.match(/<h1 id="hero-title">([^]*?)<\/h1>/)[1]), HOME_HEADLINE);
  assert.ok(meta(served.home, "og:title").endsWith(HOME_HEADLINE));
});

test("each page's preview image was drawn from its current name, summary and screenshot", () => {
  const digests = JSON.parse(readFileSync(new URL(`../${DIGESTS}`, import.meta.url), "utf8"));
  assert.deepEqual(Object.keys(digests), Object.keys(PREVIEWS));
  for (const key of Object.keys(PREVIEWS)) {
    assert.equal(digests[key], previewCard(new URL("../", import.meta.url), key).digest,
      `public/og/${key}.png is out of date: run npm run og-images`);
  }
});

test("structured data advertises only verified downloads", () => {
  const template = "<!--page-metadata--><!--faq-answers-->";
  const offline = node(structuredData(renderHomeSeo(template, null)), "SoftwareApplication");
  assert.equal(offline.softwareVersion, undefined);
  assert.equal(offline.downloadUrl, undefined);

  const schema = structuredData(renderHomeSeo(template, {
    ...release,
    assets: Object.values(PLATFORMS).map(({ asset }) => ({ name: asset, state: "uploaded" })),
  }));
  const app = node(schema, "SoftwareApplication");
  assert.equal(app.downloadUrl, `https://github.com/CarsonBurke/cagents/releases/download/v1.2.3/${PLATFORMS.linux.asset}`);
  assert.deepEqual(app.operatingSystem, ["Linux", "macOS"]);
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
  assert.match(updates([PLATFORMS.linux.asset]), /Installations from the AppImage or the verified installer on Linux, and installations on a Mac, update in the app/);
  assert.doesNotMatch(updates([PLATFORMS.linux.asset, PLATFORMS.mac.asset]), /Terminal|installer command/);
  assert.match(answer([PLATFORMS.linux.asset]), /Download the AppImage for Linux from this page\./);
  assert.match(
    answer([PLATFORMS.linux.asset, PLATFORMS.mac.asset]),
    /Download the AppImage for Linux or the disk image for macOS from this page\./,
  );
});

test("a feature page leads with its own screenshot, loaded first, and the rest load lazily", () => {
  const screens = loadScreens(new URL("../", import.meta.url));
  const page = (markers) => `<!--page-metadata--><main><!--feature-hero-->${markers}<!--related-features--></main>`;
  assert.throws(() => renderFeature(page("<!--screenshot:agents-->"), "chat", { screens }), /must lead with <!--screenshot:agents:eager-->/);
  const html = renderFeature(page("<!--screenshot:agents:eager--><!--screenshot:editor-->"), "chat", { screens });
  const images = [...html.matchAll(/<img src="\/src\/screens\/([a-z-]+)-dark\.webp"[^>]*(fetchpriority="high"|loading="lazy")/g)]
    .map(([, name, loading]) => [name, loading]);
  assert.deepEqual(images, [["agents", 'fetchpriority="high"'], ["editor", 'loading="lazy"']]);
  // The other features follow, the chat page's own group first.
  const related = [...html.matchAll(/<a class="card-link" href="\/([^"]+)">/g)].map(([, path]) => path);
  assert.deepEqual(related, ["terminals/", "accounts/", "devices/"]);
});
