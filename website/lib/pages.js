// Every page the site builds, by name: its source file and its address.
// The build takes its inputs from here and the sitemap lists every page
// that search engines should index.
import { SITE } from "./downloads.js";
import { features } from "./features.js";
import { escapeHtml } from "./html.js";
import { RELEASES_PATH } from "./releases.js";
import { DOWNLOAD_PATH } from "./download.js";
import { PERFORMANCE_PATH } from "./performance.js";

export const pages = {
  home: { source: "index.html", path: "" },
  download: { source: `${DOWNLOAD_PATH}index.html`, path: DOWNLOAD_PATH },
  features: { source: "features/index.html", path: "features/" },
  releases: { source: `${RELEASES_PATH}index.html`, path: RELEASES_PATH },
  performance: { source: `${PERFORMANCE_PATH}index.html`, path: PERFORMANCE_PATH },
  ...Object.fromEntries(Object.entries(features).map(([name, { path }]) => [name, { source: `${path}index.html`, path }])),
  // GitHub Pages serves it for any address that has no page.
  "not-found": { source: "404.html", indexed: false },
};

export function renderSitemap() {
  const urls = Object.values(pages).filter(({ indexed }) => indexed !== false)
    .map(({ path }) => `  <url><loc>${escapeHtml(new URL(path, SITE).href)}</loc></url>`);
  return `<?xml version="1.0" encoding="UTF-8"?>
<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">
${urls.join("\n")}
</urlset>
`;
}
