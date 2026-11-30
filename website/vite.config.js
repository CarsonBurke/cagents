import { relative } from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import { features } from "./lib/features.js";
import { renderSitePage } from "./lib/page.js";
import { fetchLatestRelease } from "./lib/release.js";
import { loadScreens } from "./lib/screens.js";

const root = new URL("./", import.meta.url);
const featureEntries = Object.fromEntries(Object.entries(features).map(([name, { path }]) => [`${path}index.html`, name]));
const inputs = ["index.html", ...Object.keys(featureEntries)].map((page) => fileURLToPath(new URL(page, root)));

// One request per build or dev server; CAGENTS_SITE_OFFLINE=1 skips it and
// links every download to its guide.
let release;
const latestRelease = () => (release ??= process.env.CAGENTS_SITE_OFFLINE ? Promise.resolve(null) : fetchLatestRelease());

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
          const feature = featureEntries[relative(fileURLToPath(root), filename)];
          return renderSitePage(html, { root, screens: loadScreens(root), release: await latestRelease(), feature });
        },
      },
    },
  ],
});
