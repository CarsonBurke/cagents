import { relative } from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import { renderDownloads } from "./lib/downloads.js";
import { features, renderFeature } from "./lib/features.js";
import { renderLayout } from "./lib/layout.js";
import { fetchLatestRelease } from "./lib/release.js";
import { loadScreens, renderPage } from "./lib/screens.js";
import { renderHomeSeo } from "./lib/seo.js";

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
          const name = featureEntries[relative(fileURLToPath(root), filename)];
          const release = await latestRelease();
          const screens = loadScreens(root);
          const layout = renderLayout(html, root, { feature: Boolean(name) });
          const page = name ? renderFeature(layout, name, screens)
            : renderHomeSeo(renderPage(layout, { screens }), release);
          return renderDownloads(page, { release });
        },
      },
    },
  ],
});
