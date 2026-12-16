// The release notes page and its Atom feed. Curated summaries in
// releases.json are the content; one build-time read of GitHub's release list
// adds the dates of published releases and any release not yet summarized.
import { readFileSync } from "node:fs";
import { SITE } from "./downloads.js";
import { escapeHtml } from "./html.js";
import { renderArrowLinks } from "./links.js";
import { androidDownload } from "./release.js";
import { pageMetadata } from "./seo.js";

const repository = "https://github.com/CarsonBurke/cagents";

export const RELEASES_API = "https://api.github.com/repos/CarsonBurke/cagents/releases?per_page=100";
export const RELEASES_PATH = "releases/";
export const FEED_FILE = "releases.xml";

const page = {
  path: RELEASES_PATH,
  title: "Release notes · cagents",
  description: "What's new and fixed in each cagents release, in a few lines each, with links to the full notes on GitHub.",
};

// The stable vMAJOR.MINOR.PATCH tags the release publisher uses.
const STABLE_TAG = /^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$/;
const DATE = /^\d{4}-\d{2}-\d{2}$/;

export const releaseUrl = (tag) => `${repository}/releases/tag/${tag}`;

function isValidDate(date) {
  if (typeof date !== "string" || !DATE.test(date)) return false;
  const parsed = new Date(`${date}T00:00:00Z`);
  return !Number.isNaN(parsed.getTime()) && parsed.toISOString().startsWith(date);
}

const sentences = (list) => Array.isArray(list) && list.every((item) => typeof item === "string" && item.trim() !== "");

// Throws on the first problem, so a bad entry fails the build rather than
// rendering a broken summary.
export function validateCurated(entries) {
  if (!Array.isArray(entries)) throw new Error("releases.json must be a list of releases");
  const seen = new Set();
  for (const entry of entries) {
    const name = entry?.tag ?? JSON.stringify(entry);
    if (typeof entry?.tag !== "string" || !STABLE_TAG.test(entry.tag)) throw new Error(`${name} is not a stable vX.Y.Z tag`);
    if (seen.has(entry.tag)) throw new Error(`${entry.tag} is listed twice`);
    seen.add(entry.tag);
    if (!isValidDate(entry.date)) throw new Error(`${entry.tag} needs a YYYY-MM-DD date`);
    if (typeof entry.headline !== "string" || entry.headline.trim() === "") throw new Error(`${entry.tag} needs a headline`);
    if (!sentences(entry.new) || entry.new.length < 1 || entry.new.length > 5) throw new Error(`${entry.tag} needs one to five New items`);
    if (entry.fixed !== undefined && (!sentences(entry.fixed) || entry.fixed.length > 4)) throw new Error(`${entry.tag} lists at most four Fixed items`);
    if (entry.install !== undefined && (!sentences(entry.install) || entry.install.length > 3)) throw new Error(`${entry.tag} lists at most three Install notes`);
  }
  return entries;
}

export function loadCurated(root) {
  return validateCurated(JSON.parse(readFileSync(new URL("releases.json", root), "utf8")));
}

// Newest version first.
function compareVersions(a, b) {
  const [, ...left] = STABLE_TAG.exec(a).map(Number);
  const [, ...right] = STABLE_TAG.exec(b).map(Number);
  for (let index = 0; index < 3; index += 1) {
    if (left[index] !== right[index]) return right[index] - left[index];
  }
  return 0;
}

// The published stable releases from GitHub's list: no drafts, prereleases or
// tags outside vX.Y.Z.
export function publishedReleases(list) {
  return (Array.isArray(list) ? list : []).filter((release) =>
    release && !release.draft && !release.prerelease
      && typeof release.tag_name === "string" && STABLE_TAG.test(release.tag_name)
      && typeof release.published_at === "string" && !Number.isNaN(Date.parse(release.published_at)),
  );
}

// The release the Android app's page links: the newest published release
// that carries the APK (androidDownload). Building the APK is costly, so only
// some releases do. `published` is GitHub's list, or null when it couldn't be
// read, when only `latest`, the latest release, is known to carry it or not.
export function androidRelease(published, latest) {
  const candidates = published === null ? [latest] : publishedReleases([latest, ...published]);
  return candidates.filter(androidDownload).sort((a, b) => compareVersions(a.tag_name, b.tag_name))[0] ?? null;
}

// The releases the page lists, newest first. `published` is GitHub's list, or
// null when it couldn't be read. A summary can land before its release, so
// once the list is read, a curated release newer than every published one
// waits for publication. Older ones are shown even when the list, one page of
// GitHub's newest, has no room for them. A published release's own date wins
// over the curated one, which was written before publishing.
export function releaseNotes(curated, published) {
  const live = published === null ? null : new Map(publishedReleases(published).map((release) => [release.tag_name, release]));
  const newest = live && [...live.keys()].sort(compareVersions)[0];
  const upcoming = (tag) => live !== null && !live.has(tag) && (newest === undefined || compareVersions(tag, newest) < 0);
  const entries = curated
    .filter(({ tag }) => !upcoming(tag))
    .map((entry) => {
      const publishedAt = live?.get(entry.tag)?.published_at;
      return publishedAt ? { ...entry, date: publishedAt.slice(0, 10), publishedAt } : { ...entry, publishedAt: `${entry.date}T00:00:00Z` };
    });
  const known = new Set(curated.map(({ tag }) => tag));
  for (const release of live?.values() ?? []) {
    if (known.has(release.tag_name)) continue;
    entries.push({ tag: release.tag_name, date: release.published_at.slice(0, 10), publishedAt: release.published_at });
  }
  return entries.sort((a, b) => compareVersions(a.tag, b.tag));
}

// GitHub's list of releases, or null if it doesn't answer in time. One
// request; a failure never fails the build. Conventions as fetchLatestRelease.
export async function fetchReleases({
  fetch = globalThis.fetch,
  timeout = 8000,
  token = process.env.GITHUB_TOKEN,
  log = (message) => console.warn(process.env.GITHUB_ACTIONS ? `::warning::${message}` : message),
} = {}) {
  const controller = new AbortController();
  const timer = setTimeout(() => controller.abort(new Error(`no answer within ${timeout} ms`)), timeout);
  try {
    const response = await fetch(RELEASES_API, {
      headers: {
        Accept: "application/vnd.github+json",
        "User-Agent": "cagents-website-build",
        ...(token ? { Authorization: `Bearer ${token}` } : {}),
      },
      signal: controller.signal,
    });
    if (!response.ok) throw new Error(`GitHub answered ${response.status}`);
    const list = await response.json();
    if (!Array.isArray(list)) throw new Error("GitHub's answer is not a list of releases");
    return list;
  } catch (error) {
    log(`cagents website: listing only the curated release notes (${error.message})`);
    return null;
  } finally {
    clearTimeout(timer);
  }
}

const longDate = new Intl.DateTimeFormat("en-US", { dateStyle: "long", timeZone: "UTC" });
const formatDate = (date) => longDate.format(new Date(`${date}T00:00:00Z`));

const list = (title, items, id) => items?.length
  ? `<h3 id="${id}">${title}</h3>
            <ul class="release-items" aria-labelledby="${id}">${items.map((item) => `<li>${escapeHtml(item)}</li>`).join("")}</ul>`
  : "";

// Every release has this link, so it names its release to assistive
// technology through the release's heading.
const moreLink = (tag) => renderArrowLinks(
  `<a class="arrow-link" href="${releaseUrl(tag)}" aria-describedby="${tag}-title">Full release notes on GitHub</a>`,
);

function renderRelease(release, index) {
  const { tag, date } = release;
  const latest = index === 0 ? ` <span class="tag">Latest</span>` : "";
  const summary = release.headline ? [
    `<p class="release-headline">${escapeHtml(release.headline)}</p>`,
    list("New", release.new, `${tag}-new`),
    list("Fixed", release.fixed, `${tag}-fixed`),
    list("Install", release.install, `${tag}-install`),
  ].filter(Boolean).map((part) => `\n            ${part}`).join("") : "";
  return `<li>
        <article class="release${release.headline ? "" : " uncurated"}" id="${tag}" aria-labelledby="${tag}-title">
          <header class="release-meta">
            <h2 id="${tag}-title">${tag}${latest}</h2>
            <time datetime="${date}">${formatDate(date)}</time>
          </header>
          <div class="release-body">${summary}
            <p class="release-more">${moreLink(tag)}</p>
          </div>
        </article>
      </li>`;
}

export function renderReleasesPage(html, releases) {
  const feed = `<link rel="alternate" type="application/atom+xml" title="cagents releases" href="${new URL(FEED_FILE, SITE).href}" />`;
  return html
    .replace("<!--page-metadata-->", () => `${pageMetadata(page)}\n    ${feed}`)
    .replace("<!--release-notes-->", () => releases.map(renderRelease).join("\n      "));
}

const xml = escapeHtml;

// An Atom feed with one entry per release, newest first.
export function releasesFeed(releases) {
  const pageUrl = new URL(RELEASES_PATH, SITE).href;
  const updated = releases.reduce((latest, { publishedAt }) => (publishedAt > latest ? publishedAt : latest), "1970-01-01T00:00:00Z");
  const entries = releases.map((release) => {
    const items = (title, list) => list?.length ? `<h3>${title}</h3><ul>${list.map((item) => `<li>${escapeHtml(item)}</li>`).join("")}</ul>` : "";
    const content = release.headline
      ? `<p>${escapeHtml(release.headline)}</p>${items("New", release.new)}${items("Fixed", release.fixed)}${items("Install", release.install)}`
      : "";
    const body = `${content}<p><a href="${releaseUrl(release.tag)}">Full release notes on GitHub</a></p>`;
    return `  <entry>
    <id>${xml(`${pageUrl}#${release.tag}`)}</id>
    <title>cagents ${xml(release.tag)}</title>
    <updated>${xml(release.publishedAt)}</updated>
    <published>${xml(release.publishedAt)}</published>
    <link rel="alternate" type="text/html" href="${xml(`${pageUrl}#${release.tag}`)}" />
    <link rel="related" type="text/html" href="${xml(releaseUrl(release.tag))}" />
${release.headline ? `    <summary>${xml(release.headline)}</summary>\n` : ""}    <content type="html">${xml(body)}</content>
  </entry>`;
  });
  return `<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <id>${xml(pageUrl)}</id>
  <title>cagents release notes</title>
  <subtitle>${xml(page.description)}</subtitle>
  <updated>${xml(updated)}</updated>
  <author><name>cagents</name></author>
  <link rel="self" type="application/atom+xml" href="${xml(new URL(FEED_FILE, SITE).href)}" />
  <link rel="alternate" type="text/html" href="${xml(pageUrl)}" />
  <icon>${xml(new URL("icon.svg", SITE).href)}</icon>
${entries.join("\n")}
</feed>
`;
}
