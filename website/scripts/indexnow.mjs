// Compares the build in dist/ with the live site and prints the IndexNow
// submission for the pages that differ, or nothing when none do. The deploy
// workflow runs it before deploying and sends the result afterwards:
//
//   node scripts/indexnow.mjs
import { readFile } from "node:fs/promises";
import { SITE } from "../lib/downloads.js";
import { changedUrls, submission } from "../lib/indexnow.js";

const dist = new URL("../dist/", import.meta.url);

async function live(url) {
  const response = await fetch(url, { signal: AbortSignal.timeout(20_000) });
  if (response.status === 404) return null;
  if (!response.ok) throw new Error(`${url} answered ${response.status}`);
  return response.text();
}

const urls = await changedUrls({
  sitemap: await readFile(new URL("sitemap.xml", dist), "utf8"),
  liveSitemap: await live(new URL("sitemap.xml", SITE).href),
  built: (url) => readFile(new URL(`.${new URL(url).pathname}index.html`, dist), "utf8"),
  live,
});
console.error(urls.length ? `Changed pages:\n${urls.join("\n")}` : "No page changed.");
if (urls.length) console.log(JSON.stringify(submission(urls)));
