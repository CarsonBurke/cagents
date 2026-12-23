// IndexNow (https://www.indexnow.org) tells Bing and the other engines that
// share it which pages a deployment changed, so they needn't wait for a crawl.
// Google doesn't take part; it reads the sitemap.
import { SITE } from "./downloads.js";

// Proves the site sent the list: the build serves it at /KEY.txt. It is
// public by design and only lets someone announce this site's own addresses.
export const INDEXNOW_KEY = "5713cf567636f9f6bdc55b0e4dd19a97";
export const INDEXNOW_KEY_FILE = `${INDEXNOW_KEY}.txt`;

// Blocks inside a page's main content that every page shares: the docs menu
// and breadcrumbs, the links to related features, the closing downloads, and
// the install buttons, whose links name the latest release, as do the docs'
// lines on which version they're about.
const SHARED = [
  /<nav\b[\s\S]*?<\/nav>/g,
  /<section class="(?:section related|closing)"[\s\S]*?<\/section>/g,
  /<a class="button primary" data-for="[\s\S]*?<\/a>/g,
  /<p class="docs-(?:version|since)">[\s\S]*?<\/p>/g,
];

// What a page itself has to say: its title, description and main content. The
// shared blocks and the hashes in asset names change on many pages at once
// without any of them having anything new.
export function indexedContent(html) {
  const parts = [/<title>[\s\S]*?<\/title>/, /<meta name="description"[^>]*>/, /<main[\s\S]*<\/main>/]
    .map((part) => html.match(part)?.[0] ?? "");
  return SHARED.reduce((content, block) => content.replace(block, ""), parts.join("\n"))
    .replace(/(\/assets\/[^"'\s,)]+)-[\w-]{8}(\.\w+)/g, "$1$2");
}

export const sitemapUrls = (xml) => [...xml.matchAll(/<loc>([^<]+)<\/loc>/g)].map(([, url]) => url);

// The addresses to announce: pages that are new, changed or gone.
// `built(url)` reads a page of the new build, and `live(url)` the page being
// served now, or null where there is none.
export async function changedUrls({ sitemap, liveSitemap, built, live }) {
  const urls = sitemapUrls(sitemap);
  const changed = await Promise.all(urls.map(async (url) => {
    const served = await live(url);
    return served === null || indexedContent(served) !== indexedContent(await built(url));
  }));
  const gone = sitemapUrls(liveSitemap ?? "").filter((url) => !urls.includes(url));
  return [...urls.filter((_, index) => changed[index]), ...gone];
}

export const submission = (urlList) => ({
  host: new URL(SITE).host,
  key: INDEXNOW_KEY,
  keyLocation: new URL(INDEXNOW_KEY_FILE, SITE).href,
  urlList,
});
