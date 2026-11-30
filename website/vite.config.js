import { relative } from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import { features } from "./lib/features.js";
import { renderSitePage } from "./lib/page.js";
import { fetchLatestRelease } from "./lib/release.js";
import { FEED_FILE, fetchReleases, loadCurated, releaseNotes, releasesFeed, RELEASES_PATH } from "./lib/releases.js";
import { loadScreens } from "./lib/screens.js";

const root = new URL("./", import.meta.url);
const featureEntries = Object.fromEntries(Object.entries(features).map(([name, { path }]) => [`${path}index.html`, name]));
const releasesEntry = `${RELEASES_PATH}index.html`;
const inputs = ["index.html", releasesEntry, ...Object.keys(featureEntries)].map((page) => fileURLToPath(new URL(page, root)));

// One request per build or dev server; CAGENTS_SITE_OFFLINE=1 skips it and
// links every download to its guide.
let release;
const latestRelease = () => (release ??= process.env.CAGENTS_SITE_OFFLINE ? Promise.resolve(null) : fetchLatestRelease());

// The release notes: releases.json, completed by one read of GitHub's release
// list (skipped offline, when the page lists only the curated releases).
// releases.json is read on every render, so the dev server shows its edits.
let published;
const releaseNotesList = async () => releaseNotes(loadCurated(root),
  await (published ??= process.env.CAGENTS_SITE_OFFLINE ? Promise.resolve(null) : fetchReleases()));

export default defineConfig({
  base: "./",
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
      name: "cagents-page",
      transformIndexHtml: {
        order: "pre",
        handler: async (html, { filename }) => {
          const page = relative(fileURLToPath(root), filename);
          const releases = page === releasesEntry ? await releaseNotesList() : undefined;
          return renderSitePage(html, { root, screens: loadScreens(root), release: await latestRelease(), feature: featureEntries[page], releases });
        },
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
