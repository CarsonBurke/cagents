// Turns one page's source into the HTML the site serves. The build and the
// tests both render pages through this, so they check what visitors get.
import { renderDownloads } from "./downloads.js";
import { renderFeature } from "./features.js";
import { renderLayout } from "./layout.js";
import { renderArrowLinks } from "./links.js";
import { renderPage } from "./screens.js";
import { renderHomeSeo } from "./seo.js";

// `feature` names the feature page, or is undefined for the home page.
export function renderSitePage(html, { root, screens, release, feature }) {
  const layout = renderLayout(html, root, { feature: Boolean(feature) });
  const page = feature ? renderFeature(layout, feature, screens)
    : renderHomeSeo(renderPage(layout, { screens }), release);
  return renderArrowLinks(renderDownloads(page, { release }));
}
