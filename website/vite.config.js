import { readFileSync } from "node:fs";
import { relative } from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import { INDEXNOW_KEY, INDEXNOW_KEY_FILE } from "./lib/indexnow.js";
import { renderSitePage } from "./lib/page.js";
import { pages, renderSitemap } from "./lib/pages.js";
import { docsFor } from "./lib/docs.js";
import { fetchLatestRelease } from "./lib/release.js";
import { fetchReleasedGuides } from "./lib/released-guides.js";
import { androidRelease, FEED_FILE, fetchReleases, loadCurated, releaseNotes, releasesFeed } from "./lib/releases.js";
import { loadScreens } from "./lib/screens.js";

const root = new URL("./", import.meta.url);
const pageNames = Object.fromEntries(Object.entries(pages).map(([name, { source }]) => [source, name]));
const inputs = Object.keys(pageNames).map((source) => fileURLToPath(new URL(source, root)));
// Pages drawn from a template (the docs pages) have no file of their own: the
// build reads the template in their place, under their own address.
const templated = new Map(Object.values(pages).filter(({ template }) => template)
  .map(({ source, template }) => [fileURLToPath(new URL(source, root)), fileURLToPath(new URL(template, root))]));

// One request per build or dev server; CAGENTS_SITE_OFFLINE=1 skips it and
// links every download to its guide.
let release;
const latestRelease = () => (release ??= process.env.CAGENTS_SITE_OFFLINE ? Promise.resolve(null) : fetchLatestRelease());

// That release's guides, read once; offline, or when they can't be read, the
// docs pages don't say what is newer than the release.
let guides;
const releasedGuides = () => (guides ??= latestRelease().then((latest) => fetchReleasedGuides(latest)));

// One read of GitHub's release list (skipped offline). It completes the
// release notes, releases.json, which is read on every render so the dev
// server shows its edits; offline, the page lists only the curated releases.
let published;
const publishedList = () => (published ??= process.env.CAGENTS_SITE_OFFLINE ? Promise.resolve(null) : fetchReleases());
const releaseNotesList = async () => releaseNotes(loadCurated(root), await publishedList());

// The Android app's page links the APK from the newest release that carries
// it, found in the same list; offline, it shows how to build the app.
const androidSource = async () => androidRelease(await publishedList(), await latestRelease());

export default defineConfig({
  base: "/",
  build: { assetsInlineLimit: 0, rolldownOptions: { input: inputs } },
  html: {
    additionalAssetSources: {
      a: {
        srcAttributes: ["href"],
        filter: ({ attributes }) => attributes.class === "shot-expand",
      },
    },
  },
  plugins: [
    {
      name: "cagents-templated-pages",
      enforce: "pre",
      resolveId: (id) => (templated.has(id) ? id : null),
      load: (id) => (templated.has(id) ? readFileSync(templated.get(id), "utf8") : null),
      // The dev server answers a templated page's address from its template.
      configureServer(server) {
        server.middlewares.use(async (request, response, next) => {
          const path = new URL(request.url, "http://localhost").pathname;
          const page = path.endsWith("/") ? `${path}index.html` : path;
          const file = fileURLToPath(new URL(`.${page}`, root));
          if (!templated.has(file)) return next();
          const html = await server.transformIndexHtml(page, readFileSync(templated.get(file), "utf8"), request.originalUrl);
          response.setHeader("Content-Type", "text/html; charset=utf-8");
          response.end(html);
        });
      },
    },
    {
      name: "cagents-page",
      transformIndexHtml: {
        order: "pre",
        handler: async (html, { filename }) => {
          const page = pageNames[relative(fileURLToPath(root), filename)];
          const releases = page === "releases" ? await releaseNotesList() : undefined;
          const android = page === "mobile" ? await androidSource() : null;
          return renderSitePage(html, { root, screens: loadScreens(root), release: await latestRelease(), releases, android, releasedGuides: await releasedGuides(), page });
        },
      },
      async generateBundle() {
        this.emitFile({ type: "asset", fileName: "sitemap.xml", source: renderSitemap() });
        this.emitFile({ type: "asset", fileName: INDEXNOW_KEY_FILE, source: INDEXNOW_KEY });
        this.emitFile({ type: "asset", fileName: "docs/anchors.json", source: JSON.stringify(docsFor(root, await releasedGuides()).moved) });
      },
    },
    {
      // The Atom feed of the release notes, at /releases.xml.
      name: "cagents-releases-feed",
      configureServer(server) {
        server.middlewares.use(`/${FEED_FILE}`, async (_request, response) => {
          response.setHeader("Content-Type", "application/atom+xml; charset=utf-8");
          response.end(releasesFeed(await releaseNotesList()));
        });
      },
      async generateBundle() {
        this.emitFile({ type: "asset", fileName: FEED_FILE, source: releasesFeed(await releaseNotesList()) });
      },
    },
  ],
});
