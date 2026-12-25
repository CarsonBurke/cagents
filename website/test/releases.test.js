import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import { renderSitePage } from "../lib/page.js";
import {
  androidRelease,
  fetchReleases,
  loadCurated,
  publishedReleases,
  releaseNotes,
  releasesFeed,
  RELEASES_API,
  releaseUrl,
  validateCurated,
} from "../lib/releases.js";
import { loadScreens } from "../lib/screens.js";

const root = new URL("../", import.meta.url);
const curated = loadCurated(root);
const source = readFileSync(new URL("releases/index.html", root), "utf8");
const render = (releases) => renderSitePage(source, { root, screens: loadScreens(root), release: null, releases, page: "releases" });
const quiet = () => {};

const published = (tag, published_at, extra = {}) => ({ tag_name: tag, published_at, draft: false, prerelease: false, ...extra });
// GitHub's list as it would read with every curated release published.
const githubList = curated.map(({ tag, date }) => published(tag, `${date}T12:00:00Z`));

// One release's article, from its opening tag to its close.
const article = (html, tag) => html.match(new RegExp(`<article class="release[^"]*" id="${tag.replace(/\./g, "\\.")}"[\\s\\S]*?</article>`))?.[0];

test("curated releases name unique stable tags, real dates and short lists", () => {
  assert.ok(curated.length >= 5);
  const tags = curated.map(({ tag }) => tag);
  assert.equal(new Set(tags).size, tags.length);
  for (const release of curated) {
    assert.match(release.tag, /^v(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)$/);
    assert.equal(new Date(`${release.date}T00:00:00Z`).toISOString().slice(0, 10), release.date);
    assert.ok(release.new.length >= 1 && release.new.length <= 5, `${release.tag} New`);
    assert.ok((release.fixed ?? []).length <= 4, `${release.tag} Fixed`);
    for (const item of [release.headline, ...release.new, ...(release.fixed ?? []), ...(release.install ?? [])]) {
      assert.ok(item.length <= 200, `${release.tag}: keep "${item}" short`);
      assert.doesNotMatch(item, /#\d|\b(?:feat|fix|perf)\(/, `${release.tag}: "${item}" reads like a commit`);
    }
  }
});

test("curated content that can't render fails validation", () => {
  const good = { tag: "v1.0.0", date: "2026-01-02", headline: "A release.", new: ["A thing."] };
  assert.doesNotThrow(() => validateCurated([good]));
  for (const [change, message] of [
    [{ tag: "v1.0" }, /stable/],
    [{ tag: "v1.0.0-rc.1" }, /stable/],
    [{ tag: "1.0.0" }, /stable/],
    [{ date: "2026-02-30" }, /date/],
    [{ date: "Jan 2" }, /date/],
    [{ headline: " " }, /headline/],
    [{ new: [] }, /New/],
    [{ new: ["1", "2", "3", "4", "5", "6"] }, /New/],
    [{ fixed: ["1", "2", "3", "4", "5"] }, /Fixed/],
    [{ install: "Linux" }, /Install/],
    [{ install: ["1", "2", "3", "4"] }, /Install/],
  ]) {
    assert.throws(() => validateCurated([{ ...good, ...change }]), message, JSON.stringify(change));
  }
  assert.throws(() => validateCurated([good, good]), /twice/);
});

test("every curated release renders with its anchor, date, lists and GitHub link", () => {
  const html = render(releaseNotes(curated, githubList));
  const order = [...html.matchAll(/<article class="release[^"]*" id="([^"]+)"/g)].map(([, tag]) => tag);
  assert.deepEqual(order, curated.map(({ tag }) => tag), "newest first");
  for (const release of curated) {
    const entry = article(html, release.tag);
    assert.ok(entry, release.tag);
    assert.match(entry, new RegExp(`<h2 id="${release.tag}-title">${release.tag.replace(/\./g, "\\.")}`));
    assert.match(entry, new RegExp(`<time datetime="${release.date}">[A-Z][a-z]+ \\d{1,2}, \\d{4}</time>`));
    assert.ok(entry.includes(`<a class="arrow-link" href="${releaseUrl(release.tag)}" aria-describedby="${release.tag}-title">Full release notes on <span class="arrow-tail">GitHub<svg class="arrow"`));
    const headings = [...entry.matchAll(/<h3 id="[^"]+">([^<]+)<\/h3>\s*<ul class="release-items"/g)].map(([, heading]) => heading);
    assert.deepEqual(headings, ["New", ...(release.fixed ? ["Fixed"] : []), ...(release.install ? ["Install"] : [])]);
    for (const item of [...release.new, ...(release.fixed ?? []), ...(release.install ?? [])]) {
      assert.ok(entry.includes(item.replace(/&/g, "&amp;").replace(/</g, "&lt;")), item);
    }
  }
  assert.equal([...html.matchAll(/<span class="tag">Latest<\/span>/g)].length, 1);
  assert.match(article(html, curated[0].tag), /Latest/);
});

test("the page has one h1, a unique title and description, and a canonical URL", () => {
  const html = render(releaseNotes(curated, null));
  assert.equal([...html.matchAll(/<title>[^<]+<\/title>/g)].length, 1);
  assert.match(html, /<title>cagents release notes: what's new in each version<\/title>/);
  assert.ok(html.includes('<link rel="canonical" href="https://cagents.carsonburke.com/releases/"'));
  const levels = [...html.matchAll(/<h([1-6])\b/g)].map(([, level]) => Number(level));
  assert.equal(levels.filter((level) => level === 1).length, 1);
  levels.reduce((previous, level) => {
    assert.ok(level <= previous + 1, `h${level} follows h${previous}`);
    return level;
  });
  assert.doesNotMatch(html, /<!--(?:page-metadata|release-notes|site-\w+|home-path)-->/);
});

test("a published release without a summary shows its date and GitHub link only", () => {
  const html = render(releaseNotes(curated, [...githubList, published("v9.0.0", "2027-03-04T05:06:07Z")]));
  const entry = article(html, "v9.0.0");
  assert.match(entry, /class="release uncurated"/);
  assert.match(entry, /<time datetime="2027-03-04">March 4, 2027<\/time>/);
  assert.ok(entry.includes(`href="${releaseUrl("v9.0.0")}"`));
  assert.doesNotMatch(entry, /<h3|release-headline|release-items/);
  assert.match(entry, /Latest/, "it is the newest release");
});

test("drafts, prereleases and other tags are left out", () => {
  const list = [
    published("v9.0.0", "2027-01-01T00:00:00Z", { draft: true }),
    published("v9.1.0", "2027-01-01T00:00:00Z", { prerelease: true }),
    published("v9.2.0-rc.1", "2027-01-01T00:00:00Z"),
    published("nightly", "2027-01-01T00:00:00Z"),
    published("update-status", "2027-01-01T00:00:00Z", { prerelease: true }),
    { tag_name: "v9.3.0", published_at: null, draft: true, prerelease: false },
    null,
  ];
  assert.deepEqual(publishedReleases(list), []);
  const tags = releaseNotes(curated, [...githubList, ...list]).map(({ tag }) => tag);
  assert.deepEqual(tags, curated.map(({ tag }) => tag));
});

test("the Android app comes from the newest published release that carries its APK", () => {
  // A release carries the app with the versioned APK and its checksums.
  const withApk = (tag, published_at, extra = {}) => published(tag, published_at, {
    assets: [{ name: `cagents-android-${tag.slice(1)}.apk` }, { name: "SHA256SUMS-android" }],
    ...extra,
  });
  const desktop = (tag, published_at) => published(tag, published_at, { assets: [{ name: "cagents-x86_64.AppImage" }] });
  const latest = desktop("v0.2.20", "2026-12-20T00:00:00Z");
  const list = [
    latest,
    withApk("v0.3.0", "2026-12-21T00:00:00Z", { draft: true }),
    withApk("v0.2.21", "2026-12-21T00:00:00Z", { prerelease: true }),
    desktop("v0.2.19", "2026-12-18T00:00:00Z"),
    withApk("v0.2.18", "2026-12-16T00:00:00Z"),
    published("v0.2.17", "2026-12-15T00:00:00Z", { assets: [{ name: "cagents-android-0.2.17.apk" }] }),
    withApk("v0.2.10", "2026-12-01T00:00:00Z"),
    // GitHub lists by creation, not by version.
    withApk("v0.2.9", "2026-12-17T00:00:00Z"),
  ];
  assert.equal(androidRelease(list, latest).tag_name, "v0.2.18");
  // A latest release with the APK wins, even when the list predates it.
  const newest = withApk("v0.2.22", "2026-12-22T00:00:00Z");
  assert.equal(androidRelease(list, newest), newest);
  // A list without any APK offers none; so does one with only an unfinished upload.
  assert.equal(androidRelease([latest], latest), null);
  const uploading = withApk("v0.2.18", "2026-12-16T00:00:00Z", { assets: [{ name: "cagents-android-0.2.18.apk", state: "new" }, { name: "SHA256SUMS-android" }] });
  assert.equal(androidRelease([latest, uploading], latest), null);
  // Without the list, only the latest release is known.
  assert.equal(androidRelease(null, latest), null);
  assert.equal(androidRelease(null, newest), newest);
  assert.equal(androidRelease(null, null), null);
});

test("a summary that lands before its release is published waits for it", () => {
  const upcoming = { tag: "v9.0.0", date: "2027-01-01", headline: "Next.", new: ["A thing."] };
  const notes = releaseNotes([upcoming, ...curated], githubList);
  assert.ok(!notes.some(({ tag }) => tag === "v9.0.0"), "GitHub has no such release yet");
  assert.deepEqual(releaseNotes([upcoming, ...curated], githubList.concat(published("v9.0.0", "2027-01-02T00:00:00Z"))).map(({ tag }) => tag)[0], "v9.0.0");
});

test("a published release's own date replaces the curated one", () => {
  const [latest] = curated;
  const notes = releaseNotes(curated, [published(latest.tag, "2030-01-02T03:04:05Z")]);
  assert.equal(notes[0].date, "2030-01-02");
  assert.match(article(render(notes), latest.tag), /<time datetime="2030-01-02">January 2, 2030<\/time>/);
  assert.equal(releaseNotes(curated, null)[0].date, latest.date);
});

test("an older curated release stays listed when GitHub's page of releases leaves it out", () => {
  // GitHub's list is one page of its newest releases.
  const page = Array.from({ length: 100 }, (_, index) => published(`v9.${index}.0`, "2030-01-01T00:00:00Z"));
  const tags = releaseNotes(curated, page).map(({ tag }) => tag);
  for (const { tag } of curated) assert.ok(tags.includes(tag), tag);
  assert.equal(tags.length, 100 + curated.length);
});

test("without GitHub, every curated release still renders", () => {
  const html = render(releaseNotes(curated, null));
  for (const { tag } of curated) assert.ok(article(html, tag), tag);
});

test("versions sort numerically, newest first", () => {
  const list = ["v0.2.10", "v0.10.0", "v0.2.9", "v1.0.0"].map((tag) => published(tag, "2027-01-01T00:00:00Z"));
  assert.deepEqual(releaseNotes([], list).map(({ tag }) => tag), ["v1.0.0", "v0.10.0", "v0.2.10", "v0.2.9"]);
});

test("the release list request sends the token only when there is one", async () => {
  const seen = [];
  const fetch = async (url, { headers }) => {
    seen.push([url, headers.Authorization]);
    return { ok: true, status: 200, json: async () => [] };
  };
  await fetchReleases({ fetch, token: "secret", log: quiet });
  await fetchReleases({ fetch, token: "", log: quiet });
  assert.deepEqual(seen, [[RELEASES_API, "Bearer secret"], [RELEASES_API, undefined]]);
  assert.match(RELEASES_API, /\/releases\?per_page=100$/);
});

test("the release list request never throws", async () => {
  const answers = [
    async () => { throw new TypeError("fetch failed"); },
    async () => ({ ok: false, status: 403, json: async () => ({}) }),
    async () => ({ ok: true, status: 200, json: async () => { throw new SyntaxError("bad JSON"); } }),
    async () => ({ ok: true, status: 200, json: async () => ({ message: "not a list" }) }),
  ];
  const logged = [];
  for (const fetch of answers) assert.equal(await fetchReleases({ fetch, log: (message) => logged.push(message) }), null);
  assert.equal(logged.length, answers.length);
  const slow = (_, { signal }) => new Promise((_resolve, reject) => signal.addEventListener("abort", () => reject(signal.reason)));
  assert.equal(await fetchReleases({ fetch: slow, timeout: 20, log: quiet }), null);
  const list = [published("v1.0.0", "2027-01-01T00:00:00Z")];
  assert.equal(await fetchReleases({ fetch: async () => ({ ok: true, status: 200, json: async () => list }), log: quiet }), list);
});

test("the Atom feed has one entry per release, linking the page and GitHub", () => {
  const notes = releaseNotes(curated, [...githubList, published("v9.0.0", "2027-03-04T05:06:07Z")]);
  const feed = releasesFeed(notes);
  assert.match(feed, /^<\?xml version="1\.0" encoding="utf-8"\?>\n<feed xmlns="http:\/\/www\.w3\.org\/2005\/Atom">/);
  assert.match(feed, /<link rel="self" type="application\/atom\+xml" href="https:\/\/cagents\.carsonburke\.com\/releases\.xml" \/>/);
  assert.match(feed, /<feed[^>]*>[\s\S]*?<updated>2027-03-04T05:06:07Z<\/updated>/);
  const entries = [...feed.matchAll(/<entry>([\s\S]*?)<\/entry>/g)].map(([, entry]) => entry);
  assert.equal(entries.length, notes.length);
  for (const [index, entry] of entries.entries()) {
    const { tag } = notes[index];
    assert.ok(entry.includes(`<id>https://cagents.carsonburke.com/releases/#${tag}</id>`));
    assert.ok(entry.includes(`href="https://cagents.carsonburke.com/releases/#${tag}"`));
    assert.ok(entry.includes(`href="${releaseUrl(tag)}"`));
    assert.match(entry, /<updated>\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z<\/updated>/);
    // Entry HTML is escaped once, so no raw markup reaches the XML.
    assert.doesNotMatch(entry.match(/<content type="html">([\s\S]*?)<\/content>/)[1], /<(?!\/?content)/);
  }
});
