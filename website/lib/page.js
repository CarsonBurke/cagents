// Turns one page's source into the HTML the site serves. The build and the
// tests both render pages through this, so they check what visitors get.
import { renderDownloads } from "./downloads.js";
import { renderFeature } from "./features.js";
import { renderLayout } from "./layout.js";
import { renderArrowLinks } from "./links.js";
import { renderReleasesPage } from "./releases.js";
import { renderPage } from "./screens.js";
import { renderHomeSeo } from "./seo.js";

// `feature` names the feature page; `releases`, the release notes page's
// entries (see releases.js). Without either, this is the home page.
export function renderSitePage(html, { root, screens, release, feature, releases }) {
  // The release notes page sits one level down like a feature page, and names
  // no feature as current.
  const layout = renderLayout(html, root, { feature: feature ?? (releases ? "releases" : undefined) });
  const page = feature ? renderFeature(layout, feature, screens)
    : releases ? renderReleasesPage(layout, releases)
    : renderHomeSeo(renderPage(layout, { screens }), release);
  return renderArrowLinks(renderDownloads(page, { release }));
}
